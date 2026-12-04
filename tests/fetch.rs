use anyhow::Result;

#[test]
fn model_selectors_do_not_confuse_h100_h200_or_other_generations() {
    use spotquote::gpu::{GpuType::*, matches_aws, matches_text};
    assert!(matches_text(&[H100], "NVIDIA H100-SXM-80GB"));
    assert!(!matches_text(&[H100], "NVIDIA H1000"));
    assert!(!matches_text(&[H100], "gpu-h200-sxm"));
    assert!(matches_aws(&[H100], "p5.48xlarge"));
    assert!(!matches_aws(&[H100], "p5en.48xlarge"));
    assert!(matches_aws(&[H200], "p5en.48xlarge"));
    assert!(matches_aws(&[A100], "p4de.24xlarge"));
    let xml = "<response><instanceTypeSet>\
               <item><instanceType>p5.48xlarge</instanceType><gpuInfo><gpus>\
               <item><count>8</count><name>H100</name></item></gpus></gpuInfo></item>\
               <item><instanceType>p5en.48xlarge</instanceType><gpuInfo><gpus>\
               <item><count>8</count><name>H200</name></item></gpus></gpuInfo></item>\
               </instanceTypeSet></response>";
    let (filtered, names) = providers::aws::gpu_inventory_for(xml, &[H100]).unwrap();
    assert_eq!(names, ["p5.48xlarge"]);
    assert!(!filtered.contains("H200"));
}

#[test]
fn model_selection_preserves_correct_vm_components_and_azure_implicit_a100_names() {
    use spotquote::gpu::GpuType::*;
    for (description, group, types, expected) in [
        ("Nvidia H200 141GB GPU", "GPU", vec![H100], false),
        ("Nvidia H100 80GB GPU", "GPU", vec![H100], true),
        (
            "Spot Preemptible A3Ultra Core running in US",
            "CPU",
            vec![H100],
            false,
        ),
        (
            "Spot Preemptible A3Ultra Core running in US",
            "CPU",
            vec![H200],
            true,
        ),
        ("A3Mega Instance Ram running in US", "RAM", vec![H100], true),
        ("A2 Instance Core running in US", "CPU", vec![A100], true),
    ] {
        assert_eq!(
            providers::gcp::selected_sku(
                &serde_json::json!({"description":description,"category":{"resourceGroup":group}}),
                &types
            ),
            expected,
            "{description}"
        );
    }
    let filter = providers::azure::selected_filter(Selection::Gpu, &[A100]);
    assert!(filter.contains("Standard_ND96asr_v4"));
    assert!(filter.contains("contains(armSkuName, 'A100')"));
    assert!(!filter.contains("H100"));
}

#[test]
fn aws_gpu_price_filter_uses_discovered_counts_and_region_without_dropping_terms() {
    let counts = spotquote::providers::aws_pricing::positive_gpu_counts(&serde_json::json!({
        "AttributeValues": [
            {"Value": "NA"},
            {"Value": "0"},
            {"Value": "0.25"},
            {"Value": "8"},
            {"Value": "128"}
        ]
    }))
    .unwrap();
    assert_eq!(counts, ["0.25", "8", "128"]);
    let request =
        spotquote::providers::aws_pricing::product_request("us-east-2", &counts, "next-page")
            .unwrap();
    assert_eq!(
        request["Filters"],
        serde_json::json!([
            {"Type":"ANY_OF","Field":"gpu","Value":"0.25,8,128"},
            {"Type":"TERM_MATCH","Field":"regionCode","Value":"us-east-2"},
            {"Type":"TERM_MATCH","Field":"operatingSystem","Value":"Linux"},
            {"Type":"TERM_MATCH","Field":"tenancy","Value":"Shared"},
            {"Type":"TERM_MATCH","Field":"preInstalledSw","Value":"NA"},
            {"Type":"TERM_MATCH","Field":"capacitystatus","Value":"Used"},
            {"Type":"TERM_MATCH","Field":"marketoption","Value":"OnDemand"},
            {"Type":"TERM_MATCH","Field":"operation","Value":"RunInstances"}
        ])
    );
    assert_eq!(request["NextToken"], "next-page");
    assert!(spotquote::providers::aws_pricing::product_request("us-east-2", &[], "").is_err());
}
use async_trait::async_trait;
use serde_json::json;
use spotquote::{
    CatalogService, Context, Provider,
    http::{Http, next_url},
    model::{Event, Selection},
    providers,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Barrier, mpsc};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path, query_param},
};

