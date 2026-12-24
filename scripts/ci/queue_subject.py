#!/usr/bin/env python3
"""Read-only PR admission and native squash-group identity for #18255.

Run from the checkout of GITHUB_SHA. Only a complete observation reaches
stdout. The workflow compares two such observations around its selected work.
"""

from __future__ import annotations

import datetime
import hashlib
import json
import os
import re
import subprocess
import sys
from pathlib import Path

REPO = "EffortlessMetrics/perl-lsp-swarm"
REPO_ID = 1244101844
RESULT = "Perl LSP CI Result"
WORKFLOW = ".github/workflows/native-queue.yml"
APP = 15368
PR_ACTIONS = {
    "opened",
    "synchronize",
    "reopened",
    "edited",
    "labeled",
    "unlabeled",
    "ready_for_review",
    "converted_to_draft",
}
QUEUE_REF = re.compile(r"refs/heads/gh-readonly-queue/main/pr-([1-9][0-9]*)-([0-9a-f]{40})")
# Each lookup is for one PR, its single active entry and the exact live group
# ref. There is no partial queue page or commit-to-PR association to interpret.
ENTRY = """
query($number: Int!, $ref: String!) {
  repository(owner: "EffortlessMetrics", name: "perl-lsp-swarm") {
    databaseId
    ref(qualifiedName: $ref) { name target { oid } }
    pullRequest(number: $number) {
      number headRefOid headRepository { databaseId } state isDraft baseRefName
      mergeQueueEntry {
        id position state enqueuedAt baseCommit { oid } headCommit { oid } pullRequest { number }
      }
    }
  }
}
"""


class Refused(Exception):
    """Absent, contradictory or ineligible subject."""


class Unavailable(Exception):
    """A required read failed before we could determine the subject."""


def require(ok, message):
    if not ok:
        raise Refused(message)


def oid(value):
    require(
        isinstance(value, str) and re.fullmatch("[0-9a-f]{40}", value) and value != "0" * 40,
        "invalid commit identity",
    )
    return value


def number(value):
    require(type(value) is int and 0 < value < 2**31, "invalid PR number")
    return value


def git(*args):
    # Keep the read token out of Git, including the public fork-head fetch.
    env = {key: value for key, value in os.environ.items() if key not in {"GH_TOKEN", "GITHUB_TOKEN"}}
    env.update(GIT_TERMINAL_PROMPT="0", GIT_NO_REPLACE_OBJECTS="1")
    return subprocess.run(
        ["git", *args], capture_output=True, encoding="utf-8", check=True, timeout=90, env=env
    ).stdout.strip()


def api(*args):
    operation = "native queue query" if args[0] == "graphql" else "current PR read"
    try:
        result = subprocess.run(
            ["gh", "api", "--hostname", "github.com", *args],
            capture_output=True,
            check=True,
            timeout=30,
            encoding="utf-8",
        )
        return json.loads(result.stdout)
    except (OSError, subprocess.SubprocessError, ValueError) as error:
        raise Unavailable(f"{operation} failed ({type(error).__name__})") from error


def title_kind(title, author, skip):
    """Keep the existing JS title boundaries, including ASCII digits/word edges."""
    if author == "dependabot[bot]" or skip or re.fullmatch(r"v?\d+\.\d+\.\d+", title.strip(), re.ASCII):
        return "exempt"
    refs = re.findall(r"\B#(\d+)\b", title, re.ASCII)
    require(refs, "title must include an issue reference such as (#1234)")
    return "issue" if any(ref.strip("0") for ref in refs) else "placeholder"


def current_member(n, head, source_id):
    pr = api(f"repos/{REPO}/pulls/{n}")
    require(
        number(pr["number"]) == n
        and pr["state"] == "open"
        and pr["base"]["ref"] == "main"
        and pr["base"]["repo"]["id"] == REPO_ID
        and oid(pr["head"]["sha"]) == head
        and type(source_id) is int
        and source_id > 0
        and pr["head"]["repo"]["id"] == source_id,
        f"PR #{n} changed head, base or state",
    )
    title, author, draft = pr["title"], pr["user"]["login"], pr["draft"]
    body = pr["body"] if pr["body"] is not None else ""
    require(isinstance(pr["labels"], list), f"PR #{n} label list unavailable")
    labels = [label["name"] for label in pr["labels"]]
    require(
        isinstance(title, str)
        and isinstance(body, str)
        and isinstance(author, str)
        and author
        and type(draft) is bool
        and all(isinstance(label, str) for label in labels),
        f"PR #{n} metadata unavailable",
    )
    skip = "skip-title-check" in labels
    kind = title_kind(title, author, skip)
    # Capture relevant same-SHA changes without printing untrusted titles.
    # Match the protected CP00 evaluator's length-preserving title/NUL/body input.
    title_body = hashlib.sha256(title.encode() + b"\0" + body.encode()).hexdigest()
    metadata = json.dumps([title_body, author, skip], separators=(",", ":")).encode()
    return {
        "number": n,
        "head": head,
        "head_repository_id": source_id,
        "draft": draft,
        "title_kind": kind,
        "title_body_sha256": title_body,
        "metadata_sha256": hashlib.sha256(metadata).hexdigest(),
    }


