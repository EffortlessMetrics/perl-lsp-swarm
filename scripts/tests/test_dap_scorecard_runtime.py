#!/usr/bin/env python3
"""Focused unit tests for the exact-binary DAP scorecard driver."""

from __future__ import annotations

import importlib.util
import io
import stat
import sys
import tempfile
import textwrap
import threading
import time
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

SCRIPT = Path(__file__).resolve().parents[1] / "ci" / "dap_scorecard_runtime.py"
SPEC = importlib.util.spec_from_file_location("dap_scorecard_runtime", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)

import dap_scorecard_probes as PROBES  # noqa: E402
import dap_scorecard_transport as TRANSPORT  # noqa: E402


class _FakeProcess:
    def __init__(self) -> None:
        self.stdin = io.BytesIO()
        self.returncode: int | None = None
        self.wait_timeouts: list[float] = []

    def wait(self, timeout: float) -> int:
        self.wait_timeouts.append(timeout)
        self.returncode = 0
        return 0

    def poll(self) -> int | None:
        return self.returncode


class DapScorecardSessionTests(unittest.TestCase):
    def _scope_rows(self) -> dict[str, list[dict]]:
        return {
            "Package": [],
            "Globals": [],
            "Locals": [
                {"name": "$x", "value": "41", "variablesReference": 0},
                {"name": "@big", "value": '"ARRAY(0x0)"', "variablesReference": 0},
                {"name": "%meta", "value": '"HASH(0x0)"', "variablesReference": 0},
            ],
        }

    def _session_metrics(
        self,
        scope_rows: dict[str, list[dict]] | None = None,
        evaluate_body: dict | None = None,
        *,
        extra_scopes: list[tuple[str, list[dict]]] | None = None,
        raw_scopes: list[dict] | None = None,
        disconnect_error: Exception | None = None,
        stop: dict | None = None,
        frame: dict | None = None,
    ) -> tuple:
        # Replace only transport: the fixture, request routing, and all metric
        # decisions still come from the real probe_session_metrics function.
        entries = list((self._scope_rows() if scope_rows is None else scope_rows).items())
        entries.extend(extra_scopes or [])
        scopes = raw_scopes if raw_scopes is not None else [
            {"name": name, "variablesReference": index}
            for index, (name, _rows) in enumerate(entries, 1)
        ]
        variables = {index: rows for index, (_name, rows) in enumerate(entries, 1)}
        evaluate_body = {"result": "42"} if evaluate_body is None else evaluate_body

        program = ""

        def request(command: str, arguments: dict | None = None) -> dict:
            nonlocal program
            if command == "launch":
                program = arguments["program"]
                source = Path(arguments["program"]).read_text(encoding="utf-8")
                self.assertIn("my $x = 41;", source)
                self.assertIn("my $marker = $x + 1;", source)
                self.assertFalse(arguments["stopOnEntry"])
                return {}
            if command == "setBreakpoints":
                self.assertEqual(arguments["breakpoints"], [{"line": 6}])
                return {"breakpoints": [{"verified": True}]}
            if command == "configurationDone":
                return {}
            if command == "stackTrace":
                self.assertEqual(arguments, {"threadId": 7, "startFrame": 0, "levels": 1})
                top = {"id": 23, "line": 6, "source": {"path": program}}
                return {"stackFrames": [{**top, **(frame or {})}]}
            if command == "scopes":
                self.assertEqual(arguments, {"frameId": 23})
                return {"scopes": scopes}
            if command == "variables":
                return {"variables": variables[arguments["variablesReference"]]}
            if command == "evaluate":
                self.assertEqual(
                    arguments,
                    {"expression": "$x + 1", "frameId": 23,
                     "context": "watch", "allowSideEffects": False},
                )
                return evaluate_body
            self.fail(f"unexpected DAP request: {command}")

        with patch.object(PROBES, "DapProcess") as process:
            dap = process.return_value.__enter__.return_value
            process.return_value.__exit__.return_value = False
            dap.request.side_effect = request
            dap.wait_event.return_value = {
                "threadId": 7, "reason": "breakpoint", **(stop or {})
            }
            dap.rss_kb.return_value = 2048
            dap.disconnect.side_effect = disconnect_error
            metrics = PROBES.probe_session_metrics(
                Path("unused-perl-dap"), 1.0, TRANSPORT.InvocationCounter()
            )
            dap.initialize.assert_called_once_with()
            dap.wait_event.assert_called_once_with("stopped")
            dap.disconnect.assert_called_once_with()
            dap.rss_kb.assert_called_once_with()
        return metrics, dap

    def _assert_metrics(
        self, metrics: tuple, variables: str, evaluate: str, deep: str = "NOT_PROVEN"
    ) -> None:
        self.assertEqual(
            [metric["status"] for metric in metrics],
            [variables, evaluate, deep, "MEASURED"],
        )
        for metric in metrics:
            self.assertEqual(set(metric), {"status", "detail"})
            self.assertIsInstance(metric["detail"], str)

    def test_session_accepts_exact_strings_despite_package_and_global_shadows(self) -> None:
        scopes = self._scope_rows()
        scopes["Package"] = [{"name": "$main::x", "value": "999"}]
        scopes["Globals"] = [{"name": "$x", "value": "0"}]
        metrics, dap = self._session_metrics(scopes)
        self._assert_metrics(metrics, "PASS", "PASS")
        self.assertEqual(
            [call.args[0] for call in dap.request.call_args_list],
            ["launch", "setBreakpoints", "configurationDone", "stackTrace", "scopes",
             "variables", "variables", "variables", "evaluate",
             "variables", "variables", "variables"],
        )

    def test_session_variables_rejects_inexact_or_non_string_values(self) -> None:
        for value in (
            "999", "141", "410", "wrong value 41", " 41", "41\n", "41.0", "",
            41, 41.0, True, False, None, ["41"], {"value": "41"},
        ):
            with self.subTest(value=value):
                scopes = self._scope_rows()
                scopes["Locals"][0]["value"] = value
                metrics, _dap = self._session_metrics(scopes)
                self._assert_metrics(metrics, "FAIL", "PASS")
                self.assertIn("string '41'", metrics[0]["detail"])
        scopes = self._scope_rows()
        del scopes["Locals"][0]["value"]
        metrics, _dap = self._session_metrics(scopes)
        self._assert_metrics(metrics, "FAIL", "PASS")

    def test_session_variables_requires_the_exact_locals_name(self) -> None:
        for scope, name in (
            (None, None),
            ("Package", "$x"), ("Package", "$main::x"),
            ("Globals", "$x"), ("Globals", "$main::x"),
            ("Locals", "$main::x"), ("Locals", "$x999"),
        ):
            with self.subTest(scope=scope, name=name):
                scopes = self._scope_rows()
                scopes["Locals"].pop(0)
                if scope is not None:
                    scopes[scope].append({"name": name, "value": "41"})
                metrics, _dap = self._session_metrics(scopes)
                self._assert_metrics(metrics, "FAIL", "PASS")

    def test_session_variables_rejects_missing_locals_scope(self) -> None:
        scopes = self._scope_rows()
        scopes["Package"] = scopes.pop("Locals")
        metrics, _dap = self._session_metrics(scopes)
        self._assert_metrics(metrics, "FAIL", "PASS", deep="FAIL")

    def test_session_variables_rejects_duplicate_locals_rows(self) -> None:
        for values in (("41", "41"), ("999", "41"), ("41", "999")):
            with self.subTest(values=values):
                scopes = self._scope_rows()
                scopes["Locals"].pop(0)
                scopes["Locals"].extend({"name": "$x", "value": value} for value in values)
                metrics, _dap = self._session_metrics(scopes)
                self._assert_metrics(metrics, "FAIL", "PASS")
                self.assertIn("exactly one Locals $x row", metrics[0]["detail"])

    def test_session_variables_rejects_duplicate_locals_scopes(self) -> None:
        for values in (("41", "41"), ("999", "41"), ("41", "999")):
            with self.subTest(values=values):
                scopes = self._scope_rows()
                scopes["Locals"][0]["value"] = values[0]
                second_locals = self._scope_rows()["Locals"]
                second_locals[0]["value"] = values[1]
                metrics, _dap = self._session_metrics(
                    scopes, extra_scopes=[("Locals", second_locals)]
                )
                self._assert_metrics(metrics, "FAIL", "PASS")
                self.assertIn("exactly one Locals scope", metrics[0]["detail"])

    def test_session_variables_rejects_duplicate_locals_scope_references(self) -> None:
        # Reference 3 maps to the valid Locals rows; zero is not a valid reference.
        for references in ((3, 3), (3, 0), (0, 3)):
            with self.subTest(references=references):
                metrics, _dap = self._session_metrics(
                    raw_scopes=[
                        {"name": "Locals", "variablesReference": reference}
                        for reference in references
                    ]
                )
                self._assert_metrics(metrics, "FAIL", "PASS")
                self.assertIn("exactly one Locals scope", metrics[0]["detail"])

    def test_session_evaluate_rejects_inexact_or_non_string_results(self) -> None:
        for result in (
            "142", "420", "wrong result 42", " 42", "42\n", "42.0", "41", "",
            42, 42.0, True, False, None, ["42"], {"result": "42"},
        ):
            with self.subTest(result=result):
                metrics, _dap = self._session_metrics(evaluate_body={"result": result})
                self._assert_metrics(metrics, "PASS", "FAIL")
        metrics, _dap = self._session_metrics(evaluate_body={})
        self._assert_metrics(metrics, "PASS", "FAIL")

    def test_session_keeps_aggregate_and_unnamed_row_checks(self) -> None:
        for missing in ("@big", "%meta", None):
            with self.subTest(missing=missing):
                scopes = self._scope_rows()
                if missing is None:
                    scopes["Globals"].append({"value": "0"})
                else:
                    scopes["Locals"] = [
                        row for row in scopes["Locals"] if row["name"] != missing
                    ]
                metrics, _dap = self._session_metrics(scopes)
                self._assert_metrics(
                    metrics, "FAIL", "PASS", deep="FAIL" if missing == "@big" else "NOT_PROVEN"
                )

    def test_session_keeps_package_aggregate_names(self) -> None:
        scopes = self._scope_rows()
        meta = scopes["Locals"].pop()
        meta["name"] = "%main::meta"
        scopes["Package"].append(meta)
        metrics, _dap = self._session_metrics(scopes)
        self._assert_metrics(metrics, "PASS", "PASS")

    def test_session_does_not_return_metrics_after_disconnect_failure(self) -> None:
        with self.assertRaisesRegex(MODULE.ScorecardError, "disconnect failed"):
            self._session_metrics(disconnect_error=MODULE.ScorecardError("disconnect failed"))

    def _scorecard(self, **session: object) -> dict:
        """Compose the real runtime reducer with the real session probe."""

        def fake_session(*_args: object) -> tuple:
            return self._session_metrics(**session)[0]

        fixtures = {name: SCRIPT for name in MODULE.LAUNCH_FIXTURES}
        with (
            patch.object(MODULE, "validate_runtime_inputs"),
            patch.object(MODULE, "run_text", return_value="v"),
            patch.object(MODULE, "probe_launch", return_value=1),
            patch.object(MODULE, "probe_attach", return_value=1),
            patch.object(MODULE, "probe_session_metrics", fake_session),
        ):
            return MODULE.build_scorecard(SCRIPT, SCRIPT, fixtures, 1.0)

    def _details(self, scorecard: dict) -> list[str]:
        metrics = [scorecard[name] for name in PROBES.SESSION_METRICS]
        self.assertEqual([metric["status"] for metric in metrics], ["FAIL"] * 4)
        return [metric["detail"] for metric in metrics]

    def test_teardown_failure_keeps_every_observed_metric(self) -> None:
        details = self._details(
            self._scorecard(disconnect_error=MODULE.ScorecardError("broken pipe"))
        )
        for detail in details:
            self.assertIn("failed during teardown: broken pipe", detail)
        self.assertIn("variables had observed PASS", details[0])
        self.assertIn("evaluate had observed PASS", details[1])
        self.assertIn("deep_pagination had observed NOT_PROVEN", details[2])
        self.assertIn("memory had observed MEASURED", details[3])

    def test_teardown_failure_does_not_hide_the_first_failure(self) -> None:
        details = self._details(
            self._scorecard(
                evaluate_body={"result": "999"},
                disconnect_error=MODULE.ScorecardError("broken pipe"),
            )
        )
        self.assertIn("variables had observed PASS", details[0])
        self.assertIn("evaluate had observed FAIL", details[1])
        self.assertIn("'999'", details[1])
        self.assertIn("broken pipe", details[1])

    def test_session_rejects_a_stop_that_is_not_the_breakpoint(self) -> None:
        for reason in ("exception", "step", "entry", "pause", "", None):
            with (
                self.subTest(reason=reason),
                self.assertRaisesRegex(MODULE.ScorecardError, "reason 'breakpoint'"),
            ):
                self._session_metrics(stop={"reason": reason})

    def test_session_rejects_a_top_frame_away_from_the_breakpoint(self) -> None:
        for line in (5, 7, 999, "6", True, None):
            with (
                self.subTest(line=line),
                self.assertRaisesRegex(MODULE.ScorecardError, "top frame at line 6"),
            ):
                self._session_metrics(frame={"line": line})
        for source in ({"path": "/wrong/file.pl"}, {"path": None}, {}, None):
            with (
                self.subTest(source=source),
                self.assertRaisesRegex(MODULE.ScorecardError, "got source path"),
            ):
                self._session_metrics(frame={"source": source})

    def test_session_rejects_a_fabricated_hash_value(self) -> None:
        for value in ("999", "(", "", 999, None, '"ARRAY(0x0)"'):
            with self.subTest(value=value):
                scopes = self._scope_rows()
                scopes["Locals"][2]["value"] = value
                metrics, _dap = self._session_metrics(scopes)
                self._assert_metrics(metrics, "FAIL", "PASS")
                self.assertIn("opaque HASH marker", metrics[0]["detail"])

    def test_attach_requires_the_peer_stop_on_the_advertised_thread(self) -> None:
        stop, threads = {"reason": "breakpoint", "threadId": 1}, [{"id": 1}]
        PROBES._require_attach_stop(stop, threads)
        for change, advertised in (
            ({"reason": "entry"}, threads),
            ({"reason": None}, threads),
            ({"threadId": 7}, threads),
            ({"threadId": None}, threads),
            ({}, []),
            ({}, [{"id": 1}, {"id": 2}]),
        ):
            with (
                self.subTest(change=change, advertised=advertised),
                self.assertRaisesRegex(MODULE.ScorecardError, "^attach "),
            ):
                PROBES._require_attach_stop({**stop, **change}, advertised)

    def test_early_failure_names_its_phase_and_the_unreached_metrics(self) -> None:
        def fail(command: str, _arguments: dict | None = None) -> dict:
            if command == "stackTrace":
                raise MODULE.ScorecardError("no frames")
            return {"breakpoints": [{"verified": True}]}

        with patch.object(PROBES, "DapProcess") as process:
            dap = process.return_value.__enter__.return_value
            process.return_value.__exit__.return_value = False
            dap.request.side_effect = fail
            dap.wait_event.return_value = {"threadId": 7, "reason": "breakpoint"}
            with self.assertRaises(PROBES.SessionProbeError) as caught:
                PROBES.probe_session_metrics(
                    Path("unused-perl-dap"), 1.0, TRANSPORT.InvocationCounter()
                )
        self.assertEqual(caught.exception.phase, "stack and scopes")
        for name, metric in zip(
            PROBES.SESSION_METRICS, caught.exception.metric_failures(), strict=True
        ):
            self.assertEqual(metric["status"], "FAIL")
            self.assertIn("failed during stack and scopes: no frames", metric["detail"])
            self.assertIn(f"{name} was not observed", metric["detail"])

    def test_cleanup_failure_does_not_replace_the_primary_failure(self) -> None:
        dap = object.__new__(TRANSPORT.DapProcess)

        def fail_close() -> None:
            raise TRANSPORT.subprocess.TimeoutExpired("perl-dap", 2)

        dap.close = fail_close
        with self.assertRaisesRegex(MODULE.ScorecardError, "primary"):
            with dap:
                raise MODULE.ScorecardError("primary")
        with self.assertRaisesRegex(MODULE.ScorecardError, "failed to stop perl-dap"):
            with dap:
                pass


