use super::config::Source;
use crate::{
    gpu,
    model::{Event, Market},
    normalize,
};
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Component {
    pub sku_id: String,
    pub quantity: Decimal,
    pub usage_unit: String,
    pub usage_type: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GcpMachine {
    pub machine_type: String,
    pub region: String,
    pub zones: Vec<String>,
    pub gpu_model: String,
    pub gpu_count: u32,
    pub spot: bool,
    pub components: Vec<Component>,
}
impl GcpMachine {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.gpu_count > 0 && !self.zones.is_empty() && !self.components.is_empty(),
            "GCP mappings need GPUs, zones, and complete approved billing components"
        );
        ensure!(
            self.components
                .iter()
                .all(|c| c.quantity > Decimal::ZERO && !c.sku_id.is_empty()),
            "invalid GCP billing component"
        );
        ensure!(
            self.components
                .iter()
                .map(|c| &c.sku_id)
                .collect::<std::collections::HashSet<_>>()
                .len()
                == self.components.len(),
            "duplicate GCP billing component"
        );
        Ok(())
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Key {
    pub provider: String,
    pub region: String,
    pub zone: Option<String>,
    pub machine_type: String,
    pub gpu_count: u32,
    pub spot: bool,
    pub project_id: Option<String>,
    #[serde(default)]
    pub gcp_price_components: Vec<Component>,
}
/// A key as `/v1/quotes` receives it. The machine type already fixes the GPU
/// count, so `gpu_count` is optional; when sent, it must match.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lookup {
    pub provider: String,
    pub region: String,
    pub zone: Option<String>,
    pub machine_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_count: Option<u32>,
    pub spot: bool,
    pub project_id: Option<String>,
    #[serde(default)]
    pub gcp_price_components: Vec<Component>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Offering {
    pub key: Key,
    pub gpu_model: String,
    pub zone_id: Option<String>,
    pub usd_per_hour: Decimal,
    pub observed_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub source: String,
    pub included: Vec<String>,
    pub excluded: Vec<String>,
}
impl Offering {
    pub fn matches(&self, key: &Lookup) -> bool {
        let own = &self.key;
        let zone = own.zone == key.zone
            || (key.zone.is_some() && key.zone == self.zone_id)
            || key.provider == "azure"
            || (key.provider == "aws" && !key.spot);
        // Public GCP billing prices apply to any project in this authorized scope.
        let project = key.provider == "gcp" || own.project_id == key.project_id;
        own.provider == key.provider
            && own.region == key.region
            && own.machine_type == key.machine_type
            && key.gpu_count.is_none_or(|count| count == own.gpu_count)
            && own.spot == key.spot
            && own.gcp_price_components == key.gcp_price_components
            && zone
            && project
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Normalized {
    pub offerings: Vec<Offering>,
    pub excluded: BTreeMap<String, usize>,
}

pub fn build(source: &Source, events: &[Event], started: DateTime<Utc>) -> Result<Normalized> {
    let mut result = Normalized {
        offerings: vec![],
        excluded: BTreeMap::new(),
    };
    let selectors = source
        .types
        .iter()
        .map(|t| t.parse())
        .collect::<Result<Vec<gpu::GpuSelector>, _>>()
        .map_err(anyhow::Error::msg)?;
    // A GCP source without `gcp_machines` prices what the inventory lists, as
    // `prices` does. It has no price-list mode.
    let derived = if source.provider == "gcp" && source.gcp_machines.is_empty() {
        ensure!(
            !source.price_list_only,
            "a GCP source without gcp_machines has no price-list mode: GCP's price list has no \
             machine shapes"
        );
        let spot = match source.market {
            Market::Both => None,
            Market::Spot => Some(true),
            Market::OnDemand => Some(false),
        };
        crate::prices::gcp_offers(
            events,
            &selectors,
            spot,
            &source.regions,
            &mut result.excluded,
        )?
    } else {
        vec![]
    };
    // In usable-only mode, a machine is kept only where the cloud's machine list, read
    // with the source's account, says the account can launch it. The rest are
    // counted by reason. GCP's list goes by zone.
    let inventory = if source.price_list_only {
        None
    } else {
        crate::prices::inventory(&source.provider, events)?
    };
    let mut add = |key: Key,
                   model: String,
                   price: Option<Decimal>,
                   zone_id: Option<String>,
                   observed: DateTime<Utc>| {
        if !source.market.includes(key.spot) {
            return;
        }
        if !gpu::matches_selection(&selectors, &model, key.gpu_count) {
            return;
        }
        if !source.regions.is_empty() && !source.regions.contains(&key.region) {
            return;
        }
        let Some(price) = price.filter(|p| *p > Decimal::ZERO) else {
            *result
                .excluded
                .entry("missing_or_ambiguous_price".into())
                .or_default() += 1;
            return;
        };
        let place = match (key.provider.as_str(), &key.zone) {
            ("gcp", Some(zone)) => zone,
            _ => &key.region,
        };
        if let Some(reason) = inventory
            .as_ref()
            .and_then(|i| i.check(&key.machine_type, place))
        {
            *result.excluded.entry(reason.into()).or_default() += 1;
            return;
        }
        let included = if !key.gcp_price_components.is_empty() {
            key.gcp_price_components
                .iter()
                .map(|c| c.sku_id.clone())
                .collect()
        } else {
            vec!["vm_compute".into()]
        };
        result.offerings.push(Offering {
            key,
            gpu_model: model,
            zone_id,
            usd_per_hour: price,
            observed_at: observed,
            expires_at: observed + chrono::Duration::seconds(source.max_age_seconds as i64),
            source: source.id.clone(),
            included,
            excluded: vec![
                "additional_disks".into(),
                "network".into(),
                "ip_addresses".into(),
            ],
        });
    };
    match source.provider.as_str() {
        "aws" | "azure" => {
            let prices = if source.provider == "aws" {
                normalize::aws_prices(events)?
            } else {
                normalize::azure_prices(events)
            };
            let mut aliases = HashMap::new();
            for event in events.iter().filter(|e| e.kind == "zone_page") {
                for row in normalize::xml_rows(
                    normalize::text(&event.data, "xml"),
                    "availabilityZoneInfo",
                )? {
                    aliases.insert(
                        (event.scope.clone(), normalize::xml_field(&row, "zoneId")?),
                        normalize::xml_field(&row, "zoneName")?,
                    );
                }
            }
            for (machine, region, zone, spot) in prices.values.keys() {
                let shape = if source.provider == "azure" {
                    gpu::azure_shape(machine)
                } else {
                    selectors
                        .iter()
                        .map(|s| s.model)
                        .find(|g| g.aws_instances().any(|name| name == machine))
                        .and_then(|g| gpu::aws_count(machine).map(|n| (g, n)))
                };
                let Some((model, count)) = shape else {
                    continue;
                };
                let zone_id = (!zone.is_empty()).then(|| zone.clone());
                let alias = zone_id
                    .as_ref()
                    .and_then(|z| aliases.get(&(region.clone(), z.clone())))
                    .cloned();
                add(
                    Key {
                        provider: source.provider.clone(),
                        region: region.clone(),
                        zone: alias,
                        machine_type: machine.clone(),
                        gpu_count: count,
                        spot: *spot,
                        project_id: None,
                        gcp_price_components: vec![],
                    },
                    model.name().into(),
                    prices.get(machine, region, zone, *spot),
                    zone_id,
                    started,
                );
            }
        }
        "nebius" => {
            // Keep each project's private quote isolated even within one region.
            for project in &source.projects {
                let subset: Vec<_> = events
                    .iter()
                    .filter(|e| {
                        e.kind != "compute_quote"
                            || e.data["request"]["resourceSpecs"][0]["spec"]["metadata"]["parentId"]
                                .as_str()
                                == Some(project)
                    })
                    .cloned()
                    .collect();
                let prices = normalize::nebius_prices(&subset);
                for (machine, region, zone, spot) in prices.values.keys() {
                    let Some((platform, preset)) = machine.split_once('_') else {
                        continue;
                    };
                    let Some(count) = preset.split_once("gpu").and_then(|(n, _)| n.parse().ok())
                    else {
                        continue;
                    };
                    // The platform names its GPU model: gpu-h100-sxm, gpu-l40s-a, gpu-rtx6000.
                    let Some(model) = <gpu::GpuType as clap::ValueEnum>::value_variants()
                        .iter()
                        .copied()
                        .find(|g| {
                            platform.starts_with("gpu-") && gpu::matches_text(&[*g], platform)
                        })
                    else {
                        continue;
                    };
                    add(
                        Key {
                            provider: "nebius".into(),
                            region: region.clone(),
                            zone: None,
                            machine_type: machine.clone(),
                            gpu_count: count,
                            spot: *spot,
                            project_id: Some(project.clone()),
                            gcp_price_components: vec![],
                        },
                        model.name().into(),
                        prices.get(machine, region, zone, *spot),
                        None,
                        started,
                    );
                }
            }
        }
        "gcp" => {
            // Prices are regional. A derived machine gets a key for each zone that
            // lists it.
            for offer in derived {
                for zone in offer.zones {
                    add(
                        Key {
                            provider: "gcp".into(),
                            region: offer.region.into(),
                            zone: Some(zone.into()),
                            machine_type: offer.machine_type.into(),
                            gpu_count: offer.gpu_count,
                            spot: offer.spot,
                            project_id: None,
                            gcp_price_components: vec![],
                        },
                        offer.gpu_model.name().into(),
                        Some(offer.usd_per_hour),
                        None,
                        started,
                    );
                }
            }
            for machine in &source.gcp_machines {
                let price = gcp_total(events, machine, started);
                for zone in &machine.zones {
                    add(
                        Key {
                            provider: "gcp".into(),
                            region: machine.region.clone(),
                            zone: Some(zone.clone()),
                            machine_type: machine.machine_type.clone(),
                            gpu_count: machine.gpu_count,
                            spot: machine.spot,
                            project_id: None,
                            gcp_price_components: machine.components.clone(),
                        },
                        machine.gpu_model.clone(),
                        price,
                        None,
                        started,
                    );
                }
            }
        }
        _ => unreachable!("validated provider"),
    }
    if let Some(inventory) = &inventory {
        inventory.ensure_readable(&source.provider, &result.excluded)?;
    }
    Ok(result)
}

fn gcp_total(events: &[Event], machine: &GcpMachine, as_of: DateTime<Utc>) -> Option<Decimal> {
    if !machine.spot
        && matches!(
            machine.machine_type.as_str(),
            "a3-highgpu-1g" | "a3-highgpu-2g" | "a3-highgpu-4g"
        )
    {
        return None;
    }
    let mut total = Decimal::ZERO;
    for part in &machine.components {
        let matches: Vec<_> = events
            .iter()
            .filter(|e| e.kind == "sku_page")
            .flat_map(|e| e.data["skus"].as_array().into_iter().flatten())
            .filter(|s| s["skuId"] == part.sku_id)
            .collect();
        if matches.len() != 1 {
            return None;
        }
        let sku = matches[0];
        if !sku["serviceRegions"]
            .as_array()?
            .iter()
            .any(|r| r == &machine.region)
            || sku["category"]["usageType"].as_str()?
                != part.usage_type.as_deref().unwrap_or(if machine.spot {
                    "Preemptible"
                } else {
                    "OnDemand"
                })
        {
            return None;
        }
        let versions = sku["pricingInfo"].as_array()?;
        let latest = versions
            .iter()
            .filter_map(|v| normalize::effective(normalize::text(v, "effectiveTime"), as_of))
            .max()?;
        let mut values = vec![];
        for version in versions.iter().filter(|v| {
            normalize::effective(normalize::text(v, "effectiveTime"), as_of) == Some(latest)
        }) {
            let exp = &version["pricingExpression"];
            let rates = exp["tieredRates"].as_array()?;
            if rates.len() != 1
                || normalize::number(&rates[0]["startUsageAmount"])? != Decimal::ZERO
                || rates[0]["unitPrice"]["currencyCode"] != "USD"
            {
                return None;
            }
            let quantity = if exp["usageUnit"] == part.usage_unit {
                part.quantity
            } else {
                if exp["baseUnit"] != part.usage_unit {
                    return None;
                }
                let conversion = normalize::number(&exp["baseUnitConversionFactor"])?;
                if conversion <= Decimal::ZERO {
                    return None;
                }
                part.quantity / conversion
            };
            let money = &rates[0]["unitPrice"];
            let price = decimal_or_zero(&money["units"])?
                + decimal_or_zero(&money["nanos"])? / Decimal::from(1_000_000_000u64);
            if price < Decimal::ZERO {
                return None;
            }
            values.push(price * quantity);
        }
        let first = *values.first()?;
        if !values.iter().all(|p| *p == first) {
            return None;
        }
        total += first;
    }
    Some(total)
}
fn decimal_or_zero(value: &Value) -> Option<Decimal> {
    if value.is_null() {
        Some(Decimal::ZERO)
    } else {
        normalize::number(value)
    }
}
