#!/usr/bin/env python3
"""Focused cache-writer authority contract for issue #13924."""

from __future__ import annotations

import os
import re
import unittest
from pathlib import Path

REPO_ROOT = Path(os.environ.get("A3_REPO_ROOT", Path(__file__).resolve().parents[2]))
WORKFLOW = REPO_ROOT / ".github/workflows/ci.yml"
TRUSTED_SAVE = (
    "${{ github.ref == 'refs/heads/master' || github.ref == 'refs/heads/main' }}"
)
ACTION = "Swatinem/rust-cache@6323deb102c322ba6fcbdcafc7e3dddab59af2b6"
EXPECTED_EVENTS = {"pull_request", "merge_group", "push", "workflow_dispatch"}
EXPECTED_CACHES = {
    "platform-overrides": {
        "shared-key": "ci-platform-scope-${{ hashFiles('Cargo.lock') }}",
        "cache-on-failure": "true",
        "cache-all-crates": "true",
    },
    "repository-contract": {
        "shared-key": "ci-contract-${{ hashFiles('Cargo.lock') }}",
        "cache-on-failure": "true",
        "cache-all-crates": "true",
    },
    "public-api-pr": {
        "key": "public-api-${{ hashFiles('Cargo.lock') }}",
        "cache-on-failure": "true",
    },
    "semver-pr": {
        "key": "semver-${{ hashFiles('Cargo.lock') }}",
        "cache-on-failure": "true",
    },
}
# Keep admission and restoration distinct from the protected branch save rule.
# A paid PR can restore only after the router binds the complete current subject.
PR_SUBJECT = (
    "needs.draft-pr-check.outputs.legacy_execution == format('{0}:{1}:{2}:{3}:{4}', "
    "github.event.pull_request.base.sha, github.event.pull_request.head.sha, "
    "github.sha, github.run_id, github.run_attempt)"
)
ADMITTED_EVENT = f"(github.event_name != 'pull_request' || ({PR_SUBJECT}))"
CURRENT = (
    "needs.draft-pr-check.outputs.run_ci == 'true' && "
    "needs.preflight-latest-check.outputs.is_latest == 'true'"
)
EXPECTED_JOB_IF = {
    "platform-overrides": (
        "!cancelled() && needs.draft-pr-check.result == 'success' && "
        "needs.preflight-latest-check.result == 'success' && "
        "(github.event_name != 'merge_group' || needs.conflict-markers.result == 'success') "
        f"&& {ADMITTED_EVENT} && ({CURRENT})"
    ),
    "repository-contract": (
        f"{ADMITTED_EVENT} && ((github.event_name == 'pull_request' || "
        f"github.event_name == 'merge_group') && {CURRENT})"
    ),
    "public-api-pr": (
        "!cancelled() && ((github.event_name == 'push' && "
        "(github.ref == 'refs/heads/main' || github.ref == 'refs/heads/master')) || "
        f"(github.event_name == 'merge_group' && needs.conflict-markers.result == 'success' && {CURRENT}))"
    ),
    "semver-pr": (
        f"{ADMITTED_EVENT} && ((github.event_name == 'merge_group' || "
        f"github.event_name == 'pull_request') && {CURRENT})"
    ),
}
EXPECTED_STEP_IF = {
    "platform-overrides": None,
    "repository-contract": None,
    "public-api-pr": "env.RUN_API_RATCHET == 'true'",
    "semver-pr": "(github.event_name == 'pull_request' || needs.draft-pr-check.outputs.api_scope == 'true')",
}


def workflow_lines(path: Path = WORKFLOW) -> list[str]:
    """Load the governed workflow, failing when the authority surface is absent."""
    if not path.is_file():
        raise FileNotFoundError(f"ci.yml not present in governed checkout: {path}")
    return path.read_text(encoding="utf-8").splitlines()


def indented_block(lines: list[str], marker: str, indent: int) -> list[str]:
    """Return one YAML mapping entry without depending on its next sibling's name."""
    prefix = " " * indent + marker + ":"
    matches = [index for index, line in enumerate(lines) if line == prefix]
    if len(matches) != 1:
        raise AssertionError(f"expected one {marker!r} entry, found {len(matches)}")
    start = matches[0]
    end = next(
        (
            index
            for index in range(start + 1, len(lines))
            if lines[index]
            and not lines[index].startswith(" " * (indent + 1))
        ),
        len(lines),
    )
    return lines[start:end]


def scalar_field(block: list[str], name: str, indent: int) -> str | None:
    prefix = " " * indent + name + ":"
    matches = [index for index, line in enumerate(block) if line.startswith(prefix)]
    if not matches:
        return None
    if len(matches) != 1:
        raise AssertionError(f"expected at most one {name!r} field, found {len(matches)}")
    start = matches[0]
    value = block[start][len(prefix) :].strip()
    if value not in {">", ">-", "|", "|-"}:
        return value
    continuation: list[str] = []
    for line in block[start + 1 :]:
        if line.strip() and len(line) - len(line.lstrip()) <= indent:
            break
        if line.strip() and not line.lstrip().startswith("#"):
            continuation.append(line.strip())
    return " ".join(continuation)


