use crate::{Context, InventoryUnreadable, Provider, model::Market};
use anyhow::{Result, bail};
use async_trait::async_trait;
use aws_credential_types::Credentials;
use aws_sigv4::{
    http_request::{SignableBody, SignableRequest, SigningSettings, sign},
    sign::v4,
};
use chrono::Utc;
use futures::{StreamExt, TryStreamExt, stream};
use quick_xml::{Reader, events::Event};
use serde_json::{Value, json};
use std::{collections::HashSet, time::SystemTime};
use tokio_util::io::StreamReader;

pub struct Aws {
    pub cli: String,
    pub profile: Option<String>,
    pub regions: Vec<String>,
    /// Spot prices come only from EC2 and on-demand prices only from retail
    /// pricing, so a single-market collection skips the other half.
    pub market: Market,
    /// Read no instance type offerings (price-list mode). Spot prices are then
    /// asked for every instance type of the selected GPUs.
    pub price_list_only: bool,
}

#[async_trait]
impl Provider for Aws {
    fn name(&self) -> &'static str {
        "aws"
    }
    async fn fetch(&self, ctx: Context) -> Result<()> {
        let credentials = credentials(&self.cli, self.profile.as_deref()).await?;
        let regions_xml = query(
            &ctx,
            &credentials,
            "us-east-1",
            "DescribeRegions",
            vec![("AllRegions".into(), "true".into())],
        )
        .await?;
        ctx.emit(
            "regions",
            "account",
            "ec2:DescribeRegions",
            json!({"xml":regions_xml}),
        )
        .await?;
        let names = xml_values(&regions_xml, "regionName")?;
        let states = xml_values(&regions_xml, "optInStatus")?;
        anyhow::ensure!(names.len() == states.len(), "AWS region metadata mismatch");
        let enabled: HashSet<_> = names
            .iter()
            .zip(&states)
            .filter(|(_, s)| *s != "not-opted-in")
            .map(|(n, _)| n.clone())
            .collect();
        let mut regions = if self.regions.is_empty() {
            names.clone()
        } else {
            self.regions.clone()
        };
        regions.sort();
        regions.dedup();
        let retail_wanted = self.market.includes(false);
        let gpu_counts = if retail_wanted && ctx.selection == crate::model::Selection::Gpu {
            Some(super::aws_pricing::gpu_counts(&ctx, &credentials).await?)
        } else {
            None
        };
        let index_url = concat!(
            "https://pricing.us-east-1.amazonaws.com",
            "/offers/v1.0/aws/AmazonEC2/current/region_index.json"
        );
        let index = ctx.http.json(index_url, None).await?;
        ctx.emit("retail_index", "global", index_url, index.clone())
            .await?;
        ctx.emit(
            "coverage",
            "account",
            "",
            json!({
                "retail_regions": regions,
                "ec2_regions": regions
                    .iter()
                    .filter(|n| enabled.contains(*n))
                    .collect::<Vec<_>>(),
                "scope": "retail in all commercial regions; \
                          EC2 inventory/spot in account-enabled regions",
                "disabled_ec2_regions": names
                    .iter()
                    .filter(|n| !enabled.contains(*n))
                    .collect::<Vec<_>>(),
                "spot_os": "all",
                "retail": if !retail_wanted {
                    "not collected: spot only"
                } else if gpu_counts.is_some() {
                    "server-filtered GPU GetProducts pages"
                } else {
                    "AmazonEC2 bulk CSV; local GPU filtering when selected"
                }
            }),
        )
        .await?;
        let results = stream::iter(regions)
            .map(|region| {
                let ctx = ctx.clone();
                let creds = credentials.clone();
                let index = &index;
                let enabled = &enabled;
                let gpu_counts = &gpu_counts;
                async move {
                    let retail = async {
                        if !retail_wanted {
                            return Ok(());
                        }
                        if let Some(counts) = gpu_counts {
                            return super::aws_pricing::fetch(&ctx, &creds, &region, counts).await;
                        }
                        let path = index["regions"][&region]["currentVersionUrl"]
                            .as_str()
                            .ok_or_else(|| {
                                anyhow::anyhow!("region missing from AWS retail index")
                            })?;
                        let json_url = crate::http::next_url(index_url, path)?;
                        let csv_url = json_url
                            .strip_suffix(".json")
                            .ok_or_else(|| anyhow::anyhow!("unexpected AWS price URL"))?
                            .to_owned()
                            + ".csv";
                        let response = ctx
                            .http
                            .send(|| Ok(ctx.http.client.get(&csv_url).build()?))
                            .await?;
                        let bytes = response.bytes_stream().map_err(std::io::Error::other);
                        csv_records(&ctx, &region, &csv_url, StreamReader::new(bytes)).await
                    };
                    let spot = async {
                        if !enabled.contains(&region) {
                            return Ok(());
                        }
                        // On-demand rows also need the offerings, which show
                        // where each instance type is sold.
                        let mut gpu_types = if ctx.types.is_empty() {
                            Vec::new()
                        } else if self.price_list_only {
                            // Instance types; the family wildcards have no dot.
                            crate::gpu::aws_selector_values(&ctx.gpu_selectors)
                                .into_iter()
                                .filter(|value| value.contains('.'))
                                .collect()
                        } else {
                            selected_inventory(
                                &ctx,
                                &creds,
                                &region,
                                &format!("https://ec2.{region}.amazonaws.com/"),
                            )
                            .await?
                        };
                        if !self.market.includes(true) {
                            return Ok(());
                        }
                        for (action, kind) in [
                            ("DescribeAvailabilityZones", "zone_page"),
                            ("DescribeInstanceTypes", "instance_type_page"),
                            ("DescribeSpotPriceHistory", "spot_page"),
                        ] {
                            if action == "DescribeInstanceTypes" && !ctx.types.is_empty() {
                                continue;
                            }
                            if ctx.selection == crate::model::Selection::Gpu
                                && action == "DescribeSpotPriceHistory"
                                && gpu_types.is_empty()
                            {
                                continue;
                            }
                            let as_of = Utc::now().to_rfc3339();
                            let mut cursor = String::new();
                            let mut seen = HashSet::new();
                            loop {
                                anyhow::ensure!(
                                    seen.insert(cursor.clone()),
                                    "repeated AWS pagination cursor"
                                );
                                let mut args = Vec::new();
                                if action != "DescribeAvailabilityZones" {
                                    args.push((
                                        "MaxResults".into(),
                                        if action == "DescribeSpotPriceHistory" {
                                            "1000"
                                        } else {
                                            "100"
                                        }
                                        .into(),
                                    ));
                                }
                                if action == "DescribeSpotPriceHistory" {
                                    args.push(("StartTime".into(), as_of.clone()));
                                    args.push(("EndTime".into(), as_of.clone()));
                                    if ctx.selection == crate::model::Selection::Gpu {
                                        args.extend(gpu_types.iter().enumerate().map(
                                            |(i, name)| {
                                                (format!("InstanceType.{}", i + 1), name.clone())
                                            },
                                        ));
                                    }
                                }
                                if !cursor.is_empty() {
                                    args.push(("NextToken".into(), cursor.clone()));
                                }
                                let mut xml = query(&ctx, &creds, &region, action, args).await?;
                                cursor = xml_values(&xml, "nextToken")?
                                    .into_iter()
                                    .next()
                                    .unwrap_or_default();
                                if ctx.selection == crate::model::Selection::Gpu
                                    && action == "DescribeInstanceTypes"
                                {
                                    let (filtered, names) = gpu_inventory_selected(
                                        &xml,
                                        &ctx.types,
                                        &ctx.gpu_selectors,
                                    )?;
                                    xml = filtered;
                                    gpu_types.extend(names);
                                }
                                ctx.emit(
                                    kind,
                                    &region,
                                    &format!("ec2:{action}"),
                                    json!({"xml":xml,"as_of":as_of}),
                                )
                                .await?;
                                if cursor.is_empty() {
                                    break;
                                }
                            }
                        }
                        Ok::<_, anyhow::Error>(())
                    };
                    let retail = async {
                        match retail.await {
                            Ok(()) => Ok(()),
                            Err(error) => ctx.failure(&format!("{region}/retail"), &error).await,
                        }
                    };
                    let spot = async {
                        match spot.await {
                            Ok(()) => Ok(()),
                            Err(error) => ctx.failure(&format!("{region}/ec2"), &error).await,
                        }
                    };
                    tokio::try_join!(retail, spot)?;
                    Ok::<_, anyhow::Error>(())
                }
            })
            .buffer_unordered(ctx.concurrency)
            .collect::<Vec<_>>()
            .await;
        for result in results {
            result?;
        }
        Ok(())
    }
}

