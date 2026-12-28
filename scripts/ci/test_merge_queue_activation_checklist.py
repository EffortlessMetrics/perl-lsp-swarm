#!/usr/bin/env python3
"""Structural guard for the queue replacement checklist.

This reads one document and performs no network or settings operations. A valid
dated observation is not proof of live state, and an active incumbent queue is
not proof that the replacement passed its native canary.
"""

from __future__ import annotations

import copy
from datetime import datetime
import json
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CHECKLIST = ROOT / "docs" / "ci" / "merge-queue-activation.md"
MARKER = re.compile(r"<!--precondition:([a-z0-9-]+)-->")
BULLET = re.compile(r"^- \[( |x)\] ")
OBSERVATION = re.compile(
    r"<!-- queue-observation -->\s*\n```json\n(.*?)\n```", re.DOTALL
)
STATUS = re.compile(r"^Replacement status: \*\*(planned|installed)\*\*\.$", re.MULTILINE)
PRE_HEADING = "Before first replacement PR"
POST_HEADING = "Protected replacement canary"
# These names are retired by the selected replacement policy, not a frozen
# count of every independently required check in the effective protection union.
RETIRED_CONTEXTS = frozenset({
    "Compile All Targets (bit-rot guard)",
    "Conflict marker check",
    "Perl LSP Rust Small Result",
    "ripr+ New Gap Gate",
})
PHASE_OF = {
    "reviewed-source": PRE_HEADING,
    "ruleset-contexts": PRE_HEADING,
    "first-event-control": PRE_HEADING,
    "traffic-hold": PRE_HEADING,
    "shared-producer": PRE_HEADING,
    "merge-group-head-sha": PRE_HEADING,
    "queue-timeout": PRE_HEADING,
    "singleton-canary": POST_HEADING,
    "negative-g": POST_HEADING,
    "positive-g": POST_HEADING,
}
PRECONDITION_TEXT = {
    "reviewed-source": ("cheap native PR admission", "actual-G execution", "retirement"),
    "ruleset-contexts": ("complete effective protection", "required_status_checks", "403"),
    "first-event-control": ("346889402", "340186408", "pull_request_target"),
    "traffic-hold": ("pending auto-merge", "retry callbacks", "not an admission freeze"),
    "shared-producer": ("selected obligation", "NOT_PROVEN", "#9151"),
    "merge-group-head-sha": ("github.event.merge_group.head_sha", "GITHUB_SHA", "github.ref_name"),
    "queue-timeout": ("check_response_timeout_minutes", "selected execution envelope"),
    "singleton-canary": ("exactly one", "merge_group", "not membership"),
    "negative-g": ("cannot land", "failed enforcement", "protected route"),
    "positive-g": ("complete selected proof", "protected landing", "no broad main"),
}


def require(condition: bool, message: str) -> None:
    if not condition:
        raise ValueError(message)


def sections(text: str) -> dict[str, str]:
    result: dict[str, list[str]] = {}
    heading = None
    for line in text.splitlines():
        if line.startswith("## "):
            heading = line[3:].strip()
            require(heading not in result, "duplicate section")
            result[heading] = []
        elif heading is not None:
            result[heading].append(line)
    return {name: "\n".join(lines) for name, lines in result.items()}


def unique_object(pairs: list[tuple[str, object]]) -> dict:
    result = {}
    for key, value in pairs:
        require(key not in result, "duplicate observation member")
        result[key] = value
    return result


def observation(text: str) -> dict:
    blocks = OBSERVATION.findall(text)
    require(len(blocks) == 1, "record exactly one dated observation")
    record = json.loads(blocks[0], object_pairs_hook=unique_object)
    require(isinstance(record, dict), "observation must be an object")
    try:
        datetime.strptime(record["observed_at"], "%Y-%m-%dT%H:%M:%SZ")
    except (KeyError, TypeError, ValueError) as error:
        raise ValueError("record a valid UTC observation time") from error
    require(isinstance(record.get("source_sha"), str)
            and re.fullmatch(r"[0-9a-f]{40}", record["source_sha"]) is not None,
            "record the observed source SHA")
    for key in ("main_ruleset_id", "queue_ruleset_id", "check_response_timeout_minutes"):
        require(type(record.get(key)) is int and record[key] > 0,
                "record positive numeric " + key)
    for key in ("main_enforcement", "queue_enforcement"):
        require(record.get(key) in {"active", "disabled", "evaluate"},
                "record explicit " + key)
    rows = record.get("required_status_checks")
    require(isinstance(rows, list) and bool(rows), "record observed required contexts")
    require(type(record.get("required_context_count")) is int
            and record["required_context_count"] == len(rows),
            "observed context count differs from rows")
    names = []
    for row in rows:
        require(isinstance(row, dict) and isinstance(row.get("context"), str)
                and bool(row["context"].strip()), "record a named observed context")
        require("integration_id" in row and (
                    row["integration_id"] is None
                    or (type(row["integration_id"]) is int and row["integration_id"] > 0)
                ),
                "record observed App bindings")
        names.append(row["context"])
    require(len(names) == len(set(names)), "duplicate observed context")
    complete = record.get("complete_effective_protection")
    gaps = record.get("unavailable_reads")
    require(type(complete) is bool, "state whether effective protection is complete")
    require(isinstance(gaps, list)
            and all(isinstance(gap, str) and bool(gap.strip()) for gap in gaps),
            "record explicit unavailable reads")
    require((complete and not gaps) or (not complete and bool(gaps)),
            "complete protection and unavailable reads contradict")
    return record


