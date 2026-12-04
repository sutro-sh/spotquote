use serde_json::{Value, json};
use spotquote::{model::Event, skypilot};
use std::path::PathBuf;

fn event(provider: &str, kind: &str, data: Value) -> Event {
    serde_json::from_value(json!({
        "schema_version": 1,
        "selection": "gpu",
        "types": ["H100"],
        "run_id": "test",
        "provider": provider,
        "kind": kind,
        "scope": "region",
        "fetched_at": "2026-11-10T23:00:00Z",
        "source": "fixture",
        "data": data
    }))
    .unwrap()
}
fn finish(events: &mut Vec<Event>) {
    events.push(event("all", "run_finished", json!([{"status":"complete"}])));
}
fn temp() -> PathBuf {
    let path = std::env::temp_dir().join(format!("spotquote-export-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&path).unwrap();
    path
}
fn csv(dir: &std::path::Path, cloud: &str, rows: &str) {
    std::fs::create_dir_all(dir.join(cloud)).unwrap();
    std::fs::write(
        dir.join(cloud).join("vms.csv"),
        format!(
            "InstanceType,AcceleratorName,AcceleratorCount,Region,AvailabilityZone,\
             vCPUs,MemoryGiB,Price,SpotPrice\n{rows}"
        ),
    )
    .unwrap();
}
fn azure(instance: &str, price: f64, time: &str) -> Value {
    json!({
        "type": "Consumption",
        "productName": "Virtual Machines NC H100",
        "skuName": "H100 Spot",
        "isPrimaryMeterRegion": true,
        "currencyCode": "USD",
        "unitOfMeasure": "1 Hour",
        "tierMinimumUnits": 0,
        "effectiveStartDate": time,
        "armSkuName": instance,
        "armRegionName": "region",
        "retailPrice": price
    })
}
#[tokio::test]
async fn prices_come_from_snapshot_count_is_corrected_and_output_is_sorted() {
    let dir = temp();
    csv(
        &dir,
        "azure",
        "Standard_NC40ads_H100_v5,H100,1,region,,40,320,0.01,0.01\n\
         Standard_ND96isr_H100_v5,H100,12,region,,96,1900,999,999\n",
    );
    let mut events = vec![
        event("azure", "provider_started", json!({})),
        event(
            "azure",
            "retail_page",
            json!({"Items":[
        azure("Standard_NC40ads_H100_v5",2.0,"2026-11-01T00:00:00Z"),
        azure("Standard_ND96isr_H100_v5",8.0,"2026-11-01T00:00:00Z"),
        azure("Standard_NC40ads_H100_v5",100.0,"2026-01-01T00:00:00Z"),
        azure("Standard_NC40ads_H100_v5",0.1,"2027-01-01T00:00:00Z")]}),
        ),
    ];
    finish(&mut events);
    let export = skypilot::build(&events, &dir, &["H100".parse().unwrap()], None, true)
        .await
        .unwrap();
    assert_eq!(
        export.resources["ordered"][0]["instance_type"],
        "Standard_ND96isr_H100_v5"
    );
    let one = skypilot::build(&events, &dir, &["H100:1".parse().unwrap()], Some(3.0), true)
        .await
        .unwrap();
    assert_eq!(one.resources["ordered"].as_array().unwrap().len(), 1);
    assert_eq!(
        one.resources["ordered"][0],
        json!({"infra":"azure/region","instance_type":"Standard_NC40ads_H100_v5","use_spot":true})
    );
    assert!(
        skypilot::build(&events, &dir, &["H100:1".parse().unwrap()], Some(1.0), true)
            .await
            .is_err()
    );
    let path = dir.join("placement.json");
    skypilot::write_new(&path, &one.resources).unwrap();
    assert!(skypilot::write_new(&path, &json!({"ordered":[]})).is_err());
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap(),
        one.resources
    );
    events.last_mut().unwrap().data = json!([{"status":"failed"}]);
    assert!(
        skypilot::build(&events, &dir, &[], None, false)
            .await
            .is_err()
    );
    std::fs::remove_dir_all(dir).unwrap();
}
#[tokio::test]
async fn aws_uses_stable_zone_id_and_nebius_uses_whole_vm_quote() {
    let dir = temp();
    csv(
        &dir,
        "aws",
        "p5.4xlarge,H100,1,region,stable-az,16,256,999,999\n",
    );
    csv(
        &dir,
        "nebius",
        "gpu-h100-sxm_1gpu-16vcpu-200gb,H100,1,region,,16,200,999,999\n",
    );
    let mut events = vec![
        event("aws", "provider_started", json!({})),
        event("nebius", "provider_started", json!({})),
        event(
            "aws",
            "zone_page",
            json!({
                "xml": "<response><availabilityZoneInfo><item>\
                        <zoneName>region-a</zoneName><zoneId>stable-az</zoneId>\
                        </item></availabilityZoneInfo></response>"
            }),
        ),
        event(
            "aws",
            "spot_page",
            json!({
                "xml": "<response><spotPriceHistorySet><item>\
                        <instanceType>p5.4xlarge</instanceType>\
                        <availabilityZone>region-a</availabilityZone>\
                        <productDescription>Linux/UNIX</productDescription>\
                        <timestamp>2026-11-10T22:00:00Z</timestamp><spotPrice>2</spotPrice>\
                        </item></spotPriceHistorySet></response>"
            }),
        ),
        event(
            "nebius",
            "project_page",
            json!({"items":[{"metadata":{"id":"p"},"spec":{"region":"region"}}]}),
        ),
        event(
            "nebius",
            "compute_quote",
            json!({
                "request": {"resourceSpecs": [{"spec": {
                    "metadata": {"parentId": "p"},
                    "spec": {
                        "preemptible": {},
                        "resources": {"platform": "gpu-h100-sxm", "preset": "1gpu-16vcpu-200gb"}
                    }
                }}]},
                "response": {
                    "currency": "usd",
                    "totalCosts": [{
                        "aggregationUnit": {"unit": "hour"},
                        "general": {"total": {"cost": "0.79"}}
                    }]
                }
            }),
        ),
    ];
    finish(&mut events);
    let export = skypilot::build(&events, &dir, &["H100:1".parse().unwrap()], None, true)
        .await
        .unwrap();
    assert_eq!(export.resources["ordered"][0]["infra"], "nebius/region");
    assert_eq!(
        export.resources["ordered"][1]["infra"],
        "aws/region/stable-az"
    );
    std::fs::remove_dir_all(dir).unwrap();
}
fn component(group: &str, desc: &str, units: i32, unit: &str) -> Value {
    json!({
        "skuId": group,
        "description": desc,
        "category": {
            "resourceFamily": "Compute",
            "resourceGroup": group,
            "usageType": "Preemptible"
        },
        "serviceRegions": ["region"],
        "pricingInfo": [{
            "effectiveTime": "2026-01-01T00:00:00Z",
            "pricingExpression": {
                "usageUnit": unit,
                "tieredRates": [{
                    "startUsageAmount": 0,
                    "unitPrice": {"currencyCode": "USD", "units": units.to_string(), "nanos": 0}
                }]
            }
        }]
    })
}
#[tokio::test]
async fn gcp_assembles_all_components_and_emits_exact_gpu_count() {
    let dir = temp();
    csv(
        &dir,
        "gcp",
        "a3-highgpu-1g,,,region,zone,26,234,999,999\na3-highgpu-8g,,,region,zone,208,1872,999,999\n",
    );
    // A3 machines come with Local SSD, billed as storage per GiB-month:
    // 750 GiB x 0.73 / 730 hours adds 0.75 an hour to a3-highgpu-1g.
    let mut local_ssd = component(
        "LocalSSD",
        "SSD backed Local Storage attached to Spot Preemptible VMs",
        0,
        "GiBy.mo",
    );
    local_ssd["category"]["resourceFamily"] = json!("Storage");
    local_ssd["pricingInfo"][0]["pricingExpression"]["tieredRates"][0]["unitPrice"]["nanos"] =
        json!(730_000_000);
    // GCP sells A3 High below eight GPUs as spot only, though it lists on-demand rates.
    let on_demand = |group: &str, desc: &str, unit: &str| {
        let mut sku = component(group, desc, 1, unit);
        sku["category"]["usageType"] = json!("OnDemand");
        if group == "LocalSSD" {
            sku["category"]["resourceFamily"] = json!("Storage");
        }
        sku
    };
    let mut events = vec![
        event("gcp", "provider_started", json!({})),
        event(
            "gcp",
            "sku_page",
            json!({"skus": [
                component("CPU", "Spot Preemptible A3 Instance Core running in region", 1, "h"),
                component("RAM", "Spot Preemptible A3 Instance Ram running in region", 1, "GiBy.h"),
                component("GPU", "Nvidia H100 80GB GPU attached to Spot Preemptible VMs", 1, "h"),
                on_demand("CPU", "A3 Instance Core running in region", "h"),
                on_demand("RAM", "A3 Instance Ram running in region", "GiBy.h"),
                on_demand("GPU", "Nvidia H100 80GB GPU running in region", "h"),
                on_demand("LocalSSD", "SSD backed Local Storage", "GiBy.mo"),
                local_ssd
            ]}),
        ),
    ];
    finish(&mut events);
    let selectors = vec!["H100:1".parse().unwrap()];
    let export = skypilot::build(&events, &dir, &selectors, Some(262.0), false)
        .await
        .unwrap();
    assert_eq!(
        export.resources,
        json!({"ordered": [{
            "infra": "gcp/region/zone",
            "instance_type": "a3-highgpu-1g",
            "use_spot": true,
            "accelerators": {"H100": 1}
        }]})
    );
    // 26 + 234 + 1 + 0.75: over 261.5 only because the Local SSD counts.
    assert!(
        skypilot::build(&events, &dir, &selectors, Some(261.5), false)
            .await
            .is_err()
    );
    events[1].data["skus"].as_array_mut().unwrap().pop();
    assert!(
        skypilot::build(&events, &dir, &selectors, None, false)
            .await
            .is_err()
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a100_40gb_does_not_borrow_the_80gb_price() {
    let dir = temp();
    csv(&dir, "gcp", "a2-highgpu-8g,,,region,zone,96,680,999,999\n");
    let mut gpu80 = component(
        "GPU",
        "Nvidia Tesla A100 80GB GPU attached to Spot Preemptible VMs",
        10,
        "h",
    );
    gpu80["skuId"] = json!("gpu80");
    let mut events = vec![
        event("gcp", "provider_started", json!({})),
        event(
            "gcp",
            "sku_page",
            json!({"skus": [
                component("CPU", "Spot Preemptible A2 Instance Core running in region", 1, "h"),
                component("RAM", "Spot Preemptible A2 Instance Ram running in region", 1, "GiBy.h"),
                component("GPU", "Nvidia Tesla A100 GPU attached to Spot Preemptible VMs", 1, "h"),
                gpu80
            ]}),
        ),
    ];
    finish(&mut events);
    let selectors = vec!["A100:8".parse().unwrap()];
    let export = skypilot::build(&events, &dir, &selectors, Some(98.5), true)
        .await
        .unwrap();
    assert_eq!(
        export.resources["ordered"][0]["accelerators"],
        json!({"A100":8})
    );
    assert!(
        skypilot::build(&events, &dir, &selectors, Some(97.5), true)
            .await
            .is_err()
    );
    std::fs::remove_dir_all(dir).unwrap();
}
