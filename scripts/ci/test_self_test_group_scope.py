"""Prove the native self-test workflow and its same-attempt aggregate against a real Git B→G."""
import copy
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import yaml

from scripts.ci import self_test_group_scope as rail


ROOT = Path(__file__).resolve().parents[2]


class NativeSelfTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        previous = Path.cwd()
        self.addCleanup(os.chdir, previous)
        os.chdir(temp.name)
        self.git("init", "-q")
        self.git("config", "user.name", "Fixture")
        self.git("config", "user.email", "test@example.invalid")
        self.path = Path(rail.WORKFLOW)
        self.path.parent.mkdir(parents=True)
        self.path.write_bytes((ROOT / rail.WORKFLOW).read_bytes())
        policy = Path(rail.POLICY)
        policy.parent.mkdir(parents=True)
        policy.write_bytes((ROOT / rail.POLICY).read_bytes())
        self.git("add", ".")
        self.git("commit", "-qm", "base")
        self.enterContext(patch.dict(os.environ, GITHUB_RUN_ID="29", GITHUB_RUN_ATTEMPT="2",
                                     GITHUB_EVENT_NAME="merge_group", GITHUB_EVENT_PATH=str(Path.cwd() / "event")))

    def git(self, *args):
        return subprocess.check_output(["git", *args], text=True).strip()

    def change(self, path):
        b = self.git("rev-parse", "HEAD")
        target = Path(path)
        target.parent.mkdir(parents=True, exist_ok=True)
        with target.open("a") as f:
            f.write("\n# fixture\n")
        self.git("add", path)
        self.git("commit", "-qm", path)
        g = self.git("rev-parse", "HEAD")
        os.environ["GITHUB_SHA"] = g
        Path(os.environ["GITHUB_EVENT_PATH"]).write_text(json.dumps({"action": "checks_requested", "merge_group": {
            "base_ref": "refs/heads/main", "base_sha": b, "head_sha": g,
        }}))
        return f"{b}:{g}:29:2"

    def test_native_paths_and_dispatch(self):
        for path in ["Cargo.lock", "crates/parser/Cargo.toml", rail.POLICY, rail.WORKFLOW,
                     "scripts/ci/self_test_group_scope.py", "docs/other.txt"]:
            with self.subTest(path=path):
                self.change(path)
                self.assertEqual(rail.select(), path != "docs/other.txt")
        with patch.dict(os.environ, GITHUB_EVENT_NAME="pull_request"):
            with self.assertRaises(ValueError):
                rail.select()
        w = yaml.safe_load(self.path.read_bytes())
        self.assertEqual(set(w[True]), {"workflow_dispatch", "workflow_call"})
        self.assertEqual(w[True]["workflow_call"]["outputs"]["group_subject"]["value"],
                         "${{ jobs.self-test-verdict.outputs.group_subject }}")
        caller = yaml.safe_load((ROOT / ".github/workflows/ci-group.yml").read_bytes())["jobs"]
        self.assertEqual(caller["ci-gate-self-tests"]["uses"], "./" + rail.WORKFLOW)
        self.assertIn("ci-gate-self-tests", caller["merge-gate"]["needs"])
        self.assertIn("steps.self_test_scope.outcome == 'success'", caller["public-api-pr"]["outputs"]["perimeter_subject"])
        gate = next(s for s in caller["merge-gate"]["steps"] if s.get("id") == "group_result")
        self.assertIn('NEEDS_JSON="$(python3 -B -m scripts.ci.self_test_group_scope --verify)"', gate["run"])

    def test_topology_refuses_addition_or_removed_protected_leaf(self):
        self.change("Cargo.lock")
        w = yaml.safe_load(self.path.read_bytes())
        self.assertEqual(set(rail.roster()), set(w["jobs"]) - {rail.VERDICT})
        for case in ("unjoined", "dropped", "swallowed", "unguarded", "joined"):
            mutated = copy.deepcopy(w)
            jobs = mutated["jobs"]
            if case == "dropped":
                del jobs["agent-preflight-self-test"]
                jobs[rail.VERDICT]["needs"].remove("agent-preflight-self-test")
            elif case == "swallowed":
                jobs["agent-preflight-self-test"]["continue-on-error"] = True
            elif case == "unguarded":
                del jobs["agent-preflight-self-test"]["if"]
            else:
                jobs["another-self-test"] = jobs["agent-preflight-self-test"]
                if case == "joined":
                    jobs[rail.VERDICT]["needs"].append("another-self-test")
            self.path.write_text(yaml.safe_dump(mutated))
            if case == "joined":
                self.assertIn("another-self-test", rail.roster())
            else:
                with self.assertRaises(ValueError):
                    rail.roster()

    def test_all_exact_leaves_and_both_terminal_dispositions(self):
        subject = self.change("Cargo.lock")
        os.environ["SELF_TEST_SUBJECT"] = subject
        leaves = rail.roster()
        needs = {k: {"result": "success", "outputs": {"group_subject": subject}} for k in leaves}
        needs[rail.ROSTER_JOB]["outputs"]["expected_leaves"] = json.dumps(leaves)
        self.assertEqual(rail.verdict(needs), subject)
        for leaf in leaves:
            for bad in (None, "failure", "cancelled", "skipped", "old attempt"):
                with self.subTest(leaf=leaf, status=bad):
                    rows = copy.deepcopy(needs)
                    if bad is None:
                        del rows[leaf]
                    elif bad == "old attempt":
                        rows[leaf]["outputs"]["group_subject"] = subject[:-1] + "1"
                    else:
                        rows[leaf]["result"] = bad
                    with self.assertRaises((ValueError, KeyError)):
                        rail.verdict(rows)
        lane = "ci-gate-self-tests"
        for selected in (True, False):
            decision = str(selected).lower()
            selector = {"result": "success", "outputs": {"tested_sha": os.environ["GITHUB_SHA"],
                        "self_tests": decision, "perimeter_subject": subject}}
            os.environ["SELF_TEST_SELECTOR"] = json.dumps(selector)
            other = {"other": {"result": "failure"}}
            def consume(row):
                return rail.verify(other | {lane: row}, lane=lane, output="self_tests", selector_env="SELF_TEST_SELECTOR")
            leaf = {"result": "success" if selected else "skipped", "outputs": {"group_subject": subject}}
            self.assertEqual(consume(leaf), other)
            selector["outputs"]["perimeter_subject"] = subject[:-1] + "1"
            os.environ["SELF_TEST_SELECTOR"] = json.dumps(selector)
            with self.assertRaises(ValueError):
                consume(leaf)


if __name__ == "__main__":
    unittest.main()
