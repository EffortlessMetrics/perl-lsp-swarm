#!/usr/bin/env python3
"""Read-only #16126 freshness report. Invoke from the GitHub repository."""

from datetime import datetime, timedelta, timezone
import json
import re
import subprocess
import sys


def collection(endpoint: str, key: str) -> list[dict]:
    pages = json.loads(subprocess.check_output(
        ["gh", "api", "--paginate", "--slurp", f"repos/{{owner}}/{{repo}}/{endpoint}"],
        timeout=60,
    ))
    rows = [item for page in pages for item in page[key]]
    if not pages or any(page["total_count"] != len(rows) for page in pages):
        raise ValueError(f"incomplete {key} response")
    return rows


def report(runs, artifacts, now):
    """Only a successful attempt with a unique, retained receipt can count."""
    requested = completed = clean = None
    for run in sorted(runs, key=lambda r: (r["created_at"], r["id"]), reverse=True):
        sha = run["head_sha"]
        if (run["event"] not in ("schedule", "workflow_dispatch")
                or run["head_branch"] not in ("main", "master")
                or run["display_title"] != f"RIPR campaign {sha}"):
            continue
        if not re.fullmatch("[0-9a-f]{40}", sha):
            raise ValueError("invalid campaign subject")
        identity = {"sha": sha, "run": run["id"], "attempt": run["run_attempt"],
                    "created": run["created_at"], "url": run["html_url"],
                    "result": run["conclusion"] or run["status"]}
        if requested is None:
            requested = identity
        if run["status"] != "completed" or run["conclusion"] != "success":
            continue
        prefix = f"ripr-campaign-{run['run_attempt']}-{sha}-"
        evidence = [a for a in artifacts(run["id"]) if a["name"].startswith(prefix)]
        identity["result"] = "missing_or_ambiguous"
        if len(evidence) != 1 or evidence[0]["expired"] is not False:
            continue
        name = evidence[0]["name"].removeprefix(prefix)
        if name not in ("clean", "findings"):
            continue
        identity["result"] = name
        if completed is None:
            completed = identity
        if name == "clean":
            clean = identity
            break
    stale = completed is None or now - datetime.fromisoformat(completed["created"]) > timedelta(days=8)
    fresh = requested is not None and requested == completed and not stale
    return {"newest_requested": requested, "newest_completed": completed, "newest_clean": clean,
            "stale": stale, "status": completed["result"] if fresh else "NOT_PROVEN"}


def main() -> int:
    now = datetime.now(timezone.utc)
    start = (now - timedelta(days=30)).strftime("%Y-%m-%d")
    try:
        runs = collection(f"actions/workflows/ripr.yml/runs?per_page=100&created=%3E%3D{start}",
                          "workflow_runs")
        result = report(runs, lambda run: collection(
            f"actions/runs/{run}/artifacts?per_page=100", "artifacts"), now)
    except (KeyError, TypeError, ValueError, OSError, subprocess.SubprocessError) as error:
        print(f"RIPR campaign NOT_PROVEN ({error})", file=sys.stderr)
        return 2
    print(json.dumps(result, indent=2))
    return {"clean": 0, "findings": 1, "NOT_PROVEN": 2}[result["status"]]


if __name__ == "__main__":
    sys.exit(main())
