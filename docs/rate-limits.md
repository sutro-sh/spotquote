# Concurrency, rate limits and freshness

This page explains how `spotquote fetch` paces provider requests, retries failures, and how fresh its prices are.

For the persistent service's shared budgets, see [service.md](service.md#storage-and-collection).

## Default request rates

AWS defaults to its published token-bucket quotas. Each API action and endpoint
region gets its own bucket.

| API | Default rate |
| --- | --- |
| AWS Pricing | **5 requests/second, burst 10** |
| AWS EC2 describe APIs used here | **20 requests/second, burst 100** |
| Other providers, and public AWS bulk-file requests | **2 requests/second** |

All Pricing queries use the us-east-1 endpoint, whatever product region they ask
about.

## Tuning

- `--requests-per-second N` overrides each AWS API/region bucket with paced
  requests and no burst. It is capped at that API's published sustained rate.
  For other providers, it sets their shared rate. Omit the flag to use the
  fastest AWS defaults.
- `--concurrency` sets the number of regional or project work units per provider.
  The default is **4**. AWS retail and EC2 work run concurrently inside each
  region.
- Request starts and retries share the same budget: the API/region bucket for
  AWS, and the provider gate for other providers.
- JSON pages and AWS CSV records stream through bounded output backpressure.

## Retries and timeouts

Retried errors:

- AWS HTTP 400 `RequestLimitExceeded`, `ThrottlingException` and `Throttling`.
- HTTP 429 and 5xx.
- Connection failures and timeouts.

These get at most four attempts, with exponential backoff and jitter.

- `Retry-After` seconds and HTTP dates are honored through a shared cooldown for
  the affected bucket. A requested wait over 120 seconds fails the scope.
- After throttling, the bucket resumes without a fresh burst.
- Authorization errors and other non-retryable HTTP errors fail immediately.

Timeouts and safety limits:

- HTTP has a 10-second connection timeout and a 300-second request/body timeout.
- Each provider has a one-hour deadline. Exceeding it cancels the whole run.
  Change it with `--deadline-seconds`.
- Pagination rejects repeated cursors and changes of origin.
- Redirects are disabled.
- Interrupted stream bodies are marked partial. They are not restarted, so
  records are not duplicated.

## Limits of these budgets

- Rate limits are per process. Run one collector, then distribute its output.
  Multiple instances do not coordinate budgets.
- Other applications in the same account consume the same AWS quotas.
- The defaults are published quotas, not account-specific quota overrides.
- These conservative defaults do not guarantee that a provider will not throttle.

## Freshness

- `spotquote fetch` has no persistent cache. Every invocation asks the provider again.
- `spotquote serve` starts a collection every `refresh_seconds`, 120 by default.
  See [service.md](service.md#refresh-and-quote-lifetime).
- Public catalogs still follow the provider's own publication cadence. A newer
  fetch is not necessarily a newer price.
- A published spot price does not guarantee capacity.

How often clouds changed spot prices, measured from their own price history in
late 2026:

- **AWS:** 105 GPU instance type and zone series in us-east-1, us-east-2 and
  us-west-2, over the two weeks to December 3, 2026. Every change landed on the
  hour, usually 3 to 9 hours after the last one. The median change was 0.5% and
  the largest 2.5%.
- **GCP:** Spot GPU SKUs for A100, H100, H200, B200 and L4, September to
  November 2026. Prices changed only on Mondays at 00:00 Pacific, mostly in
  steps of -5%, +5% or +10%.
- **Nebius:** prices in its public spot price list **take effect at any minute**.
  Within a few hours, B300 spot rose 10% in eu-west2 and fell 14% in us-north1.
  Over the next few days it rose another 57% in eu-west2 and fell another 39% in
  us-north1, and in uk-south1 it went from \$0.99 to \$8.30 per GPU-hour. At
  one point, every price in the list had been set in the previous 80 minutes.

## Sources

- [AWS regional bulk price files](https://docs.aws.amazon.com/awsaccountbilling/latest/aboutv2/using-the-aws-price-list-bulk-api-fetching-price-list-files-manually.html)
- [AWS CSV format](https://docs.aws.amazon.com/awsaccountbilling/latest/aboutv2/reading-service-price-list-file-for-services.html)
- [EC2 spot history and effective price at the requested start time](https://docs.aws.amazon.com/AWSEC2/latest/APIReference/API_DescribeSpotPriceHistory.html)
- [Azure Retail Prices API](https://learn.microsoft.com/en-us/rest/api/cost-management/retail-prices/azure-retail-prices)
- [GCP Cloud Billing Catalog SKUs](https://cloud.google.com/billing/docs/reference/rest/v1/services.skus/list)
- [Nebius OpenAPI schema](https://api.nebius.cloud/openapi.json)
