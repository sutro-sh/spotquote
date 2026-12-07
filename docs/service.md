# Running the catalog service

This page explains how to run `spotquote serve`, a persistent, authenticated HTTP price service, on your own infrastructure.

## What `spotquote serve` does

```sh
spotquote serve --service-config /run/catalog/service.json
```

- It runs one HTTP API and independent, scheduled GPU price collectors.
- Every API read uses published snapshots. No read, cache miss or client retry
  starts a provider request.
- It reports prices only. Provisioning, capacity checks, bid limits and cleanup
  belong to its clients.
- `spotquote fetch` stays available as a one-shot diagnostic. See [cli.md](cli.md).

## Storage and collection

### Database

- One process owns a SQLite database on a local persistent volume.
- An exclusive file lock prevents overlapping collectors on that volume. The lock
  covers one volume only: two instances with separate volumes must not collect
  at the same time.
- SQLite uses WAL and FULL synchronous commits.
- Only complete provider generations are published.
- Each source keeps its two latest generations of normalized prices. Raw
  provider responses are not stored; use `spotquote fetch` to capture them.
- A failed source keeps its previous generation. It does not block other
  sources.
- Changing a source's configuration invalidates its published generation. The
  new generation has to be collected before that source serves quotes again.
- Back up the volume before maintenance. Losing the database is recoverable by
  collecting again, but keeping it preserves cooldowns and avoids a cold burst of
  requests.

### Request budgets

- Service mode shares conservative request budgets across all sources of each
  provider. AWS budgets are split by endpoint, action and region.
- Retries share these budgets.
- Throttling lowers the rate. Success gradually restores it.
- Cooldowns and the next scheduled attempt persist across restarts. Request
  buckets restart empty.
- Other applications still consume the same cloud quotas, so zero throttling is
  not promised.

See [rate-limits.md](rate-limits.md) for the published quotas and retry rules.

### Refresh and quote lifetime

Defaults, all configurable per source:

| Setting | AWS, GCP and Nebius | Azure |
| --- | --- | --- |
| Refresh interval (`refresh_seconds`) | 120 seconds | 120 seconds |
| Quote lifetime (`max_age_seconds`) | 900 seconds | 3,600 seconds |
| Collection deadline (`deadline_seconds`) | 240 seconds | 600 seconds |
| Markets (`market`) | `both` | `both` |

After a successful collection, the next one starts a refresh interval after
that collection *started*, plus up to 10% jitter. If a collection runs longer
than the interval, the next one starts as soon as it ends. Publishes therefore
keep a steady cadence however long collection takes.

Quotes are timestamped at the collection's start, so they cover the gap until
the next publish only if:

```text
max_age_seconds >= max(refresh_seconds + 10% jitter, collection time) + collection time
```

At startup and in `check-config`, the service warns about each source whose
`max_age_seconds` is shorter than that bound with `deadline_seconds` as the
collection time. The defaults never get this warning. We chose them from
collections that covered every supported GPU type:

- AWS, GCP and Nebius collections took 5 to 29 seconds. A 240-second deadline
  leaves a wide margin. 900-second quotes outlast the 480-second bound, and
  also a collection that fails at its deadline followed by a retry that runs to
  its deadline, 876 seconds in all.
- 14 of 15 Azure collections took 8 to 53 seconds. The retail API throttled the
  other one three times, and it took 226 seconds. Azure's 600-second deadline
  covers that, and its hour-long quotes outlast two failed collections in a
  row. Every Azure spot price we saw took effect on the first of a month.

A source that relies on a default gets a new identity when that default
changes. After such an upgrade, it serves quotes again once it has collected.

While a source fails, the service keeps serving its last good quotes, with their
original `observed_at`, until they expire.

After a failed collection:

- The next attempt backs off exponentially from the refresh interval.
- The delay is measured from the end of that collection. The scheduler adds up
  to 10% jitter.
- If an eighth of the quote lifetime is longer than the refresh interval, the
  delay is capped at that eighth, and never more than one hour.
- Otherwise the delay is capped at one hour, or at the refresh interval if that
  is longer.
- If the next attempt would still be due too late, it is brought forward so
  that a collection running to its deadline publishes before the current
  quotes expire. This happens at most once per generation.

For example, a source with hour-long quotes (`max_age_seconds: 3600`) retries at
least every 7.5 minutes (8¼ with jitter) while failing. This holds even after its
last generation expires.

