#!/usr/bin/env python3
"""Validate gate policy mappings and required-gate workflow reachability.

.ci/gate-policy.yaml owns the gate -> lane fact: every gate block carries a
``lanes: [...]`` field naming lane keys in policy/ci-lanes.toml (an explicit
``lanes: []`` declares the gate not-mapped). This validator derives the mapping
from that field; it keeps no second copy. Gate names must be unique, and every
gate named by .ci/gate-shard-execution.json (a key or a ``requires`` entry)
must exist in the policy. Execution dependencies stay in that file and are
never read as lane data. When workflow files are supplied, every ``required: true``
merge-gate or release gate must also have a statically visible execution path
through a ``gates --tier`` invocation or a workflow gate matrix. Commit-tier
hooks and nightly jobs are intentionally outside this workflow reachability
check.

This is the cross-reference validator: it does not enforce, it reports.
PR 09 of the CI economics rollout.

Usage:
  scripts/ci/validate_gate_lane_mapping.py [--strict] [--workflow PATH ...]

Exit codes:
  0 - all gates map to a lane (or are explicitly not-mapped)
  1 - a strict mapping/reachability invariant failed
"""
from __future__ import annotations

import argparse
import json
import re
import sys
import tomllib
from pathlib import Path
from typing import Any

# Repository defaults. Named so resolve_docs_target can tell "the caller left
# this alone" from "the caller pointed us at a fixture".
DEFAULT_DOCS = Path("docs/ci/gate-policy-economics.md")
DEFAULT_GATE_POLICY = Path(".ci/gate-policy.yaml")
DEFAULT_LANES = Path("policy/ci-lanes.toml")
DEFAULT_EXECUTION = Path(".ci/gate-shard-execution.json")

SCHEMA_VERSION = "gate_lane_mapping.v1"

def _parse_lane_list(value: str) -> list[str] | None:
    """Parse a ``[a, b]`` flow list of lane keys; None when malformed."""
    match = re.fullmatch(r"\[\s*([a-z0-9_,\s]*?)\s*\]", value.split("#", 1)[0].strip())
    if match is None:
        return None
    return [item.strip() for item in match.group(1).split(",") if item.strip()]


def scan_yaml_gates(
    gate_policy_path: Path,
) -> tuple[dict[str, dict[str, Any]], list[str]]:
    """Lightweight gate extraction without a full YAML dependency.

    Returns ``(specs, duplicate_names)``. ``specs[name]["lanes"]`` is the list
    from the gate's own ``lanes:`` field, or None when the field is absent or
    not a flow list. A gate name that appears more than once is reported in
    ``duplicate_names`` (a dict alone would silently keep the last block).

    Looks for `^  - name: <ident>$` patterns under the `gates:` block. Avoids
    importing pyyaml, which keeps this validator runnable on a clean Python.
    """
    text = gate_policy_path.read_text(encoding="utf-8")
    in_gates = False
    specs: dict[str, dict[str, Any]] = {}
    duplicates: list[str] = []
    current: str | None = None
    # Gates whose block declares `lanes:` more than once. YAML parsers reject a
    # duplicate key, so this scanner must not quietly keep the last one: the
    # gate is treated as unmapped and fails --strict.
    repeated_lanes: set[str] = set()
    for line in text.splitlines():
        stripped = line.rstrip()
        if stripped == "gates:":
            in_gates = True
            continue
        if in_gates and stripped and not line.startswith(" "):
            # Hit the next top-level key — end of gates block.
            break
        if in_gates and line.startswith("  - name:"):
            name = line.split("name:", 1)[1].strip()
            if name:
                current = name
                if name in specs and name not in duplicates:
                    duplicates.append(name)
                specs[name] = {"tier": None, "required": False, "lanes": None}
            continue
        if current is None or not line.startswith("    "):
            continue
        field, separator, value = line.strip().partition(":")
        if not separator:
            continue
        value = value.strip()
        if field == "tier":
            specs[current]["tier"] = value
        elif field == "required":
            specs[current]["required"] = value.lower() == "true"
        elif field == "lanes" and line.startswith("    lanes:"):
            if specs[current].get("lanes_declared"):
                repeated_lanes.add(current)
            specs[current]["lanes_declared"] = True
            specs[current]["lanes"] = _parse_lane_list(value)
    for name in repeated_lanes:
        specs[name]["lanes"] = None
    return specs, duplicates


