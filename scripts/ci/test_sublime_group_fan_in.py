"""The protected Compile job must account for both selected Sublime calls."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

import yaml


ROOT = Path(__file__).resolve().parents[2] / ".github/workflows"
SUBJECT = ":".join(("1" * 40, "2" * 40, "27", "1"))


class SublimeGroupFanIn(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.jobs = yaml.safe_load((ROOT / "ci-group.yml").read_bytes())["jobs"]
        cls.join = cls.jobs["integration-required"]
        cls.step = next(step for step in cls.join["steps"] if step.get("id") == "sublime")

    def test_native_calls_and_validated_outcomes_feed_protected_context(self):
        dependencies = self.join["needs"]
        self.assertIn("public-api-pr", dependencies)
        for job in ("sublime-host", "sublime-package"):
            self.assertIn(job, dependencies)
            workflow = yaml.safe_load((ROOT / Path(self.jobs[job]["uses"]).name).read_bytes())
            on = workflow.get("on", workflow.get(True))
            leaf_id, leaf = next(iter(workflow["jobs"].items()))
            self.assertEqual(on["workflow_call"]["outputs"]["group_subject"]["value"],
                             "${{ jobs." + leaf_id + ".outputs.group_subject }}")
            self.assertEqual(leaf["outputs"]["group_subject"], "${{ steps.group.outputs.subject }}")
            self.assertEqual(leaf["steps"][-1]["id"], "group")
        final = next(step for step in self.join["steps"] if step.get("id") == "joined")
        self.assertIn("steps.sublime.outcome == 'success'", final["env"]["COMPILE"])
        self.assertIn("steps.sublime.outcome == 'success'",
                      self.jobs["public-api-pr"]["outputs"]["perimeter_subject"])

    def test_actual_join_requires_selected_results_and_exact_native_attempt(self):
        def result(flag):
            if flag:
                return {"result": "success", "outputs": {"group_subject": SUBJECT}}
            return {"result": "skipped", "outputs": {}}

        def accepts(host, package, a, b, selector_result="success", subject=SUBJECT):
            scope = {"result": selector_result, "outputs": {
                "sublime_host": host, "sublime_package": package, "perimeter_subject": subject}}
            env = dict(os.environ, GITHUB_EVENT_NAME="merge_group", SUBJECT=SUBJECT,
                       SELECTOR=json.dumps(scope), HOST=json.dumps(a), PACKAGE=json.dumps(b))
            return subprocess.run(["bash", "-c", self.step["run"]], env=env,
                                  capture_output=True).returncode == 0

        for a in (False, True):
            for b in (False, True):
                self.assertTrue(accepts(str(a).lower(), str(b).lower(), result(a), result(b)))
        for missing in ({}, {"result": "success", "outputs": {}},
                        {"result": "success", "outputs": {"group_subject": SUBJECT[:-1] + "2"}},
                        {"result": "cancelled"}, {"result": "failure"}, result(False)):
            self.assertFalse(accepts("true", "true", missing, result(True)))
            self.assertFalse(accepts("true", "true", result(True), missing))
        self.assertFalse(accepts("", "false", result(False), result(False)))
        self.assertFalse(accepts("false", "false", result(True), result(False)))
        self.assertFalse(accepts("false", "false", result(False), result(False), "failure"))
        self.assertFalse(accepts("false", "false", result(False), result(False), subject=""))

    def test_actual_leaf_stamps_only_the_checked_out_group(self):
        for workflow in ("sublime-real-host.yml", "sublime-package-contract.yml"):
            leaf = next(iter(yaml.safe_load((ROOT / workflow).read_bytes())["jobs"].values()))
            step = leaf["steps"][-1]
            self.assertEqual(step["if"], "success() && github.event_name == 'merge_group'")
            cwd = ROOT.parent.parent
            head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=cwd, text=True).strip()
            with tempfile.TemporaryDirectory() as temporary:
                output = Path(temporary) / "receipt"
                env = dict(os.environ, BASE="1"*40, GROUP=head, GITHUB_SHA=head,
                           GITHUB_RUN_ID="27", GITHUB_RUN_ATTEMPT="1", GITHUB_OUTPUT=str(output))
                subprocess.run(["bash", "-c", step["run"]], cwd=cwd, env=env, check=True)
                self.assertEqual(output.read_text().strip(), f"subject={'1'*40}:{head}:27:1")
                output.unlink()
                for bad in ({"GROUP": "f"*40}, {"GITHUB_SHA": "f"*40}, {"GITHUB_RUN_ATTEMPT": ""}):
                    self.assertNotEqual(subprocess.run(["bash", "-c", step["run"]], cwd=cwd,
                                                       env={**env, **bad}).returncode, 0)
                    self.assertFalse(output.exists())
