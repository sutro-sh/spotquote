#!/usr/bin/env python3
"""Prepare a private catalog bundle and start a digest-pinned image on EC2."""
import argparse
import json
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys


def checked(command: list[str]) -> str:
    result = subprocess.run(command, check=True, text=True, capture_output=True)
    return result.stdout


def materialize(bundle: dict, directory: Path) -> None:
    config = bundle["config"]
    if config["database"] != "/var/lib/scc/catalog.sqlite" or config["listen"] != "0.0.0.0:8080":
        raise ValueError("Hosted catalog uses its retained volume and port 8080")
    directory.mkdir(mode=0o750, parents=True, exist_ok=True)
    os.chown(directory, 0, 10001)
    files = {**bundle.get("files", {}), "service.json": json.dumps(config)}
    for name, content in files.items():
        path = PurePosixPath(name)
        if path.is_absolute() or ".." in path.parts or name in {"", "."}:
            raise ValueError("Invalid bundle filename")
        destination = directory.joinpath(*path.parts)
        destination.parent.mkdir(parents=True, exist_ok=True)
        # Every ancestor must be traversable by the unprivileged container.
        for parent in [destination.parent, *destination.parent.parents]:
            if parent == directory.parent:
                break
            os.chown(parent, 0, 10001)
            os.chmod(parent, 0o750)
        temporary = destination.with_name(destination.name + ".incoming")
        with temporary.open("w") as stream:
            os.fchmod(stream.fileno(), 0o640)
            os.fchown(stream.fileno(), 0, 10001)
            stream.write(content)
        temporary.replace(destination)
    environment = bundle.get("environment", {})
    if any(not re.fullmatch(r"[A-Z][A-Z0-9_]*", key) or "\n" in value or "\r" in value for key, value in environment.items()):
        raise ValueError("Invalid catalog environment")
    env_path = directory / "container.env"
    env_path.write_text("".join(f"{key}={value}\n" for key, value in environment.items()))
    env_path.chmod(0o600)


def run_container() -> None:
    image = Path("/etc/scc/runtime/image.txt").read_text()
    command = ["docker", "run", "--rm", "--name", "sutro-cloud-catalog", "--network", "host",
               "--init", "--read-only", "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
               "--memory", "1g", "--cpus", "1.5", "--pids-limit", "128",
               "--tmpfs", "/tmp:rw,nosuid,size=128m", "--log-opt", "max-size=10m", "--log-opt", "max-file=3",
               "--env-file", "/etc/scc/runtime/container.env",
               "--mount", "type=bind,src=/etc/scc/runtime,dst=/run/catalog,readonly",
               "--mount", "type=bind,src=/var/lib/scc,dst=/var/lib/scc", image]
    os.execvp(command[0], command)


def main():
    if sys.argv[1:] == ["run"]:
        run_container()
        return
    parser = argparse.ArgumentParser()
    parser.add_argument("--secret", required=True)
    parser.add_argument("--region", required=True)
    parser.add_argument("--bootstrap-image", required=True)
    args = parser.parse_args()
    raw = checked(["aws", "secretsmanager", "get-secret-value", "--region", args.region,
                   "--secret-id", args.secret, "--query", "SecretString", "--output", "text"])
    bundle = json.loads(raw)
    image = bundle.get("image", args.bootstrap_image)
    if not re.fullmatch(r"[0-9]{12}\.dkr\.ecr\.[a-z0-9-]+\.amazonaws\.com/[a-z0-9/_-]+@sha256:[a-f0-9]{64}", image):
        raise ValueError("Catalog requires an immutable ECR image")
    if image.split("@")[0] != args.bootstrap_image.split("@")[0]:
        raise ValueError("Catalog updates must use the configured image repository")
    registry = image.split("/")[0]
    password = checked(["aws", "ecr", "get-login-password", "--region", registry.split(".")[3]])
    subprocess.run(["docker", "login", "--username", "AWS", "--password-stdin", registry],
                   input=password, text=True, check=True, capture_output=True)
    checked(["docker", "pull", image])
    directory = Path("/etc/scc/runtime")
    materialize(bundle, directory)
    (directory / "image.txt").write_text(image)
    (directory / "image.txt").chmod(0o600)


if __name__ == "__main__":
    try:
        main()
    except Exception:
        # Never put credential bundles, subprocess output, or provider bodies in journald.
        raise SystemExit("catalog credential/config preparation failed") from None