def read_yaml_gate_specs(gate_policy_path: Path) -> dict[str, dict[str, Any]]:
    """Return per-gate specs (see ``scan_yaml_gates``)."""
    return scan_yaml_gates(gate_policy_path)[0]


def derive_gate_lanes(gate_specs: dict[str, dict[str, Any]]) -> dict[str, list[str]]:
    """Gate -> lanes as declared by gate-policy.yaml; gates without a lane are omitted."""
    return {
        name: list(spec["lanes"])
        for name, spec in gate_specs.items()
        if spec.get("lanes") is not None
    }


def read_execution_gate_refs(execution_path: Path) -> dict[str, list[str]]:
    """Gate names referenced by the shard-execution policy, with where.

    Only names are read (keys and ``requires`` entries); the dependency edges
    themselves are not lane data and are not interpreted here.
    """
    doc = json.loads(execution_path.read_text(encoding="utf-8"))
    refs: dict[str, list[str]] = {}
    for gate, row in (doc.get("gates") or {}).items():
        refs.setdefault(gate, []).append(f"gates.{gate}")
        for required in row.get("requires") or []:
            refs.setdefault(required, []).append(f"gates.{gate}.requires")
    return refs


def read_yaml_gate_names(gate_policy_path: Path) -> list[str]:
    """Return gate names, retaining the legacy helper's public behavior."""
    return list(read_yaml_gate_specs(gate_policy_path))


def _workflow_line_indent(line: str) -> int:
    return len(line) - len(line.lstrip(" "))


def _workflow_line_is_metadata(line: str) -> bool:
    """Return True when a workflow line cannot execute gate commands.

    Only matrix ``gates:`` declarations and shell ``run`` steps are trusted
    execution contexts. Gate-like substrings in ``name:``, ``env:``, or other
    YAML metadata are not executable paths.
    """
    stripped = line.lstrip()
    if re.match(r"^(?:-\s*)?gates:\s*", stripped):
        return False
    if "run:" in line or stripped.startswith("run "):
        return False
    return True


def _record_workflow_gate_matches(
    line: str,
    *,
    known: set[str],
    gate_specs: dict[str, dict[str, Any]],
    reachable: set[str],
) -> None:
    tier_match = re.search(r"\bgates\s+--tier\s+([a-z0-9_-]+)\b", line)
    if tier_match:
        tier = tier_match.group(1).replace("-", "_")
        reachable.update(
            name for name, spec in gate_specs.items() if spec.get("tier") == tier
        )

    matrix_match = re.match(r"^\s*(?:-\s*)?gates:\s*(.*)$", line)
    if matrix_match:
        reachable.update(
            token
            for token in re.findall(r"[a-z][a-z0-9_]*", matrix_match.group(1))
            if token in known
        )

    direct_match = re.search(r"\bgates\s+--gate\s+([a-z][a-z0-9_]*)\b", line)
    if direct_match and direct_match.group(1) in known:
        reachable.add(direct_match.group(1))


