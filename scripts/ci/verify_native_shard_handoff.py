#!/usr/bin/env python3
"""Inspect eight native CI Gate archives offline. Success grants no CI routing authority.

metadata.json contains run, landing, jobs and artifacts from authenticated GitHub
REST reads for the expected repository (all pages, jobs for the named attempt).
archives/<artifact-id>.zip holds the original download bytes. The caller supplies
the expected landing and run identities independently of the downloaded files.
"""
import argparse
from datetime import datetime
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys
from zipfile import BadZipFile, ZipFile

import yaml
import run_gate_shard as shard


REPOSITORY = "EffortlessMetrics/perl-lsp-swarm"
REPOSITORY_ID = 1244101844
WORKFLOW = ".github/workflows/ci.yml"
WORKFLOW_ID = 279993894
SHARDS = {"meta", "foundation", "parser_stack", "analysis", "lsp", "support", "corpus", "policy"}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def matches(record, **expected):
    for key, value in expected.items():
        actual = record.get(key)
        require(type(actual) is type(value) and actual == value, f"unexpected {key}: {actual!r}")


def unique(records, expected, label):
    selected = {}
    for row in records:
        name = row["name"]
        require(name in expected and name not in selected, f"unexpected or duplicate {label}: {name}")
        selected[name] = row
    require(selected.keys() == expected, f"incomplete {label} roster")
    return selected


def archive_json(archive, member):
    def unique_keys(pairs):
        record = {}
        for key, value in pairs:
            if key in record:
                raise ValueError(f"{member}: duplicate JSON key {key!r}")
            record[key] = value
        return record

    return json.loads(archive.read(member), object_pairs_hook=unique_keys)


def verify_archive(path, artifact, run, lane, commands, contract):
    subject = run["head_sha"]
    with path.open("rb") as source:
        digest = hashlib.file_digest(source, "sha256").hexdigest()
        matches(artifact, digest="sha256:" + digest, size_in_bytes=path.stat().st_size)
        source.seek(0)
        with ZipFile(source) as archive:
            members = archive.namelist()
            require(len(members) == len(set(members)), "duplicate archive member")
            summary_path = f"shard-summaries/{lane}.json"
            evidence = {m for m in members if m.startswith(("shards/", "shard-summaries/")) and not m.endswith("/")}
            require(evidence == {summary_path, *(f"shards/{g}.json" for g in commands)}, "incomplete or extra receipt members")
            summary = archive_json(archive, summary_path)
            matches(summary, schema_version=shard.SCHEMA_VERSION, subject_sha=subject, selected_gates=list(commands))
            matches(summary["summary"], total=len(commands), success=len(commands), non_success=0,
                    non_success_gates=[], overall_status="passed")
            rows = summary["gates"]
            require([row["gate_name"] for row in rows] == list(commands), "wrong summary selection")
            for row in rows:
                gate = row["gate_name"]
                matches(row, result="success", receipt_status="pass", exit_code=0, blocked_by=[])
                receipt_path = Path(row["receipt_path"])
                require(receipt_path.is_absolute() and receipt_path.parts[-4:] == ("target", "receipts", "shards", f"{gate}.json"),
                        "unexpected summary receipt path")
                work = receipt_path.parents[3]
                expected = [str(work / "target/debug/xtask"), "gates", "--gate", gate, "--gate-policy",
                            str(work / ".ci/gate-policy.yaml"), "--receipt", "--receipt-path", str(receipt_path)]
                matches(row, command=expected)
                receipt = archive_json(archive, f"shards/{gate}.json")
                status = shard._validate_receipt(receipt, contract=contract, gate=gate, subject_sha=subject)
                require(status == "pass", f"{gate} did not pass")
                matches(receipt["summary"], overall_status="pass")
                result = receipt["gates"][0]
                matches(result, command=commands[gate])
                if result.get("exit_code") is None:
                    matches(result, output_summary="Executed internally via xtask task dispatch")
                    require(gate in {"publish_closure", "publish_manifest_check", "layer_check",
                                     "published_crate_count_pr_fast", "version_sync"}, "missing process exit")
                else:
                    matches(result, exit_code=0)
                matches(receipt["metadata"], git_branch=run["head_branch"])
                matches(receipt["metadata"]["environment"], type="ci", ci_provider="github-actions",
                        ci_run_id=str(run["id"]), ci_run_attempt=run["run_attempt"],
                        ci_run_url=f"https://github.com/{REPOSITORY}/actions/runs/{run['id']}")


