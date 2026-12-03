#!/usr/bin/env python3
"""Exercise the nightly benchmark workflow locally, using an already-built perl-ci-hygiene.

Run: python3 benchmarks/scripts/test_nightly_evidence.py /path/to/perl-ci-hygiene
Requires Bash, GNU tee, PyYAML and /dev/full. No benchmarks or hosted jobs run.
"""

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

import yaml


REPO = Path(__file__).resolve().parents[2]


def measurements(value, *, missing=False):
    timings = {"lookup": {"mean_ns": value}}
    if missing:
        timings["another"] = {"mean_ns": 100}
    return json.dumps({"results": {"index": timings}})


def invoke_steps(root, steps, cancelled):
    summary = root / "summary.md"
    values = {"steps.catalyst.outcome": "cancelled" if cancelled else "success"}
    for step in steps:
        name = step["name"]
        if name not in {"Generate performance alerts", "Compare against baseline",
                        "Generate benchmark receipt", "Summarize performance evidence"}:
            continue
        step_id = step.get("id", name)
        if cancelled and step.get("if") != "always()":
            values[f"steps.{step_id}.outcome"] = "skipped"
            continue
        output = root / f"{step_id}.out"
        env = dict(os.environ, GITHUB_OUTPUT=str(output), GITHUB_STEP_SUMMARY=str(summary))
        for key, expression in step.get("env", {}).items():
            match = re.fullmatch(r"\$\{\{\s*(steps\.[\w.]+)\s*\}\}", expression)
            if not match:
                raise ValueError(f"Unsupported step environment expression {expression}")
            env[key] = values.get(match[1], "")
        # The workflow uses the runner's unspecified Linux shell (bash -e).
        cmd = (["bash", "--noprofile", "--norc", "-eo", "pipefail"]
               if step.get("shell") == "bash" else ["bash", "-e"])
        run = subprocess.run([*cmd, "-c", step["run"]], cwd=root, env=env,
                             capture_output=True, text=True, timeout=15)
        outcome = "success" if run.returncode == 0 else "failure"
        values[f"steps.{step_id}.outcome"] = outcome
        if name == "Generate benchmark receipt":
            values["receipt_outcome"] = outcome
        if run.returncode and name != "Generate benchmark receipt" and not step.get("continue-on-error", False):
            raise AssertionError(f"{name} exited {run.returncode}: {run.stdout}{run.stderr}")
        if output.exists():
            for line in output.read_text().splitlines():
                key, value = line.split("=", 1)
                values[f"steps.{step_id}.outputs.{key}"] = value
    return values, (root / "benchmark_receipt.txt").read_text(), summary.read_text()


def prepare_fixture(root, binary_path, case):
    scripts = root / "benchmarks/scripts"
    scripts.mkdir(parents=True)
    for name in ("compare.sh", "compare.py", "format-results.py", "alert.py"):
        shutil.copy2(REPO / "benchmarks/scripts" / name, scripts / name)
    (root / "Cargo.toml").touch()  # Rust CLI discovers its root from cwd.
    binary = root / "target/debug/perl-ci-hygiene"
    binary.parent.mkdir(parents=True)
    binary.symlink_to(binary_path)
    config = Path(".ci/benchmark-thresholds.yaml")
    (root / config.parent).mkdir()
    if case != "missing-config":
        shutil.copy2(REPO / config, root / config)
        if case == "critical-gated":
            policy = yaml.safe_load((root / config).read_text())
            policy["alerting"]["fail_on_critical"] = True
            (root / config).write_text(yaml.safe_dump(policy))
    results = root / "benchmarks/results"
    results.mkdir()
    current = {"improved": 30, "warning": 118, "regression": 135,
               "critical": 170, "mixed": 170, "critical-gated": 170, "logger-full": 170}.get(case, 100)
    if case == "partial-current":
        partial = REPO / "benchmarks/scripts/fixtures/killed-run-latest.json.partial"
        shutil.copy2(partial, results / "latest.json")
    elif case != "missing-current":
        (results / "latest.json").write_text(measurements(current))
    baselines = root / "benchmarks/baselines"
    baselines.mkdir()
    if case == "retained":
        retained = REPO / "benchmarks/baselines/v0.10.0.json"
        shutil.copy2(retained, baselines / retained.name)
        shutil.copy2(retained, results / "latest.json")
    elif case != "no-baseline":
        baseline = baselines / "v2.0.0.json"
        baseline.write_text({"malformed": "{", "empty": '{"results": {}}'}.get(
            case, measurements(100, missing=case in ("mixed", "missing-row"))))
        # The version policy selects v2 even though v1 is newer on disk.
        os.utime(baseline, (1000, 1000))
        (baselines / "v1.0.0.json").write_text(measurements(10))
    if case.startswith("logger-full"):
        (root / "comparison.txt").symlink_to("/dev/full")
    if case == "logger-directory":
        directory = root / "comparison.txt"
        directory.mkdir()
        (directory / "old.txt").write_text("STALE VERDICT\n")
    if case == "logger-stale":
        old = root / "comparison.txt"
        old.write_text("STALE VERDICT\n")
        old.chmod(0o444)
        if os.access(old, os.W_OK):
            raise unittest.SkipTest("The read-only logger fixture requires an unprivileged user")
    if case == "alert-full":
        (root / "alert.md").symlink_to("/dev/full")
    if case == "cancelled":
        for name in ("comparison.txt", "alert.md"):
            (root / name).write_text("STALE VERDICT\n")