def read_workflow_reachable_gates(
    workflow_paths: list[Path], gate_specs: dict[str, dict[str, Any]]
) -> set[str]:
    """Extract statically visible gate execution paths from workflow YAML.

    The CI workflow has two relevant shapes: a tier invocation for the PR-fast
    tier and explicit ``gates:`` matrix values consumed by ``--gate "$gate"``.
    Dynamic shell variables are intentionally not treated as gate names; the
    matrix values that feed them are the authoritative source in the workflow.
    """
    known = set(gate_specs)
    reachable: set[str] = set()
    for workflow_path in workflow_paths:
        text = workflow_path.read_text(encoding="utf-8")
        in_run_block = False
        run_block_indent = -1
        for raw_line in text.splitlines():
            line = raw_line.split("#", 1)[0]
            if not line.strip():
                continue

            indent = _workflow_line_indent(line)
            if in_run_block and indent <= run_block_indent:
                in_run_block = False

            stripped = line.lstrip()
            block_run = re.match(r"run:\s*[|>][-+]?\s*$", stripped)
            inline_run = (
                re.match(r"run:\s*(.+)$", stripped) if block_run is None else None
            )

            if block_run is not None:
                in_run_block = True
                run_block_indent = indent
                continue

            if inline_run is not None:
                _record_workflow_gate_matches(
                    inline_run.group(1),
                    known=known,
                    gate_specs=gate_specs,
                    reachable=reachable,
                )
                continue

            if in_run_block and indent > run_block_indent:
                _record_workflow_gate_matches(
                    stripped,
                    known=known,
                    gate_specs=gate_specs,
                    reachable=reachable,
                )
                continue

            if _workflow_line_is_metadata(line):
                continue

            _record_workflow_gate_matches(
                stripped,
                known=known,
                gate_specs=gate_specs,
                reachable=reachable,
            )
    return reachable


def read_lane_ids(lanes_path: Path) -> set[str]:
    with lanes_path.open("rb") as f:
        doc = tomllib.load(f)
    return set(doc.get("lane", {}).keys())


def check_docs_drift(
    docs_path: Path, lane_ids: set[str], gate_lanes: dict[str, list[str]]
) -> list[str]:
    """Check the cross-reference doc's lane enumeration against the lanes declared in gate-policy.yaml.

    The doc names this script as its authority, so the two must agree. It drifted
    twice during #5425 alone -- once by omitting a gate from a lane row, once by
    listing lanes that do not exist -- and a hand-maintained mirror of a machine
    fact will keep drifting. Returns a list of problems; empty means consistent.
    """
    if not docs_path.exists():
        # Fail closed. A guard whose input has vanished must not report success:
        # deleting the doc would otherwise silently satisfy strict mode.
        return [f"{docs_path}: expected cross-reference doc is missing"]

    text = docs_path.read_text(encoding="utf-8")
    problems: list[str] = []

    # Lane -> gates table rows.
    table: dict[str, set[str]] = {}
    for row in re.finditer(r"^\|\s*`([a-z0-9_]+)`\s*\|\s*(.+?)\s*\|\s*$", text, re.M):
        gates = set(re.findall(r"`([a-z0-9_]+)`", row.group(2)))
        if gates:
            table[row.group(1)] = gates

    # Expected lane -> gates, inverted from the lanes declared in gate-policy.yaml.
    expected: dict[str, set[str]] = {}
    for gate, lanes_for_gate in gate_lanes.items():
        for lane in lanes_for_gate:
            expected.setdefault(lane, set()).add(gate)

    for lane in sorted(set(expected) | set(table)):
        want, have = expected.get(lane, set()), table.get(lane, set())
        for gate in sorted(want - have):
            problems.append(f"{docs_path}: lane `{lane}` row is missing gate `{gate}`")
        for gate in sorted(have - want):
            problems.append(
                f"{docs_path}: lane `{lane}` row lists `{gate}`, which gate-policy.yaml "
                f"does not assign to it"
            )

    # "Lanes without any gate mapping today" paragraph.
    unmapped_block = re.search(
        r"Lanes without any gate mapping today:(.*?)(?:These either|\n\n)", text, re.S
    )
    if unmapped_block is None:
        # Fail closed: removing the section must not silently disable the
        # phantom-lane and lane-coverage checks it feeds. Treat the list as
        # empty so the checks below still run and report the resulting gaps.
        problems.append(
            f"{docs_path}: the 'Lanes without any gate mapping today:' section is "
            f"missing, so its lane list cannot be checked"
        )
        listed: set[str] = set()
    else:
        listed = set(re.findall(r"`([a-z0-9_]+)`", unmapped_block.group(1)))
        for lane in sorted(listed - lane_ids):
            problems.append(
                f"{docs_path}: `{lane}` is listed as an unmapped lane but is not a "
                f"lane in ci-lanes.toml"
            )

    for lane in sorted(lane_ids - listed - set(table)):
        problems.append(
            f"{docs_path}: lane `{lane}` appears in neither the lane table nor "
            f"the unmapped-lane list"
        )
    total = len(table) + len(listed)
    if total != len(lane_ids):
        problems.append(
            f"{docs_path}: lane enumeration sums to {total} "
            f"({len(table)} mapped + {len(listed)} unmapped) but ci-lanes.toml "
            f"defines {len(lane_ids)}"
        )

    return problems


