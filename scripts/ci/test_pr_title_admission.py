#!/usr/bin/env python3
"""Native #18255 source routing and proof reachability controls.

The JavaScript predicate is exercised by test_merge_group_title_workflow.js.
The existing test_generated_pr_metadata_dispatch owner executes both Bash callers.
These tests do not create PRs, publish checks or establish live registration.
"""
from __future__ import annotations

from pathlib import Path
import tomllib
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[2]
PR_WORKFLOW = ".github/workflows/pr-title-check.yml"
G_WORKFLOW = ".github/workflows/merge-group-title-check.yml"
ACTIVITIES = {
    "opened", "edited", "reopened", "synchronize", "labeled", "unlabeled",
    "ready_for_review", "converted_to_draft",
}


def workflow(path: str) -> dict:
    return yaml.safe_load((ROOT / path).read_text(encoding="utf-8"))


def events(value: dict) -> dict:
    # PyYAML's YAML 1.1 spelling of `on` is True.
    return value.get("on", value.get(True))


class PrTitleAdmissionTests(unittest.TestCase):
    def test_one_native_read_only_pr_job_refreshes_every_predicate_activity(self) -> None:
        source = workflow(PR_WORKFLOW)
        self.assertEqual(set(events(source)), {"pull_request"})
        self.assertEqual(set(events(source)["pull_request"]), {"types"})
        self.assertEqual(set(events(source)["pull_request"]["types"]), ACTIVITIES)
        self.assertEqual(source["permissions"], {"pull-requests": "read", "issues": "read"})
        self.assertEqual(set(source["jobs"]), {"validate-title"})
        job = source["jobs"]["validate-title"]
        self.assertNotIn("if", job)
        self.assertEqual(job["name"], "validate-title")
        self.assertEqual(job["runs-on"], "ubuntu-24.04")
        self.assertEqual(job["timeout-minutes"], 5)
        self.assertEqual(len(job["steps"]), 1, "no checkout or product step joins admission")
        self.assertEqual(job["steps"][0]["uses"],
                         "actions/github-script@3a2844b7e9c422d3c10d287c895573f7108da1b3")
        self.assertNotIn("run", job["steps"][0])
        self.assertEqual(source["concurrency"]["group"],
                         "${{ github.workflow }}-pr-${{ github.event.pull_request.number }}")
        self.assertIs(source["concurrency"]["cancel-in-progress"], True)

    def test_required_producer_and_governance_keep_the_same_name_and_app_per_event(self) -> None:
        policy = tomllib.loads((ROOT / ".ci/policies/required-checks.toml").read_text())
        for collection in ("check", "checks"):
            rows = [row for row in policy[collection] if row["name"] == "validate-title"]
            self.assertEqual(len(rows), 2)
            self.assertEqual({row["workflow"]: row["events"] for row in rows},
                             {PR_WORKFLOW: ["pull_request"], G_WORKFLOW: ["merge_group"]})
            self.assertTrue(all(row["required"] for row in rows))
            if collection == "checks":
                self.assertTrue(all(row["ruleset_integration_id"] == 15368 for row in rows))
                self.assertTrue(all(row["job"] == "validate-title" for row in rows))
            else:
                pr = next(row for row in rows if row["workflow"] == PR_WORKFLOW)
                self.assertEqual({e["clause"] for e in pr["exemption"]},
                                 {"event-aware-concurrency", "no-label-triggers"})
        self.assertEqual(set(events(workflow(G_WORKFLOW))), {"merge_group"})

    def test_lane_inventory_describes_format_only_and_the_native_event(self) -> None:
        policy = tomllib.loads((ROOT / "policy/ci-lane-whitelist.toml").read_text())
        lane = next(row for row in policy["lane"] if row["id"] == "pr_title_check")
        self.assertEqual(lane["allowed_triggers"], ["pull_request"])
        self.assertIn("does not prove a real-issue merge backstop", lane["proof_obligation"])

    def test_ci_self_tests_execute_native_title_and_caller_proof(self) -> None:
        source = workflow(".github/workflows/ci-gate-self-tests.yml")
        paths = set(events(source)["pull_request"]["paths"])
        for path in (PR_WORKFLOW, G_WORKFLOW, "scripts/ci/test_merge_group_title_workflow.js",
                     "scripts/ci/test_pr_title_admission.py", "policy/ci-lane-whitelist.toml",
                     "scripts/ci/test_generated_pr_metadata_dispatch.py"):
            self.assertIn(path, paths)
        commands = [step.get("run", "") for job in source["jobs"].values()
                    for step in job.get("steps", [])]
        self.assertTrue(any("scripts.ci.test_pr_title_admission" in run for run in commands))
        self.assertTrue(any("scripts.ci.test_generated_pr_metadata_dispatch" in run
                            for run in commands))
        self.assertIn("node --test scripts/ci/test_merge_group_title_workflow.js", commands)

    def test_pr_template_does_not_promise_removed_feedback_or_an_installed_backstop(self) -> None:
        template = (ROOT / ".github/PULL_REQUEST_TEMPLATE.md").read_text()
        self.assertIn("does not write labels or comments", template)
        self.assertIn("real-issue merge backstop remains unresolved", template)
        self.assertNotIn("flags the PR with needs-issue-link", template)


if __name__ == "__main__":
    unittest.main()
