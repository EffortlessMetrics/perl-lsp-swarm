"""Exercise the published packaging workflow's native path and result contracts."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import yaml


ROOT = Path(__file__).resolve().parents[2]
LANE = "publish-dry-run"


def workflow(name):
    return yaml.safe_load((ROOT / ".github/workflows" / f"{name}.yml").read_bytes())


class PackageGroupTests(unittest.TestCase):
    def test_only_dispatch_and_selected_native_groups_allocate_the_program(self):
        manual = workflow(LANE)
        group = workflow("ci-group")
        self.assertEqual(set(manual[True]), {"workflow_dispatch"})
        self.assertEqual(group[True], {"merge_group": {"types": ["checks_requested"]}})
        jobs = group["jobs"]
        self.assertEqual(jobs[LANE]["needs"], "public-api-pr")
        self.assertEqual(jobs[LANE]["if"], "needs.public-api-pr.outputs.package_all == 'true'")
        for job in (jobs[LANE], manual["jobs"][LANE]):
            self.assertEqual(sum(step.get("uses") == "./.github/actions/publish-dry-run"
                                 for step in job["steps"]), 1)
        selector = jobs["public-api-pr"]
        self.assertEqual(selector["outputs"]["package_all"], "${{ steps.package_scope.outputs.selected }}")
        self.assertIn("steps.package_scope.outcome == 'success'", selector["outputs"]["perimeter_subject"])
        self.assertEqual(jobs["merge-gate"]["needs"].count(LANE), 1)
        gate = next(step for step in jobs["merge-gate"]["steps"] if step.get("id") == "group_result")
        self.assertEqual(gate["env"]["PACKAGE_SELECTOR"], "${{ toJSON(needs.public-api-pr) }}")
        self.assertIn('NEEDS_JSON="$(python3 -B -m scripts.ci.package_group_scope --verify)"', gate["run"])
        self.assertLess(gate["run"].index("scripts.ci.package_group_scope --verify"),
                        gate["run"].index("python3 scripts/ci/evaluate_ci_gate.py"))

    def test_real_selector_and_consumer_preserve_each_group_attempt(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            def git(*args):
                return subprocess.check_output(["git", *args], cwd=root, text=True).strip()
            git("init", "-q")
            git("config", "user.email", "fixture@example.invalid")
            git("config", "user.name", "Fixture")
            git("commit", "--allow-empty", "-qm", "base")
            event_file, outputs = root / "event.json", root / "outputs"
            env = dict(os.environ, PYTHONPATH=str(ROOT), GITHUB_EVENT_NAME="merge_group",
                       GITHUB_EVENT_PATH=str(event_file), GITHUB_OUTPUT=str(outputs),
                       GITHUB_RUN_ID="31", GITHUB_RUN_ATTEMPT="2")
            def invoke(*args):
                return subprocess.run([sys.executable, "-B", "-m", "scripts.ci.package_group_scope", *args],
                                      cwd=root, env=env, text=True, capture_output=True)

            for path, selected in (("crates/pkg/Cargo.toml", True), ("Cargo.toml", True),
                                   (".github/actions/publish-dry-run/action.yml", True), ("README.md", False)):
                with self.subTest(path=path):
                    base = git("rev-parse", "HEAD")
                    target = root / path
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_text("fixture\n")
                    git("add", "--", path)
                    git("commit", "-qm", path)
                    head = git("rev-parse", "HEAD")
                    env["GITHUB_SHA"] = head
                    event_file.write_text(json.dumps({"action": "checks_requested", "merge_group": {
                        "head_sha": head, "base_sha": base, "base_ref": "refs/heads/main",
                    }}))
                    outputs.write_text("")
                    result = invoke()
                    self.assertEqual(result.returncode, 0, result.stderr)
                    decision = str(selected).lower()
                    self.assertEqual(outputs.read_text(), f"selected={decision}\n")
                    expected = f"{base}:{head}:31:2"
                    stale = f"{base}:{head}:31:1"
                    valid_leaf = {"result": "success" if selected else "skipped",
                                  "outputs": {"group_subject": expected if selected else ""}}
                    for witness, leaf, ok in (
                        (expected, valid_leaf, True), (stale, valid_leaf, False),
                        (expected, None, False), (expected, {"result": "cancelled"}, False),
                        (expected, {"result": "success", "outputs": {"group_subject": stale}}, False),
                    ):
                        with self.subTest(witness=witness, leaf=leaf):
                            sibling = {"other": {"result": "failure"}}
                            env["NEEDS_JSON"] = json.dumps(sibling | ({LANE: leaf} if leaf else {}))
                            env["PACKAGE_SELECTOR"] = json.dumps({"result": "success", "outputs": {
                                "tested_sha": head, "package_all": decision, "perimeter_subject": witness,
                            }})
                            result = invoke("--verify")
                            self.assertEqual(result.returncode == 0, ok, result.stderr)
                            if ok:
                                self.assertEqual(json.loads(result.stdout), sibling)


if __name__ == "__main__":
    unittest.main()
