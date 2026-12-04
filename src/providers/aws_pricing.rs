use crate::Context;
use anyhow::Result;
use aws_credential_types::Credentials;
use aws_sigv4::{
    http_request::{SignableBody, SignableRequest, SigningSettings, sign},
    sign::v4,
};
use serde_json::{Value, json};
use std::{collections::HashSet, time::SystemTime};

const URL: &str = "https://api.pricing.us-east-1.amazonaws.com/";

pub async fn gpu_counts(ctx: &Context, credentials: &Credentials) -> Result<Vec<String>> {
    let mut counts = Vec::new();
    let mut cursor = String::new();
    let mut seen = HashSet::new();
    loop {
        anyhow::ensure!(seen.insert(cursor.clone()), "repeated AWS attribute cursor");
        let mut body = json!({"ServiceCode":"AmazonEC2","AttributeName":"gpu","MaxResults":100});
        if !cursor.is_empty() {
            body["NextToken"] = json!(cursor);
        }
        let page = call(ctx, credentials, "GetAttributeValues", &body).await?;
        counts.extend(positive_gpu_counts(&page)?);
        cursor = page["NextToken"].as_str().unwrap_or("").into();
        ctx.emit(
            "gpu_attribute_page",
            "global",
            "pricing:GetAttributeValues",
            page,
        )
        .await?;
        if cursor.is_empty() {
            break;
        }
    }
    counts.sort();
    counts.dedup();
    anyhow::ensure!(
        !counts.is_empty(),
        "AWS returned no positive GPU attributes"
    );
    Ok(counts)
}

pub fn positive_gpu_counts(page: &Value) -> Result<Vec<String>> {
    let values = page["AttributeValues"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("AWS pricing attributes missing array"))?;
    let mut counts = Vec::new();
    for value in values {
        let count = value["Value"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("AWS GPU attribute missing value"))?;
        if count.parse::<f64>().is_ok_and(|n| n.is_finite() && n > 0.0) {
            counts.push(count.to_owned());
        }
    }
    Ok(counts)
}

pub fn product_request(region: &str, counts: &[String], cursor: &str) -> Result<Value> {
    let values = counts.join(",");
    anyhow::ensure!(
        !values.is_empty() && values.len() <= 1024,
        "AWS GPU filter exceeds API limits"
    );
    // Only the product variants normalization prices; it still checks each one.
    // Other OS, tenancy, software and capacity variants multiply the pages.
    let mut body = json!({"ServiceCode":"AmazonEC2", "FormatVersion":"aws_v1", "MaxResults":100,
        "Filters":[{"Type":"ANY_OF","Field":"gpu","Value":values},
                   {"Type":"TERM_MATCH","Field":"regionCode","Value":region},
                   {"Type":"TERM_MATCH","Field":"operatingSystem","Value":"Linux"},
                   {"Type":"TERM_MATCH","Field":"tenancy","Value":"Shared"},
                   {"Type":"TERM_MATCH","Field":"preInstalledSw","Value":"NA"},
                   {"Type":"TERM_MATCH","Field":"capacitystatus","Value":"Used"},
                   {"Type":"TERM_MATCH","Field":"marketoption","Value":"OnDemand"},
                   {"Type":"TERM_MATCH","Field":"operation","Value":"RunInstances"}]});
    if !cursor.is_empty() {
        body["NextToken"] = json!(cursor);
    }
    Ok(body)
}

pub async fn fetch(
    ctx: &Context,
    credentials: &Credentials,
    region: &str,
    counts: &[String],
) -> Result<()> {
    let mut cursor = String::new();
    let mut seen = HashSet::new();
    loop {
        anyhow::ensure!(seen.insert(cursor.clone()), "repeated AWS pricing cursor");
        let mut body = product_request(region, counts, &cursor)?;
        if !ctx.types.is_empty() {
            let instances = crate::gpu::aws_selector_values(&ctx.gpu_selectors);
            if instances.is_empty() {
                return Ok(());
            }
            body["Filters"]
                .as_array_mut()
                .unwrap()
                .push(json!({"Type":"ANY_OF","Field":"instanceType","Value":instances.join(",")}));
        }
        let page = call(ctx, credentials, "GetProducts", &body).await?;
        anyhow::ensure!(
            page["PriceList"].is_array(),
            "AWS pricing page missing PriceList"
        );
        cursor = page["NextToken"].as_str().unwrap_or("").into();
        ctx.emit("retail_product_page", region, "pricing:GetProducts", page)
            .await?;
        if cursor.is_empty() {
            return Ok(());
        }
    }
}

