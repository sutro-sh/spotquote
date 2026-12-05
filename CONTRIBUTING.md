# Contributing

This repository is exported automatically from Sutro's internal monorepo, where
spotquote is developed. Issues and pull requests are welcome here. When we
accept a pull request, we apply it in the monorepo with you credited as an
author, and it appears here with the next export. GitHub will show your pull
request as closed rather than merged.

Contributions need a passing `.github/monorepo-ci.sh`.

## Checks

```bash
.github/monorepo-ci.sh   # or: make ci
```

The script checks Rust formatting and Clippy, then runs the Rust and Python
tests.

- Tests use offline fixtures and localhost mock HTTP servers. They need localhost
  socket access.
- They need no cloud credentials, live APIs or GPU VMs.

## Adding a provider

1. Implement the async `Provider` trait in `src/providers/<cloud>.rs`.
2. Register it in `src/main.rs`.

Inside the provider:

- Use `Context.http` for provider HTTP requests.
- Use `Context.emit` for source-preserving records.
- Record a scope failure with `Context.failure`. It signals shared cancellation
  and returns an error.
- Return an error when the whole provider cannot proceed.

The service owns everything across providers: concurrency, deadlines, run
identifiers, backpressure and terminal status events.

To embed collection in another Rust process, call `CatalogService::fetch` with a
bounded Tokio sender.

## Adding GPU models and VM families

GPU models and their machines:

- `src/gpu.rs`: the `GpuType` models, the AWS and Azure machine tables with whole
  GPUs per machine, and GCP's accelerator names. AWS counts come from EC2
  `DescribeInstanceTypes`. Azure counts come from each size series'
  documentation, because Resource SKUs report a partial GPU as one.
- `src/normalize.rs`: `GCP_FAMILIES`, how GCP bills each machine family. GCP's
  machine-type inventory gives vCPUs, memory, GPUs and Local SSD; a family needs
  its CPU, RAM and GPU SKU names and the markets GCP sells it in. A new family
  shows up as `no_price_rule` in the `prices` summary.
- Nebius machines take their model from the platform name.

Leave out machines with a fraction of a GPU. Update
[Machines it prices](docs/cli.md#prices) with any change.

## Shared cancellation

All selected clouds share cancellation. Any of these stops every unfinished
provider future, including its regional requests and credential helpers:

- A terminal API error.
- A credential error.
- A reported scope failure.
- A provider timeout.

Rules that follow:

- Transient requests still use the bounded retry policy. Exhausting it fails the
  whole run.
- Records already written stay on disk.
- `run_finished` records the failed and cancelled statuses.
- A cloud that completed before the failure stays marked complete. The command
  still exits 2.
- A known unavailable quote is data, not a cloud failure.

## Releasing

For maintainers. A `vX.Y.Z` tag on this repository publishes the crate to
crates.io and the Python package to PyPI through trusted publishing, with
`.github/workflows/release.yml`.

1. In the monorepo, set `version` to `X.Y.Z` in both `Cargo.toml` and
   `pyproject.toml`, and commit the `Cargo.lock` that the next `cargo build`
   updates. Merge, then wait for the export to reach `main` here.
2. Tag the exported commit and create its GitHub release:

   ```bash
   gh release create vX.Y.Z --repo sutro-sh/spotquote --target <commit> --generate-notes
   ```

   The workflow fails unless the tag matches both versions.
3. Approve the `release` environment in the workflow run. Both publish jobs
   wait for it.

If one registry publishes and the other fails, re-run only the failed job: a
version cannot be published twice. If the tag does not start a run, start one
with `gh workflow run release.yml --repo sutro-sh/spotquote --ref vX.Y.Z`. Run
the workflow from a branch for a dry run that checks and builds both packages
without publishing.
