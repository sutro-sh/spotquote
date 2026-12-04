# Python API

This page covers the `spotquote` Python package: the subprocess client that runs `spotquote fetch`, and the HTTP client for `spotquote serve`.

## Install

The package imports as `spotquote`. It needs Python 3.11 or later and has no
Python runtime dependencies.

From the project directory:

```bash
cargo install --path . --locked
python -m pip install .
```

## Subprocess client

`CatalogClient`, `fetch` and `fetch_resources` call the installed Rust `spotquote`
executable. They are a typed Python interface to the CLI, not an in-process Rust
extension. Fetch logic, credentials, rate limits, normalization and error
handling all stay in Rust.

### Get a SkyPilot resource dictionary

`fetch_resources` returns a dictionary you can pass straight to SkyPilot.
Temporary files are cleaned up.

```python
from spotquote import fetch_resources

resources = fetch_resources(["H100:1", "H200:1"], timeout=120)
task.set_resources(resources)
```

### Override connections and add filters

```python
from spotquote import CatalogClient, FetchOptions

client = CatalogClient(aws_profile="my-aws-profile")
options = FetchOptions(spot_only=True, max_gpu_hour=3)
resources = client.fetch_resources(["H100:1", "H200:1"], options=options)
# In an async application:
resources = await client.fetch_resources_async(["H100:1"], options=options)
```

- `AWS_PROFILE` and other provider environment variables are inherited at each
  call.
- If you omit explicit overrides, the CLI's
  [saved connection defaults](cli.md#saved-connection-defaults) apply.
- `CatalogClient` also accepts `executable`, `config`, `gcp_credentials` and
  `nebius_profile`.
- GPU selectors imply GPU mode. A plain `fetch()` collects all compute, like the
  CLI.
- Resource helpers always request GPU mode. An explicit selection that conflicts
  with GPU mode is rejected.

### Keep the raw data and the export

Use `fetch` when a scheduler or audit needs the files:

```python
from spotquote import fetch, CatalogError

try:
    result = fetch(
        ["H100:1", "H200:1"], output_dir="./snapshots", skypilot=True, timeout=120
    )
except CatalogError as error:
    print(error.returncode, error.timed_out, error.stderr)
    print(error.catalog_path)  # Partial output, if the collector started writing.
    raise

print(result.catalog_path, result.skypilot_path)
print(result.outcomes)
print(result.diagnostics)  # Collector summary and excluded-placement reasons.
resources = result.resources()
for event in result.iter_events():
    pass  # Stream records without loading the entire catalog into memory.
```

`fetch_async` takes the same arguments and returns the same result as `fetch`.

### Errors, timeouts and cancellation

- Async cancellation stops the collector, then propagates `CancelledError`.
- An overall timeout raises `CatalogError(timed_out=True)`.
- On POSIX, a timeout or cancellation kills the collector's process group,
  including credential helpers. On Windows, only the direct process is
  terminated.
- A nonzero collector exit, or an incomplete terminal record, never returns a
  successful result.
- The API captures progress output instead of printing it.
- `fetch` keeps its files on failure. Resource-only helpers delete their
  temporary files on both success and failure, so nothing is kept from their
  error paths.

### Caching

Each call starts a fresh collection. The Python client is not a cache. Worker
launch paths should normally read a shared, scheduled export instead.

The [SkyPilot export](skypilot.md) requirements, supported mappings and pricing
limits also apply to the Python API.

## HTTP client for `spotquote serve`

`RemoteCatalogClient(url, token, scope)` reads from a running
[catalog service](service.md). Its `offerings`, `quotes` and `status` methods
need no local Rust executable. The subprocess `CatalogClient` is unaffected.

```python
from spotquote import RemoteCatalogClient

client = RemoteCatalogClient("http://cloud-catalog:8080", token, "default")
status = client.status()
```