async fn selected_inventory(
    ctx: &Context,
    creds: &Credentials,
    region: &str,
    url: &str,
) -> Result<Vec<String>> {
    let mut offered = Vec::new();
    let mut cursor = String::new();
    let mut seen = HashSet::new();
    let as_of = Utc::now().to_rfc3339();
    loop {
        anyhow::ensure!(seen.insert(cursor.clone()), "repeated AWS offerings cursor");
        let mut args = vec![
            ("MaxResults".into(), "1000".into()),
            ("LocationType".into(), "region".into()),
            ("Filter.1.Name".into(), "instance-type".into()),
        ];
        let values = crate::gpu::aws_selector_values(&ctx.gpu_selectors);
        if values.is_empty() {
            return Ok(Vec::new());
        }
        args.extend(values.iter().enumerate().map(|(i, value)| {
            (
                format!("Filter.1.Value.{}", i + 1),
                if value.contains('.') {
                    value.clone()
                } else {
                    format!("{value}.*")
                },
            )
        }));
        if !cursor.is_empty() {
            args.push(("NextToken".into(), cursor.clone()));
        }
        let xml = query_at(
            ctx,
            creds,
            region,
            "DescribeInstanceTypeOfferings",
            args,
            url,
        )
        .await
        .map_err(|error| {
            InventoryUnreadable(format!(
                "AWS DescribeInstanceTypeOfferings failed in {region}: {error}. Usable-only mode \
                 needs ec2:DescribeInstanceTypeOfferings; grant it, or use price-list mode \
                 (--price-list-only, or price_list_only on a serve source)."
            ))
        })?;
        offered.extend(xml_values(&xml, "instanceType")?);
        cursor = xml_values(&xml, "nextToken")?
            .into_iter()
            .next()
            .unwrap_or_default();
        ctx.emit(
            "instance_type_offering_page",
            region,
            "ec2:DescribeInstanceTypeOfferings",
            json!({"xml":xml,"as_of":as_of}),
        )
        .await?;
        if cursor.is_empty() {
            break;
        }
    }
    offered.sort();
    offered.dedup();
    let mut gpu_types = Vec::new();
    // Direct IDs avoid the hardware endpoint's scan-before-filter pagination.
    // An empty offerings list must never become an unfiltered hardware request.
    for batch in offered.chunks(100) {
        let mut cursor = String::new();
        let mut seen = HashSet::new();
        loop {
            anyhow::ensure!(seen.insert(cursor.clone()), "repeated AWS inventory cursor");
            let mut args: Vec<_> = batch
                .iter()
                .enumerate()
                .map(|(i, name)| (format!("InstanceType.{}", i + 1), name.clone()))
                .collect();
            if !cursor.is_empty() {
                args.push(("NextToken".into(), cursor.clone()));
            }
            let xml = query_at(ctx, creds, region, "DescribeInstanceTypes", args, url).await?;
            cursor = xml_values(&xml, "nextToken")?
                .into_iter()
                .next()
                .unwrap_or_default();
            let (xml, names) = gpu_inventory_selected(&xml, &ctx.types, &ctx.gpu_selectors)?;
            gpu_types.extend(names);
            ctx.emit(
                "instance_type_page",
                region,
                "ec2:DescribeInstanceTypes",
                json!({"xml":xml,"as_of":as_of}),
            )
            .await?;
            if cursor.is_empty() {
                break;
            }
        }
    }
    gpu_types.sort();
    gpu_types.dedup();
    Ok(gpu_types)
}

