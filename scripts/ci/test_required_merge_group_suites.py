"""Execution, non-vacuity and exact subject controls for #18085 and #19486."""
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
from contextlib import chdir, contextmanager
import copy
import sys
import unittest
from unittest.mock import call, patch

import required_merge_group_suites as proof


B, G = "a" * 40, "b" * 40
ANCHOR = "test vim_host_toolchain::tests::archive_traversal_entry_is_refused ... ok\n"
OK = "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n"


class GroupLibraryProof(unittest.TestCase):
    def setUp(self):
        self.runner = self.enterContext(patch.object(proof, "run_runner", return_value={"bin": 231, "cli": 22}))
        self.enterContext(patch.object(proof, "runner_selection", return_value=(True, "test execution controls")))

    def test_one_unfiltered_library_execution_and_real_status(self):
        for case, output, rc, accepted in [
            ("complete", ANCHOR + OK, 0, True), ("no-run", "", 0, False),
            ("wrong suite", OK, 0, False), ("truncated", ANCHOR, 0, False),
            ("filtered", ANCHOR + OK.replace("0 filtered", "2 filtered"), 0, False),
            ("no tests", ANCHOR + OK.replace("3 passed", "0 passed"), 0, False),
            ("failure", ANCHOR + OK, 7, False),
        ]:
            with self.subTest(case=case), patch.object(proof.subprocess, "Popen") as popen, patch("sys.stdout", new_callable=io.StringIO):
                child = popen.return_value.__enter__.return_value
                child.stdout = io.StringIO(output)
                child.wait.return_value = rc
                if accepted:
                    proof.run_lib()
                else:
                    with self.assertRaises((ValueError, subprocess.CalledProcessError)):
                        proof.run_lib()
                self.assertEqual(popen.call_args.args[0], [
                    "cargo", "test", "--locked", "-p", "xtask", "--lib", "--", "--format", "pretty", "--color", "never"
                ])

    def test_exact_group_cannot_skip_through_path_metadata(self):
        with tempfile.TemporaryDirectory() as d:
            ev = Path(d, "event.json")
            env = dict(GITHUB_EVENT_NAME="merge_group", GITHUB_EVENT_PATH=str(ev), GITHUB_SHA=G,
                       GITHUB_RUN_ID="12", GITHUB_RUN_ATTEMPT="2")
            for name, base, head, checkout, expected, delta in [
                ("exact G; no classification evidence", B, G, G, True, {}),
                ("same commit is not a native group", G, G, G, False, {}),
                ("wrong checkout", B, G, B, False, {}),
                ("wrong environment", B, G, G, False, {"GITHUB_SHA": B}),
                ("not a group", B, G, G, False, {"GITHUB_EVENT_NAME": "pull_request"}),
                ("null group", B, "0" * 40, G, False, {}),
                ("invalid base", "main", G, G, False, {}),
                ("missing attempt", B, G, G, False, {"GITHUB_RUN_ATTEMPT": ""}),
            ]:
                ev.write_text(json.dumps({"merge_group": {"base_sha": base, "head_sha": head}}))
                with self.subTest(case=name), patch.dict(os.environ, {**env, **delta}, clear=True), patch.object(
                    proof.subprocess, "check_output", return_value=checkout + "\n"
                ) as out, patch.object(proof.subprocess, "run") as ancestry, patch.object(proof, "require_clean_checkout") as clean, patch.object(proof, "run_lib") as test, patch("sys.stdout", new_callable=io.StringIO) as log:
                    if expected:
                        proof.main()
                        test.assert_called_once_with()
                        self.assertEqual([call.args for call in clean.call_args_list], [(head,)] * 3)
                        out.assert_called_once_with(["git", "rev-parse", "HEAD"], text=True)
                        ancestry.assert_called_once_with(["git", "merge-base", "--is-ancestor", base, head], check=True)
                        self.assertIn(f"base={base} group={head} run=12 attempt=2", log.getvalue())
                    else:
                        with self.assertRaises(ValueError):
                            proof.main()
                        test.assert_not_called()

    def test_prerequisites_fail_before_git_or_test(self):
        good = dict(DRAFT_RESULT="success", RUN_CI="true", PREFLIGHT_RESULT="success", IS_LATEST="true")
        for key, replacement in [(None, None), ("DRAFT_RESULT", "skipped"), ("RUN_CI", "false"),
                                 ("PREFLIGHT_RESULT", "failure"), ("IS_LATEST", "")]:
            env = good if key is None else {**good, key: replacement}
            with self.subTest(key=key), patch.dict(os.environ, env, clear=True), patch.object(
                proof, "subject", return_value=(B, G, "1", "1")
            ) as identity, patch.object(proof, "require_clean_checkout") as clean, patch.object(proof, "run_lib") as test:
                if key is None:
                    proof.main(preflight=True)
                    identity.assert_called_once_with()
                    clean.assert_called_once_with(G)
                else:
                    with self.assertRaisesRegex(ValueError, "prerequisites"):
                        proof.main(preflight=True)
                    identity.assert_not_called()
                test.assert_not_called()

    def test_real_git_equal_tree_group_runs_but_unrelated_base_refuses(self):
        with tempfile.TemporaryDirectory() as d:
            env = dict(os.environ, GIT_AUTHOR_NAME="fixture", GIT_COMMITTER_NAME="fixture",
                       GIT_AUTHOR_EMAIL="fixture@example.invalid", GIT_COMMITTER_EMAIL="fixture@example.invalid")
            def git(*args, text=None):
                return subprocess.check_output(["git", "-C", d, *args], input=text, text=True, env=env).strip()
            git("init", "--quiet")
            tree = git("mktree", text="")
            b = git("commit-tree", tree, "-m", "B")
            g = git("commit-tree", tree, "-p", b, "-m", "G")
            other = git("commit-tree", tree, "-m", "unrelated B")
            git("update-ref", "HEAD", g)
            ev = Path(d, ".git", "event.json")
            runtime = dict(GIT_DIR=str(Path(d, ".git")), GITHUB_EVENT_NAME="merge_group",
                           GITHUB_EVENT_PATH=str(ev), GITHUB_SHA=g, GITHUB_RUN_ID="12", GITHUB_RUN_ATTEMPT="1")
            for base, ok in [(b, True), (other, False)]:
                ev.write_text(json.dumps({"merge_group": {"base_sha": base, "head_sha": g}}))
                with self.subTest(base=base), chdir(d), patch.dict(os.environ, runtime), patch.object(proof, "run_lib") as test, patch("sys.stdout", new_callable=io.StringIO):
                    if ok:
                        proof.main()
                        test.assert_called_once_with()
                    else:
                        with self.assertRaises(subprocess.CalledProcessError):
                            proof.main()
                        test.assert_not_called()

    def test_real_git_refuses_materialized_dirt_without_running_cargo(self):
        def check_case(case, root, env, git):
            src = root / "input.rs"
            if case == "normalized input":
                src.write_bytes(b"committed\r\n")
            elif case == "target output":
                artifact = root / "target" / "build.log"
                artifact.parent.mkdir()
                artifact.write_text("generated\n")
            elif case in ("worktree dirty", "index dirty, worktree restored", "assume unchanged", "skip worktree"):
                if case == "assume unchanged":
                    git("update-index", "--assume-unchanged", "input.rs")
                if case == "skip worktree":
                    git("update-index", "--skip-worktree", "input.rs")
                src.write_text("changed\n")
                if case == "index dirty, worktree restored":
                    git("add", "--", "input.rs")
                    src.write_text("committed\n")
            elif case == "ignored Rust input":
                (root / "temp_input.rs").write_text("unexpected ignored Rust\n")
                git("check-ignore", "--", "temp_input.rs")
            elif case == "plain untracked":
                (root / "extra.txt").write_text("extra documentation\n")
            elif case == "target is not a directory":
                (root / "target").write_text("not build output\n")
            with chdir(root), patch.dict(os.environ, env), patch.object(
                proof, "run_lib", side_effect=(lambda: src.write_text("changed mid-test\n") if case == "during Cargo" else None)
            ) as test, patch("sys.stdout", new_callable=io.StringIO) as log:
                if case == "target output":
                    proof.main()
                    test.assert_called_once()
                    self.assertIn("xtask --lib: executed", log.getvalue())
                else:
                    with self.assertRaises((ValueError, subprocess.CalledProcessError)):
                        proof.main()
                    self.assertNotIn("xtask --lib: executed", log.getvalue())
                    self.assertEqual(test.call_count, int(case == "during Cargo"))
                    self.runner.assert_not_called()

        for case in ("target output", "normalized input", "worktree dirty", "index dirty, worktree restored",
                     "assume unchanged", "skip worktree", "ignored Rust input", "plain untracked",
                     "target is not a directory", "during Cargo"):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as d:
                root = Path(d)
                git_env = dict(os.environ, GIT_AUTHOR_NAME="fixture", GIT_COMMITTER_NAME="fixture",
                               GIT_AUTHOR_EMAIL="fixture@example.invalid", GIT_COMMITTER_EMAIL="fixture@example.invalid")

                def git(*args, text=None):
                    return subprocess.check_output(["git", "-C", d, *args], input=text, text=True, env=git_env).strip()

                git("init", "--quiet")
                (root / "input.rs").write_text("committed\n")
                (root / ".gitattributes").write_text("*.rs text eol=lf\n")
                (root / ".gitignore").write_text("temp_*.rs\n/target/\n")
                git("add", "--", "input.rs", ".gitignore", ".gitattributes")
                tree = git("write-tree")
                b = git("commit-tree", tree, "-m", "B")
                g = git("commit-tree", tree, "-p", b, "-m", "G")
                git("update-ref", "HEAD", g)
                # GitHub's event packet is outside the checked-out worktree.
                ev = root / ".git" / "event.json"
                ev.write_text(json.dumps({"merge_group": {"base_sha": b, "head_sha": g}}))
                runtime = dict(GITHUB_EVENT_NAME="merge_group", GITHUB_EVENT_PATH=str(ev),
                               GITHUB_SHA=g, GITHUB_RUN_ID="12", GITHUB_RUN_ATTEMPT="1")
                self.runner.reset_mock()
                check_case(case, root, runtime, git)

    def test_failed_harness_cannot_emit_success_receipt(self):
        with tempfile.TemporaryDirectory() as d:
            ev = Path(d, "event.json")
            ev.write_text(json.dumps({"merge_group": {"base_sha": B, "head_sha": G}}))
            env = dict(GITHUB_EVENT_NAME="merge_group", GITHUB_EVENT_PATH=str(ev), GITHUB_SHA=G,
                       GITHUB_RUN_ID="12", GITHUB_RUN_ATTEMPT="2")
            with patch.dict(os.environ, env, clear=True), patch.object(proof.subprocess, "check_output", return_value=G), patch.object(proof.subprocess, "run"), patch.object(proof, "require_clean_checkout"), patch.object(
                proof, "run_lib", side_effect=ValueError("no real verdict")
            ), patch("sys.stdout", new_callable=io.StringIO) as log, patch("sys.stderr", new_callable=io.StringIO):
                with self.assertRaisesRegex(ValueError, "no real verdict"):
                    proof.main()
                self.assertNotIn("xtask --lib: executed", log.getvalue())


