#!/usr/bin/env python3
"""Exercise the native subject CLI with real Git and recorded API shapes."""

from __future__ import annotations

import contextlib
import copy
import importlib.util
import io
import hashlib
import json
import os
import subprocess
import tempfile
import types
import unittest
from pathlib import Path
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location("queue_subject", Path(__file__).with_name("queue_subject.py"))
subject = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(subject)
REPO = "EffortlessMetrics/perl-lsp-swarm"
ID = 1244101844
RUN = subprocess.run


def git(root, *args):
    return RUN(["git", *args], cwd=root, check=True, capture_output=True, encoding="utf-8").stdout.strip()


def make_history(root):
    """Two divergent PRs, a newer base, preview and two independent squashes."""
    git(root, "init", "-q", "-b", "main")
    git(root, "config", "user.name", "Fixture")
    git(root, "config", "user.email", "fixture@example.invalid")

    def change(name, previous, message):
        if previous:
            git(root, "checkout", "-q", "--detach", previous)
        (root / name).write_text(name, encoding="utf-8")
        git(root, "add", name)
        git(root, "commit", "-qm", message)
        return git(root, "rev-parse", "HEAD")

    start = change("initial", None, "start")
    base = change("unrelated", start, "base moved")
    first = change("lib", start, "first PR")
    second = change("other", start, "second PR")
    # Build the oracle trees using ordinary Git merges, independently of the
    # production merge-tree invocation.
    git(root, "checkout", "-q", "-b", "preview", base)
    git(root, "merge", "--no-ff", "-qm", "preview", first)
    preview = git(root, "rev-parse", "HEAD")
    git(root, "checkout", "-q", "-b", "squashes", base)
    git(root, "merge", "--squash", first)
    git(root, "commit", "-qm", "fix: first (#42) (#7)")
    group1 = git(root, "rev-parse", "HEAD")
    git(root, "merge", "--squash", second)
    git(root, "commit", "-qm", "fix: second (#43) (#8)")
    group2 = git(root, "rev-parse", "HEAD")
    git(root, "update-ref", "refs/pull/7/head", first)
    git(root, "update-ref", "refs/pull/8/head", second)
    return base, first, second, preview, group1, group2


