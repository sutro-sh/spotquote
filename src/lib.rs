pub mod gpu;
pub mod http;
pub mod model;
mod normalize;
pub mod prices;
pub mod providers;
pub mod service;
pub mod skypilot;

use anyhow::Result;
use async_trait::async_trait;
use chrono::Utc;
use futures::{FutureExt, StreamExt, stream};
use model::{Event, Outcome, Selection};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};

#[derive(Clone)]
pub struct Context {
    pub selection: Selection,
    pub types: Vec<gpu::GpuType>,
    pub gpu_selectors: Vec<crate::gpu::GpuSelector>,
    pub http: http::Http,
    pub provider: String,
    pub run_id: String,
    pub concurrency: usize,
    tx: mpsc::Sender<Event>,
    count: Arc<AtomicU64>,
    errors: Arc<AtomicU64>,
    abort: watch::Sender<bool>,
}
impl Context {
    pub async fn emit(&self, kind: &str, scope: &str, source: &str, data: Value) -> Result<()> {
        self.tx
            .send(Event {
                schema_version: 1,
                selection: self.selection,
                types: self.types.clone(),
                gpu_selectors: self.gpu_selectors.clone(),
                run_id: self.run_id.clone(),
                provider: self.provider.clone(),
                kind: kind.into(),
                scope: scope.into(),
                fetched_at: Utc::now(),
                source: source.into(),
                data,
            })
            .await
            .map_err(|_| anyhow::anyhow!("output closed"))?;
        self.count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    pub async fn failure(&self, scope: &str, error: &anyhow::Error) -> Result<()> {
        self.record_failure(scope, error).await?;
        Err(anyhow::anyhow!("{}", error))
    }

    async fn record_failure(&self, scope: &str, error: &anyhow::Error) -> Result<()> {
        self.errors.fetch_add(1, Ordering::Relaxed);
        let mut data = json!({"message":error.to_string()});
        if error.downcast_ref::<InventoryUnreadable>().is_some() {
            data["inventory_unreadable"] = true.into();
        }
        let result = self.emit("error", scope, "", data).await;
        self.abort.send_replace(true);
        result
    }
}

/// Usable-only mode can't read the machine lists that show what the account can
/// launch, such as without an Azure login or a permission. spotquote writes the
/// message, which says how to fix it and never quotes a provider response, so
/// `serve` logs it.
#[derive(Debug)]
pub struct InventoryUnreadable(pub String);
impl std::fmt::Display for InventoryUnreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for InventoryUnreadable {}

#[async_trait]
pub trait Provider: Send + Sync {
    fn name(&self) -> &'static str;
    async fn fetch(&self, ctx: Context) -> Result<()>;
}

/// Reusable service layer. Every provider starts together; the bounded channel
/// provides output backpressure without collecting entire catalogs in memory.
pub struct CatalogService {
    pub selection: Selection,
    pub types: Vec<gpu::GpuType>,
    pub gpu_selectors: Vec<crate::gpu::GpuSelector>,
    pub providers: Vec<Arc<dyn Provider>>,
    pub requests_per_second: Option<u32>,
    pub region_concurrency: usize,
    pub deadline: Duration,
}
impl CatalogService {
    pub async fn fetch(&self, tx: mpsc::Sender<Event>) -> Result<Vec<Outcome>> {
        self.fetch_with_http(tx, None).await
    }

    /// A long-lived caller supplies shared budgets; the CLI retains per-run budgets.
    pub async fn fetch_with_http(
        &self,
        tx: mpsc::Sender<Event>,
        shared_http: Option<http::Http>,
    ) -> Result<Vec<Outcome>> {
        anyhow::ensure!(
            self.requests_per_second != Some(0) && self.region_concurrency > 0,
            "limits must be positive"
        );
        let run_id = uuid::Uuid::new_v4().to_string();
        let (abort, _) = watch::channel(false);
        let contexts: Vec<_> = self
            .providers
            .iter()
            .map(|p| {
                Ok(Context {
                    selection: self.selection,
                    types: self.types.clone(),
                    gpu_selectors: self.gpu_selectors.clone(),
                    http: match &shared_http {
                        Some(http) => http.clone(),
                        None => http::Http::configured(self.requests_per_second)?,
                    },
                    provider: p.name().into(),
                    run_id: run_id.clone(),
                    concurrency: self.region_concurrency,
                    tx: tx.clone(),
                    count: Arc::new(AtomicU64::new(0)),
                    errors: Arc::new(AtomicU64::new(0)),
                    abort: abort.clone(),
                })
            })
            .collect::<Result<_>>()?;
        let outcomes = stream::iter(self.providers.clone().into_iter().zip(contexts))
            .map(|(p, ctx)| {
                async move {
                    let start = Instant::now();
                    ctx.emit("provider_started", "all", "", json!({})).await?;
                    let mut cancellation = ctx.abort.subscribe();
                    let result = tokio::select! {
                        biased;
                        _ = cancellation.wait_for(|cancelled| *cancelled) => None,
                        result = tokio::time::timeout(self.deadline, p.fetch(ctx.clone())) => {
                            Some(result)
                        }
                    };
                    let cancelled = result.is_none();
                    match result {
                        Some(Ok(Ok(()))) | None => (),
                        Some(Ok(Err(error))) => {
                            if ctx.errors.load(Ordering::Relaxed) == 0 {
                                ctx.record_failure("provider", &error).await?;
                            }
                        }
                        Some(Err(_)) => {
                            ctx.record_failure(
                                "provider",
                                &anyhow::anyhow!("provider deadline exceeded"),
                            )
                            .await?
                        }
                    }
                    let errors = ctx.errors.load(Ordering::Relaxed);
                    let outcome = Outcome {
                        provider: p.name().into(),
                        status: if errors > 0 {
                            "failed"
                        } else if cancelled {
                            "cancelled"
                        } else {
                            "complete"
                        }
                        .into(),
                        events: ctx.count.load(Ordering::Relaxed),
                        errors,
                        elapsed_ms: start.elapsed().as_millis(),
                    };
                    ctx.emit(
                        "provider_finished",
                        "all",
                        "",
                        serde_json::to_value(&outcome)?,
                    )
                    .await?;
                    Ok::<_, anyhow::Error>(outcome)
                }
                .boxed()
            })
            .buffer_unordered(self.providers.len().max(1))
            .collect::<Vec<_>>()
            .await;
        let outcomes: Vec<Outcome> = outcomes.into_iter().collect::<Result<_>>()?;
        tx.send(Event {
            schema_version: 1,
            selection: self.selection,
            types: self.types.clone(),
            gpu_selectors: self.gpu_selectors.clone(),
            run_id,
            provider: "all".into(),
            kind: "run_finished".into(),
            scope: "all".into(),
            fetched_at: Utc::now(),
            source: "".into(),
            data: serde_json::to_value(&outcomes)?,
        })
        .await
        .map_err(|_| anyhow::anyhow!("output closed"))?;
        Ok(outcomes)
    }
}
