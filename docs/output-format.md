# Output format

This page defines the JSON Lines output of `spotquote fetch` (schema version 1), its event kinds, and its exit codes.

## Events

Every line is a self-contained event:

```json
{"schema_version":1,"selection":"all","types":[],"run_id":"uuid","provider":"aws","kind":"retail_row","scope":"us-east-2","fetched_at":"2026-11-10T00:00:00Z","source":"https://provider.example/catalog.csv","data":{"SKU":"example","PricePerUnit":"1.234"}}
```

`data` keeps the source payload. Event kinds:

| Kind | Data shape |
| --- | --- |
| `provider_started`, `coverage` | Lifecycle, and the requested and available scope. |
| AWS `regions`, `zone_page`, `instance_type_offering_page`, `instance_type_page`, `spot_page` | Original EC2 response XML in `data.xml`. Paginated responses also have `data.as_of`. XML keeps nested hardware details and AZ identifiers without a lossy projection. |
| AWS `gpu_attribute_page`, `retail_product_page` | Original Pricing API JSON pages. `PriceList` contains JSON-encoded product strings, including all returned pricing terms. |
| AWS `retail_index`, `retail_metadata`, `retail_row` | The original index JSON. Then five CSV preamble records. Then one object per CSV row, with the original header names and **string** values, including blanks and decimal precision. |
| Azure `retail_page` | Original page, including `Items`, pagination and currency metadata. |
| GCP `sku_page` | Original page, including `skus` and pricing expressions. `scope` distinguishes Compute Engine from TPU. |
| GCP `machine_type_page` | `prices` only. The original aggregated machine-type page for the accelerator-optimized (A) and graphics (G) machine families, which hold every GPU machine type. `items` has a key for every zone the project can see; a zone without a match carries a warning instead of `machineTypes`. |
| Azure `resource_sku_page` | `prices` in usable-only mode only (see [cli.md](cli.md#prices)). One region's Resource SKUs: `value` keeps the priced VM sizes as returned, restrictions included. `virtual_machine_skus` counts every VM size listed there, and `unrestricted_virtual_machine_skus` those the subscription can use. `scope` is the region. |
| Nebius `spot_page`, `tenant_page`, `project_page`, `platform_page` | Original pages. Inventory and project metadata support joining prices to geography and resources. |
| Nebius `compute_quote` | `{ "request": ..., "response": ... }`. `scope` identifies the project, platform, preset and purchase model. |
| Nebius `quote_unavailable` | The request and `reason: "provider_has_no_sku"`. The calculator explicitly has no price for this combination. This is not a zero-price quote or a failed fetch. |
| `error` | The failed scope and a redacted diagnostic. Provider HTTP error bodies and credential-helper output are never copied into errors. `inventory_unreadable: true` marks a machine list that usable-only mode couldn't read; the message says how to fix it. |
| `provider_finished` | Provider status (`complete`, `failed` or `cancelled`), error count, elapsed milliseconds, and the count of preceding provider events. |
| `run_finished` | Array of all provider outcomes. Always the last line of a normally completed invocation, including failed runs. |

## Interpreting prices

- Prices keep provider units. Do not assume every number is USD per VM-hour.
- `spotquote fetch` does no SKU deduplication, cheapest-row selection, unit conversion
  or ranking.
- GPU filtering is opt-in.
- Provider timestamps stay in the raw payloads.
- `fetched_at` is when the record was emitted. It is **not** a claim about the
  age of the price.

## Exit codes

| Code | Meaning |
| --- | --- |
| **0** | All selected providers completed their stated scopes. |
| **1** | Fatal setup or output failure. |
| **2** | A provider or scope failed or timed out. All unfinished providers were cancelled. |

## Using a snapshot safely

- Before publishing a complete snapshot, require both a `run_finished` event and
  complete provider statuses.
- An interrupted file can contain valid earlier lines and an incomplete final
  line. No `run_finished` event means the run did not finish.
- A failed run can still contain earlier complete pages.
- Do not treat missing prices as zero.
- Do not drop a previously known catalog just because a scope failed in a new run.
