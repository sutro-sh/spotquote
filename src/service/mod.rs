mod api;
pub mod config;
pub mod offering;
pub mod store;

use crate::{
    CatalogService, InventoryUnreadable, Provider,
    http::Http,
    model::{Event, Selection},
};
use anyhow::{Context as _, Result, ensure};
pub use api::router;
use chrono::{DateTime, Utc};
use config::{Config, Source};
use offering::{Lookup, Normalized, Offering};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::future::IntoFuture;
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::Arc,
    time::Duration,
};
use store::Store;
use tokio::sync::{RwLock, watch};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: String,
    pub source: String,
    pub scope: String,
    pub fingerprint: String,
    pub observed_at: DateTime<Utc>,
    pub published_at: DateTime<Utc>,
    pub data: Normalized,
}
/// A published snapshot with its quote index. Handlers share it read-only and
/// release the snapshot map's lock before they read it.
pub struct Published {
    pub snapshot: Snapshot,
    index: HashMap<ExactKey, Vec<usize>>,
}
/// A hash of the key fields `Offering::matches` always compares exactly. It
/// borrows them, so a lookup allocates nothing; a collision only adds a
/// candidate that `matches` rejects.
type ExactKey = u64;
fn exact(provider: &str, region: &str, machine_type: &str, spot: bool) -> ExactKey {
    use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
    BuildHasherDefault::<DefaultHasher>::default().hash_one((provider, region, machine_type, spot))
}
impl Published {
    pub fn new(snapshot: Snapshot) -> Self {
        let mut index: HashMap<_, Vec<_>> = HashMap::new();
        for (position, offering) in snapshot.data.offerings.iter().enumerate() {
            index
                .entry(exact(
                    &offering.key.provider,
                    &offering.key.region,
                    &offering.key.machine_type,
                    offering.key.spot,
                ))
                .or_default()
                .push(position);
        }
        Self { snapshot, index }
    }
    /// The offerings that can match `key`. Callers still apply `matches`.
    fn candidates(&self, key: &Lookup) -> impl Iterator<Item = &Offering> {
        self.index
            .get(&exact(
                &key.provider,
                &key.region,
                &key.machine_type,
                key.spot,
            ))
            .into_iter()
            .flatten()
            .map(|&position| &self.snapshot.data.offerings[position])
    }
}
#[derive(Clone, Serialize)]
pub struct Status {
    pub source: String,
    pub scope: String,
    pub provider: String,
    pub refreshing: bool,
    pub last_success: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub next_refresh: Option<DateTime<Utc>>,
}
#[derive(Clone)]
pub struct State {
    pub store: Arc<Store>,
    pub snapshots: Arc<RwLock<BTreeMap<String, Arc<Published>>>>,
    pub status: Arc<RwLock<BTreeMap<String, Status>>>,
    pub budgets: BTreeMap<String, Http>,
    clients: Arc<Vec<([u8; 32], Vec<String>)>>,
}
fn load_clients(config: &Config) -> Result<Vec<([u8; 32], Vec<String>)>> {
    let mut clients = vec![];
    for client in &config.clients {
        let token = std::fs::read_to_string(&client.token_file)
            .context("cannot read catalog client token file")?;
        let token = token.trim();
        ensure!(
            token.len() >= 32 && token.bytes().all(|b| b.is_ascii_graphic()),
            "catalog tokens need at least 32 non-whitespace ASCII characters"
        );
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        ensure!(
            !clients.iter().any(|(hash, _)| hash == &digest),
            "duplicate client token"
        );
        clients.push((digest, client.scopes.clone()));
    }
    Ok(clients)
}

/// Validate the same schema and mounted client tokens as `serve`, without
/// opening the database, binding a listener or contacting a price source.
pub fn check_config(path: &Path) -> Result<()> {
    let config: Config = serde_json::from_slice(&std::fs::read(path)?)?;
    config.validate()?;
    load_clients(&config)?;
    warn_lapsing_quotes(&config);
    Ok(())
}

