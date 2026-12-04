# SkyPilot export

This page explains `--skypilot-output`, which turns a GPU fetch into an ordered SkyPilot resource list.

## Usage

```bash
spotquote fetch --gpu H100:1 --skypilot-output h100-1.skypilot.json
spotquote fetch --gpu H100:1 --skypilot-output h100-1-spot.skypilot.json \
  --skypilot-spot-only --skypilot-max-gpu-hour 3
```

`--skypilot-output PATH` writes a second file: a plain JSON resource dictionary.
Load it into a SkyPilot task:

```python
import json
import sky

with open("h100-1.skypilot.json") as f:
    task = sky.Task(run="...").set_resources(json.load(f))
```

## What the dictionary contains

- The dictionary uses `ordered`, not `any_of`.
- Each entry pins `infra` and `instance_type`, and sets `use_spot`. GCP entries
  also set the accelerator model and count.
- Order is by fresh USD/GPU-hour, then USD/VM-hour, then a deterministic
  placement key.
- Both spot and ordinary on-demand entries are included, unless
  `--skypilot-spot-only` is set.
- Small A3 High GPU machines are spot-only. They are not offered as ordinary
  on-demand candidates.
- Use a count selector (for example `H100:1`) for interchangeable worker sizes.
  See [GPU counts](cli.md#gpu-counts).

## When an export is written

- The export is opt-in, and asking for it implies `fetch gpu`.
- It does not change the raw JSON Lines output.
- Only successful, complete fetches produce an export.
- Existing destination files are never overwritten.
- The finished JSON is published atomically.
- If no entries are eligible, the export fails. It never writes an unconstrained
  request.
- When export is requested, the selected raw run is also kept in memory for
  normalization. Ordinary fetches keep streaming without holding it.

## Compatibility catalogs

The exporter reads local SkyPilot v8 `vms.csv` files. It uses them only for
supported machine, region/zone and hardware mappings. It never uses their
`Price` or `SpotPrice` values.

- The default directory is `~/.sky/catalogs/v8`. Override it with
  `--skypilot-catalog-dir PATH`.
- Missing compatibility catalogs fail explicitly.
- Refresh that compatibility inventory separately when new shapes or regions
  appear.

Provider-specific handling:

- **AWS:** spot AZ names are converted to stable AZ IDs, using the fetched
  account mapping.
- **Azure:** the known ND96isr H100 GPU-count error is corrected to eight GPUs for
  ranking.
- **GCP:** only A3 High and A2 High/Mega (A100 40GB) are assembled, from CPU, RAM,
  GPU and Local SSD rates. SkyPilot's catalog doesn't list the bundled Local SSD
  of other families. `spotquote prices`, which reads GCP's machine types, prices
  every GCP GPU family.

Missing, ambiguous or unsupported prices are excluded and summarized on stderr.
Not every raw record becomes a placement. The file contains no diagnostic keys
that SkyPilot would reject.

## Price caveats

- Prices cover VM compute. They exclude separately billed storage, network and
  IPs, and private discounts.
- `--skypilot-max-gpu-hour` filters on the observed compute price. It is not a
  provider-enforced bid. It does not guarantee future prices or capacity.
- Keep exports scoped to the same cloud accounts and projects, and refresh them
  before use.
- Fetching and exporting never launch resources.
