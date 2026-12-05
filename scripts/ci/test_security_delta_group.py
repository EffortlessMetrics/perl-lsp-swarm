"""Exercise exact group selection and required dispositions for the two security reports."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

import yaml

from scripts.ci.security_delta_group import DEPENDENCY_PATHS, TRIVY_PATHS

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / ".github/workflows"


def workflow(name):
    return yaml.safe_load((WORKFLOWS / (name + ".yml")).read_bytes())


class SecurityDeltaGroup(unittest.TestCase):
    def test_source_paths_and_read_only_action_contract(self):
        source = workflow("ci-security")
        deps = workflow("dependency-review")
        group = workflow("ci-group")["jobs"]
        self.assertEqual(set(source[True]["pull_request"]["paths"]), set(TRIVY_PATHS))
        self.assertEqual(set(deps[True]["pull_request"]["paths"]), set(DEPENDENCY_PATHS))
        orig = source["jobs"]["trivy-repo-scan"]["steps"]
        trivy = group["trivy-group"]
        review = group["dependency-delta-group"]
        for job in (trivy, review):
            self.assertEqual(job["permissions"], {"contents": "read"})
            self.assertEqual(job["needs"], "public-api-pr")
            self.assertFalse(job["steps"][0]["with"]["persist-credentials"])
            self.assertNotIn("continue-on-error", job)
        self.assertEqual(trivy["steps"][0]["with"]["ref"], "${{ github.sha }}")
        self.assertEqual(review["steps"][0]["with"]["ref"], "${{ github.event.merge_group.base_sha }}")
        self.assertEqual(review["steps"][-1]["uses"], deps["jobs"]["dependency-review"]["steps"][-1]["uses"])
        self.assertEqual(review["steps"][-1]["with"], {
            "config-file": "./.github/dependency-review-config.yml",
            "base-ref": "${{ github.event.merge_group.base_sha }}", "head-ref": "${{ github.sha }}"})
        original = {step["name"]: step for step in orig if "name" in step}
        actual = {step["name"]: step for step in trivy["steps"] if "name" in step}
        scan = "Run Trivy vulnerability scanner (filesystem mode)"
        self.assertEqual(original[scan]["uses"], actual[scan]["uses"])
        for key in ("scan-type", "scan-ref", "exit-code", "ignore-unfixed", "scanners", "skip-dirs", "timeout"):
            self.assertEqual(original[scan]["with"][key], actual[scan]["with"][key])
        self.assertEqual(actual[scan]["with"]["severity"], "UNKNOWN,LOW,MEDIUM,HIGH,CRITICAL")
        self.assertEqual(actual[scan]["with"]["format"], "json")
        self.assertEqual(actual["Render the group code-scanning report"]["run"],
                         original["Render the main PR code-scanning report"]["run"])
        self.assertEqual(actual["Report high and critical findings on the group"]["run"],
                         original["Report high and critical findings on main PRs"]["run"])
        for name in ("Upload Trivy results to GitHub Security tab", "Upload Trivy scan results (artifact)"):
            self.assertEqual(original[name]["uses"], actual[name]["uses"])
            self.assertFalse(actual[name].get("continue-on-error"))
        for outcome in ("publish", "severity", "archive"):
            self.assertIn("steps." + outcome + ".outcome == 'success'", trivy["outputs"]["group_subject"])

    def test_actual_selector_on_git_range(self):
        group = workflow("ci-group")["jobs"]
        command = next(s["run"] for s in group["public-api-pr"]["steps"] if s.get("id") == "security_delta")
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / "repo"
            work.mkdir()
            def git(*args):
                return subprocess.check_output(["git", *args], cwd=work, text=True).strip()
            git("init", "-q")
            git("config", "user.name", "Fixture")
            git("config", "user.email", "fixture@example.invalid")
            git("commit", "-q", "--allow-empty", "-m", "initial")
            event = Path(tmp) / "event"
            output = Path(tmp) / "output"
            env = dict(os.environ, GITHUB_RUN_ID="41", GITHUB_RUN_ATTEMPT="1", GITHUB_EVENT_NAME="merge_group",
                       GITHUB_EVENT_PATH=str(event), GITHUB_OUTPUT=str(output), PYTHONPATH=str(ROOT))
            for path, trivy, delta in [
                ("docs/writeups/2026-06-slow-stochastic-compiler-field-notes.md", False, False),
                ("Cargo.lock", True, True), (".docker/build/Dockerfile", True, False),
                ("vscode-extension/package-lock.json", False, True), ("nested/Cargo.lock", False, True),
                ("crates/a/Cargo.toml", True, True)]:
                with self.subTest(path=path):
                    base = git("rev-parse", "HEAD")
                    file = work / path
                    file.parent.mkdir(exist_ok=True, parents=True)
                    file.write_text("fixture\n")
                    git("add", "-A")
                    git("commit", "-qm", "change path")
                    head = git("rev-parse", "HEAD")
                    row = dict(head_sha=head, base_sha=base, base_ref="refs/heads/main")
                    event.write_text(json.dumps(dict(action="checks_requested", merge_group=row)))
                    result = subprocess.run(command, shell=True, cwd=work, env=env | {"GITHUB_SHA": head})
                    self.assertEqual(result.returncode, 0)
                    self.assertEqual(output.read_text().splitlines(),
                                     ["trivy_group="+str(trivy).lower(), "dependency_delta="+str(delta).lower()])
                    output.unlink()
                    bad = subprocess.run(command, shell=True, cwd=work, env=env | {"GITHUB_SHA": base},
                                         capture_output=True)
                    self.assertNotEqual(bad.returncode, 0)
                    self.assertFalse(output.exists())

    def test_required_compile_rejects_wrong_or_missing_security_outputs(self):
        job = workflow("ci-group")["jobs"]["integration-required"]
        for name in ("trivy-group", "dependency-delta-group"):
            self.assertIn(name, job["needs"])
        steps = job["steps"]
        step = next(s for s in steps if s["name"] == "Require the selected Trivy and dependency dispositions")
        terminal = next(s for s in steps if s.get("id") == "joined")
        self.assertIn("steps.security_reports.outcome == 'success'", terminal["env"]["COMPILE"])
        self.assertLess(steps.index(step), next(i for i, item in enumerate(steps) if item.get("id") == "compile"))
        subject = ":".join(("a" * 40, "b" * 40, "31", "1"))
        def replay(t, d, a, b, source=subject):
            selector = dict(result="success", outputs=dict(trivy_group=t, dependency_delta=d, perimeter_subject=source))
            env = dict(os.environ, GITHUB_EVENT_NAME="merge_group", SUBJECT=subject,
                       SELECTOR=json.dumps(selector), TRIVY=json.dumps(a), DELTA=json.dumps(b))
            return subprocess.run(["bash", "-c", step["run"]], env=env, capture_output=True).returncode == 0
        good = {"result": "success", "outputs": {"group_subject": subject}}
        skip = {"result": "skipped", "outputs": {}}
        self.assertTrue(replay("true", "true", good, good))
        self.assertTrue(replay("false", "false", skip, skip))
        self.assertTrue(replay("false", "true", skip, good))
        for bad in (None, skip, {"result": "success", "outputs": {}}, {"result": "cancelled"},
                    {"result": "failure"}, {"result": "success", "outputs": {"group_subject": subject[:-1]+"2"}}):
            with self.subTest(bad=bad):
                self.assertFalse(replay("true", "true", bad, good))
                self.assertFalse(replay("true", "true", good, bad))
        self.assertFalse(replay("true", "true", good, good, source=subject[:-1]+"2"))
        self.assertFalse(replay("", "false", skip, skip))
        self.assertFalse(replay("false", "false", good, skip))


if __name__ == "__main__":
    unittest.main()