For example, a source that refreshes every 30 minutes with hour-long quotes
would otherwise wait an hour after one failure, leaving its offerings without
quotes for about half an hour. It now retries at least one deadline (4 minutes by
default) before those quotes expire.

A provider that recovers in the final minutes of a generation can still leave
its offerings without quotes until the next attempt completes. Success never
makes a slow source scan faster, and failure does so only for that one attempt.

### Separate spot and on-demand cadences

On-demand prices change rarely, while spot prices move often. A source can
cover one market with `market: "spot"` or `market: "on_demand"`, so on-demand
prices can be collected less often, with a longer lifetime:

```json
{"id": "default-aws-spot", "scope": "default", "provider": "aws", "market": "spot",
 "types": ["H100:1"], "regions": ["us-east-2"]},
{"id": "default-aws-on-demand", "scope": "default", "provider": "aws", "market": "on_demand",
 "types": ["H100:1"], "regions": ["us-east-2"],
 "refresh_seconds": 1800, "max_age_seconds": 3600}
```

- Each row's `observed_at` and `expires_at` come from the source that collected
  it.
- Within a scope, each provider market belongs to exactly one source. Two
  sources that both cover a provider's spot or on-demand prices are rejected.
- AWS collects spot prices from EC2 and on-demand prices from the Pricing API,
  so a single-market AWS source skips the other half of the requests. For other
  providers, a single-market source collects the same data and keeps only its
  market's rows.
- Omitting `market` means `both`. Existing sources keep their identity and
  published generations.

### Inventory cache

AWS hardware and region inventory, and Nebius project and platform metadata, use
a separate, persisted 24-hour cache. The cache is scoped to the source
configuration. Price responses are never stored in it.

### Scan size

- Full-compute scans are not part of service mode.
- Start with a small set of GPU families and regions. Measure collection
  duration before adding more.
- If a collection cannot finish within its freshness window, its quotes expire.
  The service never relabels stale prices as new.

### Quote timestamps and prices

- `observed_at` is the collection start time, to be conservative.
- `expires_at` is fixed at publication. Neither HTTP reads nor restarts extend
  it.
- Each price is the rate in effect at collection time, by the provider's
  effective dates.
- Discovery can explicitly request stale rows. `/v1/quotes` never returns an
  expired quote.
- Prices are decimal USD per VM-hour.
- GCP prices are built from explicit component quantities and units, listed in
  the source's `gcp_machines` entries. These include mandatory storage.
- Boot disks, network and IPs are excluded.
- Prices do not establish capacity or a provider-enforced bid.

## Configuration

A minimal `service.json`:

```json
{
  "listen": "0.0.0.0:8080",
  "database": "/var/lib/scc/catalog.sqlite",
  "clients": [{"token_file": "/run/catalog/client.token", "scopes": ["default"]}],
  "sources": [
    {"id": "default-aws", "scope": "default", "provider": "aws", "types": ["H100:1"], "regions": ["us-east-2", "eu-north-1"]},
    {"id": "public-azure", "scope": "default", "provider": "azure", "types": ["H100:1"]}
  ]
}
```

Review each source's GPU selectors and regions before you start the service.

### Scopes

- A `scope` identifies a trusted collection of cloud accounts or projects. It is
  not an arbitrary tenant query.
- Changing cloud accounts needs a new scope and source identity, and matching
  client permissions.
- Public prices must not authorize use of another account's private quotes.

### Clients and tokens

- Each client uses a randomly generated token of at least 32 ASCII characters,
  stored in a mounted token file. For example, `openssl rand -hex 32`.
- `clients[].scopes` lists the scopes that client may read.
- Use separate tokens when installations need independent revocation.
- Tokens are read at startup. Restart the service after changing clients.
- The API never accepts provider credentials.

### Provider credentials

Sources accept an AWS `profile`, and GCP and Nebius `credentials` file paths.
Credentials renew at the start of each fetch.

| Provider | How it authenticates in the container image |
| --- | --- |
| AWS | A bundled credential-chain helper. Use the EC2 instance role, or a mounted AWS config via `AWS_CONFIG_FILE`. |
| GCP | Application Default Credentials, or the mounted service-account JSON file. |
| Nebius | The normal service-account JSON. A bundled SDK helper obtains a fresh token. |
| Azure | None. Retail prices are public. |

