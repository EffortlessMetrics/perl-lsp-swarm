#!/usr/bin/env python3
"""Fixture tests for extract-failed-tests.py's typed verdict contract (#15349).

Run directly (no third-party deps -- stdlib unittest only):

    python3 .ci/scripts/test_extract_failed_tests.py

These tests exist because the previous extractor silently skipped every
non-JSON line and exited 0 even when it parsed no valid test events, so a
broken harness (compile failure, format drift, truncation, unreadable
input) collapsed into an empty failed-tests.txt and a green "no flakes"
scheduled run. They pin the typed fail-closed verdicts and the exact
(package, target, test-name) failure identity required before any replay
or quarantine mutation.
"""

import contextlib
import importlib.util
import io
import json
import os
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

_MODULE_PATH = Path(__file__).parent / "extract-failed-tests.py"
_SPEC = importlib.util.spec_from_file_location("extract_failed_tests", _MODULE_PATH)
_MODULE = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(_MODULE)


def envelope(pkg, target="lib"):
    return json.dumps(
        {
            "type": "run",
            "package": pkg,
            "target": target,
            "command": ["cargo", "test", "-p", pkg, "--lib", "--locked"],
        }
    )


def run_end(pkg, status):
    return json.dumps({"type": "run_end", "package": pkg, "exit_status": status})


def suite_start(n):
    return json.dumps({"type": "suite", "event": "started", "test_count": n})


def suite_end(event, passed, failed, ignored=0):
    return json.dumps(
        {
            "type": "suite",
            "event": event,
            "passed": passed,
            "failed": failed,
            "ignored": ignored,
        }
    )


def test_event(event, name):
    return json.dumps({"type": "test", "event": event, "name": name})


