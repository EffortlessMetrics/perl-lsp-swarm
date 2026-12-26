"""Discriminators for PR cost, actual G selection and completeness (#19326)."""

import contextlib
import copy
import io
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
import native_queue as queue
import native_suites
import native_trusted
import queue_product
import queue_product_run
import rustfmt_check
import verify_rustfmt_receipt
from native_policy import group_checks


class NativeResult(unittest.TestCase):
    def setUp(self):
        self.subject = {
            "phase": "qualification",
            "base": "a" * 40,
            "head": "b" * 40,
            "tree": "c" * 40,
            "members": [{"number": 1, "head": "d" * 40}],
            "queue_eligible": True,
        }
        self.packet = {
            "subject": self.subject,
            "run_id": "20",
            "run_attempt": "1",
            "obligations": [*queue.ADMISSION, "trusted-policy", "product"],
        }
        self.steps = {name: {"outcome": "success", "conclusion": "success"} for name in queue.STEPS}
        self.evidence = self.records()

    def records(self):
        return [
            {
                "plan_sha256": queue.digest(self.packet),
                "phase": phase,
                "results": [{"id": name, "status": "passed"} for name in names],
            }
            for phase, names in [
                ("admission", queue.ADMISSION),
                ("qualification", self.packet["obligations"][len(queue.ADMISSION) :]),
            ]
        ]

    def test_complete_result_and_wrong_current_member(self):
        queue.verify(self.packet, self.subject, self.steps, self.evidence)
        for key in ("head", "base", "tree", "members", "phase"):
            with self.subTest(key=key), self.assertRaises(ValueError):
                queue.verify(self.packet, {**self.subject, key: "other"}, self.steps, self.evidence)

    def test_every_required_step_must_succeed(self):
        for step in self.steps:
            for outcome in ("skipped", "failure", "cancelled", "timed_out", ""):
                with self.subTest(step=step, outcome=outcome), self.assertRaises(ValueError):
                    steps = {**self.steps, step: {**self.steps[step], "outcome": outcome}}
                    queue.verify(self.packet, self.subject, steps, self.evidence)

    def test_wrong_attempt_and_omitted_or_failed_results(self):
        with self.assertRaises(ValueError):
            queue.verify({**self.packet, "run_attempt": "2"}, self.subject, self.steps, self.evidence)
        with self.assertRaises(ValueError):
            queue.verify(self.packet, self.subject, self.steps, self.evidence[:1])
        for record in self.evidence:
            for row in record["results"]:
                for key, value in (
                    ("id", "other"),
                    ("status", "unattempted"),
                    ("status", "cancelled"),
                    ("status", "failed"),
                ):
                    with patch.dict(row, {key: value}), self.assertRaises(ValueError):
                        queue.verify(self.packet, self.subject, self.steps, self.evidence)

    def test_admission_cannot_consume_group_steps(self):
        self.subject["phase"] = "admission"
        self.packet["obligations"] = list(queue.ADMISSION)
        for name in ("rust", "just", "qualification"):
            self.steps[name].update(outcome="skipped", conclusion="skipped")
        evidence = self.records()[:1]
        queue.verify(self.packet, self.subject, self.steps, evidence)
        self.steps["qualification"]["outcome"] = "success"
        with self.assertRaises(ValueError):
            queue.verify(self.packet, self.subject, self.steps, evidence)

    def test_worker_cannot_substitute_plan_subject_attempt_or_duplicate_suite(self):
        suite = {"name": "cli", "kind": "test"}
        job = {
            "schema": "queue-product.v1",
            "status": "planned",
            "subject": {k: self.subject[k] for k in ("base", "head", "tree")}
            | {"run_id": "20", "run_attempt": "1"},
            "plan": {
                "obligations": [
                    {
                        "id": "runtime", "kind": "test", "suites": [suite], "features": ["cli"],
                        "profile": "test", "package": "demo", "resolved_features": ["cli"],
                        "companions": [], "products": [],
                    },
                    {"id": "compile", "kind": "check"},
                ]
            },
        }
        cases = {"expected_cases": 2, "passed_cases": 2}
        built = {"status": "passed", "fresh": 1, "rebuilt": 0}
        names = ["one", "two"]
        proof = {
            **suite, **cases, "features": ["cli"], "profile": "test", "sha256": "b" * 64,
            "case_sha256": queue_product_run.case_digest(names), "passed_names": names, "expected_names": names,
            "ignored_cases": 0, "ignored_names": [], "ignored_sha256": queue_product_run.case_digest([]),
            "executable": "build/debug/build/demo/0123456789abcdef/out/cli-0123456789abcdef",
        }
        product = {
            **copy.deepcopy(job),
            **cases,
            "status": "passed",
            "results": [
                {
                    "id": "runtime",
                    "companion_sha256": {}, "product_sha256": {},
                    **built,
                    **cases,
                    "case_sha256": queue_product_run.case_digest([proof["case_sha256"]]),
                    "suites": [proof],
                },
                {"id": "compile", **built},
            ],
        }
        queue.validate_product(self.packet, job, product)
        for row, key, value in (
            (product, "plan", {"obligations": []}),
            (product, "status", "not_applicable"),
            (product["subject"], "run_attempt", "2"),
            (product["subject"], "head", "f" * 40),
            (product["results"][0], "id", "compile"),
            (product["results"][0], "passed_cases", 0),
            (product["results"][0], "case_sha256", ""),
            (product["results"][1], "status", "skipped"),
            (product["results"][0], "suites", []),
            (proof, "name", "not-cli"),
            (proof, "features", []),
            (proof, "passed_cases", 1),
            (product, "expected_cases", 1),
        ):
            with self.subTest(key=key, value=value), patch.dict(row, {key: value}), self.assertRaises(
                ValueError
            ):
                queue.validate_product(self.packet, job, product)

        for result in (
            {"id": "runtime", "status": "passed"},
            {k: v for k, v in product["results"][0].items() if k != "suites"},
        ):
            with patch.dict(product, results=[result, product["results"][1]]), self.assertRaises(KeyError):
                queue.validate_product(self.packet, job, product)

    def test_replayed_qualification_rejected_even_with_matching_receipts(self):
        self.packet.update(run_attempt="2")
        with self.assertRaisesRegex(ValueError, "replayed"):
            queue.verify(self.packet, self.subject, self.steps, self.records())
        with patch.dict(
            os.environ, GITHUB_EVENT_NAME="merge_group", GITHUB_RUN_ATTEMPT="2"
        ), self.assertRaisesRegex(ValueError, "fresh queue event"):
            queue.plan(self.subject)

    def test_plan_must_precede_build_and_cannot_discharge_surface_by_itself(self):
        self.packet["obligations"].insert(-1, "merge-surface")
        with tempfile.TemporaryDirectory() as folder, patch.object(queue.subprocess, "run") as run:
            out = Path(folder)
            queue.product(self.packet, out, planning=True)
            (args,) = run.call_args.args
            self.assertEqual(args[2], "plan")
            self.assertIn("--expect-surface", args)
            self.assertNotIn("--merge-surface", args)
            queue.save(out / "product-plan.json", {"plan": {"obligations": []}})
            with self.assertRaises(FileNotFoundError):
                queue.product(self.packet, out, planning=False)
            for invocation in run.call_args_list[1:]:
                cmd = invocation.args[0]
                self.assertNotIn("--expect-surface", cmd)
                self.assertIn("--merge-surface", cmd)
                self.assertIn("--expected-plan", cmd)
            self.assertEqual([c.args[0][2] for c in run.call_args_list], ["plan", "run", "verify"])

        for mode in ("run", "verify"):
            with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
                queue_product.main(
                    [mode, "--expect-surface", "--base", "B", "--head", "G", "--receipt", "no"]
                )
        preview = {
            "schema": "queue-product.v1",
            "status": "planned",
            "subject": self.subject,
            "plan": {"obligations": ["a"]},
        }
        with self.assertRaisesRegex(ValueError, "selection drift"):
            queue_product.validate_selection(preview, self.subject, {"obligations": []})

    def test_first_failure_preserves_unstarted_entries(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ), patch.object(
            queue, "execute", side_effect=ValueError("selected failure")
        ) as execute:
            with self.assertRaisesRegex(ValueError, "selected failure"):
                queue.perform("qualification", self.packet, Path(directory))
            self.assertEqual(execute.call_count, 1)
            result = queue.read(Path(directory) / "qualification.json")
            self.assertEqual([r["status"] for r in result["results"]], ["failed", "unattempted"])

    def test_empty_duplicate_and_skipped_runtime_proof_fails(self):
        class Fixture(unittest.TestCase):
            def test_real(self):
                self.assertTrue(True)

            @unittest.skip("inapplicable in fixture")
            def test_skip(self):
                pass

        with tempfile.TemporaryDirectory() as directory, contextlib.redirect_stderr(io.StringIO()):
            receipt = Path(directory) / "case.json"
            native_suites.run([unittest.TestSuite([Fixture("test_real")])], receipt)
            self.assertEqual(queue.read(receipt)["passed"], queue.read(receipt)["expected"])
            for names in ([], ["test_real", "test_real"], ["test_real", "test_skip"]):
                with self.assertRaises(ValueError):
                    native_suites.run([unittest.TestSuite([Fixture(n) for n in names])], receipt)

    def test_duplicate_json_fields_refuse(self):
        with self.assertRaises(ValueError):
            json.loads('{"ok": false, "ok": true}', object_pairs_hook=queue.unique)


