#!/usr/bin/env python3
"""Exercise the production refusal loop with controlled, network-free commands.

Only external reads, sleep and classifier exit statuses are fixtures. The Bash
control flow, 50-poll budget and final evaluation come directly from the workflow.
"""
from __future__ import annotations

from pathlib import Path
import json
import shutil
import subprocess
import sys
import tempfile
import textwrap
import unittest

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github/workflows/em-ci-routed-rust.yml"


def refusal_step(workflow: str) -> str:
    marker = "      - name: Probe main-red refusal\n"
    if workflow.count(marker) != 1:
        raise AssertionError("expected exactly one production refusal step")
    body = workflow.split(marker, 1)[1].split("        run: |\n", 1)[1]
    lines = []
    for line in body.splitlines():
        if line and not line.startswith("          "):
            break
        lines.append(line[10:] if line else "")
    script = "\n".join(lines).rstrip() + "\n"
    return script


def refusal_loop(workflow: str) -> str:
    script = refusal_step(workflow)
    entry = "set +e\nrun_refusal\n"
    if script.count(entry) != 1 or "run_refusal --final" not in script:
        raise AssertionError("refusal loop extraction lost its execution boundary")
    return entry + script.split(entry, 1)[1]


FIXTURES = r'''
set -u
read -r -a statuses <<< "$FIXTURE_STATUSES"
call=0
sleep_count=0
probe_dir="$FIXTURE_DIR"
REPOSITORY=fixture/refusal-exit
CANDIDATE_SHA=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
EFFECTIVE_WORKFLOW_TREE=cccccccccccccccccccccccccccccccccccccccc
harness_error() { echo "HARNESS_ERROR: $*" >&2; exit 97; }
run_refusal() {
  [ "$call" -lt "${#statuses[@]}" ] || harness_error "extra classifier call"
  if [ "$#" -eq 0 ]; then
    phase=normal
  elif [ "$#" -eq 1 ] && [ "$1" = --final ]; then
    phase=final
  else
    harness_error "unexpected classifier arguments"
  fi
  status="${statuses[$call]}"
  echo "FIXTURE_CALL:$call:$phase:$status"
  call=$((call + 1))
  if [ "$status" = SIGTERM ]; then
    "$BASH" --noprofile --norc -c 'kill -TERM "$$"'
    return $?
  fi
  return "$status"
}
sleep() {
  [ "$#" -eq 1 ] && [ "$1" = 30 ] || harness_error "unexpected sleep"
  sleep_count=$((sleep_count + 1))
  echo "FIXTURE_SLEEP:$sleep_count"
}
read_main_sha() { printf '%s\n' aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa; }
read_workflow_sha() {
  [ "$#" -eq 2 ] && [ "$1" = "$EFFECTIVE_WORKFLOW_TREE" ] && [ "$2" = candidate ] || harness_error "unexpected workflow read"
  printf '%s\n' dddddddddddddddddddddddddddddddddddddddd
}
gh() {
  # Exact argv and endpoint checks: never fall back to an installed gh client.
  [ "$#" -eq 8 ] || harness_error "unexpected gh argc"
  [ "$1" = api ] && [ "$2" = --paginate ] && [ "$3" = --slurp ] &&
    [ "$4" = -H ] && [ "$5" = 'Accept: application/vnd.github+json' ] &&
    [ "$6" = -H ] && [ "$7" = 'X-GitHub-Api-Version: 2022-11-28' ] || harness_error "unexpected gh argv"
  case "$8" in
    "repos/$REPOSITORY/commits/$CANDIDATE_SHA/check-runs?per_page=100"|"repos/$REPOSITORY/actions/workflows/ci.yml/runs?head_sha=$CANDIDATE_SHA&per_page=100") printf '{}\n' ;;
    *) harness_error "unexpected gh endpoint" ;;
  esac
}
'''


class MainRedRefusalExitTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.workflow = WORKFLOW.read_text(encoding="utf-8")
        cls.script = refusal_loop(cls.workflow)
        cls.bash = shutil.which("bash")
        if cls.bash is None:
            raise RuntimeError("Bash is required; this regression must not silently skip")

    def execute(self, statuses: list[int | str]) -> tuple[subprocess.CompletedProcess[str], list[str], int]:
        with tempfile.TemporaryDirectory(prefix="refusal-exit-") as directory:
            result = subprocess.run(
                [self.bash, "--noprofile", "--norc", "-eo", "pipefail", "-c",
                 textwrap.dedent(FIXTURES) + "\n" + self.script],
                # All commands in this boundary are builtins/functions. An unknown
                # command cannot reach an installed GitHub client or live network.
                env={"PATH": directory, "HOME": directory, "LC_ALL": "C",
                     "FIXTURE_DIR": directory,
                     "FIXTURE_STATUSES": " ".join(map(str, statuses))},
                cwd=directory, capture_output=True, text=True, timeout=5,
            )
            errors = "\n".join(p.read_text() for p in Path(directory).glob("*.err"))
            self.assertNotIn("HARNESS_ERROR", result.stdout + result.stderr + errors)
            self.assertNotIn("command not found", result.stderr + errors)
        calls = [line for line in result.stdout.splitlines() if line.startswith("FIXTURE_CALL:")]
        sleeps = sum(line.startswith("FIXTURE_SLEEP:") for line in result.stdout.splitlines())
        self.assertEqual(len(calls), len(statuses), result.stdout + result.stderr)
        return result, calls, sleeps

    def assert_decision(self, statuses: list[int | str], *, expected: int, polls: int = 0, final: bool = False) -> str:
        result, calls, sleeps = self.execute(statuses)
        self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
        self.assertEqual(sleeps, polls)
        self.assertEqual([":final:" in call for call in calls], [False] * (len(calls) - 1) + [final])
        return result.stdout

    def test_success_proceeds(self) -> None:
        self.assert_decision([0], expected=0)

    def test_explicit_refusal_blocks(self) -> None:
        self.assert_decision([1], expected=1)

    def test_every_unexpected_initial_exit_blocks(self) -> None:
        for status in range(3, 256):
            with self.subTest(status=status):
                output = self.assert_decision([status], expected=1)
                self.assertIn(f"exit {status}", output)
                self.assertIn("no valid terminal decision", output)

    def test_actual_classifier_subprocess_termination_blocks(self) -> None:
        output = self.assert_decision(["SIGTERM"], expected=1)
        self.assertIn("exit 143", output)

    def test_pending_then_success_proceeds(self) -> None:
        self.assert_decision([2, 0], expected=0, polls=1)

    def test_pending_then_refusal_blocks(self) -> None:
        self.assert_decision([2, 1], expected=1, polls=1)

    def test_unexpected_poll_exits_block(self) -> None:
        for status in (3, 127, 137):
            with self.subTest(status=status):
                output = self.assert_decision([2, status], expected=1, polls=1)
                self.assertIn(f"exit {status}", output)

    def test_final_refusal_after_all_polls_blocks(self) -> None:
        self.assert_decision([2] * 51 + [1], expected=1, polls=50, final=True)

    def test_final_success_remains_valid(self) -> None:
        self.assert_decision([2] * 51 + [0], expected=0, polls=50, final=True)

    def test_final_still_pending_blocks(self) -> None:
        output = self.assert_decision([2] * 52, expected=1, polls=50, final=True)
        self.assertIn("exit 2", output)

    def test_final_instrument_failure_blocks(self) -> None:
        output = self.assert_decision([2] * 51 + [137], expected=1, polls=50, final=True)
        self.assertIn("exit 137", output)

    def test_existing_required_step_runs_this_module(self) -> None:
        start = self.workflow.index("      - name: Prove rustfmt prevention contract\n")
        end = self.workflow.index("      - name: Probe main-red refusal\n", start)
        command = self.workflow[start:end]
        self.assertIn("python3 -m unittest", command)
        self.assertIn("scripts/ci/test_main_red_refusal_exit.py", command)
        self.assertIn("scripts/ci/test_main_red_refusal.py", command)