enum Work {
    Pages(String),
    Csv(&'static str),
    Barrier(Arc<Barrier>),
    Fail,
    ScopeFailure,
    Hang,
}
struct Fixture {
    name: &'static str,
    work: Work,
}
#[async_trait]
impl Provider for Fixture {
    fn name(&self) -> &'static str {
        self.name
    }
    async fn fetch(&self, ctx: Context) -> Result<()> {
        match &self.work {
            Work::Pages(url) => {
                providers::pages(
                    &ctx,
                    url,
                    Some("fixture-token"),
                    "page",
                    "global",
                    "Items",
                    false,
                )
                .await?;
            }
            Work::Csv(csv) => {
                providers::aws::csv_records(&ctx, "region", "fixture", csv.as_bytes()).await?
            }
            Work::Barrier(barrier) => {
                barrier.wait().await;
                ctx.emit("record", "all", "fixture", json!({"price": "1.23456789"}))
                    .await?;
            }
            Work::Fail => anyhow::bail!("fixture failure"),
            Work::ScopeFailure => {
                let _ = ctx
                    .failure("region", &anyhow::anyhow!("permission denied"))
                    .await;
                std::future::pending::<()>().await;
            }
            Work::Hang => std::future::pending::<()>().await,
        }
        Ok(())
    }
}
async fn collect(providers: Vec<Arc<dyn Provider>>) -> Vec<Event> {
    collect_selected(providers, Selection::All).await
}
async fn collect_selected(providers: Vec<Arc<dyn Provider>>, selection: Selection) -> Vec<Event> {
    let service = CatalogService {
        selection,
        types: Vec::new(),
        gpu_selectors: Vec::new(),
        providers,
        requests_per_second: Some(1000),
        region_concurrency: 2,
        deadline: Duration::from_secs(2),
    };
    let (tx, mut rx) = mpsc::channel(1);
    let reader = async {
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event)
        }
        events
    };
    let (result, events) = tokio::join!(service.fetch(tx), reader);
    result.unwrap();
    events
}
fn fixture(work: Work) -> Arc<dyn Provider> {
    Arc::new(Fixture {
        name: "fixture",
        work,
    })
}
fn complete(events: &[Event]) -> bool {
    events
        .iter()
        .find(|e| e.kind == "provider_finished")
        .unwrap()
        .data["status"]
        == "complete"
}

#[tokio::test]
async fn follows_pagination_and_preserves_unknown_fields_and_empty_pages() {
    let server = MockServer::start().await;
    Mock::given(path("/catalog"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Items": [{"newProviderField": {"price": "0.0000123456789"}}],
            "NextPageLink": format!("{}/next", server.uri())
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/next"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"Items":[], "NextPageLink":null})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let events = collect(vec![fixture(Work::Pages(format!(
        "{}/catalog",
        server.uri()
    )))])
    .await;
    assert!(complete(&events));
    let pages: Vec<_> = events.iter().filter(|e| e.kind == "page").collect();
    assert_eq!(pages.len(), 2);
    assert_eq!(
        pages[0].data["Items"][0]["newProviderField"]["price"],
        "0.0000123456789"
    );
    assert!(events.iter().all(|e| e.run_id == events[0].run_id));
    assert_eq!(events.last().unwrap().kind, "run_finished");
    assert!(
        !serde_json::to_string(&events)
            .unwrap()
            .contains("fixture-token")
    );
}