def admission(event, ref, preview):
    pr = event["pull_request"]
    n = number(event["number"])
    require(
        event["action"] in PR_ACTIONS
        and number(pr["number"]) == n
        and ref == f"refs/pull/{n}/merge"
        and pr["base"]["ref"] == "main"
        and pr["base"]["repo"]["id"] == REPO_ID,
        "invalid native PR event",
    )
    oid(pr["base"]["sha"])
    head = oid(pr["head"]["sha"])
    # GitHub's PR record can retain an earlier base SHA even after the merge
    # preview has been regenerated. Scope against P's actual first parent.
    parents = git("show", "-s", "--format=%P", preview).split()
    require(
        len(parents) == 2 and parents[1] == head and parents[0] != head,
        "preview does not bind the event PR head",
    )
    base = oid(parents[0])
    member = current_member(n, head, pr["head"]["repo"]["id"])
    return base, [member]


def squash_chain(base, group):
    """Discover *all* proposed edges, independently of the ref's tip number."""
    commits = git("rev-list", "--reverse", "--first-parent", f"{base}..{group}").splitlines()
    require(commits and commits[-1] == group, "empty or incomplete native group")
    edges = []
    seen = set()
    parent = base
    for commit in commits:
        parents, _, subject = git("show", "-s", "--format=%P%n%s", oid(commit)).partition("\n")
        require(parents == parent, "expected a linear native squash group")
        match = re.search(r"\(#([1-9][0-9]*)\)$", subject)
        require(match, "missing squash PR identity")
        n = number(int(match[1]))
        require(n not in seen, "duplicate PR in native group")
        seen.add(n)
        edges.append((n, parent, commit))
        parent = commit
    return edges


def read_entries(edges, ref, group):
    """Authenticate each proposed parent/commit pair using the live queue."""
    rows = []
    previous = None
    for n, parent, commit in edges:
        result = api("graphql", "-f", f"query={ENTRY}", "-F", f"number={n}", "-f", f"ref={ref}")
        require(not result.get("errors"), "incomplete native queue query")
        repo = result["data"]["repository"]
        require(
            repo["databaseId"] == REPO_ID
            and repo["ref"]
            and repo["ref"]["target"]["oid"] == group
            and repo["ref"]["name"] == ref.removeprefix("refs/heads/"),
            "merge group ref disappeared or moved",
        )
        pr = repo["pullRequest"]
        entry = pr["mergeQueueEntry"]
        require(
            number(pr["number"]) == n
            and pr["state"] == "OPEN"
            and pr["isDraft"] is False
            and pr["baseRefName"] == "main"
            and entry
            and entry["state"] in {"AWAITING_CHECKS", "MERGEABLE"}
            and number(entry["pullRequest"]["number"]) == n
            and entry["baseCommit"]
            and entry["baseCommit"]["oid"] == parent
            and entry["headCommit"]
            and entry["headCommit"]["oid"] == commit
            and isinstance(entry["id"], str)
            and entry["id"],
            f"PR #{n} has no corresponding active native queue entry",
        )
        pos = entry["position"]
        require(
            type(pos) is int and pos > 0 and (previous is None or pos == previous + 1),
            "incomplete or unordered native queue membership",
        )
        previous = pos
        rows.append(
            (n, oid(pr["headRefOid"]), pr["headRepository"]["databaseId"], entry["id"], entry["enqueuedAt"])
        )
    require(len({row[3] for row in rows}) == len(rows), "duplicate native queue entry")
    return rows