class NightlyEvidence(unittest.TestCase):
    binary = None

    @classmethod
    def setUpClass(cls):
        if cls.binary is None:
            raise unittest.SkipTest("Run this standalone fixture suite with the built perl-ci-hygiene binary")

    def test_nightly_cases(self):
        workflow = yaml.safe_load((REPO / ".github/workflows/ci-nightly.yml").read_text())
        steps = workflow["jobs"]["benchmark"]["steps"]
        # Comparator exit, logger exit, comparison, alert, receipt completeness.
        cases = {
            "retained": ("0", "0", "clean", "clean", "COMPLETE"),
            "healthy": ("0", "0", "clean", "clean", "COMPLETE"),
            "improved": ("0", "0", "clean", "improved", "COMPLETE"),
            "warning": ("0", "0", "clean", "warning", "COMPLETE"),
            "regression": ("1", "0", "measured regression", "regression", "COMPLETE"),
            "critical": ("1", "0", "measured regression", "critical", "COMPLETE"),
            "critical-gated": ("1", "0", "measured regression", "critical", "COMPLETE"),
            "mixed": ("1", "0", "measured regression (1 expected", "critical", "INCOMPLETE"),
            "missing-row": ("1", "0", "incomplete (missing expected", "clean", "INCOMPLETE"),
            "malformed": ("1", "0", "infrastructure failure", None, "INCOMPLETE"),
            "logger-full": ("1", "1", "infrastructure failure", "critical", "INCOMPLETE"),
            "logger-full-clean": ("0", "1", "infrastructure failure", "clean", "INCOMPLETE"),
            "logger-directory": ("0", "1", "infrastructure failure", "clean", "INCOMPLETE"),
            "logger-stale": ("0", "1", "infrastructure failure", "clean", "INCOMPLETE"),
            "alert-full": ("0", "0", "clean", None, "INCOMPLETE"),
            "missing-current": ("1", "0", "infrastructure failure", None, "INCOMPLETE"),
            "partial-current": ("1", "0", "infrastructure failure", None, "INCOMPLETE"),
            "missing-config": ("0", "0", "clean", None, "INCOMPLETE"),
            "empty": ("0", "0", "inconclusive", "inconclusive", "INCOMPLETE"),
            "no-baseline": ("skipped", "", "skipped", "skipped", "INCOMPLETE"),
            "cancelled": ("", "", "skipped", "skipped", "INCOMPLETE"),
        }
        upload = next(step for step in steps if step["name"] == "Upload benchmark artifacts")
        for case, (child, logger, comparison, alert, status) in cases.items():
            with self.subTest(case=case), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                prepare_fixture(root, self.binary, case)
                values, receipt, summary = invoke_steps(root, steps, case == "cancelled")
                receipt_outcome = values["receipt_outcome"]
                expected_outcome = "failure" if case in ("missing-current", "partial-current") else "success"
                self.assertEqual(receipt_outcome, expected_outcome)
                self.assertEqual(values.get("steps.compare.outputs.REGRESSION", ""), child)
                self.assertEqual(values.get("steps.compare.outputs.TEE_EXIT", ""), logger)
                self.assertIn(f"Baseline comparison:  {comparison}", receipt)
                if alert:
                    self.assertIn(f"Performance alert:    {alert}", receipt)
                else:
                    self.assertIn("Performance alert:    infrastructure failure", receipt)
                self.assertRegex(receipt, rf"(?m)^STATUS: {status}\b")
                self.assertIn(receipt[receipt.index("SUMMARY:"):].strip(), summary)
                self.assertNotIn("STALE VERDICT", summary)
                paths = re.sub(r"\$\{\{\s*(steps\.[\w.]+)\s*\}\}", lambda m: values.get(m[1], ""),
                               upload["with"]["path"]).splitlines()
                self.assertIn("benchmark_receipt.txt", paths)
                for name, available in (("comparison.txt", logger == "0"),
                                        ("alert.md", alert not in (None, "skipped"))):
                    self.assertEqual(name in paths, available, f"upload paths for {name}")
                    if not available:
                        self.assertIn(f"Missing artifact: {name}", summary)
                if case == "logger-directory":
                    self.assertTrue((root / "comparison.txt/old.txt").is_file())
                if case == "retained":
                    self.assertIn("Total benchmarks:  10", receipt)
                if case in ("healthy", "critical"):
                    report = (root / "comparison.txt").read_text()
                    self.assertIn("Running parser benchmark comparator...", report)
                    self.assertIn("v2.0.0.json", report)
                    self.assertIn("v2.0.0.json", (root / "alert.md").read_text())
                if case in ("critical", "critical-gated"):
                    outcome = "failure" if case == "critical-gated" else "success"
                    self.assertEqual(values["steps.alert.outcome"], outcome)
                    self.assertIn("Critical Regressions", (root / "alert.md").read_text())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="qualified perl-ci-hygiene executable")
    NightlyEvidence.binary = parser.parse_args().binary.resolve(strict=True)
    unittest.main(argv=[__file__], verbosity=2)
