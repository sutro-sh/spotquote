use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use reqwest::{Client, Request, Response, StatusCode};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::Mutex,
    time::{Instant, sleep},
};

pub trait CooldownStore: Send + Sync {
    fn cooldown(&self, key: &str) -> Result<Option<DateTime<Utc>>>;
    fn set_cooldown(&self, key: &str, until: DateTime<Utc>) -> Result<()>;
    fn cached(&self, key: &str) -> Result<Option<String>>;
    fn cache(&self, key: &str, value: &str, until: DateTime<Utc>) -> Result<()>;
}
#[derive(Default)]
pub struct HttpMetrics {
    pub requests: AtomicU64,
    pub backoffs: AtomicU64,
}

/// Clones share rate limits and cooldowns. AWS gates follow endpoint quotas.
#[derive(Clone)]
pub struct Http {
    pub client: Client,
    gate: Arc<Mutex<Bucket>>,
    aws_gates: Arc<Mutex<HashMap<String, Arc<Mutex<Bucket>>>>>,
    override_rps: Option<u32>,
    persistence: Option<(Arc<dyn CooldownStore>, String)>,
    bucket_key: String,
    cache_scope: Option<String>,
    pub metrics: Arc<HttpMetrics>,
}

struct Bucket {
    tokens: f64,
    capacity: f64,
    rate: f64,
    ceiling: f64,
    updated: Instant,
}
impl Bucket {
    fn new(rate: u32, capacity: u32) -> Self {
        Self {
            tokens: capacity.into(),
            capacity: capacity.into(),
            rate: rate.into(),
            ceiling: rate.into(),
            updated: Instant::now(),
        }
    }
    fn delay(&mut self, now: Instant) -> Duration {
        if now < self.updated {
            return self.updated - now;
        }
        self.tokens =
            (self.tokens + (now - self.updated).as_secs_f64() * self.rate).min(self.capacity);
        self.updated = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Duration::ZERO
        } else {
            Duration::from_secs_f64((1.0 - self.tokens) / self.rate)
        }
    }
}

impl Http {
    pub fn new(rps: u32) -> Result<Self> {
        Self::configured(Some(rps))
    }

