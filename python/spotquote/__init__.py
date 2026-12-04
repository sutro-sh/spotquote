"""Python API backed by the installed Rust ``spotquote`` executable.

Credentials and AWS_PROFILE are inherited at call time. No network requests or
credential discovery occur on import. This package never launches cloud VMs.
"""
from __future__ import annotations

import asyncio
from collections.abc import Iterator, Sequence
from dataclasses import dataclass
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
from tempfile import TemporaryDirectory
from typing import Any, Literal
from uuid import uuid4

__all__ = [
    "CatalogClient", "CatalogError", "CatalogResult", "FetchOptions",
    "fetch", "fetch_async", "fetch_resources", "fetch_resources_async",
]


@dataclass(frozen=True)
class FetchOptions:
    """Provider selection, pacing and placement filters; defaults mirror spotquote."""

    selection: Literal["all", "gpu"] | None = None
    providers: Sequence[str] | None = None
    aws_regions: Sequence[str] = ()
    spot_only: bool = False
    max_gpu_hour: float | None = None
    skypilot_catalog_dir: str | Path | None = None
    requests_per_second: int | None = None
    concurrency: int = 4
    deadline_seconds: int = 3600


@dataclass(frozen=True)
class CatalogResult:
    """Persistent files from a completed fetch; caller owns their retention."""

    catalog_path: Path
    skypilot_path: Path | None
    outcomes: list[dict[str, Any]]
    diagnostics: str

    def iter_events(self) -> Iterator[dict[str, Any]]:
        """Read catalog records lazily instead of loading all prices into RAM."""
        with self.catalog_path.open() as source:
            for line in source:
                yield json.loads(line)

    def resources(self) -> dict[str, Any]:
        """Load the ordered dictionary accepted by sky.Task.set_resources()."""
        if self.skypilot_path is None:
            raise ValueError("Fetch with skypilot=True to produce ordered resources")
        return json.loads(self.skypilot_path.read_text())


class CatalogError(RuntimeError):
    """Collector failure, timeout, or incomplete output. fetch() retains partial files."""

    def __init__(
        self, message: str, *, catalog_path: Path, skypilot_path: Path | None,
        returncode: int | None = None, stderr: str = "", timed_out: bool = False,
    ):
        super().__init__(message)
        self.catalog_path = catalog_path
        self.skypilot_path = skypilot_path
        self.returncode = returncode
        self.stderr = stderr
        self.timed_out = timed_out