def verify_squash(n, parent, commit, head):
    try:
        git("cat-file", "-e", f"{head}^{{commit}}")
    except subprocess.CalledProcessError:
        # A fork head may be absent from the base repository's branch fetch.
        git(
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            f"https://github.com/{REPO}.git",
            f"refs/pull/{n}/head",
        )
        git("cat-file", "-e", f"{head}^{{commit}}")
    merged = git("merge-tree", "--write-tree", parent, head).splitlines()[0]
    require(
        oid(merged) == git("rev-parse", f"{commit}^{{tree}}"),
        f"PR #{n} does not reproduce its native squash tree",
    )


def registered_workflow_id(read):
    registration = read(f"actions/workflows/{Path(WORKFLOW).name}")
    require(
        type(registration["id"]) is int
        and registration["id"] > 0
        and registration["path"] == WORKFLOW
        and registration["state"] == "active",
        "missing or inactive native workflow registration",
    )
    return registration["id"]


def verify_attempt_job(read, job):
    # The protected producer defines exactly one Ubuntu job. Both REST views
    # must identify that job, including on a rerun of PR admission.
    page = read(f"actions/runs/{job['run_id']}/attempts/{job['run_attempt']}/jobs?per_page=100")
    require(
        type(page["total_count"]) is int
        and isinstance(page["jobs"], list)
        and len(page["jobs"]) == page["total_count"] == 1,
        "incomplete or ambiguous native admission attempt",
    )
    (listed,) = page["jobs"]
    fields = (
        "id",
        "run_id",
        "run_attempt",
        "name",
        "head_sha",
        "status",
        "conclusion",
        "completed_at",
        "check_run_url",
        "html_url",
        "runner_id",
        "runner_group_id",
        "runner_group_name",
        "labels",
    )
    require(
        type(job["runner_group_id"]) is int
        and job["runner_group_id"] == 0
        and job["runner_group_name"] == "GitHub Actions"
        and job["labels"] == ["ubuntu-24.04"]
        and all(type(listed[k]) is type(job[k]) and listed[k] == job[k] for k in fields),
        "attempt does not contain the selected hosted admission job",
    )


def completion_time(value):
    if isinstance(value, str) and re.fullmatch(r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z", value):
        try:
            return datetime.datetime.fromisoformat(value)
        except ValueError:
            pass
    raise Refused("missing or invalid admission completion time")


def validate_admission(
    n, head, source_id, link, check, job, workflow, head_branch=None, *, read, workflow_id
):
    match = re.fullmatch(rf"https://github\.com/{REPO}/actions/runs/([1-9][0-9]*)/job/([1-9][0-9]*)", link)
    require(match, "admission link is not a native job in this repository")
    run_id, job_id = map(int, match.groups())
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
                check["id"],
                check["check_suite"]["id"],
                job["id"],
                job["run_id"],
                job["run_attempt"],
                workflow["id"],
                workflow["check_suite_id"],
                workflow["run_attempt"],
                job["runner_id"],
            )
        )
        and check["id"] == job["id"] == job_id
        and check["name"] == job["name"] == RESULT
        and check["app"]["id"] == APP
        and check["details_url"] == job["html_url"] == link
        and check["completed_at"] == job["completed_at"]
        and check["url"] == job["check_run_url"] == f"https://api.github.com/repos/{REPO}/check-runs/{job_id}"
        and check["check_suite"]["id"] == workflow["check_suite_id"]
        and job["run_id"] == workflow["id"] == run_id
        and job["run_attempt"] == workflow["run_attempt"],
        "admission job, check, app or attempt mismatch",
    )
    require(
        workflow["event"] == "pull_request"
        and workflow["path"] == WORKFLOW
        and type(workflow["workflow_id"]) is int
        and workflow["workflow_id"] == workflow_id
        and workflow["repository"]["id"] == REPO_ID
        and workflow["head_repository"]["id"] == source_id
        and (head_branch is None or workflow["head_branch"] == head_branch)
        and workflow["display_title"] == f"Admission PR {n} @ {head}",
        "wrong admission producer, event or PR",
    )
    completion_time(job["completed_at"])
    verify_attempt_job(read, job)
    return {"run": run_id, "attempt": job["run_attempt"], "job": job_id}


def repository_api(path):
    return api(f"repos/{REPO}/{path}")


