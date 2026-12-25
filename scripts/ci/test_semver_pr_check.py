#!/usr/bin/env python3
"""Behavioral probes for scripts/ci/semver_pr_check.sh (#17208).

The PR-time semver rail must not report a passing step when
cargo-semver-checks detects a break. These tests drive the script with a
stub `cargo` in PATH; they do not invoke the real tool or network.
"""

from __future__ import annotations

import os
import subprocess
import tempfile
import textwrap
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "ci" / "semver_pr_check.sh"
CI_YML = ROOT / ".github/workflows/ci.yml"


def write_stub_cargo(bin_dir: Path, failing_crates: set[str]) -> None:
    bin_dir.mkdir(parents=True, exist_ok=True)
    cargo_path = bin_dir / "cargo"
    failing = ",".join(sorted(failing_crates))
    cargo_path.write_text(
        textwrap.dedent(
            f"""\
            #!/usr/bin/env bash
            set -euo pipefail
            printf '%q ' "$@" >> "$STUB_CARGO_LOG"
            echo >> "$STUB_CARGO_LOG"
            if [[ $# -eq 1 && "$1" == "--version" ]]; then
              echo "cargo $STUB_CARGO_VERSION (fixture)"
              exit 0
            fi
            if [[ $# -ne 6 || "$1" != semver-checks || "$2" != check-release ||
                  "$3" != -p || -z "$4" || "$4" == -* ||
                  "$5" != --baseline-rev || -z "$6" || "$6" == -* ]]; then
              echo "stub cargo: unexpected argv $*" >&2
              exit 127
            fi
            crate="$4"
            failing="{failing}"
            if [[ ",${{failing}}," == *",${{crate}},"* ]]; then
              echo "stub: breaking ${{crate}}" >&2
              exit 1
            fi
            echo "stub: compatible ${{crate}}"
            exit 0
            """
        ),
        encoding="utf-8",
    )
    cargo_path.chmod(0o755)


def run_check(
    repo: Path,
    *,
    baseline: str = "v0.17.0",
    failing: set[str] | None = None,
    cargo_version: str | None = None,
) -> tuple[subprocess.CompletedProcess[str], list[str]]:
    failing = failing or set()
    env = os.environ.copy()
    env["SEMVER_BASELINE"] = baseline
    with tempfile.TemporaryDirectory() as tmp:
        stub_bin = Path(tmp) / "bin"
        write_stub_cargo(stub_bin, failing)
        env["PATH"] = f"{stub_bin}:{env['PATH']}"
        log = Path(tmp) / "calls"
        log.touch()
        env["STUB_CARGO_LOG"] = str(log)
        pin = tomllib.loads((ROOT / "rust-toolchain.toml").read_text())["toolchain"]["channel"]
        env["STUB_CARGO_VERSION"] = cargo_version or pin
        result = subprocess.run(
            ["bash", str(SCRIPT), str(repo)],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        return result, [line.rstrip() for line in log.read_text().splitlines()]


def comparator_call(crate: str) -> str:
    return f"semver-checks check-release -p {crate} --baseline-rev v0.17.0"


def write_min_repo(base: Path, crates: list[str]) -> None:
    ratchet = base / ".ci/public-api-baselines"
    ratchet.mkdir(parents=True)
    (ratchet / "ratchet-crates.txt").write_text(
        "\n".join(crates) + "\n",
        encoding="utf-8",
    )


class StubCargoTests(unittest.TestCase):
    def test_rejects_malformed_comparator_calls(self) -> None:
        valid = ["semver-checks", "check-release", "-p", "perl-uri", "--baseline-rev", "v0.17.0"]
        malformed = [
            [],
            ["--version", "extra"],
            ["semver-checks", "bogus", *valid[2:]],
            valid[:3],
            valid[:4],
            valid[:5],
            [*valid[:3], "", *valid[4:]],
            [*valid[:3], "--baseline-rev", *valid[4:]],
            [*valid[:4], "--baseline", valid[5]],
            [*valid[:5], ""],
            [*valid, "extra"],
        ]
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            write_stub_cargo(directory, set())
            env = dict(os.environ, STUB_CARGO_LOG=str(directory / "calls"))
            for args in malformed:
                with self.subTest(args=args):
                    result = subprocess.run([directory / "cargo", *args], env=env,
                                            capture_output=True, text=True, check=False)
                    self.assertEqual(result.returncode, 127, result.stderr)
                    self.assertIn("unexpected argv", result.stderr)
                    self.assertEqual(result.stdout, "")


class SemverPrCheckScriptTests(unittest.TestCase):
    def test_all_compatible_exits_zero(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            write_min_repo(repo, ["perl-uri", "perl-dap"])
            result, calls = run_check(repo)
            self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
            self.assertEqual(
                calls, ["--version", comparator_call("perl-uri"), comparator_call("perl-dap")]
            )
            self.assertIn("semver: perl-uri compatible", result.stdout)
            self.assertIn("semver: perl-dap compatible", result.stdout)

    def test_detected_break_exits_nonzero(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            write_min_repo(repo, ["perl-lsp-rs-core", "perl-uri"])
            result, calls = run_check(repo, failing={"perl-lsp-rs-core"})
            self.assertEqual(result.returncode, 1, result.stderr + result.stdout)
            self.assertEqual(
                calls, ["--version", comparator_call("perl-lsp-rs-core"), comparator_call("perl-uri")]
            )
            self.assertIn("Breaking changes detected in perl-lsp-rs-core", result.stdout)
            self.assertIn("semver-pr: 1 ratchet crate(s) have breaking changes", result.stdout)
            self.assertIn("semver: perl-uri compatible", result.stdout)

    def test_empty_ratchet_list_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            write_min_repo(repo, [])
            result, calls = run_check(repo)
            self.assertEqual(result.returncode, 1, result.stderr + result.stdout)
            self.assertEqual(calls, ["--version"])
            self.assertIn("lists no crates", result.stdout)

    def test_duplicate_ratchet_entry_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            write_min_repo(repo, ["perl-uri", "perl-uri"])
            result, calls = run_check(repo)
            self.assertEqual(result.returncode, 1, result.stderr + result.stdout)
            self.assertEqual(calls, ["--version"])
            self.assertIn("lists a crate twice", result.stdout)

    def test_stale_cargo_refused_before_comparison(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            write_min_repo(repo, ["perl-uri"])
            result, calls = run_check(repo, cargo_version="1.70.0")
            self.assertEqual(result.returncode, 78, result.stderr + result.stdout)
            self.assertIn("the cargo this entrypoint resolved is older", result.stderr)
            self.assertEqual(calls, ["--version"])


class SemverPrWorkflowContractTests(unittest.TestCase):
    def test_ci_yml_invokes_script_without_swallowing_loop(self) -> None:
        workflow = CI_YML.read_text(encoding="utf-8").replace("\r\n", "\n")
        semver = workflow.split("\n  semver-pr:\n", 1)[1].split("\n  pr-smoke:", 1)[0]
        self.assertIn("bash scripts/ci/semver_pr_check.sh", semver)
        self.assertNotIn("continue-on-error: true", semver)
        # Old fail-open loop: warning-only else branch with no terminal exit.
        self.assertNotRegex(
            semver,
            r"else\s*\n\s*echo \"::warning::Breaking changes detected",
        )


if __name__ == "__main__":
    unittest.main()
