"""Run the production final command after mutating one fixture at a time."""

import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import native_queue as queue
import native_trusted


class NativeFiles(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        tree = root / "tree"
        tree.mkdir()
        self.out = root / "proof"
        self.out.mkdir()
        self.enterContext(contextlib.chdir(tree))
        self.enterContext(patch.dict(os.environ))
        for name in list(os.environ):
            if name.startswith("GIT_"):
                del os.environ[name]

        def commit(path):
            target = Path(path)
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text("fixture\n")
            queue.git("add", path)
            queue.git(
                "-c", "user.name=Fixture", "-c", "user.email=test@example.invalid",
                "commit", "--quiet", "-m", "fixture",
            )
            return queue.git("rev-parse", "HEAD").decode().strip()

        queue.git("init", "--quiet")
        base = commit(queue.WORKFLOW)
        changed = "scripts/ci/test_native_receipts.py"
        head = commit(changed)
        tree_id = queue.git("rev-parse", "HEAD^{tree}").decode().strip()
        repo = "EffortlessMetrics/perl-lsp-swarm"
        ref = f"refs/heads/gh-readonly-queue/main/pr-7-{base}"
        os.environ.update(
            GITHUB_EVENT_NAME="merge_group", GITHUB_SHA=head, GITHUB_REPOSITORY=repo,
            GITHUB_REF=ref, GITHUB_JOB="result", GITHUB_WORKFLOW="Native queue",
            GITHUB_WORKFLOW_REF=f"{repo}/{queue.WORKFLOW}@{ref}", GITHUB_WORKFLOW_SHA=head,
            GITHUB_RUN_ID="42", GITHUB_RUN_ATTEMPT="1", GITHUB_STEP_SUMMARY=os.devnull,
        )
        self.steps = {k: {"outcome": "success", "conclusion": "success", "outputs": {}} for k in queue.STEPS}
        self.steps["source"]["outputs"]["commit"] = head
        member = dict(number=7, head="f" * 40, commit=head, title_body_sha256="d" * 64)
        self.subject = dict(
            base=base, head=head, tree=tree_id, members=[member], phase="qualification", queue_eligible=True
        )
        self.write("subject", self.subject)
        self.write("current", self.subject)
        self.expected = dict(
            schema="queue-product.v1", subject=dict(base=base, head=head, tree=tree_id, run_id="42", run_attempt="1"),
            status="planned", expected_cases=0, passed_cases=0, results=[],
            plan=dict(changed_paths=[changed], obligations=[dict(id="compile", kind="check")]),
        )
        self.result = dict(
            self.expected, status="passed", results=[dict(id="compile", status="passed", fresh=0, rebuilt=1)]
        )
        self.report = dict(
            schema_version="semantic_close_containment_report.v1", repository=repo, pull_request_number=7,
            posture="PASS", aggregate_code="PASS_NOT_APPLICABLE", rows=[], semantic_completion_proven=False,
            subject_snapshot=dict(
                source="pulls_api", head_sha=member["head"], event_head_sha=member["head"],
                title_body_sha256=member["title_body_sha256"],
            ),
        )
        self.reports = {
            "formatter": dict(result="pass", subject=dict(repository_sha=head, repository_tree_sha=tree_id)),
            "product-plan": self.expected,
            "native-suites": dict(expected=["test_one"], passed=["test_one"]),
            "portfolio": dict(self.expected, plan=dict(self.expected["plan"], wide=["portfolio preview"])),
            "enforcement-tests": dict(expected=["test_two"], passed=["test_two"]),
            "enforcement": dict(status="SUCCESS", findings=[]),
            "docs-contract": dict(findings=[]),
            "triggers": dict(overall_ok=True),
            "non-rust": dict(
                outcome="pass", repository=repo, event_name="merge_group", base_sha=base, subject_sha=head,
                evaluator_commit=base, subject_tree_sha=tree_id,
            ),
            "cp00-7": self.report,
            "product-run": self.result,
        }

    def write(self, name, data):
        queue.save(self.out / f"{name}.json", data)

    def produce(self):
        files = {
            "formatting": ["formatter"],
            "product-plan": ["product-plan"],
            "queue-contract": ["native-suites", "portfolio"],
            "enforcement": ["enforcement-tests", "enforcement", "docs-contract"],
            "workflow-policy": ["triggers"],
            "trusted-policy": ["non-rust", "cp00-7"],
            "product": ["product-run"],
        }

        def execute(name, *_):
            for report in files.get(name, []):
                self.write(report, self.reports[report])

        for action in ("plan", "admission", "qualification"):
            outputs = self.out.parent / action
            outputs.write_text("")
            os.environ["GITHUB_OUTPUT"] = str(outputs)
            with patch.object(queue, "execute", execute), patch.object(
                sys, "argv", ["native_queue.py", action, str(self.out)]
            ), contextlib.redirect_stdout(io.StringIO()):
                queue.main()
            step = "subject" if action == "plan" else action
            self.steps[step]["outputs"] = dict(line.split("=", 1) for line in outputs.read_text().splitlines())

    def final(self, ok=False, **env):
        result = self.out / "result.json"
        result.unlink(missing_ok=True)
        run = subprocess.run(
            [sys.executable, "-B", queue.__file__, "final", self.out],
            env=dict(os.environ, STEP_OUTCOMES=json.dumps(self.steps), **env), capture_output=True,
        )
        self.assertEqual(run.returncode == 0, ok, run.stderr[-600:])
        self.assertEqual(result.exists(), ok)

    def test_selected_files_and_phase_bytes_are_required(self):
        self.produce()
        self.final(ok=True)
        result = queue.read(self.out / "result.json")
        self.assertEqual(result["step_sha256"], {
            f"{stem}.json": hashlib.sha256((self.out / f"{stem}.json").read_bytes()).hexdigest()
            for stem in ("subject", "plan", "admission", "qualification")
        })
        for name in self.reports:
            with self.subTest(removed=name):
                path = self.out / f"{name}.json"
                data = path.read_bytes()
                path.unlink()
                try:
                    self.final()
                finally:
                    path.write_bytes(data)
        for name in ("subject", "plan", "admission", "qualification", "product-run", "native-suites"):
            with self.subTest(rewritten=name):
                path = self.out / f"{name}.json"
                data = path.read_bytes()
                path.write_bytes(data + b"\n")
                try:
                    self.final()
                finally:
                    path.write_bytes(data)

    def test_joint_empty_product_rewrite_cannot_erase_selected_work(self):
        self.produce()
        empty = dict(self.expected["plan"], obligations=[])
        self.write("product-plan", dict(self.expected, plan=empty))
        self.write("product-run", dict(self.result, plan=empty, status="not_applicable", results=[]))
        self.final()

    def test_both_native_statuses_checkout_and_workflow_are_required(self):
        self.produce()
        for key in ("GITHUB_JOB", "GITHUB_WORKFLOW_REF", "GITHUB_WORKFLOW_SHA"):
            with self.subTest(key=key):
                self.final(**{key: "other"})
        with patch.dict(self.steps["source"]["outputs"], commit="e" * 40):
            self.final()
        for step in queue.STEPS:
            with self.subTest(step=step), patch.dict(self.steps[step], conclusion="failure"):
                self.final()
        for step in ("subject", "admission", "qualification"):
            with self.subTest(missing=step), patch.dict(self.steps[step], outputs={}):
                self.final()

    def test_matching_step_hashes_cannot_certify_invalid_reports(self):
        for key, delta in (
            ("formatter", dict(result="failed")),
            ("native-suites", dict(expected=[], passed=[])),
            ("native-suites", dict(expected=["a", "a"], passed=["a", "a"])),
            ("enforcement-tests", dict(passed=[])),
            ("triggers", dict(overall_ok=False)),
            ("non-rust", dict(evaluator_commit="b" * 40)),
            ("cp00-7", dict(posture="NOT_PROVEN")),
        ):
            with self.subTest(report=key, delta=delta), patch.dict(self.reports[key], delta):
                try:
                    self.produce()
                except ValueError:
                    continue
                self.final()

    def test_containment_report_must_match_the_live_pr_snapshot(self):
        member = self.subject["members"][0]
        repo = os.environ["GITHUB_REPOSITORY"]
        native_trusted.validate_containment(self.report, member, repo)
        for key, wrong in (
            ("source", "fixture"), ("event_head_sha", "e" * 40),
            ("head_sha", "e" * 40), ("title_body_sha256", "e" * 64),
        ):
            with self.subTest(field=key), patch.dict(self.report["subject_snapshot"], {key: wrong}):
                with self.assertRaises(ValueError):
                    native_trusted.validate_containment(self.report, member, repo)
