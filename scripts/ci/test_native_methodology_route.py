"""Check the entry-point choice for live methodology policy on a native main group."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

import yaml


ROOT = Path(__file__).resolve().parents[2]


class MethodologyRoute(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.wf = yaml.safe_load((ROOT / ".github/workflows/methodology-gate.yml").read_bytes())
        cls.job = cls.wf["jobs"]["methodology-gate"]
        cls.steps = {step["name"]: step for step in cls.job["steps"]}

    def test_group_snapshot_is_bound_before_and_after_policy(self):
        self.assertEqual(self.wf[True]["pull_request"]["branches-ignore"], ["main"])
        self.assertIn("github.workflow == 'Merge Queue Title Check'", self.job["if"])
        self.assertEqual(set(self.wf[True]["workflow_call"]["inputs"]),
                         {"member_number", "member_head", "group_subject", "member_metadata_sha256"})
        self.assertGreaterEqual(self.steps["Checkout"]["with"]["fetch-depth"], 2)
        capture = self.steps["Capture the live native member"]
        guard = self.steps["Recheck the native member before publishing"]
        self.assertEqual(capture["env"], guard["env"])
        self.assertIn("inputs.member_metadata_sha256", capture["env"]["MEMBER_METADATA_SHA256"])
        self.assertTrue(capture["run"].endswith("capture_group_advisory_member.sh capture"))
        self.assertTrue(guard["run"].endswith("capture_group_advisory_member.sh recheck"))
        self.assertIn("steps.recheck.outcome == 'success'", self.steps["Upload methodology receipt"]["if"])
        self.assertLess(list(self.steps).index(capture["name"]), list(self.steps).index(guard["name"]))

    def test_actual_workflow_shell_selects_appropriate_policy_input(self):
        step = self.steps["Run methodology gate (advisory)"]
        with tempfile.TemporaryDirectory() as tmp:
            shim = Path(tmp, "cargo")
            shim.write_text('#!/bin/sh\nprintf "%s\\n" "$@"\n')
            shim.chmod(0o755)
            env = dict(os.environ, RUNNER_TEMP=tmp, GITHUB_EVENT_PATH=str(Path(tmp, "event")),
                       PR_NUMBER="42", PATH=tmp + os.pathsep + os.environ["PATH"])
            for event, native, args in [
                ("merge_group", "true", ["--fixture", str(Path(tmp, "advisory-member.json"))]),
                ("merge_group", "false", ["--fixture", env["GITHUB_EVENT_PATH"]]),
                ("push", "false", ["--fixture", env["GITHUB_EVENT_PATH"]]),
                ("pull_request", "false", ["--pr", "42"]),
            ]:
                result = subprocess.run(["bash", "-eu", "-c", step["run"]], text=True,
                                        env={**env, "EVENT_NAME": event, "NATIVE_MAIN": native},
                                        capture_output=True, check=True)
                self.assertEqual(result.stdout.splitlines()[-6:], [
                    "xtask", "methodology-gate", *args, "--receipt", "target/receipts/methodology-gate.json"])
            bad = subprocess.run(["bash", "-eu", "-c", step["run"]], capture_output=True,
                                 env={**env, "EVENT_NAME": "pull_request", "NATIVE_MAIN": "false", "PR_NUMBER": ""})
            self.assertNotEqual(bad.returncode, 0)


if __name__ == "__main__":
    unittest.main()
