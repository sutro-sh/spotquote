#!/usr/bin/env python3
"""CLI-compatible credential helper; renew a service-account token each fetch."""
import argparse
import sys


def main():
    from nebius.sdk import SDK

    parser = argparse.ArgumentParser()
    parser.add_argument("--profile", required=True, help="Mounted service-account JSON path")
    args, _ = parser.parse_known_args()
    sdk = SDK(credentials_file_name=args.profile, user_agent_prefix="spotquote")
    try:
        token = sdk.get_token_sync(timeout=30)
        print(token.to_dict()["token"])
    finally:
        sdk.sync_close(timeout=5)


if __name__ == "__main__":
    try:
        main()
    except Exception:
        print("Nebius credential acquisition failed", file=sys.stderr)
        sys.exit(1)
