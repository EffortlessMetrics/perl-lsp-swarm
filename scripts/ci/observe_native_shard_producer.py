#!/usr/bin/env python3
"""Observe a protected push and its native shard evidence using read-only GitHub calls.

No workflow invokes this command. An observation never authorizes eliding jobs.
Run trusted code from a reviewed checkout, separately from --checkout (landed SHA).
"""
import argparse
from datetime import datetime
import json
from pathlib import Path
import re
import subprocess
import sys
from zipfile import BadZipFile

import yaml
import verify_native_shard_handoff as handoff


def api(path, *, raw=False):
    data = subprocess.check_output(
        ["gh", "api", "--hostname", "github.com", "--method", "GET",
         f"repos/{handoff.REPOSITORY}/{path}"], timeout=60
    )
    return data.decode() if raw else json.loads(data)


def records(fetch, route, key):
    """Stop on absent pages, changed counts, or unreasonably large runs."""
    result = []
    count = None
    for page in range(1, 11):
        response = fetch(f"{route}?per_page=100&page={page}")
        if count is None:
            count = response["total_count"]
        handoff.matches(response, total_count=count)
        rows = response[key]
        handoff.require(isinstance(rows, list) and len(rows) <= 100, "invalid page")
        result.extend(rows)
        if len(result) == count:
            return result
        handoff.require(len(rows) == 100 and len(result) < count, "incomplete page")
    raise ValueError("provider pagination limit")


def landing_activity(fetch, subject):
    for page in range(1, 11):
        rows = fetch("activity?ref=refs%2Fheads%2Fmain&activity_type=merge_queue_merge"
                     f"&per_page=100&page={page}")
        found = [r for r in rows if r["after"] == subject]
        if found:
            handoff.require(len(found) == 1, "ambiguous queue activity")
            return found[0]
        if len(rows) < 100:
            break
    raise ValueError("missing exact queue activity")


