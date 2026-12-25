"""Collect a bounded repository run-creation cohort and every observable attempt (#17075)."""

from __future__ import annotations

import argparse
from collections import Counter
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time
from urllib.parse import urlencode

if __package__:
    from .queue_actuals_attribution import WORKFLOW, attribute
else:
    from queue_actuals_attribution import WORKFLOW, attribute


LIMIT = 1000  # GitHub filtered workflow-run search cap, including created=...
SIZE = 100
COMPLETE, PARTIAL = "complete", "partial_sample"  # ci_metrics.rs SampleCompleteness
BUCKETS = ("pr", "merge_group", "main", "indirect")
INVALID = (KeyError, TypeError, ValueError, AttributeError, OverflowError)


class Unavailable(ValueError):
    """Safe API errors without credentials or remote response bodies."""


def timestamp(value):
    if not isinstance(value, str) or not re.fullmatch(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ", value):
        raise ValueError("UTC timestamp with second precision required")
    return int(datetime.fromisoformat(value).timestamp())


def utc(second):
    return datetime.fromtimestamp(second, timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def positive(value):
    return type(value) is int and value > 0


def zero(value):
    return type(value) is int and value == 0


def agrees_with_pull(run, pull):
    """The API may stop listing closed PRs. A present association must agree."""
    try:
        n = pull["number"]
        base, head = pull["base"], pull["head"]
        return (
            run["event"] == "pull_request" and positive(n)
            and run["display_title"] == f"Admission PR {n} @ {run['head_sha']}"
            and base["ref"] == "main" and head["ref"] == run["head_branch"]
            and head["sha"] == run["head_sha"]
            and all(positive(side["repo"]["id"]) and side["repo"]["id"] == run["repository"]["id"]
                    for side in (base, head))
        )
    except (KeyError, TypeError):
        return False


def native_registration(run):
    """Optional identity for charging earlier work. Never reconstruct it from a path."""
    registration = run.get("workflow_id")
    source = run.get("head_repository")
    pulls = run.get("pull_requests", [])
    if (
        run["path"] == WORKFLOW and run["run_attempt"] == 1 and positive(registration)
        and isinstance(source, dict) and positive(source.get("id"))
        and source["id"] == run["repository"]["id"]
        and isinstance(pulls, list)
        and (not pulls or (len(pulls) == 1 and agrees_with_pull(run, pulls[0])))
        and (run["event"] == "pull_request" or (
            run["event"] == "merge_group"
            and run.get("display_title") == "Qualification @ " + run["head_sha"]
        ))
    ):
        return registration
    return None


def job_fingerprint(job):
    """Compare the original observations, including types, without retaining job payloads."""
    return hashlib.sha256(json.dumps(job, sort_keys=True, separators=(",", ":")).encode()).digest()


def null_runner_and_no_steps(job):
    """Require explicit nulls for both IDs and both names."""
    return job.get("steps") == [] and all(
        key in job and job[key] is None
        for key in ("runner_id", "runner_name", "runner_group_id", "runner_group_name")
    )


def unassigned_cancellation(job):
    return (
        job["conclusion"] == "cancelled"
        and zero(job.get("runner_id"))
        and zero(job.get("runner_group_id"))
        and job.get("runner_name") == job.get("runner_group_name") == ""
        and job.get("steps") == []
    )


def bucket(run):
    event = run["event"]
    if event in ("pull_request", "pull_request_target"):
        return "pr"
    if event == "merge_group":
        return "merge_group"
    if event == "push" and run["head_branch"] == "main":
        return "main"
    return "indirect"


def github(path):
    """Fixed host, explicit GET, no automatic pagination or raw API errors in output."""
    response = subprocess.run(
        ["gh", "api", "--hostname", "github.com", "--method", "GET", path],
        capture_output=True,
        timeout=30,
        check=False,
    )
    if response.returncode:
        code = re.search(rb"HTTP (\d{3})", response.stderr)
        raise OSError(int(code[1]) if code else 0, "GitHub read failed")
    return json.loads(response.stdout)


class Collection:
    def __init__(self, repo, start, through, as_of, fetch, limit):
        if not re.fullmatch(r"[A-Za-z0-9-]+/[A-Za-z0-9_.-]+", repo) or repo.split("/")[1] in (".", ".."):
            raise ValueError("expected owner/repository")
        self.start, self.end, self.as_of = map(timestamp, (start, through, as_of))
        if not self.start <= self.end <= self.as_of or not positive(limit) or limit > 10000:
            raise ValueError("require from <= through <= as-of and 1..10000 requests")
        self.repo, self.fetch, self.limit = repo, fetch, limit
        self.calls = 0
        self.blocked = False
        self.errors = []
        self.partitions = []
        self.runs = {}
        self.disputed = set()
        self.cost_disputes = set()
        self.repo_id = None
        self.jobs = {}
        self.overlaps = 0

    def read(self, endpoint):
        for retry in (False, True):
            if self.blocked or self.calls == self.limit:
                self.blocked = True
                raise Unavailable("read budget exhausted or unavailable")
            self.calls += 1
            try:
                record = self.fetch(f"repos/{self.repo}/{endpoint}")
                if not isinstance(record, dict):
                    raise ValueError("invalid API envelope")
                return record
            except (OSError, subprocess.SubprocessError) as exc:
                code = getattr(exc, "errno", None)
                if code in (401, 403, 429) or isinstance(exc, FileNotFoundError):
                    self.blocked = True
                if retry or code not in (500, 502, 503, 504):
                    raise Unavailable(f"unavailable read ({code or 'transport'})") from None
                time.sleep(1)

    def page(self, endpoint, key, number, **fields):
        query = urlencode({**fields, "per_page": SIZE, "page": number})
        data = self.read(f"{endpoint}?{query}")
        count, rows = data["total_count"], data[key]
        if type(count) is not int or count < 0 or not isinstance(rows, list) or len(rows) > SIZE:
            raise ValueError("invalid page count or data")
        return count, rows

    def admit(self, run, lo, hi):
        rid = run["id"]
        repository = run["repository"]
        if (
            not positive(rid)
            or not positive(run["run_attempt"])
            or run["run_attempt"] > 10000
            or not positive(repository["id"])
            or repository["full_name"].lower() != self.repo.lower()
            or (self.repo_id is not None and repository["id"] != self.repo_id)
            or not lo <= timestamp(run["created_at"]) <= hi
            or not re.fullmatch("[0-9a-f]{40}", run["head_sha"])
            or run["head_sha"] == "0" * 40
            or not all(isinstance(run[k], str) and run[k] for k in ("event", "path"))
            or not isinstance(run["head_branch"], (str, type(None)))
        ):
            raise ValueError("wrong repository, workflow or time")
        self.repo_id = repository["id"]
        if rid in self.runs:
            fields = (
                "check_suite_id",
                "name",
                "display_title",
                "head_sha",
                "head_branch",
                "created_at",
                "updated_at",
                "run_attempt",
                "conclusion",
                "path",
                "event",
                "status",
                "run_started_at",
            )
            previous = self.runs[rid]
            if any(
                type(previous.get(k)) is not type(run.get(k)) or previous.get(k) != run.get(k)
                for k in fields
            ):
                raise ValueError("conflicting run identity")
            if native_registration(previous) != native_registration(run):
                self.cost_disputes.add(rid)
            self.overlaps += 1
        else:
            self.runs[rid] = run
        return rid

    def window(self, lo, hi):
        """Reconcile each saturated parent to its children, even on overlapping boundaries."""
        period = f"{utc(lo)}..{utc(hi)}"
        part = {"created": period, "pages": 0}
        self.partitions.append(part)
        ids = set()
        try:
            total, rows = self.page("actions/runs", "workflow_runs", 1, created=period)
            part.update(total_count=total, pages=1)
            saturated = total >= LIMIT
            split = saturated and lo < hi
            if saturated and not split:
                self.errors.append(f"{period}: saturated second")
            pages = 1 if split else max(1, (min(total, LIMIT) + SIZE - 1) // SIZE)
            for number in range(1, pages + 1):
                if number > 1:
                    current, rows = self.page("actions/runs", "workflow_runs", number, created=period)
                    part["pages"] += 1
                    if current != total:
                        self.errors.append(f"{period}: changing run count")
                if len(rows) != min(SIZE, total - (number - 1) * SIZE):
                    self.errors.append(f"{period}: unexpected page length {number}")
                for run in rows:
                    try:
                        rid = self.admit(run, lo, hi)
                        if rid in ids:
                            self.disputed.add(rid)
                            self.errors.append(f"{period}: duplicate run {rid}")
                        ids.add(rid)
                    except INVALID:
                        # A disputed observation must not inherit credit from
                        # the first copy. Keep any measurable job intervals.
                        if isinstance(run, dict) and positive(run.get("id")):
                            self.disputed.add(run["id"])
                        self.errors.append(f"{period}: invalid or conflicting run")
            if split:
                middle = (lo + hi) // 2
                left = self.window(lo, middle)
                right = self.window(middle + int(middle == lo), hi) if not self.blocked else set()
                children = left | right
                if not ids <= children:
                    self.disputed.update(ids - children)
                    self.errors.append(f"{period}: run lost under subdivision")
                ids.update(children)
            if len(ids) != total and not (total == LIMIT and len(ids) > LIMIT):
                self.errors.append(f"{period}: population mismatch")
        except Unavailable as error:
            self.errors.append(f"{period}: {error}")
        except INVALID:
            self.errors.append(f"{period}: invalid run page")
        part["observed"] = len(ids)
        return ids

    def observe_job(self, job, owner):
        jid = job["id"]
        if not positive(jid):
            raise ValueError("invalid job id")
        identity = owner, job_fingerprint(job)
        if jid in self.jobs:
            previous, record = self.jobs[jid]
            if previous != identity:
                record.update(runner_seconds=None, cancelled_before_assignment=False)
                record.pop("cancellation_check_run_id", None)
            raise ValueError("repeated job")
        # Reserve the ID before checking the individual fields. A conflicting
        # owner invalidates an earlier measurement even if the new job is foreign.
        record = {}
        self.jobs[jid] = identity, record
        return record

    def verify_cancelled_placeholder(self, job, run, began, ended):
        """Confirm GitHub's zero or inverted cancellation timestamps before charging zero."""
        jid, rid = job["id"], run["id"]
        suite = run["check_suite_id"]
        repo = run["repository"]["full_name"]
        api = f"https://api.github.com/repos/{repo}"
        page = f"https://github.com/{repo}/actions/runs/{rid}/job/{jid}"
        if (
            rid in self.disputed or rid in self.cost_disputes
            or run["run_attempt"] != 1 or run["status"] != "completed" or run["conclusion"] != "cancelled"
            or not positive(suite) or not isinstance(job["name"], str) or not job["name"]
            or job["created_at"] != job["started_at"] or began - ended not in (0, 1)
            or not (
                timestamp(run["created_at"]) <= timestamp(run["run_started_at"])
                <= ended <= began <= timestamp(run["updated_at"]) <= self.as_of
            )
            or not isinstance(run["name"], str) or not run["name"]
            or not isinstance(job["node_id"], str) or not job["node_id"]
            or job["head_branch"] != run["head_branch"] or job["workflow_name"] != run["name"]
            or job["url"] != f"{api}/actions/jobs/{jid}" or job["html_url"] != page
            or job["run_url"] != f"{api}/actions/runs/{rid}"
            or job["check_run_url"] != f"{api}/check-runs/{jid}"
        ):
            raise ValueError("unbound cancellation placeholder")

        # Build both endpoints from validated IDs. Never follow a URL from a job.
        details = self.read(f"actions/jobs/{jid}")
        if job_fingerprint(details) != job_fingerprint(job):
            raise ValueError("cancellation differs from individual job")
        check = self.read(f"check-runs/{jid}")
        if (
            not positive(check["id"]) or check["id"] != jid
            or not positive(check["check_suite"]["id"]) or check["check_suite"]["id"] != suite
            or not positive(check["app"]["id"]) or check["app"]["id"] != 15368
            or check["url"] != job["check_run_url"] or check["node_id"] != job["node_id"]
            or check["html_url"] != page or check["details_url"] != page
            or any(check[key] != job[key] for key in (
                "name", "head_sha", "status", "conclusion", "started_at", "completed_at"
            ))
        ):
            raise ValueError("inconsistent cancellation check run")

    def job(self, job, run, attempt):
        jid, rid = job["id"], run["id"]
        record = self.observe_job(job, (rid, attempt))
        if (
            not positive(job["run_id"])
            or not positive(job["run_attempt"])
            or (job["run_id"], job["run_attempt"], job["head_sha"]) != (rid, attempt, run["head_sha"])
        ):
            raise ValueError("foreign job")
        record.update({
            k: job.get(k)
            for k in (
                "id",
                "name",
                "conclusion",
                "runner_id",
                "runner_group_name",
                "labels",
                "started_at",
                "completed_at",
            )
        })
        record["cancelled_before_assignment"] = unassigned_cancellation(job)
        # GitHub can invert the placeholder timestamps for skipped checks.
        # Demand an explicit no-runner shape before allocating no work.
        record["skipped_before_assignment"] = job["conclusion"] == "skipped" and null_runner_and_no_steps(job)
        record["runner_seconds"] = None
        if (
            job["status"] != "completed"
            or not isinstance(job["conclusion"], str)
            or not job["conclusion"]
        ):
            raise ValueError("unfinished job")
        if record["skipped_before_assignment"]:
            record["runner_seconds"] = 0
            return record
        began, ended = timestamp(job["started_at"]), timestamp(job["completed_at"])
        if job["conclusion"] == "cancelled" and null_runner_and_no_steps(job):
            self.verify_cancelled_placeholder(job, run, began, ended)
            record.update(cancelled_before_assignment=True, cancellation_check_run_id=jid, runner_seconds=0)
            return record
        if (
            (not positive(job.get("runner_id")) and not record["cancelled_before_assignment"])
            or job["conclusion"] == "skipped"
            or not timestamp(run["created_at"]) <= began <= ended <= self.as_of
        ):
            raise ValueError("unbound job interval")
        record["runner_seconds"] = 0 if record["cancelled_before_assignment"] else ended - began
        # This is only the first observable failing step, not fault diagnosis.
        try:
            failed = [
                timestamp(s["completed_at"])
                for s in job.get("steps", [])
                if s["conclusion"] in ("failure", "timed_out")
            ]
            if failed and began <= min(failed) <= ended:
                record["first_failed_step_at"] = utc(min(failed))
        except INVALID:
            pass
        return record

    def empty_cancelled_suite(self, run):
        # A suite can span reruns. Only the sole attempt can use this witness.
        sid = run.get("check_suite_id")
        if run["run_attempt"] != 1 or not positive(sid):
            return None
        endpoint = f"check-suites/{sid}"
        suite = self.read(endpoint)
        if (
            suite["id"] != sid
            or not positive(suite["id"])
            or suite["repository"]["id"] != self.repo_id
            or not positive(suite["repository"]["id"])
            or suite["head_sha"] != run["head_sha"]
            or suite["app"]["id"] != 15368
            or suite["status"] != "completed"
            or suite["conclusion"] != "cancelled"
            or not zero(suite["latest_check_runs_count"])
        ):
            return None
        count, checks = self.page(endpoint + "/check-runs", "check_runs", 1, filter="all")
        return sid if not count and not checks else None

    def attempt(self, run, index):
        rid = run["id"]
        label = f"run {rid} attempt {index}"
        endpoint = f"actions/runs/{rid}/attempts/{index}"
        binding = re.fullmatch(
            r"Admission PR ([1-9][0-9]{0,9}) @ " + run["head_sha"], str(run.get("display_title"))
        )
        row = {
            "run_id": rid,
            "attempt": index,
            "bucket": bucket(run),
            "event": run["event"],
            "workflow": run["path"],
            "native_registration": None if rid in self.cost_disputes else native_registration(run),
            "head": run["head_sha"],
            "admission_number": (
                int(binding[1])
                if binding and run["event"] == "pull_request" and run["path"] == WORKFLOW
                else None
            ),
            "created_at": run["created_at"],
            "branch": run["head_branch"],
            "conclusion": None,
            "elapsed_seconds": None,
            "jobs": [],
            "gaps": ["disputed run identity"] if rid in self.disputed else [],
        }
        try:
            # The unfiltered listing contains the latest attempt. Never substitute
            # it for earlier attempts, including a rejected original.
            info = run if index == run["run_attempt"] else self.read(endpoint)
            if (
                not positive(info["run_attempt"])
                or info["run_attempt"] != index
                or any(info[k] != run[k] for k in ("id", "event", "path", "head_sha", "created_at"))
                or info["repository"]["id"] != self.repo_id
            ):
                raise ValueError("attempt identity mismatch")
            if info["conclusion"] is not None and not isinstance(info["conclusion"], str):
                raise ValueError("invalid conclusion")
            row["conclusion"] = info["conclusion"]
            began, ended = timestamp(info["run_started_at"]), timestamp(info["updated_at"])
            if (
                info["status"] != "completed"
                or not info["conclusion"]
                or not timestamp(run["created_at"]) <= began <= ended <= self.as_of
            ):
                raise ValueError("no settled attempt")
            row.update(
                run_started_at=info["run_started_at"],
                updated_at=info["updated_at"],
                elapsed_seconds=ended - began,
            )
        except Unavailable as error:
            row["gaps"].append(f"missing attempt: {error}")
        except INVALID:
            row["gaps"].append("missing, mismatched or unsettled attempt")
        try:
            total, page = self.page(endpoint + "/jobs", "jobs", 1)
            row["job_count"] = total
            # These terminal states can precede scheduling. A complete zero-count
            # jobs response measures assigned occupancy only, never a pass.
            if not total and row["conclusion"] not in {"skipped", "startup_failure", "action_required"}:
                if row["conclusion"] == "cancelled" and not row["gaps"]:
                    row["empty_cancelled_suite_id"] = self.empty_cancelled_suite(run)
                if not row.get("empty_cancelled_suite_id"):
                    row["gaps"].append("no job evidence")
            for number in range(1, max(1, (total + SIZE - 1) // SIZE) + 1):
                if number > 1:
                    current, page = self.page(endpoint + "/jobs", "jobs", number)
                    if current != total:
                        row["gaps"].append("changing job count")
                if len(page) != min(SIZE, total - (number - 1) * SIZE):
                    row["gaps"].append(f"wrong size job page {number}")
                for job in page:
                    try:
                        row["jobs"].append(self.job(job, run, index))
                    except INVALID:
                        row["gaps"].append(f"unmeasurable or duplicate job on page {number}")
            if len(row["jobs"]) != total:
                row["gaps"].append("job population mismatch")
            timed = [j for j in row["jobs"] if j["conclusion"] != "skipped"]
            if row["conclusion"] == "success" and not any(positive(j["runner_id"]) for j in timed):
                row["gaps"].append("successful run without assigned jobs")
            if row["elapsed_seconds"] is not None and any(
                timestamp(j["started_at"]) < began or timestamp(j["completed_at"]) > ended
                for j in timed
            ):
                row["gaps"].append("job outside attempt interval")
        except Unavailable as error:
            row["gaps"].append(f"missing job page: {error}")
        except INVALID:
            row["gaps"].append("missing job page")
        if row["gaps"]:
            self.errors.append(f"{label}: incomplete")
        return row

    def report(self, evidence=None):
        self.window(self.start, self.end)
        attempts = []
        for rid, run in sorted(self.runs.items()):
            if self.blocked:
                self.errors.append(f"run {rid} onward: request limit or unavailable API")
                break
            for index in range(1, run["run_attempt"] + 1):
                attempts.append(self.attempt(run, index))
                if self.blocked:
                    break
        attempted = Counter(r["run_id"] for r in attempts)
        observed = Counter({key: 0 for key in BUCKETS})
        for row in attempts:
            jobs = [j for j in row["jobs"] if j["conclusion"] != "skipped"]
            if any(j["runner_seconds"] is None for j in jobs):
                row["gaps"].append("ambiguous job identity")
            jobs = [j for j in jobs if not j["cancelled_before_assignment"]]
            row["observed_runner_seconds"] = sum(j["runner_seconds"] or 0 for j in jobs)
            row["runner_seconds"] = None if row["gaps"] else row["observed_runner_seconds"]
            row["active_span_seconds"] = (
                max(timestamp(j["completed_at"]) for j in jobs)
                - min(timestamp(j["started_at"]) for j in jobs)
                if jobs and not row["gaps"]
                else None
            )
            failures = [
                timestamp(j["first_failed_step_at"]) for j in jobs if "first_failed_step_at" in j
            ]
            row["first_failed_step_seconds"] = (
                min(failures) - timestamp(row["run_started_at"])
                if failures and not row["gaps"]
                else None
            )
            observed[row["bucket"]] += row["observed_runner_seconds"]
        report = {
            "schema": "queue-actuals.v1",
            "repository": self.repo,
            "repository_id": self.repo_id,
            "created_from": utc(self.start),
            "created_through": utc(self.end),
            "as_of": utc(self.as_of),
            "sample_completeness": PARTIAL if self.errors else COMPLETE,
            "sample_gaps": self.errors,
            "partitions": self.partitions,
            "overlap_observations": self.overlaps,
            "runs": len(self.runs),
            "expected_attempts": sum(r["run_attempt"] for r in self.runs.values()),
            "attempts": attempts,
            "unread_attempts": [
                {
                    "run_id": rid,
                    "from": attempted[rid] + 1,
                    "through": r["run_attempt"],
                    "event": r["event"],
                    "head": r["head_sha"],
                }
                for rid, r in sorted(self.runs.items())
                if attempted[rid] < r["run_attempt"]
            ],
            "observed_retry_runner_seconds": sum(
                r["observed_runner_seconds"] for r in attempts if r["attempt"] > 1
            ),
            "observed_failed_runner_seconds": sum(
                r["observed_runner_seconds"]
                for r in attempts
                if r["conclusion"] not in (None, "success", "skipped")
            ),
            "observed_runner_seconds_by_bucket": dict(observed),
            "observed_runner_seconds": sum(observed.values()),
            "runner_seconds": None if self.errors else sum(observed.values()),
            "cpu_seconds": None,
            "billed_minutes": None,
            "currency_cost": None,
        }
        report.update(attribute(report, self.read, evidence))
        report["requests"] = self.calls
        report["status"] = "PARTIAL" if self.errors or report["unmatched"] else "COMPLETE"
        return report


def main(argv=None):
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--repo", required=True)
    cli.add_argument("--from", dest="start", required=True)
    cli.add_argument("--through", required=True)
    cli.add_argument("--as-of", required=True)
    cli.add_argument("--max-requests", type=int, default=250)
    cli.add_argument("--evidence", type=Path)
    cli.add_argument("--json-out", type=Path, required=True)
    args = cli.parse_args(argv)
    try:
        source = Collection(args.repo, args.start, args.through, args.as_of, github, args.max_requests)
        if source.as_of > time.time():
            cli.error("as-of cannot be in the future")
    except ValueError as error:
        cli.error(str(error))
    report = source.report(args.evidence)
    args.json_out.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(
        "w", encoding="utf-8", dir=args.json_out.parent, delete=False
    ) as out:
        json.dump(report, out, indent=2, sort_keys=True, allow_nan=False)
        out.write("\n")
    os.replace(out.name, args.json_out)
    print(
        f"{report['status']} {report['runs']} runs, {len(report['attempts'])} attempts, "
        f"{report['observed_runner_seconds']} observed runner-seconds, {source.calls} reads"
    )
    return 0 if report["status"] == "COMPLETE" else 2


if __name__ == "__main__":
    raise SystemExit(main())
