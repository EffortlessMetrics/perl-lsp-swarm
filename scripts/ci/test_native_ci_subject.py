"""Exercise CI's pre-checkout subject guard and its existing aggregate."""

import json
import os
import re
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import yaml

from scripts.ci.test_evaluate_ci_gate import applicable_needs

ROOT = Path(__file__).resolve().parents[2]
JOBS = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text())["jobs"]
B, H, G = ("a" * 40, "b" * 40, "c" * 40)


class NativeSubjectTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        gh = self.root / "gh"
        gh.write_text(
            "#!/bin/sh\n"
            "test \"$#\" = 2 && test \"$1\" = api && "
            "test \"$2\" = repos/test/repo/pulls/17 || exit 2\n"
            "echo call >> calls\ncat response\nexit \"${API_EXIT:-0}\"\n"
        )
        gh.chmod(0o755)

    def exercise(self, phase, event, remote=None, *, api_exit=0):
        guard = JOBS["draft-pr-check"]["steps"][0]
        self.assertEqual("Verify native PR or queue subject", guard["name"])
        self.assertEqual("github.event_name == 'pull_request' || github.event_name == 'merge_group'", guard["if"])
        self.assertEqual("bash", guard["shell"])
        self.assertEqual("${{ github.token }}", guard["env"]["GH_TOKEN"])
        path = self.root / "event"
        path.write_text(json.dumps(event))
        (self.root / "response").write_text(json.dumps(remote))
        calls = self.root / "calls"
        calls.unlink(missing_ok=True)
        env = {
            **os.environ, "PATH": f"{self.root}:{os.environ['PATH']}",
            "GITHUB_EVENT_NAME": phase, "GITHUB_REPOSITORY": "test/repo",
            "GITHUB_SHA": G, "GITHUB_EVENT_PATH": str(path), "API_EXIT": str(api_exit),
        }
        proc = subprocess.run(["bash", "-e", "-o", "pipefail", "-c", guard["run"]],
                              cwd=self.root, env=env, capture_output=True, text=True)
        self.assertEqual(1 if phase == "pull_request" else 0,
                         len(calls.read_text().splitlines()) if calls.exists() else 0)
        needs = applicable_needs(group=phase == "merge_group")
        is_draft = event.get("pull_request", {}).get("draft") is True
        if phase == "pull_request":
            needs["draft-pr-check"]["outputs"]["run_ci"] = "false"
            for job in ("preflight-latest-check", "check-all-targets", "ux-tests", "merge-gate-shards"):
                needs[job] = {"result": "skipped", "outputs": {}}
        if proc.returncode:
            needs["draft-pr-check"] = {"result": "failure", "outputs": {}}
        result = JOBS["merge-gate"]
        self.assertIn("draft-pr-check", result["needs"])
        self.assertEqual("always()", result["if"])
        finalizer = next(step for step in result["steps"] if step.get("name") == "Gate summary")
        self.assertEqual("${{ steps.editor_results.outputs.remaining_needs }}", finalizer["env"]["NEEDS_JSON"])
        self.assertEqual("${{ github.event_name }}", finalizer["env"]["EVENT_NAME"])
        final = subprocess.run(["bash", "-ec", finalizer["run"]], cwd=ROOT,
                               env={**env, "NEEDS_JSON": json.dumps(needs), "EVENT_NAME": phase,
                                    "PULL_REQUEST_DRAFT": str(is_draft).lower(),
                                    "RUN_HEAD_SHA": H, "LATEST_HEAD_SHA": H, "READY_HEAD_SHA": H},
                               capture_output=True, text=True)
        self.assertEqual(proc.returncode == 0, final.returncode == 0, final.stdout + final.stderr)
        return proc.returncode

    def test_pr_subject_uses_live_metadata_even_for_same_head(self):
        pr = {"number": 17, "state": "open", "draft": False,
              "head": {"ref": "main", "sha": H}, "base": {"ref": "main", "sha": B}}
        event = {"action": "synchronize", "number": 17, "pull_request": pr}
        self.assertEqual(0, self.exercise("pull_request", event, pr))
        for change in ({"head": {"sha": G}}, {"base": {"ref": "main", "sha": G}},
                       {"base": {"ref": "master", "sha": B}}, {"draft": True},
                       {"number": 18}, {"state": "closed"}, {"head": {}}):
            with self.subTest(change=change):
                self.assertNotEqual(0, self.exercise("pull_request", event, {**pr, **change}))
        self.assertNotEqual(0, self.exercise("pull_request", event, pr, api_exit=1))
        draft = {**pr, "draft": True}
        self.assertEqual(0, self.exercise("pull_request", {**event, "pull_request": draft}, draft))

    def test_queue_requires_its_own_group_subject(self):
        def event(head=G, base=B, action="checks_requested"):
            return {"action": action, "merge_group": {"head_sha": head, "base_sha": base}}
        self.assertEqual(0, self.exercise("merge_group", event()))
        for invalid in (event(head=H), event(base=G), event(base="0"*40),
                        event(base=None), event(action="destroyed"), {"number": 17}):
            with self.subTest(invalid=invalid):
                self.assertNotEqual(0, self.exercise("merge_group", invalid))

    def test_result_refuses_unknown_phase_with_all_dependencies_green(self):
        for phase in ("pull_request", "merge_group", "push", "workflow_dispatch", "", "workflow_run"):
            with self.subTest(phase=phase):
                result = subprocess.run(
                    [sys.executable, str(ROOT / "scripts/ci/evaluate_ci_gate.py")],
                    env={**os.environ, "NEEDS_JSON": json.dumps(applicable_needs(group=phase == "merge_group")), "EVENT_NAME": phase},
                    capture_output=True, text=True,
                )
                self.assertEqual(phase in ("merge_group", "push", "workflow_dispatch"), result.returncode == 0)


