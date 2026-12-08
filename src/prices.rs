//! Normalize one completed GPU run into per-machine USD/hour rows. AWS, Azure and
//! Nebius reuse the service's normalization; GCP prices every GPU machine type its
//! inventory lists from the same CPU, RAM, GPU and bundled Local SSD rates as the
//! SkyPilot export. In usable-only mode, each cloud's own machine lists, read with the
//! caller's account, decide which priced machines it returns.
use crate::{
    InventoryUnreadable,
    gpu::{self, GpuSelector},
    model::Event,
    normalize::{self, GcpFamily, GcpMachine, gcp_machine_price},
    service::{config::Source, offering},
};
use anyhow::{Context as _, Result, ensure};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use tokio::io::{AsyncWrite, AsyncWriteExt};

const FIELDS: [&str; 13] = [
    "provider",
    "region",
    "zone",
    "zone_id",
    "project_id",
    "machine_type",
    "gpu_model",
    "gpu_count",
    "spot",
    "usd_per_hour",
    "usd_per_gpu_hour",
    "observed_at",
    "excludes",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    Table,
    Json,
    Csv,
}

pub struct Query {
    /// Explicit selectors; the AWS mapping only recognises machines of listed models.
    pub selectors: Vec<GpuSelector>,
    /// Nebius projects to quote; empty means every project the run discovered.
    pub nebius_projects: Vec<String>,
    /// `Some(true)` for spot only, `Some(false)` for on-demand only.
    pub spot: Option<bool>,
    pub regions: Vec<String>,
    pub max_gpu_hour: Option<Decimal>,
    pub limit: Option<usize>,
    /// Drop rows the table would print identically, such as one quote in two
    /// Nebius projects, before counting and limiting.
    pub distinct_table_lines: bool,
    /// Return every priced row, without checking which machines the account can
    /// use where. GCP rows are still checked: their machine shapes come from
    /// GCP's machine type list.
    pub price_list_only: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub provider: String,
    pub region: String,
    pub zone: Option<String>,
    pub zone_id: Option<String>,
    /// The Nebius project quoted; quotes can differ per project.
    pub project_id: Option<String>,
    pub machine_type: String,
    pub gpu_model: String,
    pub gpu_count: u32,
    pub spot: bool,
    pub usd_per_hour: Decimal,
    pub usd_per_gpu_hour: Decimal,
    pub observed_at: DateTime<Utc>,
    pub excludes: Vec<String>,
}

#[derive(Debug)]
pub struct Prices {
    /// Cheapest USD/GPU-hour first, then USD/hour, then a deterministic key.
    pub rows: Vec<Row>,
    /// Rows that passed the filters, before `limit`.
    pub matched: usize,
    pub excluded: BTreeMap<String, usize>,
}

/// Why usable-only mode leaves out a priced machine: the region's machine list, read
/// with the caller's account, doesn't include it.
pub(crate) const NOT_SOLD_IN_REGION: &str = "not_sold_in_region";
/// Why usable-only mode leaves out a priced machine: the account can't read the
/// region's machine list, or the list says the account can't use the machine there.
pub(crate) const NOT_USABLE_BY_ACCOUNT: &str = "not_usable_by_account";

/// What a cloud's machine lists, read with the caller's account, say about where
/// the account can launch each machine.
#[derive(Default)]
pub(crate) struct Inventory {
    /// Regions, and GCP zones, whose list the account could read. Lowercase.
    readable: HashSet<String>,
    /// Lowercase (machine, region or GCP zone) pairs a list includes, and
    /// whether the account may use the machine there.
    listed: HashMap<(String, String), bool>,
}
impl Inventory {
    fn list(&mut self, machine: &str, place: &str, usable: bool) {
        let key = (machine.to_ascii_lowercase(), place.to_ascii_lowercase());
        *self.listed.entry(key).or_default() |= usable;
    }
    /// `None` when the account can launch the machine in `place`, a region or a
    /// GCP zone. Otherwise why usable-only mode leaves it out.
    pub(crate) fn check(&self, machine: &str, place: &str) -> Option<&'static str> {
        let key = (machine.to_ascii_lowercase(), place.to_ascii_lowercase());
        match self.listed.get(&key) {
            Some(true) => None,
            Some(false) => Some(NOT_USABLE_BY_ACCOUNT),
            None if self.readable.contains(&key.1) => Some(NOT_SOLD_IN_REGION),
            None => Some(NOT_USABLE_BY_ACCOUNT),
        }
    }
    /// Fails when priced machines were left out because no region's list was
    /// readable. Usable-only mode would otherwise return nothing, silently.
    pub(crate) fn ensure_readable(
        &self,
        cloud: &str,
        excluded: &BTreeMap<String, usize>,
    ) -> Result<()> {
        if self.readable.is_empty() && excluded.contains_key(NOT_USABLE_BY_ACCOUNT) {
            return Err(unreadable(cloud).into());
        }
        Ok(())
    }
}

