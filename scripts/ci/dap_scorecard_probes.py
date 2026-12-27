"""Real stdio launch, attach, session, pagination, and memory probes."""

from __future__ import annotations

import queue
import socket
import tempfile
import threading
import time
from pathlib import Path
from typing import Any, Mapping

from dap_scorecard_model import DEFAULT_TIMEOUT_SECONDS, ScorecardError, metric_failure
from dap_scorecard_transport import DapProcess, InvocationCounter, frame_message

# The stop the fake TCP debugger publishes.
ATTACH_STOP = {"reason": "breakpoint", "threadId": 7, "allThreadsStopped": True}
SESSION_BREAKPOINT_LINE = 6
SESSION_METRICS = ("variables", "evaluate", "deep_pagination", "memory")


class SessionProbeError(ScorecardError):
    """A session that did not complete, with what it had observed by then."""

    def __init__(
        self,
        phase: str,
        cause: BaseException,
        observed: Mapping[str, Mapping[str, str]],
    ) -> None:
        super().__init__(f"exact-binary stdio session failed during {phase}: {cause}")
        self.phase = phase
        self.observed = {name: dict(metric) for name, metric in observed.items()}

    def metric_failures(self) -> tuple[dict[str, str], ...]:
        """Fail every session metric without discarding its own observation."""
        return tuple(
            metric_failure(f"{self}; {name} {self._observation(name)}")
            for name in SESSION_METRICS
        )

    def _observation(self, name: str) -> str:
        metric = self.observed.get(name)
        if metric is None:
            return "was not observed"
        return f"had observed {metric['status']}: {metric['detail']}"


def _launch_arguments(script: Path, *, stop_on_entry: bool) -> dict[str, Any]:
    return {
        "program": str(script.resolve()),
        "args": [],
        "stopOnEntry": stop_on_entry,
        "env": {
            "PERL_PERTURB_KEYS": "0",
            "PERL_HASH_SEED": "0",
            "LC_ALL": "C",
            "TZ": "UTC",
        },
    }


def probe_launch(
    binary: Path,
    script: Path,
    timeout_seconds: float,
    invocations: InvocationCounter,
    trusted_root: Path | None = None,
) -> int:
    with DapProcess(binary, timeout_seconds, invocations, trusted_root) as dap:
        dap.initialize()
        started = time.monotonic()
        dap.request("launch", _launch_arguments(script, stop_on_entry=True))
        dap.wait_event("stopped")
        elapsed_ms = int((time.monotonic() - started) * 1000)
        dap.disconnect()
        return elapsed_ms


def _serve_attach(listener: socket.socket, errors: queue.Queue[BaseException]) -> None:
    try:
        listener.settimeout(DEFAULT_TIMEOUT_SECONDS)
        connection, _address = listener.accept()
        with connection:
            connection.sendall(
                frame_message(
                    {
                        "type": "event",
                        "seq": 1,
                        "event": "stopped",
                        "body": ATTACH_STOP,
                    }
                )
            )
            connection.settimeout(1.0)
            while True:
                try:
                    if not connection.recv(4096):
                        break
                except socket.timeout:
                    continue
    except BaseException as exc:
        errors.put(exc)
    finally:
        listener.close()


def probe_attach(
    binary: Path,
    timeout_seconds: float,
    invocations: InvocationCounter,
    trusted_root: Path | None = None,
) -> int:
    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    listener.bind(("127.0.0.1", 0))
    listener.listen(1)
    port = int(listener.getsockname()[1])
    errors: queue.Queue[BaseException] = queue.Queue()
    server = threading.Thread(target=_serve_attach, args=(listener, errors), daemon=True)
    server.start()

    with DapProcess(binary, timeout_seconds, invocations, trusted_root) as dap:
        dap.initialize()
        started = time.monotonic()
        dap.request("attach", {"host": "127.0.0.1", "port": port, "timeout": 2000})
        stopped = dap.wait_event("stopped")
        elapsed_ms = int((time.monotonic() - started) * 1000)
        threads = _require_object(dap.request("threads"), "threads body").get("threads")
        _require_attach_stop(stopped, _require_array(threads, "threads.threads"))
        dap.disconnect()

    server.join(timeout=timeout_seconds)
    if server.is_alive():
        raise ScorecardError("fake TCP debugger did not stop after adapter disconnect")
    if not errors.empty():
        error = errors.get_nowait()
        raise ScorecardError(f"fake TCP debugger failed: {error}") from error
    return elapsed_ms


def _require_object(value: Any, context: str) -> Mapping[str, Any]:
    if not isinstance(value, dict):
        raise ScorecardError(f"{context} must be an object")
    return value


