#!/usr/bin/env python3
"""Validate checked-in CI policy roles against repository workflow emitters."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import stat
import subprocess
import sys
import tomllib
from pathlib import Path, PurePosixPath
from typing import Any, Iterable, NamedTuple, Optional


SUPPORTED_POLICY_VERSION = 2
SUPPORTED_POLICY_SOURCE = "github-enforcement-union"
CONTRACT_SCHEMA_VERSION = 2
ROLES = {"required", "advisory", "informational", "local"}
APPLICABILITY = {
    "always-or-scoped-noop",
    "conditional",
    "planned",
    "not-applicable",
}
PRODUCERS = {"repository-job", "external"}
REQUIRED_ENFORCEMENT = {
    "github-branch-protection",
    "github-ruleset",
    "github-branch-protection+ruleset",
}
CLASSIC_ENFORCEMENT = {
    "github-branch-protection",
    "github-branch-protection+ruleset",
}
RULESET_ENFORCEMENT = {
    "github-ruleset",
    "github-branch-protection+ruleset",
}
NON_REQUIRED_ENFORCEMENT = {"neither", "local", "not-proven"}
WORKFLOW_RESULTS = {"propagate", "continue"}
CHECK_ENTRY_FIELDS = frozenset(
    {
        "name",
        "producer",
        "workflow",
        "job",
        "workflow_result",
        "events",
        "required",
        "policy_role",
        "applicability",
        "enforcement",
        "classic_app_id",
        "ruleset_integration_id",
        "reason",
        "reporter_binding",
    }
)
EVENT_NAME = re.compile(r"^[A-Za-z0-9_.-]+$")
JOB_HEADER = re.compile(r"^  ([A-Za-z0-9_.-]+):\s*(?:#.*)?$")


# This preview caller has two literal display names. Its ineligible branches
# must never publish a skipped check under the name used for admission.
READY_WORKFLOW = ".github/workflows/queue-admission-request.yml"
READY_JOB = "ready-result"
READY_EVENT = "pull_request"
READY_RESULT = "Perl LSP CI Result"
READY_INACTIVE = "Queue admission (inactive)"
READY_GUARD = ("github.event_name == 'pull_request' && github.repository == 'EffortlessMetrics/perl-lsp-swarm' && "
               "github.repository_id == '1244101844' && github.event.action == 'labeled' && "
               "github.event.label.name == 'queue-admission' && github.event.pull_request.draft == false && "
               "github.run_attempt == 1 && "
               "github.event.pull_request.base.repo.id == 1244101844 && "
               "github.event.pull_request.head.repo.id == 1244101844 && "
               "github.event.pull_request.base.ref == 'main' && github.sha == github.event.pull_request.merge_commit_sha && "
               "github.sha != github.event.pull_request.base.sha && "
               "github.event.pull_request.head.sha != github.event.pull_request.base.sha && "
               "github.event.pull_request.head.sha != '' && "
               "github.event.pull_request.head.sha != github.sha")
READY_NAME_EXPRESSION = "${{ " + READY_GUARD + " && '" + READY_RESULT + "' || '" + READY_INACTIVE + "' }}"


# Temporary installation sources. The three reviewed generations allocate the
# real PR jobs only on the fixed same-repo installer over c0f15244. A changed
# checkout, executable step, selector, name, or trigger requires a new review.
# Never infer protected check names by evaluating arbitrary workflow text.
BOOTSTRAP_SOURCES = {
    ".github/workflows/ci.yml": "1b6fb33a4662482550b6f803bea22adfb327a2da71ea1be853716b08767e9791",
    ".github/workflows/em-ci-routed-rust.yml": "4609bf802efc9b348d7f97b48b17e1bd27ae5bc182a9ee8f5a0cdbf25ee23c4f",
    ".github/workflows/ripr.yml": "f5b53b96d3cdbb84433e0363e467ae5a17a7ff2627e71240e8a5f187cb194b41",
}
BOOTSTRAP_NAMES = {
    (".github/workflows/ci.yml", "check-all-targets"): ("Compile All Targets (bit-rot guard)", "Compile targets (bootstrap inactive)"),
    (".github/workflows/ci.yml", "conflict-markers"): ("Conflict marker check", "Conflict scan (bootstrap inactive)"),
    (".github/workflows/em-ci-routed-rust.yml", "rust-small-result"): ("Perl LSP Rust Small Result", "Rust Small (bootstrap inactive)"),
    (".github/workflows/ripr.yml", "ripr"): ("ripr+ New Gap Gate", "RIPR (bootstrap inactive)"),
}
def _bootstrap_events(workflow_path: str) -> set[str]:
    # Its existing scheduled cache maintenance may also emit the RIPR name.
    # This is registration only. A schedule is never a PR or group verdict.
    events = {"pull_request", "workflow_dispatch"}
    if workflow_path == ".github/workflows/ripr.yml":
        events.add("schedule")
    return events


class Finding(NamedTuple):
    code: str
    subject: str
    message: str


class Job(NamedTuple):
    job_id: str
    name: str | None
    name_static: bool
    continue_on_error: bool | None
    continue_static: bool
    condition: str | None
    condition_class: str
    reusable_workflow: str | None = None
    source_shape_supported: bool = True
    name_expression: str | None = None
    direct_ready_guard: bool = False


class Workflow(NamedTuple):
    path: str
    sha256: str
    events: frozenset[str]
    path_filtered_events: frozenset[str]
    jobs: dict[str, Job]
    source_shape_supported: bool = True
    dispatch_lines: tuple[int, ...] = ()


def _indent(line: str) -> int:
    return len(line) - len(line.lstrip(" "))


def _strip_inline_comment(value: str) -> str:
    quote: Optional[str] = None
    escaped = False
    for index, character in enumerate(value):
        if escaped:
            escaped = False
            continue
        if character == "\\" and quote == '"':
            escaped = True
            continue
        if quote:
            if character == quote:
                quote = None
            continue
        if character in {'"', "'"}:
            quote = character
            continue
        if character == "#" and (index == 0 or value[index - 1].isspace()):
            return value[:index].rstrip()
    return value.rstrip()


def _unquote(value: str) -> str:
    value = _strip_inline_comment(value).strip()
    if len(value) >= 2 and value[0] == value[-1] and value[0] in {'"', "'"}:
        return value[1:-1]
    return value


def _git(root: Path, *args: str) -> str:
    completed = subprocess.run(
        ["git", "-C", str(root), *args],
        check=True,
        capture_output=True,
    )
    # Preserve exact filename bytes in NUL-delimited output (no newline folding).
    return os.fsdecode(completed.stdout).strip()


def _repository_state(root: Path) -> tuple[str, bool]:
    sha = _git(root, "rev-parse", "HEAD")
    dirty = bool(_git(root, "status", "--porcelain", "--untracked-files=no"))
    return sha, dirty


def _relative_repo_path(root: Path, path: Path) -> str:
    root = root.resolve(strict=True)
    resolved = path.resolve(strict=True)
    try:
        return resolved.relative_to(root).as_posix()
    except ValueError as error:
        raise ValueError(f"path escapes repository root: {path}") from error


def _regular_repo_path(root: Path, raw: str, *, subject: str) -> tuple[Path, str]:
    if not isinstance(raw, str) or not raw:
        raise ValueError(f"{subject} path must be a non-empty repository-relative string")
    if "\\" in raw:
        raise ValueError(f"{subject} path must use repository POSIX separators: {raw!r}")
    pure = PurePosixPath(raw)
    if pure.is_absolute() or any(part in {"", ".", ".."} for part in pure.parts):
        raise ValueError(f"{subject} path is not a safe repository-relative path: {raw!r}")

    root_resolved = root.resolve(strict=True)
    candidate = root_resolved.joinpath(*pure.parts)
    cursor = root_resolved
    for part in pure.parts:
        cursor = cursor / part
        if cursor.is_symlink():
            raise ValueError(f"{subject} path traverses a symlink: {raw!r}")
    try:
        resolved = candidate.resolve(strict=True)
        resolved.relative_to(root_resolved)
    except (FileNotFoundError, ValueError) as error:
        raise ValueError(f"{subject} path is missing or outside the repository: {raw!r}") from error
    if not stat.S_ISREG(resolved.stat().st_mode):
        raise ValueError(f"{subject} path is not a regular file: {raw!r}")
    return resolved, pure.as_posix()


def _safe_repo_path(root: Path, raw: str, *, subject: str) -> tuple[Path, str]:
    resolved, relative = _regular_repo_path(root, raw, subject=subject)
    try:
        _git(root, "ls-files", "--error-unmatch", "--", relative)
    except subprocess.CalledProcessError as error:
        raise ValueError(f"{subject} path is not tracked by git: {raw!r}") from error
    return resolved, relative


def _sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def _collect_block_value(lines: list[str], index: int, end: int, field_indent: int) -> tuple[str, int]:
    raw = _strip_inline_comment(lines[index].split(":", 1)[1]).strip()
    if raw not in {"|", "|-", "|+", ">", ">-", ">+"}:
        return raw, index + 1
    parts: list[str] = []
    cursor = index + 1
    while cursor < end:
        line = lines[cursor]
        if line.strip() and _indent(line) <= field_indent:
            break
        if line.strip():
            parts.append(line.strip())
        cursor += 1
    return " ".join(parts), cursor


def _split_top_level(expression: str, operator: str) -> list[str]:
    """Split on `operator` only outside parentheses and quoted strings."""
    parts: list[str] = []
    depth = 0
    quote: Optional[str] = None
    start = 0
    index = 0
    while index < len(expression):
        character = expression[index]
        if quote:
            if character == quote:
                quote = None
            index += 1
            continue
        if character in {'"', "'"}:
            quote = character
            index += 1
            continue
        if character == "(":
            depth += 1
        elif character == ")":
            depth = max(0, depth - 1)
        elif depth == 0 and expression.startswith(operator, index):
            parts.append(expression[start:index])
            index += len(operator)
            start = index
            continue
        index += 1
    parts.append(expression[start:])
    return parts


def _constant_truth(expression: str) -> bool | None:
    """Fold an expression to a constant when its literals alone decide it.

    Returns True/False when reachability is statically decided, or None when
    the expression depends on context this bounded parser does not evaluate.
    A `false` inside a quoted string is a string, not a boolean literal.
    """
    expression = expression.strip()
    while expression.startswith("(") and expression.endswith(")"):
        inner = expression[1:-1]
        if inner.count("(") == inner.count(")"):
            expression = inner.strip()
        else:
            break
    if expression in {"true", "always()"}:
        return True
    if expression == "false":
        return False

    disjuncts = _split_top_level(expression, "||")
    if len(disjuncts) > 1:
        values = [_constant_truth(part) for part in disjuncts]
        if any(value is True for value in values):
            return True
        if all(value is False for value in values):
            return False
        return None

    conjuncts = _split_top_level(expression, "&&")
    if len(conjuncts) > 1:
        values = [_constant_truth(part) for part in conjuncts]
        if any(value is False for value in values):
            return False
        if all(value is True for value in values):
            return True
        return None

    return None


def _condition_class(condition: str | None) -> str:
    if condition is None:
        return "always"
    normalized = condition.strip()
    if normalized.startswith("${{") and normalized.endswith("}}"):
        normalized = normalized[3:-2].strip()
    compact = re.sub(r"\s+", "", normalized).lower()
    if not compact:
        return "unknown"
    constant = _constant_truth(compact)
    if constant is True:
        return "always"
    if constant is False:
        return "never"
    return "conditional"


def _read_job(lines: list[str], start: int, end: int, job_id: str) -> Job:
    # GitHub uses the job ID as the check name when a direct `name:` field is absent.
    name: str | None = job_id
    name_static = True
    name_expression = None
    continue_on_error: bool | None = False
    continue_static = True
    condition: str | None = None
    reusable_workflow: str | None = None
    first_child = next((line for line in lines[start + 1:end]
                        if line.strip() and not line.lstrip().startswith("#")), "")
    source_shape_supported = _indent(first_child) == 4 and ":" in first_child

    seen_fields: set[str] = set()
    index = start + 1
    while index < end:
        line = lines[index]
        if _indent(line) != 4:
            index += 1
            continue
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            index += 1
            continue
        key = _unquote(stripped.split(":", 1)[0].strip()) if ":" in stripped else ""
        if (not EVENT_NAME.fullmatch(key) and key != "<<") or key in seen_fields:
            source_shape_supported = False
        seen_fields.add(key)
        if key in {"uses", "<<"}:
            raw, index = _collect_block_value(lines, index, end, 4)
            reusable_workflow = _unquote(raw)
            continue
        if key == "name":
            raw, index = _collect_block_value(lines, index, end, 4)
            name_static = bool(raw) and "${{" not in raw
            name = _unquote(raw) if name_static else None
            name_expression = None if name_static else _unquote(raw)
            continue
        if key == "continue-on-error":
            raw, index = _collect_block_value(lines, index, end, 4)
            value = _strip_inline_comment(raw).strip().lower()
            if value == "true":
                continue_on_error = True
            elif value == "false":
                continue_on_error = False
            else:
                continue_on_error = None
                continue_static = False
            continue
        if key == "if":
            raw, index = _collect_block_value(lines, index, end, 4)
            condition = _strip_inline_comment(raw).strip() or ""
            continue
        index += 1

    return Job(
        job_id=job_id,
        name=name,
        name_static=name_static,
        continue_on_error=continue_on_error,
        continue_static=continue_static,
        condition=condition,
        condition_class=_condition_class(condition),
        reusable_workflow=reusable_workflow,
        source_shape_supported=source_shape_supported,
        name_expression=name_expression,
        direct_ready_guard=(condition == READY_GUARD and source_shape_supported and
                            not seen_fields.intersection({"needs", "strategy", "uses", "<<", "environment"})),
    )


def _parse_events(lines: list[str]) -> tuple[frozenset[str], frozenset[str]]:
    on_index = next(
        (
            index
            for index, line in enumerate(lines)
            if _indent(line) == 0 and line.startswith("on:")
        ),
        None,
    )
    if on_index is None:
        return frozenset(), frozenset()

    inline = _strip_inline_comment(lines[on_index].split(":", 1)[1]).strip()
    if inline:
        if inline.startswith("[") and inline.endswith("]"):
            events = {
                item.strip().strip("'\"")
                for item in inline[1:-1].split(",")
                if item.strip()
            }
        else:
            events = {_unquote(inline)}
        return frozenset(events), frozenset()

    end = next(
        (
            index
            for index in range(on_index + 1, len(lines))
            if lines[index].strip() and not lines[index].lstrip().startswith("#") and _indent(lines[index]) == 0
        ),
        len(lines),
    )
    events: set[str] = set()
    filtered: set[str] = set()
    current_event: str | None = None
    for line in lines[on_index + 1 : end]:
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        indent = _indent(line)
        stripped = line.strip()
        if indent == 2 and ":" in stripped:
            key = stripped.split(":", 1)[0].strip().strip("'\"")
            if EVENT_NAME.fullmatch(key):
                current_event = key
                events.add(key)
            else:
                current_event = None
                events.add("<unsupported>")
        elif indent == 2:
            events.add("<unsupported>")
        elif indent >= 4 and current_event and stripped.split(":", 1)[0] in {
            "paths",
            "paths-ignore",
        }:
            filtered.add(current_event)
    return frozenset(events), frozenset(filtered)


def read_workflow(root: Path, raw_path: str) -> Workflow:
    return _parse_workflow(*_safe_repo_path(root, raw_path, subject="workflow"))


def _parse_workflow(path: Path, relative: str) -> Workflow:
    lines = path.read_text(encoding="utf-8").splitlines()
    events, path_filtered_events = _parse_events(lines)
    jobs_index = next(
        (
            index
            for index, line in enumerate(lines)
            if _indent(line) == 0 and line == "jobs:"
        ),
        None,
    )
    jobs: dict[str, Job] = {}
    dispatch_source = "\n".join("" if line.lstrip().startswith("#") else line for line in lines)
    dispatch_lines = tuple(sorted({dispatch_source.count("\n", 0, match.start()) + 1
                                  for match in re.finditer(
                                      r"\bworkflow(?:\s|\\\r?\n)+run\b|\bcreateWorkflowDispatch\b|"
                                      r"\bcreateDispatchEvent\b|/dispatches\b", dispatch_source)}))
    # This existing parser deliberately supports a narrow block syntax. The
    # opt-in diagnostic must not certify edges hidden in unsupported shapes.
    source_shape_supported = jobs_index is not None and sum(
        1 for line in lines if line.startswith("on:")
    ) == 1 and sum(1 for line in lines if line.startswith("jobs:")) == 1
    if jobs_index is not None:
        starts: list[tuple[int, str]] = []
        for index in range(jobs_index + 1, len(lines)):
            match = JOB_HEADER.match(lines[index])
            if match:
                starts.append((index, match.group(1)))
            elif lines[index].strip() and not lines[index].lstrip().startswith("#"):
                if _indent(lines[index]) == 0:
                    break
                if _indent(lines[index]) <= 2:
                    source_shape_supported = False
        for position, (start, job_id) in enumerate(starts):
            end = starts[position + 1][0] if position + 1 < len(starts) else len(lines)
            if job_id in jobs:
                source_shape_supported = False
            else:
                jobs[job_id] = _read_job(lines, start, end, job_id)
    return Workflow(
        path=relative,
        sha256=_sha256(path),
        events=events,
        path_filtered_events=path_filtered_events,
        jobs=jobs,
        source_shape_supported=source_shape_supported,
        # Evidence hints, not a shell/JavaScript interpreter. An indication is
        # unresolved even behind an if/false guard; arbitrary helpers remain
        # outside the proof ceiling of this static diagnostic.
        dispatch_lines=dispatch_lines,
    )


def read_workflow_catalog(root: Path, *, revision: str = "HEAD") -> dict[str, Workflow]:
    workflow_dir = root / ".github" / "workflows"
    if not workflow_dir.is_dir():
        raise ValueError("repository has no .github/workflows directory")
    # A clean sparse checkout can omit committed workflow files. Inventory HEAD
    # once instead of asking Git about each of the visible files in isolation.
    prefix = ".github/workflows/"
    names = _git(root, "ls-tree", "-rz", "--name-only", revision, "--", prefix)
    tracked = {
        path for path in names.split("\0")
        if path.startswith(prefix)
        and "/" not in path[len(prefix):]
        and path.endswith((".yml", ".yaml"))
    }
    present = {
        path.relative_to(root).as_posix()
        for path in workflow_dir.iterdir() if path.name.endswith((".yml", ".yaml"))
    }
    if missing := tracked - present:
        raise ValueError(f"workflow catalog missing tracked files: {sorted(missing)!r}")
    if extra := present - tracked:
        raise ValueError(f"workflow paths not tracked by git at HEAD: {sorted(extra)!r}")
    return {
        relative: _parse_workflow(*_regular_repo_path(root, relative, subject="workflow"))
        for relative in sorted(tracked)
    }


def _ready_publisher(workflow: Workflow, job: Job) -> bool:
    return (workflow.path == READY_WORKFLOW and job.job_id == READY_JOB
            and workflow.events == {READY_EVENT} and not workflow.path_filtered_events
            and workflow.source_shape_supported and job.direct_ready_guard
            and not job.continue_on_error and job.continue_static
            and job.name_expression == READY_NAME_EXPRESSION)


def _bootstrap_publisher(workflow: Workflow, job: Job) -> bool:
    names = BOOTSTRAP_NAMES.get((workflow.path, job.job_id))
    if not names or not job.name_expression:
        return False
    canonical, inactive = names
    suffix = f"&& '{canonical}' || '{inactive}' " + "}}"
    return bool(job.name_expression.endswith(suffix) and workflow.sha256 == BOOTSTRAP_SOURCES[workflow.path]
                and workflow.source_shape_supported and job.source_shape_supported
                and not job.continue_on_error and job.continue_static
                and job.condition_class == "conditional" and not workflow.path_filtered_events)


def required_job_name(workflow: Workflow, job: Job) -> str | None:
    # Both the check name and its execution guard are covered by this pin.
    if workflow.path == ".github/workflows/transition-pr-title.yml" and job.job_id == "transition-title":
        if workflow.sha256 == "71772516b1db14520a7388a244fed0a5a5a2605c621d289e33409e204d980079":
            return "validate-title"
        return None
    return job.name if job.name_static else None


def build_producer_index(
    workflows: dict[str, Workflow],
) -> dict[str, dict[str, list[tuple[str, str]]]]:
    """Index static context emitters by context and actual trigger event."""
    index: dict[str, dict[str, list[tuple[str, str]]]] = {}
    for workflow in workflows.values():
        for job in workflow.jobs.values():
            emitted = required_job_name(workflow, job)
            for event in workflow.events:
                names = (emitted,) if emitted else ()
                if job.name_expression == READY_NAME_EXPRESSION:
                    # Even a misplaced copy or a skipped job can emit these
                    # names. Include it in duplicate and ownership checks.
                    names = (READY_INACTIVE, READY_RESULT) if event == READY_EVENT else (READY_INACTIVE,)
                if (workflow.path, job.job_id) in BOOTSTRAP_NAMES and event in _bootstrap_events(workflow.path) and _bootstrap_publisher(workflow, job):
                    # A reusable execution appears under its caller. ci-group
                    # owns separate direct static checks on the real G.
                    canonical, inactive = BOOTSTRAP_NAMES[(workflow.path, job.job_id)]
                    names = (canonical, inactive) if event == "pull_request" else (canonical,)
                for name in names:
                    index.setdefault(name, {}).setdefault(event, []).append((workflow.path, job.job_id))
    for producers_by_event in index.values():
        for producers in producers_by_event.values():
            producers.sort()
    return index


def _string_list(value: Any, *, field: str, subject: str) -> list[str]:
    if (
        not isinstance(value, list)
        or not value
        or any(not isinstance(item, str) or not item for item in value)
    ):
        raise ValueError(f"{subject} {field} must be a non-empty list of non-empty strings")
    return value


def _binding_findings(
    entry: dict[str, Any],
    *,
    field: str,
    allowed_enforcement: set[str],
    subject: str,
) -> list[Finding]:
    if field not in entry:
        return []
    value = entry[field]
    if isinstance(value, bool) or not isinstance(value, int) or value <= 0:
        return [
            Finding(
                f"invalid_{field}",
                subject,
                f"{field} must be a positive integer",
            )
        ]
    if entry.get("enforcement") not in allowed_enforcement:
        return [
            Finding(
                f"{field}_source_mismatch",
                subject,
                f"{field} is incompatible with enforcement {entry.get('enforcement')!r}",
            )
        ]
    return []


def _reporter_binding_findings(entry: dict[str, Any], subject: str) -> list[Finding]:
    """Validate a declaration, never authenticate a reporter or a selection.

    Omission preserves the existing static inventory contract. Consumers must
    treat absent bindings as NOT_PROVEN. Complete coverage is a declaration to
    compare to the actual selector's denominator, not proof of that comparison.
    """
    if "reporter_binding" not in entry:
        return []
    binding = entry["reporter_binding"]
    def refused(message: str) -> list[Finding]:
        return [Finding("invalid_reporter_binding", subject, message)]
    if not isinstance(binding, dict):
        return refused("reporter_binding must be a table")
    kind = binding.get("kind")
    identity = {"check-run": "app_id", "legacy-status": "creator_id"}.get(kind) if isinstance(kind, str) else None
    if identity is None:
        return refused("kind must be check-run or legacy-status")
    fields = {"kind", identity, "obligation_ids", "coverage_complete"}
    if set(binding) != fields:
        return refused("reporter binding requires exactly " + ", ".join(sorted(fields)))
    value = binding[identity]
    if isinstance(value, bool) or not isinstance(value, int) or value <= 0:
        return refused(identity + " must be a positive integer")
    obligations = binding["obligation_ids"]
    if (not isinstance(obligations, list) or not obligations
            or any(not isinstance(x, str) or not x or x != x.strip() for x in obligations)):
        return refused("obligation_ids must be nonempty exact identifiers")
    if len(set(obligations)) != len(obligations):
        return refused("obligation_ids must be unique")
    if binding["coverage_complete"] is not True:
        return refused("partial or unknown aggregate coverage is NOT_PROVEN")
    if kind == "legacy-status":
        if entry.get("producer") != "external":
            return refused("repository jobs emit check runs, not legacy statuses")
        if any(field in entry for field in ("classic_app_id", "ruleset_integration_id")):
            return refused("legacy creator identity cannot satisfy an App binding")
    else:
        for field in ("classic_app_id", "ruleset_integration_id"):
            if field in entry and entry[field] != value:
                return refused("producer app_id conflicts with " + field)
    return []


def validate_context(
    entry: dict[str, Any],
    workflows: dict[str, Workflow],
    producers: dict[str, dict[str, list[tuple[str, str]]]],
) -> tuple[list[Finding], bool]:
    findings: list[Finding] = []
    name = str(entry.get("name") or "<unnamed>")
    for field in sorted(set(entry) - CHECK_ENTRY_FIELDS):
        findings.append(
            Finding(
                "unknown_context_field",
                name,
                f"unsupported [[checks]] field {field!r}",
            )
        )
    role = entry.get("policy_role")
    required = entry.get("required")
    applicability = entry.get("applicability")
    enforcement = entry.get("enforcement")
    producer = entry.get("producer")

    if role not in ROLES:
        findings.append(Finding("invalid_policy_role", name, f"expected one of {sorted(ROLES)}"))
    if not isinstance(required, bool):
        findings.append(Finding("missing_required_boolean", name, "required must be explicit"))
    elif (role == "required") != required:
        findings.append(Finding("role_required_mismatch", name, "policy_role and required disagree"))
    if applicability not in APPLICABILITY:
        findings.append(Finding("invalid_applicability", name, f"expected one of {sorted(APPLICABILITY)}"))
    if producer not in PRODUCERS:
        findings.append(Finding("invalid_producer", name, f"expected one of {sorted(PRODUCERS)}"))
    if role == "required" and enforcement not in REQUIRED_ENFORCEMENT:
        findings.append(Finding("required_without_github_enforcement", name, "required context names no protected enforcement"))
    if role in {"advisory", "informational", "local"} and enforcement not in NON_REQUIRED_ENFORCEMENT:
        findings.append(Finding("nonrequired_claims_github_enforcement", name, f"non-required role claims {enforcement!r}"))

    findings.extend(
        _binding_findings(
            entry,
            field="classic_app_id",
            allowed_enforcement=CLASSIC_ENFORCEMENT,
            subject=name,
        )
    )
    findings.extend(
        _binding_findings(
            entry,
            field="ruleset_integration_id",
            allowed_enforcement=RULESET_ENFORCEMENT,
            subject=name,
        )
    )

    findings.extend(_reporter_binding_findings(entry, name))

    workflow = entry.get("workflow")
    job_id = entry.get("job")
    workflow_result = entry.get("workflow_result")

    if producer == "external":
        if isinstance(workflow, str) and workflow.startswith(".github/workflows/"):
            findings.append(Finding("external_producer_uses_repository_workflow", name, "external producer must not claim a repository workflow"))
        if job_id is not None or workflow_result is not None:
            findings.append(Finding("external_producer_has_job_contract", name, "external producer cannot declare repository job semantics"))
        return findings, False

    if producer != "repository-job":
        return findings, False

    if not isinstance(workflow, str) or workflow not in workflows:
        findings.append(Finding("workflow_missing", name, str(workflow)))
        return findings, False
    if not isinstance(job_id, str) or not job_id:
        findings.append(
            Finding(
                "required_context_unmapped" if role == "required" else "context_unmapped",
                name,
                "repository-owned context must name its emitting workflow job",
            )
        )
        return findings, False
    if workflow_result not in WORKFLOW_RESULTS:
        findings.append(Finding("invalid_workflow_result", name, f"expected one of {sorted(WORKFLOW_RESULTS)}"))

    declared_events: list[str] = []
    try:
        declared_events = _string_list(entry.get("events"), field="events", subject=name)
    except ValueError as error:
        findings.append(Finding("invalid_events", name, str(error)))

    workflow_data = workflows[workflow]
    job = workflow_data.jobs.get(job_id)
    if job is None:
        findings.append(Finding("workflow_job_missing", name, f"{workflow}:{job_id}"))
        return findings, True

    emitted = required_job_name(workflow_data, job)
    if name == READY_RESULT and READY_EVENT in declared_events:
        if declared_events != [READY_EVENT] or not _ready_publisher(workflow_data, job):
            findings.append(Finding("invalid_ready_publisher", name,
                                    "Ready admission requires the protected label caller, matching allocation "
                                    "and display-name conditions, and a direct failure-propagating job"))
    elif (workflow, job_id) in BOOTSTRAP_NAMES:
        canonical, _ = BOOTSTRAP_NAMES[(workflow, job_id)]
        if (name != canonical or not _bootstrap_publisher(workflow_data, job)
                or set(declared_events) != _bootstrap_events(workflow) or applicability != "conditional"):
            findings.append(Finding("invalid_bootstrap_publisher", name,
                                    "expected the reviewed conditional producer generation and its direct event registrations"))
    elif emitted is None:
        findings.append(Finding("job_name_not_static", name, f"{workflow}:{job_id} must emit a static direct name"))
    elif emitted != name:
        findings.append(Finding("context_name_mismatch", name, f"workflow emits {job.name!r}"))

    actual_producers = producers.get(name, {})
    expected_producer = (workflow, job_id)
    for event in declared_events:
        event_producers = actual_producers.get(event, [])
        if len(event_producers) != 1:
            findings.append(
                Finding(
                    "duplicate_emitted_context",
                    name,
                    f"expected one static producer for event {event}, found "
                    + (", ".join(f"{path}:{job}" for path, job in event_producers) or "none"),
                )
            )
        elif event_producers[0] != expected_producer:
            findings.append(
                Finding(
                    "mapped_producer_not_indexed",
                    name,
                    f"{workflow}:{job_id} is not the indexed static producer for event {event}",
                )
            )

    if not job.continue_static:
        findings.append(Finding("job_continue_on_error_not_static", name, f"{workflow}:{job_id} has absent, commented, or dynamic direct continue-on-error"))
    elif workflow_result == "continue" and job.continue_on_error is not True:
        findings.append(Finding("workflow_result_mismatch", name, "policy says continue but job propagates failure"))
    elif workflow_result == "propagate" and job.continue_on_error is not False:
        findings.append(Finding("workflow_result_mismatch", name, "policy says propagate but job continues on error"))

    if job.condition_class == "never":
        findings.append(Finding("job_unreachable", name, f"{workflow}:{job_id} has if: false"))
    elif applicability == "always-or-scoped-noop" and job.condition_class != "always":
        findings.append(Finding("applicability_mismatch", name, f"policy says always-or-scoped-noop but job condition is {job.condition_class}"))
    elif applicability == "conditional" and job.condition_class != "conditional":
        findings.append(Finding("applicability_mismatch", name, f"policy says conditional but job condition is {job.condition_class}"))

    for event in declared_events:
        if event not in workflow_data.events:
            findings.append(Finding("workflow_event_missing", name, f"{workflow} does not trigger on {event}"))
        if role == "required" and event in workflow_data.path_filtered_events:
            findings.append(Finding("required_event_path_filtered", name, f"{workflow} filters paths for required event {event}"))
    return findings, True


def _canonical_context(entry: dict[str, Any]) -> dict[str, Any]:
    fields = (
        "name",
        "producer",
        "workflow",
        "job",
        "workflow_result",
        "required",
        "policy_role",
        "applicability",
        "enforcement",
        "classic_app_id",
        "ruleset_integration_id",
        "events",
        "reporter_binding",
    )
    result = {field: entry[field] for field in fields if field in entry}
    binding = result.get("reporter_binding")
    if isinstance(binding, dict) and isinstance(binding.get("obligation_ids"), list):
        ids = binding["obligation_ids"]
        if all(isinstance(value, str) for value in ids):
            result["reporter_binding"] = dict(binding, obligation_ids=sorted(ids))
    return result


def qualification_source_findings(
    workflows: dict[str, Workflow], selected: Iterable[str]
) -> list[Finding]:
    """Staged entry-source diagnostic, never trusted runtime admission.

    Reuse the complete catalog for incoming reusable edges. Neither conditions
    nor a manual caller establish request provenance. Executable helpers are
    not interpreted, and static success is never runtime admission.
    """
    findings: list[Finding] = []
    selected = set(selected)
    if not selected:
        return findings
    # Reverse closure catches a caller of a caller, even if only the final
    # qualification entry was selected. Cycles terminate without hiding edges.
    callers = set(selected)
    while True:
        expanded = callers | {
            path for path, workflow in workflows.items()
            if any(job.reusable_workflow and job.reusable_workflow.startswith("./")
                   and job.reusable_workflow[2:] in callers
                   for job in workflow.jobs.values())
        }
        if expanded == callers:
            break
        callers = expanded
    for path in sorted(selected):
        workflow = workflows.get(path)
        if workflow is None:
            findings.append(Finding("qualification_source_missing", path, "selected source is absent from the tracked workflow catalog"))
            continue
        if workflow.events != frozenset({"workflow_dispatch"}):
            findings.append(Finding("qualification_automatic_entry", path, "expected only explicit workflow_dispatch; observed " + repr(sorted(workflow.events))))
        if not workflow.source_shape_supported or not workflow.jobs or any(
            not job.source_shape_supported for job in workflow.jobs.values()
        ):
            findings.append(Finding("qualification_source_unsupported", path, "event/job source shape cannot establish the selected entry/edge inventory"))
        for job in workflow.jobs.values():
            if job.reusable_workflow is not None:
                findings.append(Finding("qualification_unresolved_reusable", f"{path}:{job.job_id}", "reusable or merged job needs separate request-provenance/edge assessment"))
    for path, workflow in sorted(workflows.items()):
        if path in callers - selected:
            findings.append(Finding("qualification_unresolved_caller", path,
                                    "incoming reusable path reaches selected qualification; request provenance is not established"))
        if path not in selected and (not workflow.source_shape_supported or not workflow.events
                or any(not EVENT_NAME.fullmatch(event) for event in workflow.events) or any(
                not job.source_shape_supported for job in workflow.jobs.values())):
            findings.append(Finding("qualification_catalog_unsupported", path,
                                    "unselected source shape may hide an incoming edge"))
        if "workflow_run" in workflow.events:
            findings.append(Finding("qualification_unresolved_result_path", path,
                                    "workflow_run requires originating request/run/subject/trust assessment; finalization is not banned"))
        for line in workflow.dispatch_lines:
            findings.append(Finding("qualification_unresolved_dispatch", f"{path}:{line}",
                                    "dispatch indication requires request/subject assessment, including through helper scripts"))
        for job in workflow.jobs.values():
            target = job.reusable_workflow
            if path not in selected and target is not None and (
                    not target.startswith("./") or target[2:] not in workflows):
                findings.append(Finding("qualification_catalog_unresolved_reusable", f"{path}:{job.job_id}",
                                        "missing, remote, dynamic or merged reusable target cannot be excluded from incoming paths"))
    return findings


def validate(root: Path, policy_path: Path, *, qualification_sources: Iterable[str] = ()) -> dict[str, Any]:
    root = root.resolve(strict=True)
    repository_sha, repository_dirty = _repository_state(root)
    if repository_dirty:
        raise ValueError("repository has tracked modifications; exact subject is NOT_PROVEN")

    policy_relative = _relative_repo_path(root, policy_path)
    policy_file, policy_relative = _safe_repo_path(root, policy_relative, subject="policy")
    raw = tomllib.loads(policy_file.read_text(encoding="utf-8"))
    if raw.get("version") != SUPPORTED_POLICY_VERSION:
        raise ValueError(f"unsupported policy version {raw.get('version')!r}; expected {SUPPORTED_POLICY_VERSION}")
    if raw.get("source") != SUPPORTED_POLICY_SOURCE:
        raise ValueError(f"unsupported policy source {raw.get('source')!r}; expected {SUPPORTED_POLICY_SOURCE!r}")

    contexts = raw.get("checks")
    if not isinstance(contexts, list) or not contexts:
        raise ValueError("policy must contain at least one [[checks]] entry")

    workflows = read_workflow_catalog(root, revision=repository_sha)
    producer_index = build_producer_index(workflows)

    selected_sources = sorted(set(qualification_sources))
    findings = qualification_source_findings(workflows, selected_sources)
    for flow in workflows.values():
        for job in flow.jobs.values():
            if job.name_expression and READY_RESULT in job.name_expression and not _ready_publisher(flow, job):
                findings.append(Finding("unverified_ready_name_expression", f"{flow.path}:{job.job_id}",
                                        "unrecognized expression can emit the protected phase name"))
            if job.name_expression and any(canonical in job.name_expression for canonical, _ in BOOTSTRAP_NAMES.values()):
                if not _bootstrap_publisher(flow, job):
                    findings.append(Finding("unverified_bootstrap_name_expression", f"{flow.path}:{job.job_id}",
                                            "unreviewed expression can emit an installation check name"))
    registered_names: set[str] = set()
    registered_events: set[tuple[str, str]] = set()
    registered_producers: dict[str, set[tuple[str, str]]] = {}
    mapped = 0
    canonical_contexts: list[dict[str, Any]] = []
    for entry in contexts:
        if not isinstance(entry, dict):
            findings.append(Finding("invalid_context_entry", policy_relative, "[[checks]] entry is not a table"))
            continue
        name = str(entry.get("name") or "<unnamed>")
        registered_names.add(name)
        if (
            entry.get("producer") == "repository-job"
            and isinstance(entry.get("workflow"), str)
            and isinstance(entry.get("job"), str)
        ):
            registered_producers.setdefault(name, set()).add((entry["workflow"], entry["job"]))
        declared_events = entry.get("events")
        if (
            isinstance(declared_events, list)
            and declared_events
            and all(isinstance(event, str) and event for event in declared_events)
        ):
            for event in declared_events:
                registration = (name, event)
                if registration in registered_events:
                    findings.append(
                        Finding(
                            "duplicate_context",
                            name,
                            f"context and event must be registered once: {event}",
                        )
                    )
                registered_events.add(registration)
        canonical_contexts.append(_canonical_context(entry))
        entry_findings, is_mapped = validate_context(entry, workflows, producer_index)
        findings.extend(entry_findings)
        mapped += int(is_mapped)

    for name in sorted(registered_names):
        for event, event_producers in sorted(producer_index.get(name, {}).items()):
            if (name, event) in registered_events:
                continue
            if len(event_producers) > 1:
                findings.append(
                    Finding(
                        "duplicate_emitted_context",
                        name,
                        f"expected at most one static producer for unregistered event {event}, found "
                        + ", ".join(f"{path}:{job}" for path, job in event_producers),
                    )
                )
            if any(
                producer not in registered_producers.get(name, set())
                for producer in event_producers
            ):
                findings.append(
                    Finding(
                        "unregistered_emitted_context",
                        name,
                        f"event {event} has no ledger registration for static producer(s) "
                        + ", ".join(f"{path}:{job}" for path, job in event_producers),
                    )
                )

    workflow_subjects = [
        {"path": workflow.path, "sha256": workflow.sha256}
        for workflow in sorted(workflows.values(), key=lambda item: item.path)
    ]
    canonical_contexts.sort(
        key=lambda item: (
            str(item.get("name", "")),
            json.dumps(item, sort_keys=True, separators=(",", ":"), ensure_ascii=False),
        )
    )
    policy_subject = {
        "path": policy_relative,
        "sha256": _sha256(policy_file),
        "version": SUPPORTED_POLICY_VERSION,
        "source": SUPPORTED_POLICY_SOURCE,
    }
    semantic_subject = {
        "schema_version": CONTRACT_SCHEMA_VERSION,
        "policy": {
            "path": policy_relative,
            "version": SUPPORTED_POLICY_VERSION,
            "source": SUPPORTED_POLICY_SOURCE,
        },
        "contexts": canonical_contexts,
    }
    exact_source_subject = {
        "repository_sha": repository_sha,
        "repository_dirty": repository_dirty,
        "policy": policy_subject,
        "workflow_catalog": workflow_subjects,
    }
    if selected_sources:
        semantic_subject["qualification_sources"] = selected_sources
        exact_source_subject["qualification_sources"] = selected_sources
    subjects = {
        **exact_source_subject,
        "contexts": canonical_contexts,
    }
    subject_json = json.dumps(
        semantic_subject,
        sort_keys=True,
        separators=(",", ":"),
        ensure_ascii=False,
    ).encode("utf-8")
    exact_source_json = json.dumps(
        exact_source_subject,
        sort_keys=True,
        separators=(",", ":"),
        ensure_ascii=False,
    ).encode("utf-8")
    subject_sha256 = hashlib.sha256(subject_json).hexdigest()
    exact_source_sha256 = hashlib.sha256(exact_source_json).hexdigest()

    result = {
        "schema_version": CONTRACT_SCHEMA_VERSION,
        "status": "SUCCESS" if not findings else "BLOCKED",
        "policy_path": policy_relative,
        "policy_version": SUPPORTED_POLICY_VERSION,
        "policy_source": SUPPORTED_POLICY_SOURCE,
        "contexts": len(contexts),
        "mapped_jobs": mapped,
        "findings": [finding._asdict() for finding in findings],
        "subjects": subjects,
        "semantic_subject": semantic_subject,
        "subject_sha256": subject_sha256,
        "exact_source_sha256": exact_source_sha256,
        "live_enforcement_status": "NOT_PROVEN",
        "live_enforcement_reason": "static contract does not query classic protection and active rulesets",
    }

    if selected_sources:
        result.update({
            "qualification_sources": selected_sources,
            "qualification_source_scope": "selected events, catalog reusable callers and literal dispatch/result indications; helpers unresolved",
            "qualification_catalog": [
                {"path": path, "events": sorted(workflow.events),
                 "role": "selected-qualification" if path in selected_sources else "unresolved-not-selected",
                 "reusable_edges": [{"job": job.job_id, "target": job.reusable_workflow}
                                    for job in workflow.jobs.values() if job.reusable_workflow is not None],
                 "dispatch_lines": list(workflow.dispatch_lines)}
                for path, workflow in sorted(workflows.items())
            ],
            "qualification_status": "NOT_PROVEN",
        })
    return result


def _not_proven(policy: Path, error: Exception) -> dict[str, Any]:
    return {
        "schema_version": CONTRACT_SCHEMA_VERSION,
        "status": "NOT_PROVEN",
        "policy_path": str(policy),
        "policy_version": None,
        "policy_source": None,
        "contexts": 0,
        "mapped_jobs": 0,
        "findings": [Finding("instrument_failure", str(policy), str(error))._asdict()],
        "subjects": None,
        "semantic_subject": None,
        "subject_sha256": None,
        "exact_source_sha256": None,
        "live_enforcement_status": "NOT_PROVEN",
        "live_enforcement_reason": "static contract does not query classic protection and active rulesets",
    }


def main(argv: Iterable[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path("."))
    parser.add_argument("--policy", type=Path, default=Path(".ci/policies/required-checks.toml"))
    parser.add_argument("--receipt", type=Path)
    parser.add_argument("--json", action="store_true")
    parser.add_argument("--qualification-source", action="append", default=[], metavar="WORKFLOW",
                        help="opt-in staged entry/edge diagnostic for a tracked catalog workflow; repeat for each selected source; never runtime qualification")
    args = parser.parse_args(list(argv) if argv is not None else None)
    root = args.root.resolve()
    policy = args.policy if args.policy.is_absolute() else root / args.policy
    try:
        result = validate(root, policy, qualification_sources=args.qualification_source)
    except (OSError, subprocess.CalledProcessError, tomllib.TOMLDecodeError, ValueError) as error:
        result = _not_proven(policy, error)

    if args.qualification_source:
        result.update({"qualification_sources": sorted(set(args.qualification_source)),
                       "qualification_status": "NOT_PROVEN"})
    if args.receipt:
        receipt = args.receipt if args.receipt.is_absolute() else root / args.receipt
        receipt.parent.mkdir(parents=True, exist_ok=True)
        receipt.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    if args.json:
        print(json.dumps(result, indent=2, sort_keys=True))
    else:
        print(f"Gate enforcement contract: {result['status']}")
        for finding in result["findings"]:
            print(f"- {finding['code']}: {finding['subject']}: {finding['message']}")
        if not result["findings"]:
            print("- checked-in roles, applicability, enforcement, producer identity, workflow result, events, and mapped job names agree")
            print(f"- exact static subject: {result['subject_sha256']} at repository {result['subjects']['repository_sha']}")
            print("- live GitHub enforcement remains a separate authenticated NOT_PROVEN input")
        if args.qualification_source:
            print("- static catalog perimeter only; request acceptance, H2 invalidation, helper execution and deployed qualification remain NOT_PROVEN")
    return 0 if result["status"] == "SUCCESS" else 1


if __name__ == "__main__":
    sys.exit(main())