fn warn_lapsing_quotes(config: &Config) {
    for source in &config.sources {
        let needed = source.lapse_free_max_age();
        if source.max_age_seconds < needed {
            eprintln!(
                "catalog source={} warning: max_age_seconds {} is shorter than {needed} \
                 (max(refresh_seconds + 10% jitter, deadline_seconds) + deadline_seconds), \
                 so its quotes can expire before a slow collection publishes",
                source.id, source.max_age_seconds
            );
        }
    }
}

impl State {
    pub async fn open(config: &Config) -> Result<Self> {
        config.validate()?;
        let clients = load_clients(config)?;
        let store = Arc::new(Store::open(&config.database)?);
        let mut snapshots = BTreeMap::new();
        let mut status = BTreeMap::new();
        let mut budgets = BTreeMap::new();
        for source in &config.sources {
            let snapshot = store.load(&source.id, &source.fingerprint())?;
            status.insert(
                source.id.clone(),
                Status {
                    source: source.id.clone(),
                    scope: source.scope.clone(),
                    provider: source.provider.clone(),
                    refreshing: false,
                    last_success: snapshot.as_ref().map(|s| s.published_at),
                    last_error: None,
                    next_refresh: store.due(&source.id)?,
                },
            );
            if let Some(snapshot) = snapshot {
                snapshots.insert(source.id.clone(), Arc::new(Published::new(snapshot)));
            }
            if !budgets.contains_key(&source.provider) {
                // Deliberately conservative: all accounts share provider budgets in v1.
                budgets.insert(
                    source.provider.clone(),
                    Http::persistent(2, store.clone(), &source.provider).await?,
                );
            }
        }
        Ok(Self {
            store,
            snapshots: Arc::new(RwLock::new(snapshots)),
            status: Arc::new(RwLock::new(status)),
            budgets,
            clients: Arc::new(clients),
        })
    }
}

