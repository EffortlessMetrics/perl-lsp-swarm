#!/usr/bin/env python3
"""Falsifiers for run_gate_shard.py."""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import re
import shlex
import signal
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from scripts.bash_binary import bash_binary  # noqa: E402  (path set above)
from unittest import mock

SCRIPT = Path(__file__).with_name("run_gate_shard.py")
SPEC = importlib.util.spec_from_file_location("run_gate_shard", SCRIPT)
assert SPEC and SPEC.loader
shard = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = shard
SPEC.loader.exec_module(shard)
SUBJECT = "a" * 40
REPO_ROOT = Path(
    os.environ.get("A3_REPO_ROOT", Path(__file__).resolve().parents[2])
)


def write_policy(
    root: Path,
    gates: dict[str, list[str]],
    *,
    schema_version: int = 1,
    source: str = "gate-shard-execution",
) -> Path:
    path = root / "policy.json"
    path.write_text(
        json.dumps(
            {
                "schema_version": schema_version,
                "source": source,
                "owner_issue": 8073,
                "migration_owner_issue": 4787,
                "gates": {
                    gate: {
                        "requires": requires,
                        "on_dependency_failure": "blocked_not_proven",
                    }
                    for gate, requires in gates.items()
                },
            }
        ),
        encoding="utf-8",
    )
    return path


def write_gate_policy(root: Path, rows: str) -> Path:
    path = root / "gate-policy.yaml"
    path.write_text(f"schema_version: 1\ngates:\n{rows}", encoding="utf-8")
    return path


def write_receipt_schema(root: Path) -> Path:
    path = root / "receipt.schema.json"
    path.write_text(
        json.dumps(
            {
                "required": [
                    "schema_version",
                    "metadata",
                    "gates",
                    "summary",
                ],
                "$defs": {
                    "metadata": {
                        "required": [
                            "timestamp",
                            "git_sha",
                            "git_branch",
                            "toolchain",
                            "platform",
                            "environment",
                        ]
                    },
                    "gate_result": {
                        "required": [
                            "gate_name",
                            "tier",
                            "status",
                            "duration_ms",
                            "command",
                        ],
                        "properties": {
                            "status": {
                                "enum": [
                                    "pass",
                                    "fail",
                                    "skip",
                                    "timeout",
                                    "error",
                                ]
                            },
                            "tier": {
                                "enum": [
                                    "commit",
                                    "pr_fast",
                                    "merge_gate",
                                    "nightly",
                                    "release",
                                ]
                            },
                        },
                    },
                    "summary": {
                        "required": [
                            "total_gates",
                            "passed",
                            "failed",
                            "skipped",
                            "total_duration_ms",
                            "overall_status",
                        ],
                        "properties": {
                            "overall_status": {
                                "enum": ["pass", "fail", "partial"]
                            }
                        },
                    },
                },
            }
        ),
        encoding="utf-8",
    )
    return path


def receipt_payload(
    gate: str,
    status: str,
    *,
    sha: str = SUBJECT,
    omit_metadata: bool = False,
    omit_summary: bool = False,
    omit_gate_field: str | None = None,
) -> dict[str, object]:
    gate_row: dict[str, object] = {
        "gate_name": gate,
        "tier": "merge_gate",
        "status": status,
        "duration_ms": 1,
        "command": f"fake {gate}",
        "exit_code": 0 if status in {"pass", "skip"} else 1,
    }
    if omit_gate_field:
        gate_row.pop(omit_gate_field, None)
    counts = {
        "passed": int(status == "pass"),
        "failed": int(status == "fail"),
        "skipped": int(status == "skip"),
        "timeout": int(status == "timeout"),
        "error": int(status == "error"),
    }
    payload: dict[str, object] = {
        "schema_version": "1.0.0",
        "gates": [gate_row],
    }
    if not omit_metadata:
        payload["metadata"] = {
            "timestamp": "2026-08-15T00:00:00Z",
            "git_sha": sha,
            "git_branch": "fixture",
            "toolchain": {"rustc_version": "rustc 1.95.0"},
            "platform": {"os": "linux", "arch": "x86_64"},
            "environment": {"type": "ci"},
        }
    if not omit_summary:
        payload["summary"] = {
            "total_gates": 1,
            **counts,
            "total_duration_ms": 1,
            "overall_status": "pass" if status in {"pass", "skip"} else "fail",
        }
    return payload


class FakeProcess:
    _next_pid = 10000

    def __init__(
        self,
        command: list[str],
        spec: dict[str, object],
        popen_options: dict[str, object],
    ) -> None:
        self.command = command
        self.spec = spec
        self.popen_options = popen_options
        self.returncode = int(spec.get("exit", 0))
        self.pid = FakeProcess._next_pid
        FakeProcess._next_pid += 1
        self.signals: list[int] = []
        self.terminated = 0
        self.killed = 0
        gate = command[command.index("--gate") + 1]
        receipt = Path(command[command.index("--receipt-path") + 1])
        receipt.parent.mkdir(parents=True, exist_ok=True)
        if spec.get("receipt", True):
            if spec.get("malformed"):
                receipt.write_text("{", encoding="utf-8")
            else:
                payload = receipt_payload(
                    str(spec.get("gate_name", gate)),
                    str(spec.get("status", "pass")),
                    sha=str(spec.get("sha", SUBJECT)),
                    omit_metadata=bool(spec.get("omit_metadata")),
                    omit_summary=bool(spec.get("omit_summary")),
                    omit_gate_field=(
                        str(spec["omit_gate_field"])
                        if spec.get("omit_gate_field")
                        else None
                    ),
                )
                if spec.get("schema_version") is not None:
                    payload["schema_version"] = spec["schema_version"]
                receipt.write_text(json.dumps(payload), encoding="utf-8")

    def wait(self, timeout: float | None = None) -> int:
        del timeout
        return self.returncode

    def poll(self) -> int:
        return self.returncode

    def send_signal(self, signum: int) -> None:
        self.signals.append(signum)

    def terminate(self) -> None:
        self.terminated += 1

    def kill(self) -> None:
        self.killed += 1


def run_direct(
    root: Path,
    behavior: dict[str, dict[str, object]],
    gates: list[str],
    *,
    dependencies: dict[str, list[str]] | None = None,
    clean_restored_receipts: bool = False,
) -> tuple[int, dict[str, object], list[str], list[dict[str, object]]]:
    policy = write_policy(root, dependencies or {gate: [] for gate in gates})
    receipt_schema = write_receipt_schema(root)
    rules = shard.load_execution_policy(policy, gates)
    contract = shard.load_receipt_contract(receipt_schema)
    runner = shard.ShardRunner(
        worktree_root=root,
        xtask=Path("target/debug/xtask"),
        gate_policy=policy,
        receipt_dir=root / "receipts",
        summary_path=root / "summary.json",
        subject_sha=SUBJECT,
        gates=gates,
        dependency_rules=rules,
        receipt_contract=contract,
        clean_restored_receipts=clean_restored_receipts,
    )
    invoked: list[str] = []
    options: list[dict[str, object]] = []

    def factory(command: list[str], **kwargs: object) -> FakeProcess:
        gate = command[command.index("--gate") + 1]
        invoked.append(gate)
        options.append(dict(kwargs))
        return FakeProcess(command, behavior[gate], dict(kwargs))

    with mock.patch.object(shard.subprocess, "Popen", side_effect=factory):
        status = runner.run()
    summary = json.loads((root / "summary.json").read_text(encoding="utf-8"))
    return status, summary, invoked, options


def fake_sleeping_xtask(root: Path, marker: Path) -> Path:
    path = root / "fake-xtask.py"
    path.write_text(
        textwrap.dedent(
            f"""\
            #!{sys.executable}
            import os
            import pathlib
            import time
            pathlib.Path({str(marker)!r}).write_text(str(os.getpid()), encoding="utf-8")
            time.sleep(60)
            """
        ),
        encoding="utf-8",
    )
    path.chmod(0o755)
    return path


LEDGER_CHECKER = Path(__file__).with_name("check_source_commit_api.py")
LEDGER_CHECKER_SPEC = importlib.util.spec_from_file_location(
    "check_source_commit_api", LEDGER_CHECKER
)
assert LEDGER_CHECKER_SPEC and LEDGER_CHECKER_SPEC.loader
ledger_checker = importlib.util.module_from_spec(LEDGER_CHECKER_SPEC)
sys.modules[LEDGER_CHECKER_SPEC.name] = ledger_checker
LEDGER_CHECKER_SPEC.loader.exec_module(ledger_checker)

COMBINED_TREE_JOB = "source-commit-api-ledger"
COMBINED_TREE_COMMAND = "python3 scripts/ci/check_source_commit_api.py"


def workflow_job_block(workflow_text: str, job: str) -> str:
    header = f"\n  {job}:\n"
    start = workflow_text.index(header) + 1
    rest = workflow_text[start:]
    newline = rest.find("\n")
    if newline < 0:
        return rest
    offset = newline + 1
    while True:
        next_nl = rest.find("\n", offset)
        if next_nl < 0:
            return rest
        line = rest[next_nl + 1 :]
        if (
            line.startswith("  ")
            and not line.startswith("   ")
            and not line.startswith("  #")
        ):
            return rest[:next_nl]
        offset = next_nl + 1