async fn credentials(cli: &str, profile: Option<&str>) -> Result<Credentials> {
    // An explicit profile takes precedence over environment credentials.
    if profile.is_none()
        && let (Ok(key), Ok(secret)) = (
            std::env::var("AWS_ACCESS_KEY_ID"),
            std::env::var("AWS_SECRET_ACCESS_KEY"),
        )
    {
        return Ok(Credentials::new(
            key,
            secret,
            std::env::var("AWS_SESSION_TOKEN").ok(),
            None,
            "environment",
        ));
    }
    let mut args = vec!["configure", "export-credentials", "--format", "process"];
    if let Some(profile) = profile {
        args.extend(["--profile", profile]);
    }
    let text = super::command(cli, &args).await?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|_| anyhow::anyhow!("AWS credential helper returned invalid JSON"))?;
    let key = value["AccessKeyId"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("AWS credentials missing access key"))?;
    let secret = value["SecretAccessKey"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("AWS credentials missing secret key"))?;
    Ok(Credentials::new(
        key,
        secret,
        value["SessionToken"].as_str().map(str::to_owned),
        None,
        "aws-cli",
    ))
}

async fn query(
    ctx: &Context,
    creds: &Credentials,
    region: &str,
    action: &str,
    args: Vec<(String, String)>,
) -> Result<String> {
    query_at(
        ctx,
        creds,
        region,
        action,
        args,
        &format!("https://ec2.{region}.amazonaws.com/"),
    )
    .await
}

