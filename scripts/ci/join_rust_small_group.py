"""Offline continuation of the native group Gate summary with the original Rust Small owner.

Use only with native response records acquired outside the candidate by a trusted
reader and an independently selected producer run/attempt. No Actions workflow
or candidate file is an authenticated input channel for this command.
"""
import argparse
import json
import os
from pathlib import Path
import sys
from .rust_small_group_leaf import native_leaf


def join(capture, event, env, run_id, attempt):
    group = event["merge_group"]
    ref = env["GITHUB_REF"]
    if not (env["GITHUB_EVENT_NAME"] == "merge_group" and event["action"] == "checks_requested"
            and env["GITHUB_REPOSITORY"] == "EffortlessMetrics/perl-lsp-swarm"
            and env["GITHUB_REPOSITORY_ID"] == "1244101844"
            and group["base_ref"] == "refs/heads/main" and group["head_ref"] == ref
            and ref.startswith("refs/heads/") and group["head_sha"] == env["GITHUB_SHA"]):
        raise ValueError("wrong native group event")
    return native_leaf(capture, base=group["base_sha"], head=group["head_sha"],
                       ref=ref.removeprefix("refs/heads/"), run_id=run_id, attempt=attempt)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--owner-run", type=int, required=True)
    parser.add_argument("--owner-attempt", type=int, required=True)
    args = parser.parse_args()
    try:
        # The actual CI Group shell calls this continuation after its own
        # editor, title and aggregate evaluation. This program never mints a
        # native needs row or equates consumer and producer run IDs.
        # This is an input stream from the independent observer. There is no URL
        # client, checkout-relative receipt path, polling interval, or token here.
        result = join(json.load(sys.stdin),
                      json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes()),
                      os.environ, args.owner_run, args.owner_attempt)
        print("Rust Small native group decision:", json.dumps(result["outputs"], sort_keys=True))
    except (ValueError, KeyError, TypeError, OSError) as error:
        print("Rust Small group proof refused:", error, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