def verify(args, metadata=None):
    root = args.checkout.resolve()
    def git(*command):
        return subprocess.check_output(["git", "-C", root, *command], text=True).strip()

    subject = args.subject
    require(re.fullmatch("[0-9a-f]{40}", subject) and git("rev-parse", "HEAD") == subject, "wrong checkout")
    require(not git("diff", "HEAD", "--", WORKFLOW, ".ci/gate-policy.yaml", ".ci/receipt.schema.json"),
            "modified policy inputs")
    require(args.run_id > 0 and args.attempt > 0, "invalid expected run or attempt")
    if metadata is None:
        metadata = json.loads(args.metadata.read_text())
    run = metadata["run"]
    matches(run, id=args.run_id, run_attempt=args.attempt, workflow_id=WORKFLOW_ID, path=WORKFLOW,
            event="merge_group", head_sha=subject, status="completed", conclusion="success")
    for key in ("repository", "head_repository"):
        matches(run[key], id=REPOSITORY_ID, full_name=REPOSITORY)
    before = git("rev-parse", "HEAD^")
    matches(metadata["landing"], activity_type="merge_queue_merge", ref="refs/heads/main", before=before, after=subject)
    require(re.fullmatch(r"gh-readonly-queue/main/pr-[1-9][0-9]*-" + before, run["head_branch"]), "wrong queue branch")
    require(datetime.fromisoformat(run["updated_at"]) <= datetime.fromisoformat(metadata["landing"]["timestamp"]),
            "native attempt completed after landing")
    workflow = yaml.safe_load((root / WORKFLOW).read_text())
    matrix = unique(workflow["jobs"]["merge-gate-shards"]["strategy"]["matrix"]["include"], SHARDS, "matrix")
    job_names = {f"CI Gate shard ({lane})" for lane in matrix}
    jobs = unique((j for j in metadata["jobs"] if j["name"].startswith("CI Gate shard (")), job_names, "job")
    artifacts = unique((a for a in metadata["artifacts"] if a["name"].startswith("gate-receipt-")),
                       {f"gate-receipt-{lane}-{subject}" for lane in matrix}, "artifact")
    for records in (jobs, artifacts):
        ids = [r["id"] for r in records.values()]
        require(all(type(i) is int and i > 0 for i in ids) and len(set(ids)) == len(ids), "invalid or duplicate IDs")
    seen_gates = set()
    contract = shard.load_receipt_contract(root / ".ci/receipt.schema.json")
    for lane, selection in matrix.items():
        job = jobs[f"CI Gate shard ({lane})"]
        matches(job, run_id=args.run_id, run_attempt=args.attempt, head_sha=subject, head_branch=run["head_branch"],
                status="completed", conclusion="success")
        artifact = artifacts[f"gate-receipt-{lane}-{subject}"]
        matches(artifact, expired=False)
        matches(artifact["workflow_run"], id=args.run_id, head_sha=subject, head_branch=run["head_branch"],
                repository_id=REPOSITORY_ID, head_repository_id=REPOSITORY_ID)
        gates = selection["gates"].split()
        require(gates and len(set(gates)) == len(gates) and not seen_gates.intersection(gates), "duplicate or empty selection")
        seen_gates.update(gates)
        commands = shard.load_gate_commands(root / ".ci/gate-policy.yaml", gates)
        verify_archive(args.archives / f"{artifact['id']}.zip", artifact, run, lane, commands, contract)
    return len(seen_gates)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("metadata", "archives", "checkout"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--subject", required=True)
    parser.add_argument("--run-id", type=int, required=True)
    parser.add_argument("--attempt", type=int, required=True)
    try:
        count = verify(parser.parse_args())
    except (ValueError, KeyError, TypeError, AttributeError, OSError, BadZipFile, subprocess.CalledProcessError, yaml.YAMLError) as exc:
        print(f"Unverified shard evidence: {exc}", file=sys.stderr)
        return 1
    print(f"Verified native evidence for 8 shards and {count} gates. Inspection only.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
