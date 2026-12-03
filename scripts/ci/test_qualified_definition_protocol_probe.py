#!/usr/bin/env python3
"""Discriminating oracle and workflow controls for the definition protocol probe."""

import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest
from unittest.mock import patch

PROBE_PATH = Path(__file__).with_name("qualified_definition_protocol_probe.py")
SPEC = importlib.util.spec_from_file_location("definition_protocol_probe", PROBE_PATH)
if SPEC is None or SPEC.loader is None:
    raise RuntimeError(f"cannot load {PROBE_PATH}")
PROBE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PROBE)
ROOT = PROBE_PATH.resolve().parents[2]
CALLER_PATH = Path.cwd().resolve() / "probe-fixture" / "app" / "main.pl"
TARGET_PATH = Path.cwd().resolve() / "probe-fixture" / "lib" / "Scale24" / "Mod00.pm"


def location(path: Path, line: int):
    return [{"uri": path.as_uri(), "range": {"start": {"line": line, "character": 0},
                                           "end": {"line": line, "character": 36}}}]


def format_location():
    result = location(CALLER_PATH, 1)
    result[0]["range"]["end"]["line"] = 4
    return result


def variable_location():
    result = location(CALLER_PATH, 3)
    result[0]["range"]["start"]["character"] = 4
    return result


def successful_report():
    return {"observations": {"qualified_before_target_open": [],
                             "bare_local_control": location(CALLER_PATH, 5),
                             "qualified_after_target_open": location(TARGET_PATH, 3),
                             "qualified_inside_package_block": [],
                             "qualified_alias_after_edit": location(CALLER_PATH, 1),
                             "qualified_inside_constant_value": [],
                             "qualified_constant_control": location(CALLER_PATH, 1),
                             "bare_constant_control": location(CALLER_PATH, 1),
                             "qualified_inside_labeled_statement": [],
                             "goto_label_control": location(CALLER_PATH, 2),
                             "label_declaration_control": location(CALLER_PATH, 2),
                             "qualified_inside_format_value": [],
                             "format_declaration_control": format_location(),
                             "qualified_inside_attribute_default": [],
                             "qualified_variable_control": variable_location(),
                             "bare_variable_control": variable_location(),
                             "qualified_call_same_name_package": [],
                             "same_name_package_declaration_control": location(CALLER_PATH, 0),
                             **{f"qualified_{case}_call": [] for case in PROBE.ARITHMETIC_CASES},
                             "qualified_inside_qualified_format_value": [],
                             "qualified_format_declaration_control": format_location(),
                             "qualified_format_name_end_control": format_location(),
                             **{f"super_{case}_call": [] for case, _ in PROBE.SUPER_CASES},
                             "super_helper_declaration_control": location(CALLER_PATH, 1),
                             "super_parent_override_control": location(CALLER_PATH, 1)},
            "position_encoding": "utf-16", "exit": 0, "cleanup": "protocol_exit_reaped",
            "binary_sha256_before": "a" * 64, "binary_sha256_after": "a" * 64}