def source_commit_api_rollback_errors(workflow_text: str) -> list[str]:
    """The manual diagnostic and dormant rollback job must stay usable (#19862)."""
    errors: list[str] = []
    # The legacy runner supports installations without PyYAML. Match the entire
    # trigger block, including the immutable dispatch inputs, not a substring.
    lines = [
        line.rstrip()
        for line in workflow_text.splitlines()
        if line.strip() and not line.lstrip().startswith("#")
    ]
    events = []
    active = False
    for line in lines:
        if not line.startswith(" "):
            active = bool(re.match(r"^['\"]?on['\"]?\s*:", line))
        if active and not line.startswith("        description:"):
            events.append(line)
    if events != [
        "on:",
        "  workflow_dispatch:",
        "    inputs:",
        "      base_sha:",
        "        required: true",
        "        type: string",
        "      head_sha:",
        "        required: true",
        "        type: string",
    ]:
        errors.append("legacy CI must require a manual base and head only")
    try:
        job = workflow_job_block(workflow_text, COMBINED_TREE_JOB)
        shards = workflow_job_block(workflow_text, "merge-gate-shards")
    except ValueError:
        return errors + ["missing rollback or manual shard job"]

    guard = (
        "    if: >-\n"
        "      github.event_name == 'merge_group' ||\n"
        "      (github.event_name == 'push' && "
        "(github.ref == 'refs/heads/main' || github.ref == 'refs/heads/master'))\n"
        "    steps:"
    )
    if guard not in job:
        errors.append("rollback guard must cover merge groups and protected pushes")
    if "continue-on-error:" in job or job.count("if:") != 1:
        errors.append("rollback steps must be unconditional and blocking")
    ref = "${{ github.event_name == 'merge_group' && github.event.merge_group.head_sha || github.sha }}"
    if (
        not re.search(r"(?m)^        uses: actions/checkout@[a-f0-9]{40}\b", job)
        or re.findall(r"(?m)^          ref: (.*)$", job) != [ref]
        or re.findall(r"(?m)^          TREE_SHA: (.*)$", job) != [ref]
        or re.findall(r"(?m)^          EVENT_NAME: (.*)$", job) != ["${{ github.event_name }}"]
        or re.search(r"(?m)^          (repository|path):", job)
    ):
        errors.append("rollback must check out and diagnose the evaluated tree")

    # A command fragment can survive a commented exit, an early success or
    # a status overwrite. Check the actual run block, including the exit path.
    script = [
        line.strip()
        for line in job.partition("        run: |\n")[2].splitlines()
        if line.startswith("          ") and line.strip()
    ]
    expected = [
        "set +e",
        COMBINED_TREE_COMMAND,
        "status=$?",
        "set -e",
        'if [ "$status" -ne 0 ]; then',
        'echo "::error title=source_commit_api_check::source-commit API ledger check failed '
        'on the ${EVENT_NAME} tree (${TREE_SHA}); see checker output for the failure."',
        'exit "$status"',
        "fi",
    ]
    if script[:3] != expected[:3]:
        errors.append("rollback must run the checker and capture its status")
    elif script[3:5] != expected[3:5] or script[6:] != expected[6:]:
        errors.append("rollback must propagate the checker status")
    elif script[5] != expected[5]:
        errors.append("rollback diagnostic must point to the actual checker output")

    meta = re.search(r"(?m)^          - name: meta\n            gates: (.+)$", shards)
    if not meta or meta.group(1).split().count("source_commit_api_check") != 1:
        errors.append("manual meta shard must include the checker exactly once")
    checkout = shards.partition("    steps:\n")[2].partition("      - name:")[0]
    if (
        not re.search(r"(?m)^      - uses: actions/checkout@[a-f0-9]{40}\b", checkout)
        or re.findall(r"(?m)^          ref: (.*)$", checkout) != ["${{ github.sha }}"]
        or re.search(
            r"(?m)^        (if|continue-on-error):|^          (repository|path):", checkout
        )
    ):
        errors.append("manual shard must check out the dispatch SHA")
    expected_guard = (
        "needs.draft-pr-check.outputs.run_ci == 'true' && "
        "needs.preflight-latest-check.outputs.is_latest == 'true'"
    )
    if re.findall(r"(?m)^    if: (.*)$", shards) != [expected_guard] or re.search(
        r"(?m)^    continue-on-error:", shards
    ):
        errors.append("manual shard must retain its dispatch guard and blocking status")
    try:
        step = extract_gate_shard_runner_step(shards)
    except ValueError:
        return errors + ["missing manual runner step"]
    header, _, body = step.partition("        run: |\n")
    if re.search(r"(?m)^        (if|continue-on-error):", header) or re.findall(
        r"(?m)^        shell: (.*)$", header
    ) != ["bash"]:
        errors.append("manual runner must always block on failure")
    if re.findall(r"(?m)^          SHARD_GATES: (.*)$", header) != [
        "${{ matrix.gates }}"
    ] or re.findall(r"(?m)^          SHARD_NAME: (.*)$", header) != ["${{ matrix.name }}"]:
        errors.append("manual runner must use the declared matrix")
    # This is one reviewed Bash program. Match complete commands, including the
    # prelude that sets the subject and can otherwise reassign the matrix gates.
    # Fold only the workflow's indented continuations. Keep quoted text intact.
    # Bash ignores a backslash inside a comment. Preserve that newline so it
    # cannot absorb the next executable command during normalization.
    program = re.sub(r"(?m)^ *#.*$", "", body)
    commands = [
        line.lstrip()
        for line in re.sub(r" \\\n +", " ", program).splitlines()
        if line.strip()
    ]
    dispatch = [
        "set +e",
        "(",
        "while true; do",
        "sleep 30",
        '''printf 'ci-gate shard %s still running at %s\\n' "$SHARD_NAME" '''
        '''"$(date -u +'%Y-%m-%dT%H:%M:%SZ')"''',
        "done",
        ") &",
        "heartbeat_pid=$!",
        """trap 'kill "$heartbeat_pid" 2>/dev/null || true' EXIT""",
        '''subject_sha="$(git rev-parse 'HEAD^{commit}')"''',
        "rm -rf target/receipts/shards target/receipts/shard-summaries "
        "target/receipts/logs target/receipts/artifacts target/receipts/gate-failure-digest.md "
        "target/policy/non-rust-inventory.md target/policy/non-rust-inventory.json "
        '|| { echo "::error::cannot clear cache-restored target/receipts surfaces (#12085); '
        'refusing to run the shard over possibly stale logs/artifacts"; exit 1; }',
        "mkdir -p target/receipts/shards target/receipts/shard-summaries",
        "timeout --signal=TERM --kill-after=30s 1800s python3 scripts/ci/run_gate_shard.py "
        "--xtask target/debug/xtask --gate-policy .ci/gate-policy.yaml "
        "--receipt-dir target/receipts/shards "
        '--summary "target/receipts/shard-summaries/${SHARD_NAME}.json" '
        '--subject-sha "$subject_sha" --clean-restored-receipts $SHARD_GATES',
    ]
    if commands[: len(dispatch)] != dispatch:
        errors.append("manual runner must dispatch the matrix gates")
    elif commands[len(dispatch) :] != [
        "status=$?",
        'case "$status" in',
        "124)",
        'echo "::error::Shard hit the 30m inner watchdog; completed receipts '
        'and the partial shard summary remain available"',
        ";;",
        "137|143)",
        'echo "::error::Shard was cancelled by the runner or process group (exit $status)"',
        ";;",
        "esac",
        'exit "$status"',
    ]:
        errors.append("manual runner must propagate checker failure")
    return errors


def extract_gate_shard_runner_step(workflow_text: str) -> str:
    """Return the body of the "Run merge-gate shard with receipts" step.

    A missing guarded step raises, so callers fail visibly instead of
    skipping.  A terminal runner step has no subsequent named step; its body
    then extends to end-of-file (#11950).
    """
    start = workflow_text.index("      - name: Run merge-gate shard with receipts")
    try:
        end = workflow_text.index("      - name:", start + 1)
    except ValueError:
        return workflow_text[start:]
    return workflow_text[start:end]


class RunningFakeProcess:
    def __init__(self) -> None:
        self.pid = 4242
        self.signals: list[int] = []
        self.terminated = 0
        self.killed = 0

    def poll(self) -> None:
        return None

    def send_signal(self, signum: int) -> None:
        self.signals.append(signum)

    def terminate(self) -> None:
        self.terminated += 1

    def kill(self) -> None:
        self.killed += 1