def resolve_docs_target(
    docs: Path | None, gate_policy: Path, lanes: Path
) -> Path | None:
    """Decide which doc, if any, the lane enumeration should be checked against.

    The doc mirrors the *repository's* gate policy and lane set. Checking it
    against caller-supplied fixtures compares two unrelated things and reports
    drift that does not exist -- which is exactly what happened to
    test_validate_gate_lane_mapping.py, whose temporary gate-policy/lanes files
    made strict mode fail on the real doc.

    So: an explicit --docs is always honoured (the caller asked for it); the
    repository default is used only when both other inputs are also defaults;
    otherwise the caller is working with fixtures and docs validation is out of
    scope. Returning None means "not applicable", which is distinct from "the
    file is missing" -- that is a discrepancy, handled in check_docs_drift.
    """
    if docs is not None:
        return docs
    if gate_policy == DEFAULT_GATE_POLICY and lanes == DEFAULT_LANES:
        return DEFAULT_DOCS
    return None


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--docs",
        type=Path,
        default=None,
        help=(
            "Cross-reference doc whose lane enumeration must match the lanes declared in gate-policy.yaml. "
            f"Defaults to {DEFAULT_DOCS} when --gate-policy and --lanes are also "
            "left at their repository defaults; see resolve_docs_target."
        ),
    )
    parser.add_argument("--gate-policy", type=Path, default=DEFAULT_GATE_POLICY)
    parser.add_argument("--lanes", type=Path, default=DEFAULT_LANES)
    parser.add_argument(
        "--execution",
        type=Path,
        default=None,
        help=(
            "Shard-execution policy whose gate names must exist in the gate policy. "
            f"Defaults to {DEFAULT_EXECUTION} when --gate-policy is left at its "
            "repository default; skipped for fixture policies."
        ),
    )
    parser.add_argument(
        "--strict",
        action="store_true",
        help="Exit 1 on mapping, documentation, or required-gate reachability failures.",
    )
    parser.add_argument(
        "--workflow",
        dest="workflows",
        action="append",
        type=Path,
        default=[],
        help=(
            "Workflow YAML to inspect for gate execution paths. Repeat for multiple "
            "workflows; required-gate reachability is skipped when omitted."
        ),
    )
    parser.add_argument(
        "--json-out",
        type=Path,
        default=None,
        help="Write the mapping report as JSON to this path.",
    )
    args = parser.parse_args()

    gate_specs, duplicate_gates = scan_yaml_gates(args.gate_policy)
    gate_names = list(gate_specs)
    lane_ids = read_lane_ids(args.lanes)
    gate_lanes = derive_gate_lanes(gate_specs)

    unmapped_gates: list[str] = []
    missing_lanes: list[tuple[str, str]] = []
    mapped: list[tuple[str, list[str]]] = []

    for gate in gate_names:
        lanes_for_gate = gate_lanes.get(gate)
        if lanes_for_gate is None:
            unmapped_gates.append(gate)
            continue
        for lane in lanes_for_gate:
            if lane not in lane_ids:
                missing_lanes.append((gate, lane))
        mapped.append((gate, lanes_for_gate))

    print(f"Gates in {args.gate_policy}: {len(gate_names)}")
    print(f"Lanes in {args.lanes}: {len(lane_ids)}")
    print(f"Mapped: {len(mapped)}")
    print(f"Unmapped gates: {len(unmapped_gates)}")
    if unmapped_gates:
        for g in unmapped_gates[:30]:
            print(f"  - {g}  (no `lanes: [...]` field in {args.gate_policy})")
        if len(unmapped_gates) > 30:
            print(f"  ... and {len(unmapped_gates) - 30} more")
    print(f"Mapped to non-existent lanes: {len(missing_lanes)}")
    for g, l in missing_lanes:
        print(f"  - {g} -> {l}  (lane not in ci-lanes.toml)")
    print(f"Duplicate gate names: {len(duplicate_gates)}")
    for g in duplicate_gates:
        print(f"  - {g}")

    execution_target = args.execution
    if execution_target is None and args.gate_policy == DEFAULT_GATE_POLICY:
        execution_target = DEFAULT_EXECUTION
    execution_problems: list[str] = []
    if execution_target is None:
        print("Execution-policy gate references: skipped (custom --gate-policy)")
    else:
        try:
            refs = read_execution_gate_refs(execution_target)
        except (OSError, ValueError) as exc:
            # Fail closed: an unreadable execution policy must not pass.
            refs = {}
            execution_problems.append(f"{execution_target}: unreadable ({exc})")
        for gate in sorted(refs.keys() - gate_specs.keys()):
            execution_problems.append(
                f"{gate} (named at {', '.join(refs[gate])}) is absent from {args.gate_policy}"
            )
        print(f"Execution-policy gates absent from {args.gate_policy}: {len(execution_problems)}")
        for problem in execution_problems:
            print(f"  - {problem}")

    docs_target = resolve_docs_target(args.docs, args.gate_policy, args.lanes)
    if docs_target is None:
        docs_problems: list[str] = []
        print("Docs lane-enumeration drift: skipped (custom --gate-policy/--lanes)")
    else:
        docs_problems = check_docs_drift(docs_target, lane_ids, gate_lanes)
        print(f"Docs lane-enumeration drift: {len(docs_problems)}")
    for problem in docs_problems:
        print(f"  - {problem}")

    required_unreachable: list[str] = []
    if args.workflows:
        reachable = read_workflow_reachable_gates(args.workflows, gate_specs)
        workflow_scoped = {
            name
            for name, spec in gate_specs.items()
            if spec.get("tier") in {"pr_fast", "merge_gate", "release"}
        }
        unreachable = sorted(workflow_scoped - reachable)
        required_unreachable = sorted(
            name
            for name, spec in gate_specs.items()
            if spec.get("required")
            and spec.get("tier") in {"pr_fast", "merge_gate", "release"}
            and name not in reachable
        )
        print(f"Workflow files checked: {len(args.workflows)}")
        print(f"Reachable gates: {len(reachable)}")
        print(f"Unreachable gates: {len(unreachable)}")
        for name in unreachable[:30]:
            print(f"  - {name}")
        if len(unreachable) > 30:
            print(f"  ... and {len(unreachable) - 30} more")
        print(f"Required unreachable gates: {len(required_unreachable)}")
        for name in required_unreachable:
            print(f"  - {name}")
    else:
        print("Workflow reachability: skipped (no --workflow supplied)")

    if args.json_out:
        report = {
            "schema_version": SCHEMA_VERSION,
            "gate_policy": str(args.gate_policy),
            "lanes": str(args.lanes),
            "gate_count": len(gate_names),
            "lane_count": len(lane_ids),
            "mapped": [{"gate": g, "lanes": l} for g, l in mapped],
            "unmapped_gates": unmapped_gates,
            "missing_lanes": [{"gate": g, "lane": l} for g, l in missing_lanes],
            "duplicate_gates": duplicate_gates,
            "execution_policy_problems": execution_problems,
            "workflows": [str(path) for path in args.workflows],
            "required_unreachable_gates": required_unreachable,
        }
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    if args.strict and (
        unmapped_gates
        or missing_lanes
        or duplicate_gates
        or execution_problems
        or docs_problems
        or required_unreachable
    ):
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
