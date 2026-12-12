#!/usr/bin/env python3

from __future__ import annotations

import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

MODULE_PATH = Path(__file__).with_name("run_parser_integration.py")
SPEC = importlib.util.spec_from_file_location("run_parser_integration", MODULE_PATH)
if SPEC is None or SPEC.loader is None:
    raise RuntimeError(f"cannot load {MODULE_PATH}")
runner = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = runner
SPEC.loader.exec_module(runner)


class ParserIntegrationRunnerTests(unittest.TestCase):
    def write_json(self, payload: object) -> Path:
        temp = tempfile.NamedTemporaryFile(
            mode="w",
            suffix=".json",
            delete=False,
            encoding="utf-8",
        )
        with temp:
            json.dump(payload, temp)
        self.addCleanup(lambda: Path(temp.name).unlink(missing_ok=True))
        return Path(temp.name)

    @staticmethod
    def target(
        proof_id: str = "parser.example",
        *,
        package: str = "perl-parser",
        target: str = "semantic_smoke_tests",
        features: list[str] | None = None,
        cargo_args: list[str] | None = None,
        test_args: list[str] | None = None,
    ) -> dict[str, object]:
        return {
            "id": proof_id,
            "package": package,
            "target": target,
            "features": [] if features is None else features,
            "no_default_features": False,
            "cargo_args": [] if cargo_args is None else cargo_args,
            "test_args": ["--test-threads=4"] if test_args is None else test_args,
            "owner": "#6107",
            "reason": "Exercise one bounded parser integration proof.",
            "disposition": "execute",
            "boundedness": "focused",
        }

    def manifest(self, targets: list[dict[str, object]]) -> Path:
        return self.write_json(
            {"schema_version": runner.MANIFEST_SCHEMA_VERSION, "targets": targets}
        )

    def authority_root(self) -> tuple[Path, Path, Path, Path]:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        manifest = root / ".ci/parser-integration-targets.json"
        lock = root / ".ci/parser-integration-targets.lock.json"
        receipt = root / "target/receipts/parser-integration.json"
        manifest.parent.mkdir(parents=True)
        manifest.write_text(
            json.dumps(
                {
                    "schema_version": runner.MANIFEST_SCHEMA_VERSION,
                    "targets": [self.target()],
                }
            ),
            encoding="utf-8",
        )
        plans = runner.load_targets(manifest)
        lock.write_text(
            json.dumps(runner.lock_payload(plans)),
            encoding="utf-8",
        )
        return root, manifest, lock, receipt

    def main_args(
        self,
        root: Path,
        manifest: Path,
        lock: Path,
        receipt: Path,
    ) -> list[str]:
        return [
            "--root",
            str(root),
            "--manifest",
            str(manifest),
            "--lock",
            str(lock),
            "--receipt",
            str(receipt),
        ]

    def test_feature_gated_target_builds_one_manifest_owned_command(self) -> None:
        plan = runner.TargetPlan(
            proof_id="parser.incremental.integration",
            package="perl-parser",
            target="incremental_integration_test",
            features=("incremental",),
            no_default_features=False,
            cargo_args=(),
            test_args=("--test-threads=4",),
            owner="#2327",
            reason="Execute the feature-gated suite.",
            disposition="execute",
            boundedness="focused",
        )

        command = runner.cargo_command(plan)

        self.assertEqual(
            command,
            [
                "cargo",
                "test",
                "--locked",
                "--package",
                "perl-parser",
                "--features",
                "incremental",
                "--test",
                "incremental_integration_test",
                "--",
                "--test-threads=4",
            ],
        )

    def test_manifest_rejects_unknown_and_missing_fields(self) -> None:
        unknown = self.target()
        unknown["surprise"] = True
        with self.assertRaisesRegex(ValueError, "unknown fields"):
            runner.load_targets(self.manifest([unknown]))

        missing = self.target()
        del missing["reason"]
        with self.assertRaisesRegex(ValueError, "missing fields"):
            runner.load_targets(self.manifest([missing]))

    def test_manifest_rejects_empty_fields_and_invalid_owner(self) -> None:
        empty = self.target()
        empty["target"] = ""
        with self.assertRaisesRegex(ValueError, "non-empty string"):
            runner.load_targets(self.manifest([empty]))

        invalid_owner = self.target()
        invalid_owner["owner"] = "parser"
        with self.assertRaisesRegex(ValueError, "GitHub issue reference"):
            runner.load_targets(self.manifest([invalid_owner]))

    def test_manifest_rejects_duplicate_proof_id(self) -> None:
        with self.assertRaisesRegex(ValueError, "duplicate parser integration proof id"):
            runner.load_targets(
                self.manifest(
                    [
                        self.target(),
                        self.target(target="incremental_integration_test"),
                    ]
                )
            )

    def test_manifest_rejects_duplicate_invocation_under_another_id(self) -> None:
        with self.assertRaisesRegex(ValueError, "duplicate parser integration invocation"):
            runner.load_targets(
                self.manifest(
                    [
                        self.target("parser.one"),
                        self.target("parser.two"),
                    ]
                )
            )

    def test_manifest_rejects_feature_order_and_selector_overrides(self) -> None:
        unsorted = self.target(features=["workspace", "incremental"])
        with self.assertRaisesRegex(ValueError, "unique and sorted"):
            runner.load_targets(self.manifest([unsorted]))

        overrides = (
            "--test",
            "--test=other_target",
            "--package=other",
            "-p=other",
            "--features=extra",
            "--manifest-path=other/Cargo.toml",
            "--tests",
            "--all-targets",
            "--no-run",
        )
        for argument in overrides:
            with self.subTest(argument=argument):
                with self.assertRaisesRegex(
                    ValueError,
                    "override manifest-owned invocation identity",
                ):
                    runner.load_targets(
                        self.manifest([self.target(cargo_args=[argument])])
                    )

    def test_lock_rejects_deleted_proof_even_when_unrelated_row_is_added(self) -> None:
        accepted = runner.load_targets(
            self.manifest(
                [
                    self.target("parser.one", target="semantic_smoke_tests"),
                    self.target(
                        "parser.two",
                        target="incremental_parser_accuracy",
                        features=["incremental"],
                    ),
                ]
            )
        )
        lock = {
            plan.proof_id: runner.invocation_digest(plan)
            for plan in accepted
        }
        changed = runner.load_targets(
            self.manifest(
                [
                    self.target(
                        "parser.two",
                        target="incremental_parser_accuracy",
                        features=["incremental"],
                    ),
                    self.target(
                        "parser.replacement",
                        target="error_recovery_regression",
                    ),
                ]
            )
        )

        with self.assertRaisesRegex(ValueError, "missing=parser.one"):
            runner.validate_lock(changed, lock)

    def test_lock_rejects_behavior_bearing_feature_change(self) -> None:
        original = runner.load_targets(
            self.manifest(
                [
                    self.target(
                        "parser.incremental",
                        target="incremental_integration_test",
                        features=["incremental"],
                    )
                ]
            )
        )
        lock = {
            plan.proof_id: runner.invocation_digest(plan)
            for plan in original
        }
        changed = runner.load_targets(
            self.manifest(
                [
                    self.target(
                        "parser.incremental",
                        target="incremental_integration_test",
                    )
                ]
            )
        )

        with self.assertRaisesRegex(ValueError, "changed=parser.incremental"):
            runner.validate_lock(changed, lock)

    def test_lock_rejects_test_argument_only_change(self) -> None:
        original = runner.load_targets(
            self.manifest(
                [self.target("parser.threads", test_args=["--test-threads=4"])]
            )
        )
        lock = {
            plan.proof_id: runner.invocation_digest(plan) for plan in original
        }
        changed = runner.load_targets(
            self.manifest(
                [self.target("parser.threads", test_args=["--test-threads=8"])]
            )
        )

        self.assertNotEqual(
            runner.invocation_digest(original[0]),
            runner.invocation_digest(changed[0]),
        )
        with self.assertRaisesRegex(ValueError, "changed=parser.threads"):
            runner.validate_lock(changed, lock)

    def test_manifest_rejects_test_filter_that_can_run_zero_tests(self) -> None:
        with self.assertRaisesRegex(ValueError, "filters can run zero tests"):
            runner.load_targets(
                self.manifest(
                    [self.target("parser.filtered", test_args=["no_such_test"])]
                )
            )

    @mock.patch.object(runner.subprocess, "run")
    def test_zero_test_filter_cannot_reach_execution(self, run: mock.Mock) -> None:
        plan = runner.TargetPlan(
            proof_id="parser.filtered",
            package="perl-parser",
            target="semantic_smoke_tests",
            features=(),
            no_default_features=False,
            cargo_args=(),
            test_args=("no_such_test",),
            owner="#6107",
            reason="Must never execute a filtering proof.",
            disposition="execute",
            boundedness="focused",
        )

        with self.assertRaisesRegex(ValueError, "filters can run zero tests"):
            runner.execute_plans([plan])
        run.assert_not_called()

    def test_lock_payload_is_deterministic_by_proof_id(self) -> None:
        plans = runner.load_targets(
            self.manifest(
                [
                    self.target("parser.z", target="semantic_smoke_tests"),
                    self.target("parser.a", target="error_recovery_regression"),
                ]
            )
        )

        payload = runner.lock_payload(plans)

        self.assertEqual(
            [row["id"] for row in payload["proofs"]],
            ["parser.a", "parser.z"],
        )

    @mock.patch.object(runner.subprocess, "run")
    def test_diagnostic_mode_runs_complete_denominator_after_failure(
        self,
        run: mock.Mock,
    ) -> None:
        run.side_effect = [
            subprocess.CompletedProcess(["cargo"], 9),
            subprocess.CompletedProcess(["cargo"], 0),
        ]
        plans = runner.load_targets(
            self.manifest(
                [
                    self.target("parser.first", target="semantic_smoke_tests"),
                    self.target("parser.second", target="error_recovery_regression"),
                ]
            )
        )

        returncode, results = runner.execute_plans(plans, execution_mode="diagnostic")

        self.assertEqual(returncode, 9)
        self.assertEqual(run.call_count, 2)
        self.assertEqual(
            [item["result"] for item in results],
            ["failed", "passed"],
        )

    @mock.patch.object(runner.subprocess, "run")
    def test_qualification_stops_before_second_command_after_failure(
        self, run: mock.Mock,
    ) -> None:
        run.side_effect = [
            subprocess.CompletedProcess(["cargo"], 101),
            subprocess.CompletedProcess(["cargo"], 0),
        ]
        plans = runner.load_targets(self.manifest([
            self.target("parser.first", target="semantic_smoke_tests"),
            self.target("parser.second", target="error_recovery_regression"),
        ]))

        returncode, results = runner.execute_plans(plans)

        self.assertEqual(returncode, 101)
        self.assertEqual(run.call_count, 1, "rejected qualification started another command")
        self.assertEqual([row["id"] for row in results], [plan.proof_id for plan in plans])
        self.assertEqual([row["result"] for row in results], ["failed", "unattempted"])
        self.assertIsNone(results[1]["returncode"])
        self.assertEqual(results[1]["stopped_after"], "parser.first")

    @mock.patch.object(runner.subprocess, "run")
    def test_qualification_preserves_success_before_rejection(
        self, run: mock.Mock,
    ) -> None:
        run.side_effect = [
            subprocess.CompletedProcess(["cargo"], 0),
            subprocess.CompletedProcess(["cargo"], 9),
        ]
        plans = runner.load_targets(self.manifest([
            self.target("parser.first", target="one"),
            self.target("parser.second", target="two"),
            self.target("parser.third", target="three"),
        ]))

        returncode, results = runner.execute_plans(plans)

        self.assertEqual(returncode, 9)
        self.assertEqual(run.call_count, 2)
        self.assertEqual([row["result"] for row in results], ["passed", "failed", "unattempted"])
        payload = runner.receipt_payload(
            plans, results, manifest_sha256="a" * 64, lock_sha256="b" * 64,
        )
        self.assertEqual(payload["planned"], 3)
        self.assertEqual(payload["executed"], 2)
        self.assertEqual(payload["passed"], 1)
        self.assertEqual(payload["failed"], 1)
        self.assertEqual(payload["unattempted"], 1)

    @mock.patch.object(runner.subprocess, "run")
    def test_qualification_success_executes_all_selected_commands(
        self, run: mock.Mock,
    ) -> None:
        run.return_value = subprocess.CompletedProcess(["cargo"], 0)
        plans = runner.load_targets(self.manifest([
            self.target("parser.first", target="one"),
            self.target("parser.second", target="two"),
        ]))

        returncode, results = runner.execute_plans(plans)

        self.assertEqual(returncode, 0)
        self.assertEqual(run.call_count, 2)
        self.assertEqual([row["result"] for row in results], ["passed", "passed"])
        payload = runner.receipt_payload(
            plans, results, manifest_sha256="a" * 64, lock_sha256="b" * 64,
        )
        self.assertEqual(payload["schema_version"], 1)
        self.assertEqual(payload["planned"], 2)
        self.assertEqual(payload["executed"], 2)
        self.assertEqual(payload["passed"], 2)
        self.assertEqual(payload["failed"], 0)
        self.assertEqual(payload["unattempted"], 0)

    @mock.patch.object(runner.subprocess, "run")
    def test_invalid_execution_mode_refuses_before_any_command(
        self, run: mock.Mock,
    ) -> None:
        plans = runner.load_targets(self.manifest([self.target()]))
        with self.assertRaisesRegex(ValueError, "execution mode"):
            runner.execute_plans(plans, execution_mode="typo")
        run.assert_not_called()

    @mock.patch.object(runner.subprocess, "run")
    def test_diagnostic_mode_stops_after_a_terminated_child(
        self, run: mock.Mock,
    ) -> None:
        run.side_effect = [subprocess.CompletedProcess(["cargo"], -15)]
        plans = runner.load_targets(self.manifest([
            self.target("parser.first", target="one"),
            self.target("parser.second", target="two"),
        ]))

        returncode, results = runner.execute_plans(plans, execution_mode="diagnostic")

        self.assertEqual(returncode, -15)
        self.assertEqual(run.call_count, 1)
        self.assertEqual([row["result"] for row in results], ["failed", "unattempted"])

    def test_cli_execution_mode_is_explicit_and_recorded(self) -> None:
        for mode_args, expected_mode, expected_executed in [
            ([], "qualification", 1),
            (["--execution-mode", "diagnostic"], "diagnostic", 2),
        ]:
            with self.subTest(mode=expected_mode):
                root, manifest, lock, receipt = self.authority_root()
                manifest.write_text(json.dumps({
                    "schema_version": runner.MANIFEST_SCHEMA_VERSION,
                    "targets": [
                        self.target("parser.first", target="one"),
                        self.target("parser.second", target="two"),
                    ],
                }), encoding="utf-8")
                plans = runner.load_targets(manifest)
                lock.write_text(json.dumps(runner.lock_payload(plans)), encoding="utf-8")
                with mock.patch.object(runner, "available_targets", return_value={
                    ("perl-parser", "one"), ("perl-parser", "two"),
                }), mock.patch.object(runner.subprocess, "run", side_effect=[
                    subprocess.CompletedProcess(["cargo"], 101),
                    subprocess.CompletedProcess(["cargo"], 0),
                ]) as run:
                    code = runner.main(self.main_args(root, manifest, lock, receipt) + mode_args)

                self.assertEqual(code, 101)
                self.assertEqual(run.call_count, expected_executed)
                payload = json.loads(receipt.read_text(encoding="utf-8"))
                self.assertEqual(payload["execution_mode"], expected_mode)
                self.assertEqual(payload["planned"], 2)
                self.assertEqual(payload["executed"], expected_executed)
                self.assertEqual(payload["failed"], 1)
                self.assertEqual(payload["unattempted"], 2 - expected_executed)
                # The existing ci.yml reader validates the subject only;
                # accepting its binding must not turn this red run green.
                runner.validate_receipt_subject(root, receipt, manifest, lock)
                self.assertNotEqual(code, 0)

    def test_real_failed_child_prevents_later_qualification_process(self) -> None:
        plans = runner.load_targets(self.manifest([
            self.target("parser.first", target="one"),
            self.target("parser.second", target="two"),
        ]))
        with tempfile.TemporaryDirectory() as directory:
            marker = Path(directory) / "started.txt"

            def child_command(plan: runner.TargetPlan) -> list[str]:
                return [
                    sys.executable,
                    "-c",
                    "import pathlib,sys; "
                    "p=pathlib.Path(sys.argv[1]); "
                    "p.open('a').write(sys.argv[2]+'\\n'); "
                    "sys.exit(int(sys.argv[3]))",
                    str(marker),
                    plan.proof_id,
                    "101" if plan.proof_id == "parser.first" else "0",
                ]

            for mode, expected in [
                ("qualification", ["parser.first"]),
                ("diagnostic", ["parser.first", "parser.second"]),
            ]:
                with self.subTest(mode=mode):
                    marker.unlink(missing_ok=True)
                    with mock.patch.object(runner, "cargo_command", side_effect=child_command):
                        code, rows = runner.execute_plans(
                            plans, execution_mode=mode,
                        )
                    self.assertEqual(code, 101)
                    self.assertEqual(marker.read_text(encoding="utf-8").splitlines(), expected)
                    self.assertEqual(len(rows), len(plans))

    def test_manifest_mutation_during_execution_blocks_receipt(self) -> None:
        root, manifest, lock, receipt = self.authority_root()

        def mutate_manifest(
            plans: list[runner.TargetPlan],
            execution_root: Path,
            **execution_options: object,
        ) -> tuple[int, list[dict[str, object]]]:
            del execution_root
            manifest.write_text("{}", encoding="utf-8")
            return 0, [
                {
                    "id": plans[0].proof_id,
                    "package": plans[0].package,
                    "target": plans[0].target,
                    "invocation_sha256": runner.invocation_digest(plans[0]),
                    "returncode": 0,
                    "result": "passed",
                }
            ]

        with mock.patch.object(
            runner,
            "available_targets",
            return_value={("perl-parser", "semantic_smoke_tests")},
        ), mock.patch.object(
            runner,
            "execute_plans",
            side_effect=mutate_manifest,
        ):
            returncode = runner.main(
                self.main_args(root, manifest, lock, receipt)
            )

        self.assertEqual(returncode, 2)
        self.assertFalse(receipt.exists())

    def test_write_lock_rejects_direct_and_canonical_manifest_alias(self) -> None:
        root, manifest, _lock, receipt = self.authority_root()
        del receipt
        direct = [
            "--root",
            str(root),
            "--manifest",
            str(manifest),
            "--lock",
            str(manifest),
            "--write-lock",
        ]
        canonical_alias = manifest.parent / "subdir/../parser-integration-targets.json"
        canonical = direct.copy()
        canonical[canonical.index(str(manifest), 5)] = str(canonical_alias)

        self.assertEqual(runner.main(direct), 2)
        self.assertEqual(runner.main(canonical), 2)
        self.assertNotEqual(manifest.read_text(encoding="utf-8"), "")

    def test_receipt_rejects_authority_hardlink_alias(self) -> None:
        if not hasattr(os, "link"):
            self.skipTest("hard links are unavailable")
        root, manifest, lock, _receipt = self.authority_root()
        alias = root / "receipt.json"
        os.link(manifest, alias)

        with mock.patch.object(
            runner,
            "available_targets",
            return_value={("perl-parser", "semantic_smoke_tests")},
        ):
            returncode = runner.main(
                self.main_args(root, manifest, lock, alias)
            )

        self.assertEqual(returncode, 2)
        self.assertEqual(alias.read_bytes(), manifest.read_bytes())

    def test_receipt_rejects_symlinked_parent(self) -> None:
        if not hasattr(os, "symlink"):
            self.skipTest("symlinks are unavailable")
        root, manifest, lock, _receipt = self.authority_root()
        outside = Path(tempfile.mkdtemp())
        self.addCleanup(lambda: outside.rmdir())
        linked_parent = root / "linked"
        try:
            os.symlink(outside, linked_parent, target_is_directory=True)
        except OSError as error:
            if getattr(error, "winerror", None) == 1314:
                self.skipTest(f"symlink privilege unavailable: {error}")
            raise
        receipt = linked_parent / "receipt.json"

        with mock.patch.object(
            runner,
            "available_targets",
            return_value={("perl-parser", "semantic_smoke_tests")},
        ):
            returncode = runner.main(
                self.main_args(root, manifest, lock, receipt)
            )

        self.assertEqual(returncode, 2)
        self.assertFalse((outside / "receipt.json").exists())

    def test_authority_parent_replacement_cannot_rebind_subject_root(self) -> None:
        if not hasattr(os, "symlink"):
            self.skipTest("symlinks are unavailable")
        root, manifest, _lock, _receipt = self.authority_root()
        subject = runner.read_authority(root, manifest, "target manifest")
        outside = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, outside, ignore_errors=True)
        replacement = outside / "replacement-ci"
        replacement.mkdir()
        (replacement / manifest.name).write_bytes(manifest.read_bytes())
        original_parent = manifest.parent
        moved_parent = root / ".ci-original"
        original_parent.rename(moved_parent)
        try:
            os.symlink(replacement, original_parent, target_is_directory=True)
        except OSError as error:
            moved_parent.rename(original_parent)
            self.skipTest(f"symlink creation is unavailable: {error}")

        def restore_parent() -> None:
            if original_parent.is_symlink():
                original_parent.unlink()
            if moved_parent.exists():
                moved_parent.rename(original_parent)

        self.addCleanup(restore_parent)
        with self.assertRaisesRegex(ValueError, "symlink component"):
            runner.assert_authority_unchanged(subject)

    def test_receipt_subject_validation_rejects_missing_receipt(self) -> None:
        root, manifest, lock, receipt = self.authority_root()

        with self.assertRaisesRegex(ValueError, "cannot read parser integration receipt"):
            runner.validate_receipt_subject(root, receipt, manifest, lock)

    def test_receipt_subject_validation_rejects_stale_receipt(self) -> None:
        root, manifest, lock, receipt = self.authority_root()
        receipt.parent.mkdir(parents=True)
        receipt.write_text(
            json.dumps(
                {
                    "manifest_sha256": "0" * 64,
                    "lock_sha256": "0" * 64,
                }
            ),
            encoding="utf-8",
        )

        with self.assertRaisesRegex(ValueError, "manifest subject does not match"):
            runner.validate_receipt_subject(root, receipt, manifest, lock)

    # Origin/main proof ids immediately before #14926. This list is the
    # non-shrink / non-reorder control: a later append may follow
    # class-grammar admission, but these rows must remain present in this
    # relative order. Do not treat this as a general tests/ coverage ratchet.
    PRIOR_PARSER_INTEGRATION_PROOF_IDS = (
        "parser.ast.behavior",
        "parser.cli.continued_read_failure_stats",
        "parser.recovery.regression",
        "parser.recovery.incomplete_brace",
        "parser.hir.postfix_modifiers",
        "parser.pir.branch_body",
        "parser.pir.loop_body",
        "parser.incremental.integration",
        "parser.incremental.accuracy",
        "parser.red_black_tree_access_paths",
        "parser.red_black_tree_delete_fixup",
        "parser.semantic.smoke",
        "parser.incremental.authority",
        "parser.incremental.parse_output",
        "parser.incremental.lexer_restart",
        "parser.incremental.parse_snapshot",
        "parser.concepts.magic_token_arguments",
        "parser.concepts.magic_token_fat_arrow_pairs",
        "parser.literals.structural",
        "parser.ripr.seam_proof",
        "parser.command_line.oneliners",
    )
    CLASS_GRAMMAR_ADMISSION_ID = "parser.class_grammar.admission"
    CLASS_GRAMMAR_TARGET = "class_grammar_context"

    def class_grammar_admission_plan(
        self, plans: list[runner.TargetPlan]
    ) -> runner.TargetPlan:
        by_id = [plan for plan in plans if plan.proof_id == self.CLASS_GRAMMAR_ADMISSION_ID]
        by_target = [plan for plan in plans if plan.target == self.CLASS_GRAMMAR_TARGET]
        self.assertEqual(
            by_id,
            by_target,
            "class-grammar admission must be one id bound to class_grammar_context",
        )
        self.assertEqual(
            len(by_id),
            1,
            "class_grammar_context must be one unconditional parser_integration execute target",
        )
        return by_id[0]

    def assert_unconditional_class_grammar_identity(
        self, plan: runner.TargetPlan
    ) -> None:
        self.assertEqual(plan.package, "perl-parser-core")
        self.assertEqual(plan.features, ())
        self.assertFalse(plan.no_default_features)
        self.assertEqual(plan.cargo_args, ())
        self.assertEqual(plan.test_args, ("--test-threads=4",))
        self.assertEqual(plan.disposition, "execute")
        self.assertEqual(plan.boundedness, "focused")
        self.assertEqual(
            runner.cargo_command(plan),
            [
                "cargo",
                "test",
                "--locked",
                "--package",
                "perl-parser-core",
                "--test",
                "class_grammar_context",
                "--",
                "--test-threads=4",
            ],
        )

    def test_missing_class_grammar_row_is_not_an_unconditional_execute_target(
        self,
    ) -> None:
        """Opposite-direction control: a denominator without the row fails."""

        plans = runner.load_targets(
            self.manifest(
                [
                    self.target("parser.one", target="semantic_smoke_tests"),
                    self.target(
                        "parser.two",
                        package="perl-parser-core",
                        target="error_recovery_regression",
                    ),
                ]
            )
        )
        with self.assertRaisesRegex(
            AssertionError,
            "class_grammar_context must be one unconditional parser_integration execute target",
        ):
            self.class_grammar_admission_plan(plans)

    def test_wrong_package_class_grammar_row_is_not_admission_proof(self) -> None:
        """A present row on the wrong package is not the gated class-grammar target."""

        wrong_package = runner.load_targets(
            self.manifest(
                [
                    self.target(
                        self.CLASS_GRAMMAR_ADMISSION_ID,
                        package="perl-parser",
                        target=self.CLASS_GRAMMAR_TARGET,
                    )
                ]
            )
        )
        plan = self.class_grammar_admission_plan(wrong_package)
        with self.assertRaisesRegex(AssertionError, "perl-parser-core"):
            self.assert_unconditional_class_grammar_identity(plan)

    def test_filtered_class_grammar_row_cannot_enter_the_manifest(self) -> None:
        """A name-filter would let the gate pass without running the suite."""

        filtered = self.target(
            self.CLASS_GRAMMAR_ADMISSION_ID,
            package="perl-parser-core",
            target=self.CLASS_GRAMMAR_TARGET,
        )
        with self.assertRaisesRegex(ValueError, "filters can run zero tests"):
            runner.load_targets(
                self.manifest(
                    [
                        {
                            **filtered,
                            "test_args": [
                                "adjust_inside_a_block_class_body_is_admitted_as_a_class_member"
                            ],
                        }
                    ]
                )
            )

    def test_class_grammar_context_is_an_unconditional_execute_target(self) -> None:
        plans = runner.load_targets(runner.TARGETS_PATH)
        plan = self.class_grammar_admission_plan(plans)
        self.assert_unconditional_class_grammar_identity(plan)

    def test_class_grammar_registration_does_not_drop_or_reorder_existing_proofs(
        self,
    ) -> None:
        ids = [plan.proof_id for plan in runner.load_targets(runner.TARGETS_PATH)]
        prior_index = 0
        for proof_id in ids:
            if (
                prior_index < len(self.PRIOR_PARSER_INTEGRATION_PROOF_IDS)
                and proof_id == self.PRIOR_PARSER_INTEGRATION_PROOF_IDS[prior_index]
            ):
                prior_index += 1
        self.assertEqual(
            prior_index,
            len(self.PRIOR_PARSER_INTEGRATION_PROOF_IDS),
            "existing parser_integration proofs were removed or reordered",
        )
        self.assertIn(self.CLASS_GRAMMAR_ADMISSION_ID, ids)

    def test_checked_in_manifest_matches_exact_identity_lock(self) -> None:
        plans = runner.load_targets(runner.TARGETS_PATH)
        lock = runner.load_lock(runner.LOCK_PATH)

        runner.validate_lock(plans, lock)

        self.assertEqual(len(plans), len(lock))
        self.assertTrue(all(plan.disposition == "execute" for plan in plans))
        self.assertIn(self.CLASS_GRAMMAR_ADMISSION_ID, lock)

    def test_required_parser_gate_executes_runner_contracts_before_proofs(self) -> None:
        """A local-only pin cannot prevent a coverage removal from merging green."""
        policy = (runner.ROOT / ".ci/gate-policy.yaml").read_text(encoding="utf-8")
        gate = policy.split("  - name: parser_integration\n", 1)[1].split("\n  - name:", 1)[0]
        command = gate.split("    command:", 1)[1].split("    timeout_seconds:", 1)[0]
        self.assertEqual(
            " ".join(command.removeprefix(" >-").split()),
            "python3 scripts/ci/test_run_parser_integration.py "
            "&& python3 scripts/ci/run_parser_integration.py",
        )

    def test_hir_control_flow_is_an_unconditional_integration_target(self) -> None:
        """#6054: lib-only HIR coverage misses recovery provenance regressions."""
        plans = runner.load_targets(runner.TARGETS_PATH)
        matches = [plan for plan in plans if plan.target == "hir_control_flow_tests"]
        self.assertEqual(len(matches), 1, "HIR control-flow integration proof must execute")
        plan = matches[0]
        self.assertEqual(plan.proof_id, "parser.hir.control_flow")
        self.assertEqual(plan.disposition, "execute")
        self.assertEqual(plan.boundedness, "focused")
        self.assertEqual(
            runner.cargo_command(plan),
            [
                "cargo",
                "test",
                "--locked",
                "--package",
                "perl-parser-core",
                "--test",
                "hir_control_flow_tests",
                "--",
                "--test-threads=4",
            ],
        )


if __name__ == "__main__":
    unittest.main()