def harness(anchor, count):
    names = [anchor, *(f"case_{i}" for i in range(1, count))]
    return "\n".join([f"running {count} tests", *(f"test {name} ... ok" for name in names),
                     OK.strip().replace("3 passed", f"{count} passed")]) + "\n"


class CoreRunnerProof(unittest.TestCase):
    def test_one_unfiltered_command_binds_each_harness_to_its_native_outcomes(self):
        bin_anchor = "tests::parses_file_invocation_with_core_switches"
        cli_anchor = "cli_parse_inline_source_emits_tap_and_context"
        binary = harness(bin_anchor, 231)
        cli = harness(cli_anchor, 22)
        for label, stdout, rc, accepted in [
            ("complete", binary + cli, 0, True),
            ("reverse order", cli + binary, 0, True),
            ("additional tests", harness(bin_anchor, 233) + cli, 0, True),
            ("argument echo", "test -p perl-core-test-runner --locked --tests --no-fail-fast", 0, False),
            ("zero", harness(bin_anchor, 0) + cli, 0, False),
            ("missing CLI", binary, 0, False), ("missing bin", cli, 0, False),
            ("duplicated bin", binary + binary, 0, False),
            ("unrelated suite", binary + cli.replace(cli_anchor, "unrelated"), 0, False),
            ("missing outcome", binary + cli.replace("test case_1 ... ok\n", ""), 0, False),
            ("duplicate outcome", binary + cli.replace("case_1 ...", "case_2 ..."), 0, False),
            ("undersized", harness(bin_anchor, 230) + cli, 0, False),
            ("filtered", binary + cli.replace("0 filtered", "1 filtered"), 0, False),
            ("ignored", binary + cli.replace("0 ignored", "1 ignored"), 0, False),
            ("truncated", binary + cli.split("test result:")[0], 0, False),
            ("green stdout with failing process", binary + cli, 42, False),
        ]:
            result = subprocess.CompletedProcess(["cargo"], rc, stdout=stdout)
            with self.subTest(label=label), patch.object(proof.subprocess, "run", return_value=result) as run, patch(
                "sys.stdout", new_callable=io.StringIO
            ):
                if accepted:
                    self.assertEqual(proof.run_runner(), {"bin": 233 if label == "additional tests" else 231, "cli": 22})
                else:
                    with self.assertRaises((ValueError, subprocess.CalledProcessError)):
                        proof.run_runner()
                self.assertEqual(run.call_args.args[0], [
                    "cargo", "test", "-p", "perl-core-test-runner", "--locked", "--tests", "--no-fail-fast",
                    "--", "--format", "pretty", "--color", "never",
                ])

    def test_one_attempt_per_suite_and_no_partial_success_receipt(self):
        for label, failures, dirty_after, expected_lib, expected_runner, accepted in [
            ("clean", (), 0, 1, 1, True),
            ("library failure", ("lib",), 0, 1, 1, False),
            ("runner failure", ("runner",), 0, 1, 1, False),
            ("both failures", ("lib", "runner"), 0, 1, 1, False),
            ("dirty before execution", (), 1, 0, 0, False),
            ("dirty during lib", (), 2, 1, 0, False),
            ("dirty during runner", (), 3, 1, 1, False),
        ]:
            seams = [None, None, None]
            if dirty_after:
                seams[dirty_after - 1] = ValueError("dirty")
            with self.subTest(label=label), patch.object(proof, "subject", return_value=(B, G, "4", "2")), patch.object(
                proof, "runner_selection", return_value=(True, "test execution controls")
            ), patch.object(
                proof, "require_clean_checkout", side_effect=seams
            ) as clean, patch.object(proof, "run_lib", side_effect=ValueError("lib") if "lib" in failures else None) as lib, patch.object(
                proof, "run_runner", side_effect=ValueError("runner") if "runner" in failures else None,
                return_value={"bin": 231, "cli": 22}
            ) as runner, patch("sys.stdout", new_callable=io.StringIO) as log, patch("sys.stderr", new_callable=io.StringIO):
                if accepted:
                    proof.main()
                    self.assertIn(f"bin=231 cli=22; base={B} group={G} run=4 attempt=2", log.getvalue())
                else:
                    with self.assertRaises(ValueError):
                        proof.main()
                    self.assertNotIn("xtask --lib: executed", log.getvalue())
                self.assertEqual((lib.call_count, runner.call_count), (expected_lib, expected_runner))
                self.assertEqual(clean.call_args_list, [call(G)] * (dirty_after or 3))