class NativePhaseSelectionTests(unittest.TestCase):
    def test_routing_and_actual_gate_on_ordinary_ready_and_native_group(self):
        steps = JOBS["draft-pr-check"]["steps"]
        pr = next(s for s in steps if s.get("id") == "pr-phase")
        full = next(s for s in steps if s.get("id") == "guard")
        self.assertEqual("github.event_name == 'pull_request'", pr["if"])
        self.assertEqual("github.event_name != 'pull_request'", full["if"])
        self.assertEqual("${{ steps.pr-phase.outputs.run_ci || steps.guard.outputs.run_ci }}",
                         JOBS["draft-pr-check"]["outputs"]["run_ci"])
        final = next(step for step in JOBS["merge-gate"]["steps"] if step.get("name") == "Gate summary")
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "outputs"
            for event, selected in (("pull_request", "false"), ("merge_group", "true")):
                with self.subTest(event=event):
                    output.write_text("")
                    env = {**os.environ, "GITHUB_EVENT_NAME": event, "GITHUB_OUTPUT": str(output),
                           "GITHUB_STEP_SUMMARY": os.devnull}
                    script = pr["run"] if event == "pull_request" else full["run"]
                    script = re.sub(r"\$\{\{\s*github\.event_name\s*\}\}", event, script)
                    script = re.sub(r"\$\{\{[^}]+\}\}", "", script)
                    subprocess.run(["bash", "-ec", script], check=True, env=env, capture_output=True)
                    routing = dict(row.split("=", 1) for row in output.read_text().splitlines())
                    self.assertEqual(selected, routing["run_ci"])
                    needs = applicable_needs(group=event == "merge_group")
                    needs["draft-pr-check"]["outputs"].update(routing)
                    if selected == "false":
                        for job in ("preflight-latest-check", "check-all-targets", "ux-tests", "merge-gate-shards"):
                            needs[job] = {"result": "skipped", "outputs": {}}

                    def result():
                        cmd = subprocess.run(
                            ["bash", "-ec", final["run"]], cwd=ROOT, capture_output=True,
                            env={**env, "NEEDS_JSON": json.dumps(needs), "EVENT_NAME": event,
                                 "PULL_REQUEST_DRAFT": "false", "RUN_HEAD_SHA": H,
                                 "LATEST_HEAD_SHA": H, "READY_HEAD_SHA": H},
                        )
                        return cmd.returncode

                    self.assertEqual(0, result())
                    if event == "merge_group":
                        needs.pop("check-all-targets")
                        self.assertEqual(1, result())
                        needs["check-all-targets"] = {"result": "failure", "outputs": {}}
                        self.assertEqual(1, result())