def cache_step(
    job: list[str], expected_key: tuple[str, str]
) -> tuple[dict[str, str], dict[str, str]]:
    """Find the one pinned cache step with the expected identity in a job."""
    starts = [index for index, line in enumerate(job) if line.startswith("      - ")]
    steps = [
        job[start : starts[pos + 1] if pos + 1 < len(starts) else len(job)]
        for pos, start in enumerate(starts)
    ]
    key_name, key_value = expected_key
    matches: list[tuple[list[str], dict[str, str], dict[str, str]]] = []
    for step in steps:
        fields: dict[str, str] = {}
        unrecognized_fields: list[str] = []
        for line in step:
            parsed = re.fullmatch(r"        ([a-z-]+):\s*(.*)", line)
            if parsed:
                fields[parsed.group(1)] = parsed.group(2).split("  #", 1)[0].rstrip()
            elif (
                line.strip()
                and not line.lstrip().startswith("#")
                and len(line) - len(line.lstrip()) == 8
            ):
                unrecognized_fields.append(line)
        with_indexes = [
            index for index, line in enumerate(step) if line == "        with:"
        ]
        if len(with_indexes) > 1:
            raise AssertionError("cache step contains more than one with mapping")
        inputs: dict[str, str] = {}
        unrecognized_inputs: list[str] = []
        if with_indexes:
            for line in step[with_indexes[0] + 1 :]:
                if not line.strip() or line.lstrip().startswith("#"):
                    continue
                indentation = len(line) - len(line.lstrip())
                if indentation <= 8:
                    break
                parsed = re.fullmatch(r"          ([a-z-]+):\s*(.*)", line)
                if not parsed:
                    unrecognized_inputs.append(line)
                    continue
                inputs[parsed.group(1)] = parsed.group(2)
        if fields.get("uses") == ACTION and inputs.get(key_name) == key_value:
            if unrecognized_fields or unrecognized_inputs:
                raise AssertionError(
                    "cache step contains unrecognized YAML fields: "
                    f"{unrecognized_fields + unrecognized_inputs}"
                )
            matches.append((step, fields, inputs))
    if len(matches) != 1:
        raise AssertionError(
            f"expected one pinned cache step for {key_name}: {key_value}, found {len(matches)}"
        )
    step, fields, inputs = matches[0]
    if not inputs:
        raise AssertionError(f"cache step for {key_value} has no with mapping")
    return inputs, fields


class CacheWriterAuthorityTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.lines = workflow_lines()

    def test_exact_cache_steps_preserve_identity_restore_options_and_save_guard(
        self,
    ) -> None:
        for job_name, expected in EXPECTED_CACHES.items():
            with self.subTest(job=job_name):
                key = next(
                    (item for item in expected.items() if item[0] in {"key", "shared-key"}),
                    None,
                )
                self.assertIsNotNone(key)
                job = indented_block(self.lines, job_name, 2)
                inputs, fields = cache_step(job, key)
                self.assertEqual(
                    expected | {"save-if": TRUSTED_SAVE},
                    inputs,
                    f"{job_name} changed cache behavior",
                )
                self.assertEqual(EXPECTED_JOB_IF[job_name], scalar_field(job, "if", 4))
                self.assertEqual(EXPECTED_STEP_IF[job_name], fields.get("if"))

    def test_public_api_pr_cache_writer_rejects_pr_only_api_scope_gate(self) -> None:
        """#16815: a job-if-only push add with api_scope-gated cache steps is stale."""
        job = indented_block(self.lines, "public-api-pr", 2)
        job_if = scalar_field(job, "if", 4)
        stale_job_if = (
            "github.event_name == 'pull_request' && "
            "needs.draft-pr-check.outputs.run_ci == 'true' && "
            "needs.preflight-latest-check.outputs.is_latest == 'true'"
        )
        self.assertNotEqual(stale_job_if, job_if)
        self.assertIn("github.event_name == 'push'", job_if)
        _, fields = cache_step(
            job, ("key", EXPECTED_CACHES["public-api-pr"]["key"])
        )
        self.assertEqual("env.RUN_API_RATCHET == 'true'", fields.get("if"))
        self.assertNotEqual(
            "needs.draft-pr-check.outputs.api_scope == 'true'",
            fields.get("if"),
        )

    def test_ref_only_guard_is_bound_to_current_trigger_authority(self) -> None:
        trigger = indented_block(self.lines, "on", 0)
        events: set[str] = set()
        for line in trigger[1:]:
            if not line.strip() or line.lstrip().startswith("#"):
                continue
            if len(line) - len(line.lstrip()) != 2:
                continue
            match = re.fullmatch(r"  ([a-z_]+):.*", line)
            if not match:
                self.fail(f"unrecognized workflow trigger entry: {line!r}")
            events.add(match.group(1))
        self.assertEqual(EXPECTED_EVENTS, events)
        self.assertNotIn("pull_request_target", events)

    def test_guard_evaluates_only_default_branch_refs_as_writers(self) -> None:
        allowed_refs = set(re.findall(r"github\.ref == '([^']+)'", TRUSTED_SAVE))
        self.assertEqual({"refs/heads/main", "refs/heads/master"}, allowed_refs)
        cases = {
            "refs/heads/main": True,
            "refs/heads/master": True,
            "refs/pull/14062/merge": False,
            "refs/heads/gh-readonly-queue/main/pr-14062-deadbeef": False,
            "refs/heads/cache-experiment": False,
        }
        for ref, expected in cases.items():
            with self.subTest(ref=ref):
                self.assertEqual(expected, ref in allowed_refs)

    def test_missing_workflow_fails_closed(self) -> None:
        missing = REPO_ROOT / "definitely-missing-ci-workflow.yml"
        with self.assertRaises(FileNotFoundError):
            workflow_lines(missing)


if __name__ == "__main__":
    unittest.main()