#[tokio::test]
async fn follows_token_pagination_without_losing_initial_query() {
    let server = MockServer::start().await;
    Mock::given(path("/catalog"))
        .and(query_param("pageSize", "100"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"Items":[],"nextPageToken":"abc+/="})),
        )
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/catalog"))
        .and(query_param("pageSize", "100"))
        .and(query_param("pageToken", "abc+/="))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"Items":[{"id":2}]})))
        .expect(1)
        .mount(&server)
        .await;
    let events = collect(vec![fixture(Work::Pages(format!(
        "{}/catalog?pageSize=100",
        server.uri()
    )))])
    .await;
    assert!(complete(&events));
    assert_eq!(events.iter().filter(|e| e.kind == "page").count(), 2);
}

#[tokio::test]
async fn repeated_cursors_fail_instead_of_looping() {
    let server = MockServer::start().await;
    let url = format!("{}/catalog", server.uri());
    Mock::given(path("/catalog"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"Items":[],"NextPageLink":url})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let events = collect(vec![fixture(Work::Pages(url))]).await;
    assert!(!complete(&events));
    assert!(
        events
            .iter()
            .any(|e| e.kind == "error" && e.data["message"] == "repeated pagination cursor")
    );
}

#[tokio::test]
async fn http_failure_keeps_previous_pages_and_redacts_response_body() {
    let server = MockServer::start().await;
    Mock::given(path("/catalog"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"Items":[{"id":1}],"NextPageLink":"/denied"})),
        )
        .mount(&server)
        .await;
    Mock::given(path("/denied"))
        .respond_with(ResponseTemplate::new(403).set_body_string("secret-echoed-by-provider"))
        .expect(1)
        .mount(&server)
        .await;
    let events = collect(vec![fixture(Work::Pages(format!(
        "{}/catalog",
        server.uri()
    )))])
    .await;
    assert!(!complete(&events));
    assert_eq!(events.iter().filter(|e| e.kind == "page").count(), 1);
    assert!(
        !serde_json::to_string(&events)
            .unwrap()
            .contains("secret-echoed")
    );
}

#[tokio::test]
async fn providers_start_together() {
    let barrier = Arc::new(Barrier::new(2));
    let events = collect(vec![
        Arc::new(Fixture {
            name: "a",
            work: Work::Barrier(barrier.clone()),
        }),
        Arc::new(Fixture {
            name: "b",
            work: Work::Barrier(barrier),
        }),
    ])
    .await;
    assert_eq!(events.iter().filter(|e| e.kind == "record").count(), 2);
    assert!(
        events
            .last()
            .unwrap()
            .data
            .as_array()
            .unwrap()
            .iter()
            .all(|o| o["status"] == "complete")
    );
}

#[tokio::test(start_paused = true)]
async fn deadline_emits_partial_terminal_event() {
    let events = collect(vec![fixture(Work::Hang)]).await;
    assert!(!complete(&events));
    assert_eq!(events.last().unwrap().kind, "run_finished");
}

#[tokio::test]
async fn aws_csv_preserves_metadata_quotes_cpu_and_reserved_rows() {
    let csv = "FormatVersion,1\n\
               OfferCode,AmazonEC2\n\
               Version,123\n\
               PublicationDate,date\n\
               Disclaimer,terms\n\
               SKU,TermType,PricePerUnit,Description\n\
               cpu,OnDemand,0.123456789,\"comma, and \"\"quote\"\"\"\n\
               cpu,Reserved,0.01,\n";
    let events = collect(vec![fixture(Work::Csv(csv))]).await;
    assert!(complete(&events));
    let rows: Vec<_> = events.iter().filter(|e| e.kind == "retail_row").collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].data["PricePerUnit"], "0.123456789");
    assert_eq!(rows[0].data["Description"], "comma, and \"quote\"");
    assert_eq!(rows[1].data["Description"], "");
    assert!(events.iter().any(|e| e.kind == "retail_metadata"));
}

#[tokio::test]
async fn truncated_aws_rows_do_not_claim_complete() {
    let events = collect(vec![fixture(Work::Csv(
        "a,b\na,b\na,b\na,b\na,b\nSKU,Price\ncpu,1\ngpu\n",
    ))])
    .await;
    assert!(!complete(&events));
    assert_eq!(events.iter().filter(|e| e.kind == "retail_row").count(), 1);
}