class OracleTests(unittest.TestCase):
    def outcomes(self, report):
        return PROBE.assertions(report, CALLER_PATH, TARGET_PATH)

    def test_correct_refusal_local_call_and_recovery_pass(self):
        self.assertTrue(all(self.outcomes(successful_report()).values()))

    def test_historical_wrong_caller_is_red_while_controls_stay_green(self):
        report = successful_report()
        report["observations"]["qualified_before_target_open"] = location(CALLER_PATH, 5)
        outcomes = self.outcomes(report)
        self.assertFalse(outcomes.pop("missing_index_never_returns_wrong_package"))
        self.assertTrue(all(outcomes.values()))

    def test_decoy_and_wrong_target_line_are_rejected(self):
        report = successful_report()
        for bad in (location(CALLER_PATH.with_name("Decoy.pm"), 1), location(TARGET_PATH, 2)):
            report["observations"]["qualified_before_target_open"] = bad
            self.assertFalse(self.outcomes(report)["missing_index_never_returns_wrong_package"])

    def test_always_empty_implementation_fails_both_positive_controls(self):
        report = successful_report()
        report["observations"] = {key: [] for key in report["observations"]}
        outcomes = self.outcomes(report)
        self.assertTrue(outcomes["missing_index_never_returns_wrong_package"])
        self.assertFalse(outcomes["bare_local_declaration_retained"])
        self.assertFalse(outcomes["target_didOpen_recovers_exact_declaration"])
        self.assertFalse(outcomes["exact_qualified_alias_retained_after_edit"])
        self.assertFalse(outcomes["qualified_constant_navigation_retained"])
        self.assertFalse(outcomes["bare_constant_navigation_retained"])
        self.assertFalse(outcomes["goto_label_navigation_retained"])
        self.assertFalse(outcomes["label_declaration_navigation_retained"])
        self.assertFalse(outcomes["format_declaration_navigation_retained"])
        self.assertFalse(outcomes["qualified_variable_navigation_retained"])
        self.assertFalse(outcomes["bare_variable_navigation_retained"])
        self.assertFalse(outcomes["same_name_package_declaration_retained"])
        self.assertFalse(outcomes["qualified_format_declaration_navigation_retained"])
        self.assertFalse(outcomes["qualified_format_name_end_navigation_retained"])

    def test_arithmetic_operators_cannot_be_variable_sigils_or_borrow_labels(self):
        for line, case in enumerate(PROBE.ARITHMETIC_CASES, 1):
            report = successful_report()
            key = f"qualified_{case}_call"
            outcome = f"{case}_call_never_returns_containing_label"
            report["observations"][key] = location(CALLER_PATH, line)
            outcomes = self.outcomes(report)
            self.assertFalse(outcomes.pop(outcome))
            self.assertTrue(all(outcomes.values()))
            del report["observations"][key]
            self.assertFalse(self.outcomes(report)[outcome])

    def test_qualified_format_declaration_retained_without_borrowing_value_body(self):
        report = successful_report()
        report["observations"]["qualified_inside_qualified_format_value"] = format_location()
        outcomes = self.outcomes(report)
        self.assertFalse(outcomes.pop("qualified_format_value_never_returns_containing_format"))
        self.assertTrue(all(outcomes.values()))
        del report["observations"]["qualified_inside_qualified_format_value"]
        self.assertFalse(self.outcomes(report)["qualified_format_value_never_returns_containing_format"])
        report = successful_report()
        report["observations"]["qualified_format_declaration_control"] = []
        self.assertFalse(self.outcomes(report)["qualified_format_declaration_navigation_retained"])
        for wrong in ([], location(CALLER_PATH, 3)):
            report["observations"]["qualified_format_name_end_control"] = wrong
            self.assertFalse(self.outcomes(report)["qualified_format_name_end_navigation_retained"])
        del report["observations"]["qualified_format_name_end_control"]
        self.assertFalse(self.outcomes(report)["qualified_format_name_end_navigation_retained"])

    def test_same_name_package_refused_at_call_and_retained_at_declaration(self):
        report = successful_report()
        report["observations"]["qualified_call_same_name_package"] = location(CALLER_PATH, 0)
        outcomes = self.outcomes(report)
        self.assertFalse(outcomes.pop("same_name_package_cannot_stand_in_for_callable"))
        self.assertTrue(all(outcomes.values()))
        del report["observations"]["qualified_call_same_name_package"]
        self.assertFalse(self.outcomes(report)["same_name_package_cannot_stand_in_for_callable"])

    def test_super_refusals_require_observations_and_retain_proved_parent(self):
        for case, _ in PROBE.SUPER_CASES:
            report = successful_report()
            key = f"super_{case}_call"
            outcome = f"super_{case}_does_not_select_unproved_callable"
            report["observations"][key] = location(CALLER_PATH, 1)
            outcomes = self.outcomes(report)
            self.assertFalse(outcomes.pop(outcome))
            self.assertTrue(all(outcomes.values()))
            del report["observations"][key]
            self.assertFalse(self.outcomes(report)[outcome])
        for wrong in ([], location(CALLER_PATH, 4), location(TARGET_PATH, 1)):
            report = successful_report()
            report["observations"]["super_parent_override_control"] = wrong
            self.assertFalse(self.outcomes(report)["super_proven_parent_override_retained"])
        report = successful_report()
        report["observations"]["super_helper_declaration_control"] = []
        self.assertFalse(self.outcomes(report)["super_enclosing_helper_declaration_retained"])

    def test_same_line_call_tokens_are_not_declaration_targets(self):
        for key, outcome, line, valid_starts, wrong_start in (
            ("same_name_package_declaration_control", "same_name_package_declaration_retained", 0, (0, 8),
             PROBE.SAME_NAME_PACKAGE.index("Other::compute_0", 9)),
            ("qualified_constant_control", "qualified_constant_navigation_retained", 1, (0, 13),
             PROBE.CONSTANT_VALUE.splitlines()[1].index("Other::compute_0")),
            ("bare_constant_control", "bare_constant_navigation_retained", 1, (0, 13),
             PROBE.CONSTANT_VALUE.splitlines()[1].index("Other::compute_0")),
            ("goto_label_control", "goto_label_navigation_retained", 2, (0,),
             PROBE.LABEL_CALL.splitlines()[2].index("Other::compute_0")),
            ("label_declaration_control", "label_declaration_navigation_retained", 2, (0,),
             PROBE.LABEL_CALL.splitlines()[2].index("Other::compute_0")),
        ):
            report = successful_report()
            answer = location(CALLER_PATH, line)
            for start in valid_starts:
                answer[0]["range"]["start"]["character"] = start
                report["observations"][key] = answer
                self.assertTrue(self.outcomes(report)[outcome])
            answer[0]["range"]["start"]["character"] = wrong_start
            self.assertFalse(self.outcomes(report)[outcome])

    def test_every_positive_requires_a_source_backed_declaration_start(self):
        for key, outcome, line, starts in (
            ("bare_local_control", "bare_local_declaration_retained", 5, (0, 4)),
            ("qualified_after_target_open", "target_didOpen_recovers_exact_declaration", 3, (0, 4)),
            ("qualified_alias_after_edit", "exact_qualified_alias_retained_after_edit", 1, (0,)),
            ("format_declaration_control", "format_declaration_navigation_retained", 1, (0, 7)),
            ("qualified_format_declaration_control", "qualified_format_declaration_navigation_retained", 1, (0, 7)),
            ("qualified_format_name_end_control", "qualified_format_name_end_navigation_retained", 1, (0, 7)),
            ("qualified_variable_control", "qualified_variable_navigation_retained", 3, (4,)),
            ("bare_variable_control", "bare_variable_navigation_retained", 3, (4,)),
            ("super_helper_declaration_control", "super_enclosing_helper_declaration_retained", 1, (0, 4)),
            ("super_parent_override_control", "super_proven_parent_override_retained", 1, (0, 4)),
        ):
            with self.subTest(key=key):
                report = successful_report()
                path = TARGET_PATH if key == "qualified_after_target_open" else CALLER_PATH
                answer = location(path, line)
                report["observations"][key] = answer
                for start in starts:
                    answer[0]["range"]["start"]["character"] = start
                    self.assertTrue(self.outcomes(report)[outcome])
                answer[0]["range"]["start"]["character"] = 34
                self.assertFalse(self.outcomes(report)[outcome])

    def test_format_name_header_and_full_declaration_spans_are_valid_but_other_lines_are_not(self):
        report = successful_report()
        for end_line in (1, 4, 5):
            answer = format_location()
            answer[0]["range"]["end"]["line"] = end_line
            report["observations"]["format_declaration_control"] = answer
            self.assertTrue(self.outcomes(report)["format_declaration_navigation_retained"])
        report["observations"]["format_declaration_control"] = location(CALLER_PATH, 3)
        self.assertFalse(self.outcomes(report)["format_declaration_navigation_retained"])

    def test_format_and_attribute_containers_refused_with_declaration_variable_controls(self):
        for key, outcome, wrong in (
            ("qualified_inside_format_value", "format_value_never_returns_containing_format", format_location()),
            ("qualified_inside_attribute_default", "attribute_default_never_returns_containing_scalar", location(CALLER_PATH, 2)),
        ):
            report = successful_report()
            report["observations"][key] = wrong
            outcomes = self.outcomes(report)
            self.assertFalse(outcomes.pop(outcome))
            self.assertTrue(all(outcomes.values()))
            del report["observations"][key]
            self.assertFalse(self.outcomes(report)[outcome])

    def test_containing_label_refused_while_real_label_navigation_is_retained(self):
        report = successful_report()
        report["observations"]["qualified_inside_labeled_statement"] = location(CALLER_PATH, 2)
        outcomes = self.outcomes(report)
        self.assertFalse(outcomes.pop("qualified_call_never_returns_containing_label"))
        self.assertTrue(all(outcomes.values()))
        del report["observations"]["qualified_inside_labeled_statement"]
        self.assertFalse(self.outcomes(report)["qualified_call_never_returns_containing_label"])

    def test_containing_constant_refused_while_constant_navigation_is_retained(self):
        report = successful_report()
        report["observations"]["qualified_inside_constant_value"] = location(CALLER_PATH, 1)
        outcomes = self.outcomes(report)
        self.assertFalse(outcomes.pop("constant_value_never_returns_containing_constant"))
        self.assertTrue(all(outcomes.values()))
        del report["observations"]["qualified_inside_constant_value"]
        self.assertFalse(self.outcomes(report)["constant_value_never_returns_containing_constant"])

    def test_enclosing_package_and_unobserved_block_call_are_rejected(self):
        report = successful_report()
        report["observations"]["qualified_inside_package_block"] = location(CALLER_PATH, 0)
        self.assertFalse(self.outcomes(report)["unresolved_call_never_returns_enclosing_package"])
        del report["observations"]["qualified_inside_package_block"]
        self.assertFalse(self.outcomes(report)["unresolved_call_never_returns_enclosing_package"])

    def test_unobserved_request_is_not_a_trustworthy_empty_answer(self):
        report = successful_report()
        del report["observations"]["qualified_before_target_open"]
        self.assertFalse(self.outcomes(report)["missing_index_never_returns_wrong_package"])

    def test_forced_kill_or_mutated_binary_cannot_pass(self):
        report = successful_report()
        report["cleanup"] = "owned_process_killed_reaped"
        self.assertFalse(self.outcomes(report)["server_clean_exit"])
        report = successful_report()
        report["binary_sha256_after"] = "b" * 64
        self.assertFalse(self.outcomes(report)["binary_unchanged"])
        del report["binary_sha256_before"]
        del report["binary_sha256_after"]
        self.assertFalse(self.outcomes(report)["binary_unchanged"])

    def test_uri_encoding_and_exact_single_target(self):
        answer = location(TARGET_PATH, 3)
        # Encode only the filesystem drive separator, never the file scheme.
        answer[0]["uri"] = location(TARGET_PATH, 3)[0]["uri"].replace("file:///C:", "file:///C%3A")
        self.assertTrue(PROBE.at_declaration(answer, TARGET_PATH, 3))
        self.assertFalse(PROBE.at_declaration(answer * 2, TARGET_PATH, 3))

    def test_stock_environment_removes_test_and_logging_overrides(self):
        with patch.dict(PROBE.os.environ, {"PERL_LSP_E2E": "1", "perl_lsp_log": "trace",
                                          "LSP_TEST_FALLBACKS": "1", "LC_ALL": "C.UTF-8",
                                          "PATH": "kept"}, clear=True):
            self.assertEqual(PROBE.stock_environment(), {"PATH": "kept"})

    def test_rpc_error_or_missing_result_is_instrument_failure(self):
        for response in ({"id": 1, "error": {"code": -32603}}, {"id": 1}):
            session = PROBE.Session.__new__(PROBE.Session)
            session.serial = 0
            session.deadline = time.perf_counter() + 30
            session.report = {"requests": []}
            session.send = lambda message: None
            session.receive = lambda deadline: response
            with self.assertRaises(ValueError):
                session.request("textDocument/definition", {})

    def test_only_document_supersession_retries_with_one_operation_deadline(self):
        session = PROBE.Session.__new__(PROBE.Session)
        session.deadline = time.perf_counter() + 30
        attempts = []

        def request(method, params, operation_deadline):
            attempts.append(operation_deadline)
            if len(attempts) == 1:
                raise PROBE.SupersededRequest("document moved")
            return []

        session.request = request
        self.assertEqual(session.request_after_edit("textDocument/definition", {}), [])
        self.assertEqual(attempts[0], attempts[1])
        self.assertLessEqual(attempts[0], time.perf_counter() + PROBE.REQUEST_SECONDS)
        session.request = lambda *args, **kwargs: (_ for _ in ()).throw(ValueError("server failure"))
        with self.assertRaises(ValueError):
            session.request_after_edit("textDocument/definition", {})

    def test_probe_positions_point_at_the_callable_in_utf16(self):
        lines = PROBE.CALLER.splitlines()
        self.assertEqual(lines[6][24], "m")
        self.assertEqual(lines[7][8], "m")
        self.assertTrue(lines[5].startswith("sub compute_0"))
        self.assertTrue(PROBE.TARGET_TEXT.splitlines()[3].startswith("sub compute_0"))
        self.assertEqual(PROBE.PACKAGE_BLOCK[PROBE.PACKAGE_BLOCK.index("compute_0") + 2], "m")
        self.assertEqual(PROBE.QUALIFIED_ALIAS.splitlines()[2][15], "m")
        constant_lines = PROBE.CONSTANT_VALUE.splitlines()
        self.assertEqual(constant_lines[1][constant_lines[1].index("compute_0") + 2], "m")
        self.assertEqual(constant_lines[2][constant_lines[2].index("VALUE") + 2], "L")
        self.assertEqual(constant_lines[3][constant_lines[3].index("VALUE") + 2], "L")
        label_lines = PROBE.LABEL_CALL.splitlines()
        self.assertEqual(label_lines[2][label_lines[2].index("compute_0") + 2], "m")
        self.assertEqual(label_lines[1][7], "R")
        self.assertEqual(label_lines[2][2], "R")
        self.assertEqual(PROBE.FORMAT_CALL.splitlines()[3][9], "m")
        self.assertEqual(PROBE.FORMAT_CALL.splitlines()[1][9], "P")
        moo_lines = PROBE.MOO_CALL.splitlines()
        self.assertEqual(moo_lines[2][moo_lines[2].index("compute_0") + 2], "m")
        self.assertEqual(moo_lines[4][11], "p")
        self.assertEqual(moo_lines[5][3], "p")
        self.assertEqual(PROBE.SAME_NAME_PACKAGE[PROBE.SAME_NAME_PACKAGE.rindex("compute_0") + 2], "m")
        self.assertEqual(PROBE.SAME_NAME_PACKAGE[PROBE.SAME_NAME_PACKAGE.index("compute_0") + 2], "m")
        for line in PROBE.ARITHMETIC_CALLS.splitlines()[1:]:
            self.assertEqual(line[line.index("compute_0") + 2], "m")
        self.assertEqual(PROBE.QUALIFIED_FORMAT_CALL.splitlines()[3][9], "m")
        line = PROBE.QUALIFIED_FORMAT_CALL.splitlines()[1]
        self.assertEqual(line[line.index("REPORT") + 2], "P")
        self.assertEqual(line[line.index("REPORT") + len("REPORT")], " ")