async fn query_at(
    ctx: &Context,
    creds: &Credentials,
    region: &str,
    action: &str,
    mut args: Vec<(String, String)>,
    url: &str,
) -> Result<String> {
    args.extend([
        ("Action".into(), action.into()),
        ("Version".into(), "2016-11-15".into()),
    ]);
    let body = reqwest::Url::parse_with_params("https://unused.invalid", &args)?
        .query()
        .unwrap_or("")
        .to_owned();
    let identity = creds.clone().into();
    let http = ctx.http.for_aws("ec2", region, action).await?;
    http.aws_text(
        || {
            let params = v4::SigningParams::builder()
                .identity(&identity)
                .region(region)
                .name("ec2")
                .time(SystemTime::now())
                .settings(SigningSettings::default())
                .build()?
                .into();
            let signable = SignableRequest::new(
                "POST",
                url,
                [("content-type", "application/x-www-form-urlencoded")].into_iter(),
                SignableBody::Bytes(body.as_bytes()),
            )?;
            let (instructions, _) = sign(signable, &params)?.into_parts();
            let mut request = ctx
                .http
                .client
                .post(url)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(body.clone());
            for (name, value) in instructions.headers() {
                request = request.header(name, value);
            }
            Ok(request.build()?)
        },
        "ec2",
    )
    .await
}

pub fn xml_values(xml: &str, key: &str) -> Result<Vec<String>> {
    let mut reader = Reader::from_str(xml);
    let mut values = Vec::new();
    loop {
        match reader
            .read_event()
            .map_err(|_| anyhow::anyhow!("invalid AWS XML"))?
        {
            Event::Start(tag) if tag.local_name().as_ref() == key.as_bytes() => {
                let value = reader
                    .read_text(tag.name())
                    .map_err(|_| anyhow::anyhow!("invalid AWS XML field"))?;
                values.push(quick_xml::escape::unescape(&value)?.into_owned());
            }
            Event::Eof => break,
            _ => (),
        }
    }
    Ok(values)
}

