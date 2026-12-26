#!/usr/bin/env python3
"""Tests for rolling_installed_observation.py."""

from __future__ import annotations

import importlib.util
import json
import pathlib
import tempfile
import unittest
import zipfile
from typing import Any, Callable

MODULE_PATH = pathlib.Path(__file__).with_name("rolling_installed_observation.py")
SPEC = importlib.util.spec_from_file_location("rolling_installed_observation", MODULE_PATH)
if SPEC is None or SPEC.loader is None:
    raise RuntimeError(f"cannot load {MODULE_PATH}")
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)

SHA = "a" * 40
OTHER_SHA = "b" * 40
VSIX_SHA = "c" * 64
VERSION = "0.17.0"
DEFAULT_CANDIDATE_ID = f"rolling-{SHA}-test"
DEFAULT_ARTIFACT_SET_ID = "rolling-test-artifacts"


def write_json(path: pathlib.Path, value: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def smoke_receipt(
    server: pathlib.Path,
    *,
    repository_sha: str = SHA,
    server_hash: str | None = None,
    platform: str = "linux",
    vscode_version: str = "1.125.0",
    observed_vscode_version: str | None = "1.125.0",
    stages: dict[str, object] | None = None,
    instrument_failure: str | None = None,
) -> dict[str, object]:
    default_stages: dict[str, object] = {
        "package_creation": {"status": "pass"},
        "package_inventory": {"status": "pass", "behavior_safe": True},
        "behavioral_smoke": {"status": "pass", "candidate_bound": True},
        "activation_failure_journey": {
            "status": "pass",
            "post_host_exit_processes": [],
        },
        "crash_recovery_journey": {
            "status": "pass",
            "post_host_exit_processes": [],
        },
    }
    if stages:
        default_stages.update(stages)
    return {
        "schema_version": "vscode_current_source_smoke.v1",
        "receipt_kind": "vscode_current_source_smoke",
        "repository_sha": repository_sha,
        "platform": platform,
        "architecture": "x64",
        "vscode_version": vscode_version,
        "observed_vscode_version": observed_vscode_version,
        "server": {
            "source_sha": repository_sha,
            "path": str(server),
            "sha256": server_hash or MODULE.sha256(server),
        },
        "vsix": {"path": "deleted-after-proof.vsix", "sha256": VSIX_SHA},
        "stages": default_stages,
        "instrument_failure": instrument_failure,
        "cleanup_failure": None,
        "overall": "pass",
    }


class ObservationTest(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.temp.name)
        self.server = self.root / "perllsp"
        self.dap = self.root / "perl-dap"
        self.archive = self.root / "product-unit.zip"
        self.package("linux")

    def tearDown(self) -> None:
        self.temp.cleanup()

    def package(self, platform: str = "linux") -> None:
        header = bytearray(240)
        if platform == "linux":
            header[32:40] = (64).to_bytes(8, "little")
            header[52:58] = bytes((64, 0, 56, 0, 1, 0))
            header[:6] = b"\x7fELF\x02\x01"
            header[18:20] = (62).to_bytes(2, "little")
        else:
            header[70:72] = (1).to_bytes(2, "little")
            header[84:86] = (112).to_bytes(2, "little")
            header[88:90] = (0x20B).to_bytes(2, "little")
            header[:2] = b"MZ"
            header[60:64] = (64).to_bytes(4, "little")
            header[64:70] = b"PE\0\0\x64\x86"
        for binary in (self.server, self.dap):
            binary.write_bytes(header + binary.name.encode())
        self.assertEqual(self.invoke_package(platform), 0)

    def test_truncated_target_tables_refused(self) -> None:
        for platform, length in (("linux", 119), ("windows", 199), ("windows", 239)):
            with self.subTest(platform=platform, length=length):
                self.package(platform)
                self.dap.write_bytes(self.dap.read_bytes()[:length])
                self.archive.unlink()
                self.assertNotEqual(self.invoke_package(platform), 0)
                self.assertFalse(self.archive.exists())

    def test_wrong_target_refused(self) -> None:
        self.package("windows")
        windows_dap = self.dap.read_bytes()
        self.package("linux")
        linux_dap = self.dap.read_bytes()
        arm_dap = linux_dap[:18] + (183).to_bytes(2, "little") + linux_dap[20:]
        for platform, wrong_dap in (
            ("linux", windows_dap), ("windows", linux_dap), ("linux", arm_dap),
        ):
            with self.subTest(platform=platform, machine=wrong_dap[18:20]):
                self.package(platform)
                self.dap.write_bytes(wrong_dap)
                self.assertNotEqual(self.invoke_package(platform), 0)

    def invoke_package(self, platform: str, arch: str = "x64") -> int:
        return self.run_row(
            [
                "package",
                "--source-sha",
                SHA,
                "--source-version",
                VERSION,
                "--platform",
                platform,
                "--architecture",
                arch,
                "--server",
                str(self.server),
                "--dap",
                str(self.dap),
                "--output",
                str(self.archive),
            ]
        )

    def run_row(self, argv: list[str]) -> int:
        return MODULE.main(argv)

    def build_row(
        self,
        *,
        receipt: dict[str, object] | None,
        row_id: str = "linux-minimum",
        platform: str = "linux",
        vscode_version: str = "1.125.0",
        smoke_outcome: str | None = None,
        write_verified_child: bool = True,
        verified_child_status: str = "not_proven",
        candidate_id: str | None = DEFAULT_CANDIDATE_ID,
        artifact_set_id: str | None = DEFAULT_ARTIFACT_SET_ID,
        verified_candidate_id: str | None = DEFAULT_CANDIDATE_ID,
        verified_artifact_set_id: str | None = DEFAULT_ARTIFACT_SET_ID,
        edit_journey: Callable[[dict[str, Any]], object] | None = None,
    ) -> dict[str, object]:
        receipts = self.root / f"receipts-{row_id}"
        if receipt is not None:
            write_json(receipts / "current-source-orchestration.json", receipt)
            behavioral = receipt.get("stages", {}).get("behavioral_smoke", {})
            if (
                isinstance(behavioral, dict)
                and behavioral.get("candidate_bound") is True
                and write_verified_child
            ):
                source_receipt = {
                    "schema_version": 1,
                    "repository_sha": SHA,
                    "vscode_version": "1.125.0",
                    "server_identity": {
                        "path": (
                            "C:/extension/bin/win32-x64/perllsp.exe"
                            if platform == "windows"
                            else "/extension/bin/linux-x64/perllsp"
                        ),
                        "source": "packaged_vsix_bundle",
                        "startup_source": "bundled",
                    },
                    "outcome": "not_proven",
                    "product_blockers": [],
                    "startup": {
                        "lifecycle_state": "running",
                        "binary_resolution_status": "ok",
                        "server_start_status": "ok",
                        "initialize_status": "ok",
                    },
                    "requests": {
                        "immediate": {
                            key: {"status": "ok"}
                            for key in ("completion", "hover", "definition", "references", "symbols")
                        },
                        "after_edit": {
                            "status": "ok",
                            "immediate_requery": {"status": "ok"},
                        },
                    },
                    "shutdown": "stopped",
                    "artifact_hashes": {
                        "vsix_sha256": VSIX_SHA,
                        "bundled_server_sha256": MODULE.sha256(self.server),
                        "dap_sha256": MODULE.sha256(self.dap),
                    },
                    "dap_startup": {
                        "candidate_id": verified_candidate_id,
                        "frozen_product_sha": SHA,
                        "artifact_set_id": verified_artifact_set_id,
                        "initialize_then_launch": True,
                        "correlated_disconnect": True,
                        "owned_process_cleanup": "pass",
                        "exit": {"code": 0},
                        "breakpoint": {"breakpoint_id": 1, "thread_id": 1, "line": 8},
                    },
                }
                if edit_journey is not None:
                    edit_journey(source_receipt)
                source_receipt_path = (
                    receipts / "local-current-source" / platform / "packaged_bundle_journey_receipt.json"
                )
                write_json(source_receipt_path, source_receipt)
                write_json(
                    receipts / "local-current-source" / platform / "verified_child_receipt.json",
                    {
                        "schema_version": "verified_child_receipt.v1",
                        "receipt_schema_version": "installed_acceptance.v1",
                        "candidate_id": (
                            verified_candidate_id
                        ),
                        "frozen_product_sha": SHA,
                        "artifact_set_id": (
                            verified_artifact_set_id
                        ),
                        "status": verified_child_status,
                        "source_receipt_sha256": MODULE.sha256(source_receipt_path),
                        "artifact_hashes": {
                            "vsix_sha256": VSIX_SHA,
                            "bundled_server_sha256": MODULE.sha256(self.server),
                        },
                    },
                )
        output = self.root / f"{row_id}.json"
        result = self.run_row(
            [
                "row",
                "--source-sha",
                SHA,
                "--source-version",
                VERSION,
                "--row-id",
                row_id,
                "--platform",
                platform,
                "--architecture",
                "x64",
                "--host-role",
                "minimum_supported" if row_id == "linux-minimum" else "current_stable",
                "--vscode-version",
                vscode_version,
                "--server",
                str(self.server),
                "--dap",
                str(self.dap),
                "--archive",
                str(self.archive),
                "--receipts-root",
                str(receipts),
                *(
                    ["--candidate-id", candidate_id, "--artifact-set-id", artifact_set_id]
                    if candidate_id is not None and artifact_set_id is not None
                    else []
                ),
                "--smoke-outcome",
                smoke_outcome or ("success" if receipt is not None else "failure"),
                "--output",
                str(output),
            ]
        )
        self.assertEqual(result, 0)
        return json.loads(output.read_text(encoding="utf-8"))

    def test_exact_smoke_promotes_only_directly_observed_cells(self) -> None:
        row = self.build_row(receipt=smoke_receipt(self.server))
        self.assertEqual(row["cells"]["artifact_identity"], "pass")
        self.assertEqual(row["cells"]["packaged_provider_edit_journey"], "pass")
        self.assertEqual(row["cells"]["process_cleanup"], "pass")
        self.assertEqual(row["cells"]["host_version_exactness"], "pass")
        self.assertEqual(row["cells"]["native_critic_installed"], "not_proven")
        self.assertEqual(row["cells"]["full_document_utf16_installed"], "not_proven")
        self.assertEqual(row["cells"]["dap_preview_installed"], "pass")
        self.assertEqual(row["status"], "not_proven")
        self.assertEqual(row["zero_budget_counts"]["wrong_binary_or_artifact"], 0)

    def test_incomplete_debugger_session_is_not_proven(self) -> None:
        def session(**changes: object) -> Callable[[dict[str, Any]], object]:
            return lambda journey: journey["dap_startup"].update(changes)

        cases: dict[str, Callable[[dict[str, Any]], object]] = {
            "no session": lambda journey: journey.pop("dap_startup"),
            "other debugger bytes": lambda journey: journey["artifact_hashes"].update(
                dap_sha256="d" * 64
            ),
            "no debugger hash": lambda journey: journey["artifact_hashes"].pop("dap_sha256"),
            "other candidate": session(candidate_id="other"),
            "other source": session(frozen_product_sha=OTHER_SHA),
            "other artifact set": session(artifact_set_id="other"),
            "no breakpoint": lambda journey: journey["dap_startup"].pop("breakpoint"),
            **{
                f"breakpoint {field} {value!r}": session(
                    breakpoint={"breakpoint_id": 1, "thread_id": 1, "line": 8, field: value}
                )
                for field, value in (
                    ("breakpoint_id", True),
                    ("breakpoint_id", None),
                    ("thread_id", True),
                    ("thread_id", 0),
                    ("line", True),
                    ("line", 0),
                )
            },
            "never launched": session(initialize_then_launch=False),
            "no disconnect": session(correlated_disconnect=False),
            "left running": session(owned_process_cleanup="failed"),
            "bad exit": session(exit={"code": 1}),
            "boolean exit": session(exit={"code": False}),
            "no exit": session(exit=None),
            "killed": session(exit={"code": 0, "signal": "SIGKILL"}),
        }
        for label, edit in cases.items():
            with self.subTest(label):
                row = self.build_row(
                    receipt=smoke_receipt(self.server), edit_journey=edit
                )
                self.assertEqual(row["cells"]["packaged_provider_edit_journey"], "pass")
                self.assertEqual(row["cells"]["dap_preview_installed"], "not_proven")
                self.assertTrue(
                    any("installed debugger session" in item for item in row["findings"])
                )

    def test_failed_journey_cannot_reuse_debugger_evidence(self) -> None:
        receipt = smoke_receipt(
            self.server,
            stages={"behavioral_smoke": {"status": "failed", "candidate_bound": True}},
        )
        receipt["overall"] = "failed"
        row = self.build_row(receipt=receipt, smoke_outcome="failure")
        self.assertEqual(row["cells"]["packaged_provider_edit_journey"], "product_defect")
        self.assertEqual(row["cells"]["dap_preview_installed"], "not_proven")

    def test_linux_pass_without_verified_child_is_not_proven(self) -> None:
        row = self.build_row(receipt=smoke_receipt(self.server), write_verified_child=False)
        self.assertEqual(row["cells"]["packaged_provider_edit_journey"], "not_proven")
        self.assertEqual(row["cells"]["dap_preview_installed"], "not_proven")

    def test_unbound_stage_cannot_reuse_a_verified_child(self) -> None:
        # The first call leaves a complete, valid child receipt for this row.
        receipt = smoke_receipt(self.server)
        self.assertEqual(self.build_row(receipt=receipt)["cells"]["dap_preview_installed"], "pass")
        for bound in (False, None):
            with self.subTest(bound=bound):
                receipt["stages"]["behavioral_smoke"]["candidate_bound"] = bound
                row = self.build_row(receipt=receipt)
                self.assertEqual(row["cells"]["packaged_provider_edit_journey"], "not_proven")
                self.assertEqual(row["cells"]["dap_preview_installed"], "not_proven")

    def test_stable_selector_does_not_claim_concrete_host_version(self) -> None:
        row = self.build_row(
            receipt=smoke_receipt(self.server, vscode_version="stable"),
            row_id="linux-current",
            vscode_version="stable",
        )
        self.assertEqual(row["subject"]["vscode_selector"], "stable")
        self.assertIsNone(row["subject"]["vscode_concrete_version"])
        self.assertEqual(row["cells"]["host_version_exactness"], "not_proven")
        self.assertEqual(row["status"], "not_proven")

    def test_wrong_server_hash_is_instrument_defect_not_pass(self) -> None:
        row = self.build_row(
            receipt=smoke_receipt(self.server, server_hash="d" * 64)
        )
        self.assertEqual(row["cells"]["artifact_identity"], "instrument_defect")
        self.assertEqual(row["zero_budget_counts"]["wrong_binary_or_artifact"], 1)
        self.assertTrue(any("server hash" in finding for finding in row["findings"]))

    def test_missing_receipt_is_explicit_instrument_failure(self) -> None:
        row = self.build_row(receipt=None)
        self.assertEqual(row["cells"]["artifact_identity"], "instrument_defect")
        self.assertEqual(
            row["cells"]["packaged_provider_edit_journey"], "instrument_defect"
        )
        # A concrete requested selector without a bound receipt is unobserved
        # host evidence, not exactness.
        self.assertEqual(row["cells"]["host_version_exactness"], "not_proven")
        self.assertEqual(row["status"], "not_proven")

    def test_cross_sha_receipt_cannot_satisfy_row(self) -> None:
        row = self.build_row(
            receipt=smoke_receipt(self.server, repository_sha=OTHER_SHA)
        )
        self.assertEqual(row["cells"]["artifact_identity"], "instrument_defect")
        self.assertTrue(any("no exact" in finding for finding in row["findings"]))

    def test_failed_stage_is_product_defect_and_blocks_row(self) -> None:
        receipt = smoke_receipt(
            self.server,
            stages={
                "behavioral_smoke": {
                    "status": "failed",
                    "reason": "published_extension_smoke_failed",
                }
            },
        )
        receipt["overall"] = "failed"
        row = self.build_row(receipt=receipt, smoke_outcome="failure")
        self.assertEqual(
            row["cells"]["packaged_provider_edit_journey"], "product_defect"
        )
        self.assertEqual(row["status"], "blocked")
        self.assertEqual(row["zero_budget_counts"]["silent_product_failure"], 1)

    def test_host_resolution_failure_is_not_a_product_defect(self) -> None:
        for reason, expected_cell in (
            ("vscode_host_resolution_network", "instrument_defect"),
            ("vscode_host_resolution_cache", "instrument_defect"),
            ("vscode_host_resolution_runner", "instrument_defect"),
            ("vscode_host_resolution_unavailable", "not_proven"),
        ):
            with self.subTest(reason=reason):
                status = "not_proven" if reason.endswith("unavailable") else "failed"
                row = self.build_row(
                    receipt=smoke_receipt(
                        self.server,
                        stages={
                            "behavioral_smoke": {"status": status, "reason": reason}
                        },
                    ),
                )
                self.assertEqual(
                    row["cells"]["packaged_provider_edit_journey"], expected_cell
                )
                self.assertNotEqual(row["status"], "blocked")

    def test_instrument_failure_field_is_recorded(self) -> None:
        row = self.build_row(
            receipt=smoke_receipt(
                self.server, instrument_failure="xvfb failed to start"
            )
        )
        self.assertTrue(
            any("instrument" in finding for finding in row["findings"])
        )

    def windows_receipt(
        self, behavioral: dict[str, object], *, candidate_bound: bool = False
    ) -> dict[str, object]:
        behavioral = dict(behavioral)
        if candidate_bound:
            behavioral["candidate_bound"] = True
        receipt = smoke_receipt(
            self.server,
            platform="win32",
            vscode_version="stable",
            stages={"behavioral_smoke": behavioral},
        )
        receipt["overall"] = (
            "pass" if behavioral.get("status") == "pass" else "failed"
        )
        return receipt

    def test_windows_missing_candidate_journey_is_not_proven(self) -> None:
        self.package("windows")
        row = self.build_row(
            receipt=self.windows_receipt(
                {"status": "not_proven", "reason": "candidate_identity_incomplete"}
            ),
            row_id="windows-current",
            platform="windows",
            vscode_version="stable",
            smoke_outcome="failure",
        )
        self.assertEqual(
            row["cells"]["packaged_provider_edit_journey"],
            "not_proven",
        )
        self.assertNotEqual(row["status"], "blocked")
        self.assertFalse(any("policy-restricted" in finding for finding in row["findings"]))

    def test_windows_complete_candidate_journey_can_be_observed(self) -> None:
        self.package("windows")
        row = self.build_row(
            receipt=self.windows_receipt({"status": "pass"}, candidate_bound=True),
            row_id="windows-current",
            platform="windows",
            vscode_version="stable",
        )
        self.assertEqual(
            row["cells"]["packaged_provider_edit_journey"], "pass"
        )
        self.assertFalse(any("policy-restricted" in finding for finding in row["findings"]))

    def test_windows_unbound_behavioral_pass_cannot_be_observed(self) -> None:
        self.package("windows")
        row = self.build_row(
            receipt=self.windows_receipt({"status": "pass"}),
            row_id="windows-current",
            platform="windows",
            vscode_version="stable",
        )
        self.assertEqual(row["cells"]["packaged_provider_edit_journey"], "not_proven")
        self.assertTrue(any("verified child receipt" in finding for finding in row["findings"]))

    def test_windows_forged_candidate_marker_cannot_be_observed(self) -> None:
        self.package("windows")
        row = self.build_row(
            receipt=self.windows_receipt({"status": "pass"}, candidate_bound=True),
            row_id="windows-current",
            platform="windows",
            vscode_version="stable",
            write_verified_child=False,
        )
        self.assertEqual(row["cells"]["packaged_provider_edit_journey"], "not_proven")

    def test_windows_unverified_child_cannot_prove_cleanup(self) -> None:
        self.package("windows")
        for child_case in ("missing", "invalid"):
            with self.subTest(child_case=child_case):
                row = self.build_row(
                    receipt=self.windows_receipt({"status": "pass"}, candidate_bound=True),
                    row_id="windows-current",
                    platform="windows",
                    vscode_version="stable",
                    write_verified_child=child_case != "missing",
                    verified_child_status="blocked" if child_case == "invalid" else "not_proven",
                )
                self.assertEqual(
                    row["cells"]["packaged_provider_edit_journey"], "not_proven"
                )
                self.assertEqual(row["cells"]["process_cleanup"], "not_proven")

    def test_windows_malformed_source_artifacts_are_rejected(self) -> None:
        self.package("windows")
        self.build_row(
            receipt=self.windows_receipt({"status": "pass"}, candidate_bound=True),
            row_id="windows-current",
            platform="windows",
            vscode_version="stable",
        )
        source_path = (
            self.root
            / "receipts-windows-current"
            / "local-current-source"
            / "windows"
            / "packaged_bundle_journey_receipt.json"
        )
        source = json.loads(source_path.read_text(encoding="utf-8"))
        source["artifact_hashes"] = []
        source_path.write_text(json.dumps(source), encoding="utf-8")
        path, value, findings = MODULE.find_verified_candidate_receipt(
            source_path.parent,
            source_sha=SHA,
            expected_platform="win32",
            expected_vsix_hash=VSIX_SHA,
            expected_server_hash=MODULE.sha256(self.server),
            expected_candidate_id=f"rolling-{SHA}-test",
            expected_artifact_set_id="rolling-test-artifacts",
        )
        self.assertIsNone(path)
        self.assertIsNone(value)
        self.assertEqual(findings, ["no exact verified child receipt bound the row source and artifacts"])

    def test_windows_failed_or_empty_source_journey_is_rejected_with_recomputed_digest(self) -> None:
        self.package("windows")
        self.build_row(
            receipt=self.windows_receipt({"status": "pass"}, candidate_bound=True),
            row_id="windows-current",
            platform="windows",
            vscode_version="stable",
        )
        receipts = self.root / "receipts-windows-current" / "local-current-source" / "windows"
        source_path = receipts / "packaged_bundle_journey_receipt.json"
        child_path = receipts / "verified_child_receipt.json"
        source = json.loads(source_path.read_text(encoding="utf-8"))
        child = json.loads(child_path.read_text(encoding="utf-8"))
        for mutation in (
            {"outcome": "failed", "product_blockers": [{"label": "provider"}]},
            {"outcome": "not_proven", "product_blockers": [], "requests": {"immediate": {}}},
        ):
            source.update(mutation)
            source_path.write_text(json.dumps(source), encoding="utf-8")
            child["source_receipt_sha256"] = MODULE.sha256(source_path)
            child_path.write_text(json.dumps(child), encoding="utf-8")
            path, value, findings = MODULE.find_verified_candidate_receipt(
                receipts,
                source_sha=SHA,
                expected_platform="win32",
                expected_vsix_hash=VSIX_SHA,
                expected_server_hash=MODULE.sha256(self.server),
                expected_candidate_id=f"rolling-{SHA}-test",
                expected_artifact_set_id="rolling-test-artifacts",
            )
            self.assertIsNone(path)
            self.assertIsNone(value)
            self.assertEqual(findings, ["no exact verified child receipt bound the row source and artifacts"])

    def test_arbitrary_archive_bytes_cannot_pass(self) -> None:
        self.archive.write_bytes(b"arbitrary-non-zip-bytes")
        row = self.build_row(receipt=smoke_receipt(self.server))
        self.assertEqual(row["cells"]["artifact_identity"], "instrument_defect")
        self.assertTrue(
            any("not a readable zip" in finding for finding in row["findings"])
        )

    def test_archive_with_wrong_member_set_fails(self) -> None:
        with zipfile.ZipFile(self.archive, "w") as unit:
            unit.writestr("perllsp", b"server-bytes")
            unit.writestr("artifact-manifest.json", b"{}")
        row = self.build_row(receipt=smoke_receipt(self.server))
        self.assertEqual(row["cells"]["artifact_identity"], "instrument_defect")
        self.assertTrue(
            any("members" in finding for finding in row["findings"])
        )

    def test_archive_with_unreadable_manifest_is_instrument_defect(self) -> None:
        with zipfile.ZipFile(self.archive, "w") as unit:
            unit.writestr("perllsp", b"server-bytes")
            unit.writestr("perl-dap", b"dap-bytes")
            unit.writestr("artifact-manifest.json", b'\xff\xfe{"schema":')
        row = self.build_row(receipt=smoke_receipt(self.server))
        self.assertEqual(row["cells"]["artifact_identity"], "instrument_defect")
        self.assertTrue(
            any("manifest is unreadable" in finding for finding in row["findings"])
        )

    def test_archive_with_substituted_server_bytes_fails(self) -> None:
        # Package a well-formed archive whose perllsp member carries the DAP
        # bytes under a distinct impostor path: the member set stays canonical,
        # so only the built-binary hash comparison can reject this archive.
        impostor = self.root / "impostor" / "perllsp"
        impostor.parent.mkdir(parents=True)
        impostor.write_bytes(self.dap.read_bytes())
        result = self.run_row(
            [
                "package",
                "--source-sha",
                SHA,
                "--source-version",
                VERSION,
                "--platform",
                "linux",
                "--architecture",
                "x64",
                "--server",
                str(impostor),
                "--dap",
                str(self.dap),
                "--output",
                str(self.archive),
            ]
        )
        self.assertEqual(result, 0)
        row = self.build_row(receipt=smoke_receipt(self.server))
        self.assertEqual(row["cells"]["artifact_identity"], "instrument_defect")
        self.assertTrue(
            any(
                "not the built release binary" in finding
                for finding in row["findings"]
            )
        )

    def test_package_rejects_colliding_member_names(self) -> None:
        output = self.root / "collision.zip"
        result = self.run_row(
            [
                "package",
                "--source-sha",
                SHA,
                "--source-version",
                VERSION,
                "--platform",
                "linux",
                "--architecture",
                "x64",
                "--server",
                str(self.dap),
                "--dap",
                str(self.dap),
                "--output",
                str(output),
            ]
        )
        self.assertEqual(result, 2)
        self.assertFalse(output.exists())

    def test_truncated_archive_read_is_instrument_defect(self) -> None:
        real_read = zipfile.ZipFile.read

        def truncated_read(self: zipfile.ZipFile, name: str) -> bytes:
            if name == "perllsp":
                raise EOFError("truncated deflate data")
            return real_read(self, name)

        try:
            zipfile.ZipFile.read = truncated_read  # type: ignore[assignment]
            row = self.build_row(receipt=smoke_receipt(self.server))
        finally:
            zipfile.ZipFile.read = real_read
        self.assertEqual(row["cells"]["artifact_identity"], "instrument_defect")
        self.assertTrue(
            any("not a readable zip" in finding for finding in row["findings"])
        )

    def test_mismatched_concrete_host_version_is_not_exactness(self) -> None:
        row = self.build_row(
            receipt=smoke_receipt(self.server, vscode_version="1.126.0"),
            vscode_version="1.125.0",
        )
        self.assertEqual(row["cells"]["host_version_exactness"], "not_proven")
        self.assertTrue(
            any(
                "selector does not match" in finding for finding in row["findings"]
            )
        )

    def test_unreported_cleanup_failure_is_not_proven(self) -> None:
        receipt = smoke_receipt(self.server)
        del receipt["cleanup_failure"]
        row = self.build_row(receipt=receipt)
        self.assertEqual(row["cells"]["process_cleanup"], "not_proven")

    def test_windows_missing_candidate_ids_cannot_match_null_receipt_identity(self) -> None:
        self.package("windows")
        self.build_row(
            receipt=self.windows_receipt({"status": "pass"}, candidate_bound=True),
            row_id="windows-current",
            platform="windows",
            vscode_version="stable",
            candidate_id=None,
            artifact_set_id=None,
            verified_candidate_id=None,
            verified_artifact_set_id=None,
        )
        row = json.loads((self.root / "windows-current.json").read_text(encoding="utf-8"))
        self.assertEqual(row["cells"]["packaged_provider_edit_journey"], "not_proven")
        self.assertTrue(any("non-empty candidate and artifact-set IDs" in finding for finding in row["findings"]))

    def test_windows_empty_candidate_ids_cannot_match_empty_receipt_identity(self) -> None:
        self.package("windows")
        for candidate_id, artifact_set_id in (("", ""), ("   ", "\t")):
            with self.subTest(candidate_id=repr(candidate_id), artifact_set_id=repr(artifact_set_id)):
                self.build_row(
                    receipt=self.windows_receipt({"status": "pass"}, candidate_bound=True),
                    row_id="windows-current",
                    platform="windows",
                    vscode_version="stable",
                    candidate_id=candidate_id,
                    artifact_set_id=artifact_set_id,
                    verified_candidate_id=candidate_id,
                    verified_artifact_set_id=artifact_set_id,
                )
                row = json.loads((self.root / "windows-current.json").read_text(encoding="utf-8"))
                self.assertEqual(row["cells"]["packaged_provider_edit_journey"], "not_proven")
                self.assertTrue(any("non-empty candidate and artifact-set IDs" in finding for finding in row["findings"]))

    def test_unscanned_post_host_exit_processes_are_not_clean_cleanup(self) -> None:
        # A receipt from before the orchestrator recorded its post-host-exit
        # scan carries no orphan evidence; cleanup must stay unproven.
        row = self.build_row(
            receipt=smoke_receipt(
                self.server,
                stages={
                    "activation_failure_journey": {"status": "pass"},
                    "crash_recovery_journey": {"status": "pass"},
                },
            )
        )
        self.assertEqual(row["cells"]["process_cleanup"], "not_proven")

    def test_partial_post_host_exit_scan_is_not_clean_cleanup(self) -> None:
        # One journey reports a clean scan while the other failed before its
        # scan ran; the unscanned journey can still leak a server process.
        row = self.build_row(
            receipt=smoke_receipt(
                self.server,
                stages={
                    "crash_recovery_journey": {
                        "status": "not_proven",
                        "reason": "crash_recovery_journey_leg_did_not_exit_cleanly",
                    }
                },
            )
        )
        self.assertEqual(row["cells"]["process_cleanup"], "not_proven")

    def test_surviving_server_processes_are_orphaned_product_defect(self) -> None:
        row = self.build_row(
            receipt=smoke_receipt(
                self.server,
                stages={
                    "crash_recovery_journey": {
                        "status": "failed",
                        "reason": "crash_recovery_journey_leg_observed_failure",
                        "post_host_exit_processes": ["perllsp (pid 4242)"],
                    }
                },
            )
        )
        self.assertEqual(row["cells"]["process_cleanup"], "product_defect")
        self.assertEqual(
            row["zero_budget_counts"]["orphaned_candidate_process"], 1
        )
        self.assertTrue(
            any("surviving candidate server" in finding for finding in row["findings"])
        )
        self.assertEqual(row["status"], "blocked")

    def test_unobserved_runtime_host_version_is_not_exactness(self) -> None:
        row = self.build_row(
            receipt=smoke_receipt(self.server, observed_vscode_version=None)
        )
        self.assertEqual(row["cells"]["host_version_exactness"], "not_proven")
        self.assertTrue(
            any(
                "observed runtime VS Code version" in finding
                for finding in row["findings"]
            )
        )

    def test_mismatched_runtime_host_version_is_not_exactness(self) -> None:
        row = self.build_row(
            receipt=smoke_receipt(self.server, observed_vscode_version="1.126.0")
        )
        self.assertEqual(row["cells"]["host_version_exactness"], "not_proven")
        self.assertTrue(
            any(
                "observed runtime VS Code version" in finding
                for finding in row["findings"]
            )
        )

    def test_manifest_from_another_source_sha_fails(self) -> None:
        result = self.run_row(
            [
                "package",
                "--source-sha",
                OTHER_SHA,
                "--source-version",
                VERSION,
                "--platform",
                "linux",
                "--architecture",
                "x64",
                "--server",
                str(self.server),
                "--dap",
                str(self.dap),
                "--output",
                str(self.archive),
            ]
        )
        self.assertEqual(result, 0)
        row = self.build_row(receipt=smoke_receipt(self.server))
        self.assertEqual(row["cells"]["artifact_identity"], "instrument_defect")
        self.assertTrue(
            any("source_sha" in finding for finding in row["findings"])
        )

    def test_row_axis_drift_fails_closed(self) -> None:
        result = self.run_row(
            [
                "row",
                "--source-sha",
                SHA,
                "--source-version",
                VERSION,
                "--row-id",
                "windows-current",
                "--platform",
                "linux",
                "--architecture",
                "x64",
                "--host-role",
                "current_stable",
                "--vscode-version",
                "stable",
                "--server",
                str(self.server),
                "--dap",
                str(self.dap),
                "--archive",
                str(self.archive),
                "--receipts-root",
                str(self.root / "receipts-none"),
                "--smoke-outcome",
                "failure",
                "--output",
                str(self.root / "drifted.json"),
            ]
        )
        self.assertEqual(result, 2)
        self.assertFalse((self.root / "drifted.json").exists())

    def test_host_role_drift_fails_closed(self) -> None:
        result = self.run_row(
            [
                "row",
                "--source-sha",
                SHA,
                "--source-version",
                VERSION,
                "--row-id",
                "linux-minimum",
                "--platform",
                "linux",
                "--architecture",
                "x64",
                "--host-role",
                "current_stable",
                "--vscode-version",
                "1.125.0",
                "--server",
                str(self.server),
                "--dap",
                str(self.dap),
                "--archive",
                str(self.archive),
                "--receipts-root",
                str(self.root / "receipts-none"),
                "--smoke-outcome",
                "failure",
                "--output",
                str(self.root / "wrong-role.json"),
            ]
        )
        self.assertEqual(result, 2)

    def test_package_output_is_deterministic(self) -> None:
        first = self.root / "first.zip"
        second = self.root / "second.zip"
        for output in (first, second):
            result = self.run_row(
                [
                    "package",
                    "--source-sha",
                    SHA,
                    "--source-version",
                    VERSION,
                    "--platform",
                    "linux",
                    "--architecture",
                    "x64",
                    "--server",
                    str(self.server),
                    "--dap",
                    str(self.dap),
                    "--output",
                    str(output),
                ]
            )
            self.assertEqual(result, 0)
        self.assertEqual(MODULE.sha256(first), MODULE.sha256(second))


class FanInTest(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.temp.name)
        self.topology = self.root / "release-topology.json"
        write_json(self.topology, {"release": VERSION, "frozen_product_sha": SHA})

    def tearDown(self) -> None:
        self.temp.cleanup()

    def row(
        self,
        row_id: str,
        *,
        source_sha: str = SHA,
        verdict: str = "pass",
        cells: dict[str, str] | None = None,
        status: str | None = None,
        subject_override: dict[str, object] | None = None,
        nested_layout: bool = False,
        findings: list[str] | None = None,
    ) -> None:
        spec = MODULE.ROW_SPECS.get(
            row_id,
            {
                "platform": "linux",
                "architecture": "x64",
                "host_role": "current_stable",
                "host_selector": "stable",
            },
        )
        selector = "1.125.0" if spec["host_selector"] == "concrete" else "stable"
        subject: dict[str, object] = {
            "kind": "exact_current_main",
            "repository_sha": source_sha,
            "source_version": VERSION,
            "platform": spec["platform"],
            "architecture": spec["architecture"],
            "host_role": spec["host_role"],
            "vscode_selector": selector,
            "vscode_concrete_version": None if selector == "stable" else selector,
        }
        if subject_override:
            subject.update(subject_override)
        cell_map = (
            dict(cells)
            if cells is not None
            else {name: verdict for name in MODULE.REQUIRED_CELLS}
        )
        if cell_map:
            try:
                derived = MODULE.summarize_row(cell_map)
            except MODULE.ObservationError:
                derived = "pass"
        else:
            derived = "pass"
        value = {
            "schema_version": MODULE.ROW_SCHEMA,
            "row_id": row_id,
            "subject": subject,
            "artifacts": {
                "perllsp": {"name": "perllsp", "sha256": "1" * 64},
                "perl_dap": {"name": "perl-dap", "sha256": "2" * 64},
                "product_unit_archive": {
                    "name": "perl-lsp-product-unit.zip",
                    "sha256": "3" * 64,
                },
                "vsix": {"sha256": VSIX_SHA, "retained": False},
            },
            "mechanism_receipt": {
                "kind": "vscode_current_source_smoke.v1",
                "sha256": "4" * 64,
                "logical_name": "current-source-orchestration.json",
                "overall": "pass",
            },
            "cells": cell_map,
            "findings": findings or [],
            "zero_budget_counts": {
                key: (
                    1
                    if key == "silent_product_failure" and verdict == "product_defect"
                    else 0
                )
                for key in MODULE.ZERO_BUDGET_KEYS
            },
            "status": status if status is not None else derived,
        }
        if nested_layout:
            destination = (
                self.root
                / "rows"
                / f"rolling-installed-row-{row_id}"
                / "rolling-installed-row.json"
            )
        else:
            destination = self.root / "rows" / f"{row_id}.json"
        write_json(destination, value)

    def fan_in(self, require_ready: bool = False) -> tuple[int, dict[str, object]]:
        output = self.root / "packet.json"
        argv = [
            "fan-in",
            "--source-sha",
            SHA,
            "--source-version",
            VERSION,
            "--rows-root",
            str(self.root / "rows"),
            "--topology",
            str(self.topology),
            "--output",
            str(output),
        ]
        if require_ready:
            argv.append("--require-ready")
        result = MODULE.main(argv)
        return result, json.loads(output.read_text(encoding="utf-8"))

    def test_missing_platform_row_remains_not_proven(self) -> None:
        self.row("linux-minimum")
        result, packet = self.fan_in()
        self.assertEqual(result, 0)
        self.assertEqual(packet["freeze_recommendation"], "not_proven")
        self.assertEqual(
            packet["missing_rows"], ["linux-current", "windows-current"]
        )
        self.assertFalse(packet["freezes_product"])
        self.assertFalse(packet["closes_6056"])

    def test_fan_in_schema_is_not_the_canonical_packet(self) -> None:
        self.row("linux-minimum")
        _, packet = self.fan_in()
        self.assertEqual(
            packet["schema_version"], "rolling_installed_public_beta_fan_in.v1"
        )
        self.assertEqual(
            packet["canonical_packet_schema"], "pre_freeze_public_beta_acceptance.v1"
        )
        self.assertNotEqual(
            packet["schema_version"], packet["canonical_packet_schema"]
        )
        self.assertEqual(packet["target_release"], VERSION)
        self.assertEqual(packet["source_version"], VERSION)

    def test_complete_primary_rows_cannot_hide_unproven_retained_targets(self) -> None:
        for row_id in MODULE.REQUIRED_ROWS:
            self.row(row_id)
        result, packet = self.fan_in(require_ready=True)
        self.assertEqual(result, 1)
        self.assertEqual(packet["freeze_recommendation"], "not_proven")
        self.assertEqual(packet["platforms"]["linux"], "pass")
        self.assertEqual(packet["platforms"]["windows"], "pass")
        self.assertEqual(packet["platforms"]["other_retained_targets"], "not_proven")
        self.assertIn(
            "topology:other_retained_targets", packet["not_proven_cells"]
        )

    def test_three_row_artifact_directories_survive_handoff(self) -> None:
        # The fan-in job downloads one artifact directory per row. This layout
        # must yield three distinct rows; flattening them into one directory
        # (merge-multiple) would leave exactly one rolling-installed-row.json.
        for row_id in MODULE.REQUIRED_ROWS:
            self.row(row_id, nested_layout=True)
        result, packet = self.fan_in()
        self.assertEqual(result, 0)
        self.assertEqual(packet["missing_rows"], [])
        self.assertEqual(packet["platforms"]["linux"], "pass")
        self.assertEqual(packet["platforms"]["windows"], "pass")

    def test_product_defect_row_blocks_and_is_counted(self) -> None:
        self.row("linux-minimum")
        self.row("linux-current", verdict="product_defect")
        self.row("windows-current")
        result, packet = self.fan_in(require_ready=True)
        self.assertEqual(result, 1)
        self.assertEqual(packet["freeze_recommendation"], "blocked")
        self.assertEqual(packet["platforms"]["linux"], "blocked")
        self.assertTrue(packet["product_blockers"])
        self.assertTrue(
            all(
                blocker.startswith("linux-current:")
                for blocker in packet["product_blockers"]
            )
        )
        self.assertEqual(
            packet["zero_budget_counts"]["silent_product_failure"], 1
        )
        self.assertEqual(
            packet["journey_cells"]["linux-current"]["artifact_identity"],
            "product_defect",
        )

    def test_cross_sha_row_is_rejected_and_cannot_be_ready(self) -> None:
        self.row("linux-minimum")
        self.row("linux-current", source_sha=OTHER_SHA)
        self.row("windows-current")
        result, packet = self.fan_in(require_ready=True)
        self.assertEqual(result, 1)
        self.assertEqual(packet["freeze_recommendation"], "not_proven")
        self.assertIn("linux-current", packet["missing_rows"])
        self.assertTrue(
            any(
                "another source SHA" in item
                for item in packet["instrument_defects"]
            )
        )

    def test_opposite_platform_relabelling_fails(self) -> None:
        self.row("linux-minimum")
        self.row("linux-current")
        self.row("windows-current", subject_override={"platform": "linux"})
        result, packet = self.fan_in()
        self.assertEqual(result, 0)
        self.assertIn("windows-current", packet["missing_rows"])
        self.assertTrue(
            any("platform" in item for item in packet["instrument_defects"])
        )

    def test_duplicate_row_id_is_rejected(self) -> None:
        for row_id in MODULE.REQUIRED_ROWS:
            self.row(row_id)
        self.row("linux-minimum", nested_layout=True)  # duplicate id, new dir
        result, packet = self.fan_in()
        self.assertEqual(result, 0)
        self.assertTrue(
            any(
                "duplicate row_id" in item
                for item in packet["instrument_defects"]
            )
        )
        self.assertEqual(packet["freeze_recommendation"], "not_proven")

    def test_unexpected_row_id_is_rejected(self) -> None:
        for row_id in MODULE.REQUIRED_ROWS:
            self.row(row_id)
        self.row("macos-current")
        result, packet = self.fan_in()
        self.assertEqual(result, 0)
        self.assertTrue(
            any(
                "unexpected row" in item
                for item in packet["instrument_defects"]
            )
        )
        self.assertEqual(packet["freeze_recommendation"], "not_proven")

    def test_empty_cells_cannot_claim_pass(self) -> None:
        for row_id in MODULE.REQUIRED_ROWS:
            self.row(row_id)
        self.row("linux-minimum", cells={}, status="pass", nested_layout=True)
        # Replace the flat row with the empty-cell impostor.
        (self.root / "rows" / "linux-minimum.json").unlink()
        result, packet = self.fan_in(require_ready=True)
        self.assertEqual(result, 1)
        self.assertEqual(packet["freeze_recommendation"], "not_proven")
        self.assertIn("linux-minimum", packet["missing_rows"])
        self.assertNotEqual(packet["platforms"]["linux"], "pass")
        self.assertTrue(
            any(
                "cell denominator" in item
                for item in packet["instrument_defects"]
            )
        )

    def test_declared_status_cannot_override_derived_status(self) -> None:
        self.row("linux-minimum")
        self.row("linux-current")
        self.row("windows-current", verdict="instrument_defect", status="pass")
        result, packet = self.fan_in(require_ready=True)
        self.assertEqual(result, 1)
        self.assertTrue(
            any(
                "declares status" in item
                for item in packet["instrument_defects"]
            )
        )
        # The derived (not declared) status drives the packet.
        self.assertEqual(
            packet["vs_code_hosts"]["current_stable_windows"]["status"],
            "not_proven",
        )
        self.assertEqual(packet["platforms"]["windows"], "not_proven")

    def test_unknown_cell_verdict_is_rejected(self) -> None:
        self.row("linux-minimum")
        self.row("linux-current")
        cells = {name: "pass" for name in MODULE.REQUIRED_CELLS}
        cells["artifact_identity"] = "green"
        self.row("windows-current", cells=cells, status="pass")
        _, packet = self.fan_in()
        self.assertIn("windows-current", packet["missing_rows"])
        self.assertTrue(
            any(
                "invalid verdict" in item
                for item in packet["instrument_defects"]
            )
        )

    def test_topology_from_another_release_fails_closed(self) -> None:
        for row_id in MODULE.REQUIRED_ROWS:
            self.row(row_id)
        write_json(
            self.topology, {"release": "9.9.9", "frozen_product_sha": SHA}
        )
        _, packet = self.fan_in()
        self.assertEqual(packet["freeze_recommendation"], "not_proven")
        self.assertIsNone(packet["release_topology_digest"])
        self.assertTrue(
            any(
                "release" in item and "9.9.9" in item
                for item in packet["instrument_defects"]
            )
        )

    def test_topology_from_another_source_sha_fails_closed(self) -> None:
        for row_id in MODULE.REQUIRED_ROWS:
            self.row(row_id)
        write_json(
            self.topology, {"release": VERSION, "frozen_product_sha": OTHER_SHA}
        )
        _, packet = self.fan_in()
        self.assertEqual(packet["freeze_recommendation"], "not_proven")
        self.assertIsNone(packet["release_topology_digest"])

    def test_row_findings_survive_fan_in(self) -> None:
        self.row("linux-minimum")
        self.row("linux-current")
        self.row(
            "windows-current",
            verdict="unsupported_or_withdrawn",
            findings=[
                "current-source smoke instrument reported a failure; affected "
                "cells are instrument evidence, not product evidence"
            ],
        )
        _, packet = self.fan_in()
        self.assertTrue(
            any(
                "instrument reported a failure" in item
                for item in packet["row_findings"]["windows-current"]
            )
        )

    def test_artifact_identity_pass_requires_exact_hashes(self) -> None:
        self.row("linux-minimum")
        self.row("linux-current")
        self.row("windows-current")
        # Null out the server identity on a row that still claims pass.
        row_path = self.root / "rows" / "windows-current.json"
        value = json.loads(row_path.read_text(encoding="utf-8"))
        value["artifacts"]["perllsp"]["sha256"] = None
        write_json(row_path, value)
        result, packet = self.fan_in(require_ready=True)
        self.assertEqual(result, 1)
        self.assertIn("windows-current", packet["missing_rows"])
        self.assertEqual(packet["platforms"]["windows"], "not_proven")
        self.assertTrue(
            any(
                "null" in item and "identities" in item
                for item in packet["instrument_defects"]
            )
        )

    def test_boolean_or_negative_zero_budget_counts_are_malformed(self) -> None:
        for bad_value in (True, -1):
            with self.subTest(bad_value=bad_value):
                rows = self.root / "rows"
                if rows.exists():
                    for stale in rows.rglob("*.json"):
                        stale.unlink()
                self.row("linux-minimum")
                self.row("linux-current")
                self.row("windows-current")
                row_path = rows / "windows-current.json"
                value = json.loads(row_path.read_text(encoding="utf-8"))
                value["zero_budget_counts"]["false_exact"] = bad_value
                write_json(row_path, value)
                result, packet = self.fan_in()
                self.assertEqual(result, 0)
                self.assertIn("windows-current", packet["missing_rows"])
                self.assertTrue(
                    any(
                        "zero-budget count false_exact is malformed" in item
                        for item in packet["instrument_defects"]
                    )
                )

    def test_invalid_utf8_row_is_malformed_not_fatal(self) -> None:
        self.row("linux-minimum")
        self.row("linux-current")
        corrupt = self.root / "rows" / "windows-current.json"
        corrupt.write_bytes(b'\xff\xfe{"schema_version":')
        result, packet = self.fan_in()
        self.assertEqual(result, 0)
        self.assertIn("windows-current", packet["missing_rows"])
        self.assertTrue(
            any(
                "cannot read JSON" in item
                for item in packet["instrument_defects"]
            )
        )


if __name__ == "__main__":
    unittest.main()
