use rust_decimal::Decimal;
use serde_json::{Value, json};
use spotquote::{
    model::Event,
    prices::{self, Query},
};

fn event(provider: &str, kind: &str, data: Value) -> Event {
    serde_json::from_value(json!({"schema_version":1,"selection":"gpu","types":["H100"],"run_id":"test","provider":provider,"kind":kind,"scope":"region","fetched_at":"2026-11-10T23:00:00Z","source":"fixture","data":data})).unwrap()
}
fn scoped(mut event: Event, scope: &str) -> Event {
    event.scope = scope.into();
    event
}
/// Azure's Resource SKUs listing for one region, where the subscription can use
/// `count` VM sizes.
fn azure_skus(region: &str, sizes: &[&str], count: u64) -> Event {
    let value: Vec<Value> = sizes
        .iter()
        .map(|name| json!({"resourceType":"virtualMachines","name":name,"locations":[region]}))
        .collect();
    scoped(
        event(
            "azure",
            "resource_sku_page",
            json!({"value":value,"virtual_machine_skus":count + 10,"unrestricted_virtual_machine_skus":count}),
        ),
        region,
    )
}
fn finish(events: &mut Vec<Event>) {
    events.push(event("all", "run_finished", json!([{"status":"complete"}])));
}
fn query(selectors: &[&str]) -> Query {
    Query {
        selectors: selectors.iter().map(|s| s.parse().unwrap()).collect(),
        nebius_projects: vec![],
        spot: None,
        regions: vec![],
        max_gpu_hour: None,
        limit: None,
        distinct_table_lines: false,
        price_list_only: false,
    }
}
fn started() -> chrono::DateTime<chrono::Utc> {
    "2026-11-10T23:30:00Z".parse().unwrap()
}
fn azure(instance: &str, spot: bool, price: f64) -> Value {
    azure_in("region", instance, spot, price)
}
fn azure_in(region: &str, instance: &str, spot: bool, price: f64) -> Value {
    json!({"type":"Consumption","productName":"Virtual Machines NC H100","skuName":if spot {"H100 Spot"} else {"H100"},"isPrimaryMeterRegion":true,"currencyCode":"USD","unitOfMeasure":"1 Hour","tierMinimumUnits":0,"effectiveStartDate":"2026-11-01T00:00:00Z","armSkuName":instance,"armRegionName":region,"retailPrice":price})
}
fn rows(events: &[Event], query: &Query) -> Vec<(String, String, bool, String)> {
    prices::build(events, query, started())
        .unwrap()
        .rows
        .into_iter()
        .map(|r| {
            (
                r.provider,
                r.machine_type,
                r.spot,
                r.usd_per_gpu_hour.to_string(),
            )
        })
        .collect()
}

