"""Contracts for the protected-main PR controls transferred to the native merge group."""
import copy
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock

import yaml

from scripts.ci import group_pr_portfolio as portfolio

ROOT = Path(__file__).resolve().parents[2]
DOC = "docs/writeups/2026-06-slow-stochastic-compiler-field-notes.md"
GROUP = ROOT / ".github/workflows/native-pr-contracts.yml"


class GroupPrPortfolio(unittest.TestCase):
    def test_source_selection_and_component_boundaries(self):
        for pattern, path, expected in [
            ("docs/**", DOC, True), ("docs/**", "docs-renamed/example.md", False),
            ("crates/*/Cargo.toml", "crates/one/nested/Cargo.toml", False),
            ("**/Cargo.toml", "Cargo.toml", True), ("**/Cargo.toml", "one/two/Cargo.toml", True),
            ("Cargo.toml", "vendor/Cargo.toml", False),
        ]:
            with self.subTest(pattern=pattern, path=path):
                self.assertEqual(bool(portfolio.path_pattern(pattern).fullmatch(path)), expected)
        with self.assertRaises(ValueError):
            portfolio.path_pattern("!docs/**")
        def changed(*args, **kwargs):
            if args[0] == "diff":
                return DOC.encode() + b"\0"
            path = args[1].split(":", 1)[1]
            return (ROOT / path).read_bytes()
        with mock.patch.object(portfolio, "git", changed):
            self.assertEqual(portfolio.selection("B", "G"), ["docs-pr-build", "reload-lifecycle-authority"])

    def test_protected_base_filter_and_deleted_paths_survive(self):
        def data(*args):
            if args[0] == "diff":
                self.assertIn("--no-renames", args)
                return b"old/deleted\0new/renamed\0"
            protected = args[1].startswith("B:")
            return b"on: {pull_request: {paths: ['old/**']}}" if protected else b"on: {pull_request: {paths: ['elsewhere/**']}}"
        with mock.patch.object(portfolio, "git", data):
            self.assertEqual(portfolio.selection("B", "G", {"leaf"}), ["leaf"])

    def test_predecessor_change_still_selects_protected_main_filter(self):
        def output(*args, **kwargs):
            if args[0] == "diff":
                return b"old/policy\0" if args[-3] == "main" else b"unrelated\0"
            return (b"on: {pull_request: {paths: ['old/**']}}" if args[1].startswith("main:") else
                    b"on: {pull_request: {paths: ['new/**']}}")
        with mock.patch.object(portfolio, "git", output):
            self.assertEqual(portfolio.selection("prior", "G", {"leaf"}, "main"), ["leaf"])

    def test_current_join_requires_every_selected_job(self):
        current = "a" * 40 + ":" + "b" * 40 + ":101:2"
        name = "docs-pr-build"
        needs = {portfolio.PREFIX+n: {"result": "skipped", "outputs": {}} for n in portfolio.CALLED}
        needs["select"] = {"result": "success", "outputs": {
            "pr_portfolio_subject": current, "pr_portfolio": json.dumps([name])}}
        key = portfolio.PREFIX + name
        needs[key] = {"result": "success", "outputs": {"subject": current}}
        portfolio.verify(needs, current)
        for result, proof in [("success", ""), ("success", current[:-1]+"1"), ("skipped", current),
                              ("failure", current), ("cancelled", current)]:
            with self.subTest(result=result, proof=proof):
                altered = copy.deepcopy(needs)
                altered[key] = {"result": result, "outputs": {"subject": proof}}
                with self.assertRaises(ValueError):
                    portfolio.verify(altered, current)
        for invalid in ("", "B:G:1:2", current[:-1] + "0", current.replace("b" * 40, "a" * 40)):
            altered = copy.deepcopy(needs)
            altered["select"]["outputs"]["pr_portfolio_subject"] = invalid
            altered[key]["outputs"]["subject"] = invalid
            with self.assertRaisesRegex(ValueError, "invalid native subject"):
                portfolio.verify(altered, invalid)
        del needs[key]
        with self.assertRaises(ValueError):
            portfolio.verify(needs, current)

    def test_live_wiring_and_hosted_job_boundaries(self):
        jobs = yaml.safe_load(GROUP.read_bytes())["jobs"]
        gate = jobs["result"]
        for name in portfolio.CALLED:
            key = portfolio.PREFIX + name
            self.assertIn(key, gate["needs"])
            self.assertEqual(jobs[key]["uses"], f"./.github/workflows/{name}.yml")
            self.assertIn(f"'{name}'", jobs[key]["if"])
            self.assertTrue(all(p == "read" for p in jobs[key]["permissions"].values()))
            self.assertNotIn("secrets", jobs[key])
            workflow = yaml.safe_load((ROOT / ".github/workflows" / (name+".yml")).read_bytes())
            proof = workflow[True]["workflow_call"]["outputs"]["subject"]["value"]
            for key, job in workflow["jobs"].items():
                if "group_subject" not in (job.get("outputs") or {}):
                    self.assertTrue("github.event_name == 'workflow_dispatch'" in job.get("if", "") or
                                    "github.event_name != 'merge_group'" in job.get("if", ""))
                    continue
                self.assertIn(f"jobs.{key}.outputs.group_subject", proof)
                self.assertIn(job["runs-on"], {"ubuntu-latest", "ubuntu-24.04", "windows-latest", "windows-2022"})
                self.assertNotIn("continue-on-error", job)
                receipt_id = "group_receipt" if name == "ci-gate-self-tests" else "portfolio_receipt"
                self.assertEqual(job["steps"][-1]["id"], receipt_id)
                self.assertIn("github.event_name == 'merge_group'", job["steps"][-1]["if"])
        self.assertEqual(set(gate["needs"]), {"select"} | {portfolio.PREFIX+n for n in portfolio.CALLED})
        self.assertEqual(gate["steps"][-1]["env"]["PORTFOLIO_NEEDS"], "${{ toJSON(needs) }}")
        for name in portfolio.CALLED | portfolio.LOCAL:
            workflow = yaml.safe_load((ROOT / ".github/workflows" / (name + ".yml")).read_bytes())
            event = workflow[True]["pull_request"]
            excludes_main = ("main" in event.get("branches-ignore", []) or
                             "main" not in event.get("branches", ["main"]) or
                             "!main" in event.get("branches", []))
            self.assertTrue(excludes_main, name)
            self.assertTrue(event["paths"], name)
        for name in portfolio.LOCAL:
            file = ROOT / ".github/workflows" / (name+".yml")
            self.assertTrue(list(portfolio.local_commands(yaml.safe_load(file.read_bytes()))))

    def test_protected_sparse_verifier_runs_in_isolated_python(self):
        with tempfile.TemporaryDirectory() as tmp:
            script = Path(tmp) / "verify.py"
            script.write_bytes((ROOT / "scripts/ci/group_pr_portfolio.py").read_bytes())
            result = subprocess.run(["python3", "-IB", script, "verify"], cwd=tmp, env={
                "PORTFOLIO_NEEDS": "{}", "SUBJECT": ""}, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertNotIn("ModuleNotFound", result.stderr)


if __name__ == "__main__":
    unittest.main()
