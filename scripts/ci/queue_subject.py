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
import time
from pathlib import Path

REPO = "EffortlessMetrics/perl-lsp-swarm"
REPO_ID = 1244101844
RESULT = "Perl LSP CI Result"
WORKFLOW = ".github/workflows/native-queue.yml"
APP = 15368
READ_ATTEMPTS = 3
READ_DELAY = 10  # total seconds of waiting allowed for one read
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


class QuotaExhausted(Unavailable):
    """GitHub's response headers report no remaining requests until a reset."""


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


def quota_message(headers):
    """Name only the quota and reset time, and only in their documented forms."""
    resource, reset = (headers.get(f"x-ratelimit-{key}", "") for key in ("resource", "reset"))
    name = "REST" if resource == "core" else resource if re.fullmatch("[a-z_]{1,40}", resource) else "API"
    until = "an unreported reset time"
    if re.fullmatch("[0-9]{1,11}", reset):
        until = datetime.datetime.fromtimestamp(int(reset), datetime.UTC).strftime("%Y-%m-%dT%H:%M:%SZ")
    return f"{name} quota exhausted until {until}"


def read_once(args):
    """Return (value, None, None) or (None, safe reason, retry delay or None)."""
    try:
        result = subprocess.run(
            ["gh", "api", "--hostname", "github.com", *args, "--include"],
            capture_output=True,
            timeout=30,
            encoding="utf-8",
        )
    except subprocess.TimeoutExpired:
        return None, "timeout", 1
    except (OSError, subprocess.SubprocessError, ValueError) as error:
        return None, type(error).__name__, None
    head, _, body = result.stdout.partition("\n\n")
    match = re.match(r"HTTP/[0-9.]+ ([0-9]{3})\b", head)
    if not match:
        # gh exits 1 without any response on a network error, 4 without a login.
        return None, f"no HTTP response, exit {result.returncode}", 1 if result.returncode == 1 else None
    status = int(match[1])
    headers = {k.lower(): v.strip() for k, _, v in (line.partition(":") for line in head.splitlines()[1:])}
    request_id = headers.get("x-github-request-id", "")
    if not re.fullmatch(r"[0-9A-Fa-f:]{1,80}", request_id):
        request_id = "unknown"
    reason = f"HTTP {status}, request {request_id}"
    if result.returncode == 0:
        if 'rel="next"' in headers.get("link", ""):
            return None, f"{reason}, more pages than one read covers", None
        try:
            return json.loads(body), None, None
        except ValueError:
            return None, f"{reason}, malformed JSON", None
    # GraphQL reports exhaustion as an error inside a 200 response.
    refused = status in {403, 429} or (status == 200 and args[0] == "graphql")
    if refused and headers.get("x-ratelimit-remaining") == "0":
        raise QuotaExhausted(f"{quota_message(headers)} ({reason})")
    if status not in {403, 429} and not 500 <= status < 600:
        return None, reason, None
    after = headers.get("retry-after")
    if after is None:
        # Without Retry-After, a 403 can be a definite denial.
        return None, reason, 1 if status >= 500 else None
    return None, reason, int(after) if re.fullmatch("[0-9]{1,4}", after) else None


def api(*args):
    """Read GitHub, retrying only transient failures. Never send a mutation here."""
    operation = "native queue query" if args[0] == "graphql" else "GitHub read"
    waited = 0
    for attempt in range(1, READ_ATTEMPTS + 1):
        value, reason, delay = read_once(args)
        if reason is None:
            return value
        if delay is None or attempt == READ_ATTEMPTS or waited + delay * attempt > READ_DELAY:
            raise Unavailable(f"{operation} failed ({reason}, attempt {attempt})")
        time.sleep(delay * attempt)
        waited += delay * attempt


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


def utc_time(value):
    if isinstance(value, str) and re.fullmatch(r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z", value):
        try:
            return datetime.datetime.fromisoformat(value)
        except ValueError:
            pass
    raise Refused("missing or invalid native timestamp")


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
    utc_time(job["completed_at"])
    verify_attempt_job(read, job)
    return {"run": run_id, "attempt": job["run_attempt"], "job": job_id}


def repository_api(path):
    return api(f"repos/{REPO}/{path}")


def bound_admission(n, head, source_id, enqueued_at, workflow_id):
    """A reproducible squash tree alone cannot distinguish a same-tree push."""
    # List every attempt. filter=latest would let a rerun after enqueue hide
    # the earlier attempt, and so expose an older success behind a failure.
    data = repository_api(
        f"commits/{head}/check-runs?check_name=Perl%20LSP%20CI%20Result&filter=all&per_page=100"
    )
    rows = data["check_runs"]
    require(
        rows
        and len(rows) == data["total_count"] == len({c["id"] for c in rows})
        and all(c["name"] == RESULT and c["app"]["id"] == APP and c["head_sha"] == head for c in rows),
        f"PR #{n} missing or ambiguous admission on queued head",
    )
    # Same-head metadata events create separate check suites. One that started
    # after enqueue did not authorize this entry, so it cannot revoke it either:
    # the live metadata reads cover later edits. Among the rest, never fall
    # back to an older success when the newest one failed or is incomplete.
    enqueued = utc_time(enqueued_at)
    prior = []
    for row in rows:
        started = utc_time(row.get("started_at"))
        if started <= enqueued:
            prior.append((started, row))
    require(prior, f"PR #{n} has no admission started before enqueue")
    # IDs identify checks, but do not establish which one started last.
    latest, check = max(prior, key=lambda item: item[0])
    require(
        sum(start == latest for start, _ in prior) == 1,
        f"PR #{n} has ambiguous admission start times",
    )
    require(type(check["id"]) is int and check["id"] > 0, "invalid check id")
    job = repository_api(f"actions/jobs/{check['id']}")
    require(
        all(type(job[k]) is int and job[k] > 0 for k in ("run_id", "run_attempt")),
        "invalid admission run or attempt",
    )
    # The bare run describes its latest attempt, possibly a rerun after enqueue.
    run = repository_api(f"actions/runs/{job['run_id']}/attempts/{job['run_attempt']}")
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
        latest <= utc_time(check["completed_at"]) <= enqueued,
        f"PR #{n} admission completion must be at or after its start and at or before enqueue",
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
