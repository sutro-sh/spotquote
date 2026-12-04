use crate::{Context, Provider};
use anyhow::Result;
use async_trait::async_trait;
use futures::{StreamExt, stream};
use serde_json::{Value, json};

pub struct Nebius {
    pub cli: String,
    pub profile: Option<String>,
    pub projects: Vec<String>,
}
const BASE: &str = "https://api.nebius.cloud";

#[async_trait]
impl Provider for Nebius {
    fn name(&self) -> &'static str {
        "nebius"
    }
    async fn fetch(&self, ctx: Context) -> Result<()> {
        let spot = super::pages(
            &ctx,
            &format!("{BASE}/billing/v1alpha1/spot-price?pageSize=100"),
            None,
            "spot_page",
            "global",
            "items",
            false,
        )
        .await;
        if let Err(error) = spot {
            ctx.failure("public_spot", &error).await?;
        }
        let token = match std::env::var("NEBIUS_IAM_TOKEN") {
            Ok(token) => token,
            Err(_) => {
                let mut args = vec![
                    "iam",
                    "get-access-token",
                    "--no-browser",
                    "--no-check-update",
                    "--no-progress",
                    "--auth-timeout",
                    "30s",
                ];
                if let Some(profile) = &self.profile {
                    args.extend(["--profile", profile]);
                }
                super::command(&self.cli, &args).await?.trim().to_owned()
            }
        };
        let mut projects = self.projects.clone();
        if projects.is_empty() {
            let tenants = super::pages(
                &ctx,
                &format!("{BASE}/iam/v2/tenants?pageSize=100"),
                Some(&token),
                "tenant_page",
                "account",
                "items",
                true,
            )
            .await?;
            for tenant in tenants {
                let id = tenant["metadata"]["id"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("tenant lacks ID"))?;
                let rows = super::pages(
                    &ctx,
                    &format!("{BASE}/iam/v2/projects?parentId={id}&pageSize=100"),
                    Some(&token),
                    "project_page",
                    id,
                    "items",
                    true,
                )
                .await?;
                for project in rows {
                    projects.push(
                        project["metadata"]["id"]
                            .as_str()
                            .ok_or_else(|| anyhow::anyhow!("project lacks ID"))?
                            .to_owned(),
                    );
                }
            }
        }
        // Explicit project selection needs the same geography evidence as discovery.
        for project in &self.projects {
            let url = format!("{BASE}/iam/v2/projects/{project}");
            let value = ctx.http.json(&url, Some(&token)).await?;
            anyhow::ensure!(
                value["metadata"]["id"].as_str() == Some(project),
                "Nebius project identity mismatch"
            );
            ctx.emit("project_page", project, &url, json!({"items":[value]}))
                .await?;
        }
        projects.sort();
        projects.dedup();
        anyhow::ensure!(
            !projects.is_empty(),
            "no Nebius projects available for full compute inventory and quotes"
        );
        ctx.emit(
            "coverage",
            "account",
            BASE,
            json!({
                "projects": projects,
                "quotes": "visible platform presets matching selection, on-demand and spot",
                "calculator_only": true
            }),
        )
        .await?;
        let results = stream::iter(projects)
            .map(|project| {
                let ctx = ctx.clone();
                let token = token.clone();
                async move {
                    let result = fetch_project(&ctx, &token, &project).await;
                    if let Err(error) = result {
                        ctx.failure(&project, &error).await?;
                    }
                    Ok::<_, anyhow::Error>(())
                }
            })
            .buffer_unordered(ctx.concurrency)
            .collect::<Vec<_>>()
            .await;
        for result in results {
            result?;
        }
        Ok(())
    }
}

async fn fetch_project(ctx: &Context, token: &str, project: &str) -> Result<()> {
    let platforms = super::pages(
        ctx,
        &format!("{BASE}/compute/v1/platforms?parentId={project}&pageSize=100"),
        Some(token),
        "platform_page",
        project,
        "items",
        true,
    )
    .await?;
    for platform in platforms {
        let name = platform["metadata"]["name"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("platform lacks name"))?;
        let presets = platform["spec"]["presets"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("platform lacks presets"))?;
        for preset in presets {
            if ctx.selection == crate::model::Selection::Gpu && !gpu_preset(preset) {
                continue;
            }
            let preset_name = preset["name"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("preset lacks name"))?;
            for spot in [false, true] {
                let scope = format!(
                    "{project}/{name}/{preset_name}/{}",
                    if spot { "spot" } else { "on_demand" }
                );
                let request = estimate_request(project, name, preset_name, spot);
                let url = format!("{BASE}/billing/v1/calculator/estimate-batch");
                // This POST calculates a quote; it does not create a VM.
                let response = ctx
                    .http
                    .send_allowing(
                        || {
                            Ok(ctx
                                .http
                                .client
                                .post(&url)
                                .bearer_auth(token)
                                .json(&request)
                                .build()?)
                        },
                        &[reqwest::StatusCode::BAD_REQUEST],
                    )
                    .await;
                match response {
                    Ok(response) => {
                        let status = response.status();
                        let data: Value = response
                            .json()
                            .await
                            .map_err(|_| anyhow::anyhow!("invalid calculator JSON"))?;
                        if !status.is_success() {
                            if quote_unavailable(&data) {
                                ctx.emit(
                                    "quote_unavailable",
                                    &scope,
                                    &url,
                                    json!({"request":request,"reason":"provider_has_no_sku"}),
                                )
                                .await?;
                            } else {
                                ctx.failure(
                                    &scope,
                                    &anyhow::anyhow!("calculator HTTP {}", status.as_u16()),
                                )
                                .await?;
                            }
                            continue;
                        }
                        ctx.emit(
                            "compute_quote",
                            &scope,
                            &url,
                            json!({"request":request,"response":data}),
                        )
                        .await?;
                    }
                    Err(error) => ctx.failure(&scope, &error).await?,
                }
            }
        }
    }
    Ok(())
}

pub fn gpu_preset(preset: &Value) -> bool {
    preset["resources"]["gpuCount"]
        .as_u64()
        .is_some_and(|count| count > 0)
}

pub fn quote_unavailable(error: &Value) -> bool {
    error["code"] == 3
        && error["message"]
            .as_str()
            .is_some_and(|message| message.ends_with("there is no SKU for the resource"))
}

pub fn estimate_request(project: &str, platform: &str, preset: &str, spot: bool) -> Value {
    let mut spec = json!({"resources":{"platform":platform,"preset":preset}});
    if spot {
        spec["preemptible"] = json!({"onPreemption":"STOP"});
        spec["followsSpotPrice"] = json!({});
    }
    json!({"currency":"usd", "resourceSpecs":[{"spec":{
        "@type":"type.googleapis.com/nebius.compute.v1.CreateInstanceRequest",
        "metadata":{"parentId":project}, "spec":spec
    }}]})
}