class GateShardTests(unittest.TestCase):
    def test_required_producer_non_success_is_not_masked_by_later_success(self) -> None:
        for receipt_status, exit_code, result in (
            ("error", 1, "not_proven"),
            ("error", -signal.SIGTERM, "not_proven"),
            ("fail", 1, "failure"),
            ("timeout", 1, "timeout"),
            ("skip", 1, "not_proven"),
            ("pass", 1, "instrument_failure"),
            ("cancelled", 1, "instrument_failure"),
            ("unknown", 1, "instrument_failure"),
        ):
            with self.subTest(status=receipt_status, exit=exit_code):
                with tempfile.TemporaryDirectory() as tmp:
                    status, summary, invoked, _ = run_direct(
                        Path(tmp),
                        {
                            "producer": {"status": receipt_status, "exit": exit_code},
                            "later": {"status": "pass", "exit": 0},
                        },
                        ["producer", "later"],
                    )
                self.assertEqual(1, status, summary)
                self.assertEqual(["producer", "later"], invoked)
                self.assertEqual(
                    [result, "success"], [row["result"] for row in summary["gates"]]
                )
                self.assertEqual(exit_code, summary["gates"][0]["exit_code"])
                self.assertEqual("failed", summary["summary"]["overall_status"])
                self.assertEqual(["producer"], summary["summary"]["non_success_gates"])

    def test_zero_exit_skip_and_success_preserve_successful_shard(self) -> None:
        for gates in (["skipped", "passed"], ["passed", "skipped"]):
            with self.subTest(gates=gates):
                with tempfile.TemporaryDirectory() as tmp:
                    status, summary, invoked, _ = run_direct(
                        Path(tmp),
                        {
                            "skipped": {"status": "skip", "exit": 0},
                            "passed": {"status": "pass", "exit": 0},
                        },
                        gates,
                    )
                self.assertEqual(0, status, summary)
                self.assertEqual(gates, invoked)
                rows = {row["gate_name"]: row for row in summary["gates"]}
                self.assertEqual("not_proven", rows["skipped"]["result"])
                self.assertEqual("skip", rows["skipped"]["receipt_status"])
                self.assertEqual(0, rows["skipped"]["exit_code"])
                self.assertEqual("success", rows["passed"]["result"])
                self.assertEqual(["skipped"], summary["summary"]["non_success_gates"])

    def test_non_success_producer_blocks_dependent_and_fails_shard(self) -> None:
        for receipt_status, exit_code in (("error", 1), ("skip", 0)):
            with self.subTest(status=receipt_status):
                with tempfile.TemporaryDirectory() as tmp:
                    status, summary, invoked, _ = run_direct(
                        Path(tmp),
                        {
                            "producer": {"status": receipt_status, "exit": exit_code},
                            "later": {"status": "pass", "exit": 0},
                            # A blocked dependent must never be invoked.
                        },
                        ["dependent", "later", "producer"],
                        dependencies={"producer": [], "dependent": ["producer"], "later": []},
                    )
                self.assertEqual(1, status, summary)
                self.assertEqual(["later", "producer"], invoked)
                rows = {row["gate_name"]: row for row in summary["gates"]}
                self.assertEqual("not_proven", rows["producer"]["result"])
                self.assertEqual(receipt_status, rows["producer"]["receipt_status"])
                self.assertEqual("blocked_not_proven", rows["dependent"]["result"])
                self.assertEqual(["producer"], rows["dependent"]["blocked_by"])
                self.assertEqual("success", rows["later"]["result"])

    def test_unknown_cancelled_or_unstarted_observation_fails_closed(self) -> None:
        run_gate = shard.ShardRunner._run_gate
        for result, receipt_status, exit_code in (
            ("cancelled", None, None),
            ("unknown_result", "skip", 0),
            ("not_proven", None, None),
            ("blocked_not_proven", None, None),
        ):
            with self.subTest(result=result):
                def terminal_observation(
                    runner: shard.ShardRunner, gate: str
                ) -> shard.GateObservation:
                    if gate != "unproven":
                        return run_gate(runner, gate)
                    observed = runner._unstarted_observation(gate, message="terminal control")
                    observed.result = result
                    observed.receipt_status = receipt_status
                    observed.exit_code = exit_code
                    return observed

                with tempfile.TemporaryDirectory() as tmp:
                    with mock.patch.object(shard.ShardRunner, "_run_gate", terminal_observation):
                        status, summary, invoked, _ = run_direct(
                            Path(tmp),
                            {"later": {"status": "pass", "exit": 0}},
                            ["unproven", "later"],
                        )
                self.assertEqual(1, status, summary)
                self.assertEqual(["later"], invoked)
                self.assertEqual(
                    [result, "success"], [row["result"] for row in summary["gates"]]
                )

    def test_first_failure_does_not_mask_later_gates(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            status, summary, invoked, _ = run_direct(
                Path(tmp),
                {
                    "first": {"status": "fail", "exit": 1},
                    "second": {"status": "pass", "exit": 0},
                    "third": {"status": "fail", "exit": 1},
                },
                ["first", "second", "third"],
            )
        self.assertEqual(1, status)
        self.assertEqual(["first", "second", "third"], invoked)
        self.assertEqual(
            ["failure", "success", "failure"],
            [row["result"] for row in summary["gates"]],
        )
        self.assertEqual(
            ["first", "third"], summary["summary"]["non_success_gates"]
        )

    def test_dependency_failure_blocks_only_the_dependent_gate(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            status, summary, invoked, _ = run_direct(
                Path(tmp),
                {
                    "a": {"status": "fail", "exit": 1},
                    # Deliberately no behavior for b: invoking it would fail.
                    "c": {"status": "pass", "exit": 0},
                },
                ["b", "c", "a"],
                dependencies={"a": [], "b": ["a"], "c": []},
            )
        self.assertEqual(1, status)
        self.assertEqual(["c", "a"], invoked)
        rows = {row["gate_name"]: row for row in summary["gates"]}
        self.assertEqual("failure", rows["a"]["result"])
        self.assertEqual("blocked_not_proven", rows["b"]["result"])
        self.assertEqual(["a"], rows["b"]["blocked_by"])
        self.assertEqual("success", rows["c"]["result"])

    def test_timeout_result_does_not_mask_later_gate(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            status, summary, invoked, _ = run_direct(
                Path(tmp),
                {
                    "timed": {"status": "timeout", "exit": 1},
                    "later": {"status": "pass", "exit": 0},
                },
                ["timed", "later"],
            )
        self.assertEqual(1, status)
        self.assertEqual(["timed", "later"], invoked)
        self.assertEqual(
            ["timeout", "success"],
            [row["result"] for row in summary["gates"]],
        )

    def test_missing_receipt_is_instrument_failure_and_later_gate_runs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            status, summary, invoked, _ = run_direct(
                Path(tmp),
                {
                    "missing": {"receipt": False, "exit": 0},
                    "later": {"status": "pass", "exit": 0},
                },
                ["missing", "later"],
            )
        self.assertEqual(1, status)
        self.assertEqual(["missing", "later"], invoked)
        self.assertEqual("instrument_failure", summary["gates"][0]["result"])
        self.assertEqual("success", summary["gates"][1]["result"])

    def test_malformed_cross_subject_or_unbound_receipt_fails_closed(self) -> None:
        for spec in (
            {"malformed": True},
            {"sha": "b" * 40},
            {"omit_metadata": True},
        ):
            with self.subTest(spec=spec), tempfile.TemporaryDirectory() as tmp:
                status, summary, _, _ = run_direct(
                    Path(tmp), {"bad": {**spec, "exit": 0}}, ["bad"]
                )
            self.assertEqual(1, status)
            self.assertEqual("instrument_failure", summary["gates"][0]["result"])

    def test_incomplete_or_unsupported_receipt_fails_closed(self) -> None:
        for spec in (
            {"omit_summary": True},
            {"omit_gate_field": "command"},
            {"status": "success", "exit": 0},
            {"schema_version": "future"},
        ):
            with self.subTest(spec=spec), tempfile.TemporaryDirectory() as tmp:
                status, summary, _, _ = run_direct(
                    Path(tmp), {"bad": spec}, ["bad"]
                )
            self.assertEqual(1, status)
            self.assertEqual("instrument_failure", summary["gates"][0]["result"])

    def test_gates_producer_schema_version_is_accepted(self) -> None:
        # The `cargo xtask gates` producer emits its `GATES_RECEIPT_SCHEMA_VERSION`
        # constant (`gates.v1`); the Python shard validator must accept the same
        # shape so a producer bump in `xtask` does not silently fail every
        # CI gate shard. See #15337.
        from scripts.ci.run_gate_shard import (
            GATES_PRODUCER_SCHEMA_VERSION,
            GATES_PRODUCER_SCHEMA_VERSION_PATTERN,
        )

        self.assertEqual("gates.v1", GATES_PRODUCER_SCHEMA_VERSION)
        self.assertTrue(
            GATES_PRODUCER_SCHEMA_VERSION_PATTERN.fullmatch(
                GATES_PRODUCER_SCHEMA_VERSION
            )
        )
        for spec in (
            {"schema_version": "gates.v1"},
            {"schema_version": "gates.v2"},
        ):
            with self.subTest(spec=spec), tempfile.TemporaryDirectory() as tmp:
                status, summary, _, _ = run_direct(
                    Path(tmp), {"good": spec}, ["good"]
                )
            self.assertEqual(0, status, summary)
            self.assertEqual("success", summary["gates"][0]["result"])

    def test_unknown_schema_version_still_fails_closed(self) -> None:
        # The producer-accepted pattern is bounded; anything else is rejected.
        with tempfile.TemporaryDirectory() as tmp:
            status, summary, _, _ = run_direct(
                Path(tmp),
                {"bad": {"schema_version": "gates.beta"}},
                ["bad"],
            )
        self.assertEqual(1, status)
        self.assertEqual("instrument_failure", summary["gates"][0]["result"])

    def test_all_success_is_zero_and_deterministically_ordered(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            status, summary, invoked, options = run_direct(
                Path(tmp),
                {
                    "alpha": {"status": "pass", "exit": 0},
                    "beta": {"status": "pass", "exit": 0},
                },
                ["alpha", "beta"],
            )
        self.assertEqual(0, status)
        self.assertEqual(["alpha", "beta"], invoked)
        self.assertEqual("passed", summary["summary"]["overall_status"])
        self.assertEqual(["alpha", "beta"], summary["selected_gates"])
        self.assertEqual([shard._process_group_options(os.name)] * 2, options)

    def test_zero_exit_selected_skip_is_not_success(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            status, summary, _, _ = run_direct(
                Path(tmp),
                {"skipped": {"status": "skip", "exit": 0}},
                ["skipped"],
            )
        self.assertEqual(1, status)
        self.assertEqual("not_proven", summary["gates"][0]["result"])

    def test_receipt_summary_must_reconcile_with_gate_status(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            behavior = {"bad": {"status": "pass", "exit": 0}}
            policy = write_policy(root, {"bad": []})
            receipt_schema = write_receipt_schema(root)
            rules = shard.load_execution_policy(policy, ["bad"])
            contract = shard.load_receipt_contract(receipt_schema)
            runner = shard.ShardRunner(
                worktree_root=root,
                xtask=Path("target/debug/xtask"),
                gate_policy=policy,
                receipt_dir=root / "receipts",
                summary_path=root / "summary.json",
                subject_sha=SUBJECT,
                gates=["bad"],
                dependency_rules=rules,
                receipt_contract=contract,
            )

            def factory(command: list[str], **kwargs: object) -> FakeProcess:
                process = FakeProcess(command, behavior["bad"], dict(kwargs))
                receipt = root / "receipts/bad.json"
                payload = json.loads(receipt.read_text(encoding="utf-8"))
                payload["summary"]["passed"] = 0
                payload["summary"]["failed"] = 1
                receipt.write_text(json.dumps(payload), encoding="utf-8")
                return process

            with mock.patch.object(shard.subprocess, "Popen", side_effect=factory):
                status = runner.run()
            summary = json.loads((root / "summary.json").read_text(encoding="utf-8"))
        self.assertEqual(1, status)
        self.assertEqual("instrument_failure", summary["gates"][0]["result"])

    def test_process_group_options_are_cross_platform(self) -> None:
        self.assertEqual(
            {"start_new_session": True},
            shard._process_group_options("posix"),
        )
        with mock.patch.object(
            shard.subprocess, "CREATE_NEW_PROCESS_GROUP", 512, create=True
        ):
            self.assertEqual(
                {"creationflags": 512}, shard._process_group_options("nt")
            )

    def test_process_group_cleanup_is_cross_platform(self) -> None:
        posix_process = RunningFakeProcess()
        with mock.patch.object(shard.os, "killpg", create=True) as killpg:
            shard._terminate_process_group(
                posix_process, signal.SIGTERM, platform_name="posix"
            )
        self.assertEqual(2, killpg.call_count)

        windows_process = RunningFakeProcess()
        with mock.patch.object(
            shard.signal, "CTRL_BREAK_EVENT", 123, create=True
        ):
            shard._terminate_process_group(
                windows_process, signal.SIGTERM, platform_name="nt"
            )
        self.assertEqual([123], windows_process.signals)
        self.assertEqual(1, windows_process.terminated)
        self.assertEqual(1, windows_process.killed)

    def test_committed_execution_policy_matches_current_workflow_matrix(self) -> None:
        workflow = REPO_ROOT / ".github/workflows/ci.yml"
        policy = REPO_ROOT / ".ci/gate-shard-execution.json"
        text = workflow.read_text(encoding="utf-8")
        start = text.index("  merge-gate-shards:\n")
        end = text.index("    permissions:\n", start)
        matrix_gates: set[str] = set()
        for line in text[start:end].splitlines():
            stripped = line.strip()
            if stripped.startswith("gates: "):
                matrix_gates.update(stripped.removeprefix("gates: ").split())
        payload = json.loads(policy.read_text(encoding="utf-8"))
        self.assertEqual(matrix_gates, set(payload["gates"]))
        self.assertEqual(8073, payload["owner_issue"])
        self.assertEqual(4787, payload["migration_owner_issue"])

    def test_every_current_workflow_gate_preflights_against_exact_policy(self) -> None:
        workflow = REPO_ROOT / ".github/workflows/ci.yml"
        policy = REPO_ROOT / ".ci/gate-policy.yaml"
        text = workflow.read_text(encoding="utf-8")
        start = text.index("  merge-gate-shards:\n")
        end = text.index("    permissions:\n", start)
        selected: set[str] = set()
        for line in text[start:end].splitlines():
            stripped = line.strip()
            if stripped.startswith("gates: "):
                selected.update(stripped.removeprefix("gates: ").split())
        commands = shard.load_gate_commands(policy, sorted(selected), root=REPO_ROOT)
        self.assertEqual(selected, set(commands))
        self.assertTrue(all(commands.values()))

    def test_shard_command_propagates_exact_gate_policy_path(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = write_policy(root, {"alpha": []})
            receipt_schema = write_receipt_schema(root)
            runner = shard.ShardRunner(
                worktree_root=root,
                xtask=Path("target/debug/xtask"),
                gate_policy=policy,
                receipt_dir=root / "receipts",
                summary_path=root / "summary.json",
                subject_sha=SUBJECT,
                gates=["alpha"],
                dependency_rules=shard.load_execution_policy(policy, ["alpha"]),
                receipt_contract=shard.load_receipt_contract(receipt_schema),
            )
            command = runner._command("alpha")
        self.assertEqual(str(policy), command[command.index("--gate-policy") + 1])
        self.assertEqual(str(root), command[command.index("--worktree-root") + 1])

    def test_relocated_runner_passes_consumer_root_as_one_argument(self) -> None:
        # A transported executable may have a different compiled-source default.
        # The subprocess oracle records arguments; it is not an xtask emulator.
        with tempfile.TemporaryDirectory() as tmp:
            producer = Path(tmp) / "producer checkout"
            consumer = Path(tmp) / "consumer checkout ; literal"
            producer.mkdir()
            consumer.mkdir()
            observer = producer / "argument observer.py"
            observed = producer / "argv.json"
            observer.write_text(
                "import json, pathlib, sys\n"
                "pathlib.Path('argv.json').write_text(json.dumps(sys.argv[1:]))\n",
                encoding="utf-8",
            )
            policy = write_policy(consumer, {"alpha": []})
            schema = write_receipt_schema(consumer)
            runner = shard.ShardRunner(
                xtask=observer,
                worktree_root=consumer,
                gate_policy=policy,
                receipt_dir=consumer / "receipts",
                summary_path=consumer / "summary.json",
                subject_sha=SUBJECT,
                gates=["alpha"],
                dependency_rules=shard.load_execution_policy(policy, ["alpha"]),
                receipt_contract=shard.load_receipt_contract(schema),
            )
            subprocess.run([sys.executable, *runner._command("alpha")],
                           cwd=producer, check=True, capture_output=True)
            arguments = json.loads(observed.read_text(encoding="utf-8"))
            self.assertEqual(arguments[:3], ["--worktree-root", str(consumer), "gates"])
            self.assertEqual(arguments[arguments.index("--gate-policy") + 1], str(policy))
            self.assertEqual(arguments[arguments.index("--receipt-path") + 1],
                             str(consumer / "receipts/alpha.json"))
            self.assertEqual(1, arguments.count("--worktree-root"))
            self.assertEqual(runner._command("alpha"), shlex.split(runner._reproduce("alpha")))

    def test_current_tree_source_commit_api_gate_has_executable_policy_command(self) -> None:
        policy = REPO_ROOT / ".ci/gate-policy.yaml"
        commands = shard.load_gate_commands(
            policy,
            ["source_commit_api_check"],
            root=REPO_ROOT,
        )
        self.assertEqual(
            "python3 scripts/ci/check_source_commit_api.py",
            commands["source_commit_api_check"],
        )
        self.assertTrue((REPO_ROOT / "scripts/ci/check_source_commit_api.py").is_file())
        policy_text = policy.read_text(encoding="utf-8")
        policy_row = re.search(
            r"(?ms)^  - name: source_commit_api_check\n(?P<body>.*?)(?=^  - name:|\Z)",
            policy_text,
        )
        self.assertIsNotNone(policy_row)
        assert policy_row is not None
        self.assertIn("    tier: pr_fast\n", policy_row.group("body"))
        self.assertIn(
            "    command: python3 scripts/ci/check_source_commit_api.py\n",
            policy_row.group("body"),
        )
        execution = json.loads(
            (REPO_ROOT / ".ci/gate-shard-execution.json").read_text(encoding="utf-8")
        )
        self.assertEqual(
            {"requires": [], "on_dependency_failure": "blocked_not_proven"},
            execution["gates"]["source_commit_api_check"],
        )
        workflow = (REPO_ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        start = workflow.index("  merge-gate-shards:\n")
        end = workflow.index("    permissions:\n", start)
        lane: str | None = None
        lanes: dict[str, set[str]] = {}
        for line in workflow[start:end].splitlines():
            stripped = line.strip()
            if stripped.startswith("- name: "):
                lane = stripped.removeprefix("- name: ")
            elif lane is not None and stripped.startswith("gates: "):
                lanes[lane] = set(stripped.removeprefix("gates: ").split())
        self.assertEqual(
            ["meta"],
            [name for name, gates in lanes.items() if "source_commit_api_check" in gates],
        )
        runner_step = extract_gate_shard_runner_step(workflow)
        invocation_start = runner_step.index("python3 scripts/ci/run_gate_shard.py")
        invocation_end = runner_step.index("          status=$?", invocation_start)
        runner_invocation = runner_step[invocation_start:invocation_end]
        self.assertIn("--gate-policy .ci/gate-policy.yaml", runner_invocation)

    def test_source_commit_api_manual_diagnostic_and_rollback(self) -> None:
        workflow = (REPO_ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        self.assertEqual([], source_commit_api_rollback_errors(workflow))

    def test_source_commit_api_rejects_automatic_legacy_runs_and_broken_rollback(self) -> None:
        workflow = (REPO_ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        self.assertEqual([], source_commit_api_rollback_errors(workflow))
        for trigger in ("pull_request", "merge_group", "push"):
            with self.subTest(trigger=trigger):
                mutant = workflow.replace(
                    "on:\n  workflow_dispatch:", f"on:\n  {trigger}: {{}}\n  workflow_dispatch:", 1
                )
                self.assertNotEqual(workflow, mutant)
                self.assertEqual(
                    ["legacy CI must require a manual base and head only"],
                    source_commit_api_rollback_errors(mutant),
                )

        # Mutate only the intended job. Identical snippets occur in unrelated jobs.
        rollback = workflow_job_block(workflow, COMBINED_TREE_JOB)
        shards = workflow_job_block(workflow, "merge-gate-shards")
        runner = extract_gate_shard_runner_step(shards)
        for job, old, new, reason in (
            (rollback, "github.event_name == 'merge_group' ||", "false ||", "rollback guard"),
            (rollback, "github.event_name == 'push'", "false", "rollback guard"),
            (rollback, "refs/heads/master", "refs/heads/staging", "rollback guard"),
            (
                rollback,
                "uses: actions/checkout@",
                "uses: actions/cache@",
                "rollback must check out",
            ),
            (rollback, "TREE_SHA:", "# TREE_SHA:", "rollback must check out"),
            (rollback, "EVENT_NAME:", "# EVENT_NAME:", "rollback must check out"),
            (
                rollback,
                "EVENT_NAME: ${{ github.event_name }}",
                "EVENT_NAME: main",
                "rollback must check out",
            ),
            (rollback, COMBINED_TREE_COMMAND, "true", "rollback must run"),
            (rollback, "set +e", "exit 0\n          set +e", "rollback must run"),
            (rollback, 'exit "$status"', '# exit "$status"', "rollback must propagate"),
            (rollback, "status=$?", "status=$?\n          status=0", "rollback must propagate"),
            (
                rollback,
                "github.event.merge_group.head_sha",
                "github.event.pull_request.head.sha",
                "rollback must check out",
            ),
            (
                rollback,
                "    timeout-minutes:",
                "    continue-on-error: true\n    timeout-minutes:",
                "rollback steps",
            ),
            (rollback, 'exit "$status"', "exit 0", "rollback must propagate"),
            (
                rollback,
                "source-commit API ledger check failed",
                "ledger count drifted",
                "rollback diagnostic",
            ),
            (
                runner,
                "        shell: bash",
                "        if: false\n        shell: bash",
                "manual runner must always",
            ),
            (
                runner,
                "        shell: bash",
                "        continue-on-error: true\n        shell: bash",
                "manual runner must always",
            ),
            (runner, "${{ matrix.gates }}", "fmt", "manual runner must use"),
            (runner, "shell: bash", "shell: python", "manual runner must always"),
            (
                runner,
                "python3 scripts/ci/run_gate_shard.py",
                "echo python3 scripts/ci/run_gate_shard.py",
                "manual runner must dispatch",
            ),
            (
                runner,
                "timeout --signal=TERM",
                "exit 0\n          timeout --signal=TERM",
                "manual runner must dispatch",
            ),
            (runner, "$SHARD_GATES", "fmt", "manual runner must dispatch"),
            (
                runner,
                "$SHARD_GATES",
                "$SHARD_GATES; : $SHARD_GATES",
                "manual runner must dispatch",
            ),
            (
                runner,
                '--subject-sha "$subject_sha"',
                '--subject-sha "wrong"',
                "manual runner must dispatch",
            ),
            (
                runner,
                "timeout --signal=TERM",
                "SHARD_GATES=fmt\n          timeout --signal=TERM",
                "manual runner must dispatch",
            ),
            (
                runner,
                'summary remain available"',
                'summary remain available"; exit 0',
                "manual runner must propagate",
            ),
            (
                runner,
                '(exit $status)"',
                '(exit $status)"; status=0',
                "manual runner must propagate",
            ),
            (runner, "137|143)", "*) exec true ;; 137|143)", "manual runner must propagate"),
            (
                runner,
                'case "$status" in',
                '# note \\\n          exit 0\n          case "$status" in',
                "manual runner must propagate",
            ),
            (runner, 'exit "$status"', "exit 0", "manual runner must propagate"),
            (shards, "source_commit_api_check ", "", "manual meta shard"),
            (
                shards,
                "uses: actions/checkout@",
                "uses: actions/cache@",
                "manual shard must check out",
            ),
            (shards, "    if: needs.", "    if: false && needs.", "manual shard must retain"),
            (
                shards,
                "    strategy:",
                "    continue-on-error: true\n    strategy:",
                "manual shard must retain",
            ),
            (
                shards,
                "ref: ${{ github.sha }}",
                "ref: ${{ github.event.pull_request.head.sha }}",
                "manual shard must check out",
            ),
            (
                shards,
                "    if: needs.",
                "    if: github.event_name == 'pull_request' && needs.",
                "manual shard must retain",
            ),
        ):
            with self.subTest(job=job.splitlines()[0], change=old):
                mutant = workflow.replace(job, job.replace(old, new, 1), 1)
                self.assertNotEqual(workflow, mutant)
                errors = source_commit_api_rollback_errors(mutant)
                self.assertEqual(1, len(errors), errors)
                self.assertTrue(errors[0].startswith(reason), errors)

    def test_source_commit_api_counts_guarded_calls_as_canonical(self) -> None:
        ledger = ledger_checker.tomllib.loads(ledger_checker.LEDGER.read_text(encoding="utf-8"))
        canonical, compatibility, calls = ledger_checker.declared_apis(ledger)
        for name in ("index_initial_file_if_absent", "index_live_file_with_guard"):
            with self.subTest(method=name):
                methods = calls.findall(
                    f"index.{name}(url,text);"
                    f"index.{name}_extra(url,text);"
                    "index.index_file(url,text);"
                )
                self.assertEqual(methods, [name, "index_file"])
                self.assertIn(name, canonical)
                self.assertNotIn(name, compatibility)
                self.assertIn("index_file", compatibility)

    def test_compatibility_baseline_mismatch_names_ledger_file_and_per_file_counts(
        self,
    ) -> None:
        message = ledger_checker.compatibility_baseline_mismatch_message(
            ledger_path=ledger_checker.LEDGER_RELATIVE,
            ledger_baseline=707,
            compatibility=[
                ("crates/perl-workspace/benches/workspace_index_benchmark.rs", "index_file"),
                ("crates/perl-workspace/benches/workspace_index_benchmark.rs", "index_files_batch"),
                ("crates/perl-workspace/src/workspace/workspace_index.rs", "index_file"),
            ],
            owners=[
                {
                    "prefix": "crates/perl-workspace/benches",
                    "removal_condition": "benchmark contract is next revised",
                },
                {
                    "prefix": "crates/perl-workspace/src",
                    "removal_condition": "initial profile and internal tests use canonical initial names",
                },
            ],
        )
        self.assertIn("ledger=707, source=3", message)
        self.assertIn(
            "ledger file: .spec/11301-source-commit-api-and-caller-ledger/caller-ledger.toml",
            message,
        )
        self.assertIn("ledger field: compatibility_baseline=707", message)
        self.assertIn(
            "crates/perl-workspace/benches/workspace_index_benchmark.rs: 2",
            message,
        )
        self.assertIn(
            "crates/perl-workspace/src/workspace/workspace_index.rs: 1",
            message,
        )
        self.assertIn(
            "crates/perl-workspace/benches: benchmark contract is next revised",
            message,
        )
        self.assertIn(
            "initial profile and internal tests use canonical initial names",
            message,
        )
        self.assertIn("prefer burn-down", message)

    def test_multiline_commands_match_actual_yaml_loader(self) -> None:
        yaml_spec = importlib.util.find_spec("yaml")
        if yaml_spec is None:
            self.skipTest("PyYAML is unavailable for the parser recurrence oracle")
        import yaml

        policy = REPO_ROOT / ".ci/gate-policy.yaml"
        document = yaml.safe_load(policy.read_text(encoding="utf-8"))
        expected = {
            row["name"]: row["command"]
            for row in document["gates"]
            if row["name"] in {"nested_lock_check", "determinism_check"}
        }
        actual = shard._read_gate_command_specs(policy)
        self.assertEqual(expected, {name: actual[name] for name in expected})

    def test_fallback_parser_matches_multiline_commands_and_rejects_yaml_extensions(self) -> None:
        yaml_spec = importlib.util.find_spec("yaml")
        if yaml_spec is None:
            self.skipTest("PyYAML is unavailable for the fallback parity oracle")
        import yaml

        policy = REPO_ROOT / ".ci/gate-policy.yaml"
        document = yaml.safe_load(policy.read_text(encoding="utf-8"))
        expected = {
            row["name"]: row["command"]
            for row in document["gates"]
            if row["name"] in {"nested_lock_check", "determinism_check"}
        }
        with mock.patch.object(shard, "yaml", None):
            fallback = shard._read_gate_command_specs(policy)
            self.assertEqual(expected, {name: fallback[name] for name in expected})
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                comment_policy = write_gate_policy(
                    root,
                    "  - name: comment\n    command: echo # inline comment\n",
                )
                self.assertEqual(
                    "echo",
                    shard._read_gate_command_specs(comment_policy)["comment"],
                )
                for scalar in ("!!str echo", "&command echo"):
                    tagged_policy = write_gate_policy(
                        root,
                        "  - name: tagged\n    command: " + scalar + "\n",
                    )
                    with self.subTest(scalar=scalar), self.assertRaisesRegex(
                        ValueError, "YAML string"
                    ):
                        shard._read_gate_command_specs(tagged_policy)
                adjacent_policy = write_gate_policy(
                    root,
                    "  - name: adjacent\n    command: 'echo' 'outside'\n",
                )
                with mock.patch.object(shard, "yaml", None), self.assertRaisesRegex(
                    ValueError, "adjacent quoted"
                ):
                    shard._read_gate_command_specs(adjacent_policy)

    def test_fallback_parser_rejects_adjacent_double_quoted_scalars_without_pyyaml(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = write_gate_policy(
                root,
                '  - name: adjacent_double\n    command: "echo" "outside"\n',
            )
            with mock.patch.object(shard, "yaml", None), self.assertRaisesRegex(
                ValueError, "adjacent quoted"
            ):
                shard._read_gate_command_specs(policy)

    def test_gate_policy_preflight_rejects_qualified_unsafe_command_basenames(self) -> None:
        commands = ("./source", "./eval", "./exec", "./cd", "./alias")
        for command in commands:
            with self.subTest(command=command), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / "scripts/ci").mkdir(parents=True)
                (root / "scripts/ci/check.py").write_text("# check\n", encoding="utf-8")
                policy = write_gate_policy(
                    root,
                    "  - name: source_commit_api_check\n"
                    f"    command: {command} scripts/ci/check.py\n",
                )
                with self.assertRaisesRegex(ValueError, "unsupported shell command"):
                    shard.load_gate_commands(
                        policy,
                        ["source_commit_api_check"],
                        root=root,
                    )

    def test_repository_root_derivation_matches_xtask_from_subdirectory(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / ".ci").mkdir()
            (root / ".ci/gate-policy.yaml").write_text(
                "schema_version: 1\ngates:\n", encoding="utf-8"
            )
            (root / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")
            (root / "target/debug").mkdir(parents=True)
            nested = root / "scripts/ci"
            nested.mkdir(parents=True)
            derived = shard._repository_root_for_execution(
                Path("target/debug/xtask"),
                Path(".ci/gate-policy.yaml"),
                cwd=nested,
            )
        self.assertEqual(root.resolve(), derived)
        self.assertEqual(
            root / "target/debug/xtask",
            shard._path_from_repository_root(Path("target/debug/xtask"), root),
        )
        self.assertEqual(
            root / "receipts",
            shard._path_from_repository_root(Path("receipts"), root),
        )

    def test_absolute_nested_policy_uses_same_git_root_as_native_xtask(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            nested = root / "custom policies"
            nested.mkdir()
            policy = nested / "policy.yaml"
            policy.write_text("gates: []\n", encoding="utf-8")
            preliminary = shard._repository_root_for_execution(
                Path("/not-used/xtask"), policy,
            )
            self.assertEqual(root, shard._canonical_execution_root(preliminary))

    def test_main_preflights_nested_absolute_policy_against_git_root(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            nested = root / "custom policies"
            nested.mkdir()
            policy = write_gate_policy(nested,
                "  - name: alpha\n    command: python3 root_only_probe.py\n")
            (root / "root_only_probe.py").write_text("pass\n", encoding="utf-8")
            execution = write_policy(root, {"alpha": []})
            schema = write_receipt_schema(root)
            runner_type = mock.Mock()
            runner_type.return_value.run.return_value = 0
            with (mock.patch.object(shard, "ShardRunner", runner_type),
                  mock.patch.object(shard.signal, "signal")):
                status = shard.main([
                    "--xtask", "/artifact/xtask", "--gate-policy", str(policy),
                    "--execution-policy", str(execution),
                    "--receipt-schema", str(schema),
                    "--receipt-dir", "receipts", "--summary", "summary.json", "alpha",
                ])
            self.assertEqual(0, status)
            self.assertEqual(root, runner_type.call_args.kwargs["worktree_root"])
            self.assertEqual(root / "receipts", runner_type.call_args.kwargs["receipt_dir"])
            self.assertEqual(policy, runner_type.call_args.kwargs["gate_policy"])

    def test_execution_root_refuses_non_repository(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaisesRegex(ValueError, "Git worktree root"):
                shard._canonical_execution_root(Path(tmp))

    def test_main_rebases_relative_launch_paths_from_subdirectory(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            (root / ".ci").mkdir()
            (root / ".ci/gate-policy.yaml").write_text(
                "schema_version: 1\ngates:\n"
                "  - name: alpha\n"
                "    command: echo alpha\n",
                encoding="utf-8",
            )
            (root / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")
            execution_policy = write_policy(root, {"alpha": []})
            receipt_schema = write_receipt_schema(root)
            nested = root / "scripts/ci"
            nested.mkdir(parents=True)
            runner_type = mock.Mock()
            runner_type.return_value.run.return_value = 0
            with (
                mock.patch.object(shard.Path, "cwd", return_value=nested),
                mock.patch.object(shard, "ShardRunner", runner_type),
                mock.patch.object(shard.signal, "signal"),
            ):
                status = shard.main(
                    [
                        "--xtask",
                        "target/debug/xtask",
                        "--receipt-dir",
                        "receipts",
                        "--summary",
                        "summary.json",
                        "--execution-policy",
                        str(execution_policy.relative_to(root)),
                        "--receipt-schema",
                        str(receipt_schema.relative_to(root)),
                        "--gate-policy",
                        ".ci/gate-policy.yaml",
                        "alpha",
                    ]
                )
            self.assertEqual(0, status)
            kwargs = runner_type.call_args.kwargs
        self.assertEqual(root / "target/debug/xtask", kwargs["xtask"])
        self.assertEqual(root / "receipts", kwargs["receipt_dir"])
        self.assertEqual(root / "summary.json", kwargs["summary_path"])
        self.assertEqual(root / ".ci/gate-policy.yaml", kwargs["gate_policy"])
        self.assertEqual(root.resolve(), kwargs["worktree_root"])

    def test_gate_policy_preflight_rejects_missing_row(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            policy = write_gate_policy(
                Path(tmp),
                "  - name: other\n    command: echo\n",
            )
            with self.assertRaisesRegex(ValueError, "no gate-policy row"):
                shard.load_gate_commands(policy, ["source_commit_api_check"], root=Path(tmp))

    def test_gate_policy_preflight_rejects_missing_command(self) -> None:
        for rows, message in (
            ("  - name: source_commit_api_check\n", "no executable command"),
            ("  - name: source_commit_api_check\n    command:\n", "YAML string"),
        ):
            with self.subTest(rows=rows), tempfile.TemporaryDirectory() as tmp:
                policy = write_gate_policy(Path(tmp), rows)
                with self.assertRaisesRegex(ValueError, message):
                    shard.load_gate_commands(
                        policy,
                        ["source_commit_api_check"],
                        root=Path(tmp),
                    )

    def test_gate_policy_preflight_rejects_non_string_command_types(self) -> None:
        for scalar in (
            "true",
            "null",
            "42",
            "0x10",
            "0x10_00",
            "1_000",
            ".inf",
            "2026-08-21",
            "2026-08-21T12:34:56Z",
            "2026-08-21 12:34:56+00:00",
            "1:20",
            "1:20:30",
            "&command_anchor python3 scripts/check.py",
            "*command_anchor",
            "true # inline comment",
            "0x10 # inline comment",
            "[]",
            "{}",
        ):
            with self.subTest(scalar=scalar), tempfile.TemporaryDirectory() as tmp:
                policy = write_gate_policy(
                    Path(tmp),
                    "  - name: source_commit_api_check\n"
                    f"    command: {scalar}\n",
                )
                with self.assertRaisesRegex(ValueError, "YAML string"):
                    shard.load_gate_commands(
                        policy,
                        ["source_commit_api_check"],
                        root=Path(tmp),
                    )

    def test_gate_policy_preflight_rejects_yaml_block_scalar_indicators(self) -> None:
        for indicator in ("|2", ">-2", ">+4"):
            with self.subTest(indicator=indicator), tempfile.TemporaryDirectory() as tmp:
                policy = write_gate_policy(
                    Path(tmp),
                    "  - name: source_commit_api_check\n"
                    f"    command: {indicator}\n",
                )
                with self.assertRaisesRegex(ValueError, "YAML block scalar"):
                    shard.load_gate_commands(
                        policy,
                        ["source_commit_api_check"],
                        root=Path(tmp),
                    )

    def test_gate_policy_preflight_rejects_missing_referenced_command_path(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            policy = write_gate_policy(
                Path(tmp),
                "  - name: source_commit_api_check\n"
                "    command: python3 scripts/ci/missing.py\n",
            )
            with self.assertRaisesRegex(ValueError, "missing command path"):
                shard.load_gate_commands(
                    policy,
                    ["source_commit_api_check"],
                    root=Path(tmp),
                )

    def test_gate_policy_preflight_rejects_missing_path_after_interpreter_option(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            policy = write_gate_policy(
                Path(tmp),
                "  - name: source_commit_api_check\n"
                "    command: python3 -u scripts/ci/missing.py\n",
            )
            with self.assertRaisesRegex(ValueError, "missing command path"):
                shard.load_gate_commands(
                    policy,
                    ["source_commit_api_check"],
                    root=Path(tmp),
                )

    def test_gate_policy_preflight_rejects_missing_explicit_input_path(self) -> None:
        for command, message in (
            ("cargo run --manifest .ci/missing-manifest.txt", "missing command path"),
            ("cargo run --manifest", "missing its value"),
        ):
            with self.subTest(command=command), tempfile.TemporaryDirectory() as tmp:
                policy = write_gate_policy(
                    Path(tmp),
                    "  - name: source_commit_api_check\n"
                    f"    command: {command}\n",
                )
                with self.assertRaisesRegex(ValueError, message):
                    shard.load_gate_commands(
                        policy,
                        ["source_commit_api_check"],
                        root=Path(tmp),
                    )

    def test_gate_policy_preflight_confines_output_option_paths(self) -> None:
        flags = (
            "--artifact-dir",
            "--json-out",
            "--log-path",
            "--output",
            "--receipt-dir",
            "--receipt-path",
            "--report",
            "--summary",
            "--output-path",
        )
        for flag in flags:
            for form in ("separate", "equals"):
                with self.subTest(flag=flag, form=form), tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    (root / "scripts/ci").mkdir(parents=True)
                    (root / "scripts/ci/check.py").write_text("# check\n", encoding="utf-8")
                    value = "../outside.log"
                    option = f"{flag} {value}" if form == "separate" else f"{flag}={value}"
                    policy = write_gate_policy(
                        root,
                        "  - name: output_path\n"
                        f"    command: python3 scripts/ci/check.py {option}\n",
                    )
                    with self.assertRaisesRegex(ValueError, "checked-out tree"):
                        shard.load_gate_commands(policy, ["output_path"], root=root)

    def test_gate_policy_preflight_confines_optional_receipt_paths(self) -> None:
        for command in (
            "python3 scripts/ci/check.py --receipt ../outside.json",
            "python3 scripts/ci/check.py --receipt=../outside.json",
        ):
            with self.subTest(command=command), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / "scripts/ci").mkdir(parents=True)
                (root / "scripts/ci/check.py").write_text("# check\n", encoding="utf-8")
                policy = write_gate_policy(
                    root,
                    "  - name: receipt_path\n"
                    f"    command: {command}\n",
                )
                with self.assertRaisesRegex(ValueError, "checked-out tree"):
                    shard.load_gate_commands(policy, ["receipt_path"], root=root)

    def test_gate_policy_preflight_rejects_windows_nested_cmd_wrappers(self) -> None:
        for command in (
            "cmd /C python3 ../outside.py",
            "cmd.exe /C python3 ../outside.py",
            "cmd.exe /c scripts/ci/missing.py",
        ):
            with self.subTest(command=command), tempfile.TemporaryDirectory() as tmp:
                policy = write_gate_policy(
                    Path(tmp),
                    "  - name: source_commit_api_check\n"
                    f"    command: {command}\n",
                )
                with self.assertRaisesRegex(ValueError, "nested-shell wrapper"):
                    shard.load_gate_commands(
                        policy,
                        ["source_commit_api_check"],
                        root=Path(tmp),
                    )

    def test_gate_policy_preflight_rejects_extensionless_and_incomplete_paths(self) -> None:
        for command, message in (
            ("python3 missing_script", "missing command path"),
            ("python3", "missing its script path"),
            ("python3 -W", "missing its value"),
            ("cargo --output", "missing its value"),
            ("cargo --receipt-path", "missing its value"),
            ("cargo --output --manifest", "missing its value"),
        ):
            with self.subTest(command=command), tempfile.TemporaryDirectory() as tmp:
                policy = write_gate_policy(
                    Path(tmp),
                    "  - name: source_commit_api_check\n"
                    f"    command: {command}\n",
                )
                with self.assertRaisesRegex(ValueError, message):
                    shard.load_gate_commands(
                        policy,
                        ["source_commit_api_check"],
                        root=Path(tmp),
                    )

    def test_gate_policy_preflight_supports_shell_wrappers_and_comments(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "scripts/ci").mkdir(parents=True)
            (root / "scripts/ci/first.sh").write_text("#!/bin/sh\n", encoding="utf-8")
            (root / "scripts/ci/second.sh").write_text("#!/bin/sh\n", encoding="utf-8")
            policy = write_gate_policy(
                root,
                "  - name: first\n"
                "    command: bash -u scripts/ci/first.sh # inline comment\n"
                "# A top-level YAML comment must not end the gates sequence.\n"
                "  - name: second\n"
                "    command: sh ./scripts/ci/second.sh\n",
            )
            commands = shard.load_gate_commands(policy, ["first", "second"], root=root)
            self.assertEqual(
                "bash -u scripts/ci/first.sh",
                commands["first"],
            )
            self.assertEqual("sh ./scripts/ci/second.sh", commands["second"])

    def test_gate_policy_preflight_decodes_yaml_single_quote_escaping(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = write_gate_policy(
                root,
                "  - name: quoted\n"
                "    command: 'echo ''ok'''\n",
            )
            commands = shard.load_gate_commands(policy, ["quoted"], root=root)
            self.assertEqual("echo 'ok'", commands["quoted"])

    def test_gate_policy_preflight_rejects_path_outside_checked_out_tree(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            parent = Path(tmp)
            root = parent / "repo"
            root.mkdir()
            (parent / "outside.py").write_text("# outside\n", encoding="utf-8")
            policy = write_gate_policy(
                root,
                "  - name: source_commit_api_check\n"
                "    command: python3 ../outside.py\n",
            )
            with self.assertRaisesRegex(ValueError, "outside checked-out tree"):
                shard.load_gate_commands(
                    policy,
                    ["source_commit_api_check"],
                    root=root,
                )

    def test_gate_policy_preflight_rejects_unresolvable_shell_expansion(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            policy = write_gate_policy(
                Path(tmp),
                "  - name: source_commit_api_check\n"
                "    command: python3 $SCRIPT\n",
            )
            with self.assertRaisesRegex(ValueError, "shell expansion"):
                shard.load_gate_commands(
                    policy,
                    ["source_commit_api_check"],
                    root=Path(tmp),
                )

    def test_gate_policy_preflight_rejects_ambiguous_hash_and_windows_expansion(self) -> None:
        commands = (
            "python3 scripts/ci/check.py#comment; echo outside",
            "python3 scripts/ci/check.py;#comment; echo outside",
            "python3 %SCRIPT%",
            "%ComSpec% /C python3 ../outside.py",
        )
        for command in commands:
            with self.subTest(command=command), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / "scripts/ci").mkdir(parents=True)
                (root / "scripts/ci/check.py").write_text("# check\n", encoding="utf-8")
                policy = write_gate_policy(
                    root,
                    "  - name: source_commit_api_check\n"
                    f"    command: {command}\n",
                )
                with self.assertRaises(ValueError):
                    shard.load_gate_commands(
                        policy,
                        ["source_commit_api_check"],
                        root=root,
                    )

    def test_gate_policy_preflight_only_allows_structured_determinism_log(self) -> None:
        for command in (
            "python3 scripts/ci/check.py --output run_${i}.log",
            "echo run_${i}.log",
        ):
            with self.subTest(command=command), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / "scripts/ci").mkdir(parents=True)
                (root / "scripts/ci/check.py").write_text("# check\n", encoding="utf-8")
                policy = write_gate_policy(
                    root,
                    "  - name: dynamic_output\n"
                    f"    command: {command}\n",
                )
                with self.assertRaisesRegex(ValueError, "expansion"):
                    shard.load_gate_commands(policy, ["dynamic_output"], root=root)

    def test_gate_policy_preflight_rejects_dynamic_separators_and_constructs(self) -> None:
        commands = (
            ("${GATE_SCRIPT}", "shell brace expansion"),
            ("echo ; ${GATE_SCRIPT}", "shell brace expansion"),
            ("echo; ${GATE_SCRIPT}", "shell brace expansion"),
            (
                "python3 scripts/ci/check.py ; ${GATE_SCRIPT}",
                "shell brace expansion",
            ),
            ("echo &&", "shell separator"),
            ("echo ||", "shell separator"),
            ("echo |", "shell separator"),
            (
                "while true; do python3 scripts/ci/check.py; done",
                "unsupported shell construct",
            ),
            (
                "python3 scripts/ci/check.py [[ -f scripts/ci/check.py ]]",
                "unsupported shell construct",
            ),
        )
        for command, message in commands:
            with self.subTest(command=command), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / "scripts/ci").mkdir(parents=True)
                (root / "scripts/ci/check.py").write_text("# check\n", encoding="utf-8")
                policy = write_gate_policy(
                    root,
                    "  - name: source_commit_api_check\n"
                    f"    command: {command}\n",
                )
                with self.assertRaisesRegex(ValueError, message):
                    shard.load_gate_commands(
                        policy,
                        ["source_commit_api_check"],
                        root=root,
                    )

    def test_gate_policy_preflight_rejects_assignments_grouping_globs_and_windows_paths(self) -> None:
        commands = (
            "FOO=bar python3 scripts/ci/check.py",
            "if FOO=bar; then python3 scripts/ci/check.py; fi",
            "then FOO=bar python3 scripts/ci/check.py",
            "for FOO=bar in one; do python3 scripts/ci/check.py; done",
            "else FOO=bar python3 scripts/ci/check.py",
            "echo ( python3 scripts/ci/check.py )",
            "python3 scripts/ci/check.py {one,two}",
            "python3 scripts/ci/check.py *.py",
            "python3 scripts/ci/check.py [abc]",
            "python3 scripts\\ci\\check.py",
            "python3 C:\\outside.py",
            "python3 scripts/ci/check.py --output-path ..\\outside.log",
            "!!str python3 scripts/ci/check.py",
        )
        for command in commands:
            with self.subTest(command=command), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / "scripts/ci").mkdir(parents=True)
                (root / "scripts/ci/check.py").write_text("# check\n", encoding="utf-8")
                policy = write_gate_policy(
                    root,
                    "  - name: unsafe\n"
                    f"    command: {command}\n",
                )
                with self.assertRaises(ValueError):
                    shard.load_gate_commands(policy, ["unsafe"], root=root)

    def test_gate_policy_preflight_rejects_command_wrapper_operands_with_existing_fixture(
        self,
    ) -> None:
        for command in (
            "command scripts/ci/check.py",
            "command python3 scripts/ci/check.py",
        ):
            with self.subTest(command=command), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / "scripts/ci").mkdir(parents=True)
                (root / "scripts/ci/check.py").write_text("# check\n", encoding="utf-8")
                policy = write_gate_policy(
                    root,
                    "  - name: wrapper\n"
                    f"    command: {command}\n",
                )
                with self.assertRaisesRegex(ValueError, "nested-shell wrapper"):
                    shard.load_gate_commands(policy, ["wrapper"], root=root)

    def test_gate_policy_preflight_rejects_exe_wrapper_aliases_with_existing_fixture(
        self,
    ) -> None:
        for command in (
            "command.exe scripts/ci/check.py",
            "env.exe -- scripts/ci/check.py",
            "timeout.exe 1 python3 scripts/ci/check.py",
            "xargs.exe python3 scripts/ci/check.py",
        ):
            with self.subTest(command=command), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / "scripts/ci").mkdir(parents=True)
                (root / "scripts/ci/check.py").write_text("# check\n", encoding="utf-8")
                policy = write_gate_policy(
                    root,
                    "  - name: wrapper\n"
                    f"    command: {command}\n",
                )
                with self.assertRaisesRegex(ValueError, "nested-shell wrapper"):
                    shard.load_gate_commands(policy, ["wrapper"], root=root)

    def test_gate_policy_preflight_rejects_missing_input_redirect_targets(self) -> None:
        for command, message in (
            ("python3 scripts/ci/check.py < scripts/ci/missing.txt", "missing input path"),
            ("python3 scripts/ci/check.py <../outside.txt", "checked-out tree"),
            ("python3 scripts/ci/check.py <", "missing its target"),
            ("python3 scripts/ci/check.py <~/outside.txt", "tilde expansion"),
            ("python3 scripts/ci/check.py >~/outside.log", "tilde expansion"),
        ):
            with self.subTest(command=command), tempfile.TemporaryDirectory() as tmp:
                parent = Path(tmp)
                root = parent / "repo"
                root.mkdir()
                (root / "scripts/ci").mkdir(parents=True)
                (root / "scripts/ci/check.py").write_text("# check\n", encoding="utf-8")
                (parent / "outside.txt").write_text("outside\n", encoding="utf-8")
                policy = write_gate_policy(
                    root,
                    "  - name: source_commit_api_check\n"
                    f"    command: {command}\n",
                )
                with self.assertRaisesRegex(ValueError, message):
                    shard.load_gate_commands(
                        policy,
                        ["source_commit_api_check"],
                        root=root,
                    )

    def test_gate_policy_preflight_tracks_env_assignment_wrappers(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "scripts/ci").mkdir(parents=True)
            (root / "scripts/ci/check.py").write_text("# check\n", encoding="utf-8")
            policy = write_gate_policy(
                root,
                "  - name: normal\n"
                "    command: env NAME=foo.py python3 scripts/ci/check.py\n"
                "  - name: after_options\n"
                "    command: env -- NAME=foo.py python3 scripts/ci/check.py\n",
            )
            commands = shard.load_gate_commands(
                policy,
                ["normal", "after_options"],
                root=root,
            )
            self.assertEqual(
                "env NAME=foo.py python3 scripts/ci/check.py",
                commands["normal"],
            )
            self.assertEqual(
                "env -- NAME=foo.py python3 scripts/ci/check.py",
                commands["after_options"],
            )

    def test_gate_policy_preflight_rejects_nested_shell_and_unsafe_wrappers(self) -> None:
        commands = (
            ("bash -c 'python3 scripts/ci/check.py'", "nested interpreter command"),
            ("env -S 'python3 scripts/ci/check.py'", "env -S"),
            ("env NAME=foo.py python3 ../outside.py", "outside checked-out tree"),
            ("python3 -uscripts/ci/check.py", "attached interpreter option"),
            ("python3 scripts/ci/check.py > ../outside.log", "checked-out tree"),
            ("python3 scripts/ci/check.py >../outside.log", "checked-out tree"),
            ("python3 scripts/ci/check.py >>../outside.log", "checked-out tree"),
            ("python3 scripts/ci/check.py &> ../outside.log", "Bash redirection"),
            ("python3 scripts/ci/check.py &>> ../outside.log", "Bash redirection"),
            ("python3 scripts/ci/check.py >| ../outside.log", "Bash redirection"),
            ("python3 scripts/ci/check.py `pwd`", "backtick substitution"),
            ("python3 -m missing_module", "nested interpreter command"),
            ("cd scripts/ci && python3 scripts/ci/check.py", "unsupported shell command"),
            ("alias py=python3; py scripts/ci/check.py", "unsupported shell command"),
            ("pwsh -Command 'python3 scripts/ci/check.py'", "nested interpreter command"),
            ("pwsh -File ../outside.ps1", "checked-out tree"),
            ("powershell.exe -Command 'python3 scripts/ci/check.py'", "nested interpreter command"),
            ("powershell.exe -File ../outside.ps1", "checked-out tree"),
            ("call python3 scripts/ci/check.py", "nested-shell wrapper"),
            ("start python3 scripts/ci/check.py", "nested-shell wrapper"),
            ('"%ComSpec% /C python3 scripts/ci/check.py"', "dynamic shell expansion"),
            ("python3 scripts/ci/check.py ;; echo ok", "malformed shell punctuation"),
            ("python3 scripts/ci/check.py ;& echo ok", "malformed shell punctuation"),
            ("python3 scripts/ci/check.py ;;& echo ok", "malformed shell punctuation"),
            ("python3 scripts/ci/check.py &&& echo ok", "malformed shell punctuation"),
            ("python3 scripts/ci/check.py ||| echo ok", "malformed shell punctuation"),
            ("python3 scripts/ci/check.py ;;;; echo ok", "malformed shell punctuation"),
            ("python3 scripts/ci/check.py &&&& echo ok", "malformed shell punctuation"),
            ("python3 scripts/ci/check.py |||| echo ok", "malformed shell punctuation"),
            ("python3 scripts/ci/check.py |& echo ok", "malformed shell punctuation"),
            ("python3 scripts/ci/check.py <>", "malformed shell punctuation"),
            ("xargs bash -c 'python3 scripts/ci/check.py'", "nested-shell wrapper"),
            ("nice python3 scripts/ci/check.py", "nested-shell wrapper"),
            ("nohup python3 scripts/ci/check.py", "nested-shell wrapper"),
            ("setsid python3 scripts/ci/check.py", "nested-shell wrapper"),
            ("parallel python3 scripts/ci/check.py", "nested-shell wrapper"),
            ("busybox sh scripts/ci/check.py", "nested-shell wrapper"),
            ("sudo python3 scripts/ci/check.py", "nested-shell wrapper"),
            ("chroot ../outside python3 scripts/ci/check.py", "nested-shell wrapper"),
            ("taskset -c 0 python3 scripts/ci/check.py", "nested-shell wrapper"),
            ("stdbuf -oL python3 scripts/ci/check.py", "nested-shell wrapper"),
            ("time python3 scripts/ci/check.py", "nested-shell wrapper"),
            (
                "find . -exec bash -c 'python3 scripts/ci/check.py' {} +",
                "find -exec",
            ),
            ("command bash -c 'python3 scripts/ci/check.py'", "nested-shell wrapper"),
            ("timeout 10s bash -c 'python3 scripts/ci/check.py'", "nested-shell wrapper"),
        )
        for command, message in commands:
            with self.subTest(command=command), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / "scripts/ci").mkdir(parents=True)
                (root / "scripts/ci/check.py").write_text("# check\n", encoding="utf-8")
                policy = write_gate_policy(
                    root,
                    "  - name: source_commit_api_check\n"
                    f"    command: {command}\n",
                )
                with self.assertRaisesRegex(ValueError, message):
                    shard.load_gate_commands(
                        policy,
                        ["source_commit_api_check"],
                        root=root,
                    )

    def test_gate_policy_header_allows_trailing_whitespace(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "scripts").mkdir()
            (root / "scripts/check.py").write_text("# check\n", encoding="utf-8")
            policy = root / "gate-policy.yaml"
            policy.write_text(
                "schema_version: 1\n"
                "gates:   \n"
                "  - name: source_commit_api_check\n"
                "    command: python3 scripts/check.py\n",
                encoding="utf-8",
            )
            commands = shard.load_gate_commands(
                policy,
                ["source_commit_api_check"],
                root=root,
            )
            self.assertEqual("python3 scripts/check.py", commands["source_commit_api_check"])

    def test_gate_policy_block_scalar_header_comment_is_ignored(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "scripts").mkdir()
            (root / "scripts/check.py").write_text("# check\n", encoding="utf-8")
            policy = root / "gate-policy.yaml"
            policy.write_text(
                "schema_version: 1\n"
                "gates:\n"
                "  - name: source_commit_api_check\n"
                "    command: >- # header comment\n"
                "      python3 scripts/check.py\n",
                encoding="utf-8",
            )
            commands = shard.load_gate_commands(policy, ["source_commit_api_check"], root=root)
            self.assertEqual("python3 scripts/check.py", commands["source_commit_api_check"])

    def test_canonical_receipt_schema_is_loadable(self) -> None:
        contract = shard.load_receipt_contract(
            REPO_ROOT / ".ci/receipt.schema.json"
        )
        self.assertEqual(
            {"pass", "fail", "skip", "timeout", "error"},
            set(contract.gate_statuses),
        )

    def test_invalid_dependency_policy_is_rejected_before_execution(self) -> None:
        for gates, selected in (
            ({"a": ["missing"]}, ["a"]),
            ({"a": ["b"], "b": ["a"]}, ["a", "b"]),
            ({"a": []}, ["a", "missing-row"]),
        ):
            with (
                self.subTest(gates=gates, selected=selected),
                tempfile.TemporaryDirectory() as tmp,
            ):
                policy = write_policy(Path(tmp), gates)
                with self.assertRaises(ValueError):
                    shard.load_execution_policy(policy, selected)

    def test_duplicate_and_unsafe_gate_ids_are_rejected_before_execution(self) -> None:
        duplicate = argparse.Namespace(
            gates=["alpha", "alpha"], subject_sha=SUBJECT
        )
        unsafe = argparse.Namespace(gates=["../alpha"], subject_sha=SUBJECT)
        with self.assertRaises(ValueError):
            shard.validate_args(duplicate)
        with self.assertRaises(ValueError):
            shard.validate_args(unsafe)

    def test_stale_receipt_is_removed_before_invocation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            receipts = root / "receipts"
            receipts.mkdir()
            (receipts / "alpha.json").write_text(
                json.dumps(receipt_payload("alpha", "pass")),
                encoding="utf-8",
            )
            status, summary, _, _ = run_direct(
                root,
                {"alpha": {"receipt": False, "exit": 0}},
                ["alpha"],
            )
        self.assertEqual(1, status)
        self.assertEqual("instrument_failure", summary["gates"][0]["result"])

    def test_cache_restored_foreign_receipts_are_swept_before_execution(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            receipts = root / "receipts"
            receipts.mkdir()
            (receipts / "foreign_other_sha.json").write_text(
                json.dumps(receipt_payload("alpha", "pass", sha="b" * 40)),
                encoding="utf-8",
            )
            (receipts / "leftover.log").write_text(
                "restored from an unrelated SHA\n", encoding="utf-8"
            )
            nested = receipts / "nested"
            nested.mkdir()
            nested_file = nested / "keep.txt"
            nested_file.write_text("not shard-owned output\n", encoding="utf-8")
            status, summary, _, _ = run_direct(
                root,
                {"alpha": {"status": "pass", "exit": 0}},
                ["alpha"],
            )
            survivors = sorted(entry.name for entry in receipts.iterdir())
            fresh_receipt = json.loads(
                (receipts / "alpha.json").read_text(encoding="utf-8")
            )
            nested_file_survived = nested_file.exists()
        self.assertEqual(0, status)
        self.assertEqual("success", summary["gates"][0]["result"])
        self.assertEqual(["alpha.json", "nested"], survivors)
        self.assertEqual(SUBJECT, fresh_receipt["metadata"]["git_sha"])
        self.assertTrue(nested_file_survived)
        self.assertNotIn(
            str(receipts / "foreign_other_sha.json"),
            [row["receipt_path"] for row in summary["gates"]],
        )

    def test_receipt_clearance_failure_fails_closed_under_set_plus_e(self) -> None:
        """A failed pre-shard receipt clearance must abort the step (#12085).

        The runner step executes under `set +e`, so an unguarded `rm -rf` of
        the cache-restored receipt surfaces would have its failure status
        silently overwritten by the following `mkdir`/shard commands.  Only
        `shards/*.json` and `shard-summaries/*.json` carry SHA bindings that
        verify_gate_receipt_freshness.py can reject; `logs/*.log` and
        `artifacts/*` have no binding, so a partial clearance could upload
        stale auxiliary evidence alongside fresh receipts.
        """
        workflow = REPO_ROOT / ".github/workflows/ci.yml"
        if not workflow.is_file():
            self.skipTest("ci.yml not present in this checkout")
        text = workflow.read_text(encoding="utf-8")
        runner_step = extract_gate_shard_runner_step(text)
        self.assertIn("set +e", runner_step)
        clearance = runner_step[
            runner_step.index("rm -rf target/receipts/") :
            runner_step.index("mkdir -p target/receipts/")
        ]
        for surface in ("shards", "shard-summaries", "logs", "artifacts"):
            self.assertIn(
                f"target/receipts/{surface}",
                clearance,
                f"clearance must cover the uploaded {surface} surface",
            )
        self.assertIn("||", clearance, "clearance rm must be failure-guarded")
        self.assertIn("exit 1", clearance, "clearance failure must abort the step")
        self._assert_clearance_fails_closed_in_shell(clearance)

    def _assert_clearance_fails_closed_in_shell(self, clearance: str) -> None:
        """Execute the workflow's own clearance fragment with a failing rm.

        Under `set +e`, the guarded fragment must exit nonzero instead of
        reaching the trailing survival probe.  The structural assertions
        above make this behavioral kernel self-updating: it runs whatever
        clearance text the workflow currently ships.
        """
        if os.name == "nt":
            self.skipTest("POSIX shell behavioral kernel")
        with tempfile.TemporaryDirectory() as tmp:
            stub_bin = Path(tmp) / "stub-bin"
            stub_bin.mkdir()
            stub_rm = stub_bin / "rm"
            with open(stub_rm, "w", encoding="utf-8", newline="\n") as handle:
                handle.write("#!/bin/sh\nexit 1\n")
            os.chmod(stub_rm, 0o755)
            harness = f"set +e\n{clearance}\necho clearance-survived $?\nexit 0\n"
            env = dict(os.environ)
            env["PATH"] = str(stub_bin) + os.pathsep + env.get("PATH", "")
            completed = subprocess.run(
                [bash_binary(), "-c", harness],
                cwd=tmp,
                env=env,
                capture_output=True,
                text=True,
            )
        self.assertNotEqual(
            0,
            completed.returncode,
            "a failed clearance rm must abort the step even under `set +e`"
            f" (stdout={completed.stdout!r}, stderr={completed.stderr!r})",
        )
        self.assertNotIn(
            "clearance-survived",
            completed.stdout,
            "control flow must not continue past a failed clearance",
        )

    @unittest.skipUnless(
        os.name != "nt" and hasattr(os, "killpg"),
        "POSIX process-group integration test",
    )
    def test_termination_kills_running_process_and_preserves_partial_summary(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            marker = root / "slow.pid"
            xtask = fake_sleeping_xtask(root, marker)
            policy = write_policy(root, {"slow": [], "later": []})
            gate_policy = write_gate_policy(
                root,
                "  - name: slow\n"
                "    command: echo slow\n"
                "  - name: later\n"
                "    command: echo later\n",
            )
            receipt_schema = write_receipt_schema(root)
            process = subprocess.Popen(
                [
                    sys.executable,
                    str(SCRIPT),
                    "--xtask",
                    str(xtask),
                    "--receipt-dir",
                    str(root / "receipts"),
                    "--summary",
                    str(root / "summary.json"),
                    "--execution-policy",
                    str(policy),
                    "--gate-policy",
                    str(gate_policy),
                    "--receipt-schema",
                    str(receipt_schema),
                    "--subject-sha",
                    SUBJECT,
                    "slow",
                    "later",
                ],
                cwd=root,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            deadline = time.monotonic() + 10
            while not marker.exists() and time.monotonic() < deadline:
                time.sleep(0.05)
            self.assertTrue(marker.exists(), "fake gate never started")
            child_pid = int(marker.read_text(encoding="utf-8"))
            process.terminate()
            returncode = process.wait(timeout=10)
            summary = json.loads(
                (root / "summary.json").read_text(encoding="utf-8")
            )
            child_deadline = time.monotonic() + 5
            while time.monotonic() < child_deadline:
                try:
                    os.kill(child_pid, 0)
                except OSError:
                    break
                time.sleep(0.05)
            else:
                self.fail("running gate process survived shard termination")
        self.assertEqual(143, returncode)
        self.assertEqual(
            ["cancelled", "not_proven"],
            [row["result"] for row in summary["gates"]],
        )

    def test_build_parser_registers_gate_policy_argument(self) -> None:
        """Regression guard: build_parser() must declare --gate-policy or workflow shards fail.

        The hosted CI gate-shard workflow invokes::

            python3 scripts/ci/run_gate_shard.py --gate-policy .ci/gate-policy.yaml ...

        If build_parser() ever loses that argument (for example, because an in-flight
        PR branch carries a stale copy of the script), every runner shard exits with
        "unrecognized arguments: --gate-policy <gate-name>" before executing any gate,
        making the CI evidence unavailable (see issue #11925).

        By asserting the parser's declared options here, the ci-gate-self-tests shard
        catches the incompatibility at the earliest shared authority — in the base
        branch, before any merge — rather than at hosted shard execution time.
        """
        parser = shard.build_parser()

        # Supplying --gate-policy must produce no unrecognised tokens.
        _, unknown = parser.parse_known_args(
            [
                "--xtask", "target/debug/xtask",
                "--receipt-dir", "receipts",
                "--summary", "summary.json",
                "--gate-policy", ".ci/gate-policy.yaml",
                "gate1",
            ]
        )
        self.assertEqual(
            [],
            unknown,
            "--gate-policy must be a registered argument so the workflow invocation is accepted",
        )

        # The argument must be resolved as a Path (not a plain string) to match
        # the path-rebasing logic in main().
        parsed, _ = parser.parse_known_args(
            [
                "--xtask", "target/debug/xtask",
                "--receipt-dir", "receipts",
                "--summary", "summary.json",
                "--gate-policy", "custom/policy.yaml",
                "gate1",
            ]
        )
        self.assertIsInstance(
            parsed.gate_policy,
            Path,
            "--gate-policy must be typed as Path",
        )
        self.assertEqual(
            Path("custom/policy.yaml"),
            parsed.gate_policy,
        )

    def test_build_parser_gate_policy_defaults_to_canonical_ci_path(self) -> None:
        """build_parser() default for --gate-policy must match the workflow's hard-coded path.

        The CI workflow passes ``--gate-policy .ci/gate-policy.yaml`` on every shard
        invocation.  This test asserts two things at once:

        1. The flag is optional (a default exists, so callers that omit it still work).
        2. The default is the canonical path ``Path(".ci/gate-policy.yaml")``, which is
           what the workflow would use when the flag is provided but the value matches
           the default — confirming that the two stay in sync even if the explicit flag
           is later dropped from the workflow or defaulted differently in the script.
        """
        parser = shard.build_parser()
        parsed, _ = parser.parse_known_args(
            [
                "--xtask", "target/debug/xtask",
                "--receipt-dir", "receipts",
                "--summary", "summary.json",
                "gate1",
            ]
        )
        self.assertEqual(
            Path(".ci/gate-policy.yaml"),
            parsed.gate_policy,
            "--gate-policy default must be Path('.ci/gate-policy.yaml') to match the workflow",
        )

    def test_workflow_and_parser_agree_on_gate_policy_flag(self) -> None:
        """The gate-policy flag passed by the CI workflow must be accepted by build_parser().

        This test reads the exact --gate-policy invocation from the workflow YAML and
        feeds it into the argument parser, confirming the two sources of truth stay
        compatible as the repository evolves.  It is the direct regression guard for
        issue #11925, where a stale PR branch had a parser that did not accept
        --gate-policy, breaking every hosted shard before any gate ran.
        """
        workflow = REPO_ROOT / ".github/workflows/ci.yml"
        if not workflow.is_file():
            self.skipTest("ci.yml not present in this checkout")

        text = workflow.read_text(encoding="utf-8")
        # A missing runner step must fail here rather than skip: a checkout
        # that ships ci.yml is expected to run the merge-gate shard (#11950).
        runner_step = extract_gate_shard_runner_step(text)
        self.assert_runner_step_gate_policy_contract(runner_step)

    def assert_runner_step_gate_policy_contract(self, runner_step: str) -> None:
        """Feed the step's exact --gate-policy value into build_parser()."""
        match = re.search(r"--gate-policy\s+(\S+)", runner_step)
        self.assertIsNotNone(
            match,
            "runner step must pass --gate-policy to run_gate_shard.py",
        )
        assert match is not None
        workflow_policy_path = match.group(1)

        parser = shard.build_parser()
        _, unknown = parser.parse_known_args(
            [
                "--xtask", "target/debug/xtask",
                "--receipt-dir", "receipts",
                "--summary", "summary.json",
                "--gate-policy", workflow_policy_path,
                "gate1",
            ]
        )
        self.assertEqual(
            [],
            unknown,
            f"--gate-policy {workflow_policy_path!r} from the runner step"
            " is not accepted by build_parser()",
        )

    def test_terminal_runner_step_keeps_gate_policy_contract_checked(self) -> None:
        """A terminal runner step extends to end-of-file and stays checked.

        Regression control for the combined index() lookup (#11950): when the
        guarded step is the last named step in the file, the next-step search
        raised ValueError and the old code skipped as if the step were
        absent, silently unloading the --gate-policy guard.
        """
        terminal_workflow = (
            "jobs:\n"
            "  merge-gate-shards:\n"
            "    steps:\n"
            "      - name: meta\n"
            "        run: echo meta\n"
            "      - name: Run merge-gate shard with receipts\n"
            "        run: >-\n"
            "          python3 scripts/ci/run_gate_shard.py\n"
            "          --gate-policy .ci/gate-policy.yaml\n"
            "          gate1\n"
        )
        runner_step = extract_gate_shard_runner_step(terminal_workflow)
        self.assertIn("--gate-policy .ci/gate-policy.yaml", runner_step)
        self.assert_runner_step_gate_policy_contract(runner_step)

    def test_missing_runner_step_fails_instead_of_skipping(self) -> None:
        """Removing the guarded step must fail extraction visibly (#11950)."""
        with self.assertRaises(ValueError):
            extract_gate_shard_runner_step(
                "jobs:\n  other:\n    steps:\n      - name: meta\n        run: echo meta\n"
            )


class RestoredReceiptCleanupTests(unittest.TestCase):
    """Cache-restored receipt state from unrelated SHAs must not leak into
    this run's gate-receipt artifact (#12085)."""

    @staticmethod
    def _seed_foreign_state(root: Path) -> None:
        receipts = root / "receipts"
        shards = receipts / "shards"
        summaries = receipts / "shard-summaries"
        logs = receipts / "logs"
        artifacts = receipts / "artifacts"
        for directory in (shards, summaries, logs, artifacts):
            directory.mkdir(parents=True, exist_ok=True)
        (shards / "alpha.json").write_text('{"foreign": true}', encoding="utf-8")
        # A summary for a shard that never runs in this invocation.
        (summaries / "other-shard.json").write_text(
            '{"subject": "0000000000000000000000000000000000000000"}',
            encoding="utf-8",
        )
        (logs / "stale.log").write_text("foreign log", encoding="utf-8")
        (artifacts / "stale.bin").write_bytes(b"\x00\x01")
        # A stale shard summary at this run's exact summary path.
        (summaries / "meta.json").write_text('{"stale": true}', encoding="utf-8")

    def test_clean_flag_purges_foreign_state_before_gates_run(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._seed_foreign_state(root)
            status, summary, invoked, _ = run_direct(
                Path(tmp),
                {"alpha": {"status": "pass", "exit": 0}},
                ["alpha"],
                clean_restored_receipts=True,
            )
            self.assertEqual(0, status)
            self.assertEqual(["alpha"], invoked)
            receipts = root / "receipts"
            # Every cache-restored artifact is gone...
            self.assertFalse((receipts / "logs" / "stale.log").exists())
            self.assertFalse((receipts / "artifacts" / "stale.bin").exists())
            self.assertFalse((receipts / "shards" / "alpha.json").exists())
            self.assertFalse((receipts / "shard-summaries" / "other-shard.json").exists())
            self.assertFalse((receipts / "shard-summaries" / "meta.json").exists())
            # ...and only this run's outputs remain: the fresh summary at
            # this run's summary path plus the gate's freshly written,
            # subject-stamped receipt.
            self.assertTrue((root / "summary.json").exists())
            fresh_receipt = json.loads(
                (receipts / "alpha.json").read_text(encoding="utf-8")
            )
            self.assertEqual(SUBJECT, fresh_receipt["metadata"]["git_sha"])
            self.assertEqual(
                ["success"], [row["result"] for row in summary["gates"]]
            )

    def test_without_flag_foreign_sibling_summaries_persist(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._seed_foreign_state(root)
            status, _, _, _ = run_direct(
                Path(tmp),
                {"alpha": {"status": "pass", "exit": 0}},
                ["alpha"],
            )
            self.assertEqual(0, status)
            receipts = root / "receipts"
            # Opt-in flag: without it the runner keeps pre-existing state so
            # callers relying on resume-style reuse are unaffected.
            self.assertTrue((receipts / "logs" / "stale.log").exists())
            self.assertTrue(
                (receipts / "shard-summaries" / "other-shard.json").exists()
            )

    def test_cleanup_refuses_symlinked_receipt_dir(self) -> None:
        if os.name == "nt":
            self.skipTest("directory symlinks require elevated Windows privileges")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            outside = root / "outside"
            outside.mkdir()
            (outside / "keep.txt").write_text("survivor", encoding="utf-8")
            (root / "receipts").symlink_to(outside, target_is_directory=True)
            policy = write_policy(root, {"alpha": []})
            receipt_schema = write_receipt_schema(root)
            rules = shard.load_execution_policy(policy, ["alpha"])
            contract = shard.load_receipt_contract(receipt_schema)
            runner = shard.ShardRunner(
                worktree_root=root,
                xtask=Path("target/debug/xtask"),
                gate_policy=policy,
                receipt_dir=root / "receipts" / "shards",
                summary_path=root / "receipts" / "shard-summaries" / "meta.json",
                subject_sha=SUBJECT,
                gates=["alpha"],
                dependency_rules=rules,
                receipt_contract=contract,
                clean_restored_receipts=True,
            )
            with self.assertRaises(ValueError):
                runner.run()
            # Fail-closed means fail-closed: nothing behind the link was touched.
            self.assertTrue((outside / "keep.txt").exists())



class IntegrationSubjectTests(unittest.TestCase):
    """Exercise the hosted shard binding on genuinely diverged Git trees."""

    def test_diverged_checkout_binding_and_meta_execution(self) -> None:
        workflow = (REPO_ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        job = workflow.split("  merge-gate-shards:\n", 1)[1]
        checkout = job.split("    steps:\n", 1)[1].split("\n      - name:", 1)[0]
        checkout_ref = next(line.strip().removeprefix("ref: ") for line in checkout.splitlines() if line.strip().startswith("ref: "))
        def render(expression: str, event: str, integration: str, candidate: str) -> str:
            # Deliberately bounded to the current binding and its realistic regression.
            if expression == "${{ github.sha }}":
                return integration
            if expression == "${{ github.event_name == 'pull_request' && github.event.pull_request.head.sha || github.sha }}":
                return candidate if event == "pull_request" else integration
            raise ValueError(f"unsupported fixture expression: {expression}")
        binding = job.split("      - name: Bind shard integration source\n", 1)[1].split("      - name:", 1)[0]
        expected_ref = next(line.strip().removeprefix("EXPECTED_SOURCE_SHA: ") for line in binding.splitlines() if line.strip().startswith("EXPECTED_SOURCE_SHA: "))
        if "if:" in binding:
            raise RuntimeError("every shard must execute the binding")
        if job.index("Bind shard integration source") > job.index("Warm xtask"):
            raise RuntimeError("subject refusal must precede the build")
        script = textwrap.dedent(binding.split("        run: |\n", 1)[1])
        bash = bash_binary()
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            def git(*args: str) -> str:
                return subprocess.check_output(["git", *args], cwd=root, text=True).strip()
            git("init", "-q")
            git("config", "user.email", "fixture@example.invalid")
            git("config", "user.name", "Subject fixture")
            (root / "seed").write_text("ancestor", encoding="utf-8")
            git("add", ".")
            git("commit", "-qm", "ancestor")
            ancestor = git("rev-parse", "HEAD")
            git("checkout", "-qb", "candidate")
            (root / "candidate").write_text("unrelated", encoding="utf-8")
            git("add", ".")
            git("commit", "-qm", "candidate")
            candidate = git("rev-parse", "HEAD")
            git("checkout", "-qb", "base", ancestor)
            tests = root / "scripts/ci"
            tests.mkdir(parents=True)
            # Every hosted meta invocation runs a base-introduced test.
            for filename in (
                "test_run_gate_shard.py",
                "test_scope_cache_key.py",
                "test_candidate_meta_self_tests.py",
                "test_local_publication_containment.py",
            ):
                (tests / filename).write_text(
                    "import unittest\nfrom pathlib import Path\nPath('gate-script-executed').touch()\n"
                    "class Probe(unittest.TestCase):\n"
                    " def test_observed(self):\n"
                    "  Path('meta-executed').write_text('yes')\n"
                    "  if Path('force-failure').exists(): raise RuntimeError('present test failure')\n",
                    encoding="utf-8",
                )
            write_gate_policy(root, "  - name: introduced\n    command: python3 scripts/ci/test_run_gate_shard.py\n")
            git("add", ".")
            git("commit", "-qm", "new main gate and self-tests")
            git("merge", "--no-ff", "-qm", "integration", candidate)
            integration = git("rev-parse", "HEAD")
            git("checkout", "--detach", render(checkout_ref, "pull_request", integration, candidate))
            env = dict(os.environ, EXPECTED_SOURCE_SHA=render(expected_ref, "pull_request", integration, candidate), GITHUB_OUTPUT=str(root / "output"))
            def bind() -> subprocess.CompletedProcess[str]:
                return subprocess.run([bash, "-c", script + "\nprintf built > build-marker\n"], cwd=root, env=env, text=True, capture_output=True)
            if bind().returncode != 0 or not (root / "build-marker").exists():
                raise RuntimeError("integration subject did not reach the build boundary")
            shard.load_gate_commands(root / "gate-policy.yaml", ["introduced"], root=root)
            from scripts.ci.verify_gate_receipt_freshness import find_stale_artifacts
            # Use the real runner and subprocesses; only adapt its native xtask
            # argv to a portable fixture producer. Its receipt derives SHA from Git.
            producer = root / "producer.py"
            producer.write_text(
                "import json, subprocess, sys\nfrom pathlib import Path\n"
                "subprocess.run([sys.executable, 'scripts/ci/test_run_gate_shard.py'], check=True)\n"
                f"payload = {receipt_payload('introduced', 'pass')!r}\n"
                "payload['metadata']['git_sha'] = subprocess.check_output(['git','rev-parse','HEAD'], text=True).strip()\n"
                "Path(sys.argv[1]).write_text(json.dumps(payload), encoding='utf-8')\n",
                encoding="utf-8",
            )
            execution = write_policy(root, {"introduced": []})
            schema = write_receipt_schema(root)
            receipts = root / "receipts"
            receipts.mkdir()
            runner = shard.ShardRunner(
                worktree_root=root,
                xtask=Path(sys.executable), gate_policy=root / "gate-policy.yaml",
                receipt_dir=receipts, summary_path=receipts / "summary.json",
                subject_sha=git("rev-parse", "HEAD"), gates=["introduced"],
                dependency_rules=shard.load_execution_policy(execution, ["introduced"]),
                receipt_contract=shard.load_receipt_contract(schema),
            )
            previous_cwd = Path.cwd()
            try:
                os.chdir(root)
                with mock.patch.object(runner, "_command", return_value=[sys.executable, str(producer), str(receipts / "introduced.json")]):
                    if runner.run() != 0:
                        raise RuntimeError("real shard runner rejected integration producer")
            finally:
                os.chdir(previous_cwd)
            if not (root / "gate-script-executed").exists():
                raise RuntimeError("merge-only script never executed")
            if find_stale_artifacts([receipts], integration):
                raise RuntimeError("produced receipts do not bind the integration tree")
            if not find_stale_artifacts([receipts], candidate):
                raise RuntimeError("integration receipt accepted as candidate-only proof")
            # The consolidated "Verify candidate meta self-tests" step runs one
            # `python3 -m unittest <file>` per listed self-test; stale-head
            # tolerance lives in the bash loop, not in this structural probe,
            # so assert every listed file executes here and propagates failure.
            block = job.split("      - name: Verify candidate meta self-tests\n", 1)[1].split(
                "      - name:", 1
            )[0]
            listed = re.findall(r"scripts/ci/test_\w+\.py", block)
            for expected in (
                "scripts/ci/test_run_gate_shard.py",
                "scripts/ci/test_scope_cache_key.py",
                "scripts/ci/test_candidate_meta_self_tests.py",
                "scripts/ci/test_local_publication_containment.py",
            ):
                if expected not in listed:
                    raise RuntimeError(f"consolidated meta step no longer runs {expected}")
            for self_test in listed:
                command = [sys.executable, "-m", "unittest", self_test]
                result = subprocess.run(command, cwd=root, capture_output=True)
                if result.returncode != 0 or not (root / "meta-executed").exists():
                    raise RuntimeError(f"merge-tree meta test was not executed: {self_test}")
                (root / "force-failure").touch()
                if subprocess.run(command, cwd=root, capture_output=True).returncode == 0:
                    raise RuntimeError(f"present meta test failure was swallowed: {self_test}")
                (root / "force-failure").unlink()
                (root / "meta-executed").unlink()
            (root / "build-marker").unlink()
            git("checkout", "--detach", candidate)
            if bind().returncode == 0 or (root / "build-marker").exists():
                raise RuntimeError("wrong candidate subject reached the build")
            old_ref = "${{ github.event_name == 'pull_request' && github.event.pull_request.head.sha || github.sha }}"
            git("checkout", "--detach", render(old_ref, "pull_request", integration, candidate))
            if bind().returncode == 0 or (root / "build-marker").exists():
                raise RuntimeError("old checkout selection mutant reached the build")
            git("checkout", "--detach", render(checkout_ref, "push", integration, candidate))
            env["EXPECTED_SOURCE_SHA"] = render(expected_ref, "push", integration, candidate)
            if bind().returncode != 0:
                raise RuntimeError("push event subject refused")
            (root / "scripts/ci/test_run_gate_shard.py").unlink()
            try:
                shard.load_gate_commands(root / "gate-policy.yaml", ["introduced"], root=root)
            except ValueError:
                pass
            else:
                raise RuntimeError("missing merge-only script accepted")
            write_gate_policy(root, "  - name: other\n    command: echo other\n")
            try:
                shard.load_gate_commands(root / "gate-policy.yaml", ["introduced"], root=root)
            except ValueError as error:
                if "no gate-policy row" not in str(error):
                    raise
            else:
                raise RuntimeError("genuinely missing selected policy row was accepted")

if __name__ == "__main__":
    unittest.main()
