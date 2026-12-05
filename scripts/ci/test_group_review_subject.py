"""Replay protected native member routing and receipt boundaries."""
from contextlib import chdir
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import yaml

from scripts.ci import group_review_subject as review
from scripts.ci.test_native_group_members import B, G, H, Fixture


ROOT = Path(__file__).resolve().parents[2]


class ReviewSubject(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.api = Fixture()
        self.api.rows[review.PREFIX + "/branches/main"] = {"protected": True, "commit": {"sha": B}}
        self.pr = self.api.rows[review.PREFIX + "/pulls/19295"]
        self.pr.update(title="Review #1", body="Closes #17", updated_at="2026-12-01T12:00:00Z")
        event = self.root / "event"
        event.write_text(json.dumps(self.api.event))
        self.env = {**self.api.env, "RUNNER_TEMP": tmp.name, "GITHUB_EVENT_PATH": str(event),
                    "GITHUB_OUTPUT": str(self.root / "output")}

    def run_step(self, mode):
        with patch.object(review, "GroupReader", return_value=self.api), patch.dict(os.environ, self.env), chdir(self.root):
            review.main(mode)

    def begin(self):
        self.run_step("resolve")
        outputs = dict(line.split("=", 1) for line in (self.root / "output").read_text().splitlines())
        self.assertEqual(outputs["head"], H)
        self.assertEqual(outputs["subject"], f"{B}:{G}:43158183620:1")
        self.env.update(MEMBER_NUMBER=outputs["number"], MEMBER_HEAD=H, MEMBER_SUBJECT=outputs["subject"])
        self.run_step("begin")
        return json.loads((self.root / "native-review-member.json").read_bytes())

    def test_live_advisory_snapshot_and_locator(self):
        record = self.begin()
        locator = json.loads((self.root / "native-semantic-locator.json").read_bytes())
        self.assertEqual(locator["pull_request"], {"number": 19295, "head": {"sha": H},
                                                  "base": {"repo": {"full_name": review.REPO}}})
        report = {"repository": review.REPO, "pull_request_number": 19295, "subject_snapshot": record["snapshot"]}
        path = self.root / "scc-report.json"
        path.write_text(json.dumps(report))
        self.run_step("finish-semantic")
        report["subject_snapshot"]["head_sha"] = B
        path.write_text(json.dumps(report))
        with self.assertRaisesRegex(ValueError, "different live"):
            self.run_step("finish-semantic")

    def test_authority_neutral_boundary_and_source_mismatch(self):
        self.begin()
        path = self.root / "target/receipts/authority-transfer-review.json"
        path.parent.mkdir(parents=True)
        report = {"schema_version": "authority-transfer-review.v1", "repository": review.REPO, "pr_number": 19295,
                  "base_sha": B, "evaluated_head_sha": H, "result": "NOT_PROVEN_GITHUB"}
        path.write_text(json.dumps(report))
        self.run_step("finish-authority")
        report["evaluated_head_sha"] = G
        path.write_text(json.dumps(report))
        with self.assertRaisesRegex(ValueError, "different review subject"):
            self.run_step("finish-authority")

    def test_missing_replaced_or_unprotected_member_refuses(self):
        self.begin()
        self.api.rows[review.PREFIX + "/branches/main"]["protected"] = False
        with self.assertRaisesRegex(ValueError, "protected"):
            self.run_step("resolve")
        self.api.rows[review.PREFIX + "/branches/main"]["protected"] = True
        self.env["MEMBER_HEAD"] = B
        with self.assertRaisesRegex(ValueError, "stale inherited"):
            self.run_step("begin")
        self.env["MEMBER_HEAD"] = H
        self.pr["title"] += " changed"
        with self.assertRaisesRegex(ValueError, "changed during review"):
            self.run_step("finish-semantic")

    def test_native_callers_and_admission_are_read_only(self):
        workflows = ROOT / ".github/workflows"
        caller = yaml.safe_load((workflows / "ci-group.yml").read_bytes())["jobs"]
        for name in ("authority-transfer-review", "semantic-close-containment"):
            leaf = yaml.safe_load((workflows / (name + ".yml")).read_bytes())
            self.assertEqual(set(leaf[True]), {"workflow_call", "workflow_dispatch"})
            self.assertEqual(caller[name]["needs"], "review-member")
            self.assertEqual(caller[name]["uses"], "./.github/workflows/" + name + ".yml")
            for arg in ("number", "head", "subject"):
                self.assertEqual(caller[name]["with"][arg], "${{ needs.review-member.outputs." + arg + " }}")
            job, = leaf["jobs"].values()
            self.assertTrue(all(value == "read" for value in job["permissions"].values()))
            for step in job["steps"]:
                if step.get("uses", "").startswith("actions/checkout@"):
                    self.assertEqual(step["with"]["ref"], "${{ github.event.merge_group.base_sha || github.sha }}")
                    self.assertFalse(step["with"]["persist-credentials"])
        ratchet = yaml.safe_load((workflows / "workflow-security-ratchet.yml").read_bytes())
        self.assertNotIn("pull_request_target", ratchet[True])
        admission = yaml.safe_load((workflows / "queue-admission-request.yml").read_bytes())
        self.assertEqual(admission[True]["pull_request_target"]["types"], ["labeled"])


    def test_every_installed_target_subscription_is_explicit_admission(self):
        subscriptions = {}
        for path in (ROOT / ".github/workflows").glob("*.y*ml"):
            events = yaml.safe_load(path.read_bytes()).get(True, {})
            if "pull_request_target" in events:
                subscriptions[path.name] = events["pull_request_target"]
        self.assertEqual(subscriptions, {"queue-admission-request.yml":
                                        {"branches": ["main"], "types": ["labeled"]}})