def _require_array(value: Any, context: str) -> list[Any]:
    if not isinstance(value, list):
        raise ScorecardError(f"{context} must be an array")
    return value


def _positive_int(value: Any) -> int | None:
    if isinstance(value, int) and not isinstance(value, bool) and value > 0:
        return value
    return None


def _require_attach_stop(body: Mapping[str, Any], threads: list[Any]) -> None:
    """Require the peer's stop, on the one thread the adapter advertises.

    The adapter replaces the peer's thread id with its own on every
    thread-scoped message (#8294), so the ids to compare are its own two.
    """
    if body.get("reason") != ATTACH_STOP["reason"]:
        raise ScorecardError(
            f"attach delivered stop reason {body.get('reason')!r}, "
            f"but the debugger sent {ATTACH_STOP['reason']!r}"
        )
    advertised = [_require_object(thread, "thread").get("id") for thread in threads]
    if len(advertised) != 1 or body.get("threadId") != advertised[0]:
        raise ScorecardError(
            f"attach stopped thread {body.get('threadId')!r}, "
            f"but the adapter advertises threads {advertised!r}"
        )


def _require_breakpoint_stop(body: Mapping[str, Any]) -> None:
    if body.get("reason") != "breakpoint":
        raise ScorecardError(
            f"expected a stop with reason 'breakpoint', got {body.get('reason')!r}"
        )


def _require_fixture_frame(frame: Mapping[str, Any], script: Path) -> None:
    """Require the top frame to be the requested breakpoint in the fixture."""
    line = frame.get("line")
    if isinstance(line, bool) or line != SESSION_BREAKPOINT_LINE:
        raise ScorecardError(
            f"expected the top frame at line {SESSION_BREAKPOINT_LINE}, got {line!r}"
        )
    source = frame.get("source")
    path = source.get("path") if isinstance(source, dict) else None
    if not isinstance(path, str) or Path(path).resolve() != script.resolve():
        raise ScorecardError(f"expected the top frame in {script}, got source path {path!r}")


def _opaque_hash_error(rows: list[Mapping[str, Any]]) -> str | None:
    """Reject any `%meta` row whose value the adapter could not have observed."""
    for row in rows:
        if not _fixture_name_matches(str(row.get("name", "")), "%", "meta"):
            continue
        value = row.get("value")
        if not isinstance(value, str) or not value.strip('"').startswith("HASH("):
            return f"stdio %meta must render as an opaque HASH marker, got {value!r}"
    return None


def _fixture_name_matches(name: str, sigil: str, bare_name: str) -> bool:
    return name == f"{sigil}{bare_name}" or name.endswith(f"::{bare_name}")


def _query_scope_variables(
    dap: DapProcess,
    scopes: list[Any],
) -> tuple[dict[str, list[Mapping[str, Any]]], dict[str, str]]:
    scope_variables: dict[str, list[Mapping[str, Any]]] = {}
    scope_errors: dict[str, str] = {}
    for raw_scope in scopes:
        scope = _require_object(raw_scope, "scope")
        name = str(scope.get("name", ""))
        if name not in {"Package", "Globals", "Locals"}:
            continue
        variables_ref = _positive_int(scope.get("variablesReference"))
        if variables_ref is None:
            scope_errors[name] = "missing positive variablesReference"
            continue
        try:
            body = _require_object(
                dap.request("variables", {"variablesReference": variables_ref}),
                f"{name} variables body",
            )
            rows = _require_array(body.get("variables"), f"{name} variables")
            scope_variables[name] = [
                _require_object(row, f"{name} variable") for row in rows
            ]
        except ScorecardError as exc:
            scope_errors[name] = str(exc)
    return scope_variables, scope_errors


def _variable_samples(scope_variables: Mapping[str, list[Mapping[str, Any]]]) -> str:
    samples: list[str] = []
    for scope_name, rows in scope_variables.items():
        names = [str(row.get("name", "")) for row in rows[:8]]
        samples.append(f"{scope_name}={names!r}")
    return "; ".join(samples) or "<no scope rows>"


def _require_lexical_big(
    scope_variables: Mapping[str, list[Mapping[str, Any]]],
) -> Mapping[str, Any]:
    locals_rows = scope_variables.get("Locals", [])
    matches = [row for row in locals_rows if str(row.get("name", "")) == "@big"]
    if len(matches) != 1:
        names = [str(row.get("name", "")) for row in locals_rows]
        raise ScorecardError(
            f"expected exactly one Locals @big row, got {len(matches)}; "
            f"locals={names!r}"
        )
    return matches[0]


