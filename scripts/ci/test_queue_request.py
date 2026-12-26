#!/usr/bin/env python3
"""Offline native queue request controls. Never send a real GitHub mutation."""

from __future__ import annotations

import contextlib
import copy
import importlib.util
import io
import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location("queue_request", Path(__file__).with_name("queue_request.py"))
request = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(request)
RUN = subprocess.run
N = 7
H = "a" * 40
REPO = "EffortlessMetrics/perl-lsp-swarm"
REPO_ID = 1244101844
RESULT = "Perl LSP CI Result"
CHECK_LINK = f"https://github.com/{REPO}/actions/runs/18/job/29"
CHECK_URL = f"https://api.github.com/repos/{REPO}/check-runs/29"
REGISTRATION = "actions/workflows/native-queue.yml"
ATTEMPT = "actions/runs/18/attempts/2/jobs?per_page=100"
MAIN = "b" * 40
GUARD = "912de727229b095ab97a7f1722e269a17c55ef18"
GUARD_FILE = ".github/workflows/cutover-guard.yml"
GUARD_JOB = "Reviewed installer only"


class NativeRequest(unittest.TestCase):
    def setUp(self):
        self.state = {
            "id": "PR_7",
            "number": N,
            "headRefOid": H,
            "headRefName": "candidate",
            "headRepository": {"databaseId": 310},
            "state": "OPEN",
            "baseRefName": "main",
            "mergeable": "MERGEABLE",
            "mergeStateStatus": "CLEAN",
            "isDraft": False,
            "isMergeQueueEnabled": True,
            "isInMergeQueue": False,
            "mergeQueueEntry": None,
            "reviewDecision": None,
            "reviewRequests": {"totalCount": 0},
            "autoMergeRequest": None,
        }
        self.repo = {
            "databaseId": REPO_ID,
            "nameWithOwner": REPO,
            "viewerPermission": "WRITE",
            "ref": {"target": {"oid": MAIN}},
            "pullRequest": self.state,
        }
        self.merge_bases = ["f" * 40]
        self.installer_api = {}
        self.member = {
            "number": N,
            "head": {"sha": H, "repo": {"id": 310}},
            "state": "open",
            "base": {"ref": "main", "repo": {"id": REPO_ID}},
            "draft": False,
            "title": "ci: install native checks (#17900)",
            "body": None,
            "labels": [],
            "user": {"login": "dev"},
        }
        self.rules = [
            {"type": "pull_request", "parameters": {"required_review_thread_resolution": True}},
            {
                "type": "merge_queue",
                "parameters": {
                    "merge_method": "SQUASH",
                    "grouping_strategy": "ALLGREEN",
                    "max_entries_to_build": 1,
                },
            },
            {
                "type": "required_status_checks",
                "parameters": {"required_status_checks": [{"context": RESULT, "integration_id": 15368}]},
            },
        ]
        self.classic = {"contexts": [], "checks": []}
        self.required = [
            {
                "name": RESULT,
                "state": "SUCCESS",
                "bucket": "pass",
                "link": CHECK_LINK,
                "workflow": "Native queue",
            }
        ]
        self.all_checks = copy.deepcopy(self.required)
        success = dict(
            head_sha=H, conclusion="success", status="completed", completed_at="2026-12-12T01:00:00Z"
        )
        self.check = dict(
            success,
            name=RESULT,
            id=29,
            details_url=CHECK_LINK,
            url=CHECK_URL,
            app={"id": 15368},
            check_suite={"id": 17},
        )
        self.job = dict(
            success,
            name=RESULT,
            id=29,
            run_id=18,
            run_attempt=2,
            runner_id=100,
            runner_group_id=0,
            runner_group_name="GitHub Actions",
            labels=["ubuntu-24.04"],
            check_run_url=CHECK_URL,
            html_url=CHECK_LINK,
        )
        self.attempt = {"total_count": 1, "jobs": [copy.deepcopy(self.job)]}
        self.registration = {"id": 123, "state": "active", "path": ".github/workflows/native-queue.yml"}
        self.workflow = dict(
            success,
            id=18,
            workflow_id=123,
            event="pull_request",
            path=".github/workflows/native-queue.yml",
            run_attempt=2,
            check_suite_id=17,
            repository={"id": REPO_ID},
            head_repository={"id": 310},
            head_branch="candidate",
            display_title=f"Admission PR 7 @ {H}",
        )
        self.review = {
            "schema_version": "semantic_review_currentness.v1",
            "classification": "REVIEW_CURRENT",
            "acquisition_mode": "gh_live",
            "repo": REPO,
            "pr": N,
            "current_head": H,
            "reviewer": "dev",
            "reviewed_head": H,
            "carried_forward": False,
            "subject_sha256": "a" * 64,
            "merge_base": "f" * 40,
        }
        self.permission = {"user": {"login": "dev"}, "permission": "write"}
        self.native = {
            "wrapper_schema_version": "pr_review_convergence.v2",
            "pr": N,
            "headRefOid": H,
            "native_review_facts_converged": True,
            "is_draft": False,
            "pending_reviewers": [],
            "current_change_requests": [],
            "review_decision": "",
            "unresolved_total": 0,
            "resolved_without_disposition": 0,
        }
        self.threads = {"repo": REPO, "pr": N, "unresolved_count": 0, "thread_count": 0, "threads": []}
        self.calls = []
        self.mutations = []
        self.on_review = lambda: None
        self.on_enqueue = self.acknowledge
        self.override_exit = {}
        self.headers = {}
        self.quota_ends_at = None
        self.exhausted = False
        env = patch.dict(os.environ, {"GH_TOKEN": "fixture-secret"})
        env.start()
        self.addCleanup(env.stop)
        for key in (
            "PRE_MERGE_ADVISORY_EVIDENCE",
            "SEMANTIC_REVIEW_TEST_FIXTURE",
            "CONVERGENCE_TEST_FIXTURE_DIR",
            "SEMANTIC_CURRENTNESS_BIN",
        ):
            os.environ.pop(key, None)

    def queue(self):
        self.state["isInMergeQueue"] = True
        current = {
            "id": "MQE_123",
            "position": 1,
            "state": "QUEUED",
            "baseCommit": None,
            "headCommit": None,
            "pullRequest": {"number": N, "headRefOid": H},
        }
        self.state["mergeQueueEntry"] = current
        return current

    def acknowledge(self):
        self.queue()
        return {"data": {"enqueuePullRequest": {"mergeQueueEntry": {"id": "MQE_123"}}}}

    def installer(self):
        branch = "ci/19326-native-selected"
        self.state.update(headRefName=branch, headRepository={"databaseId": REPO_ID})
        self.member["head"]["repo"]["id"] = REPO_ID
        self.workflow.update(head_branch=branch, head_repository={"id": REPO_ID})
        rule = {
            "type": "workflows",
            "parameters": {
                "do_not_enforce_on_create": False,
                "workflows": [{"path": GUARD_FILE, "repository_id": REPO_ID, "sha": GUARD}],
            },
        }
        self.guard = {
            "id": 30419555,
            "target": "branch",
            "enforcement": "active",
            "source_type": "Organization",
            "source": "EffortlessMetrics",
            "bypass_actors": [],
            "conditions": {
                "repository_id": {"repository_ids": [REPO_ID]},
                "ref_name": {"include": ["refs/heads/main"], "exclude": []},
            },
            "rules": [rule],
        }
        self.rules.append(
            dict(
                copy.deepcopy(rule),
                ruleset_id=30419555,
                ruleset_source_type="Organization",
                ruleset_source="EffortlessMetrics",
            )
        )
        self.guard_row = dict(
            self.required[0],
            name=GUARD_JOB,
            workflow="Protected installer selection",
            link=f"https://github.com/{REPO}/actions/runs/20/job/32",
        )
        self.required.append(self.guard_row)
        self.all_checks.append(self.guard_row)
        url = f"https://api.github.com/repos/{REPO}/check-runs/32"
        self.installer_api = {
            "check-runs/32": dict(
                self.check,
                id=32,
                name=GUARD_JOB,
                url=url,
                check_suite={"id": 21},
                details_url=self.guard_row["link"],
            ),
            "actions/jobs/32": dict(
                self.job,
                id=32,
                run_id=20,
                run_attempt=1,
                name=GUARD_JOB,
                check_run_url=url,
                workflow_name="Protected installer selection",
            ),
            "actions/runs/20": dict(
                self.workflow,
                id=20,
                run_attempt=1,
                check_suite_id=21,
                path=GUARD_FILE,
                name="Protected installer selection",
                display_title="installer",
            ),
        }

    def transport(self, argv, **kwargs):
        self.calls.append(argv)
        self.exhausted |= self.quota_ends_at in argv
        if self.exhausted:
            # REST is refused from here on. GraphQL has a separate quota.
            if argv[:2] == ["gh", "api"] and "graphql" not in argv:
                self.assertEqual(argv[-1], "--include")
                return subprocess.CompletedProcess(argv, 1, stdout=self.spent(403, "core"), stderr="fixture-secret")
            if "scripts/ci/check-pr-semantic-review-currentness.py" in argv:
                return subprocess.CompletedProcess(argv, 2, stdout="{}", stderr="fixture-secret")
        if "scripts/ci/classify-pre-merge-status.py" in argv:
            # The status and advisory rule is the production owner, not a
            # green test double. It reads the live-shaped JSON over stdin.
            return RUN(argv, **kwargs)
        if argv[:3] == ["git", "merge-base", "--all"]:
            self.assertIn(argv[3], (MAIN, self.repo["ref"]["target"]["oid"]))
            self.assertEqual(argv[4:], [self.review["reviewed_head"]])
            return subprocess.CompletedProcess(argv, 0, stdout="\n".join(self.merge_bases) + "\n", stderr="")
        if argv[:3] == ["gh", "pr", "checks"]:
            self.assertEqual(argv[3:6], [str(N), "--repo", REPO])
            value = self.required if "--required" in argv else self.all_checks
        elif argv[:4] == ["gh", "api", "--hostname", "github.com"]:
            include = argv[-1] == "--include"  # subject reads also ask for headers
            argv = argv[:-1] if include else argv
            route = argv[4]
            if route == "graphql":
                query = argv[6]
                if "mutation" in query:
                    self.mutations.append(argv)
                    self.assertIn("enqueuePullRequest", query)
                    self.assertIn("expectedHeadOid: $head", query)
                    self.assertNotIn("jump", query)
                    self.assertEqual(argv[7:], ["-f", "pr=PR_7", "-f", f"head={H}"])
                    value = self.on_enqueue()
                else:
                    self.assertEqual(argv[7:], ["-F", f"n={N}"])
                    value = {"data": {"repository": self.repo}}
            elif route == "orgs/EffortlessMetrics/rulesets/30419555":
                self.assertEqual(len(argv), 5)
                value = self.guard
            else:
                self.assertTrue(route.startswith(f"repos/{REPO}/"))
                route = route.removeprefix(f"repos/{REPO}/")
                responses = {
                    **self.installer_api,
                    "rules/branches/main?per_page=100": self.rules,
                    "branches/main/protection": {"required_status_checks": self.classic},
                    "check-runs/29": self.check,
                    "actions/jobs/29": self.job,
                    "actions/runs/18": self.workflow,
                    REGISTRATION: self.registration,
                    ATTEMPT: self.attempt,
                    "collaborators/dev/permission": self.permission,
                    "pulls/7": self.member,
                }
                self.assertEqual(len(argv), 5)
                self.assertIn(route, responses)
                value = responses[route]
        elif "scripts/ci/check-pr-semantic-review-currentness.py" in argv:
            self.assertEqual(argv[-4:], [str(N), REPO, "--expected-head", H])
            value = self.review
        elif "scripts/ci/check-pr-review-convergence" in argv:
            self.assertEqual(argv[-2:], [str(N), REPO])
            value = self.native
        elif "scripts/reviews/threads" in argv:
            self.assertEqual(argv[-4:], [str(N), REPO, "--unresolved-only", "--json"])
            self.on_review()
            value = self.threads
        else:
            return self.fail(f"unexpected process {argv[:3]}")
        code = next((v for k, v in self.override_exit.items() if k in argv), 0)
        prefix = "OK native review\n" if value is self.native else ""
        if argv[:2] == ["gh", "api"] and include:
            extra = "".join(f"{line}\n" for line in self.headers.get(argv[4], ()))
            prefix = f"HTTP/2.0 {404 if code else 200} Reason\n{extra}\n"
        return subprocess.CompletedProcess(
            argv, code, stdout=prefix + json.dumps(value), stderr="fixture-secret" if code else ""
        )

    @staticmethod
    def spent(status, resource):
        return (
            f"HTTP/2.0 {status} Reason\nX-Github-Request-Id: AB12:34\nX-Ratelimit-Remaining: 0\n"
            f"X-Ratelimit-Reset: 1798320805\nX-Ratelimit-Resource: {resource}\n\nfixture-secret"
        )

    def invoke(self, *options, status=0, mutations=0, head=H):
        out, err = io.StringIO(), io.StringIO()
        self.calls.clear()
        self.mutations.clear()
        self.exhausted = False
        with (
            patch.object(request.subprocess, "run", side_effect=self.transport),
            contextlib.redirect_stdout(out),
            contextlib.redirect_stderr(err),
        ):
            code = request.main([str(N), "--expected-head", head, *options])
        self.assertEqual(code, status, err.getvalue())
        self.assertEqual(len(self.mutations), mutations)
        self.assertNotIn("fixture-secret", out.getvalue() + err.getvalue())
        if status:
            self.assertEqual(out.getvalue(), "")
            return err.getvalue()
        return json.loads(out.getvalue())

    def test_dry_run_is_default_and_accepts_an_exact_review_on_a_behind_branch(self):
        self.state["mergeStateStatus"] = "BEHIND"
        for args in ([], ["--dry-run"]):
            row = self.invoke(*args)
            self.assertEqual(row["status"], "DRY_RUN")
            self.assertEqual(row["admission"], {"run": 18, "job": 29, "attempt": 2})
            self.assertEqual(row["review"]["reviewed_head"], H)
            self.assertEqual(row["head"], H)

    def test_semantic_carry_forward_cannot_authorize_an_ordinary_queue_request(self):
        self.review.update(reviewed_head="e" * 40, carried_forward=True)
        for args in ([], ["--dry-run"], ["--enqueue"]):
            with self.subTest(args=args), patch.dict(self.state):
                self.assertIn("direct review", self.invoke(*args, status=1))
        self.assertEqual(self.review["classification"], "REVIEW_CURRENT")

    def test_review_anchor_must_be_the_unique_merge_base_not_the_reviewed_head(self):
        for bases in ([], ["e" * 40], ["f" * 40, "e" * 40]):
            with self.subTest(bases=bases):
                self.merge_bases = bases
                self.invoke("--enqueue", status=1)
        self.merge_bases = [H]
        self.review["merge_base"] = H
        self.review["subject_sha256"] = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        self.invoke("--enqueue", status=1)

    def test_unrelated_main_advance_can_keep_the_same_reviewed_range(self):
        self.on_review = lambda: self.repo["ref"]["target"].update(oid="c" * 40)
        self.assertEqual(self.invoke()["status"], "DRY_RUN")
        self.assertEqual(
            [cmd[3:] for cmd in self.calls if cmd[:3] == ["git", "merge-base", "--all"]],
            [[MAIN, H], ["c" * 40, H]],
        )

    def test_reviewed_range_uses_real_git_objects_and_accepts_only_the_cumulative_base(self):
        with tempfile.TemporaryDirectory() as folder, patch.object(request, "ROOT", Path(folder)):
            env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
            env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")

            def git(*args):
                return RUN(
                    ["git", *args],
                    cwd=folder,
                    text=True,
                    capture_output=True,
                    check=True,
                    env=env,
                ).stdout.strip()

            def commit(message):
                Path(folder, "source.txt").write_text(message)
                git("add", "--", "source.txt")
                git(
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.invalid",
                    "commit",
                    "-qm",
                    message,
                )
                return git("rev-parse", "HEAD")

            git("init", "-q")
            base = commit("start")
            partial = commit("first change")
            head = commit("last change")
            git("switch", "-q", "--detach", base)
            pr = {"mainOid": commit("independent base movement")}
            review = {"reviewed_head": head, "merge_base": base}
            request.review_range(pr, review)
            for wrong in (partial, head):
                with self.subTest(wrong=wrong), self.assertRaises(request.subject.Refused):
                    request.review_range(pr, dict(review, merge_base=wrong))

    def test_one_conditional_request_and_duplicate_readback(self):
        row = self.invoke("--enqueue", mutations=1)
        self.assertEqual(row["status"], "QUEUED")
        self.assertEqual(row["entry"]["id"], "MQE_123")
        self.state["mergeQueueEntry"].update(
            state="AWAITING_CHECKS", baseCommit={"oid": "b" * 40}, headCommit={"oid": "c" * 40}
        )
        duplicate = self.invoke("--enqueue")
        self.assertEqual(duplicate["status"], "ALREADY_QUEUED")
        self.assertEqual(duplicate["entry"]["group"], "c" * 40)
        self.assertEqual(len(self.calls), 1)

    def test_lost_response_is_reconciled_without_second_mutation(self):
        def lost():
            self.queue()
            raise subprocess.TimeoutExpired(["gh", "fixture-secret"], 10)

        self.on_enqueue = lost
        row = self.invoke("--enqueue", mutations=1)
        self.assertEqual((row["status"], row["entry"]["id"]), ("RECONCILED", "MQE_123"))

    def test_duplicate_appearing_during_checks_is_read_only(self):
        self.on_review = self.queue
        self.assertEqual(self.invoke("--enqueue")["status"], "ALREADY_QUEUED")

    def test_malformed_acknowledgement_still_reads_live_entry(self):
        def malformed():
            self.queue()
            return []

        self.on_enqueue = malformed
        self.assertEqual(self.invoke("--enqueue", mutations=1)["status"], "RECONCILED")

    def test_missing_readback_or_different_entry_never_becomes_success(self):
        self.on_enqueue = lambda: {"errors": [{"message": "fixture-secret"}]}
        self.assertIn("inspect the queue", self.invoke("--enqueue", status=2, mutations=1))

        def different():
            self.queue()
            return {"data": {"enqueuePullRequest": {"mergeQueueEntry": {"id": "other"}}}}

        self.on_enqueue = different
        self.invoke("--enqueue", status=2, mutations=1)

    def test_wrong_or_moving_head_and_already_queued_different_head(self):
        self.invoke("--enqueue", status=1, head="b" * 40)
        self.invoke("--enqueue", status=1, head="a" * 7)
        self.on_review = lambda: self.state.update(headRefOid="b" * 40)
        self.invoke("--enqueue", status=1)
        self.state["headRefOid"] = H
        self.queue()["pullRequest"]["headRefOid"] = "d" * 40
        self.invoke("--enqueue", status=1)

    def test_ineligible_metadata_and_conflicts(self):
        for fields in (
            {"isDraft": True},
            {"reviewDecision": "CHANGES_REQUESTED"},
            {"state": "CLOSED"},
            {"reviewRequests": {"totalCount": 1}},
            {"mergeable": "CONFLICTING"},
            {"mergeStateStatus": "UNKNOWN"},
            {"autoMergeRequest": {"enabledAt": "today"}},
            {"baseRefName": "other"},
            {"isMergeQueueEnabled": False},
            {"isInMergeQueue": True},
        ):
            with self.subTest(fields=fields), patch.dict(self.state, fields):
                self.invoke("--enqueue", status=1)
        self.member["title"] = "ci: temporary (#0000)"
        self.invoke("--enqueue", status=1)

    def test_legacy_inherited_classic_policy_and_changed_queue_block(self):
        self.rules.append(
            {
                "type": "required_status_checks",
                "parameters": {
                    "required_status_checks": [{"context": "ripr+ New Gap Gate", "integration_id": 15368}]
                },
            }
        )
        self.invoke("--enqueue", status=1)
        self.rules.pop()
        self.classic["contexts"] = ["stale"]
        self.invoke("--enqueue", status=1)
        self.classic["contexts"] = []
        for fields in (
            {"merge_method": "MERGE"},
            {"max_entries_to_build": 0},
            {"grouping_strategy": "HEADGREEN"},
        ):
            with self.subTest(fields=fields), patch.dict(self.rules[1]["parameters"], fields):
                self.invoke("--enqueue", status=1)
        self.rules[2]["parameters"]["required_status_checks"][0]["integration_id"] = -1
        self.invoke("--enqueue", status=1)

    def test_instrument_errors_are_not_approval(self):
        for key in (
            "SEMANTIC_REVIEW_TEST_FIXTURE",
            "CONVERGENCE_TEST_FIXTURE_DIR",
            "SEMANTIC_CURRENTNESS_BIN",
        ):
            with self.subTest(key=key), patch.dict(os.environ, {key: ""}):
                self.invoke("--enqueue", status=1)
                self.assertFalse(self.calls)
        for path in (
            "--required",
            "scripts/ci/check-pr-semantic-review-currentness.py",
            "scripts/ci/check-pr-review-convergence",
            "scripts/reviews/threads",
        ):
            with self.subTest(path=path), patch.dict(self.override_exit, {path: 1}):
                self.invoke("--enqueue", status=2)

    def test_quota_exhausted_at_any_rest_read_names_the_reset_and_never_enqueues(self):
        self.installer()
        self.invoke()
        rest = {argv[4] for argv in self.calls if argv[:2] == ["gh", "api"]} - {"graphql"}
        self.assertEqual(len(rest), 13)
        with patch.object(request.subject, "time", None):  # any wait would raise
            for route in sorted(rest):
                with self.subTest(route=route), patch.object(self, "quota_ends_at", route):
                    error = self.invoke("--enqueue", status=2)
                    self.assertIn("NOT_PROVEN: ", error)
                    self.assertIn("REST quota exhausted until 2026-12-26T21:33:25Z", error)
                    self.assertEqual(self.calls[-1][4], route)

    def test_review_helper_failure_names_the_quota_only_when_a_read_confirms_it(self):
        helper = "scripts/ci/check-pr-semantic-review-currentness.py"
        with patch.object(self, "quota_ends_at", helper):
            self.assertIn("quota exhausted until 2026-12-26T21:33:25Z", self.invoke("--enqueue", status=2))
        with patch.dict(self.override_exit, {helper: 2}):
            error = self.invoke("--enqueue", status=2)
            self.assertIn("semantic review currentness failed (exit 2)", error)
            self.assertNotIn("quota", error)

    def test_exhausted_graphql_quota_names_the_reset(self):
        response = subprocess.CompletedProcess([], 1, stdout=self.spent(200, "graphql"), stderr="fixture-secret")
        with patch.object(self, "transport", return_value=response) as transport:
            error = self.invoke("--enqueue", status=2)
        self.assertIn("graphql quota exhausted until 2026-12-26T21:33:25Z", error)
        self.assertEqual(transport.call_count, 1)

    def test_a_partial_rule_list_is_not_proven(self):
        route = f"repos/{REPO}/rules/branches/main?per_page=100"
        self.headers[route] = ['Link: <https://api.github.com/x?page=2>; rel="next"']
        self.assertIn("more pages", self.invoke("--enqueue", status=2))

    def test_stale_malformed_or_adverse_review_blocks(self):
        for fields in (
            {"current_head": "a" * 39},
            {"pr": 8},
            {"repo": "foreign/fork"},
            {"carried_forward": True},
            {"carried_forward": 0},
            {"reviewed_head": "e" * 40, "carried_forward": False},
            {"subject_sha256": "invalid"},
            {"acquisition_mode": "fixture"},
            {"classification": "CHANGES_REQUIRED"},
        ):
            with self.subTest(fields=fields), patch.dict(self.review, fields):
                self.invoke("--enqueue", status=1)
        self.permission["permission"] = "read"
        self.invoke("--enqueue", status=1)
        self.permission["permission"] = "admin"
        self.native["resolved_without_disposition"] = 1
        self.invoke("--enqueue", status=1)
        self.native["resolved_without_disposition"] = 0
        self.threads["unresolved_count"] = 1
        self.invoke("--enqueue", status=1)

    def test_real_check_requires_exact_source_job_attempt_and_app(self):
        for row, fields in (
            (self.workflow, {"path": ".github/workflows/other.yml"}),
            (self.workflow, {"event": "workflow_dispatch"}),
            (self.workflow, {"head_sha": "b" * 40}),
            (self.workflow, {"head_repository": {"id": 1}}),
            (self.workflow, {"display_title": f"Admission PR 8 @ {H}"}),
            (self.check, {"app": {"id": 1}}),
            (self.check, {"conclusion": "skipped"}),
            (self.job, {"run_attempt": 1}),
            (self.job, {"id": 30}),
            (self.job, {"runner_id": 0}),
            (self.job, {"status": "in_progress"}),
            (self.job, {"runner_id": True}),
        ):
            with self.subTest(fields=fields), patch.dict(row, fields):
                self.invoke("--enqueue", status=1)

    def test_selected_admission_requires_active_registration_and_one_hosted_attempt_job(self):
        listed = self.attempt["jobs"][0]
        for row, fields in (
            (self.check, {"completed_at": "2026-12-12T00:00:00Z"}),
            (self.workflow, {"workflow_id": 124}),
            (self.registration, {"id": 124}),
            (self.registration, {"path": ".github/workflows/other.yml"}),
            (self.registration, {"state": "disabled_manually"}),
            (self.attempt, {"total_count": 2}),
            (self.attempt, {"total_count": True}),
            (self.attempt, {"total_count": 2, "jobs": [listed, dict(listed, id=30)]}),
            (self.attempt, {"total_count": 0, "jobs": []}),
            (listed, {"id": 30}),
            (listed, {"run_id": 19}),
            (listed, {"run_attempt": 1}),
            (listed, {"name": "other"}),
            (listed, {"head_sha": MAIN}),
            (listed, {"status": "queued"}),
            (listed, {"conclusion": "cancelled"}),
            (listed, {"check_run_url": CHECK_URL + "9"}),
            (listed, {"runner_id": 101}),
        ):
            with self.subTest(fields=fields), patch.dict(row, fields), patch.dict(self.state):
                self.invoke("--enqueue", status=1)
        for fields in ({"runner_group_name": "Default"}, {"runner_group_id": 2}, {"labels": ["self-hosted"]}):
            with self.subTest(fields=fields), patch.dict(self.job, fields), patch.dict(listed, fields):
                self.invoke("--enqueue", status=1)

    def test_all_three_records_need_a_real_completion_time_before_enqueue(self):
        for stamp in (None, "", "not-a-time", "2026-12-12", "2026-11-31T13:01:22Z"):
            with (
                self.subTest(stamp=stamp),
                patch.dict(self.state),
                patch.dict(self.check, completed_at=stamp),
                patch.dict(self.job, completed_at=stamp),
                patch.dict(self.attempt["jobs"][0], completed_at=stamp),
            ):
                self.invoke("--enqueue", status=1)

    def test_unreadable_registration_or_attempt_is_not_proven(self):
        for path in (REGISTRATION, ATTEMPT):
            with self.subTest(path=path), patch.dict(self.override_exit, {f"repos/{REPO}/{path}": 1}):
                self.assertIn("NOT_PROVEN", self.invoke("--enqueue", status=2))
        for row, field in (
            (self.registration, "id"),
            (self.workflow, "workflow_id"),
            (self.attempt, "total_count"),
            (self.attempt["jobs"][0], "run_attempt"),
        ):
            with self.subTest(field=field), patch.dict(row):
                del row[field]
                self.assertIn("NOT_PROVEN", self.invoke("--enqueue", status=2))

    def test_same_link_registration_or_attempt_drift_during_review_blocks_enqueue(self):
        for row, fields in ((self.registration, {"id": 124}), (self.attempt, {"jobs": []})):
            with self.subTest(fields=fields), patch.dict(row), patch.dict(self.state):
                self.on_review = lambda: row.update(fields)
                self.invoke("--enqueue", status=1)

    def test_recheck_catches_changed_rules_check_or_metadata(self):
        self.on_review = lambda: self.rules.pop()
        self.invoke("--enqueue", status=1)
        self.rules.append(
            {
                "type": "required_status_checks",
                "parameters": {"required_status_checks": [{"context": RESULT, "integration_id": 15368}]},
            }
        )
        self.on_review = lambda: self.member.update(title="valid edit (#42)")
        self.invoke("--enqueue", status=1)
        self.on_review = lambda: self.required[0].update(link=CHECK_LINK + "-other")
        self.invoke("--enqueue", status=1)

    def test_unrelated_extra_job_is_not_an_installer_guard(self):
        extra = {
            "name": "Installation hold",
            "link": "https://example.invalid/installation",
            "bucket": "pass",
            "state": "SUCCESS",
            "workflow": "Installer",
        }
        self.required.append(extra)
        self.all_checks.append(extra)
        self.invoke("--enqueue", status=1)
        self.rules.append({"type": "workflows", "parameters": {"workflows": [{"path": "installer.yml"}]}})
        self.invoke("--enqueue", status=1)
        extra.update(bucket="skipping", state="SKIPPED")
        self.invoke("--enqueue", status=1)

    def test_installer_branch_needs_active_exact_pinned_rule_without_bypass(self):
        self.installer()
        for record, fields in (
            (self.guard, {"enforcement": "disabled"}),
            (self.guard, {"bypass_actors": [{"actor_type": "Team"}]}),
            (self.guard, {"source": "other"}),
            (self.guard, {"conditions": {}}),
            (self.guard, {"rules": []}),
            (self.rules[-1], {"ruleset_id": 1}),
            (self.rules[-1], {"ruleset_source_type": "Repository"}),
            (self.rules[-1]["parameters"], {"workflows": []}),
        ):
            with self.subTest(fields=fields), patch.dict(record, fields):
                self.invoke("--enqueue", status=1)
        for rule in (self.guard["rules"][0], self.rules[-1]):
            for wrong in ({"sha": H}, {"path": "other.yml"}, {"repository_id": 77}):
                with self.subTest(wrong=wrong), patch.dict(rule["parameters"]["workflows"][0], wrong):
                    self.invoke("--enqueue", status=1)
        del self.guard["bypass_actors"]
        self.invoke("--enqueue", status=1)
        self.guard["bypass_actors"] = []
        with patch.dict(self.state, headRefName="other"):
            self.invoke("--enqueue", status=1)
        self.rules.pop()
        self.required.pop()
        self.all_checks.pop()
        self.invoke("--enqueue", status=1)

    def test_guard_requires_one_real_success_even_when_required_view_omits_workflow(self):
        self.installer()
        row = self.invoke()
        self.assertEqual(row["installer"]["run"], 20)
        self.assertEqual(row["installer"]["job"], 32)
        self.required.pop()
        self.assertEqual(self.invoke()["status"], "DRY_RUN")
        for verdict in ("SKIPPED", "CANCELLED", "NEUTRAL", "FAILURE"):
            with self.subTest(verdict=verdict), patch.dict(self.guard_row, state=verdict):
                self.invoke("--enqueue", status=1)
        self.all_checks.append(self.guard_row)
        self.invoke("--enqueue", status=1)
        self.all_checks = self.all_checks[:1]
        self.invoke("--enqueue", status=1)

    def test_guard_rechecks_organization_authority_and_installer_base_before_mutation(self):
        self.installer()
        self.on_review = lambda: self.guard.update(enforcement="disabled")
        self.invoke("--enqueue", status=1)
        self.guard.update(enforcement="active")
        self.on_review = lambda: self.repo["ref"]["target"].update(oid="d" * 40)
        self.invoke("--enqueue", status=1)

    def test_installer_requires_direct_review_even_for_equivalent_subjects(self):
        self.installer()
        self.review.update(reviewed_head="e" * 40, carried_forward=True)
        # A required workflow can be absent from gh's named check projection.
        for projected in (True, False):
            if not projected:
                self.required.remove(self.guard_row)
            for mode in ("--dry-run", "--enqueue"):
                with self.subTest(projected=projected, mode=mode), patch.dict(self.state):
                    self.invoke(mode, status=1)

    def test_installation_checks_do_not_prevent_one_protected_enqueue(self):
        self.installer()
        answer = self.invoke("--enqueue", mutations=1)
        self.assertEqual(answer["status"], "QUEUED")
        self.assertEqual(
            answer["installer"],
            {
                "ruleset": 30419555,
                "source": GUARD,
                "run": 20,
                "attempt": 1,
                "job": 32,
            },
        )

    def test_guard_rejects_wrong_pr_run_source_check_attempt_and_late_drift(self):
        self.installer()
        for target, fields in (
            ("check-runs/32", {"app": {"id": 91}}),
            ("check-runs/32", {"conclusion": "skipped"}),
            ("actions/jobs/32", {"head_sha": "c" * 40}),
            ("actions/jobs/32", {"run_id": 18}),
            ("actions/jobs/32", {"runner_id": 0}),
            ("actions/runs/20", {"path": ".github/workflows/native-queue.yml"}),
            ("actions/runs/20", {"head_branch": "other"}),
            ("actions/runs/20", {"event": "workflow_dispatch"}),
            ("actions/runs/20", {"head_repository": {"id": 77}}),
        ):
            with self.subTest(target=target, fields=fields), patch.dict(self.installer_api[target], fields):
                self.invoke("--enqueue", status=1)
        run, job = self.installer_api["actions/runs/20"], self.installer_api["actions/jobs/32"]
        with patch.dict(run, run_attempt=2), patch.dict(job, run_attempt=2):
            self.invoke("--enqueue", status=1)
        self.on_review = lambda: job.update(conclusion="cancelled")
        self.invoke("--enqueue", status=1)

    def test_real_advisory_classifier_requires_evidence_on_exact_head(self):
        self.state["mergeStateStatus"] = "UNSTABLE"
        self.all_checks.append(
            {
                "name": "advisory",
                "link": "https://example.invalid/check",
                "bucket": "fail",
                "state": "FAILURE",
                "workflow": "Other",
            }
        )
        self.assertIn("classification", self.invoke("--enqueue", status=2))
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "evidence.json"
            doc = {
                "headRefOid": "b" * 40,
                "advisories": [
                    {
                        "name": "advisory",
                        "link": "https://example.invalid/check",
                        "classification": "environment",
                        "discriminator": "outage",
                        "evidenceUrl": "https://example.invalid/incident",
                    }
                ],
            }
            with patch.dict(os.environ, {"PRE_MERGE_ADVISORY_EVIDENCE": str(path)}):
                path.write_text(json.dumps(doc), encoding="utf-8")
                self.invoke("--enqueue", status=2)
                doc["headRefOid"] = H
                path.write_text(json.dumps(doc), encoding="utf-8")
                self.assertEqual(self.invoke()["status"], "DRY_RUN")

    def test_new_red_advisory_during_review_stops_request(self):
        self.on_review = lambda: self.all_checks.append(
            {
                "name": "advisory",
                "link": "https://example.invalid",
                "bucket": "fail",
                "state": "FAILURE",
                "workflow": "Other",
            }
        )
        self.assertIn("classification", self.invoke("--enqueue", status=2))


if __name__ == "__main__":
    unittest.main()