class DapScorecardRuntimeTests(unittest.TestCase):
    def _executable(self, root: Path, name: str, source: str) -> Path:
        path = root / name
        path.write_text("#!/usr/bin/env python3\n" + textwrap.dedent(source), encoding="utf-8")
        path.chmod(path.stat().st_mode | stat.S_IXUSR)
        return path

    def _valid_scorecard(self) -> dict:
        ended = time.time_ns() // 1_000_000
        started = ended - 100
        return {
            "created_unix_seconds": ended // 1000,
            "timing": {
                "started_unix_ms": started,
                "ended_unix_ms": ended,
                "duration_ms": 100,
                "max_duration_ms": MODULE.MAX_SCORECARD_DURATION_MS,
            },
            "subject": {
                "process_invocations": MODULE.REQUIRED_PROCESS_INVOCATIONS,
            },
            "launch": {"passed": 5, "total": 5, "p50_ms": 1, "p95_ms": 1},
            "attach": {"passed": 5, "total": 5},
            "variables": {"status": "PASS", "detail": "ok"},
            "evaluate": {"status": "PASS", "detail": "ok"},
            "deep_pagination": {"status": "NOT_PROVEN", "detail": "honest marker"},
            "memory": {"status": "MEASURED", "detail": "ok"},
        }

    def test_percentile_uses_harness_nearest_rank(self) -> None:
        values = [50, 10, 40, 20, 30]
        self.assertEqual(MODULE.percentile(values, 50), 30)
        self.assertEqual(MODULE.percentile(values, 95), 50)
        self.assertIsNone(MODULE.percentile([], 50))

    def test_frame_round_trip(self) -> None:
        message = {"type": "event", "seq": 1, "event": "stopped", "body": {"threadId": 7}}
        framed = MODULE.frame_message(message)
        self.assertEqual(MODULE.read_framed_message(io.BytesIO(framed)), message)

    def test_missing_content_length_fails(self) -> None:
        with self.assertRaises(MODULE.ScorecardError):
            MODULE.read_framed_message(io.BytesIO(b"X-Test: 1\r\n\r\n{}"))

    def test_duplicate_content_length_fails(self) -> None:
        with self.assertRaises(MODULE.ScorecardError):
            MODULE.read_framed_message(
                io.BytesIO(b"Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}")
            )

    def test_negative_content_length_fails(self) -> None:
        with self.assertRaises(MODULE.ScorecardError):
            MODULE.read_framed_message(io.BytesIO(b"Content-Length: -1\r\n\r\n"))

    def test_oversized_body_is_rejected_before_allocation(self) -> None:
        oversized = TRANSPORT.MAX_FRAME_BODY_BYTES + 1
        with self.assertRaisesRegex(MODULE.ScorecardError, "body exceeds"):
            MODULE.read_framed_message(
                io.BytesIO(f"Content-Length: {oversized}\r\n\r\n".encode("ascii"))
            )

    def test_fixture_parser_requires_canonical_name(self) -> None:
        name, path = MODULE._parse_fixture("hello=/tmp/hello.pl")
        self.assertEqual(name, "hello")
        self.assertEqual(path, Path("/tmp/hello.pl"))
        with self.assertRaises(Exception):
            MODULE._parse_fixture("unknown=/tmp/hello.pl")

    def test_noisy_server_hits_bounded_retention_envelope(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            binary = self._executable(
                Path(temp_dir),
                "noisy-adapter",
                f"""
                import json
                import sys
                import time

                for index in range({TRANSPORT.MAX_RETAINED_MESSAGES + 32}):
                    body = json.dumps(
                        {{
                            "type": "event",
                            "seq": index + 1,
                            "event": "noise",
                            "body": {{"output": str(index)}},
                        }},
                        separators=(",", ":"),
                    ).encode("utf-8")
                    sys.stdout.buffer.write(
                        f"Content-Length: {{len(body)}}\\r\\n\\r\\n".encode("ascii") + body
                    )
                    sys.stdout.buffer.flush()
                    time.sleep(0.001)
                time.sleep(30)
                """,
            )
            with TRANSPORT.DapProcess(binary, 3.0) as dap:
                with self.assertRaises(MODULE.ScorecardError) as raised:
                    dap.wait_event("never-arrives")
            self.assertTrue(
                "envelope" in str(raised.exception) or "bounded capacity" in str(raised.exception),
                str(raised.exception),
            )

    def test_output_flood_does_not_starve_lifecycle_event(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            binary = self._executable(
                Path(temp_dir),
                "output-flood-adapter.py",
                f"""
                import json
                import sys
                import time

                for index in range({TRANSPORT.MESSAGE_QUEUE_CAPACITY * 3}):
                    body = json.dumps(
                        {{
                            "type": "event",
                            "seq": index + 1,
                            "event": "output",
                            "body": {{"output": str(index)}},
                        }},
                        separators=(",", ":"),
                    ).encode("utf-8")
                    sys.stdout.buffer.write(
                        f"Content-Length: {{len(body)}}\\r\\n\\r\\n".encode("ascii") + body
                    )
                    sys.stdout.buffer.flush()
                    time.sleep(0.001)
                body = json.dumps(
                    {{"type": "event", "seq": 1000, "event": "stopped", "body": {{"threadId": 7}}}},
                    separators=(",", ":"),
                ).encode("utf-8")
                sys.stdout.buffer.write(
                    f"Content-Length: {{len(body)}}\\r\\n\\r\\n".encode("ascii") + body
                )
                sys.stdout.buffer.flush()
                time.sleep(30)
                """,
            )
            real_popen = TRANSPORT.subprocess.Popen

            def spawn_python(argv, **kwargs):
                return real_popen([sys.executable, str(argv[0]), *argv[1:]], **kwargs)

            TRANSPORT.subprocess.Popen = spawn_python
            try:
                with TRANSPORT.DapProcess(binary, 3.0) as dap:
                    time.sleep(0.5)
                    stopped = dap.wait_event("stopped")
                    self.assertEqual(stopped["threadId"], 7)
            finally:
                TRANSPORT.subprocess.Popen = real_popen

    def test_stderr_tail_is_hard_byte_bounded(self) -> None:
        suffix = b"TAIL"
        dap = object.__new__(TRANSPORT.DapProcess)
        dap.process = SimpleNamespace(
            stderr=io.BytesIO(
                b"x" * (TRANSPORT.MAX_STDERR_TAIL_BYTES + TRANSPORT.STDERR_READ_CHUNK_BYTES)
                + suffix
            )
        )
        dap._stderr = bytearray()
        dap._stderr_lock = threading.Lock()

        dap._stderr_loop()

        self.assertLessEqual(len(dap._stderr), TRANSPORT.MAX_STDERR_TAIL_BYTES)
        self.assertTrue(dap.stderr_tail().endswith(suffix.decode("ascii")))

    def test_invocation_counter_records_real_process_spawn(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            binary = self._executable(
                Path(temp_dir),
                "sleeping-adapter",
                """
                import time
                time.sleep(30)
                """,
            )
            counter = TRANSPORT.InvocationCounter()
            dap = TRANSPORT.DapProcess(binary, 1.0, counter)
            try:
                self.assertEqual(counter.count, 1)
            finally:
                dap.close()

    def test_disconnect_requires_response_terminated_and_clean_exit(self) -> None:
        dap = object.__new__(TRANSPORT.DapProcess)
        dap.timeout_seconds = 2.0
        dap.process = _FakeProcess()
        requests: list[tuple[str, dict]] = []
        events: list[str] = []
        dap.request = (
            lambda command, arguments=None: requests.append((command, arguments or {})) or {}
        )
        dap.wait_event = lambda event: events.append(event) or {}

        dap.disconnect()

        self.assertEqual(requests, [("disconnect", {})])
        self.assertEqual(events, ["terminated"])
        self.assertTrue(dap.process.stdin.closed)
        self.assertEqual(dap.process.returncode, 0)
        self.assertEqual(dap.process.wait_timeouts, [2.0])

    def test_disconnect_failure_is_not_swallowed(self) -> None:
        dap = object.__new__(TRANSPORT.DapProcess)
        dap.timeout_seconds = 2.0
        dap.process = _FakeProcess()

        def fail_request(command: str, arguments: dict | None = None) -> dict:
            raise MODULE.ScorecardError(f"{command} failed")

        dap.request = fail_request
        dap.wait_event = lambda event: {}
        with self.assertRaisesRegex(MODULE.ScorecardError, "disconnect failed"):
            dap.disconnect()

    def test_scorecard_failures_reject_skip_low_rates_and_bad_timing(self) -> None:
        scorecard = self._valid_scorecard()
        scorecard["launch"]["passed"] = 3
        scorecard["deep_pagination"] = {"status": "PASS", "detail": "claimed a page"}
        scorecard["timing"]["duration_ms"] = MODULE.MAX_SCORECARD_DURATION_MS + 1
        scorecard["subject"]["process_invocations"] = 1
        failures = MODULE.scorecard_failures(scorecard)
        self.assertTrue(any("launch below threshold" in item for item in failures))
        self.assertTrue(any("deep_pagination" in item for item in failures))
        self.assertTrue(any("duration exceeded" in item for item in failures))
        self.assertTrue(any("invocation count" in item for item in failures))

    def test_valid_timing_and_invocation_receipt_has_no_policy_failures(self) -> None:
        self.assertEqual(MODULE.scorecard_failures(self._valid_scorecard()), [])

    def test_deep_pagination_selects_unique_locals_big(self) -> None:
        expected = {"name": "@big", "value": "ARRAY(0x0)"}
        scopes = {
            "Package": [
                {
                    "name": "@unrelated",
                    "variablesReference": 12_001,
                    "indexedVariables": 200,
                }
            ],
            "Locals": [expected],
        }
        self.assertEqual(PROBES._require_lexical_big(scopes), expected)

    def test_deep_pagination_rejects_duplicate_big(self) -> None:
        row = {"name": "@big", "value": "ARRAY(0x0)"}
        with self.assertRaisesRegex(MODULE.ScorecardError, "exactly one"):
            PROBES._require_lexical_big({"Locals": [row, dict(row)]})

    def test_unexpanded_big_accepts_the_honest_marker(self) -> None:
        # The exact binary renders the marker quoted; both forms are honest.
        row = {"name": "@big", "value": '"ARRAY(0x0)"'}
        self.assertEqual(PROBES._validate_unexpanded_lexical_big(row), '"ARRAY(0x0)"')
        self.assertEqual(
            PROBES._validate_unexpanded_lexical_big(
                {"name": "@big", "value": "ARRAY(0x0)"}
            ),
            "ARRAY(0x0)",
        )
        # A zero reference is the DAP encoding for "not expandable" and is fine.
        self.assertEqual(
            PROBES._validate_unexpanded_lexical_big(dict(row, variablesReference=0)),
            '"ARRAY(0x0)"',
        )

    def test_unexpanded_big_rejects_unproven_expansion_claims(self) -> None:
        row = {"name": "@big", "value": "ARRAY(0x0)"}
        with self.assertRaisesRegex(MODULE.ScorecardError, "expandable variablesReference"):
            PROBES._validate_unexpanded_lexical_big(
                dict(row, variablesReference=2_000_720_896)
            )
        with self.assertRaisesRegex(MODULE.ScorecardError, "fabricated indexedVariables"):
            PROBES._validate_unexpanded_lexical_big(dict(row, indexedVariables=500))
        with self.assertRaisesRegex(MODULE.ScorecardError, "fabricated namedVariables"):
            PROBES._validate_unexpanded_lexical_big(dict(row, namedVariables=1))

    def test_unexpanded_big_rejects_a_substituted_value(self) -> None:
        with self.assertRaisesRegex(MODULE.ScorecardError, "opaque ARRAY marker"):
            PROBES._validate_unexpanded_lexical_big(
                {"name": "@big", "value": "[1,2,3]"}
            )

    def test_launch_probes_keep_the_configured_trusted_root(self) -> None:
        # The caller's trusted root is the boundary under test: deriving it
        # per-probe from each script's own directory made every launch
        # self-validating. Probes are stubbed (no process spawn); what matters
        # is which root each launch probe receives.
        import shutil

        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir) / "root"
            root.mkdir()
            binary = Path(temp_dir) / "perl-dap"
            shutil.copy("/bin/true", binary)
            binary.chmod(0o755)
            fixtures = {}
            for name in ("hello", "loops", "eval", "args", "begin_end"):
                script = root / f"{name}.pl"
                script.write_text("print 1;\n", encoding="utf-8")
                fixtures[name] = script
            seen_roots: list = []
            real_launch = MODULE.probe_launch
            MODULE.probe_launch = (  # type: ignore[method-assign]
                lambda b, s, t, i, r: seen_roots.append(r) or 7
            )
            real_attach = MODULE.probe_attach
            MODULE.probe_attach = lambda *a, **k: 7  # type: ignore[method-assign]
            real_metrics = MODULE.probe_session_metrics
            MODULE.probe_session_metrics = (  # type: ignore[method-assign]
                lambda *a, **k: ({}, {}, {}, {})
            )
            try:
                scorecard = MODULE.build_scorecard(
                    binary, binary, fixtures, 1.0, root
                )
            finally:
                MODULE.probe_launch = real_launch  # type: ignore[method-assign]
                MODULE.probe_attach = real_attach  # type: ignore[method-assign]
                MODULE.probe_session_metrics = real_metrics  # type: ignore[method-assign]
            self.assertEqual(len(seen_roots), 5)
            for received in seen_roots:
                self.assertEqual(received, root)
            for detail in scorecard["launch"]["details"]:
                self.assertIsNone(detail["error"])

    def test_fixture_outside_the_trusted_root_is_a_caller_error(self) -> None:
        import shutil

        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir) / "root"
            root.mkdir()
            elsewhere = Path(temp_dir) / "elsewhere"
            elsewhere.mkdir()
            binary = Path(temp_dir) / "perl-dap"
            shutil.copy("/bin/true", binary)
            binary.chmod(0o755)
            fixtures = {}
            for name in ("hello", "loops", "eval", "args", "begin_end"):
                script = elsewhere / f"{name}.pl"
                script.write_text("print 1;\n", encoding="utf-8")
                fixtures[name] = script
            real_launch = MODULE.probe_launch
            MODULE.probe_launch = lambda *a, **k: self.fail(  # type: ignore[method-assign]
                "out-of-root fixture must never reach the probe"
            )
            real_attach = MODULE.probe_attach
            MODULE.probe_attach = lambda *a, **k: 7  # type: ignore[method-assign]
            real_metrics = MODULE.probe_session_metrics
            MODULE.probe_session_metrics = (  # type: ignore[method-assign]
                lambda *a, **k: ({}, {}, {}, {})
            )
            try:
                scorecard = MODULE.build_scorecard(
                    binary, binary, fixtures, 1.0, root
                )
            finally:
                MODULE.probe_launch = real_launch  # type: ignore[method-assign]
                MODULE.probe_attach = real_attach  # type: ignore[method-assign]
                MODULE.probe_session_metrics = real_metrics  # type: ignore[method-assign]
            for detail in scorecard["launch"]["details"]:
                self.assertIsNotNone(detail["error"])
                self.assertIn("trusted root", detail["error"])

    def test_trusted_root_reaches_the_server_unresolved(self) -> None:
        # The startup contract rejects symlink roots before canonicalizing;
        # resolving here would hide that seam and test a different root than
        # the caller named. Capture the spawned argv without starting perl-dap.
        captured: list = []
        real_popen = TRANSPORT.subprocess.Popen

        class _RecordingPopen:
            def __init__(self, argv, **kwargs):
                captured.append(argv)
                self.stdin = io.BytesIO()
                self.stdout = io.BytesIO()
                self.stderr = io.BytesIO()
                self.returncode = 0

            def poll(self):
                return 0

        TRANSPORT.subprocess.Popen = _RecordingPopen  # type: ignore[method-assign]
        try:
            with tempfile.TemporaryDirectory() as temp_dir:
                real = Path(temp_dir) / "real"
                real.mkdir()
                link = Path(temp_dir) / "link"
                try:
                    link.symlink_to(real, target_is_directory=True)
                except OSError:
                    self.skipTest("symlinks unavailable")
                    return
                TRANSPORT.DapProcess(
                    Path(temp_dir) / "perl-dap", 1.0, None, link
                ).close()
        finally:
            TRANSPORT.subprocess.Popen = real_popen  # type: ignore[method-assign]
        self.assertEqual(len(captured), 1)
        root_arg = captured[0][captured[0].index("--trusted-root") + 1]
        self.assertEqual(root_arg, str(link))
        self.assertNotEqual(root_arg, str(real.resolve()))


if __name__ == "__main__":
    unittest.main()
