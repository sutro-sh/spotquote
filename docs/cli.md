# Command-line reference

This page covers the `spotquote` commands, their options, and the credentials each provider needs.

## prices

`spotquote prices` fetches current GPU prices and prints one row per machine, region
and market, cheapest per GPU-hour first.

```bash
spotquote prices --gpu H100:8 --providers gcp,aws --spot --limit 20
spotquote prices --gpu H100:8 A100:8 --max-gpu-hour 3
spotquote prices --gpu H100:1 --providers gcp --format json
spotquote prices --gpu H100 --providers gcp --raw evidence.jsonl
```

| Option | Meaning |
| --- | --- |
| `--gpu` | GPU selectors, as in [GPU counts](#gpu-counts). Defaults to every supported model. |
| `--providers` | Clouds to query. Defaults to all four. |
| `--spot`, `--on-demand` | Only one market. Defaults to both. |
| `--regions` | Only these provider regions, e.g. `eastus,us-east-1`. |
| `--max-gpu-hour` | Drop rows above this USD per GPU-hour. |
| `--limit` | Print only the N cheapest rows. |
| `--format` | `table` (default), `json` or `csv`. |
| `--raw` | Also save the raw provider events to a new JSONL file, as evidence. |
| `--price-list-only` | Print every priced machine without checking that your account can launch it there. GCP rows are still checked. See Inventory below. |
| `--gcp-project` | The project whose Compute Engine API lists where GCP machine types are offered. Defaults to the credential's project. User credentials from `gcloud auth application-default login` name no project unless you set a quota project, so pass this flag with them. |
| `--azure-subscription` | The subscription used to list which Azure VM sizes you can use. Defaults to the Azure CLI's current subscription. |
| `--azure-cli` | The Azure CLI that provides the token. Defaults to `az`. |

The connection options (`--aws-profile`, `--gcp-credentials`,
`--nebius-projects` and the rest) and saved connection defaults work as they do
for `fetch`.

Output:

- Prices are USD per hour, for the whole machine and per GPU. JSON and CSV keep
  exact decimals; the table rounds to four places.
- AWS spot prices are per zone: `zone` is your account's zone name and
  `zone_id` the stable zone ID. All other prices are per region.
- Nebius quotes can differ by project, so each row names its `project_id`. The
  table prints rows that differ only by project once, and `--limit` counts the
  lines it prints.
- `excludes` lists costs a price leaves out: extra disks, network traffic and IP
  addresses. GCP prices include the Local SSD a machine comes with.
- A machine with a missing or unclear price is dropped, never shown as zero.
  The summary on stderr counts these, and names GCP GPU machines it can't price
  (see [Not priced](#not-priced)).

Inventory:

By default, `prices` runs in usable-only mode. A row appears only if the cloud's own
machine list, read with your credentials, says your account can launch that
machine there. spotquote reads AWS's instance type offerings, Azure's Resource
SKUs list and GCP's machine types per zone. Quotas and free capacity aren't
checked.

spotquote drops every other priced machine, and the `Excluded:` summary on
stderr counts it by reason:

- `not_sold_in_region`: spotquote read the region's machine list, and the
  machine isn't on it.
- `not_usable_by_account`: your account can't read the region's machine list,
  or the list says your account can't use the machine there. This covers AWS
  regions you haven't enabled, GCP regions your project can't see, Azure regions
  where your subscription can use no VM size, and Azure sizes restricted for your
  subscription in that region.

If spotquote can't read a cloud's machine lists at all, `prices` fails and says
how to fix it. This happens without an Azure login, without a permission listed
in [Coverage and credentials](#coverage-and-credentials), or when no region's
list is readable.

With `--price-list-only`, spotquote reads no machine lists. It prints every
machine the pricing APIs return, and needs only pricing credentials. This
includes machines a cloud prices in regions where it doesn't sell them, and
machines your account can't launch. GCP rows are still checked, as in usable
mode, because their machine shapes come from GCP's machine type list. A line on
stderr says so.

Nebius has no modes. It quotes only what each project's region offers.

Rows are printed only when every selected provider completed. If any provider
fails, `prices` prints the failures on stderr and exits with code 2. Setup
errors exit with code 1.

Machines it prices:

| GPU | AWS | Azure | GCP |
| --- | --- | --- | --- |
| B300 | `p6-b300` | — | — |
| B200 | `p6-b200` | — | `a4-highgpu-8g` (spot) |
| GB300 | — | `ND128isr_GB300_v6`, `ND128isrG5_GB300_v6` | — |
| GB200 | `p6e-gb200` | `ND128isr_NDR_GB200_v6` | — |
| H200 | `p5e`, `p5en` | `ND96isr_H200_v5` | `a3-ultragpu-8g`, `-nolssd` (spot) |
| H100 | `p5` | `NC40ads_H100_v5`, `NCC40ads_H100_v5`, `NC80adis_H100_v5`, `ND96isr_H100_v5` | `a3-highgpu-*`, `a3-megagpu-8g`, `a3-edgegpu-8g`, `-nolssd` |
| A100 | `p4d`, `p4de` | `NC*ads_A100_v4`, `ND96asr_v4`, `ND96amsr_A100_v4` | `a2-highgpu-*`, `a2-megagpu-16g`, `a2-ultragpu-*` |
| MI300X | — | `ND96isr_MI300X_v5` | — |
| L40S | `g6e` | — | — |
| L4 | `g6`, `gr6` | — | `g2-standard-*` |
| RTXPRO6000 | `g7e` | `NC144ds_xl`, `NC144lds_xl`, `NC288ds_xl`, `NC288lds_xl` (`_RTXPRO6000BSE_v6`) | `g4-standard-48` and larger |
| RTXPRO4500 | `g7` | — | — |
| A10G | `g5` | — | — |
| A10 | — | `NV36ads_A10_v5`, `NV36adms_A10_v5`, `NV72ads_A10_v5` | — |
| T4 | `g4dn` | `NC*as_T4_v3` | — |
| T4G | `g5g` | — | — |
| V100 | `p3dn` | `NC6s_v3`, `NC12s_v3`, `NC24s_v3`, `NC24rs_v3` | — |
| M60 | — | `NV12s_v3`, `NV24s_v3`, `NV48s_v3` | — |
| MI25 | — | `NV32as_v4` | — |
| V620 | — | `NG32ads_V620_v1`, `NG32adms_V620_v1` | — |
| V710 | — | `NV24ads_V710_v5`, `NV28adms_V710_v5` | — |

- **Nebius:** every GPU platform your projects can quote, by the model in its
  name. Today that is H100, H200, B200, B300, L40S and RTX PRO 6000
  (`gpu-rtx6000`).
- A machine appears only where its cloud publishes a price and, in usable-only mode,
  your account can launch it (see Inventory above). A model with no machines on
  a cloud gives no rows there.
- A100 covers the 40 GB and 80 GB GPUs. H100 includes Azure's H100 NVL
  (`NC*_H100_v5`) and GCP's A3 Mega.
- GCP sells A3 High below eight GPUs, A3 Ultra and A4 as spot only.
- GCP prices add up each machine's CPU, memory, GPU and bundled Local SSD rates
  from the billing catalog. A4 is billed per GPU, with the rest of the machine
  included. A3 Mega and A3 Ultra use their own CPU and memory rates (the `A3Plus`
  and `A3Ultra` SKUs).

### Not priced

- **A fraction of a GPU:** AWS `g6f` and `gr6f`; Azure's partial-GPU sizes of
  the NVads A10 v5, NV V710 v5, NVv4, NGads V620 and NC RTX PRO 6000 series; GCP
  `g4-standard` below 48 vCPUs.
- **Reserved capacity only, with no hourly list price:** GCP A4X (GB200), A4X Max
  (GB300) and A5X. The stderr summary names them as `capacity_blocks_only`.
- **No public price:** for example AWS `p7-rubin`, Azure GB300, and Nebius GB300
  today. They get rows once the cloud publishes a price.
- **GPUs attached to GCP N1 machines** (T4, V100, P100, P4): the price depends on
  the N1 machine you attach them to.
- **Accelerators that aren't GPUs:** AWS Trainium and Inferentia, GCP TPUs and
  Azure's FPGA (NP) sizes.
- **Azure sizes whose documentation gives no GPU count:** `ND96is_MI300X_v5`,
  `ND40rs_v2`, the NCads A10 v4 series and the NV v2 series.
- **A new GCP GPU machine family** has no billing rule until one is added. The
  stderr summary names it as `no_price_rule`. To add models or machines, see
  [CONTRIBUTING.md](../CONTRIBUTING.md#adding-gpu-models-and-vm-families).

## fetch

`spotquote fetch` collects raw provider pricing records and writes them as JSON Lines.
It never launches resources. The output format is described in
[output-format.md](output-format.md). Request pacing and retries are described in
[rate-limits.md](rate-limits.md).

### Run and output files

Install Rust with rustup. The project pins Rust 1.93.1. From the project
directory, install the `spotquote` executable once:

```bash
cargo install --path . --locked
spotquote fetch gpu --output gpu-catalog.jsonl
spotquote fetch --gpu H100 A100 H200
spotquote fetch --output full-catalog.jsonl
```

Cargo installs `spotquote` into `~/.cargo/bin`, which must be on `PATH`. The command
then works from any directory. Re-run the install command after code changes to
update the installed executable.

By default, `spotquote fetch` writes a new file in the current directory:

- `catalog-all-<timestamp>-<id>.jsonl` for the full compute catalog.
- `catalog-gpu-<timestamp>-<id>.jsonl` in GPU mode.

The file path is printed before collection starts.

Progress always goes to stderr:

- On an interactive terminal, each cloud gets an animated spinner. It shows
  elapsed time, record and page counts, errors, and the final status.
- Totals are unknown, so there is no percentage or ETA.
- XML responses count as pages, not as parsed records.
- Non-interactive terminals get plain start and completion messages.

Output options:

- `--output filename.jsonl` chooses the file.
- `--stdout` streams JSON Lines to stdout for piping.

Files are always created new. Existing files are never overwritten. A partial
run still leaves a readable file. Full compute catalogs can be large, so use the
release build for routine collection.

```bash
spotquote fetch --providers aws --aws-profile my-profile --aws-regions us-east-2
spotquote fetch --providers gcp --output gcp-compute.jsonl
spotquote fetch --providers nebius --nebius-projects project-id
spotquote fetch --requests-per-second 2 --concurrency 4 --deadline-seconds 3600
spotquote fetch --help
```

### Selecting GPU models

```bash
spotquote fetch --gpu H100 A100 H200
spotquote fetch --gpu h100,h200 --providers aws,azure
```

`--gpu` selects any of the named models (OR semantics), and implies `fetch gpu`. Names are
case-insensitive.

- Supported models: H100, H200, A100, B200, B300, GB200, GB300, L4, L40S, A10G,
  A10, T4, T4G, V100, M60, RTXPRO6000, RTXPRO4500, MI300X, MI25, V620 and V710.
  [Machines it prices](#prices) maps them to each cloud's machines.
- `spotquote fetch gpu` without `--gpu` fetches every supported model. Plain
  `spotquote fetch` fetches the full compute catalog.
- Unknown names are rejected. `spotquote` never silently fetches an empty catalog.
- It names GPU models, optionally with a GPU count per machine (see
  [GPU counts](#gpu-counts)), not provider VM size names.

Each provider narrows its requests before fetching:

| Provider | How `--gpu` narrows the fetch |
| --- | --- |
| AWS | Maps models to their instance families (see [Machines it prices](#prices)). This narrows hardware, spot and Pricing API requests. It first lists regional instance-type offerings, then requests hardware by exact instance type. This avoids scanning empty pages of the whole hardware catalog. Spot pages request up to 1,000 entries. GPU mode requires the Pricing API. Bulk CSV is used only for full-compute fetches. |
| Azure | Narrows its retail query by model, including sizes whose names omit the GPU model, such as `NC6s_v3` (V100). The API rejects a filter with more than 16 `or` conditions, so a broader selection, such as every model, fetches every GPU family's prices and selects locally. |
| GCP | Filters downloaded SKU pages. It keeps the CPU, RAM and GPU rates of the selected models' machine families, and shared rates such as Local SSD. |
| Nebius | Selects platforms whose name or description names a selected model before requesting quotes. |

A model a provider does not offer produces no matching offerings.

Provider-family mappings live in `src/gpu.rs` and in the Azure and GCP adapters.
They need updates when providers introduce new VM families.

Every output event includes the requested `types`, so a selected subset cannot be
confused with all GPUs.

### GPU counts

```bash
spotquote fetch --gpu H100:1
spotquote fetch --gpu H100:1 A100:8 H200:8
```

`MODEL:COUNT` means exactly that many physical GPUs per VM.

- Each model/count pair is an alternative. `H100:1 A100:8` never includes
  eight-H100 or one-A100 machines.
- Plain `H100` still selects any count.
- Counts must be positive integers.
- Events keep the legacy model-only `types` field. They add `gpu_selectors`,
  with canonical strings such as `H100:1`.

How each provider applies counts:

- **AWS** sends exact machine-type filters, validates counts in hardware
  responses, and requests spot prices only for matching machines.
- **Azure** pushes explicit SKU names into its retail query. Supported count
  mappings live in `src/gpu.rs` and must be extended for new shapes.
- **Nebius** filters presets before calculator calls.
- **GCP** billing records are shared components, not machine records. The raw
  catalog keeps the required components. The exact machine/count constraint is
  applied only when producing [SkyPilot placements](skypilot.md).

General region metadata and per-GPU spot rates stay in the raw catalog.

### Saved connection defaults

Store profile names and credential-file paths in `~/.config/spotquote/config.json`, or
in `$XDG_CONFIG_HOME/spotquote/config.json` when `XDG_CONFIG_HOME` is set:

```json
{
  "aws_profile": "my-aws-profile",
  "gcp_credentials": "/absolute/path/to/gcp-service-account.json",
  "nebius_cli": "/absolute/path/to/nebius",
  "nebius_profile": "my-nebius-profile"
}
```

- Every field is optional. `aws_cli`, `azure_cli`, `azure_subscription` and
  `gcp_project` are also supported.
- The file stores references to existing credentials, not credential contents.
- Use absolute file paths.

AWS profile precedence, highest first:

1. `--aws-profile`
2. The current `AWS_PROFILE`
3. The saved `aws_profile`
4. The AWS default credential chain

So you can switch profiles in your shell without editing the file.

For the other connection settings, the order is:

1. Explicit command flags.
2. Saved defaults.
3. Provider environment variables and default configuration.

A stale `GOOGLE_APPLICATION_CREDENTIALS` value therefore does not override an
explicitly configured credential file. Without saved defaults, the usual provider
credential chains apply. `NEBIUS_IAM_TOKEN`, when set, supplies the Nebius token
directly.

Use `spotquote fetch --config /path/to/config.json` (or `prices --config`), or set `SPOTQUOTE_CONFIG`, to choose
a configuration file. A missing default file is fine. A missing file that you
selected explicitly, or an invalid configuration, is an error.

### Coverage and credentials

Selection modes:

- `fetch` (or `fetch all`) retrieves the full compute catalog.
- `fetch gpu` selects GPU pricing: all purchase models and OS variants, plus
  supporting hardware and price components. `fetch gpus` is an alias.

Every event records `selection`, so a GPU snapshot cannot be mistaken for a full
compute snapshot.

GPU mode reduces work differently by provider:

- **Azure** sends an API filter for the NC, ND, NG and NV families, which reduces
  downloaded pages. The GPU-family list is explicit in the adapter. Update it if
  Azure introduces another family. NP (FPGA) is excluded.
- **Nebius** uses preset GPU counts to skip CPU calculator requests, and filters
  platform and spot records. Project discovery is still needed.
- **AWS** discovers positive GPU-count values. It filters `GetProducts` by GPU
  count and region, and to the only variant it prices (Linux, shared tenancy, no
  pre-installed software, on-demand capacity), before downloading retail
  prices. Spot requests use GPU types
  discovered from hardware metadata. Full-compute mode still uses bulk CSVs.
  - If the filtered Pricing API fails, including for missing permissions, the
    whole run fails and other clouds are cancelled. It never falls back to bulk
    CSV.
  - GPU mode needs `pricing:GetAttributeValues` and `pricing:GetProducts` for
    this fast path.
  - `spotquote` never modifies IAM policies.
- **GCP** downloads Compute Engine SKU pages and filters them locally. It keeps
  GPU rates, A/G-family and N1 CPU/RAM components, local SSD, and GPU-specific
  license rates for whole-VM costing. TPU SKUs are excluded. The Catalog API has
  no SKU-level server filter, so download savings are limited.

GPU selection filters arrays and CSV rows. Selected records keep all their fields
and the original page metadata. Page counts can describe the original source
page. The data is still unnormalized:

- Supporting GCP components are not standalone GPU machines.
- Attached-GPU hardware compatibility needs downstream validation.

| Provider | Collected data | Authentication and boundaries |
| --- | --- | --- |
| AWS | Every row of each selected region's current AmazonEC2 retail CSV: on-demand, reserved, CPU/GPU, OS variants and ancillary SKUs. Current spot prices for all returned instance types and OS descriptions. Instance-type and availability-zone inventories. | AWS CLI v2 credential export (`aws configure export-credentials`), or `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and optional `AWS_SESSION_TOKEN`. `--aws-profile` or `AWS_PROFILE` selects a profile. Requires `ec2:DescribeRegions`, `ec2:DescribeAvailabilityZones`, `ec2:DescribeInstanceTypes` and `ec2:DescribeSpotPriceHistory`. Named GPU selection also requires `ec2:DescribeInstanceTypeOfferings`, except for `prices --price-list-only`. Retail files are public and default to all commercial regions. EC2 inventory and spot prices cover only account-enabled regions. The `coverage` event lists both sets. `--aws-regions` selects regions. China and GovCloud partitions are not implemented. |
| Azure | All USD Virtual Machines retail API records: CPU/GPU, all returned OS and purchase models, including Spot/Low Priority, reservations, and savings-plan fields when provided. Pagination keeps full pages. `prices` also reads the Resource SKUs list of each region with a retail price, except with `--price-list-only`. | The retail API is public and needs no credentials. For `prices` without `--price-list-only`, a token from the Azure CLI (`az account get-access-token`) reads the Resource SKUs list, for `--azure-subscription` or the CLI's current subscription. Capacity, quotas and negotiated prices are not queried. |
| GCP | Full USD Cloud Billing Catalog SKU pages for Compute Engine and Cloud TPU. Includes all returned purchase models, components, units, tiers, geography and effective-time metadata. Related network and storage SKUs in these services are kept too. `prices` also lists A and G family machine types in every zone. | Application Default Credentials, or a service-account JSON file via `--gcp-credentials` or `GOOGLE_APPLICATION_CREDENTIALS`. The Cloud Billing API must be enabled for the credential's project. For `prices`, the Compute Engine API must be enabled in `--gcp-project` or the credential's project, with `compute.machineTypes.list`. Tokens refresh through `gcp_auth`. |
| Nebius | Public spot-price pages. Platform and preset inventories. On-demand and spot calculator quotes for every visible CPU/GPU preset in accessible projects. Each quote carries its raw request and response. | `NEBIUS_IAM_TOKEN`, or `nebius iam get-access-token`. Use `--nebius-cli /path/to/nebius` and `--nebius-profile` if needed. By default, `spotquote` lists accessible tenants and projects. `--nebius-projects` selects projects explicitly. Coverage is specific to the account and projects. It does not claim a global inventory of inaccessible regions or private offers. |

Credentials and failures:

- The AWS, Azure and Nebius CLIs are used only to obtain credentials. Catalog HTTP,
  pagination, signing, parsing and concurrency all run in Rust.
- `--aws-cli` selects the AWS executable.
- Any cloud failure aborts the whole run. This includes authentication and
  permission failures.
- AWS and Nebius credentials are acquired once per fetch. Use credentials that
  stay valid for the whole fetch. If they expire, the result is partial, never
  silently complete.

Nebius quotes:

- Calculator POSTs estimate costs. They do not create instances.
- Spot quotes set both `preemptible.onPreemption=STOP` and `followsSpotPrice={}`.
- A preset/model combination with no published SKU produces a
  `quote_unavailable` event. Other rejected quote requests are errors.
- Quotes can reflect account-specific offers. Keep their offer metadata when
  comparing them.

"All compute" means the VM and accelerator pricing sources above, including CPU
records. It does not include:

- Every managed cloud product, for example AWS Lambda or Azure Functions.
- Every contract discount.
- Live launch capacity.

GCP component SKUs need assembly downstream before they represent a whole VM.
