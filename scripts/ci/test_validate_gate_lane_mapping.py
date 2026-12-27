#!/usr/bin/env python3
"""Focused tests for scripts/ci/validate_gate_lane_mapping.py."""

from __future__ import annotations

import io
import json
import re
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path


_HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(_HERE))

from validate_gate_lane_mapping import (  # noqa: E402
    SCHEMA_VERSION,
    derive_gate_lanes,
    main,
    read_yaml_gate_specs,
)

_REPO = _HERE.parents[1]


class ValidateGateLaneMappingTests(unittest.TestCase):
    @staticmethod
    def repo_gate_lanes() -> dict[str, list[str]]:
        """Gate -> lanes as the repository's gate-policy.yaml declares them."""
        return derive_gate_lanes(read_yaml_gate_specs(_REPO / ".ci/gate-policy.yaml"))

    def run_validator(
        self,
        gate_policy_text: str,
        lanes_text: str,
        *,
        strict: bool,
        json_out: bool = False,
        workflow_text: str | None = None,
        workflow_texts: dict[str, str] | None = None,
        execution_text: str | None = None,
    ) -> tuple[int, str, dict[str, object] | None]:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            gate_policy = root / "gate-policy.yaml"
            lanes = root / "ci-lanes.toml"
            report = root / "reports" / "gate-lane-mapping.json"
            gate_policy.write_text(gate_policy_text, encoding="utf-8")
            lanes.write_text(lanes_text, encoding="utf-8")
            if workflow_text is None:
                names = re.findall(r"^\s*- name:\s*([a-z][a-z0-9_]*)", gate_policy_text, re.M)
                workflow_text = "jobs:\n  test:\n    gates: " + " ".join(names) + "\n"
            workflows = {"ci.yml": workflow_text}
            workflows.update(workflow_texts or {})
            workflow_paths = []
            for name, contents in workflows.items():
                workflow_path = root / name
                workflow_path.parent.mkdir(parents=True, exist_ok=True)
                workflow_path.write_text(contents, encoding="utf-8")
                workflow_paths.append(workflow_path)

            execution = root / "gate-shard-execution.json"
            if execution_text is not None:
                execution.write_text(execution_text, encoding="utf-8")

            old_argv = sys.argv
            try:
                sys.argv = [
                    "validate_gate_lane_mapping.py",
                    "--gate-policy",
                    str(gate_policy),
                    "--lanes",
                    str(lanes),
                ]
                if execution_text is not None:
                    sys.argv.extend(["--execution", str(execution)])
                for workflow_path in sorted(workflow_paths):
                    sys.argv.extend(["--workflow", str(workflow_path)])
                if strict:
                    sys.argv.append("--strict")
                if json_out:
                    sys.argv.extend(["--json-out", str(report)])
                stdout = io.StringIO()
                with redirect_stdout(stdout):
                    status = main()
            finally:
                sys.argv = old_argv

            report_json = json.loads(report.read_text(encoding="utf-8")) if json_out else None

        return status, stdout.getvalue(), report_json

    def test_json_out_report_includes_schema_version(self) -> None:
        status, _, report = self.run_validator(
            """
gates:
  - name: fmt
    lanes: [pr_smoke]
""",
            """
[lane.pr_smoke]
""",
            strict=False,
            json_out=True,
        )

        self.assertEqual(0, status)
        assert report is not None
        self.assertEqual("gate_lane_mapping.v1", SCHEMA_VERSION)
        self.assertEqual(SCHEMA_VERSION, report["schema_version"])
        self.assertTrue(json.dumps(report).startswith('{"schema_version":'))

    def test_strict_passes_when_every_gate_maps_to_existing_lane(self) -> None:
        status, output, report = self.run_validator(
            """
gates:
  - name: fmt
    lanes: [pr_smoke]
  - name: docs_build
    lanes: [docs_gate]
""",
            """
[lane.pr_smoke]
[lane.docs_gate]
""",
            strict=True,
            json_out=True,
        )

        self.assertEqual(0, status)
        self.assertIn("Gates in", output)
        self.assertIn("Mapped: 2", output)
        self.assertIn("Unmapped gates: 0", output)
        self.assertIsNotNone(report)
        assert report is not None
        self.assertEqual(2, report["gate_count"])
        self.assertEqual([], report["unmapped_gates"])
        self.assertEqual([], report["missing_lanes"])

    def test_strict_rejects_a_doc_row_left_after_gate_removal(self) -> None:
        repo = _HERE.parents[1]
        gate_policy = Path(".ci/gate-policy.yaml")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for path in (
                gate_policy,
                Path(".ci/gate-shard-execution.json"),
                Path("policy/ci-lanes.toml"),
                Path("docs/ci/gate-policy-economics.md"),
            ):
                target = root / path
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes((repo / path).read_bytes())

            command = [sys.executable, str(_HERE / "validate_gate_lane_mapping.py"), "--strict"]
            valid = subprocess.run(command, cwd=root, capture_output=True, text=True)
            self.assertEqual(0, valid.returncode, valid.stdout + valid.stderr)

            policy = root / gate_policy
            without_gate, removed = re.subn(
                r"(?ms)^  - name: whitespace_check\n.*?(?=^  - name: )",
                "",
                policy.read_text(encoding="utf-8"),
            )
            self.assertEqual(1, removed)
            policy.write_text(without_gate, encoding="utf-8")

            stale = subprocess.run(command, cwd=root, capture_output=True, text=True)
            self.assertEqual(1, stale.returncode, stale.stdout + stale.stderr)
            # With no second copy of the mapping, the removal surfaces as the
            # doc still listing a gate the policy no longer assigns to a lane.
            self.assertIn("lists `whitespace_check`", stale.stdout)
            self.assertIn("gate-policy.yaml", stale.stdout)

    def test_must_context_check_maps_to_merge_gate_shards(self) -> None:
        status, output, report = self.run_validator(
            """
gates:
  - name: must_context_check
    lanes: [merge_gate_shards]
    tier: merge_gate
    required: false
""",
            """
[lane.merge_gate_shards]
""",
            strict=True,
            json_out=True,
        )

        self.assertEqual(0, status)
        self.assertIn("Unmapped gates: 0", output)
        assert report is not None
        self.assertEqual([], report["unmapped_gates"])
        self.assertEqual(
            [{"gate": "must_context_check", "lanes": ["merge_gate_shards"]}],
            report["mapped"],
        )
        self.assertEqual(["merge_gate_shards"], self.repo_gate_lanes()["must_context_check"])

    def test_docs_agents_contract_workflows_maps_to_merge_gate_shards(self) -> None:
        status, output, report = self.run_validator(
            """
gates:
  - name: docs_agents_contract_workflows
    lanes: [merge_gate_shards]
    tier: merge_gate
    required: true
""",
            """
[lane.merge_gate_shards]
""",
            strict=True,
            json_out=True,
        )

        self.assertEqual(0, status)
        self.assertIn("Unmapped gates: 0", output)
        assert report is not None
        self.assertEqual([], report["unmapped_gates"])
        self.assertEqual(
            [{"gate": "docs_agents_contract_workflows", "lanes": ["merge_gate_shards"]}],
            report["mapped"],
        )
        self.assertEqual(
            ["merge_gate_shards"],
            self.repo_gate_lanes()["docs_agents_contract_workflows"],
        )

    def test_strict_fails_when_required_gate_has_no_workflow_path(self) -> None:
        status, output, report = self.run_validator(
            """
gates:
  - name: fmt
    lanes: [pr_smoke]
    tier: pr_fast
    required: true
  - name: docs_build
    lanes: [docs_gate]
    tier: merge_gate
    required: true
""",
            """
[lane.pr_smoke]
[lane.docs_gate]
""",
            strict=True,
            json_out=True,
            workflow_text="""
jobs:
  test:
    run: cargo xtask gates --tier pr_fast
""",
        )

        self.assertEqual(1, status)
        self.assertIn("Required unreachable gates: 1", output)
        self.assertIn("  - docs_build", output)
        assert report is not None
        self.assertEqual(["docs_build"], report["required_unreachable_gates"])

    def test_strict_accepts_required_gate_reachable_in_second_workflow(self) -> None:
        status, output, report = self.run_validator(
            """
gates:
  - name: docs_build
    lanes: [docs_gate]
    tier: merge_gate
    required: true
""",
            """
[lane.docs_gate]
""",
            strict=True,
            json_out=True,
            workflow_text="""
jobs:
  test:
    run: echo no release gates here
""",
            workflow_texts={
                "release.yml": """
jobs:
  release:
    gates: docs_build
"""
            },
        )

        self.assertEqual(0, status)
        self.assertIn("Required unreachable gates: 0", output)
        assert report is not None
        self.assertEqual([], report["required_unreachable_gates"])

    def test_strict_finds_tier_gate_inside_block_scalar_run_step(self) -> None:
        status, output, report = self.run_validator(
            """
gates:
  - name: fmt
    lanes: [pr_smoke]
    tier: pr_fast
    required: true
  - name: docs_build
    lanes: [docs_gate]
    tier: merge_gate
    required: true
""",
            """
[lane.pr_smoke]
[lane.docs_gate]
""",
            strict=True,
            json_out=True,
            workflow_text="""
jobs:
  test:
    steps:
      - name: Run PR-fast
        run: |
          set +e
          cargo xtask gates --tier pr-fast --base origin/main
""",
        )

        self.assertEqual(1, status)
        self.assertIn("Required unreachable gates: 1", output)
        self.assertIn("  - docs_build", output)
        self.assertNotIn("  - fmt", output)
        assert report is not None
        self.assertEqual(["docs_build"], report["required_unreachable_gates"])

    def test_strict_ignores_gate_like_strings_in_workflow_metadata(self) -> None:
        status, output, report = self.run_validator(
            """
gates:
  - name: docs_build
    lanes: [docs_gate]
    tier: merge_gate
    required: true
  - name: common_corpus_clean
    lanes: [merge_gate_shards]
    tier: merge_gate
    required: true
""",
            """
[lane.docs_gate]
[lane.merge_gate_shards]
""",
            strict=True,
            json_out=True,
            workflow_text="""
name: "gates --tier merge_gate"
jobs:
  test:
    env:
      NOTE: "gates --gate common_corpus_clean"
    run: echo hello
""",
        )

        self.assertEqual(1, status)
        self.assertIn("Required unreachable gates: 2", output)
        self.assertIn("  - docs_build", output)
        self.assertIn("  - common_corpus_clean", output)
        assert report is not None
        self.assertEqual(
            ["common_corpus_clean", "docs_build"],
            report["required_unreachable_gates"],
        )

    def test_strict_fails_on_unmapped_gate_and_missing_lane_reference(self) -> None:
        status, output, report = self.run_validator(
            """
gates:
  - name: check_conflict_markers
    lanes: [conflict_markers]
  - name: new_quality_gate
""",
            """
[lane.pr_smoke]
""",
            strict=True,
            json_out=True,
        )

        self.assertEqual(1, status)
        self.assertIn("Unmapped gates: 1", output)
        self.assertIn("  - new_quality_gate", output)
        self.assertIn("Mapped to non-existent lanes: 1", output)
        self.assertIn(
            "  - check_conflict_markers -> conflict_markers  (lane not in ci-lanes.toml)",
            output,
        )
        self.assertIsNotNone(report)
        assert report is not None
        self.assertEqual(["new_quality_gate"], report["unmapped_gates"])
        self.assertEqual(
            [{"gate": "check_conflict_markers", "lane": "conflict_markers"}],
            report["missing_lanes"],
        )

    def test_non_strict_reports_mismatch_without_failing(self) -> None:
        status, output, _ = self.run_validator(
            """
gates:
  - name: check_conflict_markers
    lanes: [conflict_markers]
  - name: release_history
    lanes: [pr_smoke]
""",
            """
[lane.pr_smoke]
""",
            strict=False,
        )

        self.assertEqual(0, status)
        self.assertIn("Mapped: 2", output)
        self.assertIn("Mapped to non-existent lanes: 1", output)
        self.assertIn("check_conflict_markers -> conflict_markers", output)

    def test_derived_mapping_is_the_policy_declaration_not_a_second_copy(self) -> None:
        derived = self.repo_gate_lanes()
        policy_names = re.findall(
            r"^  - name: ([a-z][a-z0-9_]*)$",
            (_REPO / ".ci/gate-policy.yaml").read_text(encoding="utf-8"),
            re.M,
        )
        self.assertEqual(sorted(policy_names), sorted(derived))
        self.assertEqual(["pr_smoke", "merge_gate_shards"], derived["serial_test_ratchet"])
        validator_source = (_HERE / "validate_gate_lane_mapping.py").read_text(encoding="utf-8")
        self.assertNotIn("GATE_TO_LANE_MAP", validator_source.split('"""', 2)[2])

    def test_strict_fails_when_gate_has_no_lane_field(self) -> None:
        status, output, report = self.run_validator(
            """
gates:
  - name: fmt
    lanes: [pr_smoke]
  - name: docs_build
""",
            "[lane.pr_smoke]\n[lane.docs_gate]\n",
            strict=True,
            json_out=True,
        )

        self.assertEqual(1, status)
        self.assertIn("Unmapped gates: 1", output)
        self.assertIn("  - docs_build", output)
        assert report is not None
        self.assertEqual(["docs_build"], report["unmapped_gates"])

    def test_strict_fails_when_a_gate_declares_lanes_twice(self) -> None:
        # A YAML parser rejects the duplicate key; the scanner must not keep
        # the last value and pass.
        status, output, report = self.run_validator(
            """
gates:
  - name: fmt
    lanes: [pr_smoke]
    lanes: [docs_gate]
""",
            "[lane.pr_smoke]\n[lane.docs_gate]\n",
            strict=True,
            json_out=True,
        )

        self.assertEqual(1, status)
        self.assertIn("  - fmt", output)
        assert report is not None
        self.assertEqual(["fmt"], report["unmapped_gates"])

    def test_strict_fails_when_lane_field_is_not_a_flow_list(self) -> None:
        status, output, _ = self.run_validator(
            """
gates:
  - name: fmt
    lanes: pr_smoke
""",
            "[lane.pr_smoke]\n",
            strict=True,
        )

        self.assertEqual(1, status)
        self.assertIn("Unmapped gates: 1", output)

    def test_explicit_empty_lane_list_is_an_explicit_not_mapped_declaration(self) -> None:
        status, output, _ = self.run_validator(
            """
gates:
  - name: fmt
    lanes: []
""",
            "[lane.pr_smoke]\n",
            strict=True,
        )

        self.assertEqual(0, status)
        self.assertIn("Unmapped gates: 0", output)

    def test_strict_fails_on_unknown_lane_in_a_multi_lane_list(self) -> None:
        status, output, report = self.run_validator(
            """
gates:
  - name: fmt
    lanes: [pr_smoke, not_a_lane]
""",
            "[lane.pr_smoke]\n",
            strict=True,
            json_out=True,
        )

        self.assertEqual(1, status)
        self.assertIn("  - fmt -> not_a_lane  (lane not in ci-lanes.toml)", output)
        assert report is not None
        self.assertEqual([{"gate": "fmt", "lane": "not_a_lane"}], report["missing_lanes"])

    def test_strict_fails_on_duplicate_gate_names(self) -> None:
        status, output, report = self.run_validator(
            """
gates:
  - name: fmt
    lanes: [pr_smoke]
  - name: fmt
    lanes: [pr_smoke]
""",
            "[lane.pr_smoke]\n",
            strict=True,
            json_out=True,
        )

        self.assertEqual(1, status)
        self.assertIn("Duplicate gate names: 1", output)
        assert report is not None
        self.assertEqual(["fmt"], report["duplicate_gates"])

    def test_strict_fails_when_execution_policy_names_a_gate_absent_from_policy(self) -> None:
        policy = """
gates:
  - name: fmt
    lanes: [pr_smoke]
  - name: docs_build
    lanes: [docs_gate]
"""
        lanes = "[lane.pr_smoke]\n[lane.docs_gate]\n"
        good = json.dumps(
            {"gates": {"docs_build": {"requires": ["fmt"], "on_dependency_failure": "x"}}}
        )
        status, output, _ = self.run_validator(policy, lanes, strict=True, execution_text=good)
        self.assertEqual(0, status)
        self.assertIn("Execution-policy gates absent from", output)

        bad_key = json.dumps({"gates": {"ghost_gate": {"requires": []}}})
        status, output, report = self.run_validator(
            policy, lanes, strict=True, json_out=True, execution_text=bad_key
        )
        self.assertEqual(1, status)
        self.assertIn("ghost_gate (named at gates.ghost_gate)", output)
        assert report is not None
        self.assertEqual(1, len(report["execution_policy_problems"]))

        bad_requires = json.dumps({"gates": {"fmt": {"requires": ["ghost_dep"]}}})
        status, output, _ = self.run_validator(
            policy, lanes, strict=True, execution_text=bad_requires
        )
        self.assertEqual(1, status)
        self.assertIn("ghost_dep (named at gates.fmt.requires)", output)

    def test_execution_policy_dependencies_never_supply_lanes(self) -> None:
        # A gate present in the execution policy but with no lane field in the
        # gate policy stays unmapped: dependency data is not lane data.
        status, output, _ = self.run_validator(
            """
gates:
  - name: fmt
""",
            "[lane.pr_smoke]\n",
            strict=True,
            execution_text=json.dumps({"gates": {"fmt": {"requires": []}}}),
        )
        self.assertEqual(1, status)
        self.assertIn("Unmapped gates: 1", output)

    def test_repository_execution_policy_names_only_policy_gates(self) -> None:
        command = [
            sys.executable,
            "-I",
            str(_HERE / "validate_gate_lane_mapping.py"),
            "--strict",
        ]
        result = subprocess.run(command, cwd=_REPO, capture_output=True, text=True)
        self.assertEqual(0, result.returncode, result.stdout + result.stderr)
        self.assertIn("Execution-policy gates absent from .ci/gate-policy.yaml: 0", result.stdout)


if __name__ == "__main__":
    unittest.main()
