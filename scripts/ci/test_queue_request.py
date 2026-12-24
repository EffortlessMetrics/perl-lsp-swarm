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
            "pullRequest": self.state,
        }
        self.member = {
            "number": N,
            "head": {"sha": H, "repo": {"id": 310}},
            "state": "open",
            "base": {"ref": "main", "repo": {"id": REPO_ID}},
            "draft": False,
            "title": "ci: install native checks (#17900)",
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
        success = {"head_sha": H, "conclusion": "success", "status": "completed"}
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
            success, name=RESULT, id=29, run_id=18, run_attempt=2, runner_id=100, check_run_url=CHECK_URL
        )
        self.workflow = dict(
            success,
            id=18,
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

    def transport(self, argv, **kwargs):
        self.calls.append(argv)
        if "scripts/ci/classify-pre-merge-status.py" in argv:
            # The status and advisory rule is the production owner, not a
            # green test double. It reads the live-shaped JSON over stdin.
            return RUN(argv, **kwargs)
        if argv[:3] == ["gh", "pr", "checks"]:
            self.assertEqual(argv[3:6], [str(N), "--repo", REPO])
            value = self.required if "--required" in argv else self.all_checks
        elif argv[:4] == ["gh", "api", "--hostname", "github.com"]:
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
            else:
                self.assertTrue(route.startswith(f"repos/{REPO}/"))
                route = route.removeprefix(f"repos/{REPO}/")
                responses = {
                    "rules/branches/main?per_page=100": [self.rules[:1], self.rules[1:]],
                    "branches/main/protection": {"required_status_checks": self.classic},
                    "check-runs/29": self.check,
                    "actions/jobs/29": self.job,
                    "actions/runs/18": self.workflow,
                    "collaborators/dev/permission": self.permission,
                    "pulls/7": self.member,
                }
                if route.startswith("rules/"):
                    self.assertEqual(argv[5:], ["--paginate", "--slurp"])
                else:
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
        return subprocess.CompletedProcess(
            argv, code, stdout=prefix + json.dumps(value), stderr="fixture-secret" if code else ""
        )

    def invoke(self, *options, status=0, mutations=0, head=H):
        out, err = io.StringIO(), io.StringIO()
        self.calls.clear()
        self.mutations.clear()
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

    def test_dry_run_is_default_and_respects_semantic_carry_forward(self):
        self.state["mergeStateStatus"] = "BEHIND"
        self.review["reviewed_head"] = "e" * 40
        self.review["carried_forward"] = True
        for args in ([], ["--dry-run"]):
            row = self.invoke(*args)
            self.assertEqual(row["status"], "DRY_RUN")
            self.assertEqual(row["admission"], {"run": 18, "job": 29, "attempt": 2})
            self.assertEqual(row["review"]["reviewed_head"], "e" * 40)
            self.assertEqual(row["head"], H)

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

    def test_stale_malformed_or_adverse_review_blocks(self):
        for fields in (
            {"current_head": "a" * 39},
            {"pr": 8},
            {"repo": "foreign/fork"},
            {"carried_forward": True},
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

    def test_supplementary_installer_workflow_must_also_pass(self):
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
        self.assertEqual(self.invoke()["status"], "DRY_RUN")
        extra.update(bucket="skipping", state="SKIPPED")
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