- For AWS, collect with the same AWS account that launches your GPU workers. A
  zone name can identify different physical availability zones in different
  accounts.
- An explicit `credential_helper` overrides the default helper.
- Locally, outside the image, use `credential_helper: "aws"` with an installed
  AWS CLI that supports `configure export-credentials`.
- For the permissions each provider needs, see
  [Coverage and credentials](cli.md#coverage-and-credentials).

## Running the container

1. Build the amd64 image with `make image IMAGE=...`. Publish it and pin an
   immutable digest.
2. Put `service.json`, `client.token` and the provider credential files in a
   private configuration directory.
3. The container runs as UID/GID 10001. Give that group read and traverse access
   to the directory, and read access to the files. Keep the directory
   inaccessible to other users. For example: a root-owned directory with mode
   `0750` and group `10001`, and files with mode `0640` and group `10001`.
4. In `service.json`, credential paths use `/run/catalog/...`. The database is
   `/var/lib/scc/catalog.sqlite`.
5. Start it with Compose:

```sh
CLOUD_CATALOG_IMAGE=registry/catalog@sha256:... \
CLOUD_CATALOG_CONFIG_DIR=/private/catalog \
docker compose -f deploy/compose.yaml up -d
```

[`deploy/compose.yaml`](../deploy/compose.yaml) creates two networks:

- An isolated client network with no outside access. Its name comes from
  `CLOUD_CATALOG_NETWORK`; see the compose file for the default.
- A separate egress network for provider requests.

It publishes no host port. Attach client containers to the client network. They
reach the service at `http://cloud-catalog:8080`, and need its scope and client
token.

## API

Authenticated endpoints require `Authorization: Bearer <token>` and a `scope`
the token may read. Plain HTTP is meant only for a private VPC or container
network. Put a TLS terminator in front when serving across a different trust
boundary.

Responses over 4 KiB are gzipped for clients that send `Accept-Encoding: gzip`.
A 5,000-key quote response shrinks about tenfold.

| Endpoint | Purpose |
| --- | --- |
| `GET /v1/offerings?scope=default&gpu_model=H100&gpu_count=1` | Cached discovery. |
| `POST /v1/quotes` | Fresh quotes for exact offering keys. |
| `GET /v1/status?scope=default` | Per-source refresh state. |
| `GET /metrics?scope=default` | Counters and gauges for monitoring. |
| `GET /healthz` | Unauthenticated process health. |
| `GET /readyz` | Whether any fresh quote is available. |

### `GET /v1/offerings`

- Filters: provider, region and spot, in addition to GPU model and count.
- Paging: `offset` and `limit` (maximum 5000).
- Optional `include_stale=true` also returns stale rows.
- Responses include generation IDs. Restart paging if the generations change
  between pages.

### `POST /v1/quotes`

```json
{"scope": "default", "offerings": [...]}
```

- At most 5,000 exact keys per request, in a body of at most 4 MiB, so one
  request can price a large candidate ranking. A GCP key, the largest, is about
  600 bytes.
- Each result echoes its key. It has either a fresh quote or a reason:
  `not_found`, `stale` or `ambiguous`.
- A key contains provider, region, zone, machine_type, GPU count, spot flag,
  project ID, and the GCP component list when applicable.

### `GET /v1/status`

Returns refresh state, last success, next attempt, snapshot ID, fresh offering
count and exclusions, for each source in the scope.

### `GET /metrics`

Returns upstream request and backoff counters, snapshot age, fresh offering
count, and refresh failure gauges.

### `GET /healthz` and `GET /readyz`

- `/healthz` reports process health. The container's liveness check uses it.
- `/readyz` reports ready when at least one fresh quote is available. Empty or
  expired persisted generations are not ready after a restart.
- `/readyz` does not certify every source. Check `/v1/status` for the intended
  scope before you point its clients at the service.

### Python client

`RemoteCatalogClient` wraps `offerings`, `quotes` and `status`. See
[python.md](python.md#http-client-for-spotquote-serve).

## Operations

- Quotes outlive a failed collection. `/readyz` and the fresh offering counts
  stay healthy until a stopped source's last quotes expire, which can take up to
  its `max_age_seconds`.
- So alert on each source's snapshot age, and watch `/v1/status` per source, not
  just readiness.
- Clients should treat missing or expired quotes as unavailable. If many clients
  fell back to direct provider requests during an outage, they would cause a
  surge of cloud API calls.