def bound_admission(n, head, source_id, enqueued_at, workflow_id):
    """A reproducible squash tree alone cannot distinguish a same-tree push."""
    data = repository_api(
        f"commits/{head}/check-runs?check_name=Perl%20LSP%20CI%20Result&filter=latest&per_page=100"
    )
    rows = data["check_runs"]
    require(
        rows
        and len(rows) == data["total_count"] == len({c["id"] for c in rows})
        and all(c["name"] == RESULT and c["app"]["id"] == APP and c["head_sha"] == head for c in rows),
        f"PR #{n} missing or ambiguous admission on queued head",
    )
    # Same-head metadata events create separate check suites. Never fall back
    # to an older successful check when a more recent one is incomplete.
    check = max(rows, key=lambda c: c["id"])
    require(type(check["id"]) is int and check["id"] > 0, "invalid check id")
    job = repository_api(f"actions/jobs/{check['id']}")
    require(type(job["run_id"]) is int and job["run_id"] > 0, "invalid admission run id")
    run = repository_api(f"actions/runs/{job['run_id']}")
    proof = validate_admission(
        n,
        head,
        source_id,
        check["details_url"],
        check,
        job,
        run,
        read=repository_api,
        workflow_id=workflow_id,
    )
    require(
        completion_time(check["completed_at"]) <= datetime.datetime.fromisoformat(enqueued_at),
        f"PR #{n} admission must have completed on this head before enqueue",
    )
    return proof


def qualification(event, ref, group):
    payload = event["merge_group"]
    base = oid(payload["base_sha"])
    match = QUEUE_REF.fullmatch(ref)
    require(
        event["action"] == "checks_requested"
        and payload["base_ref"] == "refs/heads/main"
        and payload["head_ref"] == ref
        and match
        and match[2] == base
        and oid(payload["head_sha"]) == group
        and base != group,
        "invalid native group event",
    )
    edges = squash_chain(base, group)
    require(number(int(match[1])) == edges[-1][0], "queue ref and group tip disagree")
    before = read_entries(edges, ref, group)
    workflow_id = registered_workflow_id(repository_api)
    members = []
    for (_, parent, commit), (n, head, source_id, entry_id, enqueued_at) in zip(edges, before, strict=True):
        member = current_member(n, head, source_id)
        require(
            not member["draft"] and member["title_kind"] != "placeholder",
            f"PR #{n} must be ready and have an issue link before landing",
        )
        try:
            verify_squash(n, parent, commit, head)
        except (OSError, subprocess.SubprocessError) as error:
            raise Unavailable(f"cannot reproduce PR #{n} squash from its exact head") from error
        proof = bound_admission(n, head, source_id, enqueued_at, workflow_id)
        members.append(
            dict(member, queue_entry=entry_id, commit=commit, enqueued_at=enqueued_at, admission=proof)
        )
    require(read_entries(edges, ref, group) == before, "native entry or head changed during validation")
    return base, members


def observe(event, env):
    require(
        env["GITHUB_REPOSITORY"] == REPO
        and event["repository"]["full_name"] == REPO
        and env["GITHUB_REPOSITORY_ID"] == str(REPO_ID)
        and event["repository"]["id"] == REPO_ID,
        "wrong repository",
    )
    head = oid(env["GITHUB_SHA"])
    require(git("rev-parse", "HEAD") == head, "wrong native checkout")
    if env["GITHUB_EVENT_NAME"] == "pull_request":
        phase = "admission"
        base, members = admission(event, env["GITHUB_REF"], head)
    elif env["GITHUB_EVENT_NAME"] == "merge_group":
        phase = "qualification"
        base, members = qualification(event, env["GITHUB_REF"], head)
    else:
        raise Refused("only native pull_request and merge_group are supported")
    return {
        "phase": phase,
        "base": base,
        "head": head,
        "tree": oid(git("rev-parse", "HEAD^{tree}")),
        "members": members,
        "queue_eligible": all(not m["draft"] and m["title_kind"] != "placeholder" for m in members),
    }


def main():
    try:
        event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())
        result = observe(event, os.environ)
    except Refused as error:
        print(f"Native queue refused: {error}", file=sys.stderr)
        return 1
    except Unavailable as error:
        print(f"Native subject NOT_PROVEN: {error}", file=sys.stderr)
        return 2
    except (
        KeyError,
        TypeError,
        ValueError,
        IndexError,
        AttributeError,
        OSError,
        subprocess.SubprocessError,
    ) as error:
        # Never echo network payloads, environment values or Git diagnostics.
        print(f"Native subject NOT_PROVEN ({type(error).__name__})", file=sys.stderr)
        return 2
    if not result["queue_eligible"]:
        print(
            "Draft or placeholder validated for admission only. Mark ready and link an issue before enqueue.",
            file=sys.stderr,
        )
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