/// No region's machine list was readable with the caller's account.
fn unreadable(cloud: &str) -> InventoryUnreadable {
    let price_list = "or use price-list mode (--price-list-only, or price_list_only on a serve \
                      source)";
    let fix = match cloud {
        "aws" => format!(
            "enable at least one of the regions and allow ec2:DescribeInstanceTypeOfferings, \
             {price_list}"
        ),
        "azure" => {
            format!("use a subscription that can use VM sizes in the priced regions, {price_list}")
        }
        _ => "enable the Compute Engine API and allow compute.machineTypes.list in the project; \
              a serve source with gcp_machines can set price_list_only instead"
            .into(),
    };
    InventoryUnreadable(format!(
        "{cloud}: no region's machine list was readable with these credentials, so no price \
         can be confirmed as usable. To fix it, {fix}."
    ))
}

/// The machine lists of a usable-only run. `None` for Nebius, which quotes only
/// the platforms each project's region lists.
pub(crate) fn inventory(cloud: &str, events: &[Event]) -> Result<Option<Inventory>> {
    let mut inventory = Inventory::default();
    for e in events {
        match (cloud, e.kind.as_str()) {
            ("gcp", "machine_type_page") => {
                // Keyed by every zone the project can see, with or without a match.
                for (scope, listing) in e.data["items"].as_object().into_iter().flatten() {
                    let Some((zone, region)) = scope
                        .strip_prefix("zones/")
                        .and_then(|zone| Some((zone, zone.rsplit_once('-')?.0)))
                    else {
                        continue;
                    };
                    inventory.readable.insert(region.to_ascii_lowercase());
                    inventory.readable.insert(zone.to_ascii_lowercase());
                    for machine in listing["machineTypes"].as_array().into_iter().flatten() {
                        let name = normalize::text(machine, "name");
                        inventory.list(name, region, true);
                        inventory.list(name, zone, true);
                    }
                }
            }
            ("azure", "resource_sku_page") => {
                // A region where the subscription can use no VM size is not
                // readable for this account.
                if e.data["unrestricted_virtual_machine_skus"]
                    .as_u64()
                    .unwrap_or(0)
                    > 0
                {
                    inventory.readable.insert(e.scope.to_ascii_lowercase());
                }
                for sku in e.data["value"].as_array().into_iter().flatten() {
                    for location in sku["locations"].as_array().into_iter().flatten() {
                        let location = location.as_str().unwrap_or("");
                        // This subscription can't use the size in that region.
                        let restricted =
                            sku["restrictions"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .any(|r| {
                                    r["type"] == "Location"
                                        && r["values"].as_array().is_none_or(|places| {
                                            places.iter().any(|p| {
                                                p.as_str().is_some_and(|p| {
                                                    p.eq_ignore_ascii_case(location)
                                                })
                                            })
                                        })
                                });
                        inventory.list(normalize::text(sku, "name"), location, !restricted);
                    }
                }
            }
            ("aws", "instance_type_offering_page") => {
                inventory.readable.insert(e.scope.to_ascii_lowercase());
                for machine in crate::providers::aws::xml_values(
                    normalize::text(&e.data, "xml"),
                    "instanceType",
                )? {
                    inventory.list(&machine, &e.scope, true);
                }
            }
            _ => continue,
        }
    }
    Ok((cloud != "nebius").then_some(inventory))
}

/// A GCP GPU machine type priced in one region and market.
pub(crate) struct GcpOffer<'a> {
    pub(crate) machine_type: &'a str,
    pub(crate) gpu_model: gpu::GpuType,
    pub(crate) gpu_count: u32,
    pub(crate) region: &'a str,
    pub(crate) spot: bool,
    pub(crate) usd_per_hour: Decimal,
    /// The region's zones whose list includes the machine.
    pub(crate) zones: BTreeSet<&'a str>,
}

