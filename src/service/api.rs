use super::{
    Published, State,
    offering::{Component, Lookup, Offering},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Query, State as AxumState},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    sync::{Arc, atomic::Ordering},
};
use tower_http::compression::{CompressionLayer, CompressionLevel, predicate::SizeAbove};

type ApiResult = Result<Json<Value>, StatusCode>;
fn authorize(state: &State, headers: &HeaderMap, scope: &str) -> Result<(), StatusCode> {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
    let (_, scopes) = state
        .clients
        .iter()
        .find(|(hash, _)| *hash == digest)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if !scopes.iter().any(|s| s == scope) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}
pub fn router(state: State) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok\n" }))
        .route("/readyz", get(ready))
        .route("/metrics", get(metrics))
        .route("/v1/status", get(status))
        .route("/v1/offerings", get(offerings))
        .route("/v1/quotes", post(quotes))
        .layer(DefaultBodyLimit::max(QUOTE_BODY_LIMIT))
        .layer(
            CompressionLayer::new()
                .quality(CompressionLevel::Precise(COMPRESSION_LEVEL))
                .compress_when(SizeAbove::new(COMPRESS_ABOVE_BYTES)),
        )
        .with_state(state)
}
/// Responses over 4 KiB are gzipped for clients that accept it. Level 1
/// shrinks a 5,000-key ranking elevenfold for about a fifth more CPU than
/// serializing it. Higher levels cost more CPU than they save in bandwidth on a
/// small instance. Single-key lookups are sent as they are.
const COMPRESSION_LEVEL: i32 = 1;
const COMPRESS_ABOVE_BYTES: u16 = 4096;
/// One request can price a 5,000-candidate ranking, the same as one page of
/// `/v1/offerings`.
const MAX_QUOTE_KEYS: usize = 5000;
/// A GCP key, the largest, serializes to about 590 bytes, so 5,000 keys need
/// about 3 MB. 4 MiB leaves room for whitespace and longer component lists.
const QUOTE_BODY_LIMIT: usize = 4 * 1024 * 1024;
/// Handlers copy the map of shared snapshots and release the lock before any
/// work, so a waiting publish never queues new requests behind slow readers.
async fn published(state: &State) -> BTreeMap<String, Arc<Published>> {
    state.snapshots.read().await.clone()
}
async fn ready(AxumState(state): AxumState<State>) -> StatusCode {
    // Readiness is used to verify deployments. A retained but expired generation
    // must not report success before any usable prices are available.
    let now = Utc::now();
    if published(&state).await.values().any(|published| {
        published
            .snapshot
            .data
            .offerings
            .iter()
            .any(|o| o.observed_at <= now && o.expires_at > now)
    }) {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}
#[derive(Deserialize)]
struct Scope {
    scope: String,
}
async fn status(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    Query(query): Query<Scope>,
) -> ApiResult {
    authorize(&state, &headers, &query.scope)?;
    let statuses = state.status.read().await.clone();
    let snapshots = published(&state).await;
    let now = Utc::now();
    let sources: Vec<_> = statuses
        .values()
        .filter(|s| s.scope == query.scope)
        .map(|s| {
            let snapshot = snapshots.get(&s.source).map(|p| &p.snapshot);
            json!({
                "refresh": s,
                "snapshot_id": snapshot.map(|s| &s.id),
                "observed_at": snapshot.map(|s| s.observed_at),
                "fresh_offerings": snapshot
                    .map(|s| {
                        s.data
                            .offerings
                            .iter()
                            .filter(|o| o.observed_at <= now && o.expires_at > now)
                            .count()
                    })
                    .unwrap_or(0),
                "exclusions": snapshot.map(|s| &s.data.excluded)
            })
        })
        .collect();
    Ok(Json(json!({"sources":sources})))
}
#[derive(Deserialize)]
struct Filter {
    scope: String,
    provider: Option<String>,
    gpu_model: Option<String>,
    gpu_count: Option<u32>,
    region: Option<String>,
    spot: Option<bool>,
    #[serde(default)]
    include_stale: bool,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
}
// Responses serialize straight from the published snapshots, which they borrow,
// so a large page or ranking never copies offerings into a JSON tree.
#[derive(Serialize)]
struct Offerings<'a> {
    currency: &'static str,
    unit: &'static str,
    snapshots: Vec<&'a str>,
    total: usize,
    items: Vec<Item<'a>>,
}
#[derive(Serialize)]
struct Item<'a> {
    offering: &'a Offering,
    snapshot_id: &'a str,
    fresh: bool,
}
async fn offerings(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    Query(query): Query<Filter>,
) -> Result<Response, StatusCode> {
    authorize(&state, &headers, &query.scope)?;
    let limit = query.limit.unwrap_or(500);
    if limit == 0 || limit > 5000 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let now = Utc::now();
    let snapshots = published(&state).await;
    let mut rows = vec![];
    let mut total = 0usize;
    let mut generations = vec![];
    for snapshot in snapshots
        .values()
        .map(|p| &p.snapshot)
        .filter(|s| s.scope == query.scope)
    {
        generations.push(snapshot.id.as_str());
        for offering in &snapshot.data.offerings {
            let key = &offering.key;
            if query.provider.as_ref().is_some_and(|v| v != &key.provider)
                || query
                    .gpu_model
                    .as_ref()
                    .is_some_and(|v| v != &offering.gpu_model)
                || query.gpu_count.is_some_and(|v| v != key.gpu_count)
                || query.region.as_ref().is_some_and(|v| v != &key.region)
                || query.spot.is_some_and(|v| v != key.spot)
            {
                continue;
            }
            let fresh = offering.observed_at <= now && offering.expires_at > now;
            if !query.include_stale && !fresh {
                continue;
            }
            if total >= query.offset && rows.len() < limit {
                rows.push(Item {
                    offering,
                    snapshot_id: &snapshot.id,
                    fresh,
                });
            }
            total += 1;
        }
    }
    Ok(Json(Offerings {
        currency: "USD",
        unit: "vm_hour",
        snapshots: generations,
        total,
        items: rows,
    })
    .into_response())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuoteRequest {
    scope: String,
    offerings: Vec<Lookup>,
}
#[derive(Serialize)]
struct Quotes<'a> {
    currency: &'static str,
    unit: &'static str,
    results: Vec<QuoteResult<'a>>,
}
#[derive(Serialize)]
struct QuoteResult<'a> {
    request: &'a Lookup,
    quote: Option<Quote<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot_id: Option<&'a str>,
    unavailable_reason: Option<&'static str>,
}
/// An offering as quoted: its key is the requested one, which can name the
/// zone or project differently from the stored key, with the offering's GPU
/// count.
#[derive(Serialize)]
struct Quote<'a> {
    key: QuotedKey<'a>,
    gpu_model: &'a str,
    zone_id: &'a Option<String>,
    usd_per_hour: &'a Decimal,
    observed_at: &'a DateTime<Utc>,
    expires_at: &'a DateTime<Utc>,
    source: &'a str,
    included: &'a [String],
    excluded: &'a [String],
}
#[derive(Serialize)]
struct QuotedKey<'a> {
    provider: &'a str,
    region: &'a str,
    zone: &'a Option<String>,
    machine_type: &'a str,
    gpu_count: u32,
    spot: bool,
    project_id: &'a Option<String>,
    gcp_price_components: &'a [Component],
}
impl<'a> Quote<'a> {
    fn new(lookup: &'a Lookup, offering: &'a Offering) -> Self {
        // Exhaustive, so a new key field cannot be left out of quotes.
        let Lookup {
            provider,
            region,
            zone,
            machine_type,
            gpu_count: _,
            spot,
            project_id,
            gcp_price_components,
        } = lookup;
        let key = QuotedKey {
            provider,
            region,
            zone,
            machine_type,
            gpu_count: offering.key.gpu_count,
            spot: *spot,
            project_id,
            gcp_price_components,
        };
        // Exhaustive, so a new offering field cannot be left out of quotes.
        let Offering {
            key: _,
            gpu_model,
            zone_id,
            usd_per_hour,
            observed_at,
            expires_at,
            source,
            included,
            excluded,
        } = offering;
        Self {
            key,
            gpu_model,
            zone_id,
            usd_per_hour,
            observed_at,
            expires_at,
            source,
            included,
            excluded,
        }
    }
}
async fn quotes(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    Json(request): Json<QuoteRequest>,
) -> Result<Response, StatusCode> {
    authorize(&state, &headers, &request.scope)?;
    if request.offerings.is_empty() || request.offerings.len() > MAX_QUOTE_KEYS {
        return Err(StatusCode::BAD_REQUEST);
    }
    let snapshots: Vec<_> = published(&state)
        .await
        .into_values()
        .filter(|p| p.snapshot.scope == request.scope)
        .collect();
    let now = Utc::now();
    let results = request
        .offerings
        .iter()
        .map(|key| {
            let mut matches = snapshots.iter().flat_map(|p| {
                p.candidates(key)
                    .filter(|o| o.matches(key))
                    .map(move |o| (&p.snapshot, o))
            });
            let unavailable = |reason| QuoteResult {
                request: key,
                quote: None,
                snapshot_id: None,
                unavailable_reason: Some(reason),
            };
            match (matches.next(), matches.next()) {
                (Some((snapshot, offering)), None)
                    if offering.observed_at <= now && offering.expires_at > now =>
                {
                    QuoteResult {
                        request: key,
                        quote: Some(Quote::new(key, offering)),
                        snapshot_id: Some(&snapshot.id),
                        unavailable_reason: None,
                    }
                }
                (Some(_), None) => unavailable("stale"),
                (None, _) => unavailable("not_found"),
                (Some(_), Some(_)) => unavailable("ambiguous"),
            }
        })
        .collect();
    Ok(Json(Quotes {
        currency: "USD",
        unit: "vm_hour",
        results,
    })
    .into_response())
}
async fn metrics(
    AxumState(state): AxumState<State>,
    headers: HeaderMap,
    Query(query): Query<Scope>,
) -> Response {
    if let Err(code) = authorize(&state, &headers, &query.scope) {
        return code.into_response();
    }
    let statuses = state.status.read().await.clone();
    let snapshots = published(&state).await;
    let mut body = String::from(
        "# TYPE scc_upstream_requests_total counter\n\
         # TYPE scc_upstream_backoffs_total counter\n\
         # TYPE scc_snapshot_age_seconds gauge\n\
         # TYPE scc_fresh_offerings gauge\n",
    );
    for (provider, http) in &state.budgets {
        body.push_str(&format!(
            "scc_upstream_requests_total{{provider=\"{provider}\"}} {}\n\
             scc_upstream_backoffs_total{{provider=\"{provider}\"}} {}\n",
            http.metrics.requests.load(Ordering::Relaxed),
            http.metrics.backoffs.load(Ordering::Relaxed)
        ));
    }
    let now = Utc::now();
    for status in statuses.values().filter(|s| s.scope == query.scope) {
        if let Some(snapshot) = snapshots.get(&status.source).map(|p| &p.snapshot) {
            body.push_str(&format!(
                "scc_snapshot_age_seconds{{source=\"{}\"}} {}\n\
                 scc_fresh_offerings{{source=\"{}\"}} {}\n",
                status.source,
                (now - snapshot.observed_at).num_seconds(),
                status.source,
                snapshot
                    .data
                    .offerings
                    .iter()
                    .filter(|o| o.observed_at <= now && o.expires_at > now)
                    .count()
            ));
        }
        body.push_str(&format!(
            "scc_refresh_failed{{source=\"{}\"}} {}\n",
            status.source,
            u8::from(status.last_error.is_some())
        ));
    }
    ([("content-type", "text/plain; version=0.0.4")], body).into_response()
}
