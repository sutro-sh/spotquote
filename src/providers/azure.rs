use crate::{Context, InventoryUnreadable, Provider};
use anyhow::Result;
use async_trait::async_trait;
use futures::{StreamExt, stream};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};

pub struct Azure {
    /// Also list which priced VM sizes the subscription can use in each region
    /// (usable-only mode), which needs an Azure login. Retail prices alone need no
    /// credentials.
    pub inventory: Option<Account>,
}
pub struct Account {
    /// Azure CLI that issues the token.
    pub cli: String,
    /// [default: the Azure CLI's current subscription]
    pub subscription: Option<String>,
}
#[async_trait]
impl Provider for Azure {
    fn name(&self) -> &'static str {
        "azure"
    }
    async fn fetch(&self, ctx: Context) -> Result<()> {
        // Before the slow retail pages, so a missing login fails at once.
        let login = match &self.inventory {
            Some(account) => Some(login(account).await?),
            None => None,
        };
        let mut url = reqwest::Url::parse("https://prices.azure.com/api/retail/prices")?;
        url.query_pairs_mut()
            .append_pair(
                "$filter",
                &selector_filter(ctx.selection, &ctx.types, &ctx.gpu_selectors),
            )
            .append_pair("currencyCode", "'USD'")
            .append_pair("api-version", "2023-01-01-preview");
        ctx.emit(
            "coverage",
            "global",
            url.as_str(),
            serde_json::json!({
                "service": "Virtual Machines",
                "purchase_models": "all returned (spot, on-demand, reservations)",
                "operating_systems": "all",
                "inventory": "retail SKU attributes; subscription hardware inventory not included"
            }),
        )
        .await?;
        let items = super::pages(
            &ctx,
            url.as_str(),
            None,
            "retail_page",
            "global",
            "Items",
            self.inventory.is_some(),
        )
        .await?;
        if let Some((token, subscription)) = &login
            && let Err(error) = resource_skus(&ctx, token, subscription, &items).await
        {
            let error = InventoryUnreadable(format!(
                "Azure Resource SKUs list failed: {error}. Usable-only mode needs read access to \
                 the subscription (Microsoft.Compute/skus/read, which Reader includes); grant \
                 it, or use price-list mode (--price-list-only, or price_list_only on a serve \
                 source)."
            ));
            ctx.failure("resource-skus", &error.into()).await?;
        }
        Ok(())
    }
}

