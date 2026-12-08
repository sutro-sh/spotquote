use crate::{Context, InventoryUnreadable, Provider};
use anyhow::{Result, bail};
use async_trait::async_trait;
use gcp_auth::TokenProvider;
use std::{collections::HashSet, path::PathBuf, sync::Arc};

pub struct Gcp {
    pub credentials: Option<PathBuf>,
    /// Also list where each machine type is offered (usable-only mode). This needs
    /// the Compute Engine API; the price catalog alone needs only billing access.
    pub inventory: bool,
    /// List only these machine types [default: every A and G family type].
    pub machine_types: Vec<String>,
    /// The project whose Compute Engine API lists machine types [default: the credential's].
    pub project: Option<String>,
}
#[async_trait]
impl Provider for Gcp {
    fn name(&self) -> &'static str {
        "gcp"
    }
    async fn fetch(&self, ctx: Context) -> Result<()> {
        let auth: Arc<dyn TokenProvider> = match &self.credentials {
            Some(path) => Arc::new(
                gcp_auth::CustomServiceAccount::from_file(path)
                    .map_err(|_| anyhow::anyhow!("GCP credential file could not be loaded"))?,
            ),
            None => gcp_auth::provider()
                .await
                .map_err(|_| anyhow::anyhow!("GCP application default credentials unavailable"))?,
        };
        // Keep Compute Engine and TPU catalogs, including every SKU family and
        // purchase model returned. Consumers can filter without losing fields.
        for (service, label) in [
            ("6F81-5844-456A", "compute-engine"),
            ("E000-3F24-B8AA", "tpu"),
        ] {
            if ctx.selection == crate::model::Selection::Gpu && label == "tpu" {
                continue;
            }
            let result: Result<()> = async {
                let base =
                    format!("https://cloudbilling.googleapis.com/v1/services/{service}/skus");
                let mut cursor = String::new();
                let mut seen = HashSet::new();
                loop {
                    anyhow::ensure!(
                        seen.insert(cursor.clone()),
                        "repeated GCP pagination cursor"
                    );
                    let token = auth
                        .token(&["https://www.googleapis.com/auth/cloud-billing.readonly"])
                        .await
                        .map_err(|_| anyhow::anyhow!("GCP token acquisition failed"))?;
                    let mut url = reqwest::Url::parse(&base)?;
                    url.query_pairs_mut()
                        .append_pair("currencyCode", "USD")
                        .append_pair("pageSize", "5000")
                        .append_pair("pageToken", &cursor);
                    let mut page = ctx.http.json(url.as_str(), Some(token.as_str())).await?;
                    if !page["skus"].is_array() {
                        bail!("GCP page missing skus");
                    }
                    cursor = page["nextPageToken"].as_str().unwrap_or("").to_owned();
                    if ctx.selection == crate::model::Selection::Gpu {
                        page["skus"]
                            .as_array_mut()
                            .unwrap()
                            .retain(|sku| selected_sku_for(sku, &ctx.types, &ctx.gpu_selectors));
                    }
                    ctx.emit("sku_page", label, &base, page).await?;
                    if cursor.is_empty() {
                        break;
                    }
                }
                Ok(())
            }
            .await;
            if let Err(error) = result {
                ctx.failure(label, &error).await?;
            }
        }
        if self.inventory
            && let Err(error) = machine_types(
                &ctx,
                auth.as_ref(),
                &self.machine_types,
                self.project.as_deref(),
            )
            .await
        {
            ctx.failure("compute", &error).await?;
        }
        Ok(())
    }
}