def validate(text: str) -> None:
    parts = sections(text)
    for heading in (PRE_HEADING, POST_HEADING, "Observed baseline",
                    "Desired replacement", "Acceptance record", "Rollback", "Guard"):
        require(heading in parts, "missing section " + heading)
    require(sorted(MARKER.findall(text)) == sorted(PHASE_OF),
            "missing, duplicate or unknown obligation")
    checked = {}
    for heading, body in parts.items():
        for line in body.splitlines():
            markers = MARKER.findall(line)
            if not markers and not BULLET.match(line):
                continue
            require(BULLET.match(line) is not None and len(markers) == 1,
                    "one marked checkbox per obligation")
            name = markers[0]
            require(PHASE_OF.get(name) == heading, "obligation in wrong phase")
            for phrase in PRECONDITION_TEXT[name]:
                require(phrase in line, "missing obligation meaning: " + name)
            checked[name] = line.startswith("- [x] ")
    record = observation(text)
    require(len(OBSERVATION.findall(parts["Observed baseline"])) == 1,
            "observation outside its section")
    states = STATUS.findall(text)
    require(len(states) == 1 and STATUS.search(parts["Acceptance record"]) is not None,
            "record one replacement status in Acceptance record")
    for prefix in ("Native acceptance:", "Accepted source:"):
        require(sum(line.startswith(prefix) for line in
                    parts["Acceptance record"].splitlines()) == 1,
                "record one current " + prefix)
    target = parts["Desired replacement"]
    for phrase in ("Perl LSP CI Result", "15368", "native queue enforcement",
                   "Admission is not product qualification", "fake success aliases"):
        require(phrase in target, "missing desired-result contract")
    if states[0] == "installed":
        require(record["complete_effective_protection"], "installed without complete protection")
        require(record["queue_enforcement"] == "active", "installed without active native queue")
        require(all(checked.values()), "installed with incomplete replacement proof")
        bindings = {row["context"]: row["integration_id"]
                    for row in record["required_status_checks"]}
        require(record["main_enforcement"] == "active"
                and bindings.get("Perl LSP CI Result") == 15368,
                "installed without the desired required result")
        require(not RETIRED_CONTEXTS.intersection(bindings),
                "installed with a retired required context")
        receipts = re.findall(
            r"^Native acceptance: (https://github\.com/EffortlessMetrics/perl-lsp-swarm/"
            r"issues/10065#issuecomment-[1-9][0-9]*)\.$",
            parts["Acceptance record"], re.MULTILINE,
        )
        require(len(receipts) == 1, "installed without one native acceptance receipt")
        accepted = re.findall(r"^Accepted source: ([0-9a-f]{40})\.$",
                              parts["Acceptance record"], re.MULTILINE)
        require(accepted == [record["source_sha"]], "accepted source differs from observation")
    else:
        require(not any(checked[name] for name, phase in PHASE_OF.items()
                        if phase == POST_HEADING),
                "planned replacement claims completed canary")
        require("Native acceptance: NOT_PROVEN." in parts["Acceptance record"]
                and "Accepted source: NOT_PROVEN." in parts["Acceptance record"],
                "planned replacement carries stale current acceptance")
    for phrase in ("reachable matched", "required name", "native queue enforcement",
                   "not atomic", "historical evidence"):
        require(phrase in parts["Rollback"], "missing guarded rollback contract")
    require("does not query GitHub" in parts["Guard"], "guard must state its proof limit")


def with_observation(text: str, record: dict) -> str:
    return OBSERVATION.sub(
        lambda _: "<!-- queue-observation -->\n```json\n"
        + json.dumps(record, indent=2) + "\n```", text
    )


class MergeQueueActivationChecklistTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.text = CHECKLIST.read_text(encoding="utf-8")

    def rejects(self, text: str, reason: str) -> None:
        with self.assertRaisesRegex(ValueError, reason):
            validate(text)

    def test_current_document(self) -> None:
        validate(self.text)

    def test_future_observation_does_not_require_frozen_state(self) -> None:
        record = observation(self.text)
        record.update(observed_at="2027-01-10T12:34:56Z",
                      queue_enforcement="disabled", check_response_timeout_minutes=45)
        record["required_status_checks"].append({"context": "Another real check", "integration_id": 321})
        record["required_context_count"] += 1
        validate(with_observation(self.text, record))

    def test_observed_active_queue_does_not_require_replacement_installed(self) -> None:
        record = observation(self.text)
        record["queue_enforcement"] = "active"
        validate(with_observation(self.text, record))

    def test_every_obligation_is_required(self) -> None:
        for name in PHASE_OF:
            with self.subTest(name=name):
                lines = [line for line in self.text.splitlines()
                         if f"<!--precondition:{name}-->" not in line]
                self.rejects("\n".join(lines), "missing, duplicate or unknown")

    def test_duplicate_obligation_refuses(self) -> None:
        line = next(line for line in self.text.splitlines()
                    if "<!--precondition:negative-g-->" in line)
        self.rejects(self.text + "\n" + line, "missing, duplicate or unknown")

    def test_canary_cannot_become_preflight_requirement(self) -> None:
        text = self.text.replace("<!--precondition:reviewed-source-->", "<!--precondition:temporary-->")
        text = text.replace("<!--precondition:negative-g-->", "<!--precondition:reviewed-source-->")
        text = text.replace("<!--precondition:temporary-->", "<!--precondition:negative-g-->")
        self.rejects(text, "obligation in wrong phase")

    def test_gutted_exact_subject_refuses(self) -> None:
        self.rejects(self.text.replace("github.event.merge_group.head_sha", "latest branch"),
                     "missing obligation meaning")

    def test_marker_outside_checkbox_refuses(self) -> None:
        self.rejects(self.text.replace("- [ ] <!--precondition:negative-g-->",
                                       "<!--precondition:negative-g-->"),
                     "one marked checkbox")

    def test_duplicate_section_refuses(self) -> None:
        self.rejects(self.text + "\n## Observed baseline\n", "duplicate section")

    def test_missing_or_duplicate_observation_refuses(self) -> None:
        self.rejects(OBSERVATION.sub("", self.text), "exactly one dated observation")
        self.rejects(self.text + "\n" + OBSERVATION.search(self.text)[0],
                     "exactly one dated observation")

    def test_dated_observation_fields_refuse_bad_records(self) -> None:
        mutations = [
            ("observed_at", "2026-02-30T12:00:00Z", "valid UTC"),
            ("source_sha", "main", "source SHA"),
            ("required_context_count", 999, "context count differs"),
            ("check_response_timeout_minutes", 0, "positive numeric"),
            ("queue_enforcement", "unknown", "explicit queue_enforcement"),
            ("required_status_checks", [], "observed required contexts"),
        ]
        for key, value, reason in mutations:
            with self.subTest(key=key):
                record = observation(self.text)
                record[key] = value
                self.rejects(with_observation(self.text, record), reason)

    def test_duplicate_json_key_refuses(self) -> None:
        self.rejects(self.text.replace('"complete_effective_protection": false',
                                       '"complete_effective_protection": true, '
                                       '"complete_effective_protection": false'),
                     "duplicate observation member")

    def test_app_binding_and_duplicate_context_refuse(self) -> None:
        record = observation(self.text)
        record["required_status_checks"][0]["integration_id"] = "15368"
        self.rejects(with_observation(self.text, record), "App bindings")
        record = observation(self.text)
        record["required_status_checks"][1] = copy.deepcopy(record["required_status_checks"][0])
        self.rejects(with_observation(self.text, record), "duplicate observed context")

    def test_observed_unbound_app_is_explicit_not_missing(self) -> None:
        record = observation(self.text)
        record["required_status_checks"][0]["integration_id"] = None
        validate(with_observation(self.text, record))
        del record["required_status_checks"][0]["integration_id"]
        self.rejects(with_observation(self.text, record), "App bindings")

    def installed_document(self) -> str:
        record = observation(self.text)
        record.update(complete_effective_protection=True, unavailable_reads=[],
                      main_enforcement="active", queue_enforcement="active",
                      required_context_count=1, required_status_checks=[
                          {"context": "Perl LSP CI Result", "integration_id": 15368}
                      ])
        text = with_observation(self.text, record)
        text = text.replace("Replacement status: **planned**.",
                            "Replacement status: **installed**.")
        text = text.replace("- [ ] <!--precondition:", "- [x] <!--precondition:")
        text = text.replace(
            "Native acceptance: NOT_PROVEN.",
            "Native acceptance: https://github.com/EffortlessMetrics/perl-lsp-swarm/"
            "issues/10065#issuecomment-1.",
        )
        return text.replace("Accepted source: NOT_PROVEN.",
                            "Accepted source: " + record["source_sha"] + ".")

    def test_installed_retains_independent_required_contexts(self) -> None:
        text = self.installed_document()
        record = observation(text)
        record["required_status_checks"].extend([
            {"context": "Independent Security Result", "integration_id": 321},
            {"context": "Independent Legacy Result", "integration_id": None},
        ])
        record["required_context_count"] = len(record["required_status_checks"])
        validate(with_observation(text, record))

    def test_installed_result_requires_the_expected_app(self) -> None:
        text = self.installed_document()
        for binding in (None, 321):
            with self.subTest(binding=binding):
                record = observation(text)
                record["required_status_checks"][0]["integration_id"] = binding
                self.rejects(with_observation(text, record), "without the desired required result")
        record = observation(text)
        record["required_status_checks"][0]["context"] = "An unrelated passing check"
        self.rejects(with_observation(text, record), "without the desired required result")

    def test_installed_cannot_retain_replaced_contexts(self) -> None:
        text = self.installed_document()
        # Keep the independent expected population here so deleting a name from
        # the production retirement set cannot also delete its negative control.
        for name in ("Compile All Targets (bit-rot guard)", "Conflict marker check",
                     "Perl LSP Rust Small Result", "ripr+ New Gap Gate"):
            with self.subTest(context=name):
                record = observation(text)
                record["required_status_checks"].append({"context": name, "integration_id": 15368})
                record["required_context_count"] += 1
                self.rejects(with_observation(text, record), "retired required context")

    def test_unavailable_read_cannot_be_called_complete(self) -> None:
        record = observation(self.text)
        record["complete_effective_protection"] = True
        self.rejects(with_observation(self.text, record), "contradict")

    def test_installed_requires_complete_protection_and_canary(self) -> None:
        installed = self.text.replace("Replacement status: **planned**.",
                                      "Replacement status: **installed**.")
        self.rejects(installed, "without complete protection")
        record = observation(self.text)
        record.update(complete_effective_protection=True, unavailable_reads=[])
        installed = with_observation(installed, record)
        self.rejects(installed, "incomplete replacement proof")
        installed = installed.replace("- [ ] <!--precondition:", "- [x] <!--precondition:")
        self.rejects(installed, "without the desired required result")
        record.update(required_context_count=1, required_status_checks=[
            {"context": "Perl LSP CI Result", "integration_id": 15368}
        ])
        installed = with_observation(installed, record)
        self.rejects(installed, "without one native acceptance receipt")
        installed = installed.replace(
            "Native acceptance: NOT_PROVEN.",
            "Native acceptance: https://github.com/EffortlessMetrics/perl-lsp-swarm/"
            "issues/10065#issuecomment-1.",
        )
        self.rejects(installed, "accepted source differs")
        installed = installed.replace("Accepted source: NOT_PROVEN.",
                                      "Accepted source: " + record["source_sha"] + ".")
        validate(installed)
        record["queue_enforcement"] = "disabled"
        self.rejects(with_observation(installed, record), "without active native queue")

    def test_planned_cannot_claim_current_canary(self) -> None:
        self.rejects(self.text.replace("- [ ] <!--precondition:negative-g-->",
                                       "- [x] <!--precondition:negative-g-->"),
                     "planned replacement claims completed canary")

    def test_missing_or_duplicate_status_refuses(self) -> None:
        self.rejects(self.text.replace("Replacement status: **planned**.", ""),
                     "one replacement status")
        self.rejects(self.text + "\nReplacement status: **planned**.",
                     "one replacement status")

    def test_duplicate_or_stale_acceptance_refuses(self) -> None:
        self.rejects(self.text.replace("Native acceptance: NOT_PROVEN.",
                                       "Native acceptance: NOT_PROVEN.\n"
                                       "Native acceptance: NOT_PROVEN."),
                     "record one current")
        self.rejects(self.text.replace("Accepted source: NOT_PROVEN.",
                                       "Accepted source: " + "a" * 40 + "."),
                     "stale current acceptance")

    def test_desired_phase_and_rollback_contracts_remain(self) -> None:
        for old, reason in [
            ("Admission is not product qualification", "desired-result contract"),
            ("fake success aliases", "desired-result contract"),
            ("reachable matched", "guarded rollback"),
            ("not atomic", "guarded rollback"),
        ]:
            with self.subTest(old=old):
                self.rejects(self.text.replace(old, "removed"), reason)


if __name__ == "__main__":
    unittest.main()
