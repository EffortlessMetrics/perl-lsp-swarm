"""Native transition placement keeps the full original proof and avoids external runner probes."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

import yaml


WORKFLOWS = Path(__file__).resolve().parents[2] / ".github/workflows"


def jobs(name):
    return yaml.safe_load((WORKFLOWS / (name + ".yml")).read_bytes())["jobs"]


class TransitionRouting(unittest.TestCase):
    def test_retains_the_expected_hosted_lane_and_fails_closed_before_inventory(self):
        cases = (
            ("em-ci-routed-rust", "route-rust-small", "rust-small-github"),
            ("ripr", "route-ripr", "ripr-github"),
            ("agent-capability-gate", "route-agent-capability-gate", "agent-capability-gate-hosted"),
        )
        scope = set()
        for workflow, router, hosted in cases:
            source = jobs(workflow)
            step = next(s for s in source[router]["steps"] if s["name"] == "Decide target runner")
            scope.add((step["env"]["TRANSITION_REF"], step["env"]["FRESH_TRANSITION"]))
            with self.subTest(workflow=workflow), tempfile.TemporaryDirectory() as tmp:
                output = Path(tmp) / "outputs"
                tripwire = Path(tmp) / "network"
                for command in ("curl", "gh"):
                    probe = Path(tmp) / command
                    probe.write_text('#!/bin/sh\ntouch "$TRIPWIRE"\nexit 1\n')
                    probe.chmod(0o700)
                env = dict(PATH=tmp + ":" + os.defpath, TRANSITION_REF="true", GH_TOKEN="fixture",
                           GITHUB_OUTPUT=str(output), GITHUB_STEP_SUMMARY=str(Path(tmp) / "summary"),
                           TRIPWIRE=str(tripwire))
                for fresh in ("true", "false"):
                    output.write_text("")
                    run = subprocess.run(["bash", "-e", "-o", "pipefail", "-c", step["run"]],
                                         env={**env, "FRESH_TRANSITION":fresh}, capture_output=True)
                    self.assertFalse(tripwire.exists())
                    if fresh == "true":
                        self.assertEqual(run.returncode, 0, run.stderr)
                        self.assertIn("target=github\n", output.read_text())
                        self.assertIn("fallback_allowed=true\n", output.read_text())
                        self.assertTrue(source[hosted]["runs-on"].startswith("ubuntu-"))
                    else:
                        self.assertNotEqual(run.returncode, 0)
                        self.assertEqual(output.read_text(), "")
        self.assertEqual(len(scope), 1)
        reserved, fresh = scope.pop()
        for term in ("github.head_ref", "github.repository_id", "19326-native-queue-hosting-",
                     "19326-native-queue-rollback-"):
            self.assertIn(term, reserved)
        for term in ("'opened'", "draft == false", "'main'", "c0f1524410e458fc11ecfcec447d89f3155cb3bd",
                     "github.event.pull_request.head.sha"):
            self.assertIn(term, fresh)

    def test_policy_ledger_retains_all_original_commands_on_the_mandatory_hosted_job(self):
        source = jobs("policy-validators")
        def commands(job):
            return [(s["name"], s["run"]) for s in source[job]["steps"] if "run" in s]
        retained = commands("validate-hosted")
        self.assertTrue(retained)
        self.assertEqual(commands("validate"), retained)
        self.assertEqual(source["validate-hosted"]["runs-on"], "ubuntu-24.04")
        self.assertNotIn("if", source["validate-hosted"])
        self.assertIn("19326-native-queue-rollback-", source["validate"]["if"])