/// Prices every GPU machine type GCP's inventory lists, in each region with a
/// standard rate for its GPU, from the same CPU, RAM, GPU and bundled Local SSD
/// rates as the SkyPilot export, and keeps those the project can launch there.
/// `regions` narrows the regions; empty means all. `excluded` counts what is
/// left out, by reason.
pub(crate) fn gcp_offers<'a>(
    events: &'a [Event],
    selectors: &[GpuSelector],
    spot: Option<bool>,
    regions: &[String],
    excluded: &mut BTreeMap<String, usize>,
) -> Result<Vec<GcpOffer<'a>>> {
    let inventory = inventory("gcp", events)?.unwrap_or_default();
    // The machine types come from the list, so without a readable zone there
    // would be nothing to price.
    if inventory.readable.is_empty() {
        return Err(unreadable("gcp").into());
    }
    // The inventory lists each machine type once per zone.
    let mut machines = BTreeMap::new();
    let mut zones: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
    for e in events.iter().filter(|e| e.kind == "machine_type_page") {
        for (scope, listing) in e.data["items"].as_object().into_iter().flatten() {
            for machine in listing["machineTypes"].as_array().into_iter().flatten() {
                let name = normalize::text(machine, "name");
                machines.entry(name).or_insert(machine);
                if let Some(zone) = scope.strip_prefix("zones/")
                    && let Some((region, _)) = zone.rsplit_once('-')
                {
                    zones.entry((name, region)).or_default().insert(zone);
                }
            }
        }
    }
    let mut offers = Vec::new();
    for (name, machine) in machines {
        let accelerators = machine["accelerators"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let Some(kind) = accelerators
            .first()
            .map(|a| normalize::text(a, "guestAcceleratorType"))
        else {
            continue;
        };
        // TPU machine types list their TPUs as accelerators.
        if kind.starts_with("ct") || kind.starts_with("tpu") {
            continue;
        }
        let model = gpu::gcp_accelerator(kind);
        let count = accelerators[0]["guestAcceleratorCount"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0);
        if model.is_some_and(|m| !gpu::matches_selection(selectors, m.name(), count)) {
            continue;
        }
        let capacity_blocks_only =
            normalize::GCP_CAPACITY_BLOCKS_ONLY.contains(&name.split('-').next().unwrap_or(""));
        // Machines with a fraction of a GPU are out of scope, as on AWS and
        // Azure. G4 lists its 1/8, 1/4 and 1/2 GPU machines as one GPU;
        // only the description tells them apart.
        if normalize::text(machine, "description")
            .split_whitespace()
            .any(|word| {
                word.split_once('/')
                    .is_some_and(|(a, b)| a.parse::<u32>().is_ok() && b.parse::<u32>().is_ok())
            })
        {
            continue;
        }
        let Some((family, model)) = GcpFamily::of(name)
            .zip(model)
            .filter(|_| accelerators.len() == 1 && count > 0 && !capacity_blocks_only)
        else {
            let reason = if capacity_blocks_only {
                "capacity_blocks_only"
            } else {
                "no_price_rule"
            };
            let family: Vec<_> = name.split('-').take(2).collect();
            *excluded
                .entry(format!("{reason} {}", family.join("-")))
                .or_insert(0) += 1;
            continue;
        };
        let spec = GcpMachine {
            name,
            cpus: machine["guestCpus"]
                .as_u64()
                .with_context(|| format!("GCP machine type {name} lists no vCPUs"))?
                .into(),
            memory_gib: Decimal::from(
                machine["memoryMb"]
                    .as_u64()
                    .with_context(|| format!("GCP machine type {name} lists no memory"))?,
            ) / Decimal::from(1024),
            gpus: count,
            local_ssd_partitions: machine["bundledLocalSsds"]["partitionCount"]
                .as_u64()
                .map_or(0, |n| n as u32),
        };
        for market in [true, false] {
            if spot.is_some_and(|s| s != market) || !family.sells(market, count) {
                continue;
            }
            // Only regions with a standard rate for this GPU in this market;
            // others are not missing prices.
            let priced: BTreeSet<&str> = events
                .iter()
                .filter(|e| e.kind == "sku_page")
                .flat_map(|e| e.data["skus"].as_array().into_iter().flatten())
                .filter(|sku| family.gpu_sku(sku, market))
                .flat_map(|sku| sku["serviceRegions"].as_array().into_iter().flatten())
                .filter_map(Value::as_str)
                .filter(|r| regions.is_empty() || regions.iter().any(|wanted| wanted == r))
                .collect();
            for region in priced {
                if let Some(reason) = inventory.check(name, region) {
                    *excluded.entry(reason.into()).or_insert(0) += 1;
                    continue;
                }
                let Some(price) = gcp_machine_price(events, &spec, region, market) else {
                    *excluded
                        .entry("missing_or_ambiguous_price".into())
                        .or_insert(0) += 1;
                    continue;
                };
                offers.push(GcpOffer {
                    machine_type: name,
                    gpu_model: model,
                    gpu_count: count,
                    region,
                    spot: market,
                    usd_per_hour: price,
                    zones: zones.get(&(name, region)).cloned().unwrap_or_default(),
                });
            }
        }
    }
    Ok(offers)
}

