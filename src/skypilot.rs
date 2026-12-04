//! Translate fresh provider prices into SkyPilot's ordered resource schema.
//! SkyPilot CSVs supply compatibility/specifications only; never their prices.
use crate::{
    gpu::{self, GpuSelector},
    model::Event,
};
use anyhow::{Context as _, Result, ensure};
use futures::TryStreamExt;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
};

use crate::normalize::{aws_prices, azure_prices, gcp_price, gcp_shape, nebius_prices};
use rust_decimal::{Decimal, prelude::ToPrimitive};

#[derive(Debug)]
pub struct Export {
    pub resources: Value,
    pub included: BTreeMap<String, usize>,
    pub excluded: BTreeMap<String, usize>,
}
/// Output is a resource dictionary, suitable for task.set_resources(json.load(...)).
pub async fn build(
    events: &[Event],
    catalog_dir: &Path,
    selectors: &[GpuSelector],
    max_gpu_hour: Option<f64>,
    spot_only: bool,
) -> Result<Export> {
    ensure!(
        events.last().is_some_and(|e| e.kind == "run_finished"
            && e.data
                .as_array()
                .is_some_and(|outcomes| outcomes.iter().all(|o| o["status"] == "complete"))),
        "SkyPilot export requires a fully completed catalog run"
    );
    let clouds: BTreeSet<_> = events
        .iter()
        .filter(|e| e.kind == "provider_started")
        .map(|e| e.provider.as_str())
        .collect();
    let prices = BTreeMap::from([
        ("aws", aws_prices(events)?),
        ("azure", azure_prices(events)),
        ("nebius", nebius_prices(events)),
    ]);
    let mut offers = Vec::new();
    let mut seen = BTreeSet::new();
    let mut excluded = BTreeMap::new();
    for cloud in clouds {
        let path = catalog_dir.join(cloud).join("vms.csv");
        let file = tokio::fs::File::open(&path).await.with_context(|| {
            format!("missing SkyPilot compatibility catalog: {}", path.display())
        })?;
        let mut reader = csv_async::AsyncReaderBuilder::new().create_deserializer(file);
        let rows: Vec<HashMap<String, String>> = reader.deserialize().try_collect().await?;
        for row in rows {
            let inst = row.get("InstanceType").map(String::as_str).unwrap_or("");
            if inst.is_empty() {
                continue;
            }
            let reg = row.get("Region").context("catalog missing Region")?;
            let zone = row
                .get("AvailabilityZone")
                .map(String::as_str)
                .unwrap_or("");
            let (model, count) = if cloud == "gcp" {
                let Some((_, g, n)) = gcp_shape(inst) else {
                    if inst.starts_with("a2-") || inst.starts_with("a3-") {
                        *excluded
                            .entry("gcp: unsupported component assembly".into())
                            .or_insert(0) += 1;
                    }
                    continue;
                };
                (g.to_owned(), n)
            } else if cloud == "azure" {
                let Some((g, n)) = gpu::azure_shape(inst) else {
                    continue;
                };
                (g.name().into(), n)
            } else {
                let model = row.get("AcceleratorName").cloned().unwrap_or_default();
                let Some(n) = row
                    .get("AcceleratorCount")
                    .and_then(|n| n.parse::<f64>().ok())
                    .filter(|n| n.is_finite() && *n >= 1.0 && n.fract() == 0.0)
                else {
                    continue;
                };
                let count = if cloud == "aws" {
                    gpu::aws_count(inst).unwrap_or(n as u32)
                } else if cloud == "nebius" {
                    inst.split_once('_')
                        .and_then(|(_, preset)| preset.split_once("gpu"))
                        .and_then(|(count, _)| count.parse().ok())
                        .unwrap_or(n as u32)
                } else {
                    n as u32
                };
                (model, count)
            };
            if !gpu::matches_selection(selectors, &model, count) {
                continue;
            }
            for spot in [true, false] {
                if spot_only && !spot {
                    continue;
                }
                let zone = if cloud == "gcp" || (cloud == "aws" && spot) {
                    zone
                } else {
                    ""
                };
                let key = (
                    cloud.to_owned(),
                    inst.to_owned(),
                    reg.clone(),
                    zone.to_owned(),
                    spot,
                );
                if !seen.insert(key.clone()) {
                    continue;
                }
                let price = if cloud == "gcp" {
                    gcp_price(events, &row, spot).map(|v| v.0)
                } else {
                    prices.get(cloud).and_then(|p| p.get(inst, reg, zone, spot))
                };
                let Some(price) = price else {
                    *excluded
                        .entry(format!("{cloud}: no unambiguous supported price"))
                        .or_insert(0) += 1;
                    continue;
                };
                let per_gpu = price / Decimal::from(count);
                if max_gpu_hour.is_some_and(|max| per_gpu.to_f64().is_some_and(|p| p > max)) {
                    *excluded
                        .entry(format!("{cloud}: above price ceiling"))
                        .or_insert(0) += 1;
                    continue;
                }
                let infra = if zone.is_empty() {
                    format!("{cloud}/{reg}")
                } else {
                    format!("{cloud}/{reg}/{zone}")
                };
                let mut resource = json!({"infra":infra,"instance_type":inst,"use_spot":spot});
                if cloud == "gcp" {
                    resource["accelerators"] = json!({(model.clone()):count});
                }
                offers.push((per_gpu, price, key, resource));
            }
        }
    }
    offers.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    ensure!(
        !offers.is_empty(),
        "no priced, compatible SkyPilot offerings match the selection; no placement file written"
    );
    let mut included = BTreeMap::new();
    for o in &offers {
        *included.entry(o.2.0.clone()).or_insert(0) += 1;
    }
    Ok(Export {
        resources: json!({"ordered":offers.into_iter().map(|o|o.3).collect::<Vec<_>>()}),
        included,
        excluded,
    })
}

pub fn write_new(path: &Path, resources: &Value) -> Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let temp = parent.join(format!(".spotquote-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)?;
        serde_json::to_writer_pretty(&mut f, resources)?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        std::fs::hard_link(&temp, path).with_context(|| {
            format!(
                "cannot publish {} (existing files are never overwritten)",
                path.display()
            )
        })?;
        Ok(())
    })();
    let _ = std::fs::remove_file(temp);
    result
}