#[tokio::test]
async fn retries_rate_limits_and_honors_retry_after() {
    let server = MockServer::start().await;
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    Mock::given(method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(429).insert_header("Retry-After", "1")
            } else {
                ResponseTemplate::new(200).set_body_json(json!({"ok":true}))
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    let start = std::time::Instant::now();
    let result = Http::new(1000)
        .unwrap()
        .json(&server.uri(), None)
        .await
        .unwrap();
    assert_eq!(result["ok"], true);
    assert!(start.elapsed() >= Duration::from_secs(1));
}

#[tokio::test]
async fn long_cooldowns_fail_without_retrying_early() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "121"))
        .expect(1)
        .mount(&server)
        .await;
    assert!(
        Http::new(1000)
            .unwrap()
            .json(&server.uri(), None)
            .await
            .unwrap_err()
            .to_string()
            .contains("cooldown")
    );
}

#[test]
fn pagination_cannot_leak_auth_to_another_origin() {
    for next in [
        "https://evil.example/page",
        "http://api.example/page",
        "https://api.example:444/page",
    ] {
        assert!(next_url("https://api.example/page", next).is_err());
    }
    assert_eq!(
        next_url("https://api.example/page", "?next=2").unwrap(),
        "https://api.example/page?next=2"
    );
}

#[test]
fn aws_xml_decodes_cursors_and_rejects_broken_fields() {
    assert_eq!(
        providers::aws::xml_values(
            "<response><nextToken>a&amp;b</nextToken></response>",
            "nextToken"
        )
        .unwrap(),
        ["a&b"]
    );
    assert!(providers::aws::xml_values("<response><nextToken>a", "nextToken").is_err());
}

#[test]
fn nebius_spot_quote_requests_dynamic_spot_pricing() {
    let spot = providers::nebius::estimate_request("project", "platform", "preset", true);
    let spec = &spot["resourceSpecs"][0]["spec"]["spec"];
    assert_eq!(spec["preemptible"]["onPreemption"], "STOP");
    assert_eq!(spec["followsSpotPrice"], json!({}));
    assert_eq!(spec["resources"]["preset"], "preset");
    let ondemand = providers::nebius::estimate_request("project", "platform", "preset", false);
    assert!(
        ondemand["resourceSpecs"][0]["spec"]["spec"]
            .get("preemptible")
            .is_none()
    );
}

#[tokio::test]
async fn gpu_csv_keeps_all_terms_and_fields_only_for_positive_gpu_counts() {
    let csv = "a,b\na,b\na,b\na,b\na,b\n\
               SKU,GPU,TermType,Price\n\
               cpu,,OnDemand,1\n\
               zero,0,OnDemand,2\n\
               gpu,8,Reserved,3.123456789\n\
               fraction,0.25,OnDemand,4\n";
    let events = collect_selected(vec![fixture(Work::Csv(csv))], Selection::Gpu).await;
    assert!(complete(&events));
    let rows: Vec<_> = events.iter().filter(|e| e.kind == "retail_row").collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].data["TermType"], "Reserved");
    assert_eq!(rows[0].data["Price"], "3.123456789");
    assert!(events.iter().all(|e| e.selection == Selection::Gpu));
}

#[test]
fn gpu_inventory_preserves_nested_hardware_and_pagination() {
    let xml = "<response><instanceTypeSet>\
               <item><instanceType>cpu.large</instanceType>\
               <memoryInfo><size>4</size></memoryInfo></item>\
               <item><instanceType>future-gpu.large</instanceType>\
               <gpuInfo><gpus><item><name>NEW GPU</name><count>4</count></item></gpus></gpuInfo>\
               <memoryInfo><size>512</size></memoryInfo></item>\
               </instanceTypeSet><nextToken>a&amp;b</nextToken></response>";
    let (filtered, names) = providers::aws::gpu_inventory(xml).unwrap();
    assert_eq!(names, ["future-gpu.large"]);
    assert!(!filtered.contains("cpu.large"));
    assert!(filtered.contains("<name>NEW GPU</name>"));
    assert!(filtered.contains("<size>512</size>"));
    assert_eq!(
        providers::aws::xml_values(&filtered, "nextToken").unwrap(),
        ["a&b"]
    );
}

