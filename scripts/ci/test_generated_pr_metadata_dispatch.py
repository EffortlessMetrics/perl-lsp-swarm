"""Execute the generated-PR shell consumers with a recording GitHub adapter.

No network, credentials, product builds or hosted dispatch are used. YAML is read
with the installed PyYAML loader; production catalog authority remains unchanged.
"""
from pathlib import Path
import json
import os
import subprocess
import tempfile
import unittest
import yaml
ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = {
    "post-merge-status.yml": "automation/post-merge-status",
    "aggregate-ci-lane-history.yml": "automation/ci-lane-history",
}
STUB = r"""#!/usr/bin/env python3
import json, os, pathlib, sys
with pathlib.Path(os.environ["GH_SPY_LOG"]).open("a") as out:
    out.write(json.dumps(sys.argv[1:]) + "\n")
if sys.argv[1:3] != ["pr", "view"] or os.environ.get("FAIL_LOOKUP"):
    sys.exit(99)
print(os.environ["REPLY"])
"""


def verification(file):
    raw = (ROOT / ".github/workflows" / file).read_text(encoding="utf-8")
    workflow = yaml.load(raw, Loader=yaml.BaseLoader)
    return next(step for step in workflow["jobs"]["open-pr"]["steps"]
                if step.get("name") == "Verify generated proposal")


class GeneratedMetadataDispatchTests(unittest.TestCase):
    def run_step(self, file, *, success=False, lookup=True, changes=None, **overrides):
        step = verification(file)
        branch = WORKFLOWS[file]
        reply = {"number": 123, "state": "OPEN", "isCrossRepository": False,
                 "baseRefName": "main", "baseRefOid": "a" * 40,
                 "headRefName": branch, "headRefOid": "b" * 40, **(changes or {})}
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            (directory / "gh").write_text(STUB, encoding="utf-8")
            (directory / "gh").chmod(0o755)
            log = directory / "calls.jsonl"
            summary = directory / "summary"
            env = dict(PATH=str(directory) + os.pathsep + os.environ["PATH"],
                       GH_SPY_LOG=str(log), BRANCH=branch, PR_NUMBER="123",
                       CREATED_HEAD_SHA="b" * 40, GITHUB_SHA="a" * 40,
                       DEFAULT_BRANCH="main", GITHUB_REPOSITORY="fixture/repo",
                       GITHUB_STEP_SUMMARY=str(summary), REPLY=json.dumps(reply))
            run = subprocess.run(["bash", "-c", step["run"]], env={**env, **overrides},
                                 capture_output=True, text=True, timeout=10)
            calls = [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []
            expected = ["pr", "view", "123", "--repo", "fixture/repo", "--json",
                        "number,state,baseRefName,baseRefOid,headRefOid,headRefName,isCrossRepository"]
            self.assertEqual(calls, [expected] if lookup else [])
            self.assertEqual(run.returncode == 0, success, run)
            self.assertEqual(summary.exists(), success)
            if success:
                self.assertIn("b" * 40, summary.read_text())

    def test_publication_has_no_dispatch_authority_and_binds_all_identifiers(self):
        for file, branch in WORKFLOWS.items():
            raw = (ROOT / ".github/workflows" / file).read_text(encoding="utf-8")
            workflow = yaml.load(raw, Loader=yaml.BaseLoader)
            with self.subTest(file=file):
                self.assertEqual(set(workflow["on"]), {"workflow_dispatch"})
                self.assertNotRegex(raw, r"actions:\s*write|workflow\s+run\b|createWorkflowDispatch|/dispatches")
                self.assertEqual(verification(file)["env"], {
                    "GH_TOKEN": "${{ github.token }}",
                    "PR_NUMBER": "${{ steps.create-pr.outputs.pull-request-number }}",
                    "CREATED_HEAD_SHA": "${{ steps.create-pr.outputs.pull-request-head-sha }}",
                    "DEFAULT_BRANCH": "${{ github.event.repository.default_branch }}",
                    "BRANCH": branch,
                })
                self.run_step(file, success=True)

    def test_stale_malformed_or_unavailable_publication_cannot_pass(self):
        for file in WORKFLOWS:
            for key, value in [("number", 456), ("state", "CLOSED"), ("baseRefName", "dev"),
                               ("headRefName", "other"), ("isCrossRepository", True),
                               ("baseRefOid", "c" * 40), ("headRefOid", "c" * 40)]:
                with self.subTest(file=file, changed=key):
                    self.run_step(file, changes={key: value})
            for env in ({"FAIL_LOOKUP": "1"}, {"REPLY": "{}"}, {"REPLY": "not-json"},
                        {"PR_NUMBER": "0", "lookup": False}, {"CREATED_HEAD_SHA": "", "lookup": False}):
                with self.subTest(file=file, env=env):
                    self.run_step(file, **env)

    def test_publication_conditions_preserve_refusal_guards(self):
        for file in WORKFLOWS:
            guard = verification(file)["if"]
            self.assertIn("steps.create-pr.outputs.pull-request-number != '0'", guard)
            self.assertIn("steps.create-pr.outputs.pull-request-number != ''", guard)
        self.assertIn("steps.freshness.outputs.publish == 'true'",
                      verification("post-merge-status.yml")["if"])


if __name__ == "__main__":
    unittest.main()