class NativeSubject(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        isolated = patch.dict(
            os.environ,
            {
                "GIT_CONFIG_GLOBAL": os.devnull,
                "GIT_CONFIG_NOSYSTEM": "1",
                "GIT_TERMINAL_PROMPT": "0",
            },
        )
        isolated.start()
        cls.addClassCleanup(isolated.stop)
        temp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(temp.cleanup)
        cls.root = Path(temp.name).resolve()
        cls.source = cls.root / "source"
        cls.source.mkdir()
        (cls.base, cls.first, cls.second, cls.preview, cls.group1, cls.group2) = make_history(cls.source)
        for branch, depth in [("preview", ["--depth=2"]), ("squashes", [])]:
            git(
                cls.root,
                "clone",
                "-q",
                "--single-branch",
                "--branch",
                branch,
                *depth,
                cls.source.as_uri(),
                branch,
            )

    def setUp(self):
        self.env = {
            "GITHUB_REPOSITORY": REPO,
            "GITHUB_REPOSITORY_ID": str(ID),
            "GITHUB_EVENT_PATH": str(self.root / "event.json"),
            "GH_TOKEN": "fixture-secret",
        }
        self.event = {"repository": {"id": ID, "full_name": REPO}}
        self.pulls = {}
        self.entries = {}
        self.admissions = {
            "actions/workflows/native-queue.yml": {"id": 123, "path": subject.WORKFLOW, "state": "active"}
        }
        for n, parent, commit, head, src in (
            (7, self.base, self.group1, self.first, 9901),
            (8, self.group1, self.group2, self.second, ID),
        ):
            self.pulls[n] = {
                "number": n,
                "state": "open",
                "draft": False,
                "labels": [],
                "user": {"login": "contributor"},
                "title": f"fix: case {n} (#42)",
                "body": None,
                "head": {"sha": head, "repo": {"id": src}},
                "base": {"ref": "main", "sha": self.base, "repo": {"id": ID}},
            }
            self.entries[n] = {
                "number": n,
                "headRefOid": head,
                "headRepository": {"databaseId": src},
                "state": "OPEN",
                "isDraft": False,
                "baseRefName": "main",
                "mergeQueueEntry": {
                    "id": f"MQE_{n}",
                    "enqueuedAt": "2026-12-12T01:01:00Z",
                    "state": "AWAITING_CHECKS",
                    "position": n - 6,
                    "baseCommit": {"oid": parent},
                    "headCommit": {"oid": commit},
                    "pullRequest": {"number": n},
                },
            }

            self.register_admission(n, head, src)

        self.calls = []
        self.after_pull = lambda n: None
        self.api_error = None
        self.responses = []
        self.sleeps = []
        self.graphql_errors = []
        self.work = self.source
        self.group()

    def register_admission(self, n, head, src, *, serial=None, **outcome):
        base = f"repos/{REPO}"
        serial = n if serial is None else serial
        job, run = 200 + serial, 100 + serial
        link = f"https://github.com/{REPO}/actions/runs/{run}/job/{job}"
        check_url = f"https://api.github.com/{base}/check-runs/{job}"
        ok = dict(
            head_sha=head,
            status="completed",
            conclusion="success",
            started_at="2026-12-12T00:59:00Z",
            completed_at="2026-12-12T01:00:00Z",
        )
        ok.update(outcome)
        check = dict(
            ok,
            app={"id": 15368},
            name=subject.RESULT,
            id=job,
            url=check_url,
            details_url=link,
            check_suite={"id": run + 3},
        )
        page = self.admissions.setdefault(f"commits/{head}/check-runs", {"total_count": 0, "check_runs": []})
        page["check_runs"].append(check)
        page["total_count"] += 1
        detail = dict(
            ok,
            name=subject.RESULT,
            id=job,
            run_attempt=1,
            run_id=run,
            runner_id=999,
            runner_group_id=0,
            runner_group_name="GitHub Actions",
            labels=["ubuntu-24.04"],
            check_run_url=check_url,
            html_url=link,
        )
        self.admissions[f"actions/jobs/{job}"] = detail
        self.admissions[f"actions/runs/{run}/attempts/1/jobs"] = {
            "total_count": 1,
            "jobs": [copy.deepcopy(detail)],
        }
        self.admissions[f"actions/runs/{run}/attempts/1"] = dict(
            ok,
            id=run,
            workflow_id=123,
            check_suite_id=run + 3,
            run_attempt=1,
            event="pull_request",
            repository={"id": ID},
            head_repository={"id": src},
            display_title=f"Admission PR {n} @ {head}",
            path=subject.WORKFLOW,
        )
        return check

    def group(self, base=None, group=None):
        base = base or self.base
        group = group or self.group2
        ref = f"refs/heads/gh-readonly-queue/main/pr-8-{base}"
        self.live_ref = {"name": ref.removeprefix("refs/heads/"), "target": {"oid": group}}
        self.env.update(GITHUB_EVENT_NAME="merge_group", GITHUB_SHA=group, GITHUB_REF=ref)
        self.event.update(
            action="checks_requested",
            merge_group={
                "head_sha": group,
                "base_sha": base,
                "head_ref": ref,
                "base_ref": "refs/heads/main",
            },
        )

    def admission(self):
        self.work = self.root / "preview"
        self.env.update(
            GITHUB_EVENT_NAME="pull_request", GITHUB_SHA=self.preview, GITHUB_REF="refs/pull/7/merge"
        )
        del self.event["merge_group"]
        self.event.update(action="opened", number=7, pull_request=copy.deepcopy(self.pulls[7]))

    def process(self, argv, **kwargs):
        """Replace only the hosted transport. Git still runs, including fork fetches."""
        self.calls.append(argv)
        if argv[0] == "git":
            self.assertNotIn("GH_TOKEN", kwargs["env"])
            self.assertNotIn("GITHUB_TOKEN", kwargs["env"])
            if argv[1] == "fetch":
                self.assertEqual(argv[4], f"https://github.com/{REPO}.git")
                self.assertIn(argv[5], ["refs/pull/7/head", "refs/pull/8/head"])
                argv = [*argv[:4], self.source.as_uri(), argv[5]]
            return RUN(argv, **kwargs)
        self.assertEqual(argv[:4], ["gh", "api", "--hostname", "github.com"])
        self.assertEqual(argv[-1], "--include")
        argv = argv[:-1]
        if self.api_error:
            raise self.api_error
        if self.responses:
            response = self.responses.pop(0)
            if isinstance(response, Exception):
                raise response
            if response is not None:
                code, stdout = response
                return subprocess.CompletedProcess(argv, code, stdout=stdout, stderr="fixture-secret")
        if argv[4] == "graphql":
            self.assertEqual(argv[-1], "ref=" + self.env["GITHUB_REF"])
            n = int(argv[-3].removeprefix("number="))
            value = {
                "data": {
                    "repository": {
                        "databaseId": ID,
                        "ref": self.live_ref,
                        "pullRequest": self.entries[n],
                    }
                }
            }
            if self.graphql_errors:
                value["errors"] = self.graphql_errors
        elif not argv[4].startswith(f"repos/{REPO}/pulls/"):
            endpoint, _, query = argv[4].removeprefix(f"repos/{REPO}/").partition("?")
            value = self.admissions.get(endpoint, {"total_count": 0, "check_runs": []})
            if "filter=latest" in query:  # GitHub keeps only the last attempt in a suite
                suites = {c["check_suite"]["id"]: c for c in sorted(value["check_runs"], key=lambda c: c["id"])}
                value = {"total_count": len(suites), "check_runs": list(suites.values())}
        else:
            self.assertEqual(len(argv), 5)
            n = int(argv[4].removeprefix(f"repos/{REPO}/pulls/"))
            value = copy.deepcopy(self.pulls[n])
            self.after_pull(n)
        return subprocess.CompletedProcess(argv, 0, stdout="HTTP/2.0 200 OK\n\n" + json.dumps(value))

    def invoke(self, expected=0):
        out, error = io.StringIO(), io.StringIO()
        Path(self.env["GITHUB_EVENT_PATH"]).write_text(json.dumps(self.event), encoding="utf-8")
        with (
            patch.dict(os.environ, self.env),
            contextlib.chdir(self.work),
            patch.object(subject.subprocess, "run", side_effect=self.process),
            # subprocess also calls time.sleep, so replace only this module's clock.
            patch.object(subject, "time", types.SimpleNamespace(sleep=self.sleeps.append)),
            contextlib.redirect_stdout(out),
            contextlib.redirect_stderr(error),
        ):
            status = subject.main()
        self.assertEqual(status, expected, error.getvalue())
        self.assertNotIn("fixture-secret", out.getvalue() + error.getvalue())
        if status:
            self.assertEqual(out.getvalue(), "")
            return error.getvalue()
        return json.loads(out.getvalue())

    def test_shallow_preview_of_behind_fork_and_moving_base(self):
        self.admission()
        self.assertEqual(git(self.work, "rev-parse", "--is-shallow-repository"), "true")
        # The PR API may still report its old base while P already includes
        # newer main commits. A further advance must not invalidate H either.
        self.event["pull_request"]["base"]["sha"] = git(self.source, "rev-parse", f"{self.base}^")
        self.pulls[7]["base"]["sha"] = self.group2
        result = self.invoke()
        self.assertEqual(
            (result["phase"], result["base"], result["head"]), ("admission", self.base, self.preview)
        )
        self.assertEqual(result["members"][0]["head"], self.first)
        self.assertEqual(result["members"][0]["head_repository_id"], 9901)
        self.assertTrue(result["queue_eligible"])
        self.assertFalse(any(cmd[1] == "fetch" for cmd in self.calls))

    def test_same_sha_metadata_repair_and_draft(self):
        self.admission()
        self.pulls[7].update(title="missing reference", draft=True)
        self.assertIn("issue reference", self.invoke(1))
        self.event["action"] = "labeled"
        self.pulls[7]["labels"] = [{"name": "skip-title-check"}]
        self.assertFalse(self.invoke()["queue_eligible"])
        self.event["action"] = "unlabeled"
        self.pulls[7]["labels"] = []
        self.invoke(1)
        self.event["action"] = "edited"
        self.pulls[7]["title"] = "repair (#0000)"
        result = self.invoke()
        self.assertEqual(result["members"][0]["title_kind"], "placeholder")
        self.event["action"] = "ready_for_review"
        self.pulls[7]["draft"] = False
        self.assertFalse(self.invoke()["queue_eligible"])
        self.pulls[7]["title"] = "repair (#27)"
        repaired = self.invoke()
        self.assertTrue(repaired["queue_eligible"])
        self.assertEqual(repaired["head"], result["head"])
        self.assertNotEqual(
            repaired["members"][0]["metadata_sha256"], result["members"][0]["metadata_sha256"]
        )

    def test_same_head_body_edit_changes_live_containment_subject(self):
        self.admission()
        before = self.invoke()["members"][0]
        pr = self.pulls[7]
        pr["body"] = ""
        self.assertEqual(self.invoke()["members"][0], before)
        pr["body"] = "Closes #42\r\n\u00e9"
        updated = self.invoke()["members"][0]
        self.assertEqual(before["head"], updated["head"])
        self.assertNotEqual(before["metadata_sha256"], updated["metadata_sha256"])
        raw = (pr["title"] + "\0" + pr["body"]).encode()
        self.assertEqual(updated["title_body_sha256"], hashlib.sha256(raw).hexdigest())
        pr["body"] = False
        self.invoke(1)
        del pr["body"]
        self.invoke(2)

    def test_generated_head_and_current_admission_are_native_only(self):
        self.admission()
        self.pulls[7]["user"]["login"] = "github-actions[bot]"
        self.pulls[7]["head"]["repo"]["id"] = ID
        self.event["pull_request"] = copy.deepcopy(self.pulls[7])
        self.assertTrue(self.invoke()["queue_eligible"])
        for name in ("pull_request_target", "workflow_dispatch", "push"):
            with self.subTest(name=name):
                self.env["GITHUB_EVENT_NAME"] = name
                self.invoke(1)

    def test_stale_event_head_preview_and_source_are_refused(self):
        self.admission()
        self.event["pull_request"]["head"]["sha"] = self.second
        self.assertIn("preview", self.invoke(1))
        self.assertFalse(any(cmd[0] == "gh" for cmd in self.calls))
        self.event["pull_request"]["head"]["sha"] = self.first
        self.pulls[7]["head"]["sha"] = self.second
        self.invoke(1)
        self.pulls[7]["head"].update(sha=self.first, repo={"id": ID})
        self.invoke(1)

    def test_real_multi_member_group_reproduces_each_squash(self):
        result = self.invoke()
        self.assertEqual(result["phase"], "qualification")
        self.assertEqual(result["head"], self.group2)
        self.assertEqual(result["base"], self.base)
        self.assertEqual(result["tree"], git(self.source, "rev-parse", "HEAD^{tree}"))
        self.assertEqual(
            [(m["number"], m["head"], m["commit"], m["queue_entry"]) for m in result["members"]],
            [(7, self.first, self.group1, "MQE_7"), (8, self.second, self.group2, "MQE_8")],
        )
        self.assertEqual(
            [c[3:] for c in self.calls if c[1] == "merge-tree"],
            [[self.base, self.first], [self.group1, self.second]],
        )
        paths = [c[4] for c in self.calls if c[0] == "gh"]
        self.assertEqual(paths.count(f"repos/{REPO}/actions/workflows/native-queue.yml"), 1)
        for run in (107, 108):
            self.assertIn(f"repos/{REPO}/actions/runs/{run}/attempts/1/jobs?per_page=100", paths)

    def test_event_base_can_be_prior_queued_squash(self):
        self.group(base=self.group1)
        result = self.invoke()
        self.assertEqual([m["number"] for m in result["members"]], [8])
        self.assertEqual(result["base"], self.group1)

    def test_fetches_missing_fork_head_without_credentials(self):
        self.work = self.root / "squashes"
        result = self.invoke()
        self.assertEqual(result["members"][0]["head"], self.first)
        self.assertEqual(
            [cmd[-1] for cmd in self.calls if cmd[1] == "fetch"], ["refs/pull/7/head", "refs/pull/8/head"]
        )

    def test_invalid_predecessor_never_hidden_by_valid_tip(self):
        for title in ["fix missing issue", "fix placeholder (#0000)"]:
            with self.subTest(title=title):
                self.pulls[7]["title"] = title
                self.invoke(1)
        self.pulls[7].update(title="fix (#123)", draft=True)
        self.invoke(1)

    def test_wrong_pr_head_cannot_reproduce_real_squash(self):
        self.pulls[7]["head"]["sha"] = self.second
        self.entries[7]["headRefOid"] = self.second
        self.assertIn("does not reproduce", self.invoke(1))

    def test_same_tree_replacement_and_removed_entry(self):
        moved = git(self.source, "commit-tree", f"{self.first}^{{tree}}", "-p", self.first, "-m", "new H")
        self.assertNotEqual(moved, self.first)
        original = self.invoke()
        self.after_pull = lambda n: self.entries[7].update(headRefOid=moved)
        self.assertIn("changed during validation", self.invoke(1))
        self.pulls[7]["head"]["sha"] = moved
        self.assertIn("missing or ambiguous admission", self.invoke(1))
        self.register_admission(7, moved, 9901)
        # Started before this entry, but not yet complete when it was queued.
        self.entries[7]["mergeQueueEntry"]["enqueuedAt"] = "2026-12-12T00:59:59Z"
        self.assertIn("before enqueue", self.invoke(1))
        self.entries[7]["mergeQueueEntry"].update(id="MQE_repaired", enqueuedAt="2026-12-12T01:02:00Z")
        replacement = self.invoke()
        self.assertEqual(original["tree"], replacement["tree"])
        self.assertNotEqual(original["members"], replacement["members"])
        self.entries[7]["mergeQueueEntry"] = None
        self.invoke(1)

    def test_only_a_complete_current_native_admission_authorizes_group_work(self):
        initial = self.invoke()
        self.assertEqual(initial["members"][0]["admission"], {"job": 207, "run": 107, "attempt": 1})
        page = self.admissions[f"commits/{self.first}/check-runs"]
        check = page["check_runs"][0]
        run, job = self.admissions["actions/runs/107/attempts/1"], self.admissions["actions/jobs/207"]
        for target, key, val in (
            (check, "app", {"id": 1}),
            (check, "conclusion", "skipped"),
            (check, "details_url", "https://example.invalid"),
            (run, "event", "workflow_dispatch"),
            (run, "path", "other.yml"),
            (run, "display_title", f"Admission PR 8 @ {self.first}"),
            (run, "head_repository", {"id": ID}),
            (page, "total_count", 2),
            (run, "run_attempt", 2),
            (job, "run_attempt", 0),
            (job, "completed_at", "2026-12-12T00:58:00Z"),
            (job, "runner_id", 0),
            (run, "head_sha", self.second),
        ):
            with self.subTest(key=key), patch.dict(target, {key: val}):
                self.invoke(1)
        self.register_admission(7, self.first, 9901, serial=6, started_at="2026-12-12T00:58:00Z")
        self.invoke()
        with patch.dict(check, status="in_progress"):
            self.invoke(1)

    def test_admission_started_after_enqueue_is_ignored(self):
        initial = self.invoke()
        page = self.admissions[f"commits/{self.first}/check-runs"]
        (check,) = page["check_runs"]
        late = self.register_admission(
            7, self.first, 9901, serial=9,
            started_at="2026-12-12T01:01:01Z", completed_at="2026-12-12T01:02:00Z",
        )
        for fields in (
            {},
            {"status": "in_progress", "conclusion": None, "completed_at": None},
            {"conclusion": "failure"},
            {"check_suite": check["check_suite"]},  # a rerun of the selected admission
        ):
            rows = [check, dict(late, **fields)]
            with self.subTest(fields=fields), patch.dict(page, check_runs=rows, total_count=2):
                self.assertEqual(self.invoke(), initial)
        with patch.dict(page, check_runs=[late], total_count=1):
            self.assertIn("no admission started before enqueue", self.invoke(1))

    def test_admission_start_order_wins_over_id_and_listing_order(self):
        page = self.admissions[f"commits/{self.first}/check-runs"]
        self.register_admission(
            7, self.first, 9901, serial=6,
            started_at="2026-12-12T01:00:01Z", completed_at=self.entries[7]["mergeQueueEntry"]["enqueuedAt"],
        )
        for _ in range(2):
            self.assertEqual(self.invoke()["members"][0]["admission"], {"job": 206, "run": 106, "attempt": 1})
            page["check_runs"].reverse()

    def test_ambiguous_latest_start_is_refused(self):
        self.register_admission(7, self.first, 9901, serial=6)
        self.assertIn("ambiguous", self.invoke(1))

    def test_completion_before_start_is_refused(self):
        self.register_admission(7, self.first, 9901, serial=9, started_at="2026-12-12T01:00:01Z")
        self.assertIn("completion", self.invoke(1))

    def test_newest_admission_before_enqueue_is_never_bypassed(self):
        page = self.admissions[f"commits/{self.first}/check-runs"]
        (check,) = page["check_runs"]
        # The older success has the higher ID and stays usable throughout.
        for fields in (
            {"conclusion": "failure"},
            {"conclusion": "cancelled"},
            {"status": "in_progress", "conclusion": None, "completed_at": None},
            {"completed_at": "bad"},
            {
                "started_at": self.entries[7]["mergeQueueEntry"]["enqueuedAt"],
                "status": "in_progress", "conclusion": None, "completed_at": None,
            },
        ):
            outcome = dict(started_at="2026-12-12T01:00:01Z", completed_at="2026-12-12T01:00:50Z")
            outcome.update(fields)
            with self.subTest(fields=fields), patch.dict(page, check_runs=[check], total_count=1):
                newest = self.register_admission(7, self.first, 9901, serial=6, **outcome)
                self.invoke(1)
                # A later rerun in the same suite must not hide the failed attempt.
                rerun = dict(
                    newest, id=300, started_at="2026-12-12T01:01:30Z",
                    status="completed", conclusion="success", completed_at="2026-12-12T01:02:00Z",
                )
                page.update(check_runs=[check, newest, rerun], total_count=3)
                self.invoke(1)

    def test_missing_or_invalid_times_refuse(self):
        page = self.admissions[f"commits/{self.first}/check-runs"]
        (check,) = page["check_runs"]
        entry = self.entries[7]["mergeQueueEntry"]
        for stamp in (None, "", "2026-12-12", "2026-11-31T00:00:00Z"):
            other = dict(check, id=206, started_at=stamp)
            with self.subTest(stamp=stamp):
                with patch.dict(page, check_runs=[check, other], total_count=2):
                    self.assertIn("timestamp", self.invoke(1))
                with patch.dict(entry, enqueuedAt=stamp):
                    self.assertIn("timestamp", self.invoke(1))
        with patch.dict(check):
            del check["started_at"]
            self.assertIn("timestamp", self.invoke(1))

    @staticmethod
    def http(status, *headers, code=1, body="fixture-secret"):
        lines = [f"HTTP/2.0 {status} Reason", "X-Github-Request-Id: AB12:34", *headers]
        return code, "\n".join(lines) + "\n\n" + body

    def test_transient_reads_are_retried_within_bounds(self):
        self.admission()
        expected = self.invoke()
        timeout = subprocess.TimeoutExpired(["gh", "fixture-secret"], 30)
        for failure, delays in (
            (timeout, [1, 2]),
            ((1, ""), [1, 2]),
            (self.http(500), [1, 2]),
            (self.http(503), [1, 2]),
            (self.http(403, "Retry-After: 3"), [3, 6]),
            (self.http(429, "Retry-After: 2"), [2, 4]),
        ):
            with self.subTest(failure=failure):
                self.sleeps.clear()
                self.responses = [failure, failure]
                self.assertEqual(self.invoke(), expected)
                self.assertEqual(self.sleeps, delays)
                self.responses = [failure] * 3
                self.assertIn("attempt 3", self.invoke(2))
                self.assertEqual(self.responses, [])
        self.sleeps.clear()
        self.responses = [self.http(429, "Retry-After: 4")] * 2
        self.assertIn("attempt 2", self.invoke(2))
        self.assertEqual(self.sleeps, [4])

    def test_definite_answers_are_final_and_reported_safely(self):
        self.admission()
        for response, reason in (
            (self.http(404), "HTTP 404, request AB12:34"),
            (self.http(401), "HTTP 401, request AB12:34"),
            (self.http(403), "HTTP 403, request AB12:34"),
            (self.http(429), "HTTP 429, request AB12:34"),
            (self.http(429, "Retry-After: 60"), "HTTP 429, request AB12:34"),
            (self.http(503, "Retry-After: 60"), "HTTP 503, request AB12:34"),
            (self.http(429, "Retry-After: soon"), "HTTP 429, request AB12:34"),
            (self.http(200, code=0), "HTTP 200, request AB12:34, malformed JSON"),
            ((1, "HTTP/2.0 404 No\nX-GitHub-Request-Id: fixture-secret\n\n"), "HTTP 404, request unknown"),
            ((4, ""), "no HTTP response, exit 4"),
            (OSError("fixture-secret"), "OSError"),
        ):
            with self.subTest(reason=reason):
                self.responses = [response]
                self.assertIn(f"GitHub read failed ({reason}, attempt 1)", self.invoke(2))
        self.assertEqual(self.sleeps, [])

    def test_exhausted_quota_reports_its_reset_time_without_waiting(self):
        self.admission()
        spent, reset = "X-RateLimit-Remaining: 0", "X-RateLimit-Reset: 1798320805"
        core = "X-RateLimit-Resource: core"
        for response, message in (
            (self.http(403, spent, reset, core), "REST quota exhausted until 2026-12-26T21:33:25Z (HTTP 403"),
            (self.http(429, spent, reset, core, "Retry-After: 1"), "quota exhausted until 2026-12-26T21:33:25Z"),
            (self.http(403, spent, core), "REST quota exhausted until an unreported reset time"),
            (
                self.http(403, spent, "X-RateLimit-Reset: fixture-secret", "X-RateLimit-Resource: fixture-secret"),
                "API quota exhausted until an unreported reset time",
            ),
        ):
            with self.subTest(message=message):
                self.responses = [response]
                self.assertIn(message, self.invoke(2))
        for response in (
            self.http(403, "X-RateLimit-Remaining: 9", reset, core),
            self.http(404, spent, reset, core),
            self.http(200, spent, reset, core, code=0),
        ):
            with self.subTest(response=response):
                self.responses = [response]
                self.assertNotIn("quota", self.invoke(2))
        self.assertEqual(self.sleeps, [])

    def test_a_read_with_a_second_page_is_never_complete(self):
        self.admission()
        body = json.dumps(self.pulls[7])
        link = 'Link: <https://api.github.com/x?page=%d>; rel="%s"'
        self.responses = [self.http(200, link % (2, "next"), code=0, body=body)]
        self.assertIn("more pages", self.invoke(2))
        self.responses = [self.http(200, link % (1, "prev"), code=0, body=body)]
        self.invoke()

    def test_native_entries_must_be_complete_ordered_and_bound(self):
        original = copy.deepcopy(self.entries)
        for fields in (
            {"baseCommit": {"oid": self.first}},
            {"headCommit": {"oid": self.second}},
            {"pullRequest": {"number": 8}},
            {"state": "UNMERGEABLE"},
            {"position": 4},
            {"id": "MQE_8"},
            {"id": ""},
            {"baseCommit": None},
            {"headCommit": None},
        ):
            with self.subTest(fields=fields):
                self.entries = copy.deepcopy(original)
                self.entries[7]["mergeQueueEntry"].update(fields)
                self.invoke(1)

    def test_every_group_member_needs_a_unique_job_from_the_registered_workflow_attempt(self):
        registration = self.admissions["actions/workflows/native-queue.yml"]
        run = self.admissions["actions/runs/107/attempts/1"]
        page = self.admissions["actions/runs/107/attempts/1/jobs"]
        job = page["jobs"][0]
        other = self.admissions["actions/jobs/208"]
        for row, fields in (
            (registration, {"state": "disabled_manually"}),
            (registration, {"id": 555}),
            (run, {"workflow_id": 555}),
            (page, {"total_count": 2}),
            (page, {"total_count": 2, "jobs": [job, dict(job, id=999)]}),
            (page, {"jobs": []}),
            (page, {"jobs": [other]}),
            (job, {"run_attempt": 2}),
            (job, {"run_attempt": True}),
            (job, {"runner_id": 0}),
            (job, {"completed_at": "2026-12-12T01:03:00Z"}),
            (job, {"conclusion": "skipped"}),
            (self.admissions["actions/runs/108/attempts/1/jobs"], {"jobs": [job]}),
        ):
            with self.subTest(fields=fields), patch.dict(row, fields):
                self.invoke(1)

    def test_wrong_current_metadata_and_partial_api_refuse(self):
        original = copy.deepcopy(self.pulls[7])
        for fields in (
            {"number": 8},
            {"state": "closed"},
            {"base": {"ref": "other"}},
            {"head": {"sha": "0" * 40}},
            {"draft": True},
        ):
            with self.subTest(fields=fields):
                self.pulls[7] = dict(original, **fields)
                self.invoke(1)
        self.pulls[7] = dict(original, labels=None)
        self.assertIn("label list unavailable", self.invoke(1))
        self.api_error = subprocess.CalledProcessError(1, ["gh", "fixture-secret"])
        self.assertIn("NOT_PROVEN: native queue query failed", self.invoke(2))
        self.api_error = None
        self.graphql_errors = [{"message": "fixture-secret"}]
        self.assertIn("incomplete native queue query", self.invoke(1))

    def test_moved_or_retired_queue_ref_is_not_live_evidence(self):
        self.live_ref = None
        self.assertIn("ref disappeared", self.invoke(1))
        self.group()
        self.live_ref["name"] += "-other"
        self.assertIn("ref disappeared", self.invoke(1))

    def test_duplicate_or_unidentified_squash_is_not_a_group(self):
        for message in ("no PR suffix", "duplicate PR (#7)"):
            with self.subTest(message=message):
                candidate = git(
                    self.source, "commit-tree", f"{self.group2}^{{tree}}", "-p", self.group1, "-m", message
                )
                with contextlib.chdir(self.source), self.assertRaises(subject.Refused):
                    subject.squash_chain(self.base, candidate)

    def test_comparing_observations_catches_title_replacement_without_exposing_it(self):
        initial = self.invoke()
        self.pulls[7]["title"] = "fix: fixture-secret (#43)"
        self.assertNotEqual(initial, self.invoke())

    def test_stale_checkout_ref_and_ambiguous_events(self):
        original = copy.deepcopy(self.event["merge_group"])
        for fields in (
            {"head_sha": self.first},
            {"base_sha": "0" * 40},
            {"base_ref": "refs/heads/other"},
            {"head_ref": "refs/heads/gh-readonly-queue/main/pr-7-pr-8-" + self.base},
            {"head_ref": "refs/heads/gh-readonly-queue/main/pr-7-" + self.base},
        ):
            with self.subTest(fields=fields):
                self.event["merge_group"] = dict(original, **fields)
                self.env["GITHUB_REF"] = self.event["merge_group"]["head_ref"]
                self.invoke(1)
        self.assertFalse(any(cmd[0] == "gh" for cmd in self.calls))
        self.group()
        self.live_ref["target"]["oid"] = self.first
        self.invoke(1)
        self.env["GITHUB_SHA"] = self.preview
        self.assertIn("checkout", self.invoke(1))
        self.env["GITHUB_REPOSITORY_ID"] = "2"
        self.assertIn("repository", self.invoke(1))

    def test_subject_is_never_accepted_from_a_merge_commit(self):
        self.admission()
        self.group(group=self.preview)
        self.invoke(1)

    def test_title_grammar_and_exemptions(self):
        for title, answer in (
            ("#47", "issue"),
            ("fix: (#0000) and (#2)", "issue"),
            ("fix: (#0)", "placeholder"),
            (" v1.2.3 ", "exempt"),
            ("1.2.3", "exempt"),
        ):
            with self.subTest(title=title):
                self.assertEqual(subject.title_kind(title, "dev", False), answer)
        for title in ("version1#34", "prefix #42tail", "issue #٤٢", "1.2.3-rc", "not linked"):
            with self.subTest(title=title), self.assertRaises(subject.Refused):
                subject.title_kind(title, "not-dependabot[bot]", False)
        self.assertEqual(subject.title_kind("update", "dependabot[bot]", False), "exempt")


if __name__ == "__main__":
    unittest.main()
