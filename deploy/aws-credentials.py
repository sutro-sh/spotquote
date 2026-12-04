#!/usr/bin/env python3
"""Export the normal AWS credential chain without requiring an AWS CLI version."""
import argparse
import json
import sys


def main():
    import boto3

    parser = argparse.ArgumentParser()
    parser.add_argument("--profile")
    args, _ = parser.parse_known_args()
    credentials = boto3.Session(profile_name=args.profile).get_credentials()
    frozen = credentials.get_frozen_credentials()
    print(json.dumps({"Version": 1, "AccessKeyId": frozen.access_key,
                      "SecretAccessKey": frozen.secret_key, "SessionToken": frozen.token}))


if __name__ == "__main__":
    try:
        main()
    except Exception:
        print("AWS credential acquisition failed", file=sys.stderr)
        sys.exit(1)