#[test]
fn rows_are_cheapest_per_gpu_first_and_filters_apply() {
    let mut events = vec![
        event("azure", "provider_started", json!({})),
        event("nebius", "provider_started", json!({})),
        event(
            "azure",
            "retail_page",
            json!({"Items":[
                azure("Standard_NC40ads_H100_v5", true, 3.0),
                azure("Standard_NC40ads_H100_v5", false, 6.98),
                azure("Standard_ND96isr_H100_v5", true, 16.0),
                azure("Standard_ND96isr_H100_v5", false, 98.32)]}),
        ),
        azure_skus(
            "region",
            &["Standard_NC40ads_H100_v5", "Standard_ND96isr_H100_v5"],
            2,
        ),
        event(
            "nebius",
            "project_page",
            json!({"items":[{"metadata":{"id":"p"},"spec":{"region":"region"}}]}),
        ),
        event(
            "nebius",
            "compute_quote",
            json!({"request":{"resourceSpecs":[{"spec":{"metadata":{"parentId":"p"},"spec":{"preemptible":{},"resources":{"platform":"gpu-h100-sxm","preset":"1gpu-16vcpu-200gb"}}}}]},"response":{"currency":"usd","totalCosts":[{"aggregationUnit":{"unit":"hour"},"general":{"total":{"cost":"0.79"}}}]}}),
        ),
    ];
    finish(&mut events);
    let all = |machine: &str, spot, per_gpu: &str| {
        let provider = if machine.starts_with("gpu-") {
            "nebius"
        } else {
            "azure"
        };
        (provider.into(), machine.into(), spot, per_gpu.into())
    };
    let mut q = query(&["H100"]);
    assert_eq!(
        rows(&events, &q),
        [
            all("gpu-h100-sxm_1gpu-16vcpu-200gb", true, "0.79"),
            all("Standard_ND96isr_H100_v5", true, "2.0"),
            all("Standard_NC40ads_H100_v5", true, "3.0"),
            all("Standard_NC40ads_H100_v5", false, "6.98"),
            all("Standard_ND96isr_H100_v5", false, "12.29"),
        ]
    );
    q.spot = Some(false);
    assert_eq!(
        rows(&events, &q),
        [
            all("Standard_NC40ads_H100_v5", false, "6.98"),
            all("Standard_ND96isr_H100_v5", false, "12.29"),
        ]
    );
    q.spot = Some(true);
    q.max_gpu_hour = Some(Decimal::from(2));
    assert_eq!(
        rows(&events, &q),
        [
            all("gpu-h100-sxm_1gpu-16vcpu-200gb", true, "0.79"),
            all("Standard_ND96isr_H100_v5", true, "2.0"),
        ]
    );
    let nebius = prices::build(&events, &q, started()).unwrap();
    assert_eq!(nebius.rows[0].project_id.as_deref(), Some("p"));
    q.limit = Some(1);
    let limited = prices::build(&events, &q, started()).unwrap();
    assert_eq!(limited.rows.len(), 1);
    assert_eq!(limited.matched, 2);
}

#[test]
fn each_cloud_names_its_gpu_models_and_whole_gpus_only() {
    let aws = |instance: &str, price: &str| {
        Value::String(
            json!({
            "product":{"attributes":{"operatingSystem":"Linux","tenancy":"Shared","preInstalledSw":"NA",
                "capacitystatus":"Used","marketoption":"OnDemand","operation":"RunInstances",
                "instanceType":instance,"regionCode":"region"}},
            "terms":{"OnDemand":{"t":{"effectiveDate":"2026-11-01T00:00:00Z","priceDimensions":{"d":{
                "unit":"Hrs","beginRange":"0","endRange":"Inf","pricePerUnit":{"USD":price}}}}}}
            })
            .to_string(),
        )
    };
    let mut events = vec![
        event("aws", "provider_started", json!({})),
        event("azure", "provider_started", json!({})),
        event("nebius", "provider_started", json!({})),
        event(
            "aws",
            "retail_product_page",
            json!({"PriceList":[
                aws("g6e.12xlarge", "10.49"),
                // A fraction of an L4; AWS lists it with zero whole GPUs.
                aws("g6f.large", "0.2"),
                aws("g5.xlarge", "1.006")]}),
        ),
        event(
            "aws",
            "instance_type_offering_page",
            json!({"xml":"<r><item><instanceType>g6e.12xlarge</instanceType></item>\
                <item><instanceType>g6f.large</instanceType></item>\
                <item><instanceType>g5.xlarge</instanceType></item></r>"}),
        ),
        event(
            "azure",
            "retail_page",
            json!({"Items":[
                azure("Standard_NV36ads_A10_v5", false, 3.2),
                // One sixth of an A10, though Resource SKUs report it as one GPU.
                azure("Standard_NV6ads_A10_v5", false, 0.454),
                // The size name doesn't mention its V100.
                azure("Standard_NC6s_v3", false, 3.06),
                azure("Standard_NC24ads_A100_v4", false, 3.673)]}),
        ),
        azure_skus(
            "region",
            &[
                "Standard_NV36ads_A10_v5",
                "Standard_NV6ads_A10_v5",
                "Standard_NC6s_v3",
                "Standard_NC24ads_A100_v4",
            ],
            4,
        ),
        event(
            "nebius",
            "project_page",
            json!({"items":[{"metadata":{"id":"p"},"spec":{"region":"region"}}]}),
        ),
        event(
            "nebius",
            "compute_quote",
            json!({"request":{"resourceSpecs":[{"spec":{"metadata":{"parentId":"p"},"spec":{"resources":{"platform":"gpu-l40s-a","preset":"1gpu-8vcpu-32gb"}}}}]},"response":{"currency":"usd","totalCosts":[{"aggregationUnit":{"unit":"hour"},"general":{"total":{"cost":"1.82"}}}]}}),
        ),
        // Nebius names its RTX PRO 6000 platforms gpu-rtx6000.
        event(
            "nebius",
            "compute_quote",
            json!({"request":{"resourceSpecs":[{"spec":{"metadata":{"parentId":"p"},"spec":{"resources":{"platform":"gpu-rtx6000","preset":"1gpu-24vcpu-128gb"}}}}]},"response":{"currency":"usd","totalCosts":[{"aggregationUnit":{"unit":"hour"},"general":{"total":{"cost":"2.1"}}}]}}),
        ),
    ];
    finish(&mut events);
    let models: Vec<_> = prices::build(
        &events,
        &query(&["L40S", "A10", "V100", "L4", "RTXPRO6000"]),
        started(),
    )
    .unwrap()
    .rows
    .into_iter()
    .map(|r| {
        (
            r.machine_type,
            r.gpu_model,
            r.gpu_count,
            r.usd_per_gpu_hour.to_string(),
        )
    })
    .collect();
    let row = |machine: &str, model: &str, count, per_gpu: &str| {
        (machine.into(), model.into(), count, per_gpu.into())
    };
    assert_eq!(
        models,
        [
            row("gpu-l40s-a_1gpu-8vcpu-32gb", "L40S", 1, "1.82"),
            row("gpu-rtx6000_1gpu-24vcpu-128gb", "RTXPRO6000", 1, "2.1"),
            row("g6e.12xlarge", "L40S", 4, "2.6225"),
            row("Standard_NC6s_v3", "V100", 1, "3.06"),
            row("Standard_NV36ads_A10_v5", "A10", 1, "3.2"),
        ]
    );
}

