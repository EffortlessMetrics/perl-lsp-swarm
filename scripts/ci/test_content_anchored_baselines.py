"""Offline step-status contract for the manual baseline lane (#18642).

Model only the conditions used here. No runner or Rust verdict is implied.
"""
from pathlib import Path
import unittest

import yaml


WORKFLOW = Path(__file__).resolve().parents[2] / ".github/workflows/content-anchored-baselines.yml"
AFTER_LEDGER = (
    "${{ !cancelled() && (steps.ledger.outcome == 'success' || "
    "steps.ledger.outcome == 'failure') }}"
)


class BaselineVerdicts(unittest.TestCase):
    def setUp(self):
        workflow = yaml.load(WORKFLOW.read_text(encoding="utf-8"), Loader=yaml.BaseLoader)
        job = workflow["jobs"]["measure"]
        self.assertNotIn("continue-on-error", job)
        ledger, audit = job["steps"][-2:]
        self.assertEqual(ledger["run"], "cargo run -q -p xtask --locked -- kwalitee-inventory --check")
        self.assertEqual(audit["run"], "cargo test -p xtask --lib --locked ast_v2_lifecycle_audit")
        self.assertNotEqual(ledger["name"], audit["name"])
        self.assertNotIn("if", ledger)
        self.assertNotIn("continue-on-error", ledger)
        self.assertNotIn("continue-on-error", audit)
        self.condition = audit.get("if", "success()")
        if self.condition == AFTER_LEDGER:
            self.assertEqual(ledger["id"], "ledger")

    def audit_runs(self, ledger, cancelled=False):
        if self.condition == "success()":
            return not cancelled and ledger == "success"
        self.assertEqual(self.condition, AFTER_LEDGER)
        return not cancelled and ledger in ("success", "failure")

    def test_independent_verdicts(self):
        for ledger, audit, expected_job in (
            ("success", "success", "success"),
            ("success", "failure", "failure"),
            ("failure", "success", "failure"),
            ("failure", "failure", "failure"),
        ):
            with self.subTest(ledger=ledger, audit=audit):
                observed = audit if self.audit_runs(ledger) else "skipped"
                self.assertEqual(observed, audit)
                job = "failure" if "failure" in (ledger, observed) else "success"
                self.assertEqual(job, expected_job)

    def test_cancelled_or_setup_failed(self):
        self.assertFalse(self.audit_runs("success", cancelled=True))
        self.assertFalse(self.audit_runs("failure", cancelled=True))
        self.assertFalse(self.audit_runs("skipped"))