    pub fn configured(rps: Option<u32>) -> Result<Self> {
        anyhow::ensure!(rps != Some(0), "request rate must be positive");
        Ok(Self {
            client: Client::builder()
                .user_agent(concat!("spotquote/", env!("CARGO_PKG_VERSION")))
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(300))
                .build()?,
            gate: Arc::new(Mutex::new(Bucket::new(rps.unwrap_or(2), 1))),
            aws_gates: Arc::new(Mutex::new(HashMap::new())),
            override_rps: rps,
            persistence: None,
            bucket_key: "default".into(),
            cache_scope: None,
            metrics: Arc::new(HttpMetrics::default()),
        })
    }

    /// Service budgets survive collections and retain cooldowns across restarts.
    pub async fn persistent(
        rps: u32,
        store: Arc<dyn CooldownStore>,
        namespace: &str,
    ) -> Result<Self> {
        let mut http = Self::configured(Some(rps))?;
        http.persistence = Some((store, namespace.into()));
        let mut gate = http.gate.lock().await;
        http.restore(&mut gate, "default")?;
        drop(gate);
        Ok(http)
    }
    fn restore(&self, bucket: &mut Bucket, key: &str) -> Result<()> {
        if let Some((store, namespace)) = &self.persistence {
            bucket.tokens = 0.0;
            if let Some(until) = store.cooldown(&format!("{namespace}/{key}"))? {
                let delay = (until - Utc::now()).to_std().unwrap_or_default();
                bucket.updated = Instant::now() + delay;
            }
        }
        Ok(())
    }

    pub fn scoped_inventory_cache(&self, scope: String) -> Self {
        Self {
            cache_scope: Some(scope),
            ..self.clone()
        }
    }
    fn cache_key(&self, request: &Request) -> Option<String> {
        use sha2::{Digest, Sha256};
        let scope = self.cache_scope.as_ref()?;
        let mut hash = Sha256::new();
        hash.update(request.url().as_str());
        if let Some(body) = request.body().and_then(|b| b.as_bytes()) {
            hash.update(body);
        }
        Some(format!("{scope}/{:x}", hash.finalize()))
    }
    fn cached(&self, key: Option<&str>) -> Result<Option<String>> {
        match (&self.persistence, key) {
            (Some((store, _)), Some(key)) => store.cached(key),
            _ => Ok(None),
        }
    }
    fn cache(&self, key: Option<&str>, value: &str) -> Result<()> {
        if let (Some((store, _)), Some(key)) = (&self.persistence, key) {
            store.cache(key, value, Utc::now() + chrono::Duration::hours(24))?;
        }
        Ok(())
    }

    pub async fn for_aws(&self, service: &str, region: &str, action: &str) -> Result<Self> {
        let (rate, burst) = if service == "pricing" {
            (5, 10)
        } else {
            (20, 100)
        };
        let (rate, burst) = self
            .override_rps
            .map_or((rate, burst), |rps| (rps.min(rate), 1));
        let key = format!("{service}/{region}/{action}");
        let mut gates = self.aws_gates.lock().await;
        let gate = match gates.get(&key) {
            Some(gate) => gate.clone(),
            None => {
                let mut bucket = Bucket::new(rate, burst);
                self.restore(&mut bucket, &key)?;
                let gate = Arc::new(Mutex::new(bucket));
                gates.insert(key.clone(), gate.clone());
                gate
            }
        };
        Ok(Self {
            gate,
            bucket_key: key,
            ..self.clone()
        })
    }

    async fn pace(&self) {
        loop {
            let delay = self.gate.lock().await.delay(Instant::now());
            if delay.is_zero() {
                return;
            }
            sleep(delay).await;
        }
    }

    async fn backoff(&self, attempt: u32, retry_after: Option<Duration>) -> Result<()> {
        self.metrics.backoffs.fetch_add(1, Ordering::Relaxed);
        let delay = retry_after.unwrap_or_else(|| {
            Duration::from_millis((1u64 << attempt) * 500 + rand::random_range(0..250))
        });
        let mut gate = self.gate.lock().await;
        if let Some((store, namespace)) = &self.persistence {
            let until = Utc::now() + chrono::Duration::from_std(delay)?;
            store.set_cooldown(&format!("{namespace}/{}", self.bucket_key), until)?;
            gate.rate = (gate.rate * 0.5).max(0.1);
        }
        gate.tokens = 0.0;
        gate.updated = gate.updated.max(Instant::now() + delay);
        // Even a terminal attempt must retain the provider's requested cooldown.
        if attempt == 3 {
            bail!("request exhausted bounded retries");
        }
        if self.persistence.is_none() && delay > Duration::from_secs(120) {
            bail!("provider requested cooldown longer than 120 seconds");
        }
        Ok(())
    }
    async fn success(&self) {
        let mut gate = self.gate.lock().await;
        gate.rate = (gate.rate * 1.01).min(gate.ceiling);
    }

    /// AWS reports throttling in HTTP 400 JSON/XML as well as HTTP 429.
    /// Every retry is paced and signed again; authorization errors never retry.
    pub async fn aws_text<F>(&self, mut build: F, service: &str) -> Result<String>
    where
        F: FnMut() -> Result<Request>,
    {
        let action = self.bucket_key.rsplit('/').next().unwrap_or("");
        let key = if matches!(
            action,
            "DescribeRegions"
                | "DescribeAvailabilityZones"
                | "DescribeInstanceTypes"
                | "DescribeInstanceTypeOfferings"
                | "GetAttributeValues"
        ) {
            self.cache_key(&build()?)
        } else {
            None
        };
        if let Some(body) = self.cached(key.as_deref())? {
            return Ok(body);
        }
        for attempt in 0..4 {
            self.pace().await;
            self.metrics.requests.fetch_add(1, Ordering::Relaxed);
            let response = match self.client.execute(build()?).await {
                Ok(response) => response,
                Err(error) if error.is_connect() || error.is_timeout() => {
                    self.backoff(attempt, None).await?;
                    continue;
                }
                Err(_) => bail!("HTTP transport failed"),
            };
            let status = response.status();
            let retry_after = retry_after(
                response
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok()),
            );
            let body = match response.text().await {
                Ok(body) => body,
                Err(error) if error.is_timeout() => {
                    self.backoff(attempt, retry_after).await?;
                    continue;
                }
                Err(_) => bail!("AWS response body read failed"),
            };
            if status.is_success() {
                self.success().await;
                self.cache(key.as_deref(), &body)?;
                return Ok(body);
            }
            let code = if service == "pricing" {
                serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| {
                        v["__type"]
                            .as_str()
                            .map(|s| s.rsplit('#').next().unwrap_or(s).to_owned())
                    })
                    .unwrap_or_default()
            } else {
                crate::providers::aws::xml_values(&body, "Code")
                    .unwrap_or_default()
                    .into_iter()
                    .next()
                    .unwrap_or_default()
            };
            if code == "AccessDeniedException" && service == "pricing" {
                bail!(
                    "AWS Pricing permission denied; \
                     requires pricing:GetAttributeValues and pricing:GetProducts"
                );
            }
            if status == StatusCode::TOO_MANY_REQUESTS
                || status.is_server_error()
                || (status == StatusCode::BAD_REQUEST
                    && matches!(
                        code.as_str(),
                        "ThrottlingException" | "RequestLimitExceeded" | "Throttling"
                    ))
            {
                self.backoff(attempt, retry_after).await?;
                continue;
            }
            bail!("AWS {service} request failed (HTTP {})", status.as_u16());
        }
        unreachable!()
    }

    /// Rebuild on every attempt so credentials/signatures can be refreshed.
    pub async fn send<F>(&self, build: F) -> Result<Response>
    where
        F: FnMut() -> Result<Request>,
    {
        self.send_allowing(build, &[]).await
    }

    /// A provider can inspect an expected status without logging its body.
    pub async fn send_allowing<F>(&self, mut build: F, accepted: &[StatusCode]) -> Result<Response>
    where
        F: FnMut() -> Result<Request>,
    {
        for attempt in 0..4 {
            self.pace().await;
            self.metrics.requests.fetch_add(1, Ordering::Relaxed);
            let response = self.client.execute(build()?).await;
            let delay = match response {
                Ok(response)
                    if response.status().is_success() || accepted.contains(&response.status()) =>
                {
                    self.success().await;
                    return Ok(response);
                }
                Ok(response) => {
                    let status = response.status();
                    let delay = retry_after(
                        response
                            .headers()
                            .get("retry-after")
                            .and_then(|v| v.to_str().ok()),
                    );
                    if status != StatusCode::TOO_MANY_REQUESTS && !status.is_server_error() {
                        // Never print provider response bodies, URLs or auth headers.
                        bail!("HTTP {}", status.as_u16());
                    }
                    delay
                }
                Err(error) if error.is_connect() || error.is_timeout() => None,
                Err(_) => bail!("HTTP transport failed"),
            };
            self.backoff(attempt, delay).await?;
        }
        unreachable!()
    }

    pub async fn json(&self, url: &str, bearer: Option<&str>) -> Result<serde_json::Value> {
        let parsed = reqwest::Url::parse(url)?;
        let inventory = (parsed.host_str() == Some("api.nebius.cloud")
            && (parsed.path().starts_with("/iam/v2/projects/")
                || parsed.path() == "/compute/v1/platforms"))
            || (parsed.host_str() == Some("compute.googleapis.com")
                && parsed.path().ends_with("/aggregated/machineTypes"));
        let key = if inventory {
            self.cache_key(&self.client.get(url).build()?)
        } else {
            None
        };
        if let Some(body) = self.cached(key.as_deref())? {
            return Ok(serde_json::from_str(&body)?);
        }
        let response = self
            .send(|| {
                let mut request = self.client.get(url);
                if let Some(token) = bearer {
                    request = request.bearer_auth(token);
                }
                Ok(request.build()?)
            })
            .await?;
        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("invalid provider JSON"))?;
        self.cache(key.as_deref(), &serde_json::to_string(&value)?)?;
        Ok(value)
    }

    /// An inventory page that is kept only as `reduce` leaves it, such as an
    /// Azure region's priced VM sizes out of its multi-megabyte list. `variant`
    /// names what the reduction depends on; a different one fetches again.
    pub async fn reduced_inventory(
        &self,
        url: &str,
        bearer: Option<&str>,
        variant: &str,
        reduce: impl FnOnce(serde_json::Value) -> Result<serde_json::Value>,
    ) -> Result<serde_json::Value> {
        // Hashed with the variant as if it were the request body.
        let key = self.cache_key(&self.client.get(url).body(variant.to_owned()).build()?);
        if let Some(body) = self.cached(key.as_deref())? {
            return Ok(serde_json::from_str(&body)?);
        }
        let value = reduce(self.json(url, bearer).await?)?;
        self.cache(key.as_deref(), &serde_json::to_string(&value)?)?;
        Ok(value)
    }
}