fn component(group: &str, desc: &str, units: i32, nanos: i32, unit: &str) -> Value {
    json!({"skuId":group,"description":desc,"category":{"resourceFamily":"Compute","resourceGroup":group,"usageType":"Preemptible"},"serviceRegions":["region"],"pricingInfo":[{"effectiveTime":"2026-01-01T00:00:00Z","pricingExpression":{"usageUnit":unit,"tieredRates":[{"startUsageAmount":0,"unitPrice":{"currencyCode":"USD","units":units.to_string(),"nanos":nanos}}]}}]})
}
fn on_demand(mut sku: Value) -> Value {
    sku["category"]["usageType"] = json!("OnDemand");
    sku
}
fn local_ssd(desc: &str, nanos: i32) -> Value {
    let mut sku = component("LocalSSD", desc, 0, nanos, "GiBy.mo");
    sku["category"]["resourceFamily"] = json!("Storage");
    sku
}
/// A machine type as GCP's inventory lists it.
fn machine(name: &str, accelerator: &str, gpus: u32, cpus: u32, gib: u32, ssd: u32) -> Value {
    let mut machine = json!({
        "name":name,"description":format!("Accelerator Optimized: {gpus} GPU"),
        "guestCpus":cpus,"memoryMb":gib * 1024,
        "accelerators":[{"guestAcceleratorType":accelerator,"guestAcceleratorCount":gpus}]});
    if ssd > 0 {
        machine["bundledLocalSsds"] = json!({"partitionCount":ssd,"defaultInterface":"NVME"});
    }
    machine
}
fn gcp_run(skus: Vec<Value>, machines: Vec<Value>) -> Vec<Event> {
    let mut events = vec![
        event("gcp", "provider_started", json!({})),
        event("gcp", "sku_page", json!({ "skus": skus })),
        event(
            "gcp",
            "machine_type_page",
            json!({"items":{"zones/region-a":{"machineTypes":machines}}}),
        ),
    ];
    finish(&mut events);
    events
}
fn gcp_rows(events: &[Event], query: &Query) -> Vec<(String, u32, bool, String)> {
    prices::build(events, query, started())
        .unwrap()
        .rows
        .into_iter()
        .map(|r| {
            (
                r.machine_type,
                r.gpu_count,
                r.spot,
                r.usd_per_hour.to_string(),
            )
        })
        .collect()
}

