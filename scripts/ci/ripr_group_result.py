"""Verify same-attempt evidence from the GitHub-hosted merge group RIPR lane."""

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def unique(pairs):
    fields = dict(pairs)
    require(len(fields) == len(pairs), "duplicate evidence field")
    return fields


def load(value):
    return json.loads(value, object_pairs_hook=unique)


def decimal(value):
    return isinstance(value, str) and bool(re.fullmatch(r"[1-9][0-9]*", value))


def subject(env):
    event = load(Path(env["GITHUB_EVENT_PATH"]).read_bytes())
    g = event["merge_group"]
    head, base, ref = g["head_sha"], g["base_sha"], g["head_ref"]
    require(env["GITHUB_EVENT_NAME"] == "merge_group" and event["action"] == "checks_requested" and
            env["GITHUB_REPOSITORY"] == "EffortlessMetrics/perl-lsp-swarm" and
            env["GITHUB_REPOSITORY_ID"] == "1244101844" and g["base_ref"] == "refs/heads/main" and
            ref.startswith("refs/heads/gh-readonly-queue/main/") and ref == env["GITHUB_REF"] and
            env["GITHUB_WORKFLOW_REF"] == f"{env['GITHUB_REPOSITORY']}/.github/workflows/ci-group.yml@{ref}" and
            env["GITHUB_WORKFLOW_SHA"] == env["GITHUB_SHA"] == head and
            all(re.fullmatch("[0-9a-f]{40}", x) and x != "0" * 40 for x in (base, head)) and head != base and
            head == subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip(), "wrong group or caller")
    run, attempt = env["GITHUB_RUN_ID"], env["GITHUB_RUN_ATTEMPT"]
    require(decimal(run) and decimal(attempt), "invalid run or attempt")
    return ":".join([base, head, run, attempt])


def output(key, value):
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as out:
        print(f"{key}={value}", file=out)


def write_record(key, fields):
    output(key, json.dumps(fields, separators=(",", ":")))


def router(needs, status):
    require(set(needs) == {"route-ripr", "ripr-selfhosted", "ripr-github", "ripr-fallback"}, "wrong RIPR roster")
    route = needs["route-ripr"]
    require(route["result"] == "success" and route["outputs"]["target"] == "github" and
            route["outputs"]["reason"] == "native_group_github_hosted", "wrong native runner selection")
    for job in ("ripr-selfhosted", "ripr-fallback"):
        require(needs[job]["result"] == "skipped" and not needs[job]["outputs"].get("group_receipt"),
                "unexpected second RIPR lane")
    hosted = needs["ripr-github"]
    require(hosted["result"] == status, "hosted RIPR lane did not reach the expected result")
    return hosted


def quality_record(raw, expected, role):
    record = load(raw)
    require(set(record) == {"subject", "pass", "quality_sha256", "artifact_id"} and
            record["subject"] == expected and record["pass"] == role and decimal(record["artifact_id"]) and
            re.fullmatch("[0-9a-f]{64}", record["quality_sha256"]), "wrong hosted evidence or attempt")
    return record


def recovery_record(raw, expected):
    record = load(raw)
    require(set(record) == {"subject", "classification_id", "lane_job_id"} and record["subject"] == expected and
            decimal(record["classification_id"]) and decimal(record["lane_job_id"]), "wrong eviction receipt")
    return record


def successful(call, expected, role):
    outputs = call["outputs"]
    require(call["result"] == outputs["terminal"] == "success" and outputs["seed"] == "skipped" and
            not outputs.get("recovery") and not outputs.get("recovery_subject"), "incomplete terminal result")
    return quality_record(outputs["receipt"], expected, role)


def verify(calls, expected):
    require(set(calls) == {"ripr-proof", "ripr-recovery"}, "incomplete native call roster")
    first, retry = calls["ripr-proof"], calls["ripr-recovery"]
    if first["result"] == "success":
        successful(first, expected, "primary")
        require(retry["result"] == "skipped" and not any(retry["outputs"].values()), "duplicate hosted execution")
        return
    outputs = first["outputs"]
    require(expected.endswith(":1") and first["result"] == outputs["terminal"] == "failure" and
            outputs["seed"] == "skipped" and not outputs.get("receipt") and outputs["recovery_subject"] == expected,
            "primary did not authorize a recovery")
    eviction = recovery_record(outputs["recovery"], expected)
    quality = successful(retry, expected, "recovery")
    require(quality["artifact_id"] != eviction["classification_id"], "reused eviction artifact")


def run(command, env):
    expected = subject(env)
    if command == "verify":
        verify(load(env["RIPR_NEEDS"]), expected)
        output("subject", expected)
        return
    if command == "infra":
        require(env["GITHUB_RUN_ATTEMPT"] == "1" and decimal(env["ARTIFACT_ID"]), "missing classification upload")
        require(not router(load(env["ANALYSIS_NEEDS"]), "failure")["outputs"].get("group_receipt"),
                "failed RIPR lane emitted a quality receipt")
        rows = unique([line.split("=", 1) for line in Path("ripr-gate-classification.env").read_text().splitlines()])
        require(rows["classification"] == "infra-no-proof" and rows["head_sha"] == env["GITHUB_SHA"] and
                rows["router_target"] == "github" and rows["lane_name"] == "RIPR proof / ripr+ on GitHub Hosted" and
                rows["run_id"] == env["GITHUB_RUN_ID"] and rows["run_attempt"] == "1" and
                decimal(rows["lane_job_id"]) and rows["evidence"] in {"lane-log", "api-evidence"},
                "infra classification lacks exact first-pass hosted lane evidence")
        write_record("recovery", {"subject": expected, "classification_id": env["ARTIFACT_ID"],
                                  "lane_job_id": rows["lane_job_id"]})
        output("subject", expected)
        return
    role = env["PROOF_PASS"]
    require(role in {"primary", "recovery"}, "invalid RIPR pass")
    if command == "lane":
        require(env["QUALITY_OUTCOME"] == env["UPLOAD_OUTCOME"] == "success" and decimal(env["ARTIFACT_ID"]),
                "quality step or published evidence missing")
        subprocess.run(["git", "merge-base", "--is-ancestor", expected.split(":")[0], env["GITHUB_SHA"]], check=True)
        data = Path("target/receipts/quality/quality-gate-ripr.json").read_bytes()
        require(data.strip(), "empty quality evidence")
        write_record("receipt", {"subject": expected, "pass": role, "quality_sha256": hashlib.sha256(data).hexdigest(),
                                 "artifact_id": env["ARTIFACT_ID"]})
    elif command == "emit":
        require(env["DECISION"] == "success", "native RIPR decision did not pass")
        lane = router(load(env["ANALYSIS_NEEDS"]), "success")
        write_record("receipt", quality_record(lane["outputs"]["group_receipt"], expected, role))
    else:
        raise ValueError("expected lane, emit, infra or verify")


if __name__ == "__main__":
    try:
        run(sys.argv[1], os.environ)
    except (KeyError, ValueError, TypeError, OSError, IndexError, subprocess.SubprocessError) as error:
        sys.exit(f"RIPR group result refused: {error}")