pub async fn csv_records<R: tokio::io::AsyncRead + Unpin + Send>(
    ctx: &Context,
    scope: &str,
    url: &str,
    input: R,
) -> Result<()> {
    let mut reader = csv_async::AsyncReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .create_reader(input);
    let mut rows = reader.records();
    let mut metadata = Vec::new();
    for _ in 0..5 {
        metadata.push(
            rows.next()
                .await
                .ok_or_else(|| anyhow::anyhow!("AWS CSV metadata truncated"))??
                .iter()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        );
    }
    ctx.emit("retail_metadata", scope, url, json!(metadata))
        .await?;
    let headers = rows
        .next()
        .await
        .ok_or_else(|| anyhow::anyhow!("AWS CSV header missing"))??;
    anyhow::ensure!(
        headers.iter().collect::<HashSet<_>>().len() == headers.len(),
        "duplicate AWS CSV header"
    );
    let gpu_column = if ctx.selection == crate::model::Selection::Gpu {
        Some(
            headers
                .iter()
                .position(|name| name == "GPU")
                .ok_or_else(|| anyhow::anyhow!("AWS CSV missing GPU column"))?,
        )
    } else {
        None
    };
    while let Some(row) = rows.next().await {
        let row = row.map_err(|_| anyhow::anyhow!("AWS CSV read failed; incomplete scope"))?;
        if row.len() != headers.len() {
            bail!("AWS CSV row width mismatch");
        }
        if let Some(index) = gpu_column
            && !row[index].parse::<f64>().is_ok_and(|count| count > 0.0)
        {
            continue;
        }
        if !ctx.types.is_empty() {
            let index = headers
                .iter()
                .position(|name| name == "Instance Type")
                .ok_or_else(|| anyhow::anyhow!("AWS CSV missing instance type"))?;
            if !crate::gpu::matches_aws(&ctx.types, &row[index]) {
                continue;
            }
        }
        let data: serde_json::Map<String, Value> = headers
            .iter()
            .zip(row.iter())
            .map(|(k, v)| (k.to_owned(), Value::String(v.to_owned())))
            .collect();
        ctx.emit("retail_row", scope, url, Value::Object(data))
            .await?;
    }
    Ok(())
}

/// Keep complete GPU item subtrees and response metadata, including nextToken.
pub fn gpu_inventory(xml: &str) -> Result<(String, Vec<String>)> {
    gpu_inventory_for(xml, &[])
}

pub fn gpu_inventory_for(
    xml: &str,
    models: &[crate::gpu::GpuType],
) -> Result<(String, Vec<String>)> {
    gpu_inventory_selected(xml, models, &[])
}

pub fn gpu_inventory_selected(
    xml: &str,
    models: &[crate::gpu::GpuType],
    selectors: &[crate::gpu::GpuSelector],
) -> Result<(String, Vec<String>)> {
    let mut reader = Reader::from_str(xml);
    let mut depth = 0usize;
    let mut copied = 0usize;
    let mut filtered = String::new();
    let mut types = Vec::new();
    loop {
        let start = reader.buffer_position() as usize;
        match reader.read_event()? {
            Event::Start(tag) if depth == 2 && tag.local_name().as_ref() == b"item" => {
                reader.read_to_end(tag.name())?;
                let end = reader.buffer_position() as usize;
                let item = &xml[start..end];
                let info = xml_values(item, "gpuInfo")?;
                let mut gpu = false;
                for value in info {
                    gpu |= xml_values(&value, "count")?
                        .iter()
                        .any(|count| count.parse::<u64>().is_ok_and(|n| n > 0));
                }
                gpu &= models.is_empty()
                    || xml_values(item, "gpuInfo")?.iter().any(|info| {
                        xml_values(info, "name").is_ok_and(|names| {
                            names
                                .iter()
                                .any(|name| crate::gpu::matches_text(models, name))
                        })
                    });
                if !selectors.is_empty() {
                    let infos = xml_values(item, "gpuInfo")?;
                    let mut selected = false;
                    for info in infos {
                        let total = xml_values(&info, "count")?
                            .iter()
                            .map(|v| v.parse::<u32>())
                            .collect::<std::result::Result<Vec<_>, _>>()?
                            .iter()
                            .sum();
                        selected |= xml_values(&info, "name")?
                            .iter()
                            .any(|name| crate::gpu::matches_selection(selectors, name, total));
                    }
                    gpu &= selected;
                }
                if gpu {
                    types.extend(xml_values(item, "instanceType")?);
                } else {
                    filtered.push_str(&xml[copied..start]);
                    copied = end;
                }
            }
            Event::Start(_) => depth += 1,
            Event::End(_) => depth -= 1,
            Event::Eof => break,
            _ => (),
        }
    }
    filtered.push_str(&xml[copied..]);
    Ok((filtered, types))
}