pub fn build(events: &[Event], query: &Query, started: DateTime<Utc>) -> Result<Prices> {
    ensure!(
        events.last().is_some_and(|e| e.kind == "run_finished"
            && e.data
                .as_array()
                .is_some_and(|outcomes| outcomes.iter().all(|o| o["status"] == "complete"))),
        "prices require a fully completed catalog run"
    );
    ensure!(
        !query.selectors.is_empty(),
        "prices require explicit GPU selectors"
    );
    let types: Vec<String> = query.selectors.iter().map(|s| (*s).into()).collect();
    let clouds: BTreeSet<_> = events
        .iter()
        .filter(|e| e.kind == "provider_started")
        .map(|e| e.provider.as_str())
        .collect();
    let mut rows = Vec::new();
    let mut excluded = BTreeMap::new();
    for cloud in clouds {
        let cloud_events: Vec<Event> = events
            .iter()
            .filter(|e| e.provider == cloud)
            .cloned()
            .collect();
        // Azure lists its inventory only for regions with retail prices.
        let no_azure_prices = cloud == "azure"
            && !cloud_events.iter().any(|e| {
                e.kind == "retail_page" && e.data["Items"].as_array().is_some_and(|i| !i.is_empty())
            });
        // Usable runs, and GCP in every run, list an inventory; a missing one is a bug.
        ensure!(
            (query.price_list_only && cloud != "gcp")
                || no_azure_prices
                || !matches!(cloud, "gcp" | "azure")
                || cloud_events.iter().any(|e| {
                    matches!(e.kind.as_str(), "machine_type_page" | "resource_sku_page")
                }),
            "the {cloud} run has no machine inventory"
        );
        if cloud == "gcp" {
            let mut reasons = BTreeMap::new();
            for offer in gcp_offers(
                &cloud_events,
                &query.selectors,
                query.spot,
                &[],
                &mut reasons,
            )? {
                rows.push(Row {
                    provider: "gcp".into(),
                    region: offer.region.into(),
                    zone: None,
                    zone_id: None,
                    project_id: None,
                    machine_type: offer.machine_type.into(),
                    gpu_model: offer.gpu_model.name().into(),
                    gpu_count: offer.gpu_count,
                    spot: offer.spot,
                    usd_per_hour: offer.usd_per_hour,
                    usd_per_gpu_hour: offer.usd_per_hour / Decimal::from(offer.gpu_count),
                    observed_at: started,
                    excludes: ["additional_disks", "network", "ip_addresses"]
                        .map(String::from)
                        .into(),
                });
            }
            for (reason, count) in reasons {
                *excluded.entry(format!("gcp {reason}")).or_insert(0) += count;
            }
            continue;
        }
        let projects: Vec<String> = if query.nebius_projects.is_empty() {
            cloud_events
                .iter()
                .filter(|e| e.kind == "project_page")
                .flat_map(|e| e.data["items"].as_array().into_iter().flatten())
                .filter_map(|p| p["metadata"]["id"].as_str())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(String::from)
                .collect()
        } else {
            query.nebius_projects.clone()
        };
        // Deserialized so that unset fields keep the service's defaults.
        let source: Source = serde_json::from_value(json!({
            "id": "cli",
            "scope": "cli",
            "provider": cloud,
            "types": types,
            "projects": projects,
            "price_list_only": query.price_list_only,
        }))?;
        let normalized = offering::build(&source, &cloud_events, started)?;
        for (reason, count) in normalized.excluded {
            *excluded.entry(format!("{cloud} {reason}")).or_insert(0) += count;
        }
        rows.extend(normalized.offerings.into_iter().map(|o| Row {
            provider: o.key.provider,
            region: o.key.region,
            zone: o.key.zone,
            zone_id: o.zone_id,
            project_id: o.key.project_id,
            machine_type: o.key.machine_type,
            gpu_model: o.gpu_model,
            gpu_count: o.key.gpu_count,
            spot: o.key.spot,
            usd_per_hour: o.usd_per_hour,
            usd_per_gpu_hour: o.usd_per_hour / Decimal::from(o.key.gpu_count),
            observed_at: o.observed_at,
            excludes: o.excluded,
        }));
    }
    rows.retain(|r| {
        query.spot.is_none_or(|spot| r.spot == spot)
            && (query.regions.is_empty() || query.regions.contains(&r.region))
            && query
                .max_gpu_hour
                .is_none_or(|max| r.usd_per_gpu_hour <= max)
    });
    rows.sort_by_cached_key(|r| {
        (
            r.usd_per_gpu_hour,
            r.usd_per_hour,
            r.provider.clone(),
            r.region.clone(),
            r.zone.clone(),
            r.zone_id.clone(),
            r.machine_type.clone(),
            r.spot,
        )
    });
    if query.distinct_table_lines {
        rows.dedup_by_key(|r| table_cells(r));
    }
    let matched = rows.len();
    rows.truncate(query.limit.unwrap_or(matched));
    Ok(Prices {
        rows,
        matched,
        excluded,
    })
}

