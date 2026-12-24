#!/usr/bin/env python3
"""Check and explicitly enqueue one reviewed PR through GitHub's native queue.

Use a trusted checkout with Python 3.11+, Git, gh, Bash and jq. Run focused
proof and substantive review before selecting the exact 40-character head.

  python scripts/ci/queue_request.py 123 --expected-head <H>
  python scripts/ci/queue_request.py 123 --expected-head <H> --enqueue

The default is a dry run. --enqueue authorizes automatic protected landing
after group qualification. It attempts one mutation and reads back the native
entry even on a lost response. If the readback fails, inspect the PR timeline
and rerun WITHOUT --enqueue before deciding whether another request is safe.
An existing entry is observed only. A queue entry never proves qualification.
PRE_MERGE_ADVISORY_EVIDENCE retains the pre-merge guard's head-bound format.
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("queue_subject", ROOT / "scripts/ci/queue_subject.py")
subject = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(subject)
REPO, REPO_ID = subject.REPO, subject.REPO_ID
require = subject.require
RESULT = "Perl LSP CI Result"
WORKFLOW = ".github/workflows/native-queue.yml"
APP = 15368
STATE = """
query($n: Int!) {
  repository(owner: "EffortlessMetrics", name: "perl-lsp-swarm") {
    databaseId nameWithOwner viewerPermission
    pullRequest(number: $n) {
      id number state isDraft headRefName headRefOid baseRefName headRepository { databaseId }
      reviewRequests(first: 1) { totalCount }
      reviewDecision mergeable mergeStateStatus autoMergeRequest { enabledAt }
      isInMergeQueue isMergeQueueEnabled
      mergeQueueEntry {
        id position state baseCommit { oid } headCommit { oid }
        pullRequest { number headRefOid }
      }
    }
  }
}
"""
ENQUEUE = """
mutation($pr: ID!, $head: GitObjectID!) {
  enqueuePullRequest(input: {pullRequestId: $pr, expectedHeadOid: $head}) {
    mergeQueueEntry { id }
  }
}
"""


def run(args, operation, *, payload=None, accepted=(0,)):
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(GH_HOST="github.com", GH_REPO=REPO, GITHUB_REPOSITORY=REPO, GIT_NO_REPLACE_OBJECTS="1")
    env.pop("REVIEW_THREADS_PAGE_SIZE", None)
    try:
        result = subprocess.run(
            args,
            cwd=ROOT,
            capture_output=True,
            encoding="utf-8",
            timeout=120,
            env=env,
            input=json.dumps(payload) if payload is not None else None,
        )
    except (OSError, subprocess.SubprocessError) as error:
        raise subject.Unavailable(f"{operation} failed ({type(error).__name__})") from error
    if result.returncode not in accepted or (args[:3] == ["gh", "pr", "checks"] and result.stderr.strip()):
        raise subject.Unavailable(f"{operation} failed (exit {result.returncode})")
    return result.stdout


def api(path, *args):
    return json.loads(
        run(["gh", "api", "--hostname", "github.com", f"repos/{REPO}/{path}", *args], "GitHub " + path)
    )


def graphql(query, *args):
    doc = json.loads(
        run(
            ["gh", "api", "--hostname", "github.com", "graphql", "-f", "query=" + query, *args],
            "native queue request" if query == ENQUEUE else "native PR read",
        )
    )
    if not isinstance(doc, dict) or doc.get("errors"):
        raise subject.Unavailable("GitHub returned GraphQL errors")
    return doc["data"]


def read_pr(n, head):
    repo = graphql(STATE, "-F", f"n={n}")["repository"]
    require(
        repo["databaseId"] == REPO_ID
        and repo["nameWithOwner"] == REPO
        and repo["viewerPermission"] in {"WRITE", "MAINTAIN", "ADMIN"},
        "wrong repository or insufficient operator permission",
    )
    pr = repo["pullRequest"]
    require(
        pr
        and subject.number(pr["number"]) == n
        and isinstance(pr["id"], str)
        and pr["id"]
        and pr["state"] == "OPEN"
        and isinstance(pr["headRefName"], str)
        and pr["headRefName"]
        and pr["headRefOid"] == head
        and pr["baseRefName"] == "main"
        and pr["isMergeQueueEnabled"] is True,
        "PR is missing, closed, moved or outside the main queue",
    )
    require(
        pr["isInMergeQueue"] is (pr["mergeQueueEntry"] is not None), "native queue membership is inconsistent"
    )
    return pr


def entry(pr):
    row = pr["mergeQueueEntry"]
    if row is None:
        return None
    require(
        row["pullRequest"] == {"number": pr["number"], "headRefOid": pr["headRefOid"]}
        and isinstance(row["id"], str)
        and row["id"]
        and type(row["position"]) is int
        and row["position"] > 0
        and row["state"] in {"QUEUED", "AWAITING_CHECKS", "MERGEABLE", "LOCKED"},
        "active native queue entry is incomplete or mismatched",
    )
    base, group = row["baseCommit"], row["headCommit"]
    if base is None and group is None:
        require(row["state"] == "QUEUED", "assigned group identity is missing")
    else:
        base, group = subject.oid(base["oid"]), subject.oid(group["oid"])
        require(base != group, "empty assigned group")
    return {"id": row["id"], "position": row["position"], "state": row["state"], "base": base, "group": group}


def eligible(pr):
    require(
        pr["isDraft"] is False
        and pr["autoMergeRequest"] is None
        and pr["mergeable"] == "MERGEABLE"
        and pr["mergeStateStatus"] in {"CLEAN", "BEHIND", "UNSTABLE"}
        and pr["reviewDecision"] in {None, "APPROVED"}
        and pr["reviewRequests"]["totalCount"] == 0,
        "PR is draft, auto-merge pending, blocked, conflicted, unreviewed or indeterminate",
    )
    member = subject.current_member(pr["number"], pr["headRefOid"], pr["headRepository"]["databaseId"])
    require(
        not member["draft"] and member["title_kind"] != "placeholder",
        "mark ready and replace any placeholder before enqueue",
    )
    return member


def protection():
    pages = api("rules/branches/main?per_page=100", "--paginate", "--slurp")
    require(
        isinstance(pages, list) and pages and all(isinstance(page, list) for page in pages),
        "missing effective branch rules",
    )
    rules = [row for page in pages for row in page]
    classic = api("branches/main/protection")["required_status_checks"]
    require(
        classic["contexts"] == [] and classic["checks"] == [],
        "classic required checks differ from the installed mapping",
    )
    queues = [r["parameters"] for r in rules if r["type"] == "merge_queue"]
    require(
        len(queues) == 1
        and queues[0]["merge_method"] == "SQUASH"
        and queues[0]["grouping_strategy"] == "ALLGREEN"
        and queues[0]["max_entries_to_build"] > 0,
        "native squash queue is missing, held or changed",
    )
    require(
        any(
            r["type"] == "pull_request" and r["parameters"]["required_review_thread_resolution"] is True
            for r in rules
        ),
        "review thread resolution is no longer required",
    )
    checks = [
        check
        for r in rules
        if r["type"] == "required_status_checks"
        for check in r["parameters"]["required_status_checks"]
    ]
    require(
        len(checks) == 1 and checks[0]["context"] == RESULT and checks[0]["integration_id"] == APP,
        f"expected only {RESULT} from Actions app {APP} in the effective rules",
    )
    return {"rules": rules, "classic": classic}


def checks(n, required=False):
    flags = ["--required"] if required else []
    rows = json.loads(
        run(
            [
                "gh",
                "pr",
                "checks",
                str(n),
                "--repo",
                REPO,
                *flags,
                "--json",
                "name,link,state,bucket,workflow",
            ],
            "current PR checks",
            accepted=(0,) if required else (0, 1, 8),
        )
    )
    require(isinstance(rows, list) and rows, "no current PR checks")
    return rows


def required_result(n, policy):
    required = checks(n, required=True)
    require(
        all(c["state"] == "SUCCESS" and c["bucket"] == "pass" for c in required),
        "every required check must finish successfully",
    )
    # An independent repository/organization workflow rule can add a temporary
    # required installer job. Keep those checks blocking, outside the single
    # named status contract classified by classify-pre-merge-status.py.
    if len(required) > 1:
        require(any(r["type"] == "workflows" for r in policy["rules"]), "unexpected additional requirements")
    selected = [c for c in required if c["name"] == RESULT]
    require(len(selected) == 1, "missing or ambiguous current native admission")
    return selected[0], required


def classified_checks(pr, policy):
    result, required = required_result(pr["number"], policy)
    all_checks = checks(pr["number"])
    require(all(all_checks.count(c) == 1 for c in required), "required and current PR checks disagree")
    data = dict(policy, pr=pr, checks=all_checks, required_checks=[result])
    if os.environ.get("PRE_MERGE_ADVISORY_EVIDENCE"):
        data["evidence"] = json.loads(Path(os.environ["PRE_MERGE_ADVISORY_EVIDENCE"]).read_bytes())
    run(
        [sys.executable, "-I", "scripts/ci/classify-pre-merge-status.py"],
        "pre-merge check classification (inspect advisory reds)",
        payload=data,
    )
    return result, required


def admission(pr, policy):
    result, required = classified_checks(pr, policy)
    match = re.fullmatch(
        rf"https://github\.com/{REPO}/actions/runs/([1-9][0-9]*)/job/([1-9][0-9]*)", result["link"]
    )
    require(match, "admission link is not a native job in this repository")
    run_id, job_id = map(int, match.groups())
    check = api(f"check-runs/{job_id}")
    job = api(f"actions/jobs/{job_id}")
    workflow = api(f"actions/runs/{run_id}")
    head = pr["headRefOid"]
    require(
        all(
            row["head_sha"] == head and row["status"] == "completed" and row["conclusion"] == "success"
            for row in (check, job, workflow)
        ),
        "admission must be successful on the exact head",
    )
    require(
        all(
            type(value) is int and value > 0
            for value in (
                check["check_suite"]["id"],
                job["run_attempt"],
                workflow["run_attempt"],
                job["runner_id"],
            )
        )
        and check["id"] == job["id"] == job_id
        and check["name"] == job["name"] == RESULT
        and check["app"]["id"] == APP
        and check["details_url"] == result["link"]
        and check["url"] == job["check_run_url"] == f"https://api.github.com/repos/{REPO}/check-runs/{job_id}"
        and check["check_suite"]["id"] == workflow["check_suite_id"]
        and job["run_id"] == workflow["id"] == run_id
        and job["run_attempt"] == workflow["run_attempt"],
        "admission job, check, app or attempt mismatch",
    )
    require(
        workflow["event"] == "pull_request"
        and workflow["path"] == WORKFLOW
        and workflow["repository"]["id"] == REPO_ID
        and workflow["head_repository"]["id"] == pr["headRepository"]["databaseId"]
        and workflow["head_branch"] == pr["headRefName"]
        and workflow["display_title"] == f"Admission PR {pr['number']} @ {head}",
        "wrong admission producer, event or PR",
    )
    return {"run": run_id, "attempt": job["run_attempt"], "job": job_id}, required


def bash():
    # Windows' system32 bash.exe would silently switch to an unrelated WSL gh
    # account. Prefer the Git for Windows shell that shares the operator's gh.
    if os.name == "nt":
        shell = Path(shutil.which("git")).resolve().parents[1] / "bin/bash.exe"
        if shell.is_file():
            return str(shell)
    return "bash"


def review(n, head):
    args = [str(n), REPO]
    semantic = json.loads(
        run(
            [
                sys.executable,
                "-I",
                "scripts/ci/check-pr-semantic-review-currentness.py",
                *args,
                "--expected-head",
                head,
            ],
            "semantic review currentness",
        )
    )
    require(
        semantic["schema_version"] == "semantic_review_currentness.v1"
        and semantic["classification"] == "REVIEW_CURRENT"
        and semantic["acquisition_mode"] == "gh_live"
        and semantic["repo"] == REPO
        and semantic["pr"] == n
        and semantic["current_head"] == head
        and semantic["carried_forward"] is (semantic["reviewed_head"] != head)
        and re.fullmatch("[0-9a-f]{64}", semantic["subject_sha256"]),
        "missing live semantic review of this PR and subject",
    )
    reviewer = semantic["reviewer"]
    require(re.fullmatch("[A-Za-z0-9-]{1,39}", reviewer), "unusable reviewer identity")
    permission = api(f"collaborators/{reviewer}/permission")
    require(
        permission["user"]["login"].lower() == reviewer.lower()
        and permission["permission"] in {"write", "maintain", "admin"},
        "reviewer lacks current write permission",
    )

    output = run([bash(), "scripts/ci/check-pr-review-convergence", *args], "native review convergence")
    native = json.loads(output[output.index("{") :])
    require(
        native["wrapper_schema_version"] == "pr_review_convergence.v2"
        and native["pr"] == n
        and native["headRefOid"] == head
        and native["native_review_facts_converged"] is True
        and native["is_draft"] is False
        and native["pending_reviewers"] == []
        and native["current_change_requests"] == []
        and native["review_decision"] != "CHANGES_REQUESTED"
        and native["unresolved_total"] == native["resolved_without_disposition"] == 0,
        "native review facts have not converged on the expected head",
    )
    threads = json.loads(
        run(
            [bash(), "scripts/reviews/threads", *args, "--unresolved-only", "--json"],
            "review thread enumeration",
        )
    )
    require(
        threads["repo"] == REPO
        and threads["pr"] == n
        and threads["unresolved_count"] == 0
        and threads["thread_count"] == 0
        and threads["threads"] == [],
        "unresolved review threads",
    )
    return {
        "reviewer": reviewer,
        "reviewed_head": subject.oid(semantic["reviewed_head"]),
        "merge_base": subject.oid(semantic["merge_base"]),
        "subject_sha256": semantic["subject_sha256"],
    }


def request(n, head, enqueue):
    require(
        not any(
            key in os.environ
            for key in (
                "SEMANTIC_REVIEW_TEST_FIXTURE",
                "CONVERGENCE_TEST_FIXTURE_DIR",
                "SEMANTIC_CURRENTNESS_BIN",
            )
        ),
        "fixture or reviewer overrides cannot authorize enqueue",
    )
    receipt = {"repository": REPO, "pr": subject.number(n), "head": subject.oid(head)}
    pr = read_pr(n, head)
    active = entry(pr)
    if active:
        return dict(receipt, status="ALREADY_QUEUED", entry=active)
    policy = protection()
    member = eligible(pr)
    receipt["admission"], required = admission(pr, policy)
    receipt["review"] = review(n, head)
    require(protection() == policy, "protection changed during checks")
    require(classified_checks(pr, policy)[1] == required, "required checks changed during validation")
    current = read_pr(n, head)
    require(current["id"] == pr["id"], "PR identity changed")
    active = entry(current)
    if active:
        return dict(receipt, status="ALREADY_QUEUED", entry=active)
    require(eligible(current) == member, "PR metadata changed during validation")
    if not enqueue:
        return dict(receipt, status="DRY_RUN")

    # Send exactly once. A transport failure is an unknown outcome, not a
    # reason to issue a second mutation. Always read the native entry back.
    acknowledgement = None
    try:
        data = graphql(ENQUEUE, "-f", "pr=" + pr["id"], "-f", "head=" + head)
        acknowledgement = data["enqueuePullRequest"]["mergeQueueEntry"]["id"]
    except (subject.Unavailable, KeyError, TypeError, ValueError):
        pass
    observed = read_pr(n, head)
    active = entry(observed)
    if observed["id"] != pr["id"] or not active or (acknowledgement and acknowledgement != active["id"]):
        raise subject.Unavailable("cannot confirm enqueue; inspect the queue and PR timeline before retrying")
    return dict(receipt, status="QUEUED" if acknowledgement else "RECONCILED", entry=active)


def main(argv=None):
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter, allow_abbrev=False
    )
    parser.add_argument("pr", type=int)
    parser.add_argument("--expected-head", required=True, help="reviewed PR head, full SHA-1")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--dry-run", action="store_true", help="check eligibility without mutation (default)")
    mode.add_argument(
        "--enqueue", action="store_true", help="authorize automatic landing via the native queue"
    )
    args = parser.parse_args(argv)
    try:
        print(json.dumps(request(args.pr, args.expected_head, args.enqueue), sort_keys=True))
        return 0
    except subject.Refused as error:
        print(f"BLOCKED: {error}", file=sys.stderr)
        return 1
    except subject.Unavailable as error:
        print(f"NOT_PROVEN: {error}", file=sys.stderr)
    except (OSError, KeyError, IndexError, ValueError, TypeError, AttributeError) as error:
        print(f"NOT_PROVEN: malformed or missing input ({type(error).__name__})", file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())