class WorkflowTests(unittest.TestCase):
    def test_windows_first_hour_subject_from_event(self):
        workflow = (ROOT / ".github/workflows/vscode-installed-first-hour-windows.yml").read_text(encoding="utf-8")
        resolver = workflow.split("        id: subject\n", 1)[1].split("\n      - name:", 1)[0]
        self.assertIn("        shell: python\n", resolver)
        script = textwrap.dedent(resolver.split("        run: |\n", 1)[1])
        pr, group, base = "a" * 40, "b" * 40, "c" * 40
        pull_request = {"pull_request": {"head": {"sha": pr}, "base": {"sha": base}}}
        merge_group = {"merge_group": {"head_sha": group, "base_sha": base}}

        for kind, payload, expected in (
            ("pull_request", pull_request, pr),
            ("merge_group", merge_group, group),
            ("merge_group", pull_request, None),
            ("pull_request", merge_group, None),
            ("merge_group", {"merge_group": {"head_sha": pr, "base_sha": base}}, None),
            ("merge_group", {"merge_group": {"head_sha": "", "base_sha": base}}, None),
            ("merge_group", {"merge_group": {"head_sha": group}}, None),
            ("pull_request", {"pull_request": {"head": {"sha": "HEAD"}, "base": {"sha": base}}}, None),
            ("workflow_dispatch", {}, None),
        ):
            with self.subTest(kind=kind, payload=payload), tempfile.TemporaryDirectory() as temp:
                event_path, output = Path(temp) / "event.json", Path(temp) / "output"
                event_path.write_text(json.dumps(payload), encoding="utf-8")
                result = subprocess.run(
                    [sys.executable, "-c", script], capture_output=True, text=True,
                    env={**os.environ, "GITHUB_EVENT_NAME": kind, "GITHUB_SHA": group,
                         "GITHUB_EVENT_PATH": str(event_path), "GITHUB_OUTPUT": str(output)},
                )
                if expected is None:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertFalse(output.exists())
                else:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(output.read_text(encoding="utf-8"), f"head={expected}\nbase={base}\n")

    def test_probe_refuses_empty_and_stale_checkout_subjects(self):
        stale = "9e6a11fb5056928a04bbfd05206927696fbf3692"  # Original #16991 proof head.
        with tempfile.TemporaryDirectory() as temp:
            receipt = Path(temp) / "qualified_definition_protocol.json"
            for sha in ("", stale):
                result = subprocess.run(
                    [sys.executable, str(PROBE_PATH), "--binary", sys.executable,
                     "--source-sha", sha, "--receipt-dir", temp], capture_output=True, text=True,
                )
                if sha == "":
                    self.assertEqual(result.returncode, 2)
                    self.assertIn("--source-sha must be an exact Git revision", result.stderr)
                    self.assertFalse(receipt.exists())
                else:
                    self.assertEqual(result.returncode, 1)
                    report = json.loads(receipt.read_text(encoding="utf-8"))
                    self.assertEqual(report["source_sha"], stale)
                    self.assertEqual(report["result"], "fail")
                    self.assertIn(f"differs from requested source {stale}", report["instrument_failure"])

    def test_existing_windows_job_uses_own_built_binary_and_retains_receipt(self):
        text = (ROOT / ".github/workflows/vscode-installed-first-hour-windows.yml").read_text(encoding="utf-8")
        inventory = ROOT / ".ci/editor-clients/group-paths/vscode-installed-first-hour-windows.paths"
        filters = inventory.read_text(encoding="utf-8").splitlines()
        self.assertIn("scripts/ci/qualified_definition_protocol_probe.py", filters)
        self.assertIn("scripts/ci/test_qualified_definition_protocol_probe.py", filters)
        build = text.index("      - name: Build current release server and DAP")
        probe = text.index("      - name: Qualified definition protocol regression")
        installed = text.index("      - name: Run installed first-hour byte leaf")
        self.assertLess(build, probe)
        self.assertLess(probe, installed)
        step = text[probe:installed]
        self.assertIn("working-directory: .", step)
        self.assertIn("${{ runner.temp }}/perl-lsp-first-hour-target/release/perllsp.exe", step)
        self.assertIn("QUALIFIED_DEFINITION_SOURCE_SHA: ${{ steps.subject.outputs.head }}", step)
        self.assertIn("--binary", step)
        self.assertIn('--source-sha "$env:QUALIFIED_DEFINITION_SOURCE_SHA"', step)
        self.assertIn("target/receipts/vscode-smoke/installed-first-hour-windows/qualified-definition-protocol", step)
        self.assertIn("if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }", step)
        self.assertIn("permissions:\n  contents: read", text)
        self.assertIn("persist-credentials: false", text)
        self.assertIn("      - name: Upload installed first-hour receipts\n        if: always()", text)
        self.assertNotIn("GITHUB_TOKEN", step)


if __name__ == "__main__":
    unittest.main()
