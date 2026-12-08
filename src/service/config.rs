use super::offering::GcpMachine;
use crate::{Provider, model::Market, providers};
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use std::{collections::HashSet, net::SocketAddr, path::PathBuf, sync::Arc};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    pub database: PathBuf,
    pub clients: Vec<Client>,
    pub sources: Vec<Source>,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Client {
    pub token_file: PathBuf,
    pub scopes: Vec<String>,
}
// `remote = "Self"` makes the derived code inherent functions, which the trait
// impls below call after filling in the provider's timing defaults.
#[derive(Clone, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct Source {
    pub id: String,
    pub scope: String,
    pub provider: String,
    #[serde(default = "default_types")]
    pub types: Vec<String>,
    pub refresh_seconds: u64,
    pub max_age_seconds: u64,
    pub deadline_seconds: u64,
    #[serde(default)]
    pub regions: Vec<String>,
    #[serde(default)]
    pub projects: Vec<String>,
    pub profile: Option<String>,
    pub credentials: Option<PathBuf>,
    pub credential_helper: Option<String>,
    #[serde(default)]
    pub gcp_machines: Vec<GcpMachine>,
    /// The project whose Compute Engine API lists GCP machine types
    /// [default: the credential's]. Omitted from the fingerprint when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gcp_project: Option<String>,
    // Omitted from the fingerprint at its default, so existing sources keep
    // their published generations.
    #[serde(default, skip_serializing_if = "both_markets")]
    pub market: Market,
    /// Serve every priced machine without reading which ones the account can
    /// launch where, so only pricing credentials are needed. In the fingerprint
    /// only when true: existing sources keep their generations, and a generation
    /// is never restored for a source in the other mode.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub price_list_only: bool,
}
/// The `refresh_seconds`, `max_age_seconds` and `deadline_seconds` of a source
/// that omits them. Azure's retail API throttles, so Azure gets a longer
/// deadline and quote lifetime. docs/service.md explains the values.
fn timing_defaults(provider: &str) -> [(&'static str, u64); 3] {
    let (max_age, deadline) = if provider == "azure" {
        (3600, 600)
    } else {
        (900, 240)
    };
    [
        ("refresh_seconds", 120),
        ("max_age_seconds", max_age),
        ("deadline_seconds", deadline),
    ]
}
impl<'de> Deserialize<'de> for Source {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut source = Map::<String, Value>::deserialize(deserializer)?;
        let defaults = timing_defaults(
            source
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        );
        for (field, value) in defaults {
            source.entry(field).or_insert(value.into());
        }
        Source::deserialize(Value::Object(source)).map_err(serde::de::Error::custom)
    }
}
impl Serialize for Source {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Source::serialize(self, serializer)
    }
}
fn both_markets(market: &Market) -> bool {
    *market == Market::Both
}
fn default_types() -> Vec<String> {
    vec!["H100".into(), "A100".into(), "H200".into()]
}
fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}
impl Config {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.clients.is_empty() && !self.sources.is_empty(),
            "clients and sources are required"
        );
        let mut ids = HashSet::new();
        let mut ownership = HashSet::new();
        for source in &self.sources {
            ensure!(
                identifier(&source.id) && identifier(&source.scope),
                "invalid source/scope identifier"
            );
            ensure!(ids.insert(&source.id), "duplicate source ID");
            // One source owns each provider market within a scope, preventing
            // ambiguous generations.
            for spot in [true, false] {
                ensure!(
                    !source.market.includes(spot)
                        || ownership.insert((&source.scope, &source.provider, spot)),
                    "duplicate provider market in scope"
                );
            }
            ensure!(
                matches!(source.provider.as_str(), "aws" | "azure" | "gcp" | "nebius"),
                "unknown provider"
            );
            ensure!(
                source.refresh_seconds >= 30
                    && source.max_age_seconds > source.refresh_seconds
                    && source.max_age_seconds <= 86400,
                "invalid refresh/freshness policy"
            );
            ensure!(
                source.deadline_seconds > 0 && source.deadline_seconds <= 3600,
                "invalid collection deadline"
            );
            ensure!(
                !source.types.is_empty(),
                "service mode requires explicit GPU selectors"
            );
            for selector in &source.types {
                selector
                    .parse::<crate::gpu::GpuSelector>()
                    .map_err(anyhow::Error::msg)?;
            }
            if source.provider == "aws" {
                ensure!(
                    !source.regions.is_empty(),
                    "AWS service sources require explicit regions"
                );
            }
            if source.provider == "nebius" {
                ensure!(
                    !source.projects.is_empty(),
                    "Nebius service sources require explicit projects"
                );
            }
            for machine in &source.gcp_machines {
                machine.validate()?;
            }
            ensure!(
                source.gcp_project.is_none() || source.provider == "gcp",
                "gcp_project applies only to GCP sources"
            );
            ensure!(
                !source.price_list_only || source.provider != "nebius",
                "price_list_only does not apply to Nebius, which quotes only what each \
                 project's region offers"
            );
            ensure!(
                !source.price_list_only
                    || source.provider != "gcp"
                    || !source.gcp_machines.is_empty(),
                "a GCP source with price_list_only needs gcp_machines: GCP's price list has \
                 no machine shapes"
            );
        }
        for client in &self.clients {
            ensure!(!client.scopes.is_empty(), "client must have scopes");
            ensure!(
                client
                    .scopes
                    .iter()
                    .all(|scope| self.sources.iter().any(|s| &s.scope == scope)),
                "client references unknown scope"
            );
        }
        Ok(())
    }
}
impl Source {
    pub fn refresh_interval(&self, failures: u32) -> u64 {
        // When quotes outlive many refreshes, a failing source retries at least
        // every eighth of their lifetime (before the scheduler's jitter), so a
        // provider that recovers is collected again well before an hour-long
        // generation would otherwise lapse. Shorter-lived sources keep the
        // one-hour cap. Failure backoff may cap extra delay, never shorten the
        // configured cadence (sources may intentionally scan less than once an
        // hour).
        let retry = self.max_age_seconds / 8;
        let limit = if retry > self.refresh_seconds {
            retry.min(3600)
        } else {
            3600
        };
        self.refresh_seconds
            .saturating_mul(1u64 << failures.min(6))
            .min(self.refresh_seconds.max(limit))
    }