class NativeSelection(unittest.TestCase):
    def test_no_path_filter_no_manual_authority(self):
        workflow = yaml.safe_load(Path(queue.WORKFLOW).read_bytes())
        events = workflow[True]
        self.assertEqual(set(events), {"pull_request", "merge_group"})
        for trigger in events.values():
            self.assertFalse({"paths", "paths-ignore"} & trigger.keys())
        self.assertEqual(set(workflow["jobs"]), {"result"})
        result = workflow["jobs"]["result"]
        self.assertEqual(result["name"], "Perl LSP CI Result")
        self.assertNotIn("if", result)
        steps = {s["id"]: s for s in result["steps"] if "id" in s}
        self.assertEqual(set(steps), set(queue.STEPS) | {"final"})
        self.assertEqual(steps["final"]["if"], "always()")
        self.assertIn("native_queue.py final", steps["final"]["run"])
        self.assertIn("native_queue.py qualification", steps["qualification"]["run"])
        for name in ("rust", "just", "qualification"):
            self.assertEqual(steps[name]["if"], "github.event_name == 'merge_group'")
        self.assertFalse(steps["source"]["with"]["persist-credentials"])

    def test_ux_history_is_only_acquired_for_the_selected_contract(self):
        def selection(package, name):
            return {"plan": {"obligations": [{"package": package, "suites": [{"name": name}]}]}}

        with patch.object(queue, "provision_ux_history") as load:
            queue.provision_tools(selection("perl-lsp-ux-tests", "other"))
            queue.provision_tools(selection("another", "quarantine_registry_contract"))
            load.assert_not_called()
            queue.provision_tools(selection("perl-lsp-ux-tests", "quarantine_registry_contract"))
            load.assert_called_once_with()

    def test_ux_history_needs_full_history_and_rechecks_a_bounded_credential_free_fetch(self):
        pins = ("35148aedd111bda2d918f91c637fb24353ff541a", "42cd94189150bfe082b692627bb19232a38d31db")
        with patch.object(queue, "git", return_value=b"true\n"), self.assertRaisesRegex(ValueError, "shallow"):
            queue.provision_ux_history()
        with patch.object(queue, "git", return_value=b"false\n"), patch.object(
            queue, "missing_ux_history", return_value=[]
        ), patch.object(queue.subprocess, "run") as fetch:
            queue.provision_ux_history()
            fetch.assert_not_called()
        with patch.object(queue, "git", return_value=b"false\n"), patch.object(
            queue, "missing_ux_history", side_effect=[list(pins), []]
        ), patch.object(queue.subprocess, "run") as fetch, patch.dict(
            os.environ, GH_TOKEN="unused", GITHUB_TOKEN="unused", GIT_ASKPASS="unused"
        ):
            queue.provision_ux_history()
            fetch.assert_called_once()
            args, kwargs = fetch.call_args
            command, = args
            self.assertEqual(command[-3:], ["https://github.com/EffortlessMetrics/perl-lsp-swarm.git", *pins])
            self.assertIn("--no-write-fetch-head", command)
            self.assertIn("--no-tags", command)
            self.assertIn("credential.helper=", command)
            self.assertNotIn("--depth", command)
            self.assertTrue(kwargs["check"])
            self.assertLessEqual(kwargs["timeout"], 60)
            self.assertEqual(kwargs["env"]["GIT_TERMINAL_PROMPT"], "0")
            self.assertFalse({"GH_TOKEN", "GITHUB_TOKEN", "GIT_ASKPASS"} & kwargs["env"].keys())
        with patch.object(queue, "git", return_value=b"false\n"), patch.object(
            queue, "missing_ux_history", return_value=[pins[0]]
        ), patch.object(queue.subprocess, "run"), self.assertRaisesRegex(ValueError, "missing UX"):
            queue.provision_ux_history()

    def test_pr_inventory_cannot_call_product_planner_even_on_build_inputs(self):
        subject = {
            "phase": "admission",
            "base": "b" * 40,
            "head": "a" * 40,
            "tree": "d" * 40,
            "members": [{"number": 5}],
        }
        with patch.dict(
            os.environ,
            GITHUB_EVENT_NAME="pull_request",
            GITHUB_SHA="a" * 40,
            GITHUB_REPOSITORY="example/test",
            GITHUB_RUN_ID="1",
            GITHUB_RUN_ATTEMPT="1",
        ), patch.object(
            queue,
            "git",
            side_effect=[b"a" * 40, b"d" * 40, b"Cargo.toml\0old name\nfile\0new.rs\0", b"e" * 40],
        ), patch.object(
            queue, "reviewed_checks", side_effect=AssertionError("product on PR")
        ):
            packet = queue.plan(subject)
            self.assertEqual(packet["obligations"], queue.ADMISSION)
            self.assertIn("old name\nfile", packet["paths"])

    def test_admission_uses_installed_formatter_and_does_not_resolve_a_compiler(self):
        with patch.object(queue.subprocess, "check_output", return_value="/bin/cargo"), patch.object(
            queue.subprocess, "run"
        ) as invoked:
            queue.formatting({"head": "a" * 40, "tree": "b" * 40, "phase": "admission"}, Path("evidence"))
        self.assertEqual(invoked.call_count, 2)
        for call in invoked.call_args_list:
            self.assertIn("--formatter-only", call.args[0])
            self.assertNotIn("--rustc", call.args[0])
            self.assertEqual(call.kwargs["env"]["RUSTUP_AUTO_INSTALL"], "0")
            self.assertEqual(call.kwargs["env"]["CARGO_NET_OFFLINE"], "true")

    def test_formatter_verifier_checks_the_producer_process_record(self):
        command = ["cargo", "fmt", "--manifest-path", "pkg/Cargo.toml", "--", "--check"]
        process = rustfmt_check.ProcessResult(tuple(command), 0, None, False, "", "", False, False)
        record = rustfmt_check.command_record(process)
        verify_rustfmt_receipt.verify_command(record, command, "formatter")
        for change in (
            {"command": command[:-1]}, {"exit_code": False}, {"timed_out": True},
            {"signal": 9}, {"stdout_truncated": True}, {"spawn_error": "missing"},
        ):
            with self.subTest(change=change), self.assertRaises(verify_rustfmt_receipt.VerificationError):
                verify_rustfmt_receipt.verify_command({**record, **change}, command, "formatter")

    def test_formatter_overlaps_large_tail_without_unbounded_buffering(self):
        manifests = [{"package": f"p{i}", "manifest": f"p{i}/Cargo.toml"} for i in range(12)]
        inventory = copy.deepcopy(manifests)
        targets = [
            {"manifest": manifest["manifest"], "name": f"t{j}"}
            for manifest, size in zip(manifests, [1] * 8 + [2, 4, 6, 4], strict=True)
            for j in range(size)
        ]
        runner = rustfmt_check.Runner(deadline=float("inf"), max_output_bytes=256)

        def clean(command, **kwargs):
            return rustfmt_check.ProcessResult(tuple(command), 0, None, False, "", "", False, False)

        # Even when all large packages occur last in the inventory, the
        # initial window must have a full batch of ordinary work available.
        for cpus, prefix in (
            (2, [10, 9, 0, 1]),
            (3, [10, 9, 11, 0, 1, 2]),
            (4, [10, 9, 11, 8, 0, 1, 2, 3]),
        ):
            with (
                self.subTest(cpus=cpus),
                patch.object(os, "sched_getaffinity", return_value=set(range(cpus)), create=True),
                patch.object(runner, "run", side_effect=clean),
                patch.object(
                    rustfmt_check.ThreadPoolExecutor, "submit", autospec=True,
                    side_effect=rustfmt_check.ThreadPoolExecutor.submit,
                ) as submit,
            ):
                rows = rustfmt_check.formatter_runs(
                    manifests, runner, targets=targets, root=Path("."), env={}, cargo=Path("cargo")
                )
                observed = []
                for row, findings in rows:
                    self.assertEqual(row["status"], "pass")
                    self.assertFalse(findings)
                    self.assertLessEqual(submit.call_count - len(observed), 2 * cpus)
                    observed.append(row["manifest"])
                submitted = [call.args[2] for call in submit.call_args_list]
                self.assertEqual(submitted[:len(prefix)], [inventory[i] for i in prefix])
                self.assertCountEqual(submitted, inventory)
                self.assertEqual(observed, [m["manifest"] for m in inventory])
                self.assertEqual(manifests, inventory)

    def test_formatter_pool_is_bounded_and_never_resets_an_exhausted_deadline(self) -> None:
        manifests = [{"package": f"p{n}", "manifest": f"p{n}/Cargo.toml"} for n in range(12)]
        runner = rustfmt_check.Runner(deadline=0.0, max_output_bytes=256)
        for count in (1, 2, 16, None):
            with (
                self.subTest(count=count),
                patch.object(
                    os, "sched_getaffinity", return_value=set(range(count or 0)), create=True,
                    side_effect=OSError if count is None else None,
                ),
                patch.object(os, "cpu_count", return_value=None),
                patch.object(runner, "run", side_effect=AssertionError("started after expiry")),
                patch.object(
                    rustfmt_check, "ThreadPoolExecutor", wraps=rustfmt_check.ThreadPoolExecutor
                ) as pool,
            ):
                results = list(rustfmt_check.formatter_runs(
                    manifests, runner, targets=[], root=Path("."), env={}, cargo=Path("cargo")
                ))
                if count in (1, None):
                    pool.assert_not_called()
                else:
                    pool.assert_called_once_with(max_workers=min(4, count))
                self.assertEqual([row["package"] for row, _ in results], [m["package"] for m in manifests])
                self.assertTrue(all(row["timed_out"] and not row["command"] and not findings
                                    for row, findings in results))

    def test_formatter_worker_unavailable_fails_closed(self):
        runner = rustfmt_check.Runner(deadline=0.0, max_output_bytes=256)
        with (
            patch.object(os, "sched_getaffinity", return_value={0, 1}, create=True),
            patch.object(rustfmt_check.ThreadPoolExecutor, "submit", side_effect=RuntimeError("no threads")),
            self.assertRaisesRegex(rustfmt_check.InstrumentError, "could not schedule formatter"),
        ):
            list(rustfmt_check.formatter_runs(
                [{"manifest": "a", "package": "a"}, {"manifest": "b", "package": "b"}],
                runner, targets=[], root=Path("."), env={}, cargo=Path("cargo"),
            ))

    def test_formatter_preserves_classified_errors_and_their_records(self):
        runner = rustfmt_check.Runner(deadline=float("inf"), max_output_bytes=256)
        manifests = [{"package": "a", "manifest": "a/Cargo.toml"}]
        for error in (
            rustfmt_check.EvidenceError("unknown subject"),
            rustfmt_check.InstrumentError("failed probe", {"exit_code": 2}),
        ):
            with self.subTest(error=type(error).__name__), patch.object(runner, "run", side_effect=error):
                with self.assertRaises(type(error)) as caught:
                    list(rustfmt_check.formatter_runs(
                        manifests, runner, targets=[], root=Path("."), env={}, cargo=Path("cargo"),
                    ))
                self.assertIs(caught.exception, error)

    def test_docs_and_mixed_group_obligations(self):
        self.assertEqual(
            group_checks(["docs/ci/tutorial.md"], "HEAD"), ["product-plan", "trusted-policy", "product"]
        )
        mixed = group_checks(["docs/ci/tutorial.md", ".github/workflows/ripr.yml"], "HEAD")
        self.assertEqual(mixed[0], "product-plan")
        self.assertIn("merge-surface", mixed)
        self.assertIn("ripr-contract", mixed)
        self.assertIn("queue-contract", mixed)
        self.assertIn("public-api", group_checks(["crates/perl-parser/src/lib.rs"], "HEAD"))

    def test_trusted_evaluator_checks_the_entire_squash_chain(self):
        with tempfile.TemporaryDirectory() as tmp, contextlib.chdir(tmp):

            def git(*args):
                return subprocess.check_output(["git", *args], text=True).strip()

            git("init", "-q")
            tree = git("write-tree")
            commits = []
            for i in range(3):
                parent = ["-p", commits[-1]] if commits else []
                commits.append(
                    git(
                        "-c",
                        "user.name=Fixture",
                        "-c",
                        "user.email=f@example.invalid",
                        "commit-tree",
                        tree,
                        "-m",
                        str(i),
                        *parent
                    )
                )
            b, a, g = commits
            group = dict(base=b, head=g, members=[{"commit": a}, {"commit": g}])
            self.assertEqual(native_trusted.exact_event(group), "native_queue_stack")
            self.assertEqual(
                native_trusted.exact_event(dict(base=a, head=g, members=[{"commit": g}])), "merge_group"
            )
            for subset in ([], [a], [g], [a, a], [g, a], [a, b, g]):
                with self.assertRaisesRegex(ValueError, "edge"):
                    native_trusted.exact_event(dict(group, members=[{"commit": c} for c in subset]))

    def test_actual_git_marker_failure_and_scan_error(self):
        with tempfile.TemporaryDirectory() as tmp:

            def git(*args):
                return subprocess.check_output(["git", "-C", tmp, *args], stderr=subprocess.STDOUT)

            git("init", "--quiet")
            for text, clean in (("ok\n", True), ("<<<<<<< old\n", False)):
                Path(tmp, "candidate").write_text(text)
                git("add", "candidate")
                git(
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "commit",
                    "--quiet",
                    "-m",
                    "fixture",
                )
                head = git("rev-parse", "HEAD").decode().strip()
                with contextlib.chdir(tmp):
                    if clean:
                        queue.execute("conflicts", {"subject": {"head": head}}, tmp, "")
                    else:
                        with self.assertRaises(ValueError):
                            queue.execute("conflicts", {"subject": {"head": head}}, tmp, "")
            with contextlib.chdir(tmp), self.assertRaises(ValueError):
                queue.execute("conflicts", {"subject": {"head": "0" * 40}}, tmp, "")


if __name__ == "__main__":
    unittest.main()
