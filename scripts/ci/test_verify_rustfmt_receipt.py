#!/usr/bin/env python3

from __future__ import annotations

import copy
from contextlib import chdir
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import unittest
from argparse import Namespace
from pathlib import Path

from scripts.ci import verify_rustfmt_receipt as verifier


class VerifyRustfmtReceiptTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name, "repo").resolve()
        self.root.mkdir()
        for path, content in {
            "Cargo.toml": "[workspace]\nmembers=[]\n",
            "Cargo.lock": "# lock\n",
            "rust-toolchain.toml": '[toolchain]\nchannel="1.100.0"\n',
            "rustfmt.toml": "max_width = 100\n",
            "scripts/ci/rustfmt_check.py": "# producer\n",
            "pkg/Cargo.toml": '[package]\nname="pkg"\nversion="0.1.0"\n',
            "pkg/src/lib.rs": "pub fn value() {}\n",
        }.items():
            target = self.root / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(content, encoding="utf-8")
        self._git("init", "--initial-branch=main")
        self._git("config", "user.name", "fixture")
        self._git("config", "user.email", "fixture@example.invalid")
        self._git("add", ".")
        self._git("commit", "-m", "fixture")
        self.sha = self._git("rev-parse", "HEAD").stdout.strip()
        self.tree = self._git("rev-parse", "HEAD^{tree}").stdout.strip()
        self.metadata = Path(self.temp.name, "metadata.json")
        self._write_metadata(self._metadata_payload())
        self.cargo = self._cargo_tool()
        self.rustfmt = self._tool("rustfmt", "rustfmt 1.8.0-stable (fixture)")
        self.rustc_output = "rustc 1.100.0 (fixture 2026-08-01)\nbinary: rustc\ncommit-hash: 0123456789abcdef0123456789abcdef01234567\ncommit-date: 2026-08-01\nhost: x86_64-unknown-linux-gnu\nrelease: 1.100.0\nLLVM version: 20.1.0"
        self.rustc = self._tool("rustc", self.rustc_output)
        self.receipt = Path(self.temp.name, "receipt.json")
        self.payload = self._valid_payload()
        self._write(self.payload)

    def tearDown(self) -> None:
        self.temp.cleanup()

    def _git(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(["git", "-c", "commit.gpgsign=false", *args], cwd=self.root, text=True, capture_output=True, check=True)

    def _tool(self, name: str, version: str) -> Path:
        suffix = ".cmd" if os.name == "nt" else ""
        path = Path(self.temp.name, name + suffix)
        if os.name == "nt":
            implementation = path.with_suffix(".py")
            implementation.write_text(
                "import sys\nprint(" + repr(version) + ")\n",
                encoding="utf-8",
            )
            path.write_text(f'@"{sys.executable}" "{implementation}" %*\n', encoding="utf-8")
        else:
            path.write_text(f"#!/bin/sh\necho '{version}'\n", encoding="utf-8")
            path.chmod(0o755)
        return path

    def _metadata_payload(self) -> dict[str, object]:
        package_id = "path+file:///fixture/pkg#0.1.0"
        return {
            "packages": [
                {
                    "id": package_id,
                    "name": "pkg",
                    "manifest_path": str(self.root / "pkg/Cargo.toml"),
                    "targets": [
                        {
                            "name": "pkg",
                            "kind": ["lib"],
                            "src_path": str(self.root / "pkg/src/lib.rs"),
                        }
                    ],
                }
            ],
            "workspace_members": [package_id],
            "workspace_root": str(self.root),
        }

    def _write_metadata(self, payload: dict[str, object]) -> None:
        self.metadata.write_text(json.dumps(payload), encoding="utf-8")

    def _cargo_tool(self) -> Path:
        suffix = ".cmd" if os.name == "nt" else ""
        path = Path(self.temp.name, "cargo" + suffix)
        implementation = path.with_suffix(".py") if os.name == "nt" else path
        implementation.write_text(
            """#!/usr/bin/env python3
import pathlib
import sys

args = sys.argv[1:]
if args == ["--version"]:
    print("cargo 1.100.0 (fixture)")
elif args == ["metadata", "--no-deps", "--locked", "--format-version", "1"]:
    print(pathlib.Path(%r).read_text(encoding="utf-8"))
else:
    print(f"unexpected cargo invocation: {args}", file=sys.stderr)
    raise SystemExit(2)
"""
            % str(self.metadata),
            encoding="utf-8",
        )
        if os.name == "nt":
            path.write_text(f'@"{sys.executable}" "{implementation}" %*\n', encoding="utf-8")
        else:
            path.chmod(0o755)
        return path

    def _digest(self, relative: str) -> str:
        return "sha256:" + hashlib.sha256((self.root / relative).read_bytes()).hexdigest()

    @staticmethod
    def _success(*command: str) -> dict[str, object]:
        return {
            "command": list(command),
            "exit_code": 0,
            "signal": None,
            "spawn_error": None,
            "timed_out": False,
            "stdout_truncated": False,
            "stderr_truncated": False,
        }

    def _probes(self, *, formatter_only: bool = False) -> list[dict[str, object]]:
        identity = [
            self._success("git", "rev-parse", "HEAD^{commit}"),
            self._success("git", "rev-parse", "HEAD^{tree}"),
            self._success("git", "status", "--porcelain=v1", "--untracked-files=all"),
        ]
        versions = [
            self._success(str(self.rustfmt), "--version"),
            self._success(str(self.cargo), "--version"),
        ]
        if not formatter_only:
            versions.append(self._success(str(self.rustc), "-Vv"))
        metadata = self._success(
            str(self.cargo), "metadata", "--no-deps", "--locked", "--format-version", "1",
            "--manifest-path", "Cargo.toml",
        )
        return [*identity, *versions, metadata, *copy.deepcopy(identity)]

    def _valid_payload(self) -> dict[str, object]:
        payload: dict[str, object] = {
            "schema_version": "rustfmt_check.v1",
            "receipt_kind": "rustfmt_check",
            "result": "pass",
            "subject": {"repository_sha": self.sha, "repository_tree_sha": self.tree},
            "inputs": {
                "cargo_toml_sha256": self._digest("Cargo.toml"),
                "cargo_lock_sha256": self._digest("Cargo.lock"),
                "rust_toolchain_sha256": self._digest("rust-toolchain.toml"),
                "rustfmt_toml_sha256": self._digest("rustfmt.toml"),
                "producer_sha256": self._digest("scripts/ci/rustfmt_check.py"),
                "cargo_version": "cargo 1.100.0 (fixture)",
                "rustfmt_version": "rustfmt 1.8.0-stable (fixture)",
                "rustc_version_verbose": self.rustc_output,
            },
            "workspace": {
                "manifest_count": 1,
                "target_count": 1,
                "manifests": [{"manifest": "pkg/Cargo.toml", "package": "pkg"}],
                "targets": [
                    {
                        "package": "pkg",
                        "name": "pkg",
                        "kind": ["lib"],
                        "source": "pkg/src/lib.rs",
                        "manifest": "pkg/Cargo.toml",
                    }
                ],
            },
            "commands": self._probes(),
            "runs": [{
                "manifest": "pkg/Cargo.toml", "package": "pkg", "status": "pass",
                **self._success(str(self.cargo), "fmt", "--manifest-path", "pkg/Cargo.toml", "--", "--check"),
            }],
            "findings": [],
            "instrument_failures": [],
            "findings_truncated": False,
        }
        self._resign(payload)
        return payload

    def _resign(self, payload: dict[str, object]) -> None:
        unsigned = {key: value for key, value in payload.items() if key != "evidence_sha256"}
        payload["evidence_sha256"] = "sha256:" + hashlib.sha256(verifier.canonical_json(unsigned)).hexdigest()

    def _write(self, payload: dict[str, object]) -> None:
        self.receipt.write_text(json.dumps(payload), encoding="utf-8")

    def _args(self, **changes: object) -> Namespace:
        values = dict(receipt=self.receipt, root=self.root, candidate_sha=self.sha, candidate_tree_sha=self.tree, producer=Path("scripts/ci/rustfmt_check.py"), rustfmt=self.rustfmt, rustc=self.rustc, cargo=self.cargo)
        values.update(changes)
        return Namespace(**values)

    def assert_rejected(self, mutate) -> None:
        broken = copy.deepcopy(self.payload)
        mutate(broken)
        self._resign(broken)
        self._write(broken)
        with self.assertRaises(verifier.VerificationError):
            verifier.verify(self._args())

    def test_formatter_only_is_explicit_and_cannot_substitute_for_toolchain_proof(self) -> None:
        args = self._args(formatter_only=True, rustc=None)
        with self.assertRaises(verifier.VerificationError):
            verifier.verify(args)
        del self.payload["inputs"]["rustc_version_verbose"]
        self.payload["inputs"]["tool_mode"] = "formatter-only"
        self._resign(self.payload)
        self._write(self.payload)
        with self.assertRaises(verifier.VerificationError):
            verifier.verify(args)
        self.payload["commands"] = self._probes(formatter_only=True)
        self._resign(self.payload)
        self._write(self.payload)
        verifier.verify(args)
        with self.assertRaises(verifier.VerificationError):
            verifier.verify(self._args())
        self.payload["inputs"]["rustc_version_verbose"] = self.rustc_output
        self._resign(self.payload)
        self._write(self.payload)
        with self.assertRaises(verifier.VerificationError):
            verifier.verify(args)

    def test_valid_receipt_passes(self) -> None:
        verifier.verify(self._args())

    def _relative_receipt_paths(self) -> tuple[Path, Path, Path]:
        relative = Path("target/receipts/rustfmt/rustfmt-check.json")
        # Receipt output is ignored, as it is in the real candidate worktree.
        (self.root / ".git/info/exclude").write_text("target/\n", encoding="utf-8")
        intended = self.root / relative
        foreign = Path(self.temp.name, "foreign")
        intended.parent.mkdir(parents=True)
        (foreign / relative).parent.mkdir(parents=True)
        return relative, intended, foreign

    def test_relative_receipt_selects_root_valid_control_over_foreign_stale(self) -> None:
        relative, intended, foreign = self._relative_receipt_paths()
        intended.write_bytes(self.receipt.read_bytes())
        stale = copy.deepcopy(self.payload)
        stale["subject"]["repository_sha"] = "f" * 40
        self._resign(stale)
        (foreign / relative).write_text(json.dumps(stale), encoding="utf-8")
        with chdir(foreign):
            verifier.verify(self._args(receipt=intended))
            verifier.verify(self._args(receipt=relative))
        # An absent CWD donor must not change successful root selection either.
        (foreign / relative).unlink()
        with chdir(foreign):
            verifier.verify(self._args(receipt=relative))

    def test_relative_receipt_refuses_stale_root_despite_foreign_valid_control(self) -> None:
        relative, intended, foreign = self._relative_receipt_paths()
        (foreign / relative).write_bytes(self.receipt.read_bytes())
        stale = copy.deepcopy(self.payload)
        stale["subject"]["repository_sha"] = "f" * 40
        self._resign(stale)
        intended.write_text(json.dumps(stale), encoding="utf-8")
        with chdir(foreign):
            with self.assertRaisesRegex(verifier.VerificationError, "subject does not match"):
                verifier.verify(self._args(receipt=relative))

    def test_relative_receipt_symlink_at_root_is_rejected(self) -> None:
        relative, intended, foreign = self._relative_receipt_paths()
        (foreign / relative).write_bytes(self.receipt.read_bytes())
        try:
            intended.symlink_to(self.receipt)
        except OSError as error:
            self.skipTest(f"symlinks unavailable: {error}")
        with chdir(foreign):
            with self.assertRaisesRegex(verifier.VerificationError, "non-symlink"):
                verifier.verify(self._args(receipt=relative))

    def test_non_mapping_receipt_sections_fail_controlled(self) -> None:
        self.receipt.write_text("[]", encoding="utf-8")
        with self.assertRaisesRegex(verifier.VerificationError, "receipt must be a JSON object"):
            verifier.verify(self._args())
        self.payload = self._valid_payload()
        self.assert_rejected(lambda value: value.update(inputs=[]))
        self.payload = self._valid_payload()
        self.assert_rejected(lambda value: value.update(workspace=[]))

    def test_recomputed_digest_non_pass_is_rejected(self) -> None:
        self.assert_rejected(lambda value: value.update(result="format_failure"))

    def test_schema_kind_and_canonical_digest_are_rejected(self) -> None:
        self.assert_rejected(lambda value: value.update(schema_version="rustfmt_check.v0"))
        self.payload = self._valid_payload()
        self.assert_rejected(lambda value: value.update(receipt_kind="other"))
        self.payload = self._valid_payload()
        self.payload["evidence_sha256"] = "sha256:" + "0" * 64
        self._write(self.payload)
        with self.assertRaisesRegex(verifier.VerificationError, "canonical evidence"):
            verifier.verify(self._args())

    def test_stale_identity_is_rejected(self) -> None:
        self.assert_rejected(lambda value: value["subject"].update(repository_sha="a" * 40))

    def test_input_digest_mismatch_is_rejected(self) -> None:
        self.assert_rejected(lambda value: value["inputs"].update(rustfmt_toml_sha256="sha256:" + "0" * 64))

    def test_tool_mismatch_is_rejected(self) -> None:
        self.assert_rejected(lambda value: value["inputs"].update(rustfmt_version="rustfmt 1.94.0"))

    def test_wrong_selected_toolchain_is_rejected(self) -> None:
        wrong = self._tool("rustc-wrong", "rustc 1.94.0 (fixture)\nrelease: 1.94.0")
        with self.assertRaisesRegex(verifier.VerificationError, "selected rustc"):
            verifier.verify(self._args(rustc=wrong))
        self.payload["inputs"]["rustc_version_verbose"] = "rustc 1.94.0 (fixture)\nrelease: 1.94.0"
        self._resign(self.payload)
        self._write(self.payload)
        with self.assertRaisesRegex(verifier.VerificationError, "pinned release"):
            verifier.verify(self._args(rustc=wrong))

    def test_matching_old_195_compiler_and_receipt_are_rejected(self) -> None:
        stale = "rustc 1.95.0 (fixture)\nrelease: 1.95.0"
        wrong = self._tool("rustc-old-195", stale)
        self.payload["inputs"]["rustc_version_verbose"] = stale
        self._resign(self.payload)
        self._write(self.payload)
        with self.assertRaisesRegex(verifier.VerificationError, "pinned release"):
            verifier.verify(self._args(rustc=wrong))

    def test_incomplete_and_failed_runs_are_rejected(self) -> None:
        self.assert_rejected(lambda value: value.update(runs=[]))
        self.payload = self._valid_payload()
        self.assert_rejected(lambda value: value["runs"][0].update(status="instrument_failure"))

    def test_malformed_nested_identities_are_rejected(self) -> None:
        mutations = (
            lambda value: (
                value["workspace"]["manifests"][0].update(manifest=None),
                value["runs"][0].update(manifest=None),
            ),
            lambda value: value["workspace"]["manifests"][0].update(package=""),
            lambda value: value["runs"][0].update(package=[]),
            lambda value: value["workspace"]["targets"][0].update(source={}),
            lambda value: value["workspace"]["targets"][0].update(package=None),
            lambda value: value["workspace"]["targets"][0].update(name=""),
            lambda value: value["workspace"]["targets"][0].update(manifest=[]),
            lambda value: value["workspace"]["targets"][0].update(kind=None),
            lambda value: value["workspace"]["targets"][0].update(kind=[]),
            lambda value: value["workspace"]["targets"][0].update(kind=[{}]),
        )
        for mutation in mutations:
            with self.subTest(mutation=mutation):
                self.payload = self._valid_payload()
                self.assert_rejected(mutation)

    def test_incoherent_target_and_duplicate_package_are_rejected(self) -> None:
        self.assert_rejected(
            lambda value: value["workspace"]["targets"][0].update(
                package="absent", manifest="absent/Cargo.toml"
            )
        )

        def duplicate_package(value) -> None:
            value["workspace"]["manifests"].append(
                {"manifest": "other/Cargo.toml", "package": "pkg"}
            )
            value["workspace"]["manifest_count"] = 2
            value["runs"].append(
                {"manifest": "other/Cargo.toml", "package": "pkg", "status": "pass"}
            )

        self.payload = self._valid_payload()
        self.assert_rejected(duplicate_package)

    def test_incoherent_counts_findings_and_truncation_are_rejected(self) -> None:
        self.assert_rejected(lambda value: value["workspace"].update(manifest_count=2))
        self.payload = self._valid_payload()
        self.assert_rejected(lambda value: value.update(findings=[{"path": "pkg/src/lib.rs"}]))
        self.payload = self._valid_payload()
        self.assert_rejected(lambda value: value.update(findings_truncated=True))

    def test_canonically_resigned_target_omission_is_rejected(self) -> None:
        metadata = self._metadata_payload()
        extra_target = {
            "name": "pkg-bin",
            "kind": ["bin"],
            "src_path": str(self.root / "pkg/src/main.rs"),
        }
        (self.root / "pkg/src/main.rs").write_text("fn main() {}\n", encoding="utf-8")
        self._git("add", "pkg/src/main.rs")
        self._git("commit", "-m", "add second target")
        self.sha = self._git("rev-parse", "HEAD").stdout.strip()
        self.tree = self._git("rev-parse", "HEAD^{tree}").stdout.strip()
        metadata["packages"][0]["targets"].append(extra_target)
        self._write_metadata(metadata)
        self.payload["subject"] = {
            "repository_sha": self.sha,
            "repository_tree_sha": self.tree,
        }
        receipt_target = {
            "package": "pkg",
            "name": "pkg-bin",
            "kind": ["bin"],
            "source": "pkg/src/main.rs",
            "manifest": "pkg/Cargo.toml",
        }
        self.payload["workspace"]["targets"].append(receipt_target)
        self.payload["workspace"]["target_count"] = 2
        self.payload["workspace"]["targets"].pop()
        self.payload["workspace"]["target_count"] = 1
        self._resign(self.payload)
        self._write(self.payload)
        with self.assertRaisesRegex(verifier.VerificationError, "targets do not match"):
            verifier.verify(self._args())

    def test_canonically_resigned_manifest_run_and_targets_omission_is_rejected(self) -> None:
        for path, content in {
            "other/Cargo.toml": '[package]\nname="other"\nversion="0.1.0"\n',
            "other/src/lib.rs": "pub fn other() {}\n",
        }.items():
            target = self.root / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(content, encoding="utf-8")
        self._git("add", "other")
        self._git("commit", "-m", "add second package")
        self.sha = self._git("rev-parse", "HEAD").stdout.strip()
        self.tree = self._git("rev-parse", "HEAD^{tree}").stdout.strip()
        metadata = self._metadata_payload()
        other_id = "path+file:///fixture/other#0.1.0"
        metadata["workspace_members"].append(other_id)
        metadata["packages"].append(
            {
                "id": other_id,
                "name": "other",
                "manifest_path": str(self.root / "other/Cargo.toml"),
                "targets": [
                    {
                        "name": "other",
                        "kind": ["lib"],
                        "src_path": str(self.root / "other/src/lib.rs"),
                    }
                ],
            }
        )
        self._write_metadata(metadata)
        self.payload["subject"] = {
            "repository_sha": self.sha,
            "repository_tree_sha": self.tree,
        }
        self.payload["workspace"]["manifests"].append(
            {"manifest": "other/Cargo.toml", "package": "other"}
        )
        self.payload["workspace"]["targets"].append(
            {
                "package": "other",
                "name": "other",
                "kind": ["lib"],
                "source": "other/src/lib.rs",
                "manifest": "other/Cargo.toml",
            }
        )
        self.payload["runs"].append(
            {"manifest": "other/Cargo.toml", "package": "other", "status": "pass"}
        )
        self.payload["workspace"]["manifest_count"] = 2
        self.payload["workspace"]["target_count"] = 2
        self.payload["workspace"]["manifests"].pop()
        self.payload["workspace"]["targets"].pop()
        self.payload["runs"].pop()
        self.payload["workspace"]["manifest_count"] = 1
        self.payload["workspace"]["target_count"] = 1
        self._resign(self.payload)
        self._write(self.payload)
        with self.assertRaisesRegex(verifier.VerificationError, "manifests do not match"):
            verifier.verify(self._args())

    def test_recomputed_digest_cannot_hide_bad_process_outcomes(self) -> None:
        for section in ("runs", "commands"):
            for field, value in (
                ("exit_code", 2), ("exit_code", False), ("exit_code", 0.0),
                ("signal", 9), ("spawn_error", "failed"), ("timed_out", True),
                ("timed_out", 0), ("stdout_truncated", True), ("stderr_truncated", True),
            ):
                with self.subTest(section=section, field=field, value=value):
                    self.assert_rejected(lambda obj: obj[section][-1].update({field: value}))
            with self.subTest(section=section, missing="signal"):
                self.assert_rejected(lambda obj: obj[section][-1].pop("signal"))

    def test_commands_must_cover_the_selected_manifest_tools_and_checkout(self) -> None:
        for command in (
            [str(self.cargo), "fmt", "--manifest-path", "other/Cargo.toml", "--", "--check"],
            [str(self.cargo), "fmt", "--manifest-path", "pkg/Cargo.toml"],
            ["other-cargo", "fmt", "--manifest-path", "pkg/Cargo.toml", "--", "--check"],
        ):
            with self.subTest(command=command):
                self.assert_rejected(lambda obj: obj["runs"][0].update(command=command))
        for description, change in (
            ("missing list", lambda obj: obj.pop("commands")),
            ("short list", lambda obj: obj["commands"].pop()),
            ("extra probe", lambda obj: obj["commands"].append(obj["commands"][0])),
            ("reordered", lambda obj: obj["commands"].reverse()),
            ("missing compiler", lambda obj: obj.update(commands=self._probes(formatter_only=True))),
            ("unlocked metadata", lambda obj: obj["commands"][6]["command"].remove("--locked")),
            ("mistyped manifest count", lambda obj: obj["workspace"].update(manifest_count=True)),
            ("mistyped target count", lambda obj: obj["workspace"].update(target_count=1.0)),
        ):
            with self.subTest(change=description):
                self.assert_rejected(change)

    def test_duplicate_process_field_must_not_hide_an_exit_status(self) -> None:
        data = json.dumps(self.payload)
        self.assertIn('"exit_code": 0', data)
        self.receipt.write_text(data.replace('"exit_code": 0', '"exit_code": 2, "exit_code": 0', 1))
        with self.assertRaises(verifier.VerificationError):
            verifier.verify(self._args())

    def test_dirty_tree_is_rejected(self) -> None:
        (self.root / "pkg/src/lib.rs").write_text("dirty\n", encoding="utf-8")
        with self.assertRaisesRegex(verifier.VerificationError, "not clean"):
            verifier.verify(self._args())

    def test_symlinked_input_is_rejected(self) -> None:
        producer = self.root / "scripts/ci/rustfmt_check.py"
        replacement = self.root / "producer-real.py"
        replacement.write_bytes(producer.read_bytes())
        producer.unlink()
        try:
            producer.symlink_to(replacement)
        except OSError as error:
            self.skipTest(f"symlinks unavailable: {error}")
        self._git("add", "scripts/ci/rustfmt_check.py", "producer-real.py")
        self._git("commit", "-m", "symlink fixture")
        self.sha = self._git("rev-parse", "HEAD").stdout.strip()
        self.tree = self._git("rev-parse", "HEAD^{tree}").stdout.strip()
        self.payload["subject"] = {
            "repository_sha": self.sha,
            "repository_tree_sha": self.tree,
        }
        self._resign(self.payload)
        self._write(self.payload)
        with self.assertRaisesRegex(verifier.VerificationError, "non-symlink"):
            verifier.verify(self._args())


if __name__ == "__main__":
    unittest.main()