def upload_proof(job, artifact, run, log):
    steps = [s for s in job["steps"] if s["name"] == "Upload gate receipt"]
    handoff.require(len(steps) == 1, "missing or ambiguous receipt upload")
    step = steps[0]
    handoff.matches(step, status="completed", conclusion="success")
    start = datetime.fromisoformat(step["started_at"])
    end = datetime.fromisoformat(step["completed_at"])
    created = datetime.fromisoformat(artifact["created_at"])
    updated = datetime.fromisoformat(artifact["updated_at"])
    handoff.require(start <= created <= updated <= end, "artifact outside producer step")
    # REST step boundaries have whole-second precision; action logs include fractions.
    lines = []
    for line in log.splitlines():
        stamp, _, message = line.partition(" ")
        if re.fullmatch(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?Z", stamp):
            instant = datetime.fromisoformat(stamp).replace(microsecond=0)
            if start <= instant <= end:
                lines.append(message)
    name, size, artifact_id = artifact["name"], artifact["size_in_bytes"], artifact["id"]
    expected = [
        f"Uploading artifact: {name}.zip",
        "SHA256 digest of uploaded artifact is " + artifact["digest"].removeprefix("sha256:"),
        f"Artifact {name} has been successfully uploaded! Final size is {size} bytes. Artifact ID is {artifact_id}",
        f"Artifact download URL: https://github.com/{handoff.REPOSITORY}/actions/runs/{run['id']}/artifacts/{artifact_id}",
    ]
    handoff.require(all(lines.count(line) == 1 for line in expected), "incomplete or ambiguous upload log")
    positions = [lines.index(line) for line in expected]
    handoff.require(positions == sorted(positions), "out-of-order upload log")


def collect(args, fetch=api):
    handoff.require(args.run_id > 0 and args.attempt > 0 and args.push_run_id > 0
                    and args.run_id != args.push_run_id, "invalid expected run identities")
    route = f"actions/runs/{args.run_id}"
    run = fetch(route)
    handoff.matches(run, event="merge_group", id=args.run_id, run_attempt=args.attempt,
                    head_sha=args.subject, workflow_id=handoff.WORKFLOW_ID, path=handoff.WORKFLOW,
                    status="completed", conclusion="success")
    push = fetch(f"actions/runs/{args.push_run_id}")
    handoff.matches(push, event="push", id=args.push_run_id, head_branch="main", head_sha=args.subject,
                    workflow_id=handoff.WORKFLOW_ID, path=handoff.WORKFLOW)
    for record in (run, push):
        for key in ("repository", "head_repository"):
            handoff.matches(record[key], id=handoff.REPOSITORY_ID, full_name=handoff.REPOSITORY)
    landing = landing_activity(fetch, args.subject)
    handoff.matches(landing, ref="refs/heads/main", activity_type="merge_queue_merge", after=args.subject)
    handoff.require(datetime.fromisoformat(run["updated_at"]) <= datetime.fromisoformat(landing["timestamp"])
                    <= datetime.fromisoformat(push["created_at"]), "landing time mismatch")
    jobs = records(fetch, f"{route}/attempts/{args.attempt}/jobs", "jobs")
    artifacts = records(fetch, f"{route}/artifacts", "artifacts")
    native_jobs = handoff.unique((j for j in jobs if j["name"].startswith("CI Gate shard (")),
                                 {f"CI Gate shard ({lane})" for lane in handoff.SHARDS}, "job")
    bundles = handoff.unique((a for a in artifacts if a["name"].startswith("gate-receipt-")),
                             {f"gate-receipt-{s}-{args.subject}" for s in handoff.SHARDS}, "artifact")
    for lane in sorted(handoff.SHARDS):
        job = native_jobs[f"CI Gate shard ({lane})"]
        artifact = bundles[f"gate-receipt-{lane}-{args.subject}"]
        handoff.matches(job, run_id=args.run_id, run_attempt=args.attempt, status="completed", conclusion="success",
                        head_sha=args.subject, head_branch=run["head_branch"])
        job_id = job["id"]
        handoff.require(type(job_id) is int and job_id > 0, "invalid job id")
        check = fetch(f"check-runs/{job_id}")
        handoff.matches(check, id=job_id, name=job["name"], head_sha=args.subject, conclusion="success",
                        status="completed", details_url=f"https://github.com/{handoff.REPOSITORY}/actions/runs/{args.run_id}/job/{job_id}")
        handoff.matches(check["app"], id=15368, slug="github-actions")
        handoff.matches(check["check_suite"], id=run["check_suite_id"])
        upload_proof(job, artifact, run, fetch(f"actions/jobs/{job_id}/logs", raw=True))
    handoff.matches(fetch(route), id=args.run_id, run_attempt=args.attempt, status="completed",
                    conclusion="success", head_sha=args.subject, updated_at=run["updated_at"])
    return dict(run=run, landing=landing, jobs=jobs, artifacts=artifacts)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("run-id", "attempt", "push-run-id"):
        parser.add_argument("--" + name, required=True, type=int)
    parser.add_argument("--subject", required=True)
    parser.add_argument("--archives", required=True, type=Path)
    parser.add_argument("--checkout", required=True, type=Path)
    args = parser.parse_args()
    try:
        metadata = collect(args)
        count = handoff.verify(args, metadata)
    except (ValueError, KeyError, TypeError, AttributeError, OSError, BadZipFile,
            subprocess.SubprocessError, yaml.YAMLError) as exc:
        print(json.dumps({"observation": "incomplete", "reason": str(exc), "skip_authorized": False}))
        return 1
    print(json.dumps({"observation": "verified", "subject": args.subject, "run_id": args.run_id,
                      "attempt": args.attempt, "push_run_id": args.push_run_id,
                      "shards": len(handoff.SHARDS), "gates": count, "skip_authorized": False}))
    return 0


if __name__ == "__main__":
    sys.exit(main())
