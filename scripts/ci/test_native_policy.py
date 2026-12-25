"""Negative controls for coverage transfer and the only native producer (#9151)."""

import contextlib
import copy
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import yaml

sys.path.insert(0, str(Path(__file__).resolve().parent))
import native_policy as p
import native_queue as queue
import native_trusted
import native_surface
import queue_product
import queue_product_plan as product


class Transfer(unittest.TestCase):
    def test_semver_fixture_follows_its_inputs_once(self):
        inputs = [
            "scripts/ci/test_semver_pr_check.py",
            "scripts/ci/semver_pr_check.sh",
            "scripts/lib/cargo-toolchain-guard.sh",
            "Cargo.toml",
            "rust-toolchain.toml",
            ".github/workflows/ci.yml",
        ]
        unrelated = ["scripts/ci/test_native_queue.py", "scripts/ci/semver_pr_check.sh.bak"]
        for paths in [[path] for path in inputs] + [inputs, unrelated]:
            with self.subTest(paths=paths):
                self.assertIn("queue-contract", p.group_checks(paths, "HEAD"))
                packet = {"paths": paths, "subject": {"base": "HEAD", "head": "HEAD"}}
                with patch.object(p, "tests") as run_tests, patch.object(p, "run"):
                    p.run_control("queue-contract", packet, Path("proof"))
                run_tests.assert_called_once()
                suites, report = run_tests.call_args.args
                self.assertEqual(report, Path("proof/native-suites.json"))
                self.assertEqual(suites.count("test_semver_pr_check"), 0 if paths == unrelated else 1)

    def test_actual_surface_has_no_vacuous_or_replaced_harness(self):
        source = native_surface.SCRIPT.read_text()
        targets = native_surface.inventory(source)
        self.assertGreaterEqual(len(targets), 41)
        self.assertTrue(
            {("xtask", "activation"), ("xtask", "activation_check")} <= queue_product.declared_surface()
        )
        self.assertNotIn(("xtask", "gate_policy_profile_tests"), queue_product.declared_surface())
        rows = [
            dict(
                target=target["name"].replace("-", "_"),
                args=target["args"],
                expected_cases=len(names),
                passed_cases=len(names),
                expected_names=names,
                passed_names=names,
                ignored_names=[],
                ignored_sha256=queue_product.runner.case_digest([]),
                ignored_cases=0,
                sha256="a" * 64,
                case_sha256=queue_product.runner.case_digest(names),
            )
            for target in targets
            for names in [
                sorted(a for a in target["args"] if not a.startswith("-") and a != "never")
                or ["actual"]
            ]
        ]
        prepared = {}
        for target in targets:
            prepared.setdefault(target["package"], {"targets": {}})["targets"][target["name"]] = "a" * 64

        def check(observed):
            native_surface.validate(source, {"prepared": prepared, "runs": observed})

        check(rows)
        for changed in (rows[:-1], rows + [rows[0]], rows[1:] + [rows[-1]]):
            with self.assertRaisesRegex(ValueError, "missing or substituted"):
                check(changed)
        for change in (
            dict(args=["--ignored"]),
            dict(sha256="b" * 64),
            dict(ignored_cases=1),
            dict(passed_names=["other"]),
            dict(ignored_names=["unexpected"]),
            dict(expected_names=["duplicate", "duplicate"], expected_cases=2),
            dict(passed_cases=0, expected_cases=0),
            dict(passed_cases=0),
            dict(sha256=""),
            dict(case_sha256=None),
        ):
            with patch.dict(rows[0], change), self.assertRaises((ValueError, TypeError)):
                check(rows)

        for row in rows:
            names = row["expected_names"]
            if names == ["actual"]:
                continue
            if "--exact" in row["args"]:
                different = [*names, "extra"]
            else:
                different = ["unrelated::ok"]
            digest = queue_product.runner.case_digest(different)
            with self.subTest(args=row["args"]), patch.dict(
                row, expected_names=different, passed_names=different, case_sha256=digest,
                expected_cases=len(different), passed_cases=len(different),
            ), self.assertRaisesRegex(ValueError, "filter"):
                check(rows)

        exact = next(row for row in rows if "--exact" in row["args"])
        replacement = [*exact["expected_names"][:-1], "substituted"]
        with patch.dict(exact, expected_names=replacement, passed_names=replacement,
                        case_sha256=queue_product.runner.case_digest(replacement)):
            with self.assertRaisesRegex(ValueError, "census"):
                check(rows)

    def test_editor_controls_follow_product_and_require_server_identity(self):
        paths = ["crates/perl-lsp-perltidy/src/lib.rs", "vscode-extension/src/extension.ts"]
        group = p.group_checks(paths, "HEAD")
        for step in ("vim-host", "extension-tests"):
            self.assertEqual(group.count(step), 1)
            self.assertLess(group.index("product"), group.index(step))
        packet = dict(paths=paths, obligations=group)
        product_result = {
            "subject": {"head": "a" * 40},
            "results": [{"id": "build:perllsp", "sha256": "b" * 64}],
        }
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            host = {"subject": product_result["subject"], "perllsp_sha256": "c" * 64, "journeys": {}}
            queue.save(out / "vim-host.json", host)
            with self.assertRaisesRegex(ValueError, "unbound"):
                queue.validate_editors(packet, product_result, out)
            queue.save(out / "vim-host.json", dict(host, perllsp_sha256="b" * 64))
            with self.assertRaisesRegex(ValueError, "incomplete host"):
                queue.validate_editors(packet, product_result, out)

    def test_every_catalog_entry_has_a_disposition(self):
        rows = yaml.safe_load(Path(p.POLICY).read_bytes())["gates"]
        commands = {r["name"] for r in rows}
        self.assertEqual(len(commands), len(rows))
        # Only these tiers are wholly outside ordinary landing.
        other = {r["name"] for r in rows if r["tier"] in {"commit", "nightly", "release"}}
        # version_sync also has a standalone selected trigger.
        other.remove("version_sync")
        gates = {name for _, names in p.RULES for name in names.split()}
        gates.update(("ignored_tests_check_refs", "nested_lock_check"))
        worker = product.GATE_TESTS | set(
            """
            unit_control_plane_bins clippy_scoped unit_scoped check_tests_scoped inline_completion_core clippy_core unit_core
            compile_all_targets clippy_full clippy_tests_kernel unit_routed_full_build unit_routed_full
            unit_foundation_full parser_integration unit_analysis_full unit_lsp_core_full unit_lsp_full
            lsp_smoke doctest_contract_proof
        """.split()
        )
        consolidated = {"check_conflict_markers", "fmt", "policy_checks", "release_history_check"}
        deep = {"workflow_audit", "security_audit", "v2_parity"}
        groups = (gates, worker, consolidated, deep, other)
        self.assertEqual(commands, set().union(*groups))
        self.assertEqual(len(commands), sum(map(len, groups)))
        projected = p.group_checks([p.POLICY, "example.rs", "nested/Cargo.lock"], "HEAD")
        self.assertEqual(gates, {r.removeprefix("gate:") for r in projected if r.startswith("gate:")})
        self.assertEqual(len(projected), len(set(projected)))

    def test_no_silent_loss_or_double_execution_of_composite_members(self):
        members = json.loads(Path(p.INVENTORY).read_bytes())["members"]
        direct = {name for _, names in p.POLICIES for name in names.split()}
        shared = {"code_action_generation_ledger", "version_sync", "release_history"}
        self.assertFalse(direct.intersection(shared))
        self.assertEqual({m["stable_id"] for m in members}, direct | shared)
        selected = p.group_checks([p.POLICY], "HEAD")
        self.assertTrue({"policy:" + name for name in direct}.issubset(selected))
        self.assertTrue({"gate:" + name for name in shared}.issubset(selected))

    def test_changed_selector_cannot_drop_protected_obligation(self):
        path = ["scripts/ci/native_policy.py"]
        with tempfile.TemporaryDirectory() as tmp, contextlib.chdir(tmp):
            Path("scripts/ci").mkdir(parents=True)
            Path(path[0]).write_text("import json, sys\ndef group_checks(paths, base): return ['critical']\n")
            subprocess.run(["git", "init", "-q"], check=True)
            subprocess.run(["git", "add", "--", *path], check=True)
            subprocess.run(
                [
                    "git",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "user.name=Test",
                    "commit",
                    "-qm",
                    "protected policy fixture",
                ],
                check=True,
            )
            with self.assertRaisesRegex(ValueError, "critical"):
                p.reviewed_checks(path, "HEAD")

    def test_owner_and_projection_paths_select_actual_contracts(self):
        for path, obligation in (
            ("xtask/src/tasks/check_lint_policy.rs", "gate:lint_policy"),
            ("docs/project/status/perl_compiler_concepts.md", "gate:postfix_capability_closure"),
            ("docs/project/COMPILER_CAPABILITY_STATUS.md", "gate:postfix_capability_closure"),
            ("scripts/check_release_tag_provenance.py", "gate:release_history"),
            ("RELEASE_HISTORY.md", "gate:release_history"),
            ("scripts/ci/check_source_commit_api.py", "gate:source_commit_api_check"),
            ("vscode-extension/README.md", "policy:native_product_surface_strict"),
            ("docs/project/status/memory_plateau.md", "policy:memory_lifecycle_policy"),
            ("policy/semantic-token-classes.toml", "policy:semantic_token_classes"),
        ):
            with self.subTest(path=path):
                self.assertTrue(Path(path).is_file())
                self.assertIn(obligation, p.group_checks([path], "HEAD"))

    def test_staged_policy_requires_exact_base_and_result_tree(self):
        subject = {"base": "b" * 40, "tree": "a" * 40}
        gate = {"gate_name": "from_raw_staged", "status": "pass"}
        receipt = {
            "metadata": {"git_sha": subject["base"]},
            "summary": {"overall_status": "pass"},
            "agent_receipt": {"staged_tree_oid": subject["tree"]},
            "gates": [gate],
        }
        p.verify_staged(receipt, subject)
        for data, key in (
            (gate, "status"),
            (gate, "gate_name"),
            (receipt["metadata"], "git_sha"),
            (receipt["agent_receipt"], "staged_tree_oid"),
        ):
            with patch.dict(data, {key: "stale"}), self.assertRaisesRegex(ValueError, "ExitStatus"):
                p.verify_staged(receipt, subject)

    def test_registry_alone_selects_generated_status_and_preserves_obligation_kind(self):
        paths = [p.STATUS[0]]
        self.assertIn("generated-status", p.group_checks(paths, "HEAD"))
        old = Path(paths[0]).read_bytes().replace(b"evidence_verdict", b"changed_kind")
        with patch.object(p.subprocess, "check_output", return_value=old), patch.object(
            p, "run"
        ) as runner, self.assertRaisesRegex(ValueError, "protected"):
            p.generated_status("HEAD")
        runner.assert_not_called()

    def test_exact_python_test_routes_and_dap_production_source(self):
        files = [p for p in Path("scripts/tests").glob("test*.py") if p.is_file()]
        self.assertGreater(len(files), 70)
        self.assertEqual(p.changed_tests([str(path.as_posix()) for path in files]), {f.stem for f in files})
        self.assertIn("test_just_doc_paths", p.changed_tests(["justfile"]))
        self.assertNotIn(
            "test_just_doc_paths",
            p.changed_tests(
                ["xtask/scripts/tests/test_just_doc_paths.py", "scripts/tests/test_just_doc_paths.py.patch"]
            ),
        )
        group = p.group_checks(
            ["crates/perl-dap/src/lib.rs", "scripts/tests/test_dap_scorecard_runtime.py"], "HEAD"
        )
        self.assertIn("dap-contract", group)
        self.assertEqual(group.count("python:test_dap_scorecard_runtime"), 1)
        self.assertTrue({"python:" + name for name in p.DAP_TESTS}.issubset(group))

    def test_public_api_optimization_is_local_to_the_pinned_tool_install(self):
        key = "CARGO_PROFILE_RELEASE_OPT_LEVEL"
        install = ("cargo", "install", "cargo-public-api", "--locked", "--version", "0.50.1")
        filter_args = (sys.executable, "scripts/ci/native_suites.py", Path("proof/api-filter.json"))
        steps = [
            (*filter_args, "test_public_api_filter"),
            ("rustup", "toolchain", "install", "nightly", "--profile", "minimal"),
            install,
            ("just", "public-api-check"),
        ]

        def attempt(caller, fail):
            seen = []

            def invoke(argv, *, check, env=None):
                self.assertTrue(check)
                self.assertEqual(dict(os.environ), caller)
                expected = {**caller, key: "0"} if argv == install else caller
                self.assertEqual(dict(os.environ if env is None else env), expected)
                seen.append(argv)
                if fail and argv == install:
                    raise subprocess.CalledProcessError(1, argv)

            with patch.dict(os.environ, caller, clear=True), patch.object(p.subprocess, "run", invoke):
                outcome = self.assertRaises(subprocess.CalledProcessError) if fail else contextlib.nullcontext()
                with outcome:
                    p.run_control("public-api", {}, Path("proof"))
                self.assertEqual(dict(os.environ), caller)
                self.assertEqual(seen, steps[:3] if fail else steps)

        for caller in ({"CARGO_HOME": "tools"}, {"CARGO_HOME": "tools", key: "2"}):
            for fail in (False, True):
                with self.subTest(caller=caller, fail=fail):
                    attempt(caller, fail)

    def test_trigger_and_security_controls_are_checked_by_the_protected_source(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(native_trusted, "invoke") as call:
            base, out = Path(tmp) / "protected", Path(tmp) / "out"
            native_trusted.workflow_security(base, out, ["docs/ci/architecture.md"])
            call.assert_not_called()
            native_trusted.workflow_security(base, out, [queue.WORKFLOW])
            self.assertEqual([c.args[3] for c in call.call_args_list], ["check", "validate-baseline"])
            for invocation in call.call_args_list:
                self.assertEqual(invocation.kwargs["cwd"], base)
                self.assertTrue(invocation.args[2].is_relative_to(base))

    def test_real_renderer_is_selected_only_for_its_integration_and_requires_exact_bytes(self):
        empty = {"plan": {"obligations": []}}
        with patch.object(queue.subprocess, "run") as run:
            queue.provision_tools(empty)
            run.assert_not_called()
        packet = {
            "plan": {"obligations": [{"package": "xtask", "suites": [{"name": "changelog_advisory_render"}]}]}
        }

        def wrong_archive(args, **kwargs):
            Path(args[-2]).write_bytes(b"wrong archive")

        with tempfile.TemporaryDirectory() as root, patch.dict(
            os.environ, QUEUE_PRODUCT_ROOT=root
        ), patch.object(queue.subprocess, "run", side_effect=wrong_archive):
            with self.assertRaisesRegex(ValueError, "wrong changelog archive"):
                queue.provision_tools(packet)


class SourceCommitLedger(unittest.TestCase):
    """Exercise the installed group route through a real checker failure (#19862)."""

    gate = "gate:source_commit_api_check"
    checker = "scripts/ci/check_source_commit_api.py"
    ledger = ".spec/11301-source-commit-api-and-caller-ledger/caller-ledger.toml"

    def assert_event_checkout(self, workflow):
        queue.producer(workflow)
        source = workflow["jobs"]["result"]["steps"][0]
        self.assertTrue(source["uses"].startswith("actions/checkout@"))
        # Additional checkout inputs can redirect the SHA to another repository
        # or a subdirectory, or omit the base needed for the full inventory.
        self.assertEqual(
            {
                "ref": "${{ github.sha }}",
                "fetch-depth": "${{ github.event_name == 'pull_request' && 2 || 0 }}",
                "persist-credentials": False,
            },
            source["with"],
            "checkout must bind the event",
        )

    def test_native_producer_checks_out_the_requested_merge_group(self):
        workflow = yaml.safe_load(Path(queue.WORKFLOW).read_bytes())
        self.assert_event_checkout(workflow)
        candidate = copy.deepcopy(workflow)
        del candidate.get("on", candidate.get(True))["merge_group"]
        self.assertNotEqual(candidate, workflow)
        with self.assertRaisesRegex(ValueError, "wrong producer events"):
            self.assert_event_checkout(candidate)
        for key, value in (
            ("ref", "${{ github.event.pull_request.head.sha }}"),
            ("repository", "other/repo"),
            ("path", "side"),
            ("fetch-depth", 1),
            ("persist-credentials", True),
        ):
            with self.subTest(key=key):
                candidate = copy.deepcopy(workflow)
                candidate["jobs"]["result"]["steps"][0]["with"][key] = value
                self.assertNotEqual(candidate, workflow)
                with self.assertRaisesRegex(AssertionError, "checkout must bind the event"):
                    self.assert_event_checkout(candidate)

    def test_each_governing_path_independently_selects_the_checker(self):
        for path in ("tests/caller.rs", self.ledger, self.checker, p.POLICY):
            with self.subTest(path=path):
                self.assertEqual(1, p.reviewed_checks([path], "HEAD").count(self.gate))
        self.assertNotIn(self.gate, p.reviewed_checks(["README.md"], "HEAD"))

    def assert_checker(self, packet, *, valid):
        # Only execute this member of the real plan. Observe the actual process,
        # including its exit behavior, without replaying unrelated group work.
        self.assertEqual(1, packet["obligations"].count(self.gate), "missing or repeated ledger gate")
        selected = dict(packet, obligations=[*queue.ADMISSION, self.gate])
        run = subprocess.run
        observed = []

        def trace(command, **options):
            self.assertEqual(
                ("bash", "-euo", "pipefail", "-c", "python3 " + self.checker), command, "ledger command"
            )
            self.assertEqual(30, options["timeout"])
            self.assertIs(options.get("check"), True)
            observed.append(command)
            result = run(command, **options, capture_output=True, text=True)
            self.assertIn("source-commit-api ledger valid: 1 caller files", result.stdout)
            return result

        with patch.object(subprocess, "run", side_effect=trace):
            if valid:
                queue.perform("qualification", selected, Path.cwd())
            else:
                with self.assertRaises(
                    subprocess.CalledProcessError, msg="swallowed checker failure"
                ) as error:
                    queue.perform("qualification", selected, Path.cwd())
                self.assertIn("unledgered caller identity: rogue.rs", error.exception.stderr)
        self.assertEqual(1, len(observed))
        (row,) = queue.read(Path("qualification.json"))["results"]
        self.assertEqual((self.gate, "passed" if valid else "failed"), (row["id"], row["status"]))

    def test_combined_tree_inventory_dispatch_and_failure(self):
        sources = {path: Path(path).read_bytes() for path in (self.checker, p.POLICY, queue.WORKFLOW)}
        with tempfile.TemporaryDirectory() as root, contextlib.chdir(root), patch.dict(os.environ):
            for key in (
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_INDEX_FILE",
                "GIT_COMMON_DIR",
                "GIT_PREFIX",
                "GIT_OBJECT_DIRECTORY",
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            ):
                os.environ.pop(key, None)
            queue.git("init", "-q")
            for file, data in sources.items():
                Path(file).parent.mkdir(parents=True, exist_ok=True)
                Path(file).write_bytes(data)
            Path(self.ledger).parent.mkdir(parents=True)
            Path(self.ledger).write_text(
                'canonical_initial_api = "index_initial_file"\n'
                'canonical_initial_if_absent_api = "index_initial_file_if_absent"\n'
                'canonical_initial_batch_api = "index_initial_files_batch"\n'
                'canonical_live_api = "index_live_file"\n'
                'canonical_guarded_live_api = "index_live_file_with_guard"\n'
                'compatibility_apis = ["index_file"]\ncompatibility_baseline = 0\ncaller_paths = ["caller.rs"]\n'
                '[[owner]]\nprefix = "caller.rs"\nowner = "fixture"\nrole = "producer"\n'
                'successor = "fixture"\nremoval_condition = "retire fixture"\n'
            )

            def commit(*paths):
                queue.git("add", "--", *paths)
                queue.git(
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "user.name=Test",
                    "commit",
                    "-qm",
                    "fixture",
                )
                return queue.git("rev-parse", "HEAD").decode().strip()

            base = commit(*sources, self.ledger)
            Path("caller.rs").write_text("fn f() { db.index_live_file(); }\n")
            first = commit("caller.rs")
            Path("notes.md").write_text("second member\n")
            head = commit("notes.md")
            subject = dict(
                base=base,
                head=head,
                tree=queue.git("rev-parse", "HEAD^{tree}").decode().strip(),
                phase="qualification",
                queue_eligible=True,
                members=[{"head": first}, {"head": head}],
            )
            os.environ.update(
                GITHUB_EVENT_NAME="merge_group",
                GITHUB_SHA=head,
                GITHUB_RUN_ATTEMPT="1",
                GITHUB_REPOSITORY="local/fixture",
                GITHUB_RUN_ID="1",
            )
            packet = queue.plan(subject)
            self.assertEqual(["caller.rs", "notes.md"], packet["paths"])
            self.assert_checker(packet, valid=True)
            with self.assertRaisesRegex(ValueError, "wrong event commit"):
                queue.plan(dict(subject, head=first))
            with patch.dict(os.environ, GITHUB_SHA=first), self.assertRaisesRegex(
                ValueError, "wrong checkout"
            ):
                queue.plan(dict(subject, head=first))
            with self.assertRaisesRegex(ValueError, "wrong tree"):
                queue.plan(dict(subject, tree=queue.git("rev-parse", "HEAD~1^{tree}").decode().strip()))

            omitted = [name for name in packet["obligations"] if name != self.gate]
            self.assertNotEqual(packet["obligations"], omitted)
            with self.assertRaisesRegex(AssertionError, "missing or repeated ledger gate"):
                self.assert_checker(dict(packet, obligations=omitted), valid=True)
            policy = Path(p.POLICY)
            changed = sources[p.POLICY].replace(
                b"command: python3 scripts/ci/check_source_commit_api.py\n",
                b"command: python3 scripts/ci/wrong.py\n",
            )
            self.assertNotEqual(changed, sources[p.POLICY])
            policy.write_bytes(changed)
            with self.assertRaisesRegex(AssertionError, "ledger command"):
                self.assert_checker(packet, valid=True)
            policy.write_bytes(sources[p.POLICY])

            Path("rogue.rs").write_text("fn g() { db.index_live_file(); }\n")
            os.environ["GITHUB_SHA"] = commit("rogue.rs")
            subject.update(
                head=os.environ["GITHUB_SHA"], tree=queue.git("rev-parse", "HEAD^{tree}").decode().strip()
            )
            subject["members"] = [*subject["members"], {"head": subject["head"]}]
            failed = queue.plan(subject)
            self.assertEqual(["caller.rs", "notes.md", "rogue.rs"], failed["paths"])
            self.assert_checker(failed, valid=False)
            run = p.run

            def suppress_failure(*command, **options):
                with contextlib.suppress(subprocess.CalledProcessError):
                    run(*command, **options)

            with patch.object(p, "run", suppress_failure), self.assertRaisesRegex(
                AssertionError, "swallowed checker failure"
            ):
                self.assert_checker(failed, valid=False)


class Producer(unittest.TestCase):
    def test_unconditional_producer_cannot_hide_bad_outcomes(self):
        source = yaml.safe_load(Path(queue.WORKFLOW).read_bytes())
        queue.producer(source)
        for key, value in (("continue-on-error", True), ("if", "success()"), ("strategy", {})):
            candidate = copy.deepcopy(source)
            candidate["jobs"]["result"][key] = value
            with self.subTest(key=key), self.assertRaises(ValueError):
                queue.producer(candidate)
        for step in source["jobs"]["result"]["steps"]:
            for key, value in (("if", "false"), ("continue-on-error", True)):
                with self.subTest(step=step.get("id"), key=key), patch.dict(step, {key: value}):
                    with self.assertRaises(ValueError):
                        queue.producer(source)
            if "run" in step:
                for change in (
                    {"run": "true"},
                    {"run": "exit 0\n" + step["run"]},
                    {"shell": "true {0}"},
                    {"working-directory": "other"},
                ):
                    with patch.dict(step, change), self.assertRaises(ValueError):
                        queue.producer(source)
        for owner in (source, source["jobs"]["result"]):
            with patch.dict(owner, defaults={"run": {"shell": "true {0}"}}), self.assertRaises(ValueError):
                queue.producer(source)
        source[True]["pull_request"]["paths"] = ["README.md"]
        with self.assertRaises(ValueError):
            queue.producer(source)


if __name__ == "__main__":
    unittest.main()