    /// When the next collection is due, before the scheduler's jitter. After a
    /// success the interval runs from the collection's start, so publishes keep
    /// a steady cadence however long collection takes. Failure backoff runs
    /// from the collection's end.
    pub fn next_refresh(
        &self,
        started: DateTime<Utc>,
        finished: DateTime<Utc>,
        failures: u32,
    ) -> DateTime<Utc> {
        let base = if failures == 0 { started } else { finished };
        base + chrono::Duration::seconds(self.refresh_interval(failures) as i64)
    }

    /// Brings a failed collection's retry forward when backoff would let the
    /// current quotes expire first: it then starts early enough that a
    /// collection running to its deadline still publishes before they expire.
    /// Once that time has passed, backoff applies unchanged, so this adds at
    /// most one attempt per generation.
    pub fn retry_before_expiry(
        &self,
        retry: DateTime<Utc>,
        now: DateTime<Utc>,
        expires: DateTime<Utc>,
    ) -> DateTime<Utc> {
        let latest = expires - chrono::Duration::seconds(self.deadline_seconds as i64);
        if latest > now {
            retry.min(latest)
        } else {
            retry
        }
    }

    /// The shortest quote lifetime that outlasts the gap between publishes
    /// while collections succeed. A collection starts one refresh interval
    /// (plus up to 10% jitter) after the previous one started, or when that one
    /// ends if it ran longer, and may run until its deadline.
    pub fn lapse_free_max_age(&self) -> u64 {
        let cadence = self.refresh_seconds + self.refresh_seconds / 10;
        cadence.max(self.deadline_seconds) + self.deadline_seconds
    }

    pub fn provider(&self) -> Arc<dyn Provider> {
        match self.provider.as_str() {
            "aws" => Arc::new(providers::aws::Aws {
                cli: self
                    .credential_helper
                    .clone()
                    .unwrap_or_else(|| "scc-aws-credentials".into()),
                profile: self.profile.clone(),
                regions: self.regions.clone(),
                market: self.market,
                price_list_only: self.price_list_only,
            }),
            // Retail prices need no credentials. In usable-only mode, an Azure CLI
            // login reads the Resource SKUs list.
            "azure" => Arc::new(providers::azure::Azure {
                inventory: (!self.price_list_only).then(|| providers::azure::Account {
                    cli: self
                        .credential_helper
                        .clone()
                        .unwrap_or_else(|| "az".into()),
                    subscription: None,
                }),
            }),
            // Without `gcp_machines`, the machines come from the inventory.
            "gcp" => Arc::new(providers::gcp::Gcp {
                credentials: self.credentials.clone(),
                inventory: !self.price_list_only,
                machine_types: self
                    .gcp_machines
                    .iter()
                    .map(|m| m.machine_type.clone())
                    .collect(),
                project: self.gcp_project.clone(),
            }),
            "nebius" => Arc::new(providers::nebius::Nebius {
                cli: self.credential_helper.clone().unwrap_or_else(|| {
                    if self.credentials.is_some() {
                        "scc-nebius-token".into()
                    } else {
                        "nebius".into()
                    }
                }),
                profile: self
                    .credentials
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .or(self.profile.clone()),
                projects: self.projects.clone(),
            }),
            _ => unreachable!("validated provider"),
        }
    }
    pub fn fingerprint(&self) -> String {
        use sha2::{Digest, Sha256};
        format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(self).expect("source serializes"))
        )
    }
}