/// A row as the table prints it: no Nebius project, prices rounded to four places.
fn table_cells(r: &Row) -> [String; 9] {
    [
        r.provider.clone(),
        r.region.clone(),
        r.zone.clone().unwrap_or_else(|| "-".into()),
        r.machine_type.clone(),
        r.gpu_model.clone(),
        r.gpu_count.to_string(),
        if r.spot { "spot" } else { "on-demand" }.into(),
        format!("{:.4}", r.usd_per_hour.round_dp(4)),
        format!("{:.4}", r.usd_per_gpu_hour.round_dp(4)),
    ]
}

/// Tables round to four decimal places; JSON and CSV keep exact decimal strings.
pub async fn write(rows: &[Row], format: Format, mut out: impl AsyncWrite + Unpin) -> Result<()> {
    match format {
        Format::Json => {
            let mut text = serde_json::to_vec_pretty(rows)?;
            text.push(b'\n');
            out.write_all(&text).await?;
        }
        Format::Csv => {
            let mut csv = csv_async::AsyncWriter::from_writer(&mut out);
            csv.write_record(FIELDS).await?;
            for row in rows {
                let value = serde_json::to_value(row)?;
                csv.write_record(FIELDS.map(|field| {
                    match &value[field] {
                        Value::Null => String::new(),
                        Value::String(s) => s.clone(),
                        Value::Array(items) => items
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(";"),
                        other => other.to_string(),
                    }
                }))
                .await?;
            }
            csv.flush().await?;
        }
        Format::Table => {
            let header = [
                "PROVIDER",
                "REGION",
                "ZONE",
                "MACHINE TYPE",
                "GPU",
                "COUNT",
                "MARKET",
                "USD/HOUR",
                "USD/GPU-HOUR",
            ];
            let lines: Vec<[String; 9]> = std::iter::once(header.map(String::from))
                .chain(rows.iter().map(table_cells))
                .collect();
            let mut widths = [0; 9];
            for line in &lines {
                for (width, cell) in widths.iter_mut().zip(line) {
                    *width = (*width).max(cell.len());
                }
            }
            let mut text = String::new();
            for line in &lines {
                let cells: Vec<_> = line
                    .iter()
                    .zip(widths)
                    .enumerate()
                    .map(|(i, (cell, width))| {
                        // Counts and prices are right-aligned.
                        if matches!(i, 5 | 7 | 8) {
                            format!("{cell:>width$}")
                        } else {
                            format!("{cell:<width$}")
                        }
                    })
                    .collect();
                text.push_str(cells.join("  ").trim_end());
                text.push('\n');
            }
            out.write_all(text.as_bytes()).await?;
        }
    }
    out.flush().await?;
    Ok(())
}
