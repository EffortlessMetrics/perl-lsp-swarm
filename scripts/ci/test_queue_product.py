"""Compiler-free selection and evidence controls for the native Rust worker."""

from __future__ import annotations

import copy
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import sys
import time
import unittest

if __package__:
    from . import queue_product as queue, queue_product_plan as selector, queue_product_run as runner
else:
    import queue_product as queue
    import queue_product_plan as selector
    import queue_product_run as runner


class SelectionTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.metadata = json.loads(
            subprocess.check_output(
                ["cargo", "metadata", "--offline", "--no-deps", "--format-version", "1", "--locked"]
            )
        )
        cls.ws = selector.Workspace(Path.cwd(), cls.metadata)
        cls.policy = queue.portfolio(lambda path: Path(path).read_bytes())

    def selected(self, *paths, installed=True):
        return selector.plan(self.ws, selector.select(self.ws, paths, installed), self.policy)

    @staticmethod
    def cases(plan):
        return {
            (r["package"], s["kind"], s["name"], tuple(r["features"]))
            for r in plan["obligations"]
            if r["kind"] == "test"
            for s in r["suites"]
        }

    def test_initial_addition_is_ci_only_but_cannot_exempt_later_changes(self):
        paths = (
            "docs/ci/queue-product.md",
            "scripts/ci/queue_product_plan.py",
            ".github/workflows/native-queue.yml",
            "tests/test_docs_agents_contract_workflows.py",
            "scripts/bash_binary.py",
        )
        initial = self.selected(*paths, installed=False)
        self.assertFalse(initial["source"] or initial["wide"])
        self.assertEqual(
            self.cases(initial),
            {("xtask", "test", name, ()) for name in selector.WORKFLOW_CONTRACTS},
        )
        self.assertEqual(set(self.selected(*paths)["consumers"]), set(self.ws.packages))
        mixed = self.selected(*paths, "crates/perl-token/tests/conformance_guards.rs", installed=False)
        self.assertIn(("perl-token", "test", "conformance_guards", ()), self.cases(mixed))

    def test_editor_consumers_share_exactly_one_normal_server(self):
        for paths, expected in [
            (["vscode-extension/src/extension.ts"], ["perllsp"]),
            (["xtask/tests/support/vim_host_runner.rs"], ["perllsp", "xtask"]),
            ([".github/workflows/vscode-first-hour.yml", "xtask/src/vim_host_run.rs"], ["perllsp", "xtask"]),
            (["docs/ci/readme.md"], []),
        ]:
            with self.subTest(paths=paths):
                plan = self.selected(*paths)
                self.assertEqual(
                    [r["package"] for r in plan["obligations"] if r["kind"] == "product"], expected
                )
                if "xtask/tests/support/vim_host_runner.rs" in paths:
                    self.assertFalse(plan["wide"])
                    self.assertTrue(set(selector.VIM_CONTRACTS) <= {n for _, _, n, _ in self.cases(plan)})
                    self.assertLess(len(self.cases(plan)), 20)

    def test_non_cargo_inputs_reach_their_exact_xtask_integration_owners(self):
        for path, target in (
            (".ci/schemas/ci-route-plan.v1.schema.json", "ci_route_plan_canonical"),
            ("crates/perl-lsp-rs/tests/core_facade_contract.rs", "lsp_internal_dependency_layers"),
            ("scripts/ci/classify-ripr-lane-termination", "ripr_e1_gap_precision_recall"),
            ("scripts/ci/classify-ripr-lane-termination", "classifier_scale"),
            ("vscode-extension/package.json", "vscode_extension_types_fence"),
            (".github/dependabot.yml", "vscode_extension_types_fence"),
            (".ci/policies/required-checks.toml", "required_context_binding_contract"),
            (".github/workflows/post-merge-status.yml", "post_merge_status_regen_tests"),
            (".github/workflows/release.yml", "release_package_channel_fanout"),
            (".github/workflows/badge-endpoints.yml", "badge_ripr_version_contract"),
            (".github/workflows/ripr.yml", "workflow_head_freshness_supersession"),
            (".github/workflows/vim-hermetic-host.yml", "vim_host_save_format_contract"),
        ):
            with self.subTest(path=path, target=target):
                plan = self.selected(path)
                self.assertIn(("xtask", "test", target, ()), self.cases(plan))
                self.assertFalse(plan["wide"])
        paths = (
            "crates/perl-lsp-rs/tests/core_facade_contract.rs",
            ".github/workflows/post-merge-status.yml",
            "vscode-extension/package.json",
        )
        scope = selector.select(self.ws, paths, True)
        covered = {("xtask", "post_merge_status_regen_tests")}
        plan = selector.plan(self.ws, scope, self.policy, covered)
        self.assertEqual(plan["covered_by_merge_surface"], [["xtask", "post_merge_status_regen_tests"]])
        cases = self.cases(plan)
        self.assertNotIn(("xtask", "test", "post_merge_status_regen_tests", ()), cases)
        for package, target in (
            ("perl-lsp-rs", "core_facade_contract"),
            ("xtask", "lsp_internal_dependency_layers"),
            ("xtask", "vscode_extension_types_fence"),
            ("xtask", "post_merge_status_cache_contract"),
        ):
            self.assertIn((package, "test", target, ()), cases)

    def test_manifest_modules_never_narrow_an_independent_source_obligation(self):
        def xtask_suite(*paths):
            plan = self.selected(*paths)
            return next(
                s
                for r in plan["obligations"]
                for s in r.get("suites", ())
                if s["kind"] == "bin" and s["name"] == "xtask"
            )

        manifest = "crates/perl-token/Cargo.toml"
        release = ".github/workflows/release.yml"
        self.assertEqual(xtask_suite(release)["module_filters"], ["tasks::release_artifact_check::"])
        self.assertEqual(set(xtask_suite(manifest, release)["module_filters"]), selector.MANIFEST_MODULES)
        full = xtask_suite(manifest, "xtask/src/tasks/ci_scope.rs")
        self.assertNotIn("module_filters", full)
        self.assertEqual(set(full["required_modules"]), selector.CONTROL_MODULES | selector.MANIFEST_MODULES)
        status = self.cases(self.selected("docs/project/status/index.md"))
        self.assertEqual(status, {("xtask", "bin", "generated-status-contract", ())})

    def test_dap_source_selects_the_checks_its_wave_h_suite_used_to_nest(self):
        # wave_h_workspace_verification once ran these through nested Cargo,
        # which a prepared runtime refuses. The plan must keep running them.
        plan = self.selected("crates/perl-dap/src/lib.rs")
        argv = {row["id"]: row["argv"] for row in plan["obligations"]}
        self.assertLessEqual({"perl-lsp-rs", "perl-lsp-rs-core", "perl-dap"}, set(argv["consumers"]))
        self.assertIn("build:perl-dap", argv)
        lint = argv["lint:lib"]
        self.assertIn("perl-dap", lint)
        self.assertEqual(lint[lint.index("--") + 1 :][:2], ["-D", "warnings"])

    def test_xtask_source_runs_its_integration_roots_and_reports_each_omission(self):
        roots = set(self.ws.members("xtask", "test"))
        omitted = set(selector.XTASK_OUTSIDE_SOURCE)
        self.assertLess(omitted, roots)

        def ran(plan):
            return {name for pkg, kind, name, _ in self.cases(plan) if (pkg, kind) == ("xtask", "test")}

        source = self.selected("xtask/src/tasks/ci_scope.rs")
        self.assertEqual(ran(source), roots - omitted)
        self.assertEqual({k.removeprefix("xtask:") for k in source["outside_source"]}, omitted)
        self.assertTrue(all(source["outside_source"].values()))

        # A root that others include as a module runs itself and all of them.
        self.assertIn("git_test_support", ran(source))
        self.assertEqual(ran(self.selected("xtask/tests/git_test_support.rs")), roots)

        # The required merge surface runs an omitted root, so it is not an omission there.
        covered = {("xtask", name) for name in omitted}
        scope = selector.select(self.ws, ("xtask/src/tasks/ci_scope.rs",), True)
        surface = selector.plan(self.ws, scope, self.policy, covered)
        self.assertEqual(surface["outside_source"], {})
        self.assertEqual(surface["covered_by_merge_surface"], [list(pair) for pair in sorted(covered)])
        self.assertEqual(ran(surface), roots - omitted)

        # A repair of an omitted root must be proved by its own change.
        for name in sorted(omitted):
            with self.subTest(name=name):
                self.assertIn(name, ran(self.selected(f"xtask/tests/{name}.rs")))
        mixed = self.selected("xtask/src/tasks/ci_scope.rs", "xtask/tests/lsp_jsonrpc_dependency_probe.rs")
        self.assertIn("lsp_jsonrpc_dependency_probe", ran(mixed))
        self.assertEqual(mixed["outside_source"], {})

        self.assertEqual(self.selected("crates/perl-token/src/lib.rs")["outside_source"], {})

    def test_contract_inputs_outside_cargo_select_the_test_that_reads_them(self):
        publication = {("xtask", "test", "shift_left_publication_contract", ())}
        for path in (*selector.PUBLICATION_INPUTS, ".github/workflows/agent-flow-control-plane.yml"):
            with self.subTest(path=path):
                self.assertTrue((self.ws.root / path).is_file())
                self.assertLessEqual(publication, self.cases(self.selected(path)))

        # Read the declared generators from the manifest, so the lists cannot drift.
        manifests = sorted(self.ws.root.glob(".ci/fixtures/zed-*/source-authority.v1.json"))
        self.assertTrue(manifests)
        packets = [path.relative_to(self.ws.root).as_posix() for path in manifests]
        packets += [str(Path(path).with_name("manifest.toml")) for path in packets]
        declared = [row["path"] for path in manifests for row in json.loads(path.read_text())["generators"]]
        self.assertTrue(declared)
        authority = {("xtask", "test", "zed_source_authority", ())}
        for path in (*packets, ".github/workflows/zed-integration-candidate.yml", "scripts/zed_host/new_undeclared.py", *declared):
            with self.subTest(path=path):
                self.assertLessEqual(authority, self.cases(self.selected(path)))

    def test_vim_production_and_editor_inputs_prepare_both_normal_binaries_once(self):
        for path in (
            "crates/perl-lsp-perltidy/src/lib.rs",
            "crates/perl-parser-core/Cargo.toml",
            "crates/perl-workspace/build.rs",
            "scripts/test/vim-host-driver.vim",
            "xtask/src/vim_host_run.rs",
            ".github/workflows/vim-hermetic-host.yml",
        ):
            with self.subTest(path=path):
                plan = self.selected(path)
                ids = [row["id"] for row in plan["obligations"]]
                for binary in ("perllsp", "xtask"):
                    self.assertEqual(ids.count("build:" + binary), 1)
        for path in (
            "docs/intro.md",
            "xtask/tests/vim_host_runner_contract.rs",
            "crates/pkg/tests/a.rs",
        ):
            self.assertFalse(selector.requires_vim([path]))

    def test_parser_source_selects_the_lint_its_occupancy_suite_used_to_nest(self):
        rows = {r["id"]: r for r in self.selected("crates/perl-parser/src/lib.rs")["obligations"]}
        argv = rows["lint:collapsible-if"]["argv"]
        self.assertIn("--all-targets", argv)
        self.assertEqual(argv[-2:], ["-D", "clippy::collapsible_if"])
        self.assertNotIn("lint:collapsible-if", {
            r["id"] for r in self.selected("crates/perl-dap/src/lib.rs")["obligations"]
        })

    def test_rename_delete_and_mixed_helper_widen_the_same_package(self):
        exact = "crates/perl-dap/tests/eval_ref_cache_miss_resume_tests.rs"
        direct = self.selected(exact)
        self.assertEqual(
            self.cases(direct),
            {("perl-dap", "test", "eval_ref_cache_miss_resume_tests", ("test-helpers",))},
        )
        widened = self.selected(exact, "crates/perl-dap/tests/common/helpers.rs")
        self.assertEqual(len(self.cases(widened)), len(self.ws.members("perl-dap", "test")))
        self.assertEqual(widened, self.selected("crates/perl-dap/tests/common/helpers.rs", exact))
        removed = self.selected("crates/perl-dap/tests/old.rs", exact)
        self.assertEqual(self.cases(widened), self.cases(removed))
        self.assertIn(("perl-dap", "test", "dap_exact_session_matrix", ()), self.cases(removed))
        self.assertIn(("perl-dap", "test", "dap_lifecycle_matrix_tests", ()), self.cases(removed))

    def test_behavioral_consumers_and_incremental_profiles(self):
        cases = self.cases(self.selected("crates/perl-ast/src/lib.rs"))
        for expected in [
            ("perl-parser", "test", "parser_accuracy_e2e", ()),
            ("perl-parser", "test", "incremental_parse_snapshot", ("incremental",)),
            ("perl-parser", "test", "perl_parse_cli", ("cli",)),
            ("perl-parser-core", "test", "postfix_hash_slice_tests", ()),
            ("perl-lsp-rs", "test", "lsp_smoke", ()),
            ("perl-lsp-rs", "test", "lsp_api_contracts", ()),
            ("perl-lsp-rs", "test", "semantic_definition", ()),
            (
                "perl-lsp-rs",
                "test",
                "pending_parse_provider_freshness_tests",
                ("expose_lsp_test_api", "workspace"),
            ),
            ("perl-dap", "test", "dap_step_through_tests", ("test-helpers",)),
            ("perllsp", "test", "lsp_critic_native_only_process", ()),
        ]:
            self.assertIn(expected, cases)
        shared = self.selected("crates/perl-workspace/src/lib.rs")
        self.assertTrue({"perllsp", "perl-dap"} <= set(shared["runtime_packages"]))
        self.assertIn("xtask", self.ws.affected({"perl-parser"}))

    def test_lsp_smoke_requires_the_actual_cases_including_registry_only_edits(self):
        registry = Path("crates/perl-lsp-rs/tests/lsp_client_support_registry.rs")
        declared = set(re.findall(r"^#\[test\]\s+fn (\w+)\(", registry.read_text(), re.M))
        self.assertEqual(set(selector.REGISTRY_CASES), declared)
        children = Path("xtask/src/tasks/lsp_smoke_atomic.rs").read_text()
        for path in (
            "crates/perl-ast/src/lib.rs",
            "crates/perl-dap/src/lib.rs",
            "crates/perl-lsp-rs-core/src/lib.rs",
            "Cargo.lock",
            "policy/lsp-client-support.toml",
            "docs/project/status/lsp_clients.md",
            "docs/how-to/EDITOR_SETUP.md",
            "docs/receipts/lsp-clients/actual/vim.json",
            "vscode-extension/README.md",
            registry.as_posix(),
        ):
            with self.subTest(path=path):
                plan = self.selected(path)
                suites = {
                    s["name"]: s
                    for r in plan["obligations"]
                    if r.get("package") == "perl-lsp-rs"
                    for s in r.get("suites", ())
                }
                self.assertNotIn("lsp_client_support_registry", suites)
                api = suites["lsp_api_contracts"]["required_cases"]
                self.assertEqual(api, ["test_text_document_sync_option_keys_use_lsp_camel_case"])
                semantic = set(suites["semantic_definition"]["required_cases"])
                additional = semantic - {"client_support_registry::" + name for name in declared}
                self.assertEqual(len(semantic), 4 + len(declared))
                self.assertEqual(len(additional), 4)
                for name in additional:
                    self.assertIn('"' + name + '"', children)
                for key in ("lsp_api_contracts", "semantic_definition"):
                    expected = set(suites[key]["required_cases"])
                    runner.require_cases(suites[key], expected)
                    for name in expected:
                        with self.assertRaisesRegex(ValueError, "mandatory runtime cases"):
                            runner.require_cases(suites[key], expected - {name} | {"unrelated"})

    def test_gated_lsp_suites_have_runnable_feature_contexts(self):
        required = {
            "answers_during_first_scan": ("expose_lsp_test_api", "workspace"),
            "error_recovery_analysis_tests": ("expose_lsp_test_api",),
            "execute_command_mutation_hardening_public_api_tests": ("legacy-runner",),
            "test_api_protocol_product_exclusion_tests": ("expose_lsp_test_api",),
            "utf16_round_trip_tests": ("utf16-complete",),
            "workspace_e2e_test": ("expose_lsp_test_api", "workspace"),
            "workspace_uri_edge_cases_test": ("expose_lsp_test_api", "workspace"),
        }
        for name, features in required.items():
            with self.subTest(target=name):
                plan = self.selected(f"crates/perl-lsp-rs/tests/{name}.rs")
                actual = [f for pkg, _, target, f in self.cases(plan) if pkg == "perl-lsp-rs" and target == name]
                self.assertEqual(actual, [features])

    def test_deep_stack_reservations_name_real_targets(self):
        self.assertLessEqual(runner.DEEP_STACK, self.ws.targets.keys())

    def test_supported_portfolio_is_nonempty_without_all_features(self):
        broad = self.selected("Cargo.lock")
        expected = self.cases(broad)
        self.assertEqual(set(broad["consumers"]), set(self.ws.packages))
        for pkg, kind, name in (
            ("xtask", "lib", "xtask"),
            ("xtask", "bin", "xtask"),
            ("perl-core-test-runner", "bin", "perl-core-test-runner"),
            ("perl-core-test-runner", "test", "cli"),
            ("perl-lsp-ux-tests", "test", "ux_process_lifecycle_e2e"),
        ):
            self.assertIn((pkg, kind, name, ()), expected)
        rows = {r["id"]: r for r in broad["obligations"]}
        self.assertTrue(
            {
                "build:perllsp",
                "build:perl-dap",
                "parser:minimal",
                "parser:incremental",
                "lint:kernel",
                "lint:lib",
                "lint:bins",
                "doc:xtask",
            }
            <= rows.keys()
        )
        self.assertIn("--no-default-features", rows["parser:minimal"]["argv"])
        self.assertNotIn("--features", rows["parser:minimal"]["argv"])
        self.assertIn("incremental", rows["parser:incremental"]["argv"])
        self.assertTrue(any(r["kind"] == "examples" for r in rows.values()))
        self.assertTrue(
            all("--all-features" not in r["argv"] and "--locked" in r["argv"] for r in rows.values())
        )
        self.assertEqual(self.selected("unknown/product")["obligations"], broad["obligations"])

    def test_ux_uses_one_normal_product_and_active_default_scenarios(self):
        for path in ("crates/perllsp/src/lib.rs", "tests/ux/input", "scripts/ux-record.py"):
            plan = self.selected(path)
            cases = self.cases(plan)
            ux = {name for pkg, kind, name, _ in cases if pkg == selector.UX and kind == "test"}
            self.assertEqual(ux, set(self.ws.members(selector.UX, "test")) - selector.UX_DEEP)
            self.assertEqual([r["id"] for r in plan["obligations"]].count("build:perllsp"), 1)

    def test_metadata_loss_and_duplicate_target_are_rejected(self):
        data = copy.deepcopy(self.metadata)
        data["packages"].pop()
        with self.assertRaisesRegex(ValueError, "incomplete"):
            selector.Workspace(Path.cwd(), data)
        data = copy.deepcopy(self.metadata)
        targets = data["packages"][0]["targets"]
        targets.append(targets[0])
        with self.assertRaisesRegex(ValueError, "ambiguous target"):
            selector.Workspace(Path.cwd(), data)

    def test_removing_selected_suite_cannot_conserve_old_plan(self):
        old = self.selected("Cargo.lock")
        narrower = copy.deepcopy(old)
        row = next(r for r in narrower["obligations"] if len(r.get("suites", ())) > 1)
        row["suites"].pop()
        with self.assertRaisesRegex(ValueError, "conserve"):
            queue.conserve(old, narrower)
        queue.conserve(old, old)

    def test_renderer_is_required_on_inputs_and_preserves_mixed_product_work(self):
        for path in selector.CHANGIE_INPUTS:
            scope = selector.select(self.ws, [path], True)
            self.assertIn(selector.CHANGIE, scope.tests)
            if not path.startswith("xtask/"):
                self.assertFalse(scope.source or scope.wide)
        scope = selector.select(self.ws, [".changie.yaml", "crates/perl-token/src/lib.rs"], True)
        self.assertEqual(scope.source, {"perl-token"})
        self.assertEqual(scope.tests, {selector.CHANGIE})
        for unrelated in (
            "docs/changelog.md",
            "policy/changelog.toml.bak",
            ".changes/unreleased/a.yaml",
        ):
            self.assertNotIn(selector.CHANGIE, selector.select(self.ws, [unrelated], True).tests)

    def test_module_deduplication_requires_an_intact_terminal_cfg_test_boundary(self):
        for owner in queue.MODULE_COMMANDS:
            path = Path(f"xtask/src/tasks/{owner}.rs")
            before = path.read_text(encoding="utf-8").encode()
            change = b'mod tests {\n    // new fixture\n    const DATA: &str = r##"}"##;\n'
            after = before.replace(b"mod tests {\n", change)
            self.assertTrue(queue.terminal_test_edit(before, after))
            for corrupt in (
                b"// production\n" + after,
                after.replace(b"#[cfg(test)]", b"#[cfg(any())]"),
                after.replace(b"mod tests {", b"mod others {"),
                after.replace(b"#[test]", b"#[ignore] #[test]", 1),
                after.replace(b"#[test]", b"", 1),
                after.replace(b"#[test]", b"#[cfg(any())] #[test]", 1),
                after.replace(b"// new fixture", b"} fn escapes() {} mod replacement {"),
                after + b"fn trailing_production() {}\n",
                after[:-2],
            ):
                self.assertFalse(queue.terminal_test_edit(before, corrupt))

    def test_merge_surface_deduplicates_only_bound_complete_commands(self):
        digest = "a" * 40
        source = Path(queue.MERGE_SURFACE).read_bytes()
        names = [
            s.split(": ", 1)[1]
            for s in source.decode().splitlines()
            if s.startswith("# required merge surface command ")
        ]
        receipt = dict(
            kind="required_merge_surface_admission",
            result="pass",
            head=digest,
            head_at_receipt=digest,
            tracked_tree_clean=True,
            exit_code=0,
            script_sha256=hashlib.sha256(source).hexdigest(),
            command_names=names,
            commands_required=len(names),
            commands_attempted=len(names),
        )
        with tempfile.TemporaryDirectory() as tmp:
            file = Path(tmp) / "proof.json"
            file.write_text(json.dumps(receipt))
            covered = queue.covered_by_surface(file, digest)
            self.assertIn(("xtask", "post_merge_status_regen_tests"), covered)
            self.assertNotIn(("xtask", "gate_policy_profile_tests"), covered)
            self.assertNotIn(("xtask", "xtask"), covered)
            with self.assertRaises(ValueError):
                queue.covered_by_surface(file, "b" * 40)
            file.write_text(json.dumps(dict(receipt, commands_attempted=len(names) - 1)))
            with self.assertRaises(ValueError):
                queue.covered_by_surface(file, digest)


