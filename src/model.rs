use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Selection {
    #[default]
    All,
    #[value(alias = "gpus")]
    Gpu,
}

/// The purchase markets a collection covers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Market {
    Spot,
    OnDemand,
    #[default]
    Both,
}
impl Market {
    pub fn includes(self, spot: bool) -> bool {
        match self {
            Market::Spot => spot,
            Market::OnDemand => !spot,
            Market::Both => true,
        }
    }
}

/// Each line stands alone. Raw provider fields and price strings are preserved.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub schema_version: u32,
    pub selection: Selection,
    pub types: Vec<crate::gpu::GpuType>,
    #[serde(default)]
    pub gpu_selectors: Vec<crate::gpu::GpuSelector>,
    pub run_id: String,
    pub provider: String,
    pub kind: String,
    pub scope: String,
    pub fetched_at: DateTime<Utc>,
    pub source: String,
    pub data: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub provider: String,
    pub status: String,
    pub events: u64,
    pub errors: u64,
    pub elapsed_ms: u128,
}