#[test]
fn gcp_a3_sums_cpu_ram_gpu_and_bundled_local_ssd() {
    // A special-purpose rate elsewhere is not a region that sells the machine.
    let mut dws = component(
        "GPU",
        "Nvidia H100 80GB GPU attached to DWS Defined Duration VMs",
        1,
        0,
        "h",
    );
    dws["skuId"] = json!("dws");
    dws["serviceRegions"] = json!(["dws-only-region"]);
    // Priced in three regions, but the project's machine list includes the machine
    // only in "region", shows "elsewhere" without it, and cannot see "hidden".
    // GCP bills Local SSD as storage per GiB-month.
    let mut local_ssd = component(
        "LocalSSD",
        "SSD backed Local Storage attached to Spot Preemptible VMs",
        0,
        73_000_000,
        "GiBy.mo",
    );
    local_ssd["category"]["resourceFamily"] = json!("Storage");
    let everywhere = |mut sku: Value| {
        sku["serviceRegions"] = json!(["region", "elsewhere", "hidden"]);
        sku
    };
    let mut events = vec![
        event("gcp", "provider_started", json!({})),
        event(
            "gcp",
            "sku_page",
            json!({"skus":[
                everywhere(component("CPU", "Spot Preemptible A3 Instance Core", 0, 10_000_000, "h")),
                everywhere(component("RAM", "Spot Preemptible A3 Instance Ram", 0, 1_000_000, "GiBy.h")),
                everywhere(component("GPU", "Nvidia H100 80GB GPU attached to Spot Preemptible VMs", 2, 0, "h")),
                everywhere(local_ssd),
                dws]}),
        ),
        event(
            "gcp",
            "machine_type_page",
            json!({"items":{
                "zones/region-a":{"machineTypes":[
                    machine("a3-highgpu-8g", "nvidia-h100-80gb", 8, 208, 1872, 16),
                    machine("a3-highgpu-1g", "nvidia-h100-80gb", 1, 26, 234, 2)]},
                "zones/elsewhere-b":{"warning":{"code":"NO_RESULTS_ON_PAGE"}}}}),
        ),
    ];
    finish(&mut events);
    let mut q = query(&["H100:8"]);
    let result = prices::build(&events, &q, started()).unwrap();
    assert_eq!(
        serde_json::to_value(&result.rows).unwrap(),
        json!([{
            "provider":"gcp","region":"region","zone":null,"zone_id":null,"project_id":null,
            "machine_type":"a3-highgpu-8g","gpu_model":"H100","gpu_count":8,"spot":true,
            // 208 vCPU x 0.01 + 1872 GiB x 0.001 + 8 GPU x 2
            // + 6000 GiB Local SSD x 0.073 per month / 730 hours
            "usd_per_hour":"20.552","usd_per_gpu_hour":"2.569",
            "observed_at":"2026-11-10T23:30:00Z",
            "excludes":["additional_disks","network","ip_addresses"]
        }])
    );
    // GCP has no on-demand or regular spot rate for the other combinations,
    // so they are not offered rather than missing a price.
    assert_eq!(
        result.excluded,
        [
            ("gcp not_sold_in_region".into(), 1),
            ("gcp not_usable_by_account".into(), 1),
        ]
        .into()
    );
    // GCP's machine shapes come from its machine list, so price-list mode still
    // checks GCP rows.
    q.price_list_only = true;
    let checked = prices::build(&events, &q, started()).unwrap();
    assert_eq!(
        serde_json::to_value(&checked.rows).unwrap(),
        serde_json::to_value(&result.rows).unwrap()
    );
    assert_eq!(checked.excluded, result.excluded);
}

