"""Coverage preserved by the native editor checks, without starting hosts on source PRs."""

import copy
from pathlib import Path
import re
import sys
import tempfile
import unittest
from unittest.mock import patch

import yaml

sys.path.insert(0, str(Path(__file__).resolve().parent))
import native_editors as editors


class EditorSelection(unittest.TestCase):
    def test_rust_and_extension_inputs_keep_their_owners(self):
        for path in (
            "crates/perl-lsp-perltidy/src/lib.rs",
            "crates/perl-lsp-perltidy/Cargo.toml",
            "crates/perl-dap/src/lib.rs",
            "crates/perllsp/src/main.rs",
            "Cargo.lock",
            "Cargo.toml",
            "xtask/tests/support/vim_host_runner.rs",  # #[path] in xtask/src/vim_host_run.rs
            "scripts/test/vim-host-save-format-driver.vim",
            "policy/lsp-client-support.toml",
        ):
            self.assertEqual(editors.selected([path]), ["vim-host"], path)
        for path in (
            "features.toml",
            "vscode-extension/src/extension.ts",
            ".github/actions/setup-vscode-toolchain/action.yml",
            ".github/workflows/vscode-installed-first-hour-windows.yml",
            ".github/workflows/vscode-current-source-linux-smoke.yml",
            ".github/workflows/ux-regression-gate.yml",
        ):
            self.assertEqual(editors.selected([path]), ["extension-tests"], path)
        self.assertEqual(
            editors.selected(["scripts/ci/native_editors.py"]), ["vim-host", "extension-tests"]
        )
        unrelated = ["README.md", "crates/perllsp/tests/example.rs", "xtask/tests/unrelated.rs"]
        self.assertEqual(editors.selected(unrelated), [])
        with self.assertRaisesRegex(ValueError, "unselected"):
            editors.run("vim-host", {"paths": unrelated}, None)

    def test_every_manual_host_and_typed_negative_control_is_retained_once(self):
        source = Path(".github/workflows/vim-hermetic-host.yml")
        steps = yaml.safe_load(source.read_bytes())["jobs"]["hermetic-host-run"]["steps"]
        manual = []
        for step in steps:
            command = step.get("run", "")
            if "editor-compat vim run" in command:
                args = dict(re.findall(r"--(journey|fixture-variant) ([\w-]+)", command))
                manual.append(
                    (args.get("journey", "host-lifecycle"), args.get("fixture-variant", "canonical"))
                )
        selected = [(j, v) for j, negatives in editors.JOURNEYS.items() for v in ("canonical", *negatives)]
        self.assertEqual(len(set(selected)), 18)
        self.assertCountEqual(selected, manual)
        self.assertEqual(editors.CELLS.keys(), editors.JOURNEYS.keys())

    def test_only_the_exact_prepared_dev_product_is_accepted(self):
        packet = dict(
            subject=dict(base="a" * 40, head="b" * 40, tree="c" * 40), run_id="7", run_attempt="1"
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            binary = root / "products/perllsp"
            binary.parent.mkdir()
            binary.write_bytes(b"verified")
            binary.chmod(0o700)
            row = dict(id="build:perllsp", package="perllsp", kind="product", profile="dev", features=[])
            proof = dict(row, status="passed", sha256=editors.sha256(binary))
            identity = dict(packet["subject"], run_id="7", run_attempt="1")
            product = dict(
                schema="queue-product.v1",
                subject=identity,
                plan={"obligations": [row]},
                status="passed",
                results=[proof],
            )

            def prepared(*names):
                return editors.prepared(packet, product, root, names)

            self.assertEqual(prepared("perllsp"), {"perllsp": binary})
            with self.assertRaises(ValueError):
                prepared("perllsp", "xtask")
            for obj, delta in (
                (identity, {"tree": "f" * 40}),
                (identity, {"run_attempt": "2"}),
                (proof, {"status": "failed"}),
                (proof, {"features": ["wrong"]}),
                (row, {"profile": "test"}),
                (product, {"results": [proof, proof]}),
            ):
                with patch.dict(obj, delta), self.assertRaises(ValueError):
                    prepared("perllsp")
            binary.write_bytes(b"substituted")
            with self.assertRaisesRegex(ValueError, "changed prepared perllsp"):
                prepared("perllsp")


class EditorObservations(unittest.TestCase):
    def test_vim_rejects_lost_cells_and_overclaims(self):
        head, digest = "a" * 40, "b" * 64
        for journey, special, state in (
            ("recovery-generations", "recovery.unexpected_exit", "partial"),
            ("host-reopen-lifecycle", "lifecycle.workspace_or_session_reopen", "unsupported"),
            ("save-format", "save.failure", "pass"),
        ):
            cells = [
                dict(id="vim.vim_lsp." + name, result="pass") for name in editors.CELLS[journey].split()
            ]
            (target,) = [c for c in cells if c["id"].endswith(special)]
            target.update(result=state, limitation="observed_disposition=fail")
            server = dict(build_revision=head, artifact_sha256="sha256:" + digest)
            receipt = dict(
                schema_version="editor_client_compat.v1",
                candidate_sha=head,
                server=server,
                result="partial" if state == "partial" else "pass",
                process_cleanup="pass",
                journey=cells,
            )
            editors.validate_vim(receipt, journey, "canonical", head, digest)
            for obj, change in (
                (receipt, {"candidate_sha": "c" * 40}),
                (server, {"artifact_sha256": "sha256:" + "e" * 64}),
                (receipt, {"process_cleanup": "not_proven"}),
                (receipt, {"journey": cells[:-1]}),
                (receipt, {"journey": cells + [target]}),
                (target, {"result": "pass", "limitation": "observed_disposition=pass"}),
            ):
                with patch.dict(obj, change), self.assertRaises(ValueError):
                    editors.validate_vim(receipt, journey, "canonical", head, digest)
            with self.assertRaisesRegex(ValueError, "accepted"):
                editors.validate_vim(receipt, journey, "wrong_root_decoy", head, digest)

    def test_jest_must_run_every_compiled_unit_suite_and_case(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            test = root / "src/test/example.test.ts"
            test.parent.mkdir(parents=True)
            test.touch()
            case = dict(status="passed")
            suite = dict(
                name=str(root / "out-test/test/example.test.js"), status="passed", assertionResults=[case]
            )
            report = dict(
                success=True,
                numPassedTests=1,
                numTotalTests=1,
                numPassedTestSuites=1,
                numTotalTestSuites=1,
                testResults=[suite],
            )
            editors.validate_jest(report, root)
            for obj, delta in (
                (case, {"status": "pending"}),
                (suite, {"assertionResults": []}),
                (report, {"numTotalTests": 2}),
                (report, {"testResults": [suite, copy.deepcopy(suite)]}),
            ):
                with patch.dict(obj, delta), self.assertRaises(ValueError):
                    editors.validate_jest(report, root)
            (test.parent / "missing.test.ts").touch()
            with self.assertRaisesRegex(ValueError, "incomplete Jest"):
                editors.validate_jest(report, root)

    def test_node_skips_are_disclosed_and_bounded(self):
        log = "ℹ tests 2\nℹ pass 2\nℹ fail 0\nℹ cancelled 0\nℹ skipped 0\nℹ todo 0\n"
        self.assertEqual(editors.node_results(log), {"total": 2, "passed": 2, "skipped": []})
        skipped = log.replace("pass 2", "pass 1").replace("skipped 0", "skipped 1")
        for invalid in (
            "",
            skipped,
            skipped + "﹣ required case (1ms) # SKIP\n",
            log.replace("todo 0", "todo 1"),
        ):
            with self.assertRaises(ValueError):
                editors.node_results(invalid)


if __name__ == "__main__":
    unittest.main()