def _validate_unexpanded_lexical_big(row: Mapping[str, Any]) -> str:
    """Assert the adapter stays honest about not having observed `@big`.

    The lexical `B` query deliberately does not enumerate live aggregates, so the
    only truthful rendering is an opaque, non-expandable marker. Two things must
    therefore be absent: a fabricated element total, and a reference that would
    invite the client to page contents the adapter never read. Bounded lexical
    snapshots are owned by #7358; this cell fails the moment either appears.
    """
    value = str(row.get("value", ""))
    variables_ref = row.get("variablesReference")
    indexed = row.get("indexedVariables")
    named = row.get("namedVariables")

    if _positive_int(variables_ref) is not None:
        raise ScorecardError(
            "Locals @big advertised an expandable variablesReference "
            f"({variables_ref!r}) without a proven bounded snapshot (#7358)"
        )
    for label, count in (("indexedVariables", indexed), ("namedVariables", named)):
        if count is not None:
            raise ScorecardError(
                f"Locals @big fabricated {label}={count!r}; the lexical query "
                "never observed the aggregate contents (#7358)"
            )
    # The scalar renderer quotes string values, so the observed marker is
    # `"ARRAY(0x0)"` rather than a bare `ARRAY(0x0)`.
    if not value.strip('"').startswith("ARRAY("):
        raise ScorecardError(
            f"Locals @big must render as an opaque ARRAY marker, got value={value!r}"
        )
    return value


class _SessionProgress:
    """The phase a session reached and the metrics it has decided so far."""

    def __init__(self) -> None:
        self.phase = "setup"
        self.observed: dict[str, dict[str, str]] = {}


def probe_session_metrics(
    binary: Path,
    timeout_seconds: float,
    invocations: InvocationCounter,
    trusted_root: Path | None = None,
) -> tuple[dict[str, str], dict[str, str], dict[str, str], dict[str, str]]:
    progress = _SessionProgress()
    try:
        _run_session(binary, timeout_seconds, invocations, progress)
    except ScorecardError as exc:
        raise SessionProbeError(progress.phase, exc, progress.observed) from exc
    observed = progress.observed
    return (
        observed["variables"],
        observed["evaluate"],
        observed["deep_pagination"],
        observed["memory"],
    )