def scope(paths, direct=(), reverse=(), widened=(), lanes=None, kind="code"):
    return {
        "schema_version": 2, "base": B, "head_sha": G, "changed_files": paths,
        "diff_class": kind,
        "direct_crates": [{"name": name, "reason": "direct"} for name in direct],
        "reverse_dep_closure": [{"name": name, "reason": "reverse-dep"} for name in reverse],
        "architecture_wideners": [{"name": name, "rule": "widener"} for name in widened],
        "selected_lanes": lanes if lanes is not None else [
            {"lane": "test_scoped", "scope": [*direct, *reverse], "reason": "direct"}
        ] if direct else [],
        "risk_tags": [],
    }


class RunnerScopeProof(unittest.TestCase):
    @contextmanager
    def fixture(self, paths, output, *, planner_status=0, mutate=False, delete=False):
        """Real B/G and exact checkout, with an explicitly doubled scope producer."""
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
            env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                       GIT_AUTHOR_NAME="scope fixture", GIT_COMMITTER_NAME="scope fixture",
                       GIT_AUTHOR_EMAIL="fixture@example.invalid", GIT_COMMITTER_EMAIL="fixture@example.invalid")
            def git(*args):
                return subprocess.check_output(["git", "-C", str(root), *args], text=True, env=env).strip()
            git("init", "--quiet", "--template=")
            for name in {"README.md", *paths}:
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("base\n")
            git("add", ".")
            base = git("commit-tree", git("write-tree"), "-m", "B")
            for name in paths:
                if delete:
                    (root / name).unlink()
                else:
                    (root / name).write_text("changed\n")
            git("add", "-A")
            head = git("commit-tree", git("write-tree"), "-p", base, "-m", "G")
            git("update-ref", "HEAD", head)
            result = {**output, "base": base, "head_sha": head}
            (root / ".git/scope.json").write_text(json.dumps(result))
            binary = root / "target/debug/xtask"
            binary.parent.mkdir(parents=True)
            binary.write_text(
                f"#!{sys.executable}\n"
                "import pathlib,sys\n"
                "with open('.git/calls','a') as log: log.write(sys.argv[1]+'\\n')\n"
                "if sys.argv[1] == 'ci-scope':\n"
                + ("    pathlib.Path('README.md').write_text('planner mutation\\n')\n" if mutate else "")
                + "    print(pathlib.Path('.git/scope.json').read_text())\n"
                + f"    sys.exit({planner_status})\n"
            )
            binary.chmod(0o755)
            event = root / ".git/event.json"
            event.write_text(json.dumps({"merge_group": {"base_sha": base, "head_sha": head}}))
            env.update(GITHUB_EVENT_NAME="merge_group", GITHUB_EVENT_PATH=str(event),
                       GITHUB_SHA=head, GITHUB_RUN_ID="12", GITHUB_RUN_ATTEMPT="1")
            with chdir(root), patch.dict(os.environ, env, clear=True):
                yield root, base, head

    def test_six_real_git_subjects_select_only_the_required_runner(self):
        cases = [
            ("README.md", scope(["README.md"], kind="prose_only"), False, 2),
            ("crates/perl-core-test-runner/tests/cli.rs", None, True, 0),
            ("crates/perl-core-test-runner/tests/fixtures/example.t", None, True, 0),
            ("crates/perl-parser-core/src/lib.rs", scope(["crates/perl-parser-core/src/lib.rs"],
                direct=["perl-parser-core"], reverse=["perl-core-test-runner"]), True, 2),
            ("crates/perl-ci-hygiene/src/lib.rs", scope(["crates/perl-ci-hygiene/src/lib.rs"],
                direct=["perl-ci-hygiene"]), False, 2),
            ("Cargo.lock", None, True, 0),
        ]
        for path, output, expected, calls in cases:
            with self.subTest(path=path), self.fixture([path], output or {}) as (root, base, head):
                self.assertIs(proof.runner_selection(base, head)[0], expected)
                recorded = root / ".git/calls"
                self.assertEqual(len(recorded.read_text().splitlines()) if recorded.exists() else 0, calls)
                proof.require_clean_checkout(head)

    def test_global_runner_and_unknown_inputs_never_enter_the_planner(self):
        for path in ("Cargo.lock", "Cargo.toml", "rust-toolchain", "rust-toolchain.toml",
                     ".cargo/config.toml", ".ci/gate-policy.yaml", "policy/ci-lanes.toml",
                     "scripts/ci/required_merge_group_suites.py", "xtask/src/tasks/ci_scope.rs",
                     "crates/other/Cargo.toml", "crates/other/Cargo.lock", "crates/other/build.rs",
                     "crates/other/.cargo/config.toml", "unknown-input.json",
                     "crates/perl-core-test-runner/tests/fixtures/input.md"):
            with self.subTest(path=path), patch.object(proof.subprocess, "check_output", return_value=(path + "\0").encode()) as output:
                self.assertTrue(proof.runner_selection(B, G)[0])
                output.assert_called_once_with(["git", "diff", "--no-renames", "--name-only", "-z", B, G, "--"])
        # --no-renames preserves the old runner path when it is deleted or moved out.
        path = "crates/perl-core-test-runner/tests/fixtures/deleted.txt"
        with self.fixture([path], {}, delete=True) as (_, base, head):
            self.assertTrue(proof.runner_selection(base, head)[0])

    def test_missing_stale_malformed_and_unowned_scope_cannot_skip(self):
        paths = ["crates/perl-ci-hygiene/src/lib.rs"]
        good = scope(paths, direct=["perl-ci-hygiene"])
        self.assertFalse(proof.scope_selects_runner(good, B, G, paths)[0])
        for key, value in [
            ("schema_version", 1), ("schema_version", True), ("base", G), ("head_sha", B),
            ("changed_files", []), ("changed_files", paths * 2), ("direct_crates", []),
            ("direct_crates", [{"name": False, "reason": "direct"}]),
            ("reverse_dep_closure", None), ("architecture_wideners", None),
            ("selected_lanes", []), ("selected_lanes", [{"lane": "test_scoped", "scope": None, "reason": "direct"}]),
            ("risk_tags", ["dep_change"]), ("risk_tags", None), ("diff_class", "unknown"),
        ]:
            with self.subTest(key=key, value=value):
                self.assertTrue(proof.scope_selects_runner({**good, key: value}, B, G, paths)[0])
        for missing in ("base", "head_sha", "direct_crates", "reverse_dep_closure", "architecture_wideners", "selected_lanes"):
            altered = {key: value for key, value in good.items() if key != missing}
            self.assertTrue(proof.scope_selects_runner(altered, B, G, paths)[0])
        mixed = [*paths, "crates/unowned/unknown.input"]
        self.assertTrue(proof.scope_selects_runner({**good, "changed_files": mixed}, B, G, mixed)[0])
        prose = ["crates/other/tests/fixture.txt"]
        self.assertTrue(proof.scope_selects_runner(scope(prose, kind="prose_only"), B, G, prose)[0])

    def test_every_runner_projection_requires_execution(self):
        paths = ["crates/perl-ci-hygiene/src/lib.rs"]
        good = scope(paths, direct=["perl-ci-hygiene"])
        for projection in ("direct_crates", "reverse_dep_closure", "architecture_wideners", "selected_lanes"):
            altered = copy.deepcopy(good)
            if projection == "selected_lanes":
                altered[projection].append({"lane": "other", "scope": ["perl-core-test-runner"], "reason": "widener"})
            else:
                detail = "rule" if projection == "architecture_wideners" else "reason"
                altered[projection].append({"name": "perl-core-test-runner", detail: "selected"})
            with self.subTest(projection=projection):
                self.assertTrue(proof.scope_selects_runner(altered, B, G, paths)[0])

    def test_failed_planner_retains_execution_but_source_mutation_aborts(self):
        for status, mutate in ((19, False), (0, True), (19, True)):
            with self.subTest(status=status, mutate=mutate), self.fixture(
                ["README.md"], scope(["README.md"], kind="prose_only"), planner_status=status, mutate=mutate
            ) as (_, base, head), patch.object(proof, "run_lib") as library, patch.object(
                proof, "run_runner", return_value={"bin": 231, "cli": 22}
            ) as runner, patch("sys.stdout", new_callable=io.StringIO) as log:
                if mutate:
                    with self.assertRaisesRegex(ValueError, "checkout bytes"):
                        proof.main()
                    runner.assert_not_called()
                    self.assertNotIn("xtask --lib: executed", log.getvalue())
                else:
                    proof.main()
                    runner.assert_called_once()
                library.assert_called_once()

    def test_unrelated_runner_scope_never_waives_xtask_library(self):
        with self.fixture(["README.md"], scope(["README.md"], kind="prose_only")) as (_, base, head), patch.object(
            proof, "run_lib"
        ) as library, patch.object(proof, "run_runner") as runner, patch("sys.stdout", new_callable=io.StringIO) as log:
            proof.main()
            library.assert_called_once()
            runner.assert_not_called()
            self.assertIn("xtask --lib: executed; perl-core-test-runner not selected", log.getvalue())
            self.assertIn(f"base={base} group={head} run=12 attempt=1", log.getvalue())

    def test_unsettled_selector_never_falls_back_to_runner_execution(self):
        native_output = proof.subprocess.check_output
        for error in (subprocess.TimeoutExpired(["xtask", "ci-scope"], 60),
                      subprocess.CalledProcessError(-15, ["xtask", "ci-scope"])):
            def output(command, *args, **kwargs):
                if "ci-scope" in command:
                    raise error
                return native_output(command, *args, **kwargs)
            with self.subTest(error=type(error).__name__), self.fixture(
                ["README.md"], scope(["README.md"], kind="prose_only")
            ), patch.object(proof.subprocess, "check_output", side_effect=output), patch.object(
                proof, "run_lib"
            ) as library, patch.object(proof, "run_runner") as runner, patch("sys.stdout", new_callable=io.StringIO) as log:
                with self.assertRaises((subprocess.TimeoutExpired, ValueError)):
                    proof.main()
                library.assert_called_once()
                runner.assert_not_called()
                self.assertNotIn("xtask --lib: executed", log.getvalue())


if __name__ == "__main__":
    unittest.main()
