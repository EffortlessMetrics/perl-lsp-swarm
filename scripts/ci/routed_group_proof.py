"""Bind the two routed native jobs to their own workflow, checkout, run and attempt."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys

LANES = {
    "rust-small": ("em-ci-routed-rust", "route-rust-small", "rust-small-github",
                   ("rust-small-cx53", "rust-small-cx43", "rust-small-fallback")),
    "ripr": ("ripr", "route-ripr", "ripr-github", ("ripr-selfhosted", "ripr-fallback")),
}


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def positive(value):
    return isinstance(value, str) and re.fullmatch(r"[1-9][0-9]*", value)


def subject(lane, env):
    event = json.loads(Path(env["GITHUB_EVENT_PATH"]).read_bytes())
    g = event["merge_group"]
    base, head, ref = g["base_sha"], g["head_sha"], g["head_ref"]
    repository = "EffortlessMetrics/perl-lsp-swarm"
    workflow = "ci" if lane == "ci" else LANES[lane][0]
    require(env["GITHUB_EVENT_NAME"] == "merge_group" and event["action"] == "checks_requested",
            "not a native checks_requested event")
    require(env["GITHUB_REPOSITORY"] == event["repository"]["full_name"] == repository
            and env["GITHUB_REPOSITORY_ID"] == str(event["repository"]["id"]) == "1244101844",
            "wrong product repository")
    prefix = "refs/heads/gh-readonly-queue/main/"
    require(g["base_ref"] == "refs/heads/main" and ref.startswith(prefix) and len(ref) > len(prefix)
            and env["GITHUB_REF"] == ref, "wrong native base or queue ref")
    require(all(isinstance(s, str) and re.fullmatch(r"[0-9a-f]{40}", s) and s != "0" * 40
                for s in (base, head)) and base != head, "invalid base or group object")
    require(env["GITHUB_SHA"] == env["GITHUB_WORKFLOW_SHA"] == head
            and env["GITHUB_WORKFLOW_REF"] == f"{repository}/.github/workflows/{workflow}.yml@{ref}",
            "workflow source differs from native group")
    require(positive(env["GITHUB_RUN_ID"]) and positive(env["GITHUB_RUN_ATTEMPT"]),
            "missing run or attempt")
    current = subprocess.check_output(["git", "rev-parse", "--verify", "HEAD^{commit}"], text=True).strip()
    require(head == current, "checkout differs from the native group")
    return ":".join((base, head, env["GITHUB_RUN_ID"], env["GITHUB_RUN_ATTEMPT"]))


def record(lane, expected, env):
    require(env["PRODUCT_RESULT"] == "success", "product command did not succeed")
    base, head, _, _ = expected.split(":")
    subprocess.run(["git", "merge-base", "--is-ancestor", base, head], check=True)
    if lane == "rust-small":
        data = Path("target/receipts/rust-small-proof.json").read_bytes()
        rust = json.loads(data)
        require(rust["schema_version"] == "rust_small_proof.v1" and rust["result"] == "success"
                and rust["subject"]["git_sha"] == head and rust["subject"]["worktree_dirty"] is False,
                "Rust Small receipt is missing a current, clean, successful proof")
        return {"subject": expected, "proof_sha256": hashlib.sha256(data).hexdigest()}
    require(env["UPLOAD_RESULT"] == "success" and positive(env["ARTIFACT_ID"])
            and env["FRESH"] == "true", "missing fresh RIPR artifact")
    data = Path("target/receipts/quality/quality-gate-ripr.json").read_bytes()
    q = json.loads(data)
    require(q["schema_version"] == 1 and q["kind"] == "quality_gate" and q["mode"] == "enforce-new-ripr" and q["decision"] == "pass"
            and q["head"] == q["ripr_pr"]["receipt_head_sha"] == head and q["ripr_pr"]["base_sha"] == base,
            "RIPR quality receipt does not prove this base-to-group comparison")
    return {"subject": expected, "artifact_id": env["ARTIFACT_ID"], "quality_sha256": hashlib.sha256(data).hexdigest()}


def verify(lane, expected, env):
    _, router, hosted, others = LANES[lane]
    jobs = json.loads(env["NATIVE_NEEDS"])
    require(env["TERMINAL_RESULT"] == "success" and set(jobs) == {router, hosted, *others},
            "incomplete terminal decision or native job roster")
    route = jobs[router]
    require(route["result"] == "success" and route["outputs"]["target"] == "github"
            and route["outputs"]["reason"] == "native_group_github_hosted" and route["outputs"]["fallback_allowed"] == "true"
            and (lane != "rust-small" or route["outputs"]["error"] == "false")
            and all(jobs[name]["result"] == "skipped" for name in others),
            "native decision did not exclusively select GitHub-hosted work")
    worker = jobs[hosted]
    require(worker["result"] == "success", "selected worker did not succeed")
    r = json.loads(worker["outputs"]["group_receipt"])
    require(r["subject"] == expected, "worker result belongs to another group or attempt")
    if lane == "ripr":
        require(set(r) == {"subject", "artifact_id", "quality_sha256"} and positive(r["artifact_id"])
                and re.fullmatch(r"[a-f0-9]{64}", r["quality_sha256"]), "invalid RIPR artifact proof")
    else:
        require(set(r) == {"subject", "proof_sha256"} and re.fullmatch(r"[a-f0-9]{64}", r["proof_sha256"]),
                "invalid Rust Small result")


def main(mode, lane):
    expected = subject(lane, os.environ)
    if mode == "check" and lane == "ci":
        require(os.environ["GUARD_RESULT"] == os.environ["PREFLIGHT_RESULT"] == "success"
                and os.environ["RUN_CI"] == os.environ["IS_LATEST"] == "true",
                "CI guard or preflight did not qualify this run")
        require(os.environ["GUARD_SUBJECT"] == os.environ["PREFLIGHT_SUBJECT"] == expected,
                "CI prerequisite belongs to another group or attempt")
        print("Verified native CI checkout", expected)
        return
    if mode == "record":
        key = "receipt"
        value = json.dumps(record(lane, expected, os.environ), separators=(",", ":"))
    elif mode == "verify":
        verify(lane, expected, os.environ)
        key, value = "subject", expected
    elif mode == "check":
        subprocess.run(["git", "merge-base", "--is-ancestor", *expected.split(":")[:2]], check=True)
        print("Verified native checkout", expected)
        return
    else:
        raise ValueError("unknown native proof step")
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
        print(f"{key}={value}", file=output)


if __name__ == "__main__":
    main(*sys.argv[1:])