#[test]
fn gcp_a4_is_spot_slices_and_a3_ultra_is_spot_with_its_partitions_of_local_ssd() {
    let mut spot_slice = component(
        "GPU",
        "Spot Preemptible A4 Nvidia B200 (1 gpu slice) running in Americas",
        5,
        0,
        "h",
    );
    // GCP labels this spot rate OnDemand.
    spot_slice["category"]["usageType"] = json!("OnDemand");
    let events = gcp_run(
        vec![
            spot_slice,
            // GCP lists on-demand rates for A4 and A3 Ultra but sells neither on demand.
            on_demand(component("GPU", "A4 Nvidia B200 (1 gpu slice)", 16, 0, "h")),
            component(
                "CPU",
                "Spot Preemptible A3Ultra Instance Core",
                0,
                10_000_000,
                "h",
            ),
            component(
                "RAM",
                "Spot Preemptible A3Ultra Instance Ram",
                0,
                1_000_000,
                "GiBy.h",
            ),
            component(
                "GPU",
                "H200 141GB GPU attached to Spot Preemptible VMs",
                2,
                0,
                "h",
            ),
            on_demand(component(
                "CPU",
                "A3Ultra Instance Core",
                0,
                20_000_000,
                "h",
            )),
            on_demand(component(
                "RAM",
                "A3Ultra Instance Ram",
                0,
                2_000_000,
                "GiBy.h",
            )),
            on_demand(component("GPU", "H200 141GB GPU", 9, 0, "h")),
            local_ssd(
                "SSD backed Local Storage attached to Spot Preemptible VMs",
                73_000_000,
            ),
            on_demand(local_ssd("SSD backed Local Storage", 146_000_000)),
        ],
        vec![
            machine("a4-highgpu-8g", "nvidia-b200", 8, 224, 3968, 32),
            machine("a3-ultragpu-8g", "nvidia-h200-141gb", 8, 224, 2952, 32),
            machine(
                "a3-ultragpu-8g-nolssd",
                "nvidia-h200-141gb",
                8,
                224,
                2952,
                0,
            ),
        ],
    );
    let row = |machine: &str, price: &str| (machine.into(), 8, true, price.into());
    assert_eq!(
        gcp_rows(&events, &query(&["B200", "H200"])),
        [
            // 224 vCPU x 0.01 + 2952 GiB x 0.001 + 8 GPU x 2
            row("a3-ultragpu-8g-nolssd", "21.192"),
            // + 32 partitions x 375 GiB x 0.073 per month / 730 hours
            row("a3-ultragpu-8g", "22.392"),
            // Eight slices: CPU, RAM and Local SSD included.
            row("a4-highgpu-8g", "40"),
        ]
    );
}

