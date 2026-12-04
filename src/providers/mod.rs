pub mod aws;
pub mod aws_pricing;
pub mod azure;
pub mod gcp;
pub mod nebius;

use crate::Context;
use anyhow::{Result, bail};
use serde_json::Value;
use std::{collections::HashSet, time::Duration};

pub async fn command(program: &str, args: &[&str]) -> Result<String> {
    let output = tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new(program)
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("credential helper timed out"))?
    .map_err(|_| anyhow::anyhow!("credential helper unavailable"))?;
    if !output.status.success() {
        bail!("credential helper failed; configure the provider CLI or environment credentials");
    }
    String::from_utf8(output.stdout)
        .map_err(|_| anyhow::anyhow!("credential helper returned invalid UTF-8"))
}

/// Retain small inventory lists when requested; large price pages only stream.
pub async fn pages(
    ctx: &Context,
    initial: &str,
    token: Option<&str>,
    kind: &str,
    scope: &str,
    items_key: &str,
    retain: bool,
) -> Result<Vec<Value>> {
    let mut url = initial.to_owned();
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for _ in 0..10000 {
        if !seen.insert(url.clone()) {
            bail!("repeated pagination cursor");
        }
        let mut page = ctx.http.json(&url, token).await?;
        if ctx.selection == crate::model::Selection::Gpu
            && ctx.provider == "nebius"
            && let Some(rows) = page.get_mut(items_key).and_then(Value::as_array_mut)
        {
            match kind {
                "platform_page" => rows.retain(|p| {
                    (crate::gpu::matches_text(
                        &ctx.types,
                        p["metadata"]["name"].as_str().unwrap_or(""),
                    ) || crate::gpu::matches_text(
                        &ctx.types,
                        p["spec"]["humanReadableName"].as_str().unwrap_or(""),
                    )) && p["spec"]["presets"]
                        .as_array()
                        .is_some_and(|presets| presets.iter().any(nebius::gpu_preset))
                }),
                "spot_page" => rows.retain(|p| {
                    p["computeInstance"]["platform"].as_str().is_some_and(|s| {
                        s.starts_with("gpu-") && crate::gpu::matches_text(&ctx.types, s)
                    })
                }),
                _ => (),
            }
        }
        if ctx.provider == "nebius"
            && kind == "platform_page"
            && !ctx.gpu_selectors.is_empty()
            && let Some(rows) = page.get_mut(items_key).and_then(Value::as_array_mut)
        {
            for platform in rows.iter_mut() {
                let name = platform["metadata"]["name"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                if let Some(presets) = platform["spec"]["presets"].as_array_mut() {
                    presets.retain(|p| {
                        p["resources"]["gpuCount"].as_u64().is_some_and(|n| {
                            crate::gpu::matches_selection(&ctx.gpu_selectors, &name, n as u32)
                        })
                    });
                }
            }
            rows.retain(|p| {
                p["spec"]["presets"]
                    .as_array()
                    .is_some_and(|p| !p.is_empty())
            });
        }
        let rows = page
            .get(items_key)
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("provider page missing item array"))?;
        if retain {
            items.extend(rows.iter().cloned());
        }
        ctx.emit(kind, scope, initial, page.clone()).await?;
        if let Some(next) = page
            .get("NextPageLink")
            .or_else(|| page.get("nextLink"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            url = crate::http::next_url(initial, next)?;
        } else if let Some(next) = page
            .get("nextPageToken")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let mut next_url = reqwest::Url::parse(initial)?;
            next_url.query_pairs_mut().append_pair("pageToken", next);
            url = next_url.to_string();
        } else {
            return Ok(items);
        }
    }
    bail!("pagination exceeded 10000 pages")
}