class ExtractFailedTestsTest(unittest.TestCase):
    def parse(self, lines):
        return _MODULE.parse_observation_stream(lines)

    def test_compile_failure_before_any_test_event_is_command_failed(self):
        lines = [
            envelope("pkg_a"),
            "error: could not compile `pkg_a` (lib) due to 3 previous errors",
            run_end("pkg_a", 101),
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "COMMAND_FAILED")
        self.assertEqual(receipt["exit_code"], 2)
        self.assertFalse(receipt["success_verdict"])
        self.assertEqual(receipt["failures"], [])

    def test_json_format_drift_is_stream_invalid(self):
        lines = [
            envelope("pkg_a"),
            '{"type": "suite", "event": "start',  # drifted/truncated JSON event
            run_end("pkg_a", 0),
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "STREAM_INVALID")
        self.assertNotEqual(receipt["exit_code"], 0)

    def test_truncated_stream_is_stream_incomplete(self):
        lines = [
            envelope("pkg_a"),
            suite_start(2),
            test_event("started", "a::one"),
            test_event("ok", "a::one"),
            # stream cut off: no final suite event, no run_end
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "STREAM_INCOMPLETE")
        self.assertFalse(receipt["success_verdict"])

    def test_missing_run_end_trailer_is_stream_incomplete(self):
        lines = [
            envelope("pkg_a"),
            suite_start(1),
            test_event("started", "a::one"),
            test_event("ok", "a::one"),
            suite_end("ok", 1, 0),
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "STREAM_INCOMPLETE")

    def test_empty_stream_is_stream_invalid_not_pass(self):
        receipt = self.parse([])
        self.assertEqual(receipt["verdict"], "STREAM_INVALID")
        self.assertEqual(receipt["exit_code"], 3)
        self.assertEqual(receipt["counts"]["failed"], 0)

    def test_diagnostics_only_zero_exit_stream_is_stream_invalid(self):
        lines = [
            envelope("pkg_a"),
            "warning: only non-test diagnostics were emitted",
            run_end("pkg_a", 0),
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "STREAM_INVALID")

    def test_zero_discovered_tests_is_not_a_complete_pass(self):
        lines = [
            envelope("pkg_a"),
            suite_start(0),
            suite_end("ok", 0, 0),
            run_end("pkg_a", 0),
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "NO_TESTS_DISCOVERED")
        self.assertIn(
            "NO_TESTS_DISCOVERED", _MODULE.EXIT_CODES
        )  # typed state, gated by the workflow for unfiltered runs

    def test_valid_all_pass_stream_reconciles(self):
        lines = [
            envelope("pkg_a"),
            suite_start(2),
            test_event("started", "a::one"),
            test_event("ok", "a::one"),
            test_event("started", "a::two"),
            test_event("ignored", "a::two"),
            suite_end("ok", 1, 0, 1),
            run_end("pkg_a", 0),
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "COMPLETE_PASS")
        self.assertEqual(receipt["counts"]["passed"], 1)
        self.assertEqual(receipt["counts"]["ignored"], 1)
        self.assertEqual(receipt["counts"]["failed"], 0)

    def test_complete_with_failures_records_exact_identity(self):
        lines = [
            envelope("pkg_a"),
            suite_start(2),
            test_event("started", "a::flaky_case"),
            test_event("failed", "a::flaky_case"),
            test_event("ok", "a::other"),
            suite_end("failed", 1, 1),
            run_end("pkg_a", 101),
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "COMPLETE_WITH_FAILURES")
        self.assertEqual(receipt["exit_code"], 0)
        self.assertEqual(len(receipt["failures"]), 1)
        failure = receipt["failures"][0]
        self.assertEqual(failure["package"], "pkg_a")
        self.assertEqual(failure["target"], "lib")
        self.assertEqual(failure["name"], "a::flaky_case")

    def test_duplicate_test_names_in_two_packages_stay_distinct(self):
        lines = [
            envelope("pkg_a"),
            suite_start(1),
            test_event("failed", "common::case"),
            suite_end("failed", 0, 1),
            run_end("pkg_a", 101),
            envelope("pkg_b"),
            suite_start(1),
            test_event("failed", "common::case"),
            suite_end("failed", 0, 1),
            run_end("pkg_b", 101),
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "COMPLETE_WITH_FAILURES")
        packages = sorted(f["package"] for f in receipt["failures"])
        self.assertEqual(packages, ["pkg_a", "pkg_b"])
        self.assertEqual(
            [(f["package"], f["name"]) for f in receipt["failures"]],
            [("pkg_a", "common::case"), ("pkg_b", "common::case")],
        )

    def test_failed_suite_with_abnormal_exit_is_not_proven(self):
        # Only exit 101 is libtest's ordinary test-failure exit. Kills and
        # crashes (2, 137 SIGKILL, 143 SIGTERM) must not be classified as
        # observed test failures (#15992).
        for status in (2, 137, 143):
            lines = [
                envelope("pkg_a"),
                suite_start(2),
                test_event("started", "a::flaky_case"),
                test_event("failed", "a::flaky_case"),
                test_event("ok", "a::other"),
                suite_end("failed", 1, 1),
                run_end("pkg_a", status),
            ]
            receipt = self.parse(lines)
            self.assertEqual(receipt["verdict"], "NOT_PROVEN", f"exit {status}")
            self.assertEqual(receipt["exit_code"], 6, f"exit {status}")

    def test_expect_binds_replay_to_exact_passing_identity(self):
        def stream(event, name):
            counts = {"ok": (1, 0, 0), "ignored": (0, 0, 1)}[event]
            return [
                envelope("pkg_a"),
                suite_start(1),
                test_event("started", name),
                test_event(event, name),
                suite_end("ok", *counts),
                run_end("pkg_a", 0),
            ]

        receipt = _MODULE.build_receipt(
            stream("ok", "a::flaky_case"), "head", "tc", expect="pkg_a:a::flaky_case"
        )
        self.assertEqual(receipt["verdict"], "COMPLETE_PASS")
        self.assertEqual(receipt["exit_code"], 0)

        # An ignored-only replay proves nothing about the expected test.
        receipt = _MODULE.build_receipt(
            stream("ignored", "a::flaky_case"), "head", "tc", expect="pkg_a:a::flaky_case"
        )
        self.assertEqual(receipt["verdict"], "NOT_PROVEN")
        self.assertEqual(receipt["exit_code"], 6)

        # A different test passing is not a replay of the expected test.
        receipt = _MODULE.build_receipt(
            stream("ok", "a::other"), "head", "tc", expect="pkg_a:a::flaky_case"
        )
        self.assertEqual(receipt["verdict"], "NOT_PROVEN")

        # A different package with the same test name is not the subject.
        lines = stream("ok", "a::flaky_case")
        lines[0] = envelope("pkg_b")
        lines[-1] = run_end("pkg_b", 0)
        receipt = _MODULE.build_receipt(lines, "head", "tc", expect="pkg_a:a::flaky_case")
        self.assertEqual(receipt["verdict"], "NOT_PROVEN")

    def test_flake_workflow_pins_nightly_and_checked_toolchain(self):
        workflow = (
            Path(__file__).parents[2] / ".github" / "workflows" / "flake-detection.yml"
        ).read_text(encoding="utf-8")
        # rust-toolchain.toml pins stable in the checkout; the nightly
        # selection must be forced for every cargo invocation (#15992).
        self.assertIn("RUSTUP_TOOLCHAIN: nightly", workflow)
        # The toolchain identity is captured in a checked assignment and
        # passed explicitly; a failed probe cannot yield an empty identity.
        self.assertEqual(workflow.count('TOOLCHAIN=$(cargo --version)'), 2)
        self.assertEqual(workflow.count('--toolchain "$TOOLCHAIN"'), 2)
        self.assertNotIn('--toolchain "$(cargo --version)"', workflow)
        # The replay extractor exit is captured, never masked, and the
        # replay is bound to the exact expected test identity.
        replay_call = workflow.split("run_exact_replay \"$pkg\" \"$test_name\" retry-obs.jsonl", 1)[1]
        self.assertNotIn("|| true", replay_call.split("verdict=$(verdict_of", 1)[0])
        self.assertIn("--expect \"$pkg:$test_name\"", workflow)

    def test_suite_ok_with_failed_events_is_not_proven(self):
        lines = [
            envelope("pkg_a"),
            suite_start(2),
            test_event("failed", "a::one"),
            test_event("ok", "a::two"),
            suite_end("ok", 1, 1),
            run_end("pkg_a", 101),
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "NOT_PROVEN")

    def test_suite_failed_but_zero_exit_is_not_proven(self):
        lines = [
            envelope("pkg_a"),
            suite_start(1),
            test_event("failed", "a::one"),
            suite_end("failed", 0, 1),
            run_end("pkg_a", 0),
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "NOT_PROVEN")

    def test_summary_count_mismatch_is_not_proven(self):
        lines = [
            envelope("pkg_a"),
            suite_start(5),
            test_event("ok", "a::one"),
            suite_end("failed", 5, 0),
            run_end("pkg_a", 0),
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "NOT_PROVEN")

    def test_suite_ok_with_nonzero_exit_is_not_proven(self):
        # A complete `suite: ok` block followed by a nonzero run_end trailer
        # is a toolchain contradiction, never a complete pass (#15349).
        lines = [
            envelope("pkg_a"),
            suite_start(1),
            test_event("started", "a::one"),
            test_event("ok", "a::one"),
            suite_end("ok", 1, 0),
            run_end("pkg_a", 101),
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "NOT_PROVEN")
        self.assertFalse(receipt["success_verdict"])
        self.assertEqual(receipt["exit_code"], 6)

    def test_observed_failures_outrank_empty_packages_in_mixed_stream(self):
        # A filtered workspace run yields NO_TESTS_DISCOVERED for packages
        # without a matching test while the requested subject observes
        # failures; the aggregate must stay COMPLETE_WITH_FAILURES so the
        # workflow schedules exact replays instead of skipping them (#15349).
        lines = [
            envelope("pkg_empty"),
            suite_start(0),
            suite_end("ok", 0, 0),
            run_end("pkg_empty", 0),
            envelope("pkg_subject"),
            suite_start(1),
            test_event("failed", "s::flaky_case"),
            suite_end("failed", 0, 1),
            run_end("pkg_subject", 101),
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "COMPLETE_WITH_FAILURES")
        self.assertEqual(receipt["counts"]["failed"], 1)
        self.assertEqual(receipt["failures"][0]["package"], "pkg_subject")
        self.assertEqual(receipt["failures"][0]["name"], "s::flaky_case")

    def test_mid_block_corruption_is_not_overwritten_by_valid_suite(self):
        lines = [
            envelope("pkg_a"),
            suite_start(2),
            test_event("ok", "a::one"),
            '{"type": "test", "event": "failed", "name": "a::two"',  # corrupted
            test_event("failed", "a::two"),
            suite_end("failed", 1, 1),
            run_end("pkg_a", 101),
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "STREAM_INVALID")

    def test_stderr_noise_inside_valid_block_does_not_invalidate(self):
        lines = [
            envelope("pkg_a"),
            suite_start(2),
            test_event("started", "a::one"),
            "logging noise from the test process",
            test_event("failed", "a::one"),
            test_event("ok", "a::two"),
            suite_end("failed", 1, 1),
            run_end("pkg_a", 101),
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "COMPLETE_WITH_FAILURES")
        self.assertEqual(receipt["counts"]["noise_lines"], 1)

    def test_unreadable_input_is_extractor_failed(self):
        with tempfile.TemporaryDirectory() as tmp:
            missing = str(Path(tmp) / "does-not-exist.jsonl")
            buffer = io.StringIO()
            with contextlib.redirect_stdout(buffer):
                code = _MODULE.main([missing, "--head", "deadbeef"])
            receipt = json.loads(buffer.getvalue())
        self.assertEqual(code, 5)
        self.assertEqual(receipt["verdict"], "EXTRACTOR_FAILED")
        self.assertFalse(receipt["success_verdict"])

    def test_cli_exit_code_and_receipt_metadata_end_to_end(self):
        with tempfile.TemporaryDirectory() as tmp:
            stream = Path(tmp) / "obs.jsonl"
            stream.write_text(
                "\n".join(
                    [
                        envelope("pkg_a"),
                        "error: could not compile `pkg_a`",
                        run_end("pkg_a", 101),
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            proc = subprocess.run(
                [
                    sys.executable,
                    str(_MODULE_PATH),
                    str(stream),
                    "--head",
                    "abc123",
                    "--toolchain",
                    "cargo 1.90.0",
                ],
                capture_output=True,
                text=True,
            )
        self.assertEqual(proc.returncode, 2)
        receipt = json.loads(proc.stdout)
        self.assertEqual(receipt["verdict"], "COMMAND_FAILED")
        self.assertEqual(receipt["exit_code"], proc.returncode)
        self.assertEqual(receipt["metadata"]["head"], "abc123")
        self.assertEqual(receipt["metadata"]["toolchain"], "cargo 1.90.0")
        self.assertEqual(receipt["metadata"]["observed_target_families"], ["lib"])

    def test_success_verdict_exit_is_zero_end_to_end(self):
        with tempfile.TemporaryDirectory() as tmp:
            stream = Path(tmp) / "obs.jsonl"
            stream.write_text(
                "\n".join(
                    [
                        envelope("pkg_a"),
                        suite_start(1),
                        test_event("started", "a::one"),
                        test_event("ok", "a::one"),
                        suite_end("ok", 1, 0),
                        run_end("pkg_a", 0),
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            proc = subprocess.run(
                [sys.executable, str(_MODULE_PATH), str(stream)],
                capture_output=True,
                text=True,
            )
        self.assertEqual(proc.returncode, 0)
        self.assertEqual(json.loads(proc.stdout)["verdict"], "COMPLETE_PASS")

    # --- #18648: a zero-test package must not veto the packages that did run ---

    def test_flake_summary_follows_observed_results_when_tests_disappear(self):
        workflow = (
            Path(__file__).parents[2] / ".github" / "workflows" / "flake-detection.yml"
        ).read_text(encoding="utf-8")
        self.assertIn("name: Detect Flaky Tests (observed tests only)", workflow)
        self.assertNotIn("All workspace library tests ran and passed.", workflow)
        _, title, step = workflow.partition("- name: Summarize observed tests\n")
        self.assertTrue(title)
        step = step.split("\n      - ", 1)[0]
        self.assertIn("shell: python", step)
        self.assertIn("if: ${{ !cancelled() && steps.initial_run.outcome == 'success' }}", step)
        script = textwrap.dedent(step.split("run: |\n", 1)[1])

        def summary(lines, args="\n"):
            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp) / "summary.md"
                (Path(tmp) / "test-filter-args.txt").write_text(args, encoding="utf-8")
                receipt = Path(tmp) / "flake-receipt.json"
                receipt.write_text(json.dumps(self.parse(lines)), encoding="utf-8")
                subprocess.run(
                    [sys.executable, "-c", script],
                    cwd=tmp,
                    env={**os.environ, "GITHUB_STEP_SUMMARY": str(path)},
                    check=True,
                )
                return path.read_text(encoding="utf-8")

        def block(pkg, *events):
            lines = [envelope(pkg), suite_start(len(events))]
            for index, event in enumerate(events):
                name = f"case_{index}"
                lines.extend([test_event("started", name), test_event(event, name)])
            failed = events.count("failed")
            outcome = "failed" if failed else "ok"
            return lines + [
                suite_end(outcome, events.count("ok"), failed, events.count("ignored")),
                run_end(pkg, 101 if failed else 0),
            ]

        # A facade may gain tests and a previously tested package may lose them.
        # Coverage continuity is separate. Name the gap and make no pass claim.
        before = summary(block("old", "ok", "ok") + block("perllsp") + block("other"))
        self.assertIn("Observed library tests (`--lib`, initial run)", before)
        self.assertIn("1 of 3 package probes", before)
        self.assertIn("`perllsp`", before)
        self.assertIn("`other`", before)
        after = summary(
            block("perllsp", "ok", "ok", "ignored", "ignored")
            + block("old")
            + block("broken", "failed")
            + block("ignored_only", "ignored")
        )
        self.assertIn("2 of 4 package probes", after)
        self.assertIn("2 passed, 1 failed, 3 ignored", after)
        _, heading, excluded = after.partition("Excluded from the result (no pass or fail events)")
        self.assertTrue(heading)
        self.assertIn("`old`", excluded)
        self.assertIn("`ignored_only`", excluded)
        self.assertNotIn("`perllsp`", excluded)
        self.assertNotIn("`broken`", excluded)

        # Manual selectors can add binary tests under the same package envelope.
        custom = summary(block("perllsp", "ok"), "--bin\nperllsp\n")
        self.assertIn("custom Cargo arguments", custom)
        self.assertNotIn("library tests", custom)

    def test_empty_block_does_not_veto_healthy_blocks(self):
        """One package with no lib tests must not decide the sweep's verdict.

        `perllsp` has a lib target with zero `#[test]` functions, so its block
        is NO_TESTS_DISCOVERED. That is a statement about that package alone;
        it is not evidence about the 45 packages that did observe tests.
        """
        lines = [
            envelope("pkg_a"),
            suite_start(1),
            test_event("started", "a::one"),
            test_event("ok", "a::one"),
            suite_end("ok", 1, 0),
            run_end("pkg_a", 0),
            envelope("pkg_empty"),
            suite_start(0),
            suite_end("ok", 0, 0),
            run_end("pkg_empty", 0),
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "COMPLETE_PASS")
        self.assertEqual(receipt["counts"]["discovered"], 1)
        self.assertEqual(receipt["counts"]["passed"], 1)

    def test_empty_block_observation_is_still_recorded(self):
        """The repair changes the aggregate, not the recorded observation."""
        lines = [
            envelope("pkg_a"),
            suite_start(1),
            test_event("started", "a::one"),
            test_event("ok", "a::one"),
            suite_end("ok", 1, 0),
            run_end("pkg_a", 0),
            envelope("pkg_empty"),
            suite_start(0),
            suite_end("ok", 0, 0),
            run_end("pkg_empty", 0),
        ]
        receipt = self.parse(lines)
        empty = [b for b in receipt["blocks"] if b["package"] == "pkg_empty"]
        self.assertEqual(len(empty), 1)
        self.assertEqual(empty[0]["verdict"], "NO_TESTS_DISCOVERED")
        self.assertEqual(empty[0]["counts"]["discovered"], 0)

    def test_sweep_with_no_tests_at_all_still_reports_no_tests_discovered(self):
        """The scheduled lane's guard still fires when nothing was observed."""
        lines = [
            envelope("pkg_empty"),
            suite_start(0),
            suite_end("ok", 0, 0),
            run_end("pkg_empty", 0),
            envelope("pkg_empty_two"),
            suite_start(0),
            suite_end("ok", 0, 0),
            run_end("pkg_empty_two", 0),
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "NO_TESTS_DISCOVERED")
        self.assertEqual(receipt["exit_code"], 0)
        self.assertIn("NO_TESTS_DISCOVERED", _MODULE.EXIT_CODES)

    def test_empty_block_does_not_mask_observed_failures(self):
        """Observed failures still outrank an empty block (#15349)."""
        lines = [
            envelope("pkg_a"),
            suite_start(1),
            test_event("started", "a::one"),
            test_event("failed", "a::one"),
            suite_end("failed", 0, 1),
            run_end("pkg_a", 101),
            envelope("pkg_empty"),
            suite_start(0),
            suite_end("ok", 0, 0),
            run_end("pkg_empty", 0),
        ]
        receipt = self.parse(lines)
        self.assertEqual(receipt["verdict"], "COMPLETE_WITH_FAILURES")
        self.assertEqual(receipt["counts"]["failed"], 1)

    def test_later_nonzero_suite_cannot_mask_declared_zero(self):
        receipt = self.parse([
            json.dumps({"type": "run", "package": "pkg", "target": "lib",
                        "command": ["cargo", "test"]}),
            suite_start(0), test_event("started", "mod::a"), test_event("failed", "mod::a"),
            suite_start(2), test_event("started", "mod::b"), test_event("ok", "mod::b"),
            suite_end("failed", 1, 1), run_end("pkg", 101),
        ])
        self.assertEqual(receipt["verdict"], "NOT_PROVEN")
        self.assertEqual(receipt["exit_code"], 6)
        self.assertFalse(receipt["success_verdict"])
        self.assertIn("suite declared zero tests but observed test events",
                      receipt["blocks"][0]["reasons"])
        self.assertEqual([f["name"] for f in receipt["failures"]], ["mod::a"])

    def test_consecutive_suites_reconcile_individually(self):
        first = [envelope("pkg"), suite_start(1), test_event("ok", "a"),
                 suite_end("ok", 1, 0)]
        for count in (0, 1):
            with self.subTest(count=count):
                events = [test_event("ok", "b")] if count else []
                receipt = self.parse(first + [suite_start(count)] + events +
                                     [suite_end("ok", count, 0), run_end("pkg", 0)])
                self.assertEqual(receipt["verdict"], "COMPLETE_PASS")
                self.assertEqual(receipt["counts"]["discovered"], 1 + count)
        unfinished = self.parse(first + [suite_start(1), run_end("pkg", 0)])
        self.assertEqual(unfinished["verdict"], "STREAM_INCOMPLETE")

    def test_failed_suite_followed_by_healthy_suite(self):
        for observed, verdict in ((True, "COMPLETE_WITH_FAILURES"), (False, "NOT_PROVEN")):
            with self.subTest(observed=observed):
                events = [test_event("failed", "a")] if observed else []
                receipt = self.parse([envelope("pkg"), suite_start(1)] + events + [
                    suite_end("failed", 0, int(observed)), suite_start(1),
                    test_event("ok", "b"), suite_end("ok", 1, 0), run_end("pkg", 101),
                ])
                self.assertEqual(receipt["verdict"], verdict)

    def test_orphan_test_does_not_belong_to_next_suite(self):
        receipt = self.parse([envelope("pkg"), test_event("ok", "orphan"),
                              suite_start(1), suite_end("ok", 1, 0), run_end("pkg", 0)])
        self.assertFalse(receipt["success_verdict"])

    def test_declared_zero_with_observed_test_events_is_not_proven(self):
        """A declared-empty suite cannot be reconciled with test events."""
        for observed_event in ("ok", "failed"):
            with self.subTest(observed_event=observed_event):
                suite_event = "ok" if observed_event == "ok" else "failed"
                passed = 1 if observed_event == "ok" else 0
                failed = 1 if observed_event == "failed" else 0
                exit_status = 0 if observed_event == "ok" else 101
                lines = [
                    envelope("pkg_healthy"),
                    suite_start(1),
                    test_event("started", "h::one"),
                    test_event("ok", "h::one"),
                    suite_end("ok", 1, 0),
                    run_end("pkg_healthy", 0),
                    envelope("pkg_contradictory"),
                    suite_start(0),
                    test_event("started", "c::one"),
                    test_event(observed_event, "c::one"),
                    suite_end(suite_event, passed, failed),
                    run_end("pkg_contradictory", exit_status),
                ]
                receipt = self.parse(lines)
                self.assertEqual(receipt["verdict"], "NOT_PROVEN")
                self.assertEqual(receipt["exit_code"], 6)
                self.assertFalse(receipt["success_verdict"])
                self.assertEqual(receipt["counts"]["failed"], failed)
                contradictory = receipt["blocks"][1]
                self.assertEqual(contradictory["verdict"], "NOT_PROVEN")
                self.assertIn(
                    "suite declared zero tests but observed test events",
                    contradictory["reasons"],
                )
                expected_failures = (
                    [
                        {
                            "package": "pkg_contradictory",
                            "target": "lib",
                            "name": "c::one",
                            "block_start_line": 7,
                        }
                    ]
                    if failed
                    else []
                )
                self.assertEqual(receipt["failures"], expected_failures)


if __name__ == "__main__":
    unittest.main(verbosity=2)