/// The Azure CLI's management token and subscription ID.
async fn login(account: &Account) -> Result<(String, String)> {
    let mut args = vec![
        "account",
        "get-access-token",
        "--resource",
        "https://management.azure.com/",
        "--output",
        "json",
    ];
    if let Some(subscription) = &account.subscription {
        args.extend(["--subscription", subscription]);
    }
    let Ok(login) = super::command(&account.cli, &args).await else {
        return Err(InventoryUnreadable(
            "Azure login unavailable, so spotquote can't read which VM sizes your \
             subscription can use. Run `az login`, or use price-list mode \
             (--price-list-only, or price_list_only on a serve source)."
                .into(),
        )
        .into());
    };
    let login: Value = serde_json::from_str(&login)
        .map_err(|_| anyhow::anyhow!("Azure CLI returned an unexpected token response"))?;
    let token = login["accessToken"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Azure CLI returned no access token"))?;
    let subscription = login["subscription"]
        .as_str()
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
        .ok_or_else(|| anyhow::anyhow!("Azure CLI returned no subscription"))?;
    Ok((token.into(), subscription.into()))
}

/// Lists, region by region, which priced VM sizes Azure offers and whether this
/// subscription can use them, from the Resource SKUs API. A region where the
/// subscription can use no VM size at all, such as a restricted-access or
/// government region, is not usable by this account.
async fn resource_skus(
    ctx: &Context,
    token: &str,
    subscription: &str,
    items: &[Value],
) -> Result<()> {
    let sizes: HashSet<String> = items
        .iter()
        .filter_map(|item| item["armSkuName"].as_str())
        .map(str::to_ascii_lowercase)
        .collect();
    let regions: BTreeSet<String> = items
        .iter()
        .filter_map(|item| item["armRegionName"].as_str())
        .map(str::to_ascii_lowercase)
        .filter(|r| !r.is_empty() && r.chars().all(|c| c.is_ascii_alphanumeric()))
        .collect();
    let base = format!(
        "https://management.azure.com/subscriptions/{subscription}/providers/Microsoft.Compute/skus"
    );
    let mut variant: Vec<&str> = sizes.iter().map(String::as_str).collect();
    variant.sort();
    let variant = variant.join(",");
    let results: Vec<Result<()>> = stream::iter(regions)
        .map(|region| {
            let (base, sizes, variant) = (&base, &sizes, &variant);
            async move {
                let mut url = reqwest::Url::parse(base)?;
                url.query_pairs_mut()
                    .append_pair("api-version", "2021-07-01")
                    .append_pair("$filter", &format!("location eq '{region}'"));
                let initial = url.to_string();
                let mut next = initial.clone();
                let mut seen = HashSet::new();
                loop {
                    anyhow::ensure!(seen.insert(next.clone()), "repeated Azure pagination link");
                    // Only the priced sizes are kept, also in the service's
                    // inventory cache. The counts record whether this
                    // subscription can use any VM size in the region.
                    let reduced = ctx
                        .http
                        .reduced_inventory(&next, Some(token), variant, |page| {
                            let vms: Vec<&Value> = page["value"]
                                .as_array()
                                .ok_or_else(|| anyhow::anyhow!("Azure SKU page missing value"))?
                                .iter()
                                .filter(|sku| sku["resourceType"] == "virtualMachines")
                                .collect();
                            let unrestricted = vms
                                .iter()
                                .filter(|sku| {
                                    !sku["restrictions"]
                                        .as_array()
                                        .into_iter()
                                        .flatten()
                                        .any(|r| r["type"] == "Location")
                                })
                                .count();
                            let priced: Vec<&Value> = vms
                                .iter()
                                .copied()
                                .filter(|sku| {
                                    sku["name"]
                                        .as_str()
                                        .is_some_and(|n| sizes.contains(&n.to_ascii_lowercase()))
                                })
                                .collect();
                            Ok(json!({
                                "page": {
                                    "value": priced,
                                    "virtual_machine_skus": vms.len(),
                                    "unrestricted_virtual_machine_skus": unrestricted,
                                },
                                "next": page["nextLink"],
                            }))
                        })
                        .await?;
                    ctx.emit(
                        "resource_sku_page",
                        &region,
                        "arm:Microsoft.Compute/skus",
                        reduced["page"].clone(),
                    )
                    .await?;
                    match reduced["next"].as_str().filter(|link| !link.is_empty()) {
                        Some(link) => next = crate::http::next_url(&initial, link)?,
                        None => return Ok(()),
                    }
                }
            }
        })
        .buffer_unordered(ctx.concurrency)
        .collect()
        .await;
    results.into_iter().collect()
}

pub fn retail_filter(selection: crate::model::Selection) -> String {
    let base = "serviceName eq 'Virtual Machines'";
    if selection == crate::model::Selection::All {
        return base.into();
    }
    // Azure's documented GPU families; NP is FPGA, not GPU.
    let families = ["NC", "ND", "NG", "NV"]
        .map(|family| format!("startswith(armSkuName, 'Standard_{family}')"));
    format!("{base} and ({})", families.join(" or "))
}

pub fn selected_filter(
    selection: crate::model::Selection,
    types: &[crate::gpu::GpuType],
) -> String {
    let base = retail_filter(selection);
    if types.is_empty() {
        return base;
    }
    let clauses: Vec<_> = types
        .iter()
        .map(|gpu| {
            let mut clause = format!("contains(armSkuName, '{}')", gpu.name());
            // Sizes whose names do not mention their GPU, such as Standard_NC6s_v3 (V100).
            for (name, _, _) in crate::gpu::AZURE_SHAPES
                .iter()
                .filter(|(name, model, _)| model == gpu && !name.contains(gpu.name()))
            {
                clause += &format!(" or armSkuName eq '{name}'");
            }
            format!("({clause})")
        })
        .collect();
    format!("{base} and ({})", clauses.join(" or "))
}

/// The retail filter for a GPU selection. The Retail Prices API rejects a filter
/// with more than 16 `or` conditions (HTTP 400), so a broad selection fetches
/// every GPU family's prices instead; rows are matched to the selection locally.
pub fn selector_filter(
    selection: crate::model::Selection,
    types: &[crate::gpu::GpuType],
    selectors: &[crate::gpu::GpuSelector],
) -> String {
    let filter = narrowed_filter(selection, types, selectors);
    if filter.matches(" or ").count() > 16 {
        retail_filter(selection)
    } else {
        filter
    }
}

fn narrowed_filter(
    selection: crate::model::Selection,
    types: &[crate::gpu::GpuType],
    selectors: &[crate::gpu::GpuSelector],
) -> String {
    if selectors.iter().all(|s| s.count.is_none()) {
        return selected_filter(selection, types);
    }
    let clauses: Vec<_> = selectors
        .iter()
        .map(|s| {
            if s.count.is_none() {
                let model = selected_filter(selection, &[s.model]);
                return format!("({model})");
            }
            let names: Vec<_> = crate::gpu::AZURE_SHAPES
                .iter()
                .filter(|(_, g, n)| *g == s.model && Some(*n) == s.count)
                .map(|(name, _, _)| format!("armSkuName eq '{name}'"))
                .collect();
            if names.is_empty() {
                "armSkuName eq '__scc_no_matching_gpu_shape__'".into()
            } else {
                format!("({})", names.join(" or "))
            }
        })
        .collect();
    format!(
        "{} and ({})",
        retail_filter(selection),
        clauses.join(" or ")
    )
}
