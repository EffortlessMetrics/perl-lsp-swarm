"""Real offline Cargo + Git fixtures. Only run in G or during local authoring."""

from __future__ import annotations

import copy
import hashlib
import json
import os
import re
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest

if __package__:
    from . import queue_product as queue
else:
    import queue_product as queue

ENTRY = Path(queue.__file__).resolve()
WORKSPACE = ENTRY.parents[2]
MANIFEST = """[workspace]
members = ["sensor", "consumer", "perllsp"]
resolver = "3"
"""
EXACT = """
#[test]
fn both_consumers_bind_the_normal_product() -> Result<(), Box<dyn std::error::Error>> {
    if !cfg!(feature = "instrument") {
        return Err("test context was not instrumented".into());
    }
    for path in [std::env::var("PERL_LSP_BIN")?, env!("CARGO_BIN_EXE_perllsp").to_owned()] {
        if !std::process::Command::new(path).status()?.success() {
            return Err("launched the wrong binary".into());
        }
    }
    Ok(())
}
"""
RENAMED = """
#[test]
fn requires_extra() -> Result<(), &'static str> {
    if cfg!(feature = "extra") { Ok(()) } else { Err("missing feature") }
}
"""
GOOD = "#[test] fn works() -> Result<(), &'static str> { Ok(()) }\n"