/// Collection is invoked only by the scheduler, never by an HTTP handler.
pub async fn refresh(state: &State, source: &Source, provider: Arc<dyn Provider>) -> Result<()> {
    let started = Utc::now();
    let selectors = source
        .types
        .iter()
        .map(|t| t.parse())
        .collect::<Result<Vec<crate::gpu::GpuSelector>, _>>()
        .map_err(anyhow::Error::msg)?;
    let service = CatalogService {
        selection: Selection::Gpu,
        types: selectors.iter().map(|s| s.model).collect(),
        gpu_selectors: selectors,
        providers: vec![provider],
        requests_per_second: Some(2),
        region_concurrency: 2,
        deadline: Duration::from_secs(source.deadline_seconds),
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Event>(4);
    let collect = async {
        let mut events = vec![];
        let mut bytes = 0usize;
        while let Some(event) = rx.recv().await {
            bytes += serde_json::to_vec(&event)?.len();
            ensure!(
                bytes <= 64 * 1024 * 1024 && events.len() < 100_000,
                "selected catalog exceeds collection memory budget"
            );
            events.push(event);
        }
        Ok::<_, anyhow::Error>(events)
    };
    let (outcomes, events) = tokio::try_join!(
        service.fetch_with_http(
            tx,
            Some(state.budgets[&source.provider].scoped_inventory_cache(source.fingerprint()))
        ),
        collect
    )?;
    if !(outcomes.len() == 1 && outcomes[0].status == "complete") {
        // Only spotquote's own advice on reading the machine lists is passed on.
        if let Some(message) = events
            .iter()
            .find(|e| e.kind == "error" && e.data["inventory_unreadable"] == true)
            .and_then(|e| e.data["message"].as_str())
        {
            return Err(InventoryUnreadable(message.into()).into());
        }
        anyhow::bail!("provider collection incomplete");
    }
    // Normalizing, indexing and the SQLite write run off the async workers that
    // serve requests. The lock is held only to swap in the result.
    let (store, owned) = (state.store.clone(), source.clone());
    let published = tokio::task::spawn_blocking(move || {
        let data = offering::build(&owned, &events, started)?;
        let snapshot = Snapshot {
            id: uuid::Uuid::new_v4().to_string(),
            source: owned.id.clone(),
            scope: owned.scope.clone(),
            fingerprint: owned.fingerprint(),
            observed_at: started,
            published_at: Utc::now(),
            data,
        };
        store.publish(&snapshot)?;
        Ok::<_, anyhow::Error>(Published::new(snapshot))
    })
    .await??;
    // The replaced generation is dropped after the write lock is released.
    let _replaced = state
        .snapshots
        .write()
        .await
        .insert(source.id.clone(), Arc::new(published));
    Ok(())
}

async fn schedule(state: State, source: Source, mut shutdown: watch::Receiver<bool>) -> Result<()> {
    let mut failures = 0u32;
    loop {
        let due = state.store.due(&source.id)?.unwrap_or_else(Utc::now);
        let delay = (due - Utc::now()).to_std().unwrap_or_default();
        tokio::select! {
            _ = tokio::time::sleep(delay) => (),
            _ = shutdown.changed() => return Ok(())
        }
        let started = Utc::now();
        // Persist before starting: a crash/restart cannot immediately repeat this scan.
        let next = started + chrono::Duration::seconds(source.refresh_seconds as i64);
        state.store.schedule(&source.id, next)?;
        {
            let mut statuses = state.status.write().await;
            let status = statuses.get_mut(&source.id).unwrap();
            status.refreshing = true;
            status.next_refresh = Some(next);
        }
        let result = tokio::select! {
            result = refresh(&state, &source, source.provider()) => result,
            _ = shutdown.changed() => return Ok(())
        };
        let unreadable = result
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<InventoryUnreadable>())
            .map(ToString::to_string);
        let succeeded = result.is_ok();
        failures = if succeeded { 0 } else { (failures + 1).min(6) };
        let jitter = rand::random_range(0..=(source.refresh_interval(failures) / 10));
        let now = Utc::now();
        let mut next =
            source.next_refresh(started, now, failures) + chrono::Duration::seconds(jitter as i64);
        if !succeeded {
            let observed = state
                .snapshots
                .read()
                .await
                .get(&source.id)
                .map(|published| published.snapshot.observed_at);
            if let Some(observed) = observed {
                let expires = observed + chrono::Duration::seconds(source.max_age_seconds as i64);
                next = source.retry_before_expiry(next, now, expires);
            }
        }
        state.store.schedule(&source.id, next)?;
        let mut statuses = state.status.write().await;
        let status = statuses.get_mut(&source.id).unwrap();
        status.refreshing = false;
        status.next_refresh = Some(next);
        if succeeded {
            status.last_success = Some(Utc::now());
            status.last_error = None;
        } else if let Some(fix) = unreadable {
            // spotquote wrote this message; it says how to fix the source.
            status.last_error = Some("inventory_unreadable".into());
            eprintln!("catalog source={} inventory_unreadable: {fix}", source.id);
        } else {
            // Provider errors are deliberately not echoed: source data and credentials stay private.
            status.last_error = Some("refresh_failed".into());
            eprintln!("catalog source={} refresh_failed", source.id);
        }
    }
}

pub async fn serve(path: &Path) -> Result<()> {
    let config: Config = serde_json::from_slice(&std::fs::read(path)?)?;
    let state = State::open(&config).await?;
    warn_lapsing_quotes(&config);
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    let (stop, _) = watch::channel(false);
    let mut tasks = futures::stream::FuturesUnordered::new();
    use futures::StreamExt;
    for source in config.sources {
        tasks.push(schedule(state.clone(), source, stop.subscribe()));
    }
    let mut signal = stop.subscribe();
    let server = axum::serve(listener, router(state))
        .with_graceful_shutdown(async move {
            let _ = signal.changed().await;
        })
        .into_future();
    tokio::pin!(server);
    let (result, server_finished) = tokio::select! {
        result = &mut server => (result.map_err(Into::into), true),
        _ = termination() => (Ok(()), false),
        result = tasks.next() => {
            (
                match result {
                    Some(Err(error)) => Err(error),
                    _ => Err(anyhow::anyhow!("catalog scheduler stopped unexpectedly")),
                },
                false,
            )
        }
    };
    stop.send_replace(true);
    drop(tasks);
    if !server_finished {
        // Stop collection immediately; give existing cached reads a bounded drain.
        let _ = tokio::time::timeout(Duration::from_secs(5), &mut server).await;
    }
    result
}
async fn termination() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler");
        tokio::select! { _=term.recv()=>(), _=tokio::signal::ctrl_c()=>() }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
