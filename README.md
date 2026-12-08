# spotquote

Placing hundreds of GPU workers means ranking every cloud, region, zone and
machine by what it costs at the moment you place them. Spot is not
automatically the cheaper market. In some zones, spot has matched the full on-demand
price for months, and in a crowded region can cost more than on-demand in another.
However, when placed in the right region + cloud, a workload can be run on compute that costs 3-6x less
than the body of the typical price distribution.
spotquote is built for navigating this market.

## Install

spotquote is a single Rust binary. Install Rust with
[rustup](https://rustup.rs), then:

```bash
cargo install --git https://github.com/sutro-sh/spotquote --locked
```

This builds with your active toolchain, which must be Rust 1.93 or newer. Older
ones stop with an error such as "feature `edition2024` is required". Run
`rustup update stable`, or name the version with `cargo +1.93.1 install`.

From a checkout, run `cargo install --path . --locked` in this directory. There
`rust-toolchain.toml` pins Rust 1.93.1, and rustup installs it automatically.

## Quick start

### Run the service

This config collects GCP spot prices for 8×H100 machines in three regions, with
your Application Default Credentials:

```bash
openssl rand -hex 32 > client.token
cat > service.json <<'EOF'
{
  "listen": "127.0.0.1:8080",
  "database": "catalog.sqlite",
  "clients": [{"token_file": "client.token", "scopes": ["default"]}],
  "sources": [
    {"id": "gcp-spot", "scope": "default", "provider": "gcp", "market": "spot",
     "types": ["H100:8"], "regions": ["us-central1", "us-east4", "europe-west4"]}
  ]
}
EOF
spotquote serve --service-config service.json
```

If your credentials don't name a project, add `"gcp_project"` to the source.
Query it with `TOKEN=$(cat client.token)` once the first collection finishes, a
few seconds later. [docs/service.md](https://github.com/sutro-sh/spotquote/blob/main/docs/service.md) covers the other clouds
and running it in a container.

### Try the CLI

GCP needs Application Default Credentials. Add `--gcp-project` if your
credentials don't name a project:

```bash
spotquote prices --gpu H100:8 --providers gcp
```

With credentials for all four clouds, the cheapest 8×H100 and 8×A100 spot
machines under $3 per GPU-hour:

```bash
spotquote prices --gpu H100:8 A100:8 --spot --max-gpu-hour 3
```

JSON for scripts and agents, with exact decimal prices:

```bash
spotquote prices --gpu H100:1 --format json
```

Each JSON row has `provider`, `region`, `zone`, `zone_id`, `project_id`,
`machine_type`, `gpu_model`, `gpu_count`, `spot`, `usd_per_hour`,
`usd_per_gpu_hour`, `observed_at` and `excludes`.

## Commands

| Command            | What it does                                                                                                                                       |
|--------------------|----------------------------------------------------------------------------------------------------------------------------------------------------|
| `spotquote serve`  | Run a persistent quote service with an authenticated HTTP API. [Guide](https://github.com/sutro-sh/spotquote/blob/main/docs/service.md)                                                            |
| `spotquote prices` | Fetch now and print USD/hour per machine, region and market. [Reference](https://github.com/sutro-sh/spotquote/blob/main/docs/cli.md#prices)                                                       |
| `spotquote fetch`  | Save every raw provider record as JSON Lines, for audit or your own normalization. [Reference](https://github.com/sutro-sh/spotquote/blob/main/docs/cli.md#fetch), [format](https://github.com/sutro-sh/spotquote/blob/main/docs/output-format.md) |

## Credentials

| Cloud  | What spotquote needs                                                                                                                                                                                                                          |
|--------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| AWS    | A profile or environment credentials with `pricing:GetProducts`, `pricing:GetAttributeValues`, and EC2 describe permissions for regions, zones, instance types, instance type offerings and spot price history.                               |
| Azure  | An Azure CLI login with read access to a subscription. Prices come from the public retail API; the subscription's Resource SKUs list shows where each VM size is offered.                                                                     |
| GCP    | Application Default Credentials or a service-account JSON file, with the Cloud Billing API enabled. Listing machines also needs a project with the Compute Engine API enabled and `compute.machineTypes.list`, which Compute Viewer includes. |
| Nebius | An IAM token or the `nebius` CLI. Quotes come from the projects you can access.                                                                                                                                                               |

Credential flags, saved defaults and exact permissions are in
[docs/cli.md](https://github.com/sutro-sh/spotquote/blob/main/docs/cli.md#coverage-and-credentials). spotquote never launches or
modifies resources.

## What a scheduler can rely on

`spotquote serve` collects prices on a schedule and answers lookups over an
authenticated HTTP API. A lookup never calls a cloud. It reads an in-memory,
indexed snapshot, so a cloud that is slow, throttling or down does not hold up
placement. That cloud's last quotes keep serving until they expire, by default
15 minutes after their collection started, or an hour for Azure.

Every quote carries `observed_at` and `expires_at`. `POST /v1/quotes` never
returns an expired price; it reports the key as `stale`. `/readyz` says whether
any fresh quote exists, and `/v1/status` gives each source's last success, next
refresh and count of fresh offerings.

The latest snapshot of each source is kept in SQLite and served again after a
restart, with its original expiry. Each client token reads only the scopes it is
granted, and a scope is one trusted set of cloud accounts.

The CLI does not return partial results silently. If any cloud fails,
`spotquote prices` prints no rows and exits with code 2. `spotquote fetch` keeps
what it collected, records the failure in its output and also exits with 2.

## Freshness

`spotquote serve` collects every two minutes by default and never serves a
price past its expiry. `spotquote prices` asks every cloud again on each run.

That matters most on clouds like Nebius, which reprices spot continuously. We have observed occasions where
every spot price in Nebius's public list had been set in the
previous 80 minutes, and B300 spot ran from $5.50 to $21.60 per GPU-hour
depending on region. Nebius quotes can also reflect your account's offers, which
no shared catalog can show. 

On the hyperscalers, high freshness is less critical but not unimportant. AWS moves spot prices on the hour, in small steps,
and GCP at most once a week.  [Freshness](https://github.com/sutro-sh/spotquote/blob/main/docs/rate-limits.md#freshness) has what we measured.

## Performance

On a t3.small (2 vCPUs) with the client in the same region, `serve` ranked a
5,893-price snapshot in 66 ms at the median and handled up to 126,000 quotes per
second. A 100-key lookup took 2.2 ms at the median.

## Prices you can rank

- Spot and on-demand are separate rows with separate prices.
- AWS spot is priced per availability zone and keyed by zone ID, which names the
  same physical zone in every account.
- GCP machines are priced whole, from the billing catalog's CPU, memory, GPU and
  bundled Local SSD rates.
- A machine is listed only where the cloud's own inventory, read with your
  credentials, says your account can launch it in that region. Price-list mode
  (`--price-list-only`) skips that check, except on GCP, and lists every priced
  machine.
- A missing or ambiguous price is dropped and counted, never shown as zero.

Prices come straight from the AWS Price List API and EC2 spot price history, the
Azure Retail Prices API, the GCP Cloud Billing Catalog and the Nebius pricing
calculator. spotquote calls them with your credentials, so it sees your enabled
regions and your Nebius projects.


## What a price covers

A price is for the machine alone. Extra disks, network traffic and IP addresses
are excluded, and GCP prices include the Local SSD a machine comes with. Prices
are list prices, except Nebius quotes, which can reflect your account's offers.
Private discounts are not applied.
[docs/cli.md](https://github.com/sutro-sh/spotquote/blob/main/docs/cli.md#prices) lists the 21 GPU models it covers and what is
left out.

## Integrations

Any scheduler can run `spotquote serve` and use its
[HTTP API](https://github.com/sutro-sh/spotquote/blob/main/docs/service.md#api). For one-off reads, it can call
`spotquote prices --format json`.

For SkyPilot, `spotquote fetch gpu --skypilot-output` writes an ordered resource
list ranked by fresh prices. See [docs/skypilot.md](https://github.com/sutro-sh/spotquote/blob/main/docs/skypilot.md).

The Python package is a typed client for the CLI and the HTTP service. See
[docs/python.md](https://github.com/sutro-sh/spotquote/blob/main/docs/python.md).

## Documentation

- [Command-line reference](https://github.com/sutro-sh/spotquote/blob/main/docs/cli.md)
- [Output format](https://github.com/sutro-sh/spotquote/blob/main/docs/output-format.md)
- [Rate limits and freshness](https://github.com/sutro-sh/spotquote/blob/main/docs/rate-limits.md)
- [Running the service](https://github.com/sutro-sh/spotquote/blob/main/docs/service.md)
- [SkyPilot export](https://github.com/sutro-sh/spotquote/blob/main/docs/skypilot.md)
- [Python API](https://github.com/sutro-sh/spotquote/blob/main/docs/python.md)
- [Contributing](https://github.com/sutro-sh/spotquote/blob/main/CONTRIBUTING.md)

## License

[Apache 2.0](https://github.com/sutro-sh/spotquote/blob/main/LICENSE)