#[test]
fn gcp_gpu_selection_keeps_vm_components_and_drops_unrelated_cpu() {
    for (group, description, expected) in [
        ("GPU", "Nvidia new accelerator", true),
        (
            "CPU",
            "Spot Preemptible A3Ultra Core running in Singapore",
            true,
        ),
        ("RAM", "G4 Instance Ram running in US", true),
        (
            "N1Standard",
            "N1 Predefined Instance Core running in US",
            true,
        ),
        ("LocalSSD", "SSD backed Local Storage", true),
        ("CPU", "C3 Instance Core running in US", false),
        ("RAM", "N2 Instance Ram running in US", false),
        ("Network", "Internet Egress", false),
    ] {
        assert_eq!(
            providers::gcp::gpu_related_sku(
                &json!({"category":{"resourceGroup":group},"description":description})
            ),
            expected,
            "{description}"
        );
    }
}

#[test]
fn azure_gpu_filter_includes_graphics_and_excludes_fpga_families() {
    let filter = providers::azure::retail_filter(Selection::Gpu);
    for family in ["NC", "ND", "NG", "NV"] {
        assert!(filter.contains(&format!("Standard_{family}")));
    }
    assert!(!filter.contains("Standard_NP"));
    assert_eq!(
        providers::azure::retail_filter(Selection::All),
        "serviceName eq 'Virtual Machines'"
    );
}

#[test]
fn nebius_gpu_selection_uses_resource_counts_instead_of_names() {
    assert!(providers::nebius::gpu_preset(
        &json!({"name":"new-preset","resources":{"gpuCount":1}})
    ));
    assert!(!providers::nebius::gpu_preset(
        &json!({"name":"8vcpu-32gb","resources":{"vcpuCount":8}})
    ));
    assert!(!providers::nebius::gpu_preset(
        &json!({"resources":{"gpuCount":0}})
    ));
}

#[test]
fn absent_nebius_sku_is_distinct_from_a_bad_quote_request() {
    let no_sku = json!({
        "code": 3,
        "message": "get resource costs: resolve sku: unresolved sku: \
                    there is no SKU for the resource"
    });
    assert!(providers::nebius::quote_unavailable(&no_sku));
    assert!(!providers::nebius::quote_unavailable(
        &json!({"code":3,"message":"invalid resource specification"})
    ));
    assert!(!providers::nebius::quote_unavailable(
        &json!({"code":7,"message":"permission denied"})
    ));
}

#[tokio::test]
async fn one_failed_cloud_cancels_a_hanging_cloud_immediately() {
    let events = tokio::time::timeout(
        Duration::from_millis(500),
        collect(vec![
            Arc::new(Fixture {
                name: "slow",
                work: Work::Hang,
            }),
            Arc::new(Fixture {
                name: "denied",
                work: Work::Fail,
            }),
        ]),
    )
    .await
    .expect("must cancel other clouds without waiting for their deadline");
    let outcomes = events.last().unwrap().data.as_array().unwrap();
    assert!(
        outcomes
            .iter()
            .any(|o| o["provider"] == "denied" && o["status"] == "failed")
    );
    assert!(
        outcomes
            .iter()
            .any(|o| o["provider"] == "slow" && o["status"] == "cancelled")
    );
    assert_eq!(events.iter().filter(|e| e.kind == "error").count(), 1);
}

#[tokio::test]
async fn reported_scope_failure_cancels_all_even_if_adapter_swallows_it() {
    let events = tokio::time::timeout(
        Duration::from_millis(500),
        collect(vec![
            Arc::new(Fixture {
                name: "aws",
                work: Work::ScopeFailure,
            }),
            Arc::new(Fixture {
                name: "azure",
                work: Work::Hang,
            }),
        ]),
    )
    .await
    .expect("reported scope failures must cancel all providers");
    let outcomes = events.last().unwrap().data.as_array().unwrap();
    assert!(
        outcomes
            .iter()
            .any(|o| o["provider"] == "aws" && o["status"] == "failed")
    );
    assert!(
        outcomes
            .iter()
            .any(|o| o["provider"] == "azure" && o["status"] == "cancelled")
    );
}