/// Lists the zones that offer each machine type of the accelerator-optimized (A)
/// and graphics (G) families, which hold every GPU machine type, or only `names`.
/// The aggregated list names every zone the project can see, including zones
/// without a match, so a visible zone that lacks a machine type is evidence that
/// GCP does not offer it there.
async fn machine_types(
    ctx: &Context,
    auth: &dyn TokenProvider,
    names: &[String],
    project: Option<&str>,
) -> Result<()> {
    let project = match project {
        Some(project) => project.to_owned(),
        None => auth
            .project_id()
            .await
            .map_err(|_| {
                InventoryUnreadable(
                    "GCP project unknown, so spotquote can't list machine types. Pass \
                     --gcp-project or set gcp_project in the config."
                        .into(),
                )
            })?
            .to_string(),
    };
    anyhow::ensure!(
        !project.is_empty()
            && project
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | ':' | '.')),
        "invalid GCP project ID"
    );
    let base = format!(
        "https://compute.googleapis.com/compute/v1/projects/{project}/aggregated/machineTypes"
    );
    anyhow::ensure!(
        names
            .iter()
            .flat_map(|name| name.bytes())
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "invalid GCP machine type"
    );
    let filter = if names.is_empty() {
        r#"name eq "(a[0-9]+x?|g[0-9]+)-.*""#.to_owned()
    } else {
        let names: std::collections::BTreeSet<_> = names.iter().map(String::as_str).collect();
        format!(
            r#"name eq "({})""#,
            names.into_iter().collect::<Vec<_>>().join("|")
        )
    };
    let mut cursor = String::new();
    let mut seen = HashSet::new();
    loop {
        anyhow::ensure!(
            seen.insert(cursor.clone()),
            "repeated GCP pagination cursor"
        );
        let token = auth
            .token(&["https://www.googleapis.com/auth/compute.readonly"])
            .await
            .map_err(|_| anyhow::anyhow!("GCP token acquisition failed"))?;
        let mut url = reqwest::Url::parse(&base)?;
        url.query_pairs_mut()
            .append_pair("filter", &filter)
            .append_pair("maxResults", "500")
            .append_pair("pageToken", &cursor);
        let page = ctx
            .http
            .json(url.as_str(), Some(token.as_str()))
            .await
            .map_err(|error| {
                InventoryUnreadable(format!(
                    "GCP Compute Engine API: {error}. Usable-only mode needs the API enabled in \
                     the project and compute.machineTypes.list (Compute Viewer includes it); \
                     grant it. A serve source with gcp_machines can set price_list_only \
                     instead."
                ))
            })?;
        if !page["items"].is_object() {
            bail!("GCP machine type page missing items");
        }
        cursor = page["nextPageToken"].as_str().unwrap_or("").to_owned();
        ctx.emit(
            "machine_type_page",
            "project",
            "compute:aggregated/machineTypes",
            page,
        )
        .await?;
        if cursor.is_empty() {
            return Ok(());
        }
    }
}

/// GPU pricing is component-based: keep CPU/RAM and local SSD needed by GPU VMs.
pub fn gpu_related_sku(sku: &serde_json::Value) -> bool {
    let group = sku["category"]["resourceGroup"].as_str().unwrap_or("");
    let description = sku["description"].as_str().unwrap_or("");
    if group == "GPU"
        || description.contains("GPU")
        || group == "LocalSSD"
        || group.starts_with("N1")
    {
        return true;
    }
    matches!(group, "CPU" | "RAM")
        && description.split_whitespace().any(|word| {
            word == "N1"
                || ((word.starts_with('A') || word.starts_with('G'))
                    && word.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
        })
}

pub fn selected_sku(sku: &serde_json::Value, types: &[crate::gpu::GpuType]) -> bool {
    if !gpu_related_sku(sku) {
        return false;
    }
    if types.is_empty() {
        return true;
    }
    let description = sku["description"].as_str().unwrap_or("");
    if crate::gpu::matches_text(types, description)
        || (types.contains(&crate::gpu::GpuType::RtxPro6000)
            && description.contains("RTX 6000 96GB"))
    {
        return true;
    }
    let group = sku["category"]["resourceGroup"].as_str().unwrap_or("");
    if group == "GPU" {
        return false;
    }
    // Common ancillary rates are shared; preserve them for downstream VM costing.
    if group == "LocalSSD" || description.contains("(GPU cost)") {
        return true;
    }
    if !matches!(group, "CPU" | "RAM") {
        return false;
    }
    description.split_whitespace().any(|word| {
        types.iter().any(|gpu| match gpu {
            crate::gpu::GpuType::A100 => matches!(word, "A2" | "A2Ultra"),
            crate::gpu::GpuType::H100 => {
                matches!(word, "A3" | "A3Mega" | "A3Plus" | "A3High" | "A3Edge")
            }
            crate::gpu::GpuType::H200 => word == "A3Ultra",
            crate::gpu::GpuType::L4 => word == "G2",
            crate::gpu::GpuType::RtxPro6000 => word == "G4",
            _ => false,
        })
    })
}

pub fn selected_sku_for(
    sku: &serde_json::Value,
    types: &[crate::gpu::GpuType],
    selectors: &[crate::gpu::GpuSelector],
) -> bool {
    if selectors.is_empty() {
        return selected_sku(sku, types);
    }
    selectors.iter().any(|selector| {
        if !selected_sku(sku, &[selector.model]) {
            return false;
        }
        let Some(count) = selector.count else {
            return true;
        };
        let description = sku["description"].as_str().unwrap_or("");
        match selector.model {
            crate::gpu::GpuType::H100 => {
                matches!(count, 1 | 2 | 4 | 8)
                    && (count == 8
                        || ["Mega", "Plus", "Edge"]
                            .iter()
                            .all(|eight_only| !description.contains(eight_only)))
            }
            crate::gpu::GpuType::H200 => count == 8,
            crate::gpu::GpuType::A100 => {
                matches!(count, 1 | 2 | 4 | 8 | 16)
                    && (count != 16
                        || (!description.contains("Ultra") && !description.contains("80GB")))
            }
            // One family each, so every count needs the same rates.
            crate::gpu::GpuType::B200
            | crate::gpu::GpuType::L4
            | crate::gpu::GpuType::RtxPro6000 => true,
            _ => false,
        }
    })
}