pub fn retry_after(value: Option<&str>) -> Option<Duration> {
    let value = value?;
    value
        .parse::<u64>()
        .map(Duration::from_secs)
        .ok()
        .or_else(|| {
            httpdate::parse_http_date(value).ok().map(|date| {
                date.duration_since(std::time::SystemTime::now())
                    .unwrap_or_default()
            })
        })
}

pub fn next_url(base: &str, next: &str) -> Result<String> {
    let base = reqwest::Url::parse(base)?;
    let next = base.join(next)?;
    if next.scheme() != base.scheme()
        || next.host_str() != base.host_str()
        || next.port_or_known_default() != base.port_or_known_default()
    {
        bail!("pagination changed origin");
    }
    Ok(next.to_string())
}

#[cfg(test)]
mod quota_tests {
    use super::*;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    #[tokio::test]
    async fn successful_json_requests_recover_after_adaptive_slowdown() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        let http = Http::new(2).unwrap();
        http.gate.lock().await.rate = 1.0;
        http.json(&server.uri(), None).await.unwrap();
        let rate = http.gate.lock().await.rate;
        assert!(rate > 1.0 && rate <= 2.0);
    }

    #[tokio::test(start_paused = true)]
    async fn aws_bursts_refill_and_buckets_are_shared_only_within_endpoint_action() {
        let http = Http::configured(None).unwrap();
        let pricing = http
            .for_aws("pricing", "us-east-1", "GetProducts")
            .await
            .unwrap();
        let clone = http
            .for_aws("pricing", "us-east-1", "GetProducts")
            .await
            .unwrap();
        let start = Instant::now();
        for _ in 0..10 {
            pricing.pace().await;
        }
        assert_eq!(Instant::now(), start);
        clone.pace().await;
        assert!(Instant::now() - start >= Duration::from_millis(200));
        let ec2 = http
            .for_aws("ec2", "us-east-1", "DescribeInstanceTypes")
            .await
            .unwrap();
        let start = Instant::now();
        for _ in 0..100 {
            ec2.pace().await;
        }
        assert_eq!(Instant::now(), start);
        ec2.pace().await;
        assert!(Instant::now() - start >= Duration::from_millis(50));
        let other_region = http
            .for_aws("ec2", "us-west-2", "DescribeInstanceTypes")
            .await
            .unwrap();
        let other_action = http
            .for_aws("ec2", "us-east-1", "DescribeSpotPriceHistory")
            .await
            .unwrap();
        let start = Instant::now();
        other_region.pace().await;
        other_action.pace().await;
        assert_eq!(Instant::now(), start);
    }

    #[tokio::test(start_paused = true)]
    async fn backoff_cools_shared_bucket_without_blocking_other_actions() {
        let http = Http::configured(None).unwrap();
        let pricing = http
            .for_aws("pricing", "us-east-1", "GetProducts")
            .await
            .unwrap();
        let sibling = http
            .for_aws("pricing", "us-east-1", "GetProducts")
            .await
            .unwrap();
        pricing
            .backoff(0, Some(Duration::from_secs(2)))
            .await
            .unwrap();
        let start = Instant::now();
        http.for_aws("pricing", "us-east-1", "GetAttributeValues")
            .await
            .unwrap()
            .pace()
            .await;
        assert_eq!(Instant::now(), start);
        sibling.pace().await;
        assert!(Instant::now() - start >= Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn explicit_rate_disables_bursts_and_cannot_exceed_aws_quota() {
        let http = Http::new(20).unwrap();
        let pricing = http
            .for_aws("pricing", "us-east-1", "GetProducts")
            .await
            .unwrap();
        pricing.pace().await;
        let start = Instant::now();
        pricing.pace().await;
        assert!(Instant::now() - start >= Duration::from_millis(200));
        let low = Http::new(1)
            .unwrap()
            .for_aws("ec2", "us-east-1", "DescribeRegions")
            .await
            .unwrap();
        low.pace().await;
        let start = Instant::now();
        low.pace().await;
        assert!(Instant::now() - start >= Duration::from_secs(1));
    }

    #[tokio::test]
    async fn aws_retries_xml_and_json_throttling_but_not_authorization_errors() {
        for (service, body) in [
            (
                "ec2",
                "<Response><Errors><Error><Code>RequestLimitExceeded</Code></Error></Errors></Response>",
            ),
            ("pricing", "{\"__type\":\"ThrottlingException\"}"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
                .with_priority(2)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(400).set_body_string(body))
                .with_priority(1)
                .up_to_n_times(1)
                .expect(1)
                .mount(&server)
                .await;
            let http = Http::configured(None)
                .unwrap()
                .for_aws(service, "us-east-1", "test")
                .await
                .unwrap();
            let result = http
                .aws_text(|| Ok(http.client.post(server.uri()).build()?), service)
                .await
                .unwrap();
            assert_eq!(result, "ok");
            assert_eq!(server.received_requests().await.unwrap().len(), 2);
        }
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(403).set_body_string("secret"))
            .expect(1)
            .mount(&server)
            .await;
        let http = Http::configured(None).unwrap();
        let error = http
            .aws_text(|| Ok(http.client.post(server.uri()).build()?), "ec2")
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("secret"));
    }

    #[tokio::test]
    async fn aws_retries_stop_after_four_attempts() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
            .expect(4)
            .mount(&server)
            .await;
        let http = Http::new(1000).unwrap();
        let error = http
            .aws_text(|| Ok(http.client.post(server.uri()).build()?), "ec2")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("exhausted"));
    }
}