class MainRedRefusalCliTests(unittest.TestCase):
    """Run the workflow's actual invocation against the real Python classifier.

    API payloads and sleeps are fixtures; argument parsing, JSON loading,
    classification and finalization execute in a real child process. This does
    not exercise the earlier trusted-script download or live GitHub admission.
    """

    @classmethod
    def setUpClass(cls) -> None:
        workflow = WORKFLOW.read_text(encoding="utf-8")
        step = refusal_step(workflow)
        marker = "run_refusal() {\n"
        if step.count(marker) != 1:
            raise AssertionError("expected exactly one classifier invocation")
        cls.command = marker + step.split(marker, 1)[1].split("\n}\n", 1)[0] + "\n}\n"
        cls.script = refusal_loop(workflow)
        cls.bash = shutil.which("bash")
        if cls.bash is None:
            raise RuntimeError("Bash is required for classifier integration proof")

    @staticmethod
    def check_payload(sha: str, conclusion: str | None) -> str:
        names = ("meta", "foundation", "parser_stack", "analysis", "lsp", "support", "corpus", "policy")
        return json.dumps({"check_runs": [{
            "id": index,
            "name": f"CI Gate shard ({name})",
            "head_sha": sha,
            "details_url": "https://github.com/fixture/refusal-exit/actions/runs/101/job/1",
            "status": "completed" if conclusion else "in_progress",
            "conclusion": conclusion,
            "started_at": "2026-10-01T00:00:00Z",
            "app": {"id": 15368},
        } for index, name in enumerate(names, 1)]})

    def execute_cli(
        self, initial: str, polled: str, *, expected: int,
        calls: int, polls: int, final: bool = False, missing_interpreter_at: int = 0,
    ) -> subprocess.CompletedProcess[str]:
        with tempfile.TemporaryDirectory(prefix="refusal-cli-") as directory:
            root = Path(directory)
            main_sha, candidate_sha = "a" * 40, "b" * 40
            candidate_workflow = json.dumps({"workflow_runs": [{"id": 101, "head_sha": candidate_sha}]})
            payloads = {
                "main-runs.json": self.check_payload(main_sha, "failure"),
                "candidate-runs.json": initial,
                "main-workflow-runs.json": json.dumps({"workflow_runs": [{"id": 101, "head_sha": main_sha}]}),
                "candidate-workflow-runs.json": candidate_workflow,
            }
            for name, content in payloads.items():
                (root / name).write_text(content, encoding="utf-8")
            setup = r"""
TRUSTED_SCRIPT_AVAILABLE=true
TRUSTED_SCRIPT="$FIXTURE_CLASSIFIER"
MAIN_SHA_BEFORE=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
MAIN_SHA_AFTER="$MAIN_SHA_BEFORE"
MAIN_WORKFLOW_SHA=dddddddddddddddddddddddddddddddddddddddd
CANDIDATE_WORKFLOW_SHA="$MAIN_WORKFLOW_SHA"
python3() {
  call=$((call + 1))
  phase=normal
  [ "${!#}" != --final ] || phase=final
  echo "FIXTURE_CLI:$call:$phase"
  if [ "$call" -eq "$FIXTURE_MISSING_AT" ]; then
    "$FIXTURE_DIR/missing-python" "$@"
    return $?
  fi
  # This stdlib-only CLI must not inherit host sitecustomize or user packages.
  "$FIXTURE_PYTHON" -I -S "$@"
}
gh() {
  [ "$#" -eq 8 ] || harness_error "unexpected gh argc"
  [ "$1" = api ] && [ "$2" = --paginate ] && [ "$3" = --slurp ] &&
    [ "$4" = -H ] && [ "$5" = 'Accept: application/vnd.github+json' ] &&
    [ "$6" = -H ] && [ "$7" = 'X-GitHub-Api-Version: 2022-11-28' ] || harness_error "unexpected gh argv"
  case "$8" in
    "repos/$REPOSITORY/commits/$CANDIDATE_SHA/check-runs?per_page=100") printf '%s\n' "$FIXTURE_POLLED" ;;
    "repos/$REPOSITORY/actions/workflows/ci.yml/runs?head_sha=$CANDIDATE_SHA&per_page=100") printf '%s\n' "$FIXTURE_WORKFLOW" ;;
    *) harness_error "unexpected gh endpoint" ;;
  esac
}
"""
            result = subprocess.run(
                [self.bash, "--noprofile", "--norc", "-eo", "pipefail", "-c",
                 FIXTURES + setup + self.command + self.script],
                env={"PATH": directory, "HOME": directory, "LC_ALL": "C",
                     "FIXTURE_DIR": directory, "FIXTURE_STATUSES": "0",
                     "FIXTURE_PYTHON": sys.executable,
                     "FIXTURE_CLASSIFIER": str(Path(__file__).with_name("main_red_refusal.py").resolve()),
                     "FIXTURE_POLLED": polled, "FIXTURE_WORKFLOW": candidate_workflow,
                     "FIXTURE_MISSING_AT": str(missing_interpreter_at)},
                cwd=directory, capture_output=True, text=True, timeout=15,
            )
            errors = "\n".join(path.read_text() for path in root.glob("*.err"))
        output = result.stdout + result.stderr + errors
        self.assertNotIn("HARNESS_ERROR", output)
        self.assertNotIn("command not found", output)
        self.assertEqual(result.returncode, expected, output)
        trace = [line for line in result.stdout.splitlines() if line.startswith("FIXTURE_CLI:")]
        self.assertEqual(len(trace), calls, output)
        self.assertEqual(sum(line.startswith("FIXTURE_SLEEP:") for line in result.stdout.splitlines()), polls, output)
        self.assertEqual([line.endswith(":final") for line in trace], [False] * (calls - 1) + [final])
        if missing_interpreter_at:
            self.assertIn("missing-python", result.stderr)
            self.assertIn("exit 127", result.stdout)
        return result

    def test_real_success_and_policy_refusal(self) -> None:
        for conclusion, expected in (("success", 0), ("failure", 1)):
            with self.subTest(conclusion=conclusion):
                payload = self.check_payload("b" * 40, conclusion)
                self.execute_cli(payload, payload, expected=expected, calls=1, polls=0)

    def test_real_pending_to_success_or_refusal(self) -> None:
        for conclusion, expected in (("success", 0), ("failure", 1)):
            with self.subTest(conclusion=conclusion):
                self.execute_cli(
                    self.check_payload("b" * 40, None), self.check_payload("b" * 40, conclusion),
                    expected=expected, calls=2, polls=1,
                )

    def test_real_missing_candidate_finalizes_as_refusal(self) -> None:
        result = self.execute_cli('{"check_runs": []}', '{"check_runs": []}', expected=1, calls=52, polls=50, final=True)
        self.assertIn("blocked by recorded main-red shard refusal", result.stdout)

    def test_real_interpreter_failure_at_initial_poll_and_final(self) -> None:
        for position, calls, polls, final in ((1, 1, 0, False), (2, 2, 1, False), (52, 52, 50, True)):
            with self.subTest(position=position):
                pending = self.check_payload("b" * 40, None)
                self.execute_cli(pending, pending, expected=1, calls=calls, polls=polls, final=final, missing_interpreter_at=position)


if __name__ == "__main__":
    unittest.main()