def _run_session(
    binary: Path,
    timeout_seconds: float,
    invocations: InvocationCounter,
    progress: _SessionProgress,
) -> None:
    script_text = """use strict;
use warnings;
my $x = 41;
my @big = (1..500);
my %meta = (name => \"dap-scorecard\");
my $marker = $x + 1;
print \"marker=$marker\\n\";
"""
    with tempfile.TemporaryDirectory(prefix="dap-scorecard-") as temp_dir:
        script = Path(temp_dir) / "scorecard_session.pl"
        script.write_text(script_text, encoding="utf-8")
        with DapProcess(binary, timeout_seconds, invocations, script.parent) as dap:
            dap.initialize()
            dap.request("launch", _launch_arguments(script, stop_on_entry=False))
            breakpoints = dap.request(
                "setBreakpoints",
                {"source": {"path": str(script)}, "breakpoints": [{"line": SESSION_BREAKPOINT_LINE}]},
            )
            rows = _require_array(
                _require_object(breakpoints, "setBreakpoints body").get("breakpoints"),
                "setBreakpoints.breakpoints",
            )
            if len(rows) != 1 or not _require_object(rows[0], "breakpoint").get("verified"):
                raise ScorecardError(f"scorecard breakpoint was not verified: {rows!r}")
            progress.phase = "running to the breakpoint"
            dap.request("configurationDone")
            stopped = _require_object(dap.wait_event("stopped"), "stopped body")
            _require_breakpoint_stop(stopped)
            thread_id = stopped.get("threadId")
            if isinstance(thread_id, bool) or not isinstance(thread_id, int):
                raise ScorecardError("stopped event omitted an integer threadId")

            progress.phase = "stack and scopes"
            stack = _require_object(
                dap.request("stackTrace", {"threadId": thread_id, "startFrame": 0, "levels": 1}),
                "stackTrace body",
            )
            frames = _require_array(stack.get("stackFrames"), "stackTrace.stackFrames")
            if not frames:
                raise ScorecardError("stackTrace returned no frames")
            top_frame = _require_object(frames[0], "top stack frame")
            _require_fixture_frame(top_frame, script)
            frame_id = top_frame.get("id")
            if isinstance(frame_id, bool) or not isinstance(frame_id, int):
                raise ScorecardError("top stack frame omitted an integer id")

            scopes = _require_array(
                _require_object(dap.request("scopes", {"frameId": frame_id}), "scopes body").get(
                    "scopes"
                ),
                "scopes.scopes",
            )
            progress.phase = "variables"
            scope_variables, scope_errors = _query_scope_variables(dap, scopes)
            locals_scope_count = sum(scope.get("name") == "Locals" for scope in scopes)
            lexical_x = [
                row for row in scope_variables.get("Locals", []) if row.get("name") == "$x"
            ]
            all_variables = [row for rows in scope_variables.values() for row in rows]
            names = [str(row.get("name", "")) for row in all_variables]
            expected = {
                "@big": any(_fixture_name_matches(name, "@", "big") for name in names),
                "%meta": any(_fixture_name_matches(name, "%", "meta") for name in names),
            }
            missing = [name for name, present in expected.items() if not present]
            if locals_scope_count != 1:
                variables_metric = metric_failure(
                    f"stdio variables expected exactly one Locals scope, got {locals_scope_count}"
                )
            elif len(lexical_x) != 1:
                variables_metric = metric_failure(
                    f"stdio variables expected exactly one Locals $x row, got {len(lexical_x)}; "
                    f"samples={_variable_samples(scope_variables)}; scope_errors={scope_errors!r}"
                )
            elif lexical_x[0].get("value") != "41":
                variables_metric = metric_failure(
                    "stdio Locals $x value must be string '41', "
                    f"got {lexical_x[0].get('value')!r}"
                )
            elif missing:
                variables_metric = metric_failure(
                    "stdio variable scopes did not expose fixture package variables "
                    f"{missing!r}; samples={_variable_samples(scope_variables)}; "
                    f"scope_errors={scope_errors!r}"
                )
            elif (hash_error := _opaque_hash_error(all_variables)) is not None:
                variables_metric = metric_failure(hash_error)
            elif any(not name for name in names):
                variables_metric = metric_failure(
                    "stdio variable scopes contained unnamed rows; "
                    f"samples={_variable_samples(scope_variables)}"
                )
            else:
                variables_metric = {
                    "status": "PASS",
                    "detail": (
                        "stdio Locals $x has value '41'; Package/Globals/Locals scopes "
                        "exposed @big and %meta "
                        f"across {len(all_variables)} named variables"
                    ),
                }
            progress.observed["variables"] = variables_metric

            deep_setup_error: str | None = None
            value_before = ""
            try:
                value_before = _validate_unexpanded_lexical_big(
                    _require_lexical_big(scope_variables)
                )
            except ScorecardError as exc:
                deep_setup_error = str(exc)

            progress.phase = "evaluate"
            try:
                evaluate = _require_object(
                    dap.request(
                        "evaluate",
                        {
                            "expression": "$x + 1",
                            "frameId": frame_id,
                            "context": "watch",
                            "allowSideEffects": False,
                        },
                    ),
                    "evaluate body",
                )
                result = evaluate.get("result")
                if result != "42":
                    raise ScorecardError(
                        f"stdio evaluate($x + 1) must return string '42', got {result!r}"
                    )
                evaluate_metric = {
                    "status": "PASS",
                    "detail": "stdio evaluate($x + 1) returns 42",
                }
            except ScorecardError as exc:
                evaluate_metric = metric_failure(str(exc))
            progress.observed["evaluate"] = evaluate_metric

            progress.phase = "deep pagination"
            if deep_setup_error is not None:
                deep_metric = metric_failure(deep_setup_error)
            else:
                try:
                    after_scopes, _after_errors = _query_scope_variables(dap, scopes)
                    value_after = _validate_unexpanded_lexical_big(
                        _require_lexical_big(after_scopes)
                    )
                    if value_after != value_before:
                        raise ScorecardError(
                            "Locals @big rendering drifted across evaluate: "
                            f"{value_before!r} then {value_after!r}"
                        )
                    deep_metric = {
                        "status": "NOT_PROVEN",
                        "detail": (
                            "stdio Locals @big stays a non-expandable marker "
                            f"({value_after}) with no variablesReference and no "
                            "element counts before and after evaluate; bounded "
                            "lexical collection snapshots and their deep-pagination "
                            "proof are owned by issue 7358"
                        ),
                    }
                except ScorecardError as exc:
                    deep_metric = metric_failure(str(exc))
            progress.observed["deep_pagination"] = deep_metric

            progress.phase = "memory"
            try:
                memory_metric = {
                    "status": "MEASURED",
                    "detail": f"exact perl-dap stdio process VmRSS={dap.rss_kb()} KiB",
                }
            except ScorecardError as exc:
                memory_metric = metric_failure(str(exc))
            progress.observed["memory"] = memory_metric

            # A probe is not successful until the disconnect response, terminated
            # event, stdin closure, and clean adapter exit are all observed.
            progress.phase = "teardown"
            dap.disconnect()
