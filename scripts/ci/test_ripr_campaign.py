"""Exercise the weekly producer step with hostile and absent analyzer output."""

from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import yaml

from scripts.ci import ripr_campaign_status as status


ROOT = Path(__file__).resolve().parents[2]
SUBJECT = "b" * 40
NOW = datetime(2026, 12, 24, tzinfo=timezone.utc)


def receipt(active=0):
    return {
        "schema_version": 2, "kind": "ripr_plus_baseline", "head": SUBJECT, "root": ".",
        "suppressions": {"invalid_patterns": []},
        "counts": {
            "suppressed_exposure_gaps": 4, "suppressed_test_efficiency_findings": 1,
            "unsuppressed_exposure_gaps": active, "unsuppressed_test_efficiency_findings": 0,
        },
        "active_unresolved": active, "unresolved": active, "suppressed_unresolved": 5,
    }


class CampaignTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        text = (ROOT / ".github/workflows/ripr.yml").read_text(encoding="utf-8")
        cls.workflow = yaml.load(text, Loader=yaml.BaseLoader)
        cls.scan = cls.workflow["jobs"]["seed-cache"]
        cls.command, = [step["run"] for step in cls.scan["steps"] if step.get("id") == "analysis"]

    def test_one_bounded_scan_no_automatic_diff_or_badge_rebuild(self):
        self.assertEqual(self.workflow["on"]["schedule"], [{"cron": "23 11 * * 1"}])
        self.assertEqual(self.scan["timeout-minutes"], "90")
        self.assertIn("'campaign'", self.workflow["concurrency"]["group"])
        self.assertEqual(self.workflow["concurrency"]["cancel-in-progress"], "false")
        self.assertIn("RIPR campaign", self.workflow["run-name"])
        self.assertEqual(self.scan["steps"][0]["with"]["ref"], "${{ github.sha }}")
        self.assertEqual(self.command.count("cargo xtask ripr-plus"), 1)
        router = self.workflow["jobs"]["route-ripr"]
        self.assertIn("github.event_name != 'schedule'", router["if"])
        self.assertIn("inputs.seed_cache != true", router["if"])
        self.assertIn("github.event_name == 'workflow_dispatch'", self.workflow["jobs"]["ripr"]["if"])
        upload, = [s for s in self.scan["steps"] if s.get("uses", "").startswith("actions/upload-artifact@")]
        self.assertEqual(upload["with"]["retention-days"], "30")
        self.assertEqual(upload["with"]["if-no-files-found"], "error")
        self.assertEqual(upload["with"]["name"],
                         "ripr-campaign-${{ github.run_attempt }}-${{ github.sha }}-${{ steps.analysis.outputs.outcome }}")
        badge = (ROOT / ".github/workflows/badge-endpoints.yml").read_text(encoding="utf-8")
        self.assertEqual(badge.count("github.event.workflow_run.event == 'schedule'"), 2)
        self.assertIn("ripr-campaign-$PRODUCER_ATTEMPT-$SOURCE_SHA-", badge)
        self.assertNotIn("workflow_run.event == 'push'", badge)

    def run_scan(self, packet, *, result=None, head=SUBJECT, suppressed=True, fail=False):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name, script in {
                "git": 'test "$*" = "rev-parse HEAD" || exit 50\necho "$HEAD"',
                "cargo": """
test "$*" = "xtask ripr-plus --receipt target/receipts/quality/ripr-plus.json" || exit 51
if [ -n "$PACKET" ]; then printf '%s' "$PACKET" > "$4"; fi
exit "$STATUS"
""",
            }.items():
                (root / name).write_text("#!/bin/bash\n" + script + "\n")
                (root / name).chmod(0o755)
            artifacts = root / "target/receipts/quality"
            artifacts.mkdir(parents=True)
            # A warm runner must never make a missing result appear fresh.
            (artifacts / "ripr-plus.json").write_text(json.dumps(receipt()))
            (artifacts / "ripr-badge-producer.json").write_text("{}")
            if suppressed:
                (root / "policy").mkdir()
                (root / "policy/ripr-suppressions.toml").write_text("# policy\n")
            env = dict(PATH=str(root) + os.pathsep + os.environ["PATH"], HEAD=head,
                       GITHUB_SHA=SUBJECT, RIPR_VERSION=self.scan["env"]["RIPR_VERSION"],
                       GITHUB_OUTPUT=str(root / "output"), GITHUB_STEP_SUMMARY=str(root / "summary"),
                       PACKET=packet, STATUS="1" if fail else "0")
            run = subprocess.run(["bash", "-c", self.command], cwd=root, env=env,
                                 capture_output=True, text=True, timeout=5)
            if result is None:
                self.assertNotEqual(run.returncode, 0, run)
                self.assertFalse((root / "output").exists(), run)
                return
            self.assertEqual(run.returncode, 0, run)
            self.assertEqual((root / "output").read_text().strip(), f"outcome={result}")
            self.assertIn(SUBJECT, (root / "summary").read_text())
            producer = json.loads((artifacts / "ripr-badge-producer.json").read_bytes())
            self.assertEqual(producer["head"], SUBJECT)
            self.assertEqual(producer["ripr_version"], env["RIPR_VERSION"])
            self.assertEqual("::warning::" in run.stdout, result == "findings")

    def test_clean_and_actionable_findings_are_different_completed_results(self):
        self.run_scan(json.dumps(receipt()), result="clean")
        self.run_scan(json.dumps(receipt(2)), result="findings")

    def test_missing_input_or_stale_failed_instrument_cannot_certify_zero(self):
        good = json.dumps(receipt())
        self.run_scan(good, head="c" * 40)
        self.run_scan(good, suppressed=False)
        self.run_scan(good, fail=True)
        for bad in ["", "{", "{}", good + "\n" + good,
                    json.dumps({**receipt(), "head": "c" * 40}),
                    json.dumps({**receipt(), "counts": {}}),
                    json.dumps({**receipt(), "suppressions": {"invalid_patterns": ["bad"]}}),
                    json.dumps({**receipt(), "suppressed_unresolved": 4}),
                    json.dumps(receipt(-1)), json.dumps(receipt(0.25))]:
            with self.subTest(bad=bad[:48]):
                self.run_scan(bad)