class EvidenceTests(unittest.TestCase):
    def test_lsp_limits_are_local_to_the_selected_harness(self):
        base = {"RUST_TEST_THREADS": "4"}

        def env(kind, name, package="perl-lsp-rs"):
            return runner.suite_env(package, {"kind": kind, "name": name}, base)

        for package, kind, name in runner.DEEP_STACK:
            with self.subTest(package=package, name=name):
                reserved = {**base, "RUST_MIN_STACK": str(16 << 20)}
                self.assertEqual(env(kind, name, package), reserved)
                self.assertEqual(env("bin", name, package), base)
                self.assertEqual(env(kind, name, "other"), base)
        library = env("lib", "perl_lsp")
        self.assertEqual(library["RUST_MIN_STACK"], str(16 << 20))
        self.assertEqual(library["RUST_TEST_THREADS"], "2")
        self.assertEqual(env("test", "lsp_behavioral_tests"), library)
        for name in ("pending_parse_provider_freshness_tests", "pull_diagnostics_freshness_tests"):
            self.assertEqual(env("test", name), {"RUST_TEST_THREADS": "2"})
        for name in ("semantic_definition", "lsp_api_contracts"):
            self.assertEqual(env("test", name), {"RUST_TEST_THREADS": "1"})
        self.assertEqual(env("lib", "perl_lsp", "other"), base)
        self.assertEqual(env("test", "perl_lsp"), {"RUST_TEST_THREADS": "2"})
        self.assertEqual(base, {"RUST_TEST_THREADS": "4"})

    def test_runtime_requires_exact_case_identities_and_nonzero_execution(self):
        log = "ok a\nignored b\n"
        summary = "test result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out;\n"
        nested = "test a ... ok\n" + summary + "\nok\n" + summary
        for transcript in (log, "ok a\nignored: an explicit reason b\n"):
            self.assertEqual(runner.evidence({"a", "b"}, {"b"}, transcript, nested)["passed_cases"], 1)
        for records, output in [
            ("", summary),
            (log.replace("ok a", "ok c"), summary),
            (log, summary.replace("1 passed", "2 passed")),
            ("ok a\n" + log, summary),
            (log + "unexpected\n", summary),
            (log, summary.replace("0 filtered", "1 filtered")),
            (log, ""),
            (log, summary + "test result: FAILED\n"),
        ]:
            with self.assertRaises(ValueError):
                runner.evidence({"a", "b"}, {"b"}, records, output)
        with self.assertRaises(ValueError):
            runner.evidence(set(), set(), "", "")
        with self.assertRaises(ValueError):
            runner.listed("a: test\na: test\n")
        names = "tasks::target::a: test\nother::tasks::target::a: test\n"
        self.assertEqual(runner.listed(names, ["tasks::target::"]), {"tasks::target::a"})
        with self.assertRaises(ValueError):
            runner.listed(names + names, ["tasks::target::"])
        self.assertEqual(
            runner.evidence({"a", "b"}, {"b"}, log, summary.replace("0 filtered", "3 filtered"), 3)[
                "passed_cases"
            ],
            1,
        )
        with self.assertRaises(ValueError):
            runner.evidence({"a", "b"}, {"b"}, log, summary, 3)

    def test_replaced_missing_or_nonexecutable_preparation_refuses(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            binary = root / "product"
            binary.write_bytes(b"original")
            binary.chmod(0o755)
            prepared = runner.Executable.bind(binary)
            prepared.verify()
            binary.write_bytes(b"changed bytes")
            with self.assertRaises(ValueError):
                prepared.verify()
            binary.unlink()
            with self.assertRaises(OSError):
                prepared.verify()
            if os.name == "posix":
                binary.write_bytes(b"original")
                binary.chmod(0o644)
                with self.assertRaises(ValueError):
                    runner.Executable.bind(binary)
                binary.chmod(0o755)
                alias = root / "alias"
                alias.symlink_to(binary)
                with self.assertRaises(ValueError):
                    runner.Executable.bind(alias)

    def test_feature_off_context_includes_only_declared_local_feature_closure(self):
        features = {
            "default": ["workspace"],
            "workspace": [],
            "incremental": ["helper"],
            "helper": ["dep:helper"],
        }
        self.assertEqual(runner.enabled_features(features, []), set())
        self.assertEqual(runner.enabled_features(features, ["incremental"]), {"helper", "incremental"})

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux process group boundary")
    def test_deadline_stops_worker_and_its_unstarted_work(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(subprocess.TimeoutExpired):
                runner.execute(
                    [sys.executable, "-c", "import time;time.sleep(60)"],
                    env=os.environ,
                    cwd=Path(tmp),
                    deadline=time.monotonic() + 0.2,
                )
            with self.assertRaises(TimeoutError):
                runner.execute(["does-not-exist"], env=os.environ, cwd=Path(tmp), deadline=0)

    def test_wrong_profile_foreign_package_and_missing_product_refuse(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            target = root / "target/debug/perllsp"
            target.parent.mkdir(parents=True)
            target.write_bytes(b"binary")
            target.chmod(0o755)
            record = {
                "target": {"kind": ["bin"], "name": "perllsp", "src_path": "src/main.rs"},
                "profile": {"test": False, "opt_level": "0", "debug_assertions": True},
                "package_id": "perllsp-v1",
                "features": ["default"],
                "executable": str(target),
                "filenames": [str(target)],
            }
            worker = object.__new__(runner.Worker)
            worker.root = root
            worker.optimization = {False: "0"}
            worker.ws = type(
                "Fixture",
                (),
                {
                    "packages": {"perllsp": {"id": "perllsp-v1"}},
                    "targets": {("perllsp", "bin", "perllsp"): record["target"]},
                },
            )()

            def bind(records):
                return worker.artifact(records, {"package": "perllsp"}, "bin", "perllsp", test=False)

            self.assertEqual(bind([record])[0].path, target)
            for units in (
                [],
                [record, record],
                [dict(record, package_id="stale")],
                [dict(record, filenames=[])],
                [dict(record, filenames=[str(root / "other")])],
                [dict(record, profile=dict(record["profile"], test=True))],
                [dict(record, profile=dict(record["profile"], opt_level="3"))],
                [dict(record, executable=str(root / "target/release/perllsp"))],
            ):
                with self.assertRaises(ValueError):
                    bind(units)
            target.unlink()
            with self.assertRaises(OSError):
                bind([record])

    def test_a_foreign_test_binary_inside_the_build_directory_is_not_a_match(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            folder = root / "build/debug/build/demo/0123456789abcdef/out"
            folder.mkdir(parents=True)
            worker = object.__new__(runner.Worker)
            worker.root = root
            worker.optimization = {True: "0"}
            target = {"kind": ["test"], "name": "my-case", "src_path": "tests/original.rs"}
            worker.ws = type("Fixture", (), {
                "packages": {"demo": {"id": "demo-v1"}},
                "targets": {("demo", "test", "my-case"): target},
            })()

            def bind(executable):
                path = folder / executable
                path.write_bytes(b"binary")
                path.chmod(0o755)
                record = dict(target=target, executable=str(path), package_id="demo-v1", features=[],
                              profile=dict(test=True, opt_level="0", debug_assertions=True), filenames=[str(path)])
                return worker.artifact([record], {"package": "demo"}, "test", "my-case")

            bind("my_case-0123456789abcdef")
            for wrong in ("other-0123456789abcdef", "my_case-ffffffffffffffff", "my_case"):
                with self.subTest(wrong=wrong), self.assertRaises(ValueError):
                    bind(wrong)

    def test_missing_cargo_result_refuses_even_after_artifacts(self):
        artifact = json.dumps({"reason": "compiler-artifact"})
        for output in ("", artifact, artifact + '\n{"reason":"build-finished","success":false}'):
            with self.assertRaises(ValueError):
                runner.artifacts(output)


if __name__ == "__main__":
    unittest.main()