async fn call(
    ctx: &Context,
    credentials: &Credentials,
    action: &str,
    payload: &Value,
) -> Result<Value> {
    call_at(ctx, credentials, action, payload, URL).await
}

async fn call_at(
    ctx: &Context,
    credentials: &Credentials,
    action: &str,
    payload: &Value,
    url: &str,
) -> Result<Value> {
    let identity = credentials.clone().into();
    let body = serde_json::to_vec(payload)?;
    let target = format!("AWSPriceListService.{action}");
    let http = ctx.http.for_aws("pricing", "us-east-1", action).await?;
    let body = http
        .aws_text(
            || {
                let params = v4::SigningParams::builder()
                    .identity(&identity)
                    .region("us-east-1")
                    .name("pricing")
                    .time(SystemTime::now())
                    .settings(SigningSettings::default())
                    .build()?
                    .into();
                let headers = [
                    ("content-type", "application/x-amz-json-1.1"),
                    ("x-amz-target", target.as_str()),
                ];
                let signable = SignableRequest::new(
                    "POST",
                    url,
                    headers.into_iter(),
                    SignableBody::Bytes(&body),
                )?;
                let (instructions, _) = sign(signable, &params)?.into_parts();
                let mut request = ctx
                    .http
                    .client
                    .post(url)
                    .header("content-type", headers[0].1)
                    .header("x-amz-target", &target)
                    .body(body.clone());
                for (name, value) in instructions.headers() {
                    request = request.header(name, value);
                }
                Ok(request.build()?)
            },
            "pricing",
        )
        .await?;
    serde_json::from_str(&body).map_err(|_| anyhow::anyhow!("invalid AWS pricing JSON"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, atomic::AtomicU64};
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, header_exists, method},
    };

    #[tokio::test]
    async fn pricing_requests_are_signed_and_preserve_raw_product_terms() {
        let server = MockServer::start().await;
        let response = json!({
            "PriceList": ["{\"terms\":{\"Reserved\":{},\"OnDemand\":{}}}"],
            "NextToken": "next"
        });
        Mock::given(method("POST"))
            .and(header("x-amz-target", "AWSPriceListService.GetProducts"))
            .and(header_exists("authorization"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&response))
            .expect(1)
            .mount(&server)
            .await;
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let ctx = Context {
            selection: crate::model::Selection::Gpu,
            types: Vec::new(),
            gpu_selectors: Vec::new(),
            http: crate::http::Http::new(1000).unwrap(),
            provider: "aws".into(),
            run_id: "test".into(),
            concurrency: 1,
            tx,
            count: Arc::new(AtomicU64::new(0)),
            errors: Arc::new(AtomicU64::new(0)),
            abort: tokio::sync::watch::channel(false).0,
        };
        let creds = Credentials::new("fake-key", "fake-secret", None, None, "test");
        let result = call_at(
            &ctx,
            &creds,
            "GetProducts",
            &product_request("us-east-2", &["8".into()], "").unwrap(),
            &server.uri(),
        )
        .await
        .unwrap();
        assert_eq!(result, response);
    }

    #[tokio::test]
    async fn permission_denied_explains_required_permissions_without_echoing_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_json(
                json!({"__type":"AccessDeniedException","message":"private-account-details"}),
            ))
            .mount(&server)
            .await;
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let ctx = Context {
            selection: crate::model::Selection::Gpu,
            types: Vec::new(),
            gpu_selectors: Vec::new(),
            http: crate::http::Http::new(1000).unwrap(),
            provider: "aws".into(),
            run_id: "test".into(),
            concurrency: 1,
            tx,
            count: Arc::new(AtomicU64::new(0)),
            errors: Arc::new(AtomicU64::new(0)),
            abort: tokio::sync::watch::channel(false).0,
        };
        let creds = Credentials::new("fake-key", "fake-secret", None, None, "test");
        let error = call_at(
            &ctx,
            &creds,
            "GetAttributeValues",
            &json!({}),
            &server.uri(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("pricing:GetAttributeValues"));
        assert!(!error.contains("private-account-details"));
    }
}