def _kill_group(pid: int) -> None:
    try:
        os.killpg(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


@dataclass(frozen=True)
class CatalogClient:
    """Reuse Rust collection logic without depending on Python cloud SDKs.

    ``spotquote`` must be installed separately and available on PATH, or supplied via
    ``executable``. Profile/config overrides follow the CLI's usual precedence.
    Each call is a fresh fetch; this client is not a shared price cache.
    """

    executable: str | Path = "spotquote"
    config: str | Path | None = None
    aws_profile: str | None = None
    gcp_credentials: str | Path | None = None
    nebius_profile: str | None = None

    def _prepare(
        self, types: Sequence[str], output_dir: str | Path, skypilot: bool,
        options: FetchOptions,
    ) -> tuple[list[str], Path, Path | None]:
        binary = shutil.which(str(self.executable))
        if binary is None:
            raise FileNotFoundError(
                f"spotquote executable not found: {self.executable}. "
                "Install it with `cd /path/to/spotquote && cargo install --path . --locked`, "
                "or pass CatalogClient(executable='/path/to/spotquote')."
            )
        selection = options.selection or ("gpu" if types or skypilot else "all")
        if types and selection != "gpu":
            raise ValueError("GPU selectors require selection='gpu'")
        if skypilot and selection != "gpu":
            raise ValueError("SkyPilot export requires selection='gpu'")
        if not skypilot and (
            options.spot_only or options.max_gpu_hour is not None
            or options.skypilot_catalog_dir is not None
        ):
            raise ValueError("SkyPilot options require skypilot=True")
        if options.providers is not None and not options.providers:
            raise ValueError("providers must contain at least one cloud")
        directory = Path(output_dir).absolute()
        directory.mkdir(parents=True, exist_ok=True)
        name = f"catalog-{selection}-{uuid4().hex}"
        catalog = directory / f"{name}.jsonl"
        placement = directory / f"{name}.skypilot.json" if skypilot else None
        command = [binary, "fetch", selection, "--output", str(catalog)]
        if self.config is not None:
            command.extend(["--config", str(self.config)])
        if types:
            command.extend(["--gpu", *types])
        for flag, value in [
            ("--aws-profile", self.aws_profile),
            ("--gcp-credentials", self.gcp_credentials),
            ("--nebius-profile", self.nebius_profile),
            ("--skypilot-output", placement),
            ("--skypilot-catalog-dir", options.skypilot_catalog_dir),
            ("--skypilot-max-gpu-hour", options.max_gpu_hour),
            ("--requests-per-second", options.requests_per_second),
            ("--concurrency", options.concurrency),
            ("--deadline-seconds", options.deadline_seconds),
        ]:
            if value is not None:
                command.extend([flag, str(value)])
        if options.providers is not None:
            command.extend(["--providers", ",".join(options.providers)])
        if options.aws_regions:
            command.extend(["--aws-regions", ",".join(options.aws_regions)])
        if options.spot_only:
            command.append("--skypilot-spot-only")
        return command, catalog, placement

    @staticmethod
    def _result(
        catalog: Path, placement: Path | None, returncode: int, stderr: str,
    ) -> CatalogResult:
        if returncode:
            raise CatalogError(
                f"spotquote fetch failed (exit {returncode}): {stderr.strip()}",
                catalog_path=catalog, skypilot_path=placement,
                returncode=returncode, stderr=stderr,
            )
        try:
            last = ""
            with catalog.open() as source:
                for line in source:
                    last = line
            terminal = json.loads(last)
            if terminal["kind"] != "run_finished" or not terminal["data"] or any(
                outcome["status"] != "complete" for outcome in terminal["data"]
            ):
                raise ValueError("catalog is incomplete")
            if placement is not None:
                resources = json.loads(placement.read_text())
                if not resources["ordered"]:
                    raise ValueError("placement list is empty")
        except (OSError, ValueError, KeyError, TypeError) as error:
            raise CatalogError(
                "spotquote exited successfully but did not produce a complete catalog/export",
                catalog_path=catalog, skypilot_path=placement,
                returncode=returncode, stderr=stderr,
            ) from error
        return CatalogResult(catalog, placement, terminal["data"], stderr)

    def fetch(
        self, types: Sequence[str] = (), *, output_dir: str | Path = ".",
        skypilot: bool = False, options: FetchOptions | None = None,
        timeout: float | None = None,
    ) -> CatalogResult:
        """Fetch to unique persistent files. ``timeout`` bounds the whole call."""
        command, catalog, placement = self._prepare(
            types, output_dir, skypilot, options if options is not None else FetchOptions()
        )
        with subprocess.Popen(
            command, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
            text=True, start_new_session=os.name == "posix",
        ) as process:
            try:
                _, stderr = process.communicate(timeout=timeout)
            except BaseException as error:
                if os.name == "posix":
                    _kill_group(process.pid)
                else:
                    process.kill()
                _, stderr = process.communicate()
                if isinstance(error, subprocess.TimeoutExpired):
                    raise CatalogError(
                        f"spotquote fetch exceeded {timeout} seconds", catalog_path=catalog,
                        skypilot_path=placement, stderr=stderr, timed_out=True,
                    ) from error
                raise
        return self._result(catalog, placement, process.returncode, stderr)

    async def fetch_async(
        self, types: Sequence[str] = (), *, output_dir: str | Path = ".",
        skypilot: bool = False, options: FetchOptions | None = None,
        timeout: float | None = None,
    ) -> CatalogResult:
        """Nonblocking fetch; cancellation kills the collector process group on POSIX."""
        command, catalog, placement = self._prepare(
            types, output_dir, skypilot, options if options is not None else FetchOptions()
        )
        process = await asyncio.create_subprocess_exec(
            *command, stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.PIPE,
            start_new_session=os.name == "posix",
        )
        communication = asyncio.create_task(process.communicate())
        try:
            _, stderr = await asyncio.wait_for(asyncio.shield(communication), timeout)
        except BaseException as error:
            if os.name == "posix":
                _kill_group(process.pid)
            elif process.returncode is None:
                process.kill()
            _, stderr = await communication
            if isinstance(error, TimeoutError):
                raise CatalogError(
                    f"spotquote fetch exceeded {timeout} seconds", catalog_path=catalog,
                    skypilot_path=placement, stderr=stderr.decode(), timed_out=True,
                ) from error
            raise
        return await asyncio.to_thread(
            self._result, catalog, placement, process.returncode, stderr.decode()
        )

    def fetch_resources(
        self, types: Sequence[str] = (), *, options: FetchOptions | None = None,
        timeout: float | None = None,
    ) -> dict[str, Any]:
        """Fetch and return ordered SkyPilot resources; temporary files are removed."""
        with TemporaryDirectory(prefix="spotquote-python-") as directory:
            return self.fetch(
                types, output_dir=directory, skypilot=True, options=options, timeout=timeout,
            ).resources()

    async def fetch_resources_async(
        self, types: Sequence[str] = (), *, options: FetchOptions | None = None,
        timeout: float | None = None,
    ) -> dict[str, Any]:
        """Async fetch_resources; temporary files are cleaned up on all exits."""
        with TemporaryDirectory(prefix="spotquote-python-") as directory:
            result = await self.fetch_async(
                types, output_dir=directory, skypilot=True, options=options, timeout=timeout,
            )
            return result.resources()


_default_client = CatalogClient()
fetch = _default_client.fetch
fetch_async = _default_client.fetch_async
fetch_resources = _default_client.fetch_resources
fetch_resources_async = _default_client.fetch_resources_async

# The remote client reads scheduled snapshots and does not require the spotquote binary.
from .remote import RemoteCatalogClient, RemoteCatalogError
