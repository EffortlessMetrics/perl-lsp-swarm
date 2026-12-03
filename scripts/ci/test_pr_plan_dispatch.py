"""Exercise the installed forecast shells with a real Git diff and controlled API reads."""
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import tempfile
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ".github/workflows/pr-plan.yml"


def run(*cmd, **kwargs):
    return sp.run(cmd, capture_output=True, text=True, check=True, **kwargs).stdout.strip()


class DispatchTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.flow = yaml.safe_load((ROOT / WORKFLOW).read_text())
        cls.job = cls.flow["jobs"]["plan"]
        cls.steps = {step["name"]: step for step in cls.job["steps"]}

    def test_phase_and_authority(self):
        trigger = self.flow.get("on", self.flow.get(True))
        self.assertEqual(set(trigger), {"workflow_dispatch"})
        self.assertFalse((ROOT / ".github/workflows/pr-plan-head-name-guard.yml").exists())
        self.assertEqual(set(trigger["workflow_dispatch"]["inputs"]), {"pr_number", "head_sha", "base_sha"})
        for identity in ["github.ref_protected", "github.workflow_sha == inputs.base_sha", "github.sha == inputs.base_sha"]:
            self.assertIn(identity, self.job["if"])
        self.assertIn("inputs.pr_number", self.flow["run-name"])
        self.assertIn("inputs.head_sha", self.flow["run-name"])
        self.assertEqual(self.job["permissions"], {"contents": "read", "pull-requests": "read"})
        self.assertEqual(self.job["timeout-minutes"], 5)
        checkout = self.steps["Checkout exact trusted base authority"]["with"]
        self.assertEqual(checkout["ref"], "${{ github.workflow_sha }}")
        upload = self.steps["Upload ci-plan.json"]
        self.assertIn("steps.publish.outcome == 'success'", upload["if"])
        self.assertEqual(upload["with"]["retention-days"], 14)
        self.assertEqual(upload["with"]["if-no-files-found"], "error")
        self.assertIn("steps.plan.outcome == 'failure'", self.steps["Budget guard (hard ceiling)"]["if"])

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.repo = self.dir / "repo"
        self.repo.mkdir()
        for path in ["scripts/ci/pr_plan.py", "scripts/ci/pr_plan_subject.sh",
                     "policy/ci-budget.toml", "policy/ci-lanes.toml",
                     "policy/ci-risk-packs.toml", "policy/trust-lanes.toml"]:
            dest = self.repo / path
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / path, dest)
        budget = self.repo / "policy/ci-budget.toml"
        # Force a real over-ceiling outcome using the fixture's trusted base policy.
        budget.write_text(budget.read_text().replace("hard_limit_lem = 125", "hard_limit_lem = 0")
                          .replace("default_limit_lem = 35", "default_limit_lem = 0")
                          .replace("elevated_limit_lem = 75", "elevated_limit_lem = 0"))
        def git(*args):
            return run("git", "-C", self.repo, *args)
        git("init", "-q", "-b", "main")
        git("config", "user.name", "Forecast fixture")
        git("config", "user.email", "fixture@example.invalid")
        git("add", ".")
        git("commit", "-qm", "protected planner")
        base = git("rev-parse", "HEAD")
        git("checkout", "-qb", "deadbeef")
        (self.repo / "Cargo.lock").write_text("# candidate\n")
        (self.repo / "scripts/ci/pr_plan.py").write_text("raise AssertionError('executed candidate')\n")
        git("add", ".")
        git("commit", "-qm", "inert candidate")
        head = git("rev-parse", "HEAD")
        git("update-ref", "refs/pull/17/head", head)
        git("checkout", "-q", "main")
        git("remote", "add", "origin", str(self.repo))
        self.pr = {"number": 17, "state": "open", "draft": False,
                   "base": {"repo": {"full_name": "owner/repo"}, "ref": "main", "sha": base},
                   "head": {"ref": "deadbeef", "sha": head}}
        self.env = dict(os.environ, PR_NUMBER="17", BASE_SHA=base, HEAD_SHA=head, WORKFLOW_SHA=base,
                        BASE_REF="main", GITHUB_REPOSITORY="owner/repo", RUNNER_TEMP=str(self.dir),
                        GITHUB_STEP_SUMMARY=str(self.dir / "summary"), GITHUB_OUTPUT=str(self.dir / "output"),
                        PATH=str(self.dir) + ":" + os.environ["PATH"])
        shim = self.dir / "gh"
        shim.write_text("""#!/usr/bin/env bash
set -eu
case "$*" in
 'api repos/owner/repo/git/ref/heads/main') cat "$RUNNER_TEMP/ref";;
 'api repos/owner/repo/pulls/17') cat "$RUNNER_TEMP/pr";;
 'api --paginate --slurp repos/owner/repo/issues/17/labels?per_page=100') cat "$RUNNER_TEMP/pages";;
 *) exit 45;;
esac
""")
        shim.chmod(0o755)
        self.data("pr", self.pr)
        self.data("ref", {"object": {"sha": base, "type": "commit"}})
        self.data("pages", [[], [{"name": "ci-budget-override"}]])

    def data(self, name, value):
        (self.dir / name).write_text(json.dumps(value))

    def step(self, name, expected=0, **env):
        step = next(s for n, s in self.steps.items() if n.startswith(name))
        p = sp.run(["bash", "-eo", "pipefail", "-c", step["run"]], cwd=self.repo,
                   env={**self.env, **env}, text=True, capture_output=True)
        if expected is None:
            self.assertNotEqual(p.returncode, 0, name)
        else:
            self.assertEqual(p.returncode, expected, p.stdout + p.stderr)
        return p

    def test_current_and_changed(self):
        self.step("Read current")
        self.assertEqual((self.dir / "output").read_text(), 'labels=["ci-budget-override"]\n')
        self.step("Import exact")
        self.step("Compute PR", LABELS_JSON='["ci-budget-override"]')
        self.step("Verify subject", PLANNED_LABELS='["ci-budget-override"]')
        self.assertIn(self.env["HEAD_SHA"], (self.dir / "summary").read_text())
        self.data("pages", [[]])
        self.step("Verify subject", None, PLANNED_LABELS='["ci-budget-override"]')
        self.step("Compute PR", 2, LABELS_JSON="[]")
        self.step("Verify subject", PLANNED_LABELS="[]")
        self.step("Budget guard", 1)
        self.step("Read current", None, HEAD_SHA="0"*40)
        self.step("Read current", None, WORKFLOW_SHA="0"*40)
        self.step("Import exact", None, HEAD_SHA="0"*40)
        self.data("pr", {**self.pr, "draft": True})
        self.step("Read current", None)
        self.data("pr", self.pr)
        self.data("pages", [])
        self.step("Read current", None)
        self.data("ref", {"object": {"sha": "0"*40, "type": "commit"}})
        self.step("Read current", None)

    def test_unavailable_diff(self):
        self.step("Compute PR", 3, HEAD_SHA="0"*40, LABELS_JSON="[]")
        plan = json.loads((self.repo / "target/ci/ci-plan.json").read_text())
        self.assertEqual(plan["changed_set"]["status"], "unavailable")


if __name__ == "__main__":
    unittest.main()