#[test]
fn gcp_counts_gpus_from_the_inventory_and_reports_machines_it_cannot_price() {
    let spot_core = on_demand(component(
        "CPU",
        "Spot Preemptible G2 Instance Core running in Americas",
        0,
        10_000_000,
        "h",
    ));
    let mut fractional = machine("g4-standard-6", "nvidia-rtx-pro-6000", 1, 6, 22, 0);
    fractional["description"] = json!("Graphics Optimized: 1/8 NVIDIA RTX PRO 6000 GPU");
    let events = gcp_run(
        vec![
            // An OnDemand usage type does not make a "Spot Preemptible" rate on-demand.
            spot_core,
            on_demand(component("CPU", "G2 Instance Core", 0, 20_000_000, "h")),
            component(
                "RAM",
                "Spot Preemptible G2 Instance Ram",
                0,
                1_000_000,
                "GiBy.h",
            ),
            on_demand(component("RAM", "G2 Instance Ram", 0, 2_000_000, "GiBy.h")),
            component(
                "GPU",
                "Nvidia L4 GPU attached to Spot Preemptible VMs",
                0,
                500_000_000,
                "h",
            ),
            on_demand(component("GPU", "Nvidia L4 GPU", 1, 0, "h")),
            component(
                "GPU",
                "RTX 6000 96GB attached to Spot Preemptible VMs",
                1,
                0,
                "h",
            ),
            component(
                "CPU",
                "Spot Preemptible G4 Instance Core",
                0,
                10_000_000,
                "h",
            ),
            component(
                "RAM",
                "Spot Preemptible G4 Instance Ram",
                0,
                1_000_000,
                "GiBy.h",
            ),
        ],
        vec![
            // The name counts vCPUs, not GPUs.
            machine("g2-standard-24", "nvidia-l4", 2, 24, 96, 0),
            fractional,
            machine("a4x-highgpu-4g", "nvidia-gb200", 4, 140, 884, 4),
            machine("a9-highgpu-8g", "nvidia-z900", 8, 224, 3968, 32),
            machine("ct5lp-hightpu-4t", "ct5lp", 4, 112, 192, 0),
            json!({"name":"g1-small","guestCpus":1,"memoryMb":1740}),
        ],
    );
    let q = query(&["L4", "RTXPRO6000", "GB200"]);
    assert_eq!(
        gcp_rows(&events, &q),
        [
            // 24 vCPU x 0.01 + 96 GiB x 0.001 + 2 GPU x 0.5
            ("g2-standard-24".into(), 2, true, "1.336".into()),
            ("g2-standard-24".into(), 2, false, "2.672".into()),
        ]
    );
    // A TPU, a machine without accelerators and a fraction of a GPU are out of scope.
    assert_eq!(
        prices::build(&events, &q, started()).unwrap().excluded,
        [
            ("gcp capacity_blocks_only a4x-highgpu".into(), 1),
            ("gcp no_price_rule a9-highgpu".into(), 1),
        ]
        .into()
    );
}

#[test]
fn table_counts_and_limits_the_lines_it_prints() {
    let quote = |project: &str, cost: &str| {
        event(
            "nebius",
            "compute_quote",
            json!({"request":{"resourceSpecs":[{"spec":{"metadata":{"parentId":project},"spec":{"preemptible":{},"resources":{"platform":"gpu-h100-sxm","preset":"1gpu-16vcpu-200gb"}}}}]},"response":{"currency":"usd","totalCosts":[{"aggregationUnit":{"unit":"hour"},"general":{"total":{"cost":cost}}}]}}),
        )
    };
    let mut events = vec![
        event("nebius", "provider_started", json!({})),
        event(
            "nebius",
            "project_page",
            json!({"items":[
                {"metadata":{"id":"a"},"spec":{"region":"region"}},
                {"metadata":{"id":"b"},"spec":{"region":"region"}},
                {"metadata":{"id":"c"},"spec":{"region":"region"}}]}),
        ),
        quote("a", "0.79"),
        quote("b", "0.79"),
        quote("c", "0.85"),
    ];
    finish(&mut events);
    let mut q = query(&["H100"]);
    q.limit = Some(2);
    // JSON keeps one row per project.
    let json = prices::build(&events, &q, started()).unwrap();
    assert_eq!((json.rows.len(), json.matched), (2, 3));
    // The table prints projects a and b as one line, so it counts and limits lines.
    q.distinct_table_lines = true;
    let table = prices::build(&events, &q, started()).unwrap();
    assert_eq!((table.rows.len(), table.matched), (2, 2));
    assert_eq!(table.rows[1].usd_per_hour.to_string(), "0.85");
}

#[test]
fn incomplete_run_is_an_error_not_rows() {
    let mut events = vec![
        event("azure", "provider_started", json!({})),
        event(
            "azure",
            "retail_page",
            json!({"Items":[azure("Standard_ND96isr_H100_v5", true, 16.0)]}),
        ),
        azure_skus("region", &["Standard_ND96isr_H100_v5"], 1),
    ];
    assert!(prices::build(&events, &query(&["H100"]), started()).is_err());
    events.push(event(
        "all",
        "run_finished",
        json!([{"status":"complete"},{"status":"failed"}]),
    ));
    assert!(prices::build(&events, &query(&["H100"]), started()).is_err());
    events.last_mut().unwrap().data = json!([{"status":"complete"}]);
    assert_eq!(rows(&events, &query(&["H100"])).len(), 1);
}

