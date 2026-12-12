"""Replay both production workflow shells using local Git and a fixture GitHub API."""

import importlib.util
import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

import yaml

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
spec = importlib.util.spec_from_file_location("fixture", HERE / "test_independent_setup_probe.py")
fixture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)


class WorkflowShell(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.f = fixture.InstallationProbe()
        self.f.setUp()
        self.addCleanup(self.f.doCleanups)
        self.f.group = subprocess.check_output(
            ["git", "-C", str(ROOT), "commit-tree", fixture.probe.TREE, "-p", fixture.probe.BASE],
            input=b"Offline singleton fixture\n",
            env=dict(os.environ, GIT_AUTHOR_NAME="fixture", GIT_AUTHOR_EMAIL="fixture@invalid",
                     GIT_COMMITTER_NAME="fixture", GIT_COMMITTER_EMAIL="fixture@invalid")).decode().strip()
        original = self.f.env["GITHUB_SHA"]
        def switch(value):
            return json.loads(json.dumps(value).replace(original, self.f.group))
        self.f.api, self.f.event, self.f.env = map(switch, [self.f.api, self.f.event, self.f.env])
        self.f.pr = self.f.api[f"repos/{fixture.probe.REPO}/pulls/7"]
        doc = yaml.load((ROOT / ".github/workflows/independent-setup-probe.yml").read_text(), Loader=yaml.BaseLoader)
        self.assertEqual(doc["on"], ["pull_request", "merge_group"])
        self.assertEqual(doc["permissions"], {"contents": "read", "pull-requests": "read"})
        job, = doc["jobs"].values()
        self.assertNotIn("if", job)
        checkout, self.execute, self.verify = job["steps"]
        self.assertEqual(self.verify["if"], "${{ always() }}")
        self.assertEqual(self.verify["env"]["EXECUTION_OUTCOME"], "${{ steps.probe.outcome }}")
        for step in job["steps"]:
            self.assertNotIn("continue-on-error", step)
        src = checkout["with"]
        self.assertEqual(src["repository"], fixture.probe.REPO)
        self.assertRegex(src["ref"], "^[a-f0-9]{40}$")
        self.assertEqual(src["persist-credentials"], "false")
        for path in src["sparse-checkout"].splitlines():
            relative = path.lstrip("/")
            dest = self.root / src["path"] / relative
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(subprocess.check_output(["git", "-C", str(ROOT), "show", f"{src['ref']}:{relative}"]))
        gh = self.root / "gh"
        gh.write_text("#!/usr/bin/env python3\nimport json, os, sys\n"
                      "assert sys.argv[1:4] == ['api','--hostname','github.com']\n"
                      "with open(os.environ['GH_FIXTURE']) as f: print(json.dumps(json.load(f)[sys.argv[4]]))\n")
        gh.chmod(0o755)

    def shell(self, step):
        api = self.root / "api.json"
        api.write_text(json.dumps(self.f.api))
        event = self.root / "event.json"
        event.write_text(json.dumps(self.f.event))
        return subprocess.run(["bash", "-e", "-o", "pipefail", "-c", step["run"]], cwd=self.root,
                              env=dict(self.f.env, RUNNER_TEMP=str(self.root), PATH=f"{self.root}:/usr/bin:/bin",
                                       GITHUB_EVENT_PATH=str(event), GH_FIXTURE=str(api)),
                              capture_output=True, timeout=30).returncode

    def test_group_and_missing_receipt(self):
        self.assertNotEqual(self.shell(self.verify), 0)
        self.assertEqual(self.shell(self.execute), 0)
        self.assertEqual(self.shell(self.verify), 0)
        self.f.api["graphql"]["data"]["repository"]["pullRequest"]["mergeQueueEntry"] = None
        self.assertNotEqual(self.shell(self.verify), 0)

    def test_head_does_not_invoke_or_require_runtime(self):
        self.f.head()
        (self.root / "policy/scripts/ci/test_run_parser_integration.py").unlink()
        self.assertEqual(self.shell(self.execute), 0)
        self.assertEqual(self.shell(self.verify), 0)
        self.f.env["GITHUB_RUN_ATTEMPT"] = "2"
        self.assertNotEqual(self.shell(self.verify), 0)

    def test_group_fails_on_modified_suite_and_failed_step(self):
        (self.root / "policy/scripts/ci/test_run_parser_integration.py").write_text("print('OK')")
        self.assertNotEqual(self.shell(self.execute), 0)
        self.f.env["EXECUTION_OUTCOME"] = "failure"
        self.assertNotEqual(self.shell(self.verify), 0)


if __name__ == "__main__":
    unittest.main()