class FreshnessTests(unittest.TestCase):
    def subject(self, age, **changes):
        sha = f"{age:040x}"
        return dict(id=age, head_sha=sha, head_branch="main", event="schedule",
                    display_title=f"RIPR campaign {sha}", html_url=f"https://example.invalid/{age}",
                    created_at=(NOW - timedelta(days=age)).isoformat(),
                    run_attempt=1, status="completed", conclusion="success") | changes

    def evidence(self, age):
        outcome = "clean" if age >= 3 else "findings"
        return [dict(name=f"ripr-campaign-1-{age:040x}-{outcome}", expired=False)]

    def test_newest_requested_completed_and_clean_are_independent(self):
        runs = [self.subject(0, display_title="RIPR diagnostic"), self.subject(2), self.subject(3)]
        result = status.report(runs, self.evidence, NOW)
        self.assertEqual(result["status"], "findings")
        for changes in [dict(conclusion="failure"), dict(conclusion=None, status="in_progress"),
                        dict(run_attempt=2), dict(conclusion="cancelled")]:
            result = status.report(runs + [self.subject(1, **changes)], self.evidence, NOW)
            self.assertEqual(result["status"], "NOT_PROVEN")
            self.assertEqual(result["newest_requested"]["run"], 1)
            self.assertEqual(result["newest_completed"]["run"], 2)
            self.assertEqual(result["newest_clean"]["run"], 3)

    def test_stale_expired_duplicate_and_missing_artifacts_never_count_as_current(self):
        self.assertEqual(status.report([self.subject(3)], self.evidence, NOW)["status"], "clean")
        self.assertEqual(status.report([self.subject(9)], self.evidence, NOW)["status"], "NOT_PROVEN")
        for artifacts in [[], self.evidence(3) * 2, self.evidence(5),
                          [self.evidence(3)[0] | {"expired": True}]]:
            result = status.report([self.subject(3)], lambda _: artifacts, NOW)
            self.assertEqual(result["status"], "NOT_PROVEN")
            self.assertIsNone(result["newest_completed"])
            self.assertIsNone(result["newest_clean"])

    def test_truncated_api_denominator_is_rejected(self):
        with patch.object(subprocess, "check_output", return_value='[{"total_count":2,"artifacts":[]}]'):
            with self.assertRaises(ValueError):
                status.collection("fixture", "artifacts")


if __name__ == "__main__":
    unittest.main()