#[test]
fn usable_rows_need_the_account_to_launch_the_machine_there_and_price_list_rows_do_not() {
    let on_demand = |region: &str, instance: &str| {
        Value::String(
            json!({
            "product":{"attributes":{"operatingSystem":"Linux","tenancy":"Shared","preInstalledSw":"NA",
                "capacitystatus":"Used","marketoption":"OnDemand","operation":"RunInstances",
                "instanceType":instance,"regionCode":region}},
            "terms":{"OnDemand":{"t":{"effectiveDate":"2026-11-01T00:00:00Z","priceDimensions":{"d":{
                "unit":"Hrs","beginRange":"0","endRange":"Inf","pricePerUnit":{"USD":"98.32"}}}}}}
            })
            .to_string(),
        )
    };
    let offerings = |region: &str, instances: &str| {
        scoped(
            event(
                "aws",
                "instance_type_offering_page",
                json!({"xml":format!("<r><instanceTypeOfferingSet>{instances}</instanceTypeOfferingSet></r>")}),
            ),
            region,
        )
    };
    // Azure sells the size in eastus, but not to this subscription.
    let mut restricted = azure_skus("eastus", &["Standard_ND96isr_H100_v5"], 900);
    restricted.data["value"][0]["restrictions"] =
        json!([{"type":"Location","values":["eastus"],"reasonCode":"NotAvailableForSubscription"}]);
    let mut events = vec![
        event("aws", "provider_started", json!({})),
        event("azure", "provider_started", json!({})),
        event(
            "aws",
            "retail_product_page",
            json!({"PriceList":[
                on_demand("us-test-1", "p5.48xlarge"),
                on_demand("us-test-2", "p5.48xlarge"),
                on_demand("us-optin-1", "p5.48xlarge")]}),
        ),
        // The account can read us-test-1 and us-test-2, but has not enabled us-optin-1.
        offerings(
            "us-test-1",
            "<item><instanceType>p5.48xlarge</instanceType></item>",
        ),
        offerings(
            "us-test-2",
            "<item><instanceType>p5.4xlarge</instanceType></item>",
        ),
        event(
            "azure",
            "retail_page",
            json!({"Items":[
                azure_in("centralus", "Standard_ND96isr_H100_v5", false, 98.32),
                azure_in("eastus", "Standard_ND96isr_H100_v5", false, 98.32),
                azure_in("westus", "Standard_ND96isr_H100_v5", false, 98.32),
                azure_in("sovereign", "Standard_ND96isr_H100_v5", false, 98.32)]}),
        ),
        azure_skus("centralus", &["Standard_ND96isr_H100_v5"], 900),
        restricted,
        azure_skus("westus", &[], 900),
        // The subscription can use no VM size in "sovereign", so its list can't
        // show what the account may launch there.
        azure_skus("sovereign", &[], 0),
    ];
    finish(&mut events);
    let regions = |q: &Query| {
        let mut rows: Vec<_> = prices::build(&events, q, started())
            .unwrap()
            .rows
            .into_iter()
            .map(|r| format!("{} {}", r.provider, r.region))
            .collect();
        rows.sort();
        rows
    };
    let mut q = query(&["H100:8"]);
    assert_eq!(regions(&q), ["aws us-test-1", "azure centralus"]);
    assert_eq!(
        prices::build(&events, &q, started()).unwrap().excluded,
        [
            ("aws not_sold_in_region".into(), 1),
            ("aws not_usable_by_account".into(), 1),
            ("azure not_sold_in_region".into(), 1),
            ("azure not_usable_by_account".into(), 2),
        ]
        .into()
    );
    // Price-list mode returns every priced row, unchecked.
    q.price_list_only = true;
    assert_eq!(
        regions(&q),
        [
            "aws us-optin-1",
            "aws us-test-1",
            "aws us-test-2",
            "azure centralus",
            "azure eastus",
            "azure sovereign",
            "azure westus",
        ]
    );
    assert!(
        prices::build(&events, &q, started())
            .unwrap()
            .excluded
            .is_empty()
    );
}