@unittest.skipUnless(sys.platform.startswith("linux"), "the queue executor is Linux-only")
class WorkerTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="queue product ")
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve()
        self.repo = self.tmp / "checkout"
        self.repo.mkdir()
        self.receipt = self.tmp / "out.json"
        self.env = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith(("GITHUB_", "GIT_", "CARGO_BUILD_", "CARGO_TARGET_", "QUEUE_"))
        }
        self.env.update(
            RUNNER_TEMP=str(self.tmp),
            QUEUE_PRODUCT_ROOT=str(self.tmp / "private outputs"),
            CARGO_NET_OFFLINE="true",
            RUSTUP_AUTO_INSTALL="0",
            CARGO_BUILD_JOBS="2",
            GIT_CONFIG_GLOBAL=os.devnull,
            GIT_CONFIG_NOSYSTEM="1",
        )
        self.git("init", "-q")
        self.git("config", "user.name", "fixture")
        self.git("config", "user.email", "fixture@localhost")
        for name in (queue.selector.GATES, queue.selector.MANIFEST, queue.selector.LOCK):
            payload = (WORKSPACE / name).read_text(encoding="utf-8")
            if name == queue.selector.GATES:
                payload = payload.replace(
                    "cargo test --locked --doc", "cargo test --locked --doc -p sensor"
                )
            self.write(name, payload)
        self.write("rust-toolchain.toml", (WORKSPACE / "rust-toolchain.toml").read_text())
        self.write(".gitignore", "target/\nbuild/\n")
        self.write("Cargo.toml", MANIFEST)
        for pkg in ("sensor", "consumer", "perllsp"):
            manifest = f'[package]\nname="{pkg}"\nversion="0.1.0"\nedition="2024"\n'
            if pkg == "sensor":
                manifest += (
                    '[features]\nextra=[]\n[[test]]\nname="renamed"\n'
                    'path="tests/nested/main.rs"\nrequired-features=["extra"]\n'
                )
                self.write("sensor/tests/nested/main.rs", RENAMED)
                self.write("sensor/tests/second.rs", GOOD)
                self.write("sensor/examples/probe.rs", "fn main() {}\n")
            elif pkg == "consumer":
                manifest += '[dependencies]\nalias={path="../sensor",package="sensor"}\n'
                self.write("consumer/tests/direct.rs", GOOD)
            else:
                manifest += (
                    '[features]\ndefault=["normal"]\nnormal=[]\ninstrument=[]\n'
                    '[[test]]\nname="lsp_critic_native_only_process"\n'
                    'required-features=["instrument"]\n'
                )
                self.write(
                    "perllsp/tests/lsp_critic_native_only_process.rs",
                    EXACT + "".join(GOOD.replace("works", "companion_" + str(i)) for i in range(7)),
                )
                self.write(
                    "perllsp/src/main.rs",
                    'fn main(){ std::process::exit(i32::from(cfg!(feature="instrument"))); }\n' + GOOD,
                )
            self.write(pkg + "/Cargo.toml", manifest)
            if pkg != "perllsp":
                self.write(
                    pkg + "/src/lib.rs",
                    "//! ```\n//! let _value = 1;\n//! ```\n"
                    + GOOD
                    + '#[test] #[ignore = "fixture"] fn ignored() {}\n',
                )
        self.call("cargo", "generate-lockfile", "--offline")
        self.base = self.commit()
        self.head = self.base

    def call(self, *argv, check=True):
        return subprocess.run(
            argv, capture_output=True, text=True, cwd=self.repo, env=self.env, timeout=90, check=check
        )

    def git(self, *args):
        return self.call("git", *args).stdout.strip()

    def write(self, name, source):
        path = self.repo / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(source, encoding="utf-8")
        return path

    def commit(self):
        self.git("add", ".")
        self.git("commit", "-qm", "fixture")
        return self.git("rev-parse", "HEAD")

    def invoke(self, mode, success=True, *extra):
        p = self.call(
            sys.executable,
            str(ENTRY),
            mode,
            "--base",
            self.base,
            "--head",
            self.head,
            "--receipt",
            str(self.receipt),
            *extra,
            check=False,
        )
        self.assertEqual(p.returncode, 0 if success else 1, p.stdout + p.stderr)
        if mode == "verify" and not success and not self.receipt.exists():
            self.assertIn("FileNotFoundError", p.stderr)
            return None
        return json.loads(self.receipt.read_text())

    def test_broad_real_build_prepares_once_and_runs_normal_and_instrumented_bytes(self):
        self.write("Cargo.toml", MANIFEST + "\n# shared configuration\n")
        self.head = self.commit()
        decoy = self.write("target/debug/perllsp", "#!/bin/sh\nexit 98\n")
        decoy.chmod(0o755)
        self.env.update(PERL_LSP_BIN=str(decoy), PATH=f"{decoy.parent}:{self.env['PATH']}")
        preview = self.invoke("plan")
        self.assertFalse(Path(self.env["QUEUE_PRODUCT_ROOT"]).exists())
        proof = self.invoke("run")
        self.assertEqual(proof["plan"], preview["plan"])
        self.assertEqual(proof, self.invoke("verify"))
        self.assertEqual(proof["status"], "passed")
        self.assertEqual(proof["passed_cases"], proof["expected_cases"])
        self.assertGreaterEqual(proof["passed_cases"], 4)
        self.assertEqual(sum(r["kind"] == "product" for r in proof["plan"]["obligations"]), 1)
        self.assertTrue(any(r["kind"] == "examples" for r in proof["plan"]["obligations"]))
        self.assertTrue(
            any(r["id"] == "doc:sensor" and r["passed_cases"] == 1 for r in proof["results"])
        )
        self.assertEqual(proof["results"][0]["features"], ["default", "normal"])
        suite = next(
            s
            for r in proof["results"]
            for s in r.get("suites", [])
            if s["name"] == "lsp_critic_native_only_process"
        )
        self.assertIn("instrument", suite["features"])
        self.assertEqual(suite["passed_cases"], 8)
        self.assertTrue(
            any(s["ignored_cases"] == 1 for r in proof["results"] for s in r.get("suites", []))
        )
        self.assertIn("exit 98", decoy.read_text())
        for key, bad in (("profile", "release"), ("target", "other"), ("executable", "wrong")):
            with self.subTest(product=key):
                altered = copy.deepcopy(proof)
                altered["results"][0][key] = bad
                self.receipt.write_text(json.dumps(altered))
                self.invoke("verify", False)
        proof["results"][0]["features"].append("instrument")
        self.receipt.write_text(json.dumps(proof))
        self.invoke("verify", False)

    def test_integration_runtime_finds_the_prepared_binary_with_split_build_dirs(self):
        self.write("consumer/src/main.rs", "fn main() {}\n")
        self.write("consumer/src/bin/consumer-tool.rs", "fn main() {}\n")
        self.base = self.commit()
        self.write(
            "consumer/tests/direct.rs",
            """
#[test]
fn invokes_exact_binary() -> Result<(), Box<dyn std::error::Error>> {
    let bound = std::env::var("CARGO_BIN_EXE_consumer")?;
    if bound != env!("CARGO_BIN_EXE_consumer") || !std::process::Command::new(bound).status()?.success() {
        return Err("wrong companion binary".into());
    }
    if std::env::var("CARGO_BIN_EXE_consumer-tool")? != env!("CARGO_BIN_EXE_consumer-tool") {
        return Err("wrong hyphenated companion binary".into());
    }
    Ok(())
}
""",
        )
        self.env["CARGO_BIN_EXE_consumer"] = "/stale/consumer"
        self.head = self.commit()
        proof = self.invoke("run")
        self.assertEqual(self.invoke("verify"), proof)
        self.assertEqual(proof["passed_cases"], 1)
        debug = Path(self.env["QUEUE_PRODUCT_ROOT"]) / "target/debug"
        self.assertEqual(
            proof["results"][0]["companion_sha256"],
            {
                name: hashlib.sha256((debug / name).read_bytes()).hexdigest()
                for name in ("consumer", "consumer-tool")
            },
        )

        for invalid in ({}, {"consumer": "no-digest"}, {"other": "c" * 64}):
            with self.subTest(companions=invalid):
                altered = copy.deepcopy(proof)
                altered["results"][0]["companion_sha256"] = invalid
                self.receipt.write_text(json.dumps(altered))
                self.invoke("verify", False)

    def test_renamed_nested_required_feature_and_rejection_of_incomplete_receipts(self):
        self.write("sensor/tests/nested/main.rs", RENAMED + "\n")
        self.head = self.commit()
        proof = self.invoke("run")
        self.assertEqual(proof["expected_cases"], 1)
        (suite,) = proof["results"][0]["suites"]
        self.assertEqual((suite["name"], suite["features"]), ("renamed", ["extra"]))
        for key, bad in (
            ("executable", "other"), ("profile", "release"), ("features", ["extra", "foreign"]),
            ("passed_names", ["substitute"]), ("expected_names", []), ("ignored_names", ["unplanned"]),
        ):
            with self.subTest(test=key):
                altered = copy.deepcopy(proof)
                altered["results"][0]["suites"][0][key] = bad
                self.receipt.write_text(json.dumps(altered))
                self.invoke("verify", False)
        for corrupt in (
            "missing",
            "duplicate",
            "no-run",
            "wrong-head",
            "wrong-attempt",
            "skip",
            "wrong-suite",
        ):
            altered = copy.deepcopy(proof)
            row = altered["results"][0]
            if corrupt == "missing":
                altered["results"].clear()
            elif corrupt == "duplicate":
                altered["results"].append(row)
            elif corrupt == "no-run":
                row["passed_cases"] = 0
            elif corrupt == "wrong-head":
                altered["subject"]["head"] = self.base
            elif corrupt == "wrong-attempt":
                altered["subject"]["run_attempt"] = "7"
            elif corrupt == "skip":
                row["status"] = "skipped"
            else:
                row["suites"][0]["name"] = "wrong"
            self.receipt.write_text(json.dumps(altered))
            self.invoke("verify", False)
        self.receipt.unlink()
        self.invoke("verify", False)

    def test_bad_unrelated_source_allows_compiler_free_docs_but_fails_when_selected(self):
        self.write("sensor/src/lib.rs", 'compile_error!("fixture");\n')
        self.base = self.commit()
        self.write("docs/topic.md", "A doc\n")
        self.head = self.commit()
        self.env["RUSTC"] = "/missing/compiler"
        self.assertEqual(self.invoke("run")["status"], "not_applicable")
        self.env.pop("RUSTC")
        self.assertFalse(Path(self.env["QUEUE_PRODUCT_ROOT"]).exists())
        self.write("sensor/src/lib.rs", 'compile_error!("selected");\n')
        self.head = self.commit()
        self.assertEqual(set(self.invoke("plan")["plan"]["consumers"]), {"consumer", "sensor"})
        result = self.invoke("run", False)
        self.assertEqual(result["status"], "failed")
        self.assertEqual(result["results"][0]["status"], "failed")
        self.assertTrue(all(r["status"] == "unattempted" for r in result["results"][1:]))

    def test_verified_module_filters_leave_uncovered_xtask_work_and_strict_rendering(self):
        fixture = "fn production() {}\n#[cfg(test)]\nmod tests {\n    #[test] fn ok() {}\n}\n"
        owners = {f"xtask/src/tasks/{n}.rs": i for n, (i, _) in queue.MODULE_COMMANDS.items()}
        self.write("Cargo.toml", MANIFEST.replace('["sensor"', '["xtask", "sensor"'))
        self.write("xtask/Cargo.toml", '[package]\nname="xtask"\nversion="0.1.0"\nedition="2024"\n')
        self.write("xtask/src/main.rs", "fn main() {}\n" + GOOD)
        self.write("xtask/tests/ci_subject.rs", GOOD)
        for target in queue.selector.WORKFLOW_CONTRACTS:
            self.write(f"xtask/tests/{target}.rs", GOOD)
        for path in owners:
            self.write(path, fixture)
        self.call("cargo", "generate-lockfile", "--offline")
        # A future ordinary Cargo invocation would still omit the ignored case.
        script = self.write(
            queue.MERGE_SURFACE,
            (WORKSPACE / queue.MERGE_SURFACE).read_text()
            + "\n# required merge surface command 40: ordinary invocation\n"
            "cargo test -p xtask --test changelog_advisory_render --locked -- --nocapture\n",
        )
        self.base = self.commit()
        for path in owners:
            self.write(path, fixture.replace("fn ok()", "fn new_case()"))
        target = "xtask/tests/changelog_advisory_render.rs"
        required = "official_renderer_exercises_the_advisory_cli"
        self.write(target, GOOD + '#[test] #[ignore = "explicit"] fn ' + required + "() {}\n")
        self.head = self.commit()
        names = [
            line.split(": ", 1)[1]
            for line in script.read_text().splitlines()
            if line.startswith("# required merge surface command ")
        ]
        surface = self.tmp / "surface.json"
        receipt = dict(
            kind="required_merge_surface_admission",
            result="pass",
            head=self.head,
            head_at_receipt=self.head,
            tracked_tree_clean=True,
            exit_code=0,
            script_sha256=hashlib.sha256(script.read_bytes()).hexdigest(),
            command_names=names,
            commands_required=len(names),
            commands_attempted=len(names),
        )
        surface.write_text(json.dumps(receipt))
        flags = ("--merge-surface", str(surface))
        self.assertEqual(self.invoke("plan")["plan"]["source"], ["xtask"])
        scoped = self.invoke("plan", True, *flags)["plan"]
        self.assertEqual(scoped["covered_test_modules"], owners)
        self.assertEqual(scoped["source"], [])
        (row,) = scoped["obligations"]
        suite = next(s for s in row["suites"] if s["name"] == "changelog_advisory_render")
        self.assertTrue(suite["include_ignored"])
        self.assertEqual(suite["required_case"], required)
        self.env.pop("CHANGIE_ARCHIVE", None)
        self.assertIn("CHANGIE_ARCHIVE", self.invoke("run", False, *flags)["error"])
        self.env.update(CHANGIE_ARCHIVE=str(surface), QUEUE_PRODUCT_ROOT=str(self.tmp / "another"))
        proof = self.invoke("run", True, *flags)
        self.assertEqual(proof["passed_cases"], 2 + len(queue.selector.WORKFLOW_CONTRACTS))
        self.assertEqual(proof, self.invoke("verify", True, *flags))
        proof["results"][0]["suites"][0]["ignored_cases"] = 1
        self.receipt.write_text(json.dumps(proof))
        self.invoke("verify", False, *flags)
        # A different case cannot stand in for the pinned rendering proof.
        self.write(target, GOOD + '#[test] #[ignore = "explicit"] fn other() {}\n')
        self.head = self.commit()
        self.env["QUEUE_PRODUCT_ROOT"] = str(self.tmp / "third")
        self.invoke("plan", False, *flags)
        receipt.update(head=self.head, head_at_receipt=self.head)
        surface.write_text(json.dumps(receipt))
        self.assertIn("strict Changie case", self.invoke("run", False, *flags)["error"])
        # Even an otherwise complete receipt cannot cover a production edit.
        self.write(next(iter(owners)), "// production\n" + fixture)
        self.head = self.commit()
        receipt.update(head=self.head, head_at_receipt=self.head)
        surface.write_text(json.dumps(receipt))
        self.assertEqual(self.invoke("plan", True, *flags)["plan"]["source"], ["xtask"])

    def test_release_route_runs_exact_module_and_refuses_a_missing_or_ignored_module(self):
        self.write("Cargo.toml", MANIFEST.replace('["sensor"', '["xtask", "sensor"'))
        self.write("xtask/Cargo.toml", '[package]\nname="xtask"\nversion="0.1.0"\nedition="2024"\n')
        release = ".github/workflows/release.yml"
        for target in queue.selector.WORKFLOW_CONTRACTS + queue.selector.GUARDED[release]:
            self.write(f"xtask/tests/{target}.rs", GOOD)
        for i, fixture in enumerate((GOOD, "", "#[ignore] " + GOOD)):
            self.write(
                "xtask/src/main.rs",
                "fn main() {}\n"
                "mod tasks { pub mod release_artifact_check { " + fixture + " } }\n"
                "mod other { mod tasks { mod release_artifact_check {\n"
                '#[test] fn unrelated() -> Result<(), String> { Err("wrong module".into()) }\n'
                "} } }\n",
            )
            self.call("cargo", "generate-lockfile", "--offline")
            self.base = self.commit()
            self.write(release, f"# release fixture {i}\n")
            self.head = self.commit()
            self.env["QUEUE_PRODUCT_ROOT"] = str(self.tmp / f"release-{i}")
            proof = self.invoke("run", i == 0)
            if i:
                self.assertEqual(proof["status"], "not_proven")
                self.assertIn("no runnable cases", proof["error"])
            else:
                self.assertEqual(self.invoke("verify"), proof)
                suite = proof["results"][0]["suites"][0]
                self.assertEqual(suite["module_filters"], ["tasks::release_artifact_check::"])
                self.assertEqual(suite["passed_cases"], 1)
                # A self-consistent census must still describe the selected module.
                unrelated = ["other::tasks::release_artifact_check::unrelated"]
                suite.update(expected_names=unrelated, passed_names=unrelated,
                             case_sha256=queue.runner.case_digest(unrelated))
                proof["results"][0]["case_sha256"] = queue.runner.case_digest(
                    case["case_sha256"] for case in proof["results"][0]["suites"]
                )
                self.receipt.write_text(json.dumps(proof))
                self.invoke("verify", False)

    def test_first_rejection_stops_follow_on_without_retry(self):
        marker = self.tmp / "first"
        self.write(
            "consumer/tests/direct.rs",
            """
#[test] fn once() -> Result<(), Box<dyn std::error::Error>> {
    let marker = std::env::var("FIRST_CASE")?;
    if !std::path::Path::new(&marker).exists() {
        std::fs::write(marker, "first")?;
        return Err("fail once".into());
    }
    Ok(())
}
""",
        )
        self.env["FIRST_CASE"] = str(marker)
        self.write("sensor/tests/second.rs", GOOD + "\n")
        self.head = self.commit()
        result = self.invoke("run", False)
        self.assertEqual(marker.read_text(), "first")
        self.assertIn("exit 101", result["error"])
        self.assertEqual([r["status"] for r in result["results"]], ["failed", "unattempted"])

    def test_child_libtest_output_cannot_add_or_erase_outer_cases(self):
        self.write(
            "sensor/tests/second.rs",
            """
#[test]
fn child_writes_its_own_report() -> std::io::Result<()> {
    if std::env::var_os("CHILD").is_none() {
        let status = std::process::Command::new(std::env::current_exe()?)
            .env("CHILD", "yes").status()?;
        if !status.success() { return Err(std::io::Error::other("child failed")); }
    }
    Ok(())
}
""",
        )
        self.head = self.commit()
        self.assertEqual(self.invoke("run")["passed_cases"], 1)
        self.assertEqual(self.invoke("verify")["passed_cases"], 1)

    def test_ignored_only_suite_is_not_runtime_proof(self):
        self.write("sensor/tests/second.rs", '#[test] #[ignore = "fixture"] fn silent() {}\n')
        self.head = self.commit()
        result = self.invoke("run", False)
        self.assertEqual(result["status"], "not_proven")
        self.assertIn("no runnable cases", result["error"])

    def test_only_exact_disposable_xtask_clippy_fixture_can_invoke_the_tool(self):
        # Read the same throwaway source the real path-overwrite tests use.
        source = WORKSPACE / "xtask/src/tasks/check_lint_policy/tests/path_overwrite.rs"
        manifest, lib = re.findall(r'const FIXTURE_\w+: &str = r#"(.*?)"#;', source.read_text(), re.S)
        root = self.tmp / "worker"
        root.mkdir()
        worker = queue.runner.Worker(SimpleNamespace(root=self.repo), root, time.monotonic() + 60)
        private = worker.output / "xtask-temp"
        private.mkdir()
        command = [
            str(worker.guard),
            "clippy",
            "--offline",
            "--quiet",
            "--lib",
            "--no-deps",
            "--message-format=json",
            "--",
            "-A",
            "clippy::path_buf_push_overwrite",
            "--force-warn",
            "clippy::join_absolute_paths",
        ]
        for index, change in enumerate(
            ("pass", "source", "target", "path", "extra", "flags", "owner", "symlink")
        ):
            cwd = private / f".tmp{index:06}"
            if change == "path":
                cwd = self.tmp / cwd.name
            (cwd / "src").mkdir(parents=True)
            (cwd / "Cargo.toml").write_text(manifest)
            path = cwd / "src/lib.rs"
            path.write_text(lib)
            args = command.copy()
            env = dict(
                self.env,
                CARGO_PKG_NAME="xtask",
                TMPDIR=str(private),
                CARGO_TARGET_DIR=str(cwd / "target"),
                CARGO_BUILD_BUILD_DIR=str(root / "build"),
            )
            if change == "source":
                path.write_text(lib + "// different fixture\n")
            elif change == "target":
                env["CARGO_TARGET_DIR"] = str(root / "target")
            elif change == "extra":
                (cwd / "build.rs").write_text("fn main() {}\n")
            elif change == "flags":
                args[2:2] = ["--manifest-path", str(self.repo / "Cargo.toml")]
            elif change == "owner":
                env["CARGO_PKG_NAME"] = "sensor"
            elif change == "symlink":
                external = self.tmp / "aliased.rs"
                path.rename(external)
                path.symlink_to(external)
            result = subprocess.run(args, env=env, cwd=cwd, capture_output=True, text=True, timeout=45)
            if change == "pass":
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("clippy::join_absolute_paths", result.stdout)
                self.assertFalse(worker.tripwire.exists())
                self.assertTrue((cwd / "build").is_dir())
                self.assertFalse((root / "build").exists())
            else:
                self.assertEqual(result.returncode, 96, change)
                self.assertTrue(worker.tripwire.exists())
                worker.tripwire.unlink()

    def test_swallowed_nested_cargo_attempt_is_not_a_pass(self):
        self.write(
            "sensor/tests/second.rs",
            """
#[test] fn fallback() -> std::io::Result<()> {
    let _status = std::process::Command::new(env!("CARGO")).arg("build").status()?;
    Ok(())
}
""",
        )
        self.head = self.commit()
        result = self.invoke("run", False)
        self.assertIn("nested Cargo build attempted", result["error"])

    def test_base_policy_is_reloaded_and_does_not_lose_the_old_change_side(self):
        for name in (
            queue.PLANNER,
            "scripts/ci/run_parser_integration.py",
            "scripts/ci/queue_product_inputs.py",
        ):
            self.write(name, (WORKSPACE / name).read_text(encoding="utf-8"))
        self.base = self.commit()
        self.git("mv", "sensor/tests/second.rs", "sensor/tests/new_name.rs")
        self.write(
            queue.PLANNER, (WORKSPACE / queue.PLANNER).read_text(encoding="utf-8") + "\n# new selector\n"
        )
        self.head = self.commit()
        result = self.invoke("plan")
        self.assertIn(queue.PLANNER, result["plan"]["wide"])
        self.assertIn("sensor/tests/second.rs", result["plan"]["changed_paths"])
        self.assertIn("sensor/tests/new_name.rs", result["plan"]["changed_paths"])

    def test_stale_group_or_dirty_lease_cannot_reuse_previous_success(self):
        self.write("docs/guide.md", "doc\n")
        self.head = self.commit()
        event = self.tmp / "event.json"
        event.write_text(json.dumps({"merge_group": {"base_sha": self.base, "head_sha": self.head}}))
        self.env.update(
            GITHUB_ACTIONS="true",
            GITHUB_EVENT_NAME="merge_group",
            GITHUB_SHA=self.head,
            GITHUB_EVENT_PATH=str(event),
            GITHUB_RUN_ID="123",
            GITHUB_RUN_ATTEMPT="2",
        )
        self.assertEqual(self.invoke("run")["subject"]["run_attempt"], "2")
        self.env["GITHUB_RUN_ATTEMPT"] = "3"
        self.invoke("verify", False)
        self.env["GITHUB_SHA"] = self.base
        self.assertEqual(self.invoke("run", False)["status"], "not_proven")
        self.env["GITHUB_SHA"] = self.head
        self.write("sensor/src/lib.rs", "modified\n")
        self.assertEqual(self.invoke("run", False)["status"], "not_proven")


if __name__ == "__main__":
    unittest.main()
