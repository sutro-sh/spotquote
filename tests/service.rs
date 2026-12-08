use async_trait::async_trait;
use axum::{
    body::{Body, to_bytes},
    http::{HeaderMap, Request},
};
use chrono::Utc;
use serde_json::{Value, json};
use spotquote::{
    Context, Provider,
    http::{CooldownStore, Http},
    service::{self, Published, Snapshot, State, config::Config, store::Store},
};
use std::{
    io::Read,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tower::ServiceExt;
const TOKEN: &str = "catalog-test-token-00000000000000000001";
struct Fixture {
    root: PathBuf,
    config: Config,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("spotquote-service-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("token"), TOKEN).unwrap();
        let config = serde_json::from_value(json!({
            "listen": "127.0.0.1:0",
            "database": root.join("catalog.db"),
            "clients": [{"token_file": root.join("token"), "scopes": ["tenant-a"]}],
            // `AzureFixture` collects retail prices only, as an Azure source
            // without a login does.
            "sources": [{"id": "azure-a", "scope": "tenant-a", "provider": "azure",
                "price_list_only": true}]
        }))
        .unwrap();
        Self { root, config }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn installer_preflight_validates_the_mounted_config_without_opening_sqlite() {
    let fixture = Fixture::new();
    let file = fixture.root.join("service.json");
    let token = fixture.root.join("token");
    let mut spec = json!({
        "listen": "0.0.0.0:8080",
        "database": fixture.config.database,
        "clients": [{"token_file": token, "scopes": ["customer"]}],
        "sources": [{
            "id": "customer-aws",
            "scope": "customer",
            "provider": "aws",
            "regions": ["us-east-2"],
            "types": ["A10G:1"]
        }]
    });
    std::fs::write(&file, spec.to_string()).unwrap();
    service::check_config(&file).unwrap();
    assert!(!fixture.config.database.exists());
    std::fs::remove_file(&token).unwrap();
    assert!(service::check_config(&file).is_err());
    std::fs::write(&token, TOKEN).unwrap();
    spec["sources"][0]["unknown_setting"] = json!(true);
    std::fs::write(&file, spec.to_string()).unwrap();
    assert!(service::check_config(&file).is_err());
    assert!(!fixture.config.database.exists());
}
struct AzureFixture {
    calls: Arc<AtomicUsize>,
    fail: bool,
}
#[async_trait]
impl Provider for AzureFixture {
    fn name(&self) -> &'static str {
        "azure"
    }
    async fn fetch(&self, ctx: Context) -> anyhow::Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        ctx.emit(
            "retail_page",
            "global",
            "fixture",
            json!({"Items": [{
                "type": "Consumption",
                "serviceName": "Virtual Machines",
                "productName": "Virtual Machines NC H100",
                "skuName": "H100 Spot",
                "isPrimaryMeterRegion": true,
                "currencyCode": "USD",
                "unitOfMeasure": "1 Hour",
                "tierMinimumUnits": 0,
                "effectiveStartDate": "2026-01-01T00:00:00Z",
                "armSkuName": "Standard_NC40ads_H100_v5",
                "armRegionName": "eastus",
                "retailPrice": 1.23456789
            }]}),
        )
        .await?;
        if self.fail {
            anyhow::bail!("simulated pagination failure");
        }
        Ok(())
    }
}
fn provider(calls: &Arc<AtomicUsize>, fail: bool) -> Arc<dyn Provider> {
    Arc::new(AzureFixture {
        calls: calls.clone(),
        fail,
    })
}
fn quote_body(scope: &str) -> Value {
    json!({
        "scope": scope,
        "offerings": [{
            "provider": "azure",
            "region": "eastus",
            "zone": null,
            "machine_type": "Standard_NC40ads_H100_v5",
            "gpu_count": 1,
            "spot": true,
            "project_id": null
        }]
    })
}
async fn request(state: &State, path: &str, body: Option<Value>) -> (u16, Value) {
    let mut builder = Request::builder()
        .uri(path)
        .header("authorization", format!("Bearer {TOKEN}"));
    let body = match body {
        Some(value) => {
            builder = builder
                .method("POST")
                .header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let response = service::router(state.clone())
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 64 * 1024 * 1024)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
async fn install(state: &State, snapshot: Snapshot) {
    state
        .snapshots
        .write()
        .await
        .insert(snapshot.source.clone(), Arc::new(Published::new(snapshot)));
}
async fn served(state: &State, source: &str) -> Snapshot {
    state.snapshots.read().await[source].snapshot.clone()
}
#[tokio::test]
async fn one_hundred_clients_do_not_increase_provider_calls_and_cold_reads_never_fetch() {
    let fixture = Fixture::new();
    let state = State::open(&fixture.config).await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let (_, cold) = request(&state, "/v1/quotes", Some(quote_body("tenant-a"))).await;
    assert_eq!(cold["results"][0]["unavailable_reason"], "not_found");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    service::refresh(&state, &fixture.config.sources[0], provider(&calls, false))
        .await
        .unwrap();
    let results = futures::future::join_all(
        (0..100).map(|_| request(&state, "/v1/quotes", Some(quote_body("tenant-a")))),
    )
    .await;
    for (status, response) in results {
        assert_eq!(status, 200);
        assert_eq!(
            response["results"][0]["quote"]["usd_per_hour"],
            "1.23456789"
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn partial_refresh_cannot_replace_a_snapshot_and_restart_keeps_original_freshness() {
    let fixture = Fixture::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let state = State::open(&fixture.config).await.unwrap();
    service::refresh(&state, &fixture.config.sources[0], provider(&calls, false))
        .await
        .unwrap();
    let (_, before) = request(&state, "/v1/quotes", Some(quote_body("tenant-a"))).await;
    assert!(
        service::refresh(&state, &fixture.config.sources[0], provider(&calls, true))
            .await
            .is_err()
    );
    let (_, after) = request(&state, "/v1/quotes", Some(quote_body("tenant-a"))).await;
    assert_eq!(before, after);
    drop(state);
    let restarted = State::open(&fixture.config).await.unwrap();
    assert_eq!(
        before,
        request(&restarted, "/v1/quotes", Some(quote_body("tenant-a")))
            .await
            .1
    );
}
#[tokio::test]
async fn expired_quotes_are_unavailable_and_stale_discovery_is_explicit() {
    let fixture = Fixture::new();
    let state = State::open(&fixture.config).await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    service::refresh(&state, &fixture.config.sources[0], provider(&calls, false))
        .await
        .unwrap();
    let mut snapshot = served(&state, "azure-a").await;
    snapshot.data.offerings[0].expires_at = Utc::now() - chrono::Duration::seconds(1);
    install(&state, snapshot).await;
    let (_, response) = request(&state, "/v1/quotes", Some(quote_body("tenant-a"))).await;
    assert_eq!(response["results"][0]["unavailable_reason"], "stale");
    assert_eq!(
        request(&state, "/v1/offerings?scope=tenant-a", None)
            .await
            .1["total"],
        0
    );
    assert_eq!(
        request(
            &state,
            "/v1/offerings?scope=tenant-a&include_stale=true",
            None
        )
        .await
        .1["total"],
        1
    );
}

#[tokio::test]
async fn readiness_requires_a_fresh_quote_even_after_restart() {
    let fixture = Fixture::new();
    let state = State::open(&fixture.config).await.unwrap();
    assert_eq!(request(&state, "/readyz", None).await.0, 503);
    let calls = Arc::new(AtomicUsize::new(0));
    service::refresh(&state, &fixture.config.sources[0], provider(&calls, false))
        .await
        .unwrap();
    assert_eq!(request(&state, "/readyz", None).await.0, 200);
    let mut snapshot = served(&state, "azure-a").await;
    snapshot.id = uuid::Uuid::new_v4().to_string();
    snapshot.published_at = Utc::now();
    snapshot.data.offerings[0].expires_at = Utc::now() - chrono::Duration::seconds(1);
    state.store.publish(&snapshot).unwrap();
    drop(state);

    let restarted = State::open(&fixture.config).await.unwrap();
    assert_eq!(request(&restarted, "/healthz", None).await.0, 200);
    assert_eq!(request(&restarted, "/readyz", None).await.0, 503);
    service::refresh(
        &restarted,
        &fixture.config.sources[0],
        provider(&calls, false),
    )
    .await
    .unwrap();
    assert_eq!(request(&restarted, "/readyz", None).await.0, 200);
    // Empty successful scans cannot make a deployment ready either.
    let mut snapshot = served(&restarted, "azure-a").await;
    snapshot.data.offerings.clear();
    install(&restarted, snapshot).await;
    assert_eq!(request(&restarted, "/readyz", None).await.0, 503);
}
#[tokio::test]
async fn tenant_scope_and_authentication_are_enforced() {
    let fixture = Fixture::new();
    let state = State::open(&fixture.config).await.unwrap();
    assert_eq!(
        request(&state, "/v1/quotes", Some(quote_body("tenant-b")))
            .await
            .0,
        403
    );
    let response = service::router(state)
        .oneshot(
            Request::builder()
                .uri("/v1/status?scope=tenant-a")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
}
#[tokio::test]
async fn source_changes_do_not_reuse_old_scopes_and_two_owners_are_rejected() {
    let mut fixture = Fixture::new();
    let state = State::open(&fixture.config).await.unwrap();
    assert!(State::open(&fixture.config).await.is_err());
    service::refresh(
        &state,
        &fixture.config.sources[0],
        provider(&Arc::new(AtomicUsize::new(0)), false),
    )
    .await
    .unwrap();
    drop(state);
    // A generation collected in the other inventory mode is not restored.
    fixture.config.sources[0].price_list_only = false;
    let state = State::open(&fixture.config).await.unwrap();
    assert!(state.snapshots.read().await.is_empty());
    drop(state);
    fixture.config.sources[0].price_list_only = true;
    let state = State::open(&fixture.config).await.unwrap();
    assert!(!state.snapshots.read().await.is_empty());
    drop(state);
    fixture.config.sources[0].regions = vec!["westus".into()];
    let state = State::open(&fixture.config).await.unwrap();
    assert!(state.snapshots.read().await.is_empty());
}
#[tokio::test]
async fn usable_azure_without_a_login_fails_and_says_how_to_fix_it() {
    let mut fixture = Fixture::new();
    let missing = fixture.root.join("no-az").display().to_string();
    let source = &mut fixture.config.sources[0];
    source.price_list_only = false;
    source.credential_helper = Some(missing);
    let state = State::open(&fixture.config).await.unwrap();
    let source = &fixture.config.sources[0];
    // The login is read before any price, so this makes no network call.
    let error = service::refresh(&state, source, source.provider())
        .await
        .unwrap_err();
    let fix = error
        .downcast_ref::<spotquote::InventoryUnreadable>()
        .unwrap()
        .to_string();
    assert!(
        fix.contains("az login") && fix.contains("price_list_only"),
        "{fix}"
    );
    assert!(state.snapshots.read().await.is_empty());
}
#[tokio::test]
async fn failed_source_does_not_remove_another_sources_quotes() {
    let mut fixture = Fixture::new();
    let mut second = fixture.config.sources[0].clone();
    second.id = "azure-b".into();
    second.scope = "tenant-b".into();
    fixture.config.sources.push(second);
    let state = State::open(&fixture.config).await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let (good, bad) = tokio::join!(
        service::refresh(&state, &fixture.config.sources[0], provider(&calls, false)),
        service::refresh(&state, &fixture.config.sources[1], provider(&calls, true))
    );
    assert!(good.is_ok() && bad.is_err());
    assert_eq!(
        request(&state, "/v1/quotes", Some(quote_body("tenant-a")))
            .await
            .1["results"][0]["quote"]["usd_per_hour"],
        "1.23456789"
    );
}
#[tokio::test]
async fn cooldowns_survive_restarts_and_are_shared_across_refresh_clients() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let fixture = Fixture::new();
    let store = Arc::new(Store::open(&fixture.config.database).unwrap());
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "600"))
        .expect(1)
        .mount(&server)
        .await;
    let http = Http::persistent(20, store.clone(), "azure").await.unwrap();
    let uri = server.uri();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(400), http.json(&uri, None))
            .await
            .is_err()
    );
    assert!(
        store.cooldown("azure/default").unwrap().unwrap()
            > Utc::now() + chrono::Duration::seconds(500)
    );
    drop(http);
    drop(store);
    let store = Arc::new(Store::open(&fixture.config.database).unwrap());
    let http = Http::persistent(20, store, "azure").await.unwrap();
    let sibling = http.clone();
    let uri = server.uri();
    let (a, b) = tokio::join!(
        tokio::time::timeout(std::time::Duration::from_millis(100), http.json(&uri, None)),
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            sibling.json(&uri, None)
        )
    );
    assert!(a.is_err() && b.is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn inventory_is_cached_across_refreshes_but_prices_are_not() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let fixture = Fixture::new();
    let store = Arc::new(Store::open(&fixture.config.database).unwrap());
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<response/>"))
        .expect(4)
        .mount(&server)
        .await;
    let http = Http::persistent(20, store, "aws")
        .await
        .unwrap()
        .scoped_inventory_cache("account-a".into());
    let inventory = http
        .for_aws("ec2", "region", "DescribeInstanceTypes")
        .await
        .unwrap();
    let prices = http
        .for_aws("ec2", "region", "DescribeSpotPriceHistory")
        .await
        .unwrap();
    for _ in 0..2 {
        inventory
            .aws_text(
                || {
                    Ok(inventory
                        .client
                        .post(server.uri())
                        .body("inventory")
                        .build()?)
                },
                "ec2",
            )
            .await
            .unwrap();
        prices
            .aws_text(
                || Ok(prices.client.post(server.uri()).body("prices").build()?),
                "ec2",
            )
            .await
            .unwrap();
    }
    let other = http
        .scoped_inventory_cache("account-b".into())
        .for_aws("ec2", "region", "DescribeInstanceTypes")
        .await
        .unwrap();
    other
        .aws_text(
            || Ok(other.client.post(server.uri()).body("inventory").build()?),
            "ec2",
        )
        .await
        .unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn reduced_inventory_is_cached_until_what_it_was_reduced_for_changes() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let fixture = Fixture::new();
    let store = Arc::new(Store::open(&fixture.config.database).unwrap());
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": ["a", "b"]})))
        .mount(&server)
        .await;
    let http = Http::persistent(20, store, "azure")
        .await
        .unwrap()
        .scoped_inventory_cache("source".into());
    let first = |page: Value| Ok(page["value"][0].clone());
    for variant in ["sizes-1", "sizes-1", "sizes-2"] {
        let kept = http
            .reduced_inventory(&server.uri(), None, variant, first)
            .await
            .unwrap();
        assert_eq!(kept, json!("a"));
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[test]
fn windows_win_meters_cannot_replace_linux_prices() {
    let fixture = Fixture::new();
    let mut linux = json!({
        "type": "Consumption",
        "productName": "Virtual Machines NC H100",
        "skuName": "H100 Spot",
        "isPrimaryMeterRegion": true,
        "currencyCode": "USD",
        "unitOfMeasure": "1 Hour",
        "tierMinimumUnits": 0,
        "effectiveStartDate": "2026-01-01T00:00:00Z",
        "armSkuName": "Standard_NC40ads_H100_v5",
        "armRegionName": "eastus",
        "retailPrice": 1.1
    });
    let mut windows = linux.clone();
    windows["productName"] = json!("Virtual Machines NC H100 Win");
    windows["retailPrice"] = json!(99);
    windows["effectiveStartDate"] = json!("2026-02-01T00:00:00Z");
    linux["effectiveStartDate"] = json!("2026-01-01T00:00:00Z");
    let event = raw_event("azure", "retail_page", json!({"Items":[linux,windows]}));
    let data = service::offering::build(&fixture.config.sources[0], &[event], Utc::now()).unwrap();
    assert_eq!(data.offerings.len(), 1);
    assert_eq!(data.offerings[0].usd_per_hour.to_string(), "1.1");
}
fn raw_event(provider: &str, kind: &str, data: Value) -> spotquote::model::Event {
    serde_json::from_value(json!({
        "schema_version": 1,
        "selection": "gpu",
        "types": [],
        "run_id": "fixture",
        "provider": provider,
        "kind": kind,
        "scope": "region",
        "fetched_at": Utc::now(),
        "source": "fixture",
        "data": data
    }))
    .unwrap()
}
#[test]
fn customer_aws_offerings_get_whole_vm_quotes_for_the_requested_gpu_counts() {
    let source = serde_json::from_value(
        json!({"provider":"aws","id":"customer-aws","scope":"customer",
        "regions":["region"],"types":["A10G:1","L4:1"]}),
    )
    .unwrap();
    let products = ["g5.2xlarge", "g6.4xlarge", "g6.12xlarge", "g6f.xlarge"].map(|machine| {
        json!({
            "product": {"attributes": {
                "instanceType": machine,
                "regionCode": "region",
                "operatingSystem": "Linux",
                "tenancy": "Shared",
                "preInstalledSw": "NA",
                "capacitystatus": "Used",
                "marketoption": "OnDemand",
                "operation": "RunInstances"
            }},
            "terms": {"OnDemand": {"term": {
                "effectiveDate": "2020-01-01T00:00:00Z",
                "priceDimensions": {"compute": {
                    "unit": "Hrs",
                    "beginRange": "0",
                    "endRange": "Inf",
                    "pricePerUnit": {"USD": "1.25"}
                }}
            }}}
        })
        .to_string()
    });
    let page = raw_event("aws", "retail_product_page", json!({"PriceList": products}));
    let offered = raw_event(
        "aws",
        "instance_type_offering_page",
        json!({"xml": "<r><item><instanceType>g5.2xlarge</instanceType></item>\
            <item><instanceType>g6.4xlarge</instanceType></item></r>"}),
    );
    let data = service::offering::build(&source, &[page, offered], Utc::now()).unwrap();
    assert_eq!(data.offerings.len(), 2);
    for (offer, (machine, model)) in data
        .offerings
        .iter()
        .zip([("g5.2xlarge", "A10G"), ("g6.4xlarge", "L4")])
    {
        assert_eq!(offer.key.machine_type, machine);
        assert_eq!(offer.gpu_model, model);
        assert_eq!(offer.key.gpu_count, 1);
        assert_eq!(offer.usd_per_hour.to_string(), "1.25");
    }
}
#[test]
fn usable_sources_count_what_they_drop_and_fail_when_no_list_is_readable() {
    let mut source: service::config::Source = serde_json::from_value(
        json!({"provider": "aws", "id": "aws", "scope": "s", "market": "on_demand",
        "types": ["H100:8"], "regions": ["listed", "missing", "unread"]}),
    )
    .unwrap();
    let product = |region: &str| {
        json!({
            "product": {"attributes": {
                "instanceType": "p5.48xlarge", "regionCode": region, "operatingSystem": "Linux",
                "tenancy": "Shared", "preInstalledSw": "NA", "capacitystatus": "Used",
                "marketoption": "OnDemand", "operation": "RunInstances"
            }},
            "terms": {"OnDemand": {"term": {
                "effectiveDate": "2020-01-01T00:00:00Z",
                "priceDimensions": {"compute": {"unit": "Hrs", "beginRange": "0",
                    "endRange": "Inf", "pricePerUnit": {"USD": "55.04"}}}
            }}}
        })
        .to_string()
    };
    let offerings = |region: &str, machine: &str| {
        let mut event = raw_event(
            "aws",
            "instance_type_offering_page",
            json!({"xml": format!("<r><item><instanceType>{machine}</instanceType></item></r>")}),
        );
        event.scope = region.into();
        event
    };
    let products = ["listed", "missing", "unread"].map(product);
    let events = [
        raw_event("aws", "retail_product_page", json!({"PriceList": products})),
        offerings("listed", "p5.48xlarge"),
        // The region's list was read and doesn't include the machine.
        offerings("missing", "p5.4xlarge"),
    ];
    let regions = |data: &service::offering::Normalized| {
        data.offerings
            .iter()
            .map(|o| o.key.region.clone())
            .collect::<Vec<_>>()
    };
    let data = service::offering::build(&source, &events, Utc::now()).unwrap();
    assert_eq!(regions(&data), ["listed"]);
    assert_eq!(
        data.excluded,
        [
            ("not_sold_in_region".into(), 1),
            ("not_usable_by_account".into(), 1)
        ]
        .into()
    );
    // Without any readable list, nothing could be confirmed: the collection
    // fails and says how to fix it.
    let error = service::offering::build(&source, &events[..1], Utc::now()).unwrap_err();
    assert!(
        error
            .downcast_ref::<spotquote::InventoryUnreadable>()
            .is_some_and(|e| e.to_string().contains("price-list mode")),
        "{error}"
    );
    // Price-list mode needs no list and serves every priced row.
    source.price_list_only = true;
    let data = service::offering::build(&source, &events[..1], Utc::now()).unwrap();
    assert_eq!(regions(&data), ["listed", "missing", "unread"]);
    assert!(data.excluded.is_empty(), "{:?}", data.excluded);
}
#[test]
fn nebius_private_quotes_stay_bound_to_their_projects() {
    let mut source = Fixture::new().config.sources[0].clone();
    source.provider = "nebius".into();
    source.projects = vec!["a".into(), "b".into()];
    let mut events = vec![raw_event(
        "nebius",
        "project_page",
        json!({"items": [
            {"metadata": {"id": "a"}, "spec": {"region": "eu-north1"}},
            {"metadata": {"id": "b"}, "spec": {"region": "eu-north1"}}
        ]}),
    )];
    for (project, price) in [("a", "0.79"), ("b", "1.29")] {
        events.push(raw_event(
            "nebius",
            "compute_quote",
            json!({
                "request": {"resourceSpecs": [{"spec": {
                    "metadata": {"parentId": project},
                    "spec": {
                        "preemptible": {},
                        "resources": {"platform": "gpu-h100-sxm", "preset": "1gpu-16vcpu-200gb"}
                    }
                }}]},
                "response": {
                    "currency": "usd",
                    "totalCosts": [{
                        "aggregationUnit": {"unit": "hour"},
                        "general": {"total": {"cost": price}}
                    }]
                }
            }),
        ));
    }
    let data = service::offering::build(&source, &events, Utc::now()).unwrap();
    assert_eq!(data.offerings.len(), 2);
    assert_eq!(data.offerings[0].key.project_id.as_deref(), Some("a"));
    assert_eq!(data.offerings[0].usd_per_hour.to_string(), "0.79");
    assert_eq!(data.offerings[1].key.project_id.as_deref(), Some("b"));
    assert_eq!(data.offerings[1].usd_per_hour.to_string(), "1.29");
}
#[test]
fn gcp_requires_every_approved_component_including_local_storage() {
    let mut source = Fixture::new().config.sources[0].clone();
    source.provider = "gcp".into();
    source.gcp_machines = serde_json::from_value(json!([{
        "machine_type": "a3-highgpu-1g",
        "region": "region",
        "zones": ["region-a"],
        "gpu_model": "H100",
        "gpu_count": 1,
        "spot": true,
        "components": [
            {"sku_id": "compute", "quantity": "1", "usage_unit": "h"},
            {"sku_id": "ssd", "quantity": "3600", "usage_unit": "s"}
        ]
    }]))
    .unwrap();
    let mut components = vec![];
    for (id, unit, price) in [("compute", "h", "2"), ("ssd", "s", "0.001")] {
        components.push(json!({
            "skuId": id,
            "serviceRegions": ["region"],
            "category": {"usageType": "Preemptible"},
            "pricingInfo": [{
                "effectiveTime": "2026-01-01T00:00:00Z",
                "pricingExpression": {
                    "usageUnit": unit,
                    "tieredRates": [{
                        "startUsageAmount": 0,
                        "unitPrice": {"currencyCode": "USD", "units": price, "nanos": 0}
                    }]
                }
            }]
        }));
    }
    let event = raw_event("gcp", "sku_page", json!({"skus":components}));
    let data = service::offering::build(&source, std::slice::from_ref(&event), Utc::now()).unwrap();
    assert_eq!(data.offerings[0].usd_per_hour.to_string(), "5.600");
    // In usable-only mode, GCP's machine list is checked for each listed zone.
    let mut usable = source.clone();
    usable.price_list_only = false;
    usable.gcp_machines[0].zones = ["region-a", "region-b", "region-c"]
        .map(String::from)
        .into();
    let listing = raw_event(
        "gcp",
        "machine_type_page",
        json!({"items": {
            "zones/region-a": {"machineTypes": [{"name": "a3-highgpu-1g"}]},
            // region-b doesn't list the machine, and the project can't see region-c.
            "zones/region-b": {"warning": {"code": "NO_RESULTS_ON_PAGE"}}}}),
    );
    let data = service::offering::build(&usable, &[event.clone(), listing], Utc::now()).unwrap();
    let zones: Vec<_> = data
        .offerings
        .iter()
        .map(|o| o.key.zone.as_deref())
        .collect();
    assert_eq!(zones, [Some("region-a")]);
    assert_eq!(
        data.excluded,
        [
            ("not_sold_in_region".into(), 1),
            ("not_usable_by_account".into(), 1)
        ]
        .into()
    );
    let mut incomplete = event;
    incomplete.data["skus"].as_array_mut().unwrap().pop();
    assert!(
        service::offering::build(&source, &[incomplete], Utc::now())
            .unwrap()
            .offerings
            .is_empty()
    );
}

#[tokio::test]
async fn a_gcp_source_without_machines_quotes_each_zone_without_components() {
    let fixture = Fixture::new();
    let source = parse_config(json!([{"id": "gcp", "scope": "tenant-a", "provider": "gcp",
        "types": ["H100:8"]}]))
    .sources
    .remove(0);
    let sku = |group: &str, family: &str, description: &str, nanos: u32, unit: &str| {
        json!({"skuId": group, "description": description,
            "category": {"resourceFamily": family, "resourceGroup": group, "usageType": "Preemptible"},
            "serviceRegions": ["region"],
            "pricingInfo": [{"effectiveTime": "2026-01-01T00:00:00Z", "pricingExpression": {
                "usageUnit": unit, "tieredRates": [{"startUsageAmount": 0,
                    "unitPrice": {"currencyCode": "USD", "units": "0", "nanos": nanos}}]}}]})
    };
    let machine = json!({"name": "a3-highgpu-8g", "description": "Accelerator Optimized: 8 GPU",
        "guestCpus": 208, "memoryMb": 1872 * 1024, "bundledLocalSsds": {"partitionCount": 16},
        "accelerators": [{"guestAcceleratorType": "nvidia-h100-80gb", "guestAcceleratorCount": 8}]});
    let events = [
        raw_event(
            "gcp",
            "sku_page",
            json!({"skus": [
                sku("CPU", "Compute", "Spot Preemptible A3 Instance Core", 10_000_000, "h"),
                sku("RAM", "Compute", "Spot Preemptible A3 Instance Ram", 1_000_000, "GiBy.h"),
                sku("GPU", "Compute", "Nvidia H100 80GB GPU attached to Spot Preemptible VMs",
                    500_000_000, "h"),
                sku("LocalSSD", "Storage",
                    "SSD backed Local Storage attached to Spot Preemptible VMs", 73_000_000,
                    "GiBy.mo")]}),
        ),
        raw_event(
            "gcp",
            "machine_type_page",
            json!({"items": {
                "zones/region-a": {"machineTypes": [machine.clone()]},
                "zones/region-b": {"machineTypes": [machine]},
                "zones/region-c": {"warning": {"code": "NO_RESULTS_ON_PAGE"}}}}),
        ),
    ];
    let data = service::offering::build(&source, &events, Utc::now()).unwrap();
    let zones: Vec<_> = data
        .offerings
        .iter()
        .map(|o| o.key.zone.as_deref())
        .collect();
    assert_eq!(zones, [Some("region-a"), Some("region-b")]);
    let state = State::open(&fixture.config).await.unwrap();
    let offerings = data.offerings.iter().map(|o| json!(o)).collect();
    install(&state, snapshot("gcp", offerings)).await;
    let key = json!({"provider": "gcp", "region": "region", "zone": "region-a",
        "machine_type": "a3-highgpu-8g", "gpu_count": 8, "spot": true, "project_id": null});
    let mut with_components = key.clone();
    with_components["gcp_price_components"] =
        json!([{"sku_id": "CPU", "quantity": "208", "usage_unit": "h", "usage_type": null}]);
    let (status, response) = request(
        &state,
        "/v1/quotes",
        Some(json!({"scope": "tenant-a", "offerings": [key, with_components]})),
    )
    .await;
    assert_eq!(status, 200);
    let results = &response["results"];
    // 208 vCPU x 0.01 + 1872 GiB x 0.001 + 8 GPU x 0.5
    // + 6000 GiB Local SSD x 0.073 per month / 730 hours
    assert_eq!(results[0]["quote"]["usd_per_hour"], "8.552");
    assert_eq!(results[1]["unavailable_reason"], "not_found");
}

#[test]
fn an_older_binary_cannot_modify_a_newer_database_schema() {
    let fixture = Fixture::new();
    let connection = rusqlite::Connection::open(&fixture.config.database).unwrap();
    connection.execute_batch("PRAGMA user_version=99;").unwrap();
    assert!(Store::open(&fixture.config.database).is_err());
    let tables: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0);
}

#[test]
fn a_slow_source_never_refreshes_faster_after_success_or_failure() {
    let mut fixture = Fixture::new();
    let source = &mut fixture.config.sources[0];
    source.refresh_seconds = 7200;
    source.max_age_seconds = 14400;
    fixture.config.validate().unwrap();
    let source = &fixture.config.sources[0];
    for failures in [0, 1, 6] {
        assert!(source.refresh_interval(failures) >= source.refresh_seconds);
    }
    let mut frequent = source.clone();
    frequent.refresh_seconds = 120;
    frequent.max_age_seconds = 300;
    assert_eq!(frequent.refresh_interval(0), 120);
    assert_eq!(frequent.refresh_interval(1), 240);
    assert_eq!(frequent.refresh_interval(6), 3600);
}

#[test]
fn a_failing_source_with_hour_long_quotes_retries_every_few_minutes() {
    let mut fixture = Fixture::new();
    let source = &mut fixture.config.sources[0];
    source.refresh_seconds = 120;
    source.max_age_seconds = 3600;
    fixture.config.validate().unwrap();
    let source = &fixture.config.sources[0];
    let retries: Vec<u64> = (1..=6)
        .map(|failures| source.refresh_interval(failures))
        .collect();
    assert_eq!(retries, [240, 450, 450, 450, 450, 450]);
    // The scheduler adds up to 10% jitter: a recovered provider is collected
    // again within about eight minutes, not after its generation lapses.
    assert!(retries.iter().all(|retry| retry + retry / 10 <= 495));
}

fn snapshot(source: &str, offerings: Vec<Value>) -> Snapshot {
    let now = Utc::now();
    serde_json::from_value(json!({
        "id": format!("{source}-generation"),
        "source": source,
        "scope": "tenant-a",
        "fingerprint": "fixture",
        "observed_at": now,
        "published_at": now,
        "data": {"offerings": offerings, "excluded": {}}
    }))
    .unwrap()
}
fn offering(key: Value, zone_id: Option<&str>, price: &str, lifetime_seconds: i64) -> Value {
    let now = Utc::now();
    json!({
        "key": key,
        "gpu_model": "H100",
        "zone_id": zone_id,
        "usd_per_hour": price,
        "observed_at": now - chrono::Duration::seconds(1),
        "expires_at": now + chrono::Duration::seconds(lifetime_seconds),
        "source": "fixture",
        "included": [],
        "excluded": []
    })
}
fn without_gpu_count(mut key: Value) -> Value {
    key.as_object_mut().unwrap().remove("gpu_count");
    key
}
fn with_gpu_count(mut key: Value, count: u32) -> Value {
    key["gpu_count"] = json!(count);
    key
}
#[tokio::test]
async fn quotes_resolve_exact_keys_across_a_scopes_snapshots() {
    let fixture = Fixture::new();
    let state = State::open(&fixture.config).await.unwrap();
    let aws = |zone: Option<&str>, spot: bool| {
        json!({"provider": "aws", "region": "us-east-2", "zone": zone,
            "machine_type": "p5.48xlarge", "gpu_count": 8, "spot": spot,
            "project_id": null, "gcp_price_components": []})
    };
    let gcp = |project: Option<&str>, sku: &str| {
        json!({"provider": "gcp", "region": "us-east4", "zone": "us-east4-a",
        "machine_type": "a3-highgpu-2g", "gpu_count": 2, "spot": true, "project_id": project,
        "gcp_price_components": [
            {"sku_id": sku, "quantity": "2", "usage_unit": "h", "usage_type": null}
        ]})
    };
    let nebius = |project: &str| {
        json!({"provider": "nebius", "region": "eu-north1", "zone": null,
            "machine_type": "gpu-h100-sxm_1gpu-16vcpu-200gb", "gpu_count": 1, "spot": true,
            "project_id": project, "gcp_price_components": []})
    };
    let azure = |machine: &str, zone: Option<&str>| {
        json!({"provider": "azure", "region": "eastus", "zone": zone, "machine_type": machine,
            "gpu_count": 1, "spot": true, "project_id": null, "gcp_price_components": []})
    };
    let published = [
        snapshot(
            "aws-x",
            vec![
                offering(aws(Some("us-east-2a"), true), Some("use2-az1"), "1.0", 300),
                offering(aws(Some("us-east-2b"), true), Some("use2-az2"), "1.1", 300),
                offering(aws(None, false), None, "2.0", 300),
            ],
        ),
        snapshot("gcp-x", vec![offering(gcp(None, "cpu"), None, "3.0", 300)]),
        snapshot("nebius-x", vec![offering(nebius("p1"), None, "4.0", 300)]),
        snapshot(
            "azure-x",
            vec![
                offering(azure("one", None), None, "5.0", 300),
                offering(azure("dup", None), None, "6.0", 300),
                offering(azure("old", None), None, "7.0", -1),
            ],
        ),
        snapshot(
            "azure-y",
            vec![offering(azure("dup", None), None, "6.5", 300)],
        ),
    ];
    for snapshot in &published {
        install(&state, snapshot.clone()).await;
    }
    let cases = [
        (aws(Some("us-east-2a"), true), Ok(("aws-x", "1.0"))),
        // A spot zone can be named by its stable zone ID.
        (aws(Some("use2-az2"), true), Ok(("aws-x", "1.1"))),
        (aws(Some("us-east-2c"), true), Err("not_found")),
        // On-demand AWS and all Azure prices apply to any zone in the region.
        (aws(Some("us-east-2c"), false), Ok(("aws-x", "2.0"))),
        (azure("one", Some("2")), Ok(("azure-x", "5.0"))),
        // Public GCP prices apply to any project; components must match exactly.
        (gcp(Some("any-project"), "cpu"), Ok(("gcp-x", "3.0"))),
        (gcp(Some("any-project"), "gpu"), Err("not_found")),
        // Nebius quotes are private to their project.
        (nebius("p1"), Ok(("nebius-x", "4.0"))),
        (nebius("p2"), Err("not_found")),
        (azure("dup", None), Err("ambiguous")),
        (azure("old", None), Err("stale")),
        // The machine type fixes the GPU count, so a key can leave it out. A key
        // that sends one must match it.
        (
            without_gpu_count(aws(Some("us-east-2a"), true)),
            Ok(("aws-x", "1.0")),
        ),
        (
            with_gpu_count(aws(Some("us-east-2a"), true), 4),
            Err("not_found"),
        ),
    ];
    let (status, response) = request(
        &state,
        "/v1/quotes",
        Some(json!({
            "scope": "tenant-a",
            "offerings": cases.iter().map(|(key, _)| key.clone()).collect::<Vec<_>>()
        })),
    )
    .await;
    assert_eq!(status, 200);
    // Whole results, as clients parse them: a quote is the stored offering with
    // the requested key, and an unavailable result has no snapshot ID.
    let results: Vec<Value> = cases
        .iter()
        .map(|(key, expected)| match expected {
            Ok((source, price)) => {
                let stored = published
                    .iter()
                    .find(|s| s.source == *source)
                    .and_then(|s| {
                        s.data
                            .offerings
                            .iter()
                            .find(|o| o.usd_per_hour.to_string() == *price)
                    })
                    .unwrap();
                let mut quote = serde_json::to_value(stored).unwrap();
                quote["key"] = with_gpu_count(key.clone(), stored.key.gpu_count);
                json!({"request": key, "quote": quote,
                    "snapshot_id": format!("{source}-generation"), "unavailable_reason": null})
            }
            Err(reason) => json!({"request": key, "quote": null, "unavailable_reason": reason}),
        })
        .collect();
    assert_eq!(
        response,
        json!({"currency": "USD", "unit": "vm_hour", "results": results})
    );

    let mut sources: Vec<_> = published.iter().collect();
    sources.sort_by(|a, b| a.source.cmp(&b.source));
    let now = Utc::now();
    let items: Vec<Value> = sources
        .iter()
        .flat_map(|s| {
            s.data.offerings.iter().map(
                move |o| json!({"offering": o, "snapshot_id": s.id, "fresh": o.expires_at > now}),
            )
        })
        .collect();
    let snapshots: Vec<_> = sources.iter().map(|s| &s.id).collect();
    assert_eq!(
        request(
            &state,
            "/v1/offerings?scope=tenant-a&include_stale=true",
            None
        )
        .await,
        (
            200,
            json!({"currency": "USD", "unit": "vm_hour", "snapshots": snapshots,
                "total": items.len(), "items": items})
        )
    );
}

#[tokio::test]
async fn one_request_can_quote_a_five_thousand_candidate_ranking() {
    let fixture = Fixture::new();
    let state = State::open(&fixture.config).await.unwrap();
    // GCP keys are the largest, about 590 bytes each.
    let component = |sku: &str, quantity: &str, unit: &str| json!({"sku_id": sku, "quantity": quantity, "usage_unit": unit, "usage_type": "Preemptible"});
    let key = json!({
        "provider": "gcp", "region": "us-central1", "zone": "us-central1-a",
        "machine_type": "a3-highgpu-8g", "gpu_count": 8, "spot": true,
        "project_id": "example-project-123456",
        "gcp_price_components": [
            component("0000-AAAA-1111", "8", "h"),
            component("0000-BBBB-2222", "208", "h"),
            component("0000-CCCC-3333", "1872", "GiBy.h"),
            component("0000-DDDD-4444", "23192823398400000", "By.s")
        ]
    });
    let body = |key: &Value, count: usize| json!({"scope": "tenant-a", "offerings": vec![key.clone(); count]});
    let ranking = body(&key, 5000);
    assert!(ranking.to_string().len() > 2_500_000);
    let (status, response) = request(&state, "/v1/quotes", Some(ranking)).await;
    assert_eq!(status, 200);
    assert_eq!(response["results"].as_array().unwrap().len(), 5000);
    // Both limits stay bounded.
    assert_eq!(
        request(&state, "/v1/quotes", Some(body(&key, 5001)))
            .await
            .0,
        400
    );
    let mut long = key;
    long["machine_type"] = json!("x".repeat(1000));
    assert_eq!(
        request(&state, "/v1/quotes", Some(body(&long, 5000)))
            .await
            .0,
        413
    );
}

#[test]
fn spot_and_on_demand_can_be_separate_sources_with_their_own_cadence() {
    use spotquote::model::Market;
    let fixture = Fixture::new();
    let mut config = fixture.config.clone();
    let mut spot = config.sources[0].clone();
    spot.market = Market::Spot;
    let mut on_demand = spot.clone();
    on_demand.id = "azure-a-on-demand".into();
    on_demand.market = Market::OnDemand;
    on_demand.refresh_seconds = 1800;
    on_demand.max_age_seconds = 3600;
    config.sources = vec![spot.clone(), on_demand.clone()];
    config.validate().unwrap();
    // A third source covering either market again would make quotes ambiguous.
    let mut both = spot.clone();
    both.id = "azure-a-both".into();
    both.market = Market::Both;
    config.sources.push(both);
    assert!(config.validate().is_err());

    let item = |sku: &str, price: f64| {
        json!({
            "type": "Consumption",
            "productName": "Virtual Machines NC H100",
            "skuName": sku,
            "isPrimaryMeterRegion": true,
            "currencyCode": "USD",
            "unitOfMeasure": "1 Hour",
            "tierMinimumUnits": 0,
            "effectiveStartDate": "2026-01-01T00:00:00Z",
            "armSkuName": "Standard_NC40ads_H100_v5",
            "armRegionName": "eastus",
            "retailPrice": price
        })
    };
    let event = raw_event(
        "azure",
        "retail_page",
        json!({"Items": [item("H100 Spot", 1.1), item("H100", 3.3)]}),
    );
    for (source, market_is_spot, price) in [(&spot, true, "1.1"), (&on_demand, false, "3.3")] {
        let data =
            service::offering::build(source, std::slice::from_ref(&event), Utc::now()).unwrap();
        assert_eq!(data.offerings.len(), 1);
        assert_eq!(data.offerings[0].key.spot, market_is_spot);
        assert_eq!(data.offerings[0].usd_per_hour.to_string(), price);
    }
    // Omitting the market means both: existing sources keep their identity and
    // published generations, as do sources that set every timing field.
    let source = |market: Option<&str>| {
        let mut value = json!({"id": "a", "scope": "s", "provider": "azure",
            "refresh_seconds": 120, "max_age_seconds": 300, "deadline_seconds": 240});
        if let Some(market) = market {
            value["market"] = json!(market);
        }
        parse_config(json!([value])).sources.remove(0)
    };
    // The fingerprint this source had before `market` and per-provider timing
    // defaults existed.
    assert_eq!(
        source(None).fingerprint(),
        "219ec3ddcc0dd5efdd9c7b1d81cd7718864e32632c99637312f8329ed649179d"
    );
    assert_eq!(
        source(None).fingerprint(),
        source(Some("both")).fingerprint()
    );
    assert_ne!(
        source(None).fingerprint(),
        source(Some("spot")).fingerprint()
    );
}

#[test]
fn successful_collections_keep_a_steady_cadence_from_their_start() {
    let mut source = Fixture::new().config.sources[0].clone();
    let started = Utc::now();
    let finished = started + chrono::Duration::seconds(100);
    assert_eq!(
        source.next_refresh(started, finished, 0),
        started + chrono::Duration::seconds(120)
    );
    // Failure backoff still runs from the end of the failed collection.
    assert_eq!(
        source.next_refresh(started, finished, 1),
        finished + chrono::Duration::seconds(240)
    );
    // With a 120 s refresh and a 240 s deadline, only quotes living 480 s
    // outlast every gap; 300 s quotes lapse once collection exceeds 150 s, so
    // `serve` warns. A slow cadence dominates instead.
    source.deadline_seconds = 240;
    assert_eq!(source.lapse_free_max_age(), 480);
    source.refresh_seconds = 1800;
    assert_eq!(source.lapse_free_max_age(), 1980 + 240);
}

#[test]
fn a_failed_collection_retries_before_the_current_quotes_expire() {
    let mut source = Fixture::new().config.sources[0].clone();
    let seconds = |n: i64| chrono::Duration::seconds(n);
    let jittered =
        |retry: chrono::DateTime<Utc>, interval: u64| retry + seconds((interval / 10) as i64);
    // A half-hourly source with hour-long quotes: the last generation was
    // observed at `observed`, and the next collection failed after 20 s.
    source.refresh_seconds = 1800;
    source.max_age_seconds = 3600;
    source.deadline_seconds = 240;
    let observed = Utc::now();
    let expires = observed + seconds(3600);
    let (started, finished) = (observed + seconds(1800), observed + seconds(1820));
    let backoff = jittered(
        source.next_refresh(started, finished, 1),
        source.refresh_interval(1),
    );
    assert!(backoff > expires);
    let retry = source.retry_before_expiry(backoff, finished, expires);
    // A retry that runs to its deadline still publishes by the expiry.
    assert_eq!(retry, expires - seconds(240));
    // A backoff that already leaves room is kept.
    let soon = finished + seconds(600);
    assert_eq!(source.retry_before_expiry(soon, finished, expires), soon);
    // Once there is no room left, backoff applies, so a failing source is not
    // retried in a loop.
    let late = expires - seconds(100);
    assert_eq!(source.retry_before_expiry(backoff, late, expires), backoff);
}

fn parse_config(sources: Value) -> Config {
    serde_json::from_value(json!({
        "listen": "127.0.0.1:0",
        "database": "unused",
        "clients": [{"token_file": "unused", "scopes": ["s"]}],
        "sources": sources
    }))
    .unwrap()
}

#[test]
fn existing_gcp_and_aws_sources_keep_their_published_generations() {
    // Fingerprints these sources had before the inventory check and GCP sources
    // without `gcp_machines` existed.
    let sources = parse_config(json!([
        {"id": "g", "scope": "s", "provider": "gcp", "credentials": "/run/catalog/gcp.json",
         "regions": ["us-central1"], "gcp_machines": [{"machine_type": "a3-highgpu-8g",
            "region": "us-central1", "zones": ["us-central1-a"], "gpu_model": "H100",
            "gpu_count": 8, "spot": true,
            "components": [{"sku_id": "x", "quantity": "1", "usage_unit": "h"}]}]},
        {"id": "a", "scope": "s", "provider": "aws", "market": "on_demand",
         "types": ["H100:8"], "regions": ["us-east-1"]}
    ]))
    .sources;
    assert_eq!(
        sources.iter().map(|s| s.fingerprint()).collect::<Vec<_>>(),
        [
            "b10d3c5bc6ac6352d00afbf702ab6074c6bd523167934ecf2803a3bc3777eca1",
            "c674182b621c9ba0dc78269070c2b160de9829338ddf27e0b109b6b8949cf21f"
        ]
    );
}

#[test]
fn price_list_mode_needs_gcp_machines_and_does_not_apply_to_nebius() {
    for source in [
        json!({"id": "g", "scope": "s", "provider": "gcp", "price_list_only": true}),
        json!({"id": "n", "scope": "s", "provider": "nebius", "projects": ["p"],
            "price_list_only": true}),
    ] {
        assert!(parse_config(json!([source])).validate().is_err());
    }
    let azure = json!([{"id": "a", "scope": "s", "provider": "azure", "price_list_only": true}]);
    assert!(parse_config(azure).validate().is_ok());
}

#[test]
fn default_timings_keep_quotes_fresh_through_slow_and_failed_collections() {
    let defaults = parse_config(json!([
        {"id": "aws", "scope": "s", "provider": "aws", "regions": ["us-east-2"]},
        {"id": "azure", "scope": "s", "provider": "azure"},
        {"id": "gcp", "scope": "s", "provider": "gcp"},
        {"id": "nebius", "scope": "s", "provider": "nebius", "projects": ["p"]}
    ]));
    defaults.validate().unwrap();
    let jittered = |seconds: u64| seconds + seconds / 10;
    for source in &defaults.sources {
        // `serve` warns about none of them.
        assert!(
            source.max_age_seconds >= source.lapse_free_max_age(),
            "{}",
            source.id
        );
        // Quotes outlast a collection that fails at its deadline followed by a
        // retry that runs to its deadline too.
        let failed_and_retried = jittered(source.refresh_seconds)
            + source.deadline_seconds
            + jittered(source.refresh_interval(1))
            + source.deadline_seconds;
        assert!(
            failed_and_retried <= source.max_age_seconds,
            "{}",
            source.id
        );
    }
    // An Azure collection that the retail API throttled took 226 s.
    assert!(defaults.sources[1].deadline_seconds >= 2 * 226);
    // Sources that set only a longer lifetime or a slower cadence still start
    // without a warning.
    let partial = parse_config(json!([
        {"id": "aws", "scope": "s", "provider": "aws", "regions": ["us-east-2"],
            "market": "spot", "max_age_seconds": 3600},
        {"id": "aws-on-demand", "scope": "s", "provider": "aws", "regions": ["us-east-2"],
            "market": "on_demand", "refresh_seconds": 1800, "max_age_seconds": 3600},
        {"id": "azure", "scope": "s", "provider": "azure", "max_age_seconds": 3600}
    ]));
    partial.validate().unwrap();
    for source in &partial.sources {
        assert!(
            source.max_age_seconds >= source.lapse_free_max_age(),
            "{}",
            source.id
        );
    }
}

async fn post_quotes(state: &State, body: Value, encoding: Option<&str>) -> (HeaderMap, Vec<u8>) {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/v1/quotes")
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("content-type", "application/json");
    if let Some(encoding) = encoding {
        builder = builder.header("accept-encoding", encoding);
    }
    let response = service::router(state.clone())
        .oneshot(builder.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), 64 * 1024 * 1024)
        .await
        .unwrap();
    (headers, body.to_vec())
}

#[tokio::test]
async fn rankings_are_gzipped_only_for_clients_that_accept_it() {
    let fixture = Fixture::new();
    let state = State::open(&fixture.config).await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    service::refresh(&state, &fixture.config.sources[0], provider(&calls, false))
        .await
        .unwrap();
    let key = quote_body("tenant-a")["offerings"][0].clone();
    let ranking =
        |count: usize| json!({"scope": "tenant-a", "offerings": vec![key.clone(); count]});

    let (headers, plain) = post_quotes(&state, ranking(100), None).await;
    assert!(headers.get("content-encoding").is_none());
    let plain: Value = serde_json::from_slice(&plain).unwrap();
    assert!(!plain["results"][99]["quote"].is_null());

    let (headers, gzipped) = post_quotes(&state, ranking(100), Some("gzip, deflate")).await;
    assert_eq!(headers["content-encoding"], "gzip");
    let mut decoded = vec![];
    flate2::read::GzDecoder::new(gzipped.as_slice())
        .read_to_end(&mut decoded)
        .unwrap();
    assert!(gzipped.len() * 10 < decoded.len());
    assert_eq!(serde_json::from_slice::<Value>(&decoded).unwrap(), plain);

    // A single-key lookup is too small to be worth compressing.
    let (headers, single) = post_quotes(&state, ranking(1), Some("gzip")).await;
    assert!(headers.get("content-encoding").is_none());
    assert_eq!(
        serde_json::from_slice::<Value>(&single).unwrap()["results"][0],
        plain["results"][0]
    );
}