#[cfg(test)]
mod inventory_tests {
    use super::*;
    use std::sync::{Arc, atomic::AtomicU64};
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_string_contains, header_exists},
    };

    #[tokio::test]
    async fn selected_inventory_uses_offerings_then_exact_ids_and_preserves_pages() {
        let server = MockServer::start().await;
        Mock::given(body_string_contains("Action=DescribeInstanceTypeOfferings"))
            .and(body_string_contains("Filter.1.Value.1=p5.*"))
            .and(body_string_contains("MaxResults=1000"))
            .and(header_exists("authorization"))
            .respond_with(|request: &wiremock::Request| {
                let next = String::from_utf8_lossy(&request.body).contains("NextToken=next");
                let body = if next {
                    "<response><instanceTypeOfferingSet>\
                     <item><instanceType>p5.48xlarge</instanceType></item>\
                     </instanceTypeOfferingSet></response>"
                } else {
                    "<response><instanceTypeOfferingSet/><nextToken>next</nextToken></response>"
                };
                ResponseTemplate::new(200).set_body_string(body)
            })
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(body_string_contains("Action=DescribeInstanceTypes&"))
            .and(body_string_contains("InstanceType.1=p5.48xlarge"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                "<response><instanceTypeSet><item><instanceType>p5.48xlarge</instanceType>\
                 <gpuInfo><gpus><item><count>8</count><name>H100</name></item></gpus></gpuInfo>\
                 <extra>preserved</extra></item></instanceTypeSet></response>",
            ))
            .expect(1)
            .mount(&server)
            .await;
        let (ctx, mut rx) = context();
        let creds = Credentials::new("fake", "fake", None, None, "test");
        let names = selected_inventory(&ctx, &creds, "us-east-2", &server.uri())
            .await
            .unwrap();
        assert_eq!(names, ["p5.48xlarge"]);
        assert_eq!(rx.recv().await.unwrap().kind, "instance_type_offering_page");
        assert_eq!(rx.recv().await.unwrap().kind, "instance_type_offering_page");
        let hardware = rx.recv().await.unwrap();
        assert!(
            hardware.data["xml"]
                .as_str()
                .unwrap()
                .contains("<extra>preserved</extra>")
        );
        let requests = server.received_requests().await.unwrap();
        let last = String::from_utf8_lossy(&requests.last().unwrap().body);
        assert!(!last.contains("Filter."));
        assert!(!last.contains("MaxResults"));
    }

    #[tokio::test]
    async fn empty_offerings_never_fall_back_to_a_full_inventory_scan() {
        let server = MockServer::start().await;
        Mock::given(body_string_contains("Action=DescribeInstanceTypeOfferings"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("<response><instanceTypeOfferingSet/></response>"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let (ctx, _rx) = context();
        let creds = Credentials::new("fake", "fake", None, None, "test");
        assert!(
            selected_inventory(&ctx, &creds, "eu-west-3", &server.uri())
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    fn context() -> (Context, tokio::sync::mpsc::Receiver<crate::model::Event>) {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        (
            Context {
                selection: crate::model::Selection::Gpu,
                types: vec![crate::gpu::GpuType::H100],
                gpu_selectors: vec!["H100".parse().unwrap()],
                http: crate::http::Http::new(1000).unwrap(),
                provider: "aws".into(),
                run_id: "test".into(),
                concurrency: 1,
                tx,
                count: Arc::new(AtomicU64::new(0)),
                errors: Arc::new(AtomicU64::new(0)),
                abort: tokio::sync::watch::channel(false).0,
            },
            rx,
        )
    }
}
