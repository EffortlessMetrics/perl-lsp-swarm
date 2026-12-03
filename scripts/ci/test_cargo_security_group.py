"""Exercise the Cargo security entry points and exact native group evidence."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import yaml

from scripts.ci.cargo_security_group import PATHS

ROOT = Path(__file__).resolve().parents[2]
LANES = ("cargo-audit", "cargo-deny")


class CargoSecurityTests(unittest.TestCase):
    def test_existing_security_programs_and_group_dependencies(self):
        legacy = yaml.safe_load((ROOT / ".github/workflows/ci-security.yml").read_bytes())
        group = yaml.safe_load((ROOT / ".github/workflows/ci-group.yml").read_bytes())["jobs"]
        self.assertTrue(set(legacy[True]["pull_request"]["paths"]).issubset(PATHS))
        for lane in LANES:
            with self.subTest(lane=lane):
                job = group[lane]
                self.assertEqual(job["permissions"], {"contents": "read"})
                self.assertEqual(job["timeout-minutes"], legacy["jobs"][lane]["timeout-minutes"])
                self.assertEqual(job["needs"], "public-api-pr")
                self.assertEqual(job["if"], "needs.public-api-pr.outputs.cargo_security == 'true'")
                self.assertEqual(group["merge-gate"]["needs"].count(lane), 1)
                source_steps = legacy["jobs"][lane]["steps"]
                old_command = next(s["run"] for s in source_steps if "run" in s)
                self.assertIn(old_command, [s.get("run") for s in job["steps"]])
                self.assertIn(f"steps.{lane[6:]}.outcome == 'success'", job["outputs"]["group_subject"])
                install = next(s for s in job["steps"] if s.get("with", {}).get("tool") == lane)
                self.assertIn(install["uses"], [s.get("uses") for s in source_steps])
                checkout = job["steps"][0]["with"]
                self.assertEqual(checkout, {"ref": "${{ github.sha }}", "persist-credentials": False})
        self.assertIn("steps.report.outcome == 'success'", group["cargo-audit"]["outputs"]["group_subject"])
        final = next(s for s in group["merge-gate"]["steps"] if s.get("id") == "group_result")
        self.assertEqual(final["env"]["SECURITY_SELECTOR"], "${{ toJSON(needs.public-api-pr) }}")
        self.assertLess(final["run"].index("scripts.ci.cargo_security_group --verify"),
                        final["run"].index("scripts/ci/evaluate_ci_gate.py"))

    def test_security_and_self_test_results_share_the_terminal_gate(self):
        jobs = yaml.safe_load((ROOT / ".github/workflows/ci-group.yml").read_bytes())["jobs"]
        self.assertIn("ci-gate-self-tests", jobs["merge-gate"]["needs"])
        selector_stamp = jobs["public-api-pr"]["outputs"]["perimeter_subject"]
        for step in ("security_scope", "self_test_scope"):
            self.assertIn(f"steps.{step}.outcome == 'success'", selector_stamp)
        terminal = next(s for s in jobs["merge-gate"]["steps"] if s.get("id") == "group_result")
        self.assertEqual(terminal["env"]["SELF_TEST_SELECTOR"], "${{ toJSON(needs.public-api-pr) }}")
        self.assertEqual(terminal["env"]["SECURITY_SELECTOR"], "${{ toJSON(needs.public-api-pr) }}")
        # Replay the actual path-scoped verifier block, keeping an unrelated red sibling
        # for the downstream classifier. A premature success or swallowed leaf is observable.
        shell = terminal["run"].split('NEEDS_JSON="$(python3 -B -m scripts.ci.cpan_bounded_group --verify)"', 1)
        self.assertEqual(len(shell), 2)
        remainder = shell[1].split("python3 scripts/ci/evaluate_ci_gate.py", 1)
        self.assertEqual(len(remainder), 2)
        verifier = remainder[0] + '\nprintf "%s" "$NEEDS_JSON"'
        base, head = "a" * 40, "b" * 40
        current = f"{base}:{head}:48:2"
        stale = f"{base}:{head}:48:1"
        with tempfile.TemporaryDirectory() as tmp:
            event = Path(tmp) / "event.json"
            event.write_text(json.dumps({"action": "checks_requested", "merge_group": {
                "head_sha": head, "base_sha": base, "base_ref": "refs/heads/main"}}))
            env = dict(os.environ, PYTHONPATH=str(ROOT), GITHUB_EVENT_NAME="merge_group",
                       GITHUB_EVENT_PATH=str(event), GITHUB_RUN_ID="48", GITHUB_RUN_ATTEMPT="2",
                       GITHUB_SHA=head)
            selector = json.dumps({"result": "success", "outputs": {"tested_sha": head,
                                  "perimeter_subject": current, "cargo_security": "true",
                                  "package_all": "false", "self_tests": "true"}})
            env.update(SECURITY_SELECTOR=selector, PACKAGE_SELECTOR=selector, SELF_TEST_SELECTOR=selector)
            good = {"result": "success", "outputs": {"group_subject": current}}
            pending = {"unrelated": {"result": "failure"}}
            rows = {**dict.fromkeys((*LANES, "ci-gate-self-tests"), good),
                    "publish-dry-run": {"result": "skipped"}, **pending}
            def replay(needs):
                return subprocess.run(["bash", "-euc", verifier], cwd=ROOT, text=True,
                                      env=env | {"NEEDS_JSON": json.dumps(needs)},
                                      capture_output=True)
            success = replay(rows)
            self.assertEqual(success.returncode, 0, success.stderr)
            self.assertEqual(json.loads(success.stdout), pending)
            for lane in (*LANES, "ci-gate-self-tests"):
                for status in (None, {"result": "failure"}, {"result": "cancelled"},
                               {"result": "skipped"}, {"result": "success", "outputs": {"group_subject": stale}}):
                    with self.subTest(lane=lane, status=status):
                        mutated = rows.copy()
                        if status is None:
                            del mutated[lane]
                        else:
                            mutated[lane] = status
                        self.assertNotEqual(replay(mutated).returncode, 0)

    def test_selector_and_both_outcomes_on_committed_paths(self):
        with tempfile.TemporaryDirectory() as temp:
            cwd = Path(temp)
            def git(*args):
                return subprocess.check_output(["git", *args], cwd=cwd, text=True).strip()

            git("init", "-q")
            git("config", "user.name", "Fixture")
            git("config", "user.email", "fixture@example.invalid")
            git("commit", "--allow-empty", "-qm", "base")
            event = cwd / "event.json"
            output = cwd / "output"
            env = dict(os.environ, PYTHONPATH=str(ROOT), GITHUB_EVENT_NAME="merge_group",
                       GITHUB_EVENT_PATH=str(event), GITHUB_OUTPUT=str(output),
                       GITHUB_RUN_ID="48", GITHUB_RUN_ATTEMPT="2")
            def invoke(*args):
                return subprocess.run([sys.executable, "-B", "-m", "scripts.ci.cargo_security_group", *args],
                                      cwd=cwd, env=env, capture_output=True, text=True)

            for path, op, choice in [("Cargo.lock", "add", True), ("Cargo.lock", "delete", True),
                                     ("README.md", "add", False), ("nested/Cargo.toml", "add", True),
                                     ("nested/Cargo.toml", "rename", True), ("Dockerfile.test", "add", True)]:
                with self.subTest(path=path, operation=op):
                    base = git("rev-parse", "HEAD")
                    file = cwd / path
                    if op == "delete":
                        file.unlink()
                    elif op == "rename":
                        file.rename(cwd / "renamed.txt")
                    else:
                        file.parent.mkdir(parents=True, exist_ok=True)
                        file.write_text("fixture\n")
                    git("add", "--", path)
                    if op == "rename":
                        git("add", "--", "renamed.txt")
                    git("commit", "-qm", f"{op} {path}")
                    head = git("rev-parse", "HEAD")
                    env["GITHUB_SHA"] = head
                    event.write_text(json.dumps({"action": "checks_requested", "merge_group": {
                        "head_sha": head, "base_sha": base, "base_ref": "refs/heads/main"}}))
                    output.write_text("")
                    result = invoke()
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(output.read_text(), "selected=" + str(choice).lower() + "\n")
                    current, stale = f"{base}:{head}:48:2", f"{base}:{head}:48:1"
                    good = {"result": "success", "outputs": {"group_subject": current}}
                    skip = {"result": "skipped"}
                    selector = {"result": "success", "outputs": {"tested_sha": head, "perimeter_subject": current,
                                                                 "cargo_security": str(choice).lower()}}
                    others = {"sibling": {"result": "failure"}}
                    def verify(leaves, witness=current):
                        selector["outputs"]["perimeter_subject"] = witness
                        env["SECURITY_SELECTOR"] = json.dumps(selector)
                        env["NEEDS_JSON"] = json.dumps(others | leaves)
                        return invoke("--verify")
                    leaves = dict.fromkeys(LANES, good if choice else skip)
                    accepted = verify(leaves)
                    self.assertEqual(accepted.returncode, 0, accepted.stderr)
                    self.assertEqual(json.loads(accepted.stdout), others)
                    self.assertNotEqual(verify(leaves, stale).returncode, 0)
                    for lane in LANES:
                        missing = leaves.copy()
                        missing.pop(lane)
                        self.assertNotEqual(verify(missing).returncode, 0)
                        for invalid in ({"result": "failure"}, {"result": "cancelled"},
                                        {"result": "success", "outputs": {"group_subject": stale}},
                                        skip if choice else good):
                            self.assertNotEqual(verify(leaves | {lane: invalid}).returncode, 0)
                    env["GITHUB_SHA"] = base
                    self.assertNotEqual(invoke().returncode, 0)


if __name__ == "__main__":
    unittest.main()
