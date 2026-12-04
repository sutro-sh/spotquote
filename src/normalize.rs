use crate::model::Event;
use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub(crate) type Key = (String, String, String, bool);
#[derive(Default)]
pub(crate) struct Prices {
    pub(crate) values: BTreeMap<Key, Vec<Decimal>>,
}
impl Prices {
    fn add(&mut self, instance: &str, region: &str, zone: &str, spot: bool, value: Decimal) {
        if value > Decimal::ZERO {
            self.values
                .entry((instance.into(), region.into(), zone.into(), spot))
                .or_default()
                .push(value);
        }
    }
    pub(crate) fn get(
        &self,
        instance: &str,
        region: &str,
        zone: &str,
        spot: bool,
    ) -> Option<Decimal> {
        unique(
            self.values
                .get(&(instance.into(), region.into(), zone.into(), spot))?,
        )
    }
}
fn unique(values: &[Decimal]) -> Option<Decimal> {
    let first = *values.first()?;
    (first > Decimal::ZERO && values.iter().all(|p| *p == first)).then_some(first)
}
pub(crate) fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}
pub(crate) fn number(v: &Value) -> Option<Decimal> {
    match v {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.to_string().parse().ok(),
        _ => None,
    }
}
pub(crate) fn xml_rows(xml: &str, set: &str) -> Result<Vec<String>> {
    let mut rows = Vec::new();
    for inner in crate::providers::aws::xml_values(xml, set)? {
        rows.extend(crate::providers::aws::xml_values(&inner, "item")?);
    }
    Ok(rows)
}
pub(crate) fn xml_field(xml: &str, key: &str) -> Result<String> {
    crate::providers::aws::xml_values(xml, key)?
        .into_iter()
        .next()
        .with_context(|| format!("AWS XML missing {key}"))
}
pub(crate) fn effective(value: &str, as_of: DateTime<Utc>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|d| d.with_timezone(&Utc))
        .filter(|d| *d <= as_of)
}
pub(crate) fn aws_prices(events: &[Event]) -> Result<Prices> {
    let mut prices = Prices::default();
    let mut zones = HashMap::new();
    for e in events
        .iter()
        .filter(|e| e.provider == "aws" && e.kind == "zone_page")
    {
        for row in xml_rows(text(&e.data, "xml"), "availabilityZoneInfo")? {
            zones.insert(
                (e.scope.clone(), xml_field(&row, "zoneName")?),
                xml_field(&row, "zoneId")?,
            );
        }
    }
    for e in events.iter().filter(|e| e.provider == "aws") {
        if e.kind == "spot_page" {
            let mut latest: BTreeMap<(String, String), (DateTime<Utc>, Vec<Decimal>)> =
                BTreeMap::new();
            for row in xml_rows(text(&e.data, "xml"), "spotPriceHistorySet")? {
                if xml_field(&row, "productDescription")? != "Linux/UNIX" {
                    continue;
                }
                let Some(time) = effective(&xml_field(&row, "timestamp")?, e.fetched_at) else {
                    continue;
                };
                let zone = xml_field(&row, "availabilityZone")?;
                let zone = zones
                    .get(&(e.scope.clone(), zone))
                    .context("spot zone has no stable AZ ID mapping")?;
                let key = (xml_field(&row, "instanceType")?, zone.clone());
                let value = xml_field(&row, "spotPrice")?.parse::<Decimal>()?;
                let entry = latest.entry(key).or_insert((time, Vec::new()));
                if time > entry.0 {
                    *entry = (time, Vec::new());
                }
                if time == entry.0 {
                    entry.1.push(value);
                }
            }
            for ((inst, zone), (_, values)) in latest {
                if let Some(p) = unique(&values) {
                    prices.add(&inst, &e.scope, &zone, true, p);
                }
            }
        }
        if e.kind == "retail_product_page" {
            for raw in e.data["PriceList"]
                .as_array()
                .context("AWS page missing PriceList")?
            {
                let p: Value =
                    serde_json::from_str(raw.as_str().context("AWS product is not encoded JSON")?)?;
                let a = &p["product"]["attributes"];
                if ![
                    ("operatingSystem", "Linux"),
                    ("tenancy", "Shared"),
                    ("preInstalledSw", "NA"),
                    ("capacitystatus", "Used"),
                    ("marketoption", "OnDemand"),
                    ("operation", "RunInstances"),
                ]
                .iter()
                .all(|(k, v)| text(a, k) == *v)
                {
                    continue;
                }
                if let Some(terms) = p["terms"]["OnDemand"].as_object() {
                    let latest = terms
                        .values()
                        .filter_map(|t| effective(text(t, "effectiveDate"), e.fetched_at))
                        .max();
                    for t in terms.values().filter(|t| {
                        latest.is_some()
                            && effective(text(t, "effectiveDate"), e.fetched_at) == latest
                    }) {
                        if let Some(dimensions) = t["priceDimensions"].as_object() {
                            for d in dimensions.values() {
                                if text(d, "unit") == "Hrs"
                                    && text(d, "beginRange") == "0"
                                    && text(d, "endRange") == "Inf"
                                    && let Some(value) = number(&d["pricePerUnit"]["USD"])
                                {
                                    prices.add(
                                        text(a, "instanceType"),
                                        text(a, "regionCode"),
                                        "",
                                        false,
                                        value,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(prices)
}
pub(crate) fn azure_prices(events: &[Event]) -> Prices {
    let mut latest: BTreeMap<Key, (DateTime<Utc>, Vec<Decimal>)> = BTreeMap::new();
    for e in events
        .iter()
        .filter(|e| e.provider == "azure" && e.kind == "retail_page")
    {
        for r in e.data["Items"].as_array().into_iter().flatten() {
            let product = text(r, "productName").to_ascii_lowercase();
            let sku = text(r, "skuName");
            if text(r, "type") != "Consumption"
                || product.contains("windows")
                || product
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|word| matches!(word, "windows" | "win"))
                || product.contains("cloud services")
                || sku.contains("Low Priority")
                || r["isPrimaryMeterRegion"] != true
                || text(r, "currencyCode") != "USD"
                || text(r, "unitOfMeasure") != "1 Hour"
                || number(&r["tierMinimumUnits"]) != Some(Decimal::ZERO)
            {
                continue;
            }
            let Some(time) = effective(text(r, "effectiveStartDate"), e.fetched_at) else {
                continue;
            };
            let key = (
                text(r, "armSkuName").into(),
                text(r, "armRegionName").to_ascii_lowercase(),
                String::new(),
                sku.contains("Spot"),
            );
            let entry = latest.entry(key).or_insert((time, Vec::new()));
            if time > entry.0 {
                *entry = (time, Vec::new());
            }
            if time == entry.0
                && let Some(p) = number(&r["retailPrice"])
            {
                entry.1.push(p);
            }
        }
    }
    Prices {
        values: latest.into_iter().map(|(k, (_, v))| (k, v)).collect(),
    }
}
pub(crate) fn nebius_prices(events: &[Event]) -> Prices {
    let mut projects = HashMap::new();
    let mut prices = Prices::default();
    for e in events
        .iter()
        .filter(|e| e.provider == "nebius" && e.kind == "project_page")
    {
        for p in e.data["items"].as_array().into_iter().flatten() {
            projects.insert(text(&p["metadata"], "id"), text(&p["spec"], "region"));
        }
    }
    for e in events
        .iter()
        .filter(|e| e.provider == "nebius" && e.kind == "compute_quote")
    {
        let req = &e.data["request"]["resourceSpecs"][0]["spec"];
        let Some(region) = projects.get(text(&req["metadata"], "parentId")) else {
            continue;
        };
        if text(&e.data["response"], "currency") != "usd" {
            continue;
        }
        let spec = &req["spec"];
        let res = &spec["resources"];
        let instance = format!("{}_{}", text(res, "platform"), text(res, "preset"));
        if let Some(totals) = e.data["response"]["totalCosts"].as_array()
            && totals.len() == 1
            && text(&totals[0]["aggregationUnit"], "unit") == "hour"
            && let Some(p) = number(&totals[0]["general"]["total"]["cost"])
        {
            prices.add(&instance, region, "", !spec["preemptible"].is_null(), p);
        }
    }
    prices
}

// The machines the SkyPilot export prices from SkyPilot's GCP catalog. Other
// GCP families are explicitly excluded instead of borrowing a cheaper component.
pub(crate) fn gcp_shape(instance: &str) -> Option<(&'static str, &'static str, u32)> {
    let (family, gpu, suffix) = if let Some(s) = instance.strip_prefix("a3-highgpu-") {
        ("A3", "H100", s)
    } else if let Some(s) = instance.strip_prefix("a2-highgpu-") {
        ("A2", "A100", s)
    } else if let Some(s) = instance.strip_prefix("a2-megagpu-") {
        ("A2", "A100", s)
    } else {
        return None;
    };
    Some((family, gpu, suffix.strip_suffix('g')?.parse().ok()?))
}
/// How GCP bills the machines of one GPU machine family, such as "a3-highgpu".
pub(crate) struct GcpFamily {
    name: &'static str,
    /// CPU and RAM SKUs read "<host> Instance Core|Ram". `None` when the GPU SKU
    /// is a per-GPU slice of the whole machine, CPU, RAM and Local SSD included.
    host: Option<&'static str>,
    /// GPU SKU descriptions contain one of these.
    gpu: &'static [&'static str],
    /// The fewest GPUs GCP sells on demand; `None` when it sells the family as spot only.
    on_demand_from: Option<u32>,
}
/// GPU machine families with a list price, from the SKU catalog and the
/// consumption options of GCP's accelerator-optimized machine docs.
const GCP_FAMILIES: &[GcpFamily] = &[
    GcpFamily {
        name: "a2-highgpu",
        host: Some("A2"),
        gpu: &["Nvidia Tesla A100 GPU"],
        on_demand_from: Some(1),
    },
    GcpFamily {
        name: "a2-megagpu",
        host: Some("A2"),
        gpu: &["Nvidia Tesla A100 GPU"],
        on_demand_from: Some(1),
    },
    GcpFamily {
        name: "a2-ultragpu",
        host: Some("A2"),
        gpu: &["Nvidia Tesla A100 80GB GPU"],
        on_demand_from: Some(1),
    },
    GcpFamily {
        name: "a3-highgpu",
        host: Some("A3"),
        gpu: &["Nvidia H100 80GB GPU"],
        on_demand_from: Some(8),
    },
    GcpFamily {
        name: "a3-edgegpu",
        host: Some("A3"),
        gpu: &["Nvidia H100 80GB GPU"],
        on_demand_from: Some(1),
    },
    // Each region bills A3 Mega GPUs under one of two names.
    GcpFamily {
        name: "a3-megagpu",
        host: Some("A3Plus"),
        gpu: &["H100 80GB Mega GPU", "H100 80GB Plus GPU"],
        on_demand_from: Some(1),
    },
    GcpFamily {
        name: "a3-ultragpu",
        host: Some("A3Ultra"),
        gpu: &["H200 141GB GPU"],
        on_demand_from: None,
    },
    GcpFamily {
        name: "a4-highgpu",
        host: None,
        gpu: &["A4 Nvidia B200 (1 gpu slice)"],
        on_demand_from: None,
    },
    GcpFamily {
        name: "g2-standard",
        host: Some("G2"),
        gpu: &["Nvidia L4 GPU"],
        on_demand_from: Some(1),
    },
    GcpFamily {
        name: "g4-standard",
        host: Some("G4"),
        gpu: &["RTX 6000 96GB"],
        on_demand_from: Some(1),
    },
];
/// Machine families GCP sells only as reserved capacity blocks, without a list price.
pub(crate) const GCP_CAPACITY_BLOCKS_ONLY: &[&str] = &["a4x", "a5x"];
impl GcpFamily {
    pub(crate) fn of(machine: &str) -> Option<&'static Self> {
        GCP_FAMILIES.iter().find(|f| {
            machine
                .strip_prefix(f.name)
                .is_some_and(|rest| rest.starts_with('-'))
        })
    }
    pub(crate) fn sells(&self, spot: bool, gpus: u32) -> bool {
        spot || self.on_demand_from.is_some_and(|n| gpus >= n)
    }
    /// Whether a SKU is this family's standard GPU rate in this market.
    pub(crate) fn gpu_sku(&self, sku: &Value, spot: bool) -> bool {
        gcp_list_price_sku(sku, "GPU", spot)
            && self
                .gpu
                .iter()
                .any(|g| text(sku, "description").contains(g))
    }
}
/// Whether a SKU is a standard spot or on-demand rate for this component, as
/// opposed to a commitment, reservation, DWS or other special-purpose rate.
fn gcp_list_price_sku(sku: &Value, group: &str, spot: bool) -> bool {
    let c = &sku["category"];
    let description = text(sku, "description");
    let lower = description.to_ascii_lowercase();
    let usage = text(c, "usageType");
    // One spot A4 slice SKU has usage type OnDemand; its description says spot.
    matches!(usage, "OnDemand" | "Preemptible")
        && (usage == "Preemptible" || description.starts_with("Spot Preemptible")) == spot
        && text(c, "resourceFamily") == "Compute"
        && text(c, "resourceGroup") == group
        && ![
            "custom",
            "premium",
            "reserved",
            "sole tenancy",
            "commitment",
            "dws",
            "calendar mode",
            "flex start",
            "defined duration",
        ]
        .iter()
        .any(|s| lower.contains(s))
}
/// Whether a SKU is the standard Local SSD rate, which GCP bills as storage per
/// GiB-month, as opposed to a reserved or DWS rate.
fn gcp_local_ssd_sku(sku: &Value, spot: bool) -> bool {
    let c = &sku["category"];
    let description = text(sku, "description");
    text(c, "usageType") == if spot { "Preemptible" } else { "OnDemand" }
        && text(c, "resourceFamily") == "Storage"
        && text(c, "resourceGroup") == "LocalSSD"
        && description.starts_with("SSD backed Local Storage")
        && description.contains("attached to Spot Preemptible VMs") == spot
}
pub(crate) fn gcp_unit(sku: &Value, unit: &str, as_of: DateTime<Utc>) -> Option<Decimal> {
    let versions = sku["pricingInfo"].as_array()?;
    let time = versions
        .iter()
        .filter_map(|v| effective(text(v, "effectiveTime"), as_of))
        .max()?;
    let mut prices = Vec::new();
    for v in versions
        .iter()
        .filter(|v| effective(text(v, "effectiveTime"), as_of) == Some(time))
    {
        let exp = &v["pricingExpression"];
        let rates = exp["tieredRates"].as_array()?;
        if text(exp, "usageUnit") != unit
            || rates.len() != 1
            || number(&rates[0]["startUsageAmount"]) != Some(Decimal::ZERO)
        {
            return None;
        }
        let money = &rates[0]["unitPrice"];
        if text(money, "currencyCode") != "USD" {
            return None;
        }
        prices.push(
            number(&money["units"]).unwrap_or(Decimal::ZERO)
                + number(&money["nanos"]).unwrap_or(Decimal::ZERO)
                    / Decimal::from(1_000_000_000u64),
        );
    }
    unique(&prices)
}
/// A GCP GPU machine type: its vCPUs, memory, whole GPUs and bundled 375 GiB
/// Local SSD partitions.
pub(crate) struct GcpMachine<'a> {
    pub(crate) name: &'a str,
    pub(crate) cpus: Decimal,
    pub(crate) memory_gib: Decimal,
    pub(crate) gpus: u32,
    pub(crate) local_ssd_partitions: u32,
}
/// Prices a row of SkyPilot's GCP catalog, which lists no Local SSD: every A3
/// High machine comes with two partitions per GPU.
pub(crate) fn gcp_price(
    events: &[Event],
    row: &HashMap<String, String>,
    spot: bool,
) -> Option<(Decimal, u32, String)> {
    let name = row.get("InstanceType")?;
    let (family, gpu, count) = gcp_shape(name)?;
    let machine = GcpMachine {
        name,
        cpus: row.get("vCPUs")?.parse().ok()?,
        memory_gib: row.get("MemoryGiB")?.parse().ok()?,
        gpus: count,
        local_ssd_partitions: if family == "A3" { 2 * count } else { 0 },
    };
    let price = gcp_machine_price(events, &machine, row.get("Region")?, spot)?;
    Some((price, count, gpu.into()))
}
/// USD per hour for a machine in a region and market GCP sells it in, from
/// exactly one rate per component.
pub(crate) fn gcp_machine_price(
    events: &[Event],
    machine: &GcpMachine,
    region: &str,
    spot: bool,
) -> Option<Decimal> {
    let family = GcpFamily::of(machine.name)?;
    if !family.sells(spot, machine.gpus) {
        return None;
    }
    let mut components = vec![];
    if let Some(host) = family.host {
        components.push(("CPU", "h", machine.cpus, host));
        components.push(("RAM", "GiBy.h", machine.memory_gib, host));
    }
    components.push(("GPU", "h", Decimal::from(machine.gpus), ""));
    // Each bundled Local SSD partition is 375 GiB, billed per GiB-month; GCP
    // prices a month as 730 hours. A machine slice includes its Local SSD.
    if family.host.is_some() && machine.local_ssd_partitions > 0 {
        components.push((
            "LocalSSD",
            "GiBy.mo",
            Decimal::from(375 * machine.local_ssd_partitions) / Decimal::from(730),
            "",
        ));
    }
    let mut total = Decimal::ZERO;
    for (group, unit, quantity, host) in components {
        let mut rates = BTreeSet::new();
        for e in events
            .iter()
            .filter(|e| e.provider == "gcp" && e.kind == "sku_page")
        {
            for sku in e.data["skus"].as_array().into_iter().flatten() {
                let matched = match group {
                    "GPU" => family.gpu_sku(sku, spot),
                    "LocalSSD" => gcp_local_ssd_sku(sku, spot),
                    _ => {
                        gcp_list_price_sku(sku, group, spot)
                            && text(sku, "description").contains(&format!(
                                "{host} Instance {}",
                                if group == "CPU" { "Core" } else { "Ram" }
                            ))
                    }
                };
                if matched
                    && sku["serviceRegions"]
                        .as_array()?
                        .iter()
                        .any(|r| r.as_str() == Some(region))
                {
                    rates.insert(gcp_unit(sku, unit, e.fetched_at)?);
                }
            }
        }
        if rates.len() != 1 {
            return None;
        }
        total += *rates.first()? * quantity;
    }
    // The monthly Local SSD rate makes the total a repeating decimal; twelve
    // places is well below a billable amount.
    Some(total.round_dp(12).normalize())
}