class ReadyAdmissionResultTests(unittest.TestCase):
    def test_only_complete_current_pr_admission_passes(self):
        needs = applicable_needs()
        needs["draft-pr-check"]["outputs"]["run_ci"] = "false"
        deferred = ("preflight-latest-check", "check-all-targets", "ux-tests", "merge-gate-shards")
        for name in deferred:
            needs[name] = {"result": "skipped"}
        env = {"EVENT_NAME": "pull_request", "PULL_REQUEST_DRAFT": "false",
               "READY_HEAD_SHA": H, "RUN_HEAD_SHA": H, "LATEST_HEAD_SHA": H}

        def check(rows, code, expected, **overrides):
            proc = subprocess.run(
                [sys.executable, str(ROOT / "scripts/ci/evaluate_ci_gate.py")],
                cwd=ROOT, env={**os.environ, **env, **overrides, "NEEDS_JSON": json.dumps(rows)},
                text=True, capture_output=True,
            )
            self.assertEqual(code, proc.returncode, proc.stdout)
            self.assertIn(expected, proc.stdout)

        check(needs, 0, "admission_passed")
        check(needs, 0, "scoped_noop", PULL_REQUEST_DRAFT="true")
        for event in ("merge_group", "push", "workflow_dispatch", "workflow_run", ""):
            check(needs, 1, "failure", EVENT_NAME=event)
        for name in ("draft-pr-check", "conflict-markers", "rust-formatting"):
            for value in ("failure", "cancelled", "skipped", None):
                altered = dict(needs)
                if value is None:
                    del altered[name]
                else:
                    altered[name] = {"result": value}
                check(altered, 1, name)
        for name in deferred:
            check({k: v for k, v in needs.items() if k != name}, 1, name)
            check({**needs, name: {"result": "success"}}, 1, name)
        check({**needs, "unclassified": {"result": "success"}}, 1, "unclassified")
        for name in ("RUN_HEAD_SHA", "LATEST_HEAD_SHA", "READY_HEAD_SHA"):
            for value in ("", G):
                check(needs, 1, "failure", **{name: value})
        check(needs, 1, "failure", PULL_REQUEST_DRAFT="")

    def test_terminal_metadata_must_still_belong_to_this_ready_pr_and_attempt(self):
        resolve = next(s for s in JOBS["merge-gate"]["steps"]
                       if s.get("name", "").startswith("Resolve the tested head"))
        pr = {"number": 17, "state": "open", "draft": False, "head": {"sha": H},
              "base": {"sha": B, "ref": "main"}}
        run = {"id": 23, "run_attempt": 2, "event": "pull_request", "head_sha": H}
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)
            gh = path / "gh"
            gh.write_text('#!/bin/sh\ncase "$2" in\n'
                          'repos/test/repo/pulls/17) cat pr; exit "$PR_RC";;\n'
                          'repos/test/repo/actions/runs/23) cat run; exit "$RUN_RC";;\n'
                          '*) exit 3;;\nesac\n')
            gh.chmod(0o755)
            event = path / "event"
            event.write_text(json.dumps({"number": 17, "pull_request": pr}))
            output = path / "env"
            for current, attempt, pr_rc, run_rc, expected in (
                (pr, run, 0, 0, H), ({**pr, "draft": True}, run, 0, 0, ""),
                ({**pr, "state": "closed"}, run, 0, 0, ""),
                ({**pr, "number": 18}, run, 0, 0, ""),
                ({**pr, "base": {"sha": G, "ref": "main"}}, run, 0, 0, ""),
                ({**pr, "head": {"sha": G}}, run, 0, 0, ""),
                (pr, {**run, "run_attempt": 1}, 0, 0, ""),
                (pr, {**run, "id": 24}, 0, 0, ""),
                (pr, {**run, "event": "merge_group"}, 0, 0, ""),
                (pr, run, 1, 0, ""), (pr, run, 0, 1, ""),
            ):
                (path / "pr").write_text(json.dumps(current))
                (path / "run").write_text(json.dumps(attempt))
                output.write_text("")
                env = {**os.environ, "PATH": tmp + ":" + os.environ["PATH"], "REPOSITORY": "test/repo",
                       "RUN_ID": "23", "GITHUB_RUN_ATTEMPT": "2", "PR_NUMBER": "17",
                       "GITHUB_ENV": str(output), "GITHUB_EVENT_PATH": str(event),
                       "PR_RC": str(pr_rc), "RUN_RC": str(run_rc)}
                subprocess.run(["bash", "-ec", resolve["run"]], cwd=tmp, env=env,
                               check=True, capture_output=True)
                self.assertEqual(expected, dict(r.split("=", 1) for r in
                                               output.read_text().splitlines())["READY_HEAD_SHA"])
