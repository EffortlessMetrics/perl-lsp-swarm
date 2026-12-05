"""Replay the native group workflow shell against disposable Git refs (no Actions runs)."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

import yaml


ROOT = Path(__file__).resolve().parents[2]
REUSABLE = ".github/workflows/workflow-security-group.yml"
SELFTEST = ".github/workflows/workflow-security-ratchet-selftest.yml"
QUEUE = "refs/heads/gh-readonly-queue/main/pr-7-test"


class WorkflowSecurityGroup(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.temp.cleanup)
        cls.root = Path(cls.temp.name)
        cls.remote = cls.root / "repo"
        cls.remote.mkdir()
        for path in [".github/workflows", ".github/actions", ".ci/workflow-security-baseline.json",
                     "scripts/ci/test_workflow_security_ratchet.py", "scripts/ci/workflow_security_ratchet.py"]:
            dest = cls.remote / path
            dest.parent.mkdir(parents=True, exist_ok=True)
            if (ROOT / path).is_dir():
                shutil.copytree(ROOT / path, dest)
            else:
                shutil.copy2(ROOT / path, dest)
        cls.git(cls.remote, "init", "-q", "-b", "main")
        cls.git(cls.remote, "add", ".")
        cls.git(cls.remote, "commit", "-qm", "protected controls")
        cls.base = cls.git(cls.remote, "rev-parse", "HEAD")
        cls.git(cls.remote, "checkout", "-qb", QUEUE.removeprefix("refs/heads/"))
        cls.git(cls.remote, "commit", "-q", "--allow-empty", "-m", "synthetic merge group")
        cls.group = cls.git(cls.remote, "rev-parse", "HEAD")
        cls.checkout = cls.root / "protected"
        cls.git(cls.root, "clone", "-q", "--depth=1", "-b", "main", cls.remote.as_uri(), cls.checkout)
        cls.workflow = yaml.safe_load((ROOT / REUSABLE).read_text())
        cls.selftest = yaml.safe_load((ROOT / SELFTEST).read_text())
        provider = cls.root / "gh"
        provider.write_text(
            '#!/bin/sh\n[ "$*" = "api repos/EffortlessMetrics/perl-lsp-swarm/branches/main" ] || exit 1\n'
            "printf '%s\\n' \"$BRANCH_RESPONSE\"\n"
        )
        provider.chmod(0o755)

    @staticmethod
    def git(repo, *args):
        return subprocess.check_output(
            ["git", "-c", "core.hooksPath=/dev/null", "-c", "user.name=Fixture",
             "-c", "user.email=test@example.org", *args], cwd=repo, text=True,
            stderr=subprocess.PIPE,
        ).strip()

    def setUp(self):
        tmp = tempfile.TemporaryDirectory(dir=self.root)
        self.addCleanup(tmp.cleanup)
        self.runner = Path(tmp.name)
        self.subject = f"{self.base}:{self.group}:17:2"
        self.env = dict(
            os.environ, BASE=self.base, GROUP=self.group, GITHUB_REF=QUEUE, GROUP_REF=QUEUE,
            BASE_REF="refs/heads/main", EVENT_ACTION="checks_requested", GITHUB_RUN_ID="17",
            GITHUB_RUN_ATTEMPT="2", GITHUB_SHA=self.group, GITHUB_REPOSITORY="EffortlessMetrics/perl-lsp-swarm",
            GITHUB_REPOSITORY_ID="1244101844", GITHUB_WORKFLOW_SHA=self.group,
            GITHUB_WORKFLOW_REF=f"EffortlessMetrics/perl-lsp-swarm/.github/workflows/native-pr-contracts.yml@{QUEUE}",
            GITHUB_EVENT_NAME="merge_group", GITHUB_OUTPUT=str(self.runner / "output"),
            RUNNER_TEMP=str(self.runner), PYTHONDONTWRITEBYTECODE="1", RESULT="success",
            SUBJECT=self.subject, BRANCH_RESPONSE=json.dumps({"name": "main", "protected": True, "commit": {"sha": self.base}}),
            PATH=str(self.root) + os.pathsep + os.environ["PATH"],
        )

    def step(self, job, name, *, passes=True, cwd=None, **env):
        step = next(step for step in self.source_job(job)["steps"] if step["name"] == name)
        result = subprocess.run(
            ["bash", "-e", "-o", "pipefail", "-c", step["run"]],
            cwd=cwd or (self.remote if job == "candidate" else self.checkout),
            env={**self.env, **env}, capture_output=True, text=True,
        )
        self.assertEqual(result.returncode == 0, passes, f"{job} step {name}: {result.stdout}{result.stderr}")

    def source_job(self, job):
        if job == "candidate":
            return self.selftest["jobs"]["candidate-selftest"]
        return self.workflow["jobs"][job]

    def test_reusable_boundary(self):
        for wf in (self.selftest, self.workflow):
            self.assertEqual(set(wf[True]), {"workflow_call"})
            self.assertEqual(wf["permissions"], {"contents": "read"})
        self.assertEqual(self.selftest[True]["workflow_call"]["outputs"]["subject"]["value"],
                         "${{ jobs.candidate-selftest.outputs.subject }}")
        jobs = self.workflow["jobs"]
        self.assertEqual(jobs["candidate"]["uses"], "./" + SELFTEST)
        event = "github.event_name == 'merge_group' && github.event.action == 'checks_requested'"
        self.assertEqual(jobs["candidate"]["if"], event)
        self.assertEqual(self.source_job("candidate")["if"], event)
        self.assertEqual(jobs["ratchet"]["needs"], "candidate")
        self.assertEqual(jobs["ratchet"]["if"], "always() && " + event)
        for job, ref in [("candidate", "${{ github.sha }}"), ("ratchet", "refs/heads/main")]:
            self.assertEqual(self.source_job(job)["runs-on"], "ubuntu-24.04")
            checkout, upload = [s for s in self.source_job(job)["steps"] if "uses" in s]
            self.assertEqual(upload["with"]["if-no-files-found"], "error")
            self.assertEqual(checkout["with"], {"ref": ref, "persist-credentials": False})
            self.assertEqual(self.source_job(job)["steps"][-1]["id"], "receipt")
            self.assertNotIn("if", self.source_job(job)["steps"][-1])
            self.assertEqual(self.source_job(job)["outputs"]["subject"], "${{ steps.receipt.outputs.subject }}")
        self.assertEqual(self.workflow[True]["workflow_call"]["outputs"]["subject"]["value"],
                         "${{ jobs.ratchet.outputs.subject }}")

    def test_success_replays_all_run_steps(self):
        for job in ("candidate", "ratchet"):
            for step in self.source_job(job)["steps"]:
                if "run" in step:
                    self.step(job, step["name"])
            self.assertEqual((self.runner / "output").read_text(), f"subject={self.subject}\n")
            (self.runner / "output").unlink()
        for report in ("group-selftest.json", "group-findings.json", "group-baseline.json"):
            self.assertIsInstance(json.loads((self.runner / report).read_text()), dict)

    def test_protected_scanner_covers_a_queued_predecessor(self):
        origin = self.runner / "origin"
        checkout = self.runner / "evaluator"
        self.git(self.runner, "clone", "-q", "-b", "main", str(self.remote), origin)
        self.git(origin, "checkout", "-qb", QUEUE.removeprefix("refs/heads/"))
        scanner = Path("scripts/ci/workflow_security_ratchet.py")
        (origin / scanner).write_text("raise SystemExit('predecessor scanner must not run')\n")
        self.git(origin, "add", str(scanner))
        self.git(origin, "commit", "-qm", "queued predecessor changes scanner")
        predecessor = self.git(origin, "rev-parse", "HEAD")
        self.git(origin, "restore", "--source", self.base, "--", str(scanner))
        self.git(origin, "add", str(scanner))
        self.git(origin, "commit", "-qm", "next member restores the protected scanner")
        group = self.git(origin, "rev-parse", "HEAD")
        self.git(self.runner, "clone", "-q", "--depth=1", "-b", "main", origin.as_uri(), checkout)
        self.assertEqual(self.git(checkout, "rev-parse", "HEAD"), self.base)
        subject = f"{predecessor}:{group}:17:2"
        env = {"BASE": predecessor, "GROUP": group, "GITHUB_SHA": group, "GITHUB_WORKFLOW_SHA": group, "SUBJECT": subject}
        for step in self.source_job("ratchet")["steps"]:
            if "run" in step:
                self.step("ratchet", step["name"], cwd=checkout, **env)
        self.assertEqual((self.runner / "output").read_text(), "subject=" + subject + "\n")
        self.assertTrue((self.runner / "group-findings.json").is_file())
        self.assertTrue((self.runner / "group-baseline.json").is_file())

        # B descends from P on a different branch, so B cannot qualify this G.
        fetch = "Confirm protected base and fetch the current group as Git objects"
        sibling = self.git(checkout, "commit-tree", "HEAD^{tree}", "-p", self.base, "-m", "sibling event base")
        self.step("ratchet", fetch, cwd=checkout, passes=False, **(env | {"BASE": sibling}))

        # B is now a real parent of the live G but does not descend from P.
        orphan = self.git(origin, "commit-tree", "HEAD^{tree}", "-m", "unrelated root")
        unrelated = self.git(origin, "commit-tree", "HEAD^{tree}", "-p", orphan, "-m", "unrelated group")
        self.git(origin, "update-ref", QUEUE, unrelated)
        self.step("ratchet", fetch, cwd=checkout, passes=False, BASE=orphan, GROUP=unrelated)

    def test_refuse_wrong_workflow_ref_or_generation(self):
        self.step("ratchet", "Check native group identity", passes=False, GITHUB_WORKFLOW_SHA=self.base)
        self.step("ratchet", "Check native group identity", passes=False, GITHUB_WORKFLOW_REF="other")

    def test_refuse_event_and_candidate_evidence_mismatch(self):
        for key, bad in {"GITHUB_REPOSITORY_ID": "1", "GITHUB_REPOSITORY": "test/repo",
                         "BASE": self.group, "GROUP": "", "GITHUB_SHA": self.base,
                         "GITHUB_REF": "refs/heads/main", "BASE_REF": "refs/heads/side",
                         "EVENT_ACTION": "", "GITHUB_EVENT_NAME": "pull_request",
                         "GITHUB_RUN_ATTEMPT": "0"}.items():
            with self.subTest(key=key):
                self.step("ratchet", "Check native group identity", passes=False, **{key: bad})
        for key, bad in [("RESULT", "skipped"), ("RESULT", "cancelled"), ("RESULT", "failure"),
                         ("SUBJECT", ""), ("SUBJECT", f"{self.base}:{self.group}:17:1")]:
            with self.subTest(key=key, bad=bad):
                self.step("ratchet", "Require the successful self-test for this exact run",
                          passes=False, **{key: bad})

    def test_refuse_stale_or_unprotected_provider(self):
        name = "Confirm protected base and fetch the current group as Git objects"
        for response in ({}, {"name": "main", "protected": False, "commit": {"sha": self.base}},
                         {"name": "main", "protected": True, "commit": {"sha": self.group}}):
            self.step("ratchet", name, passes=False, BRANCH_RESPONSE=json.dumps(response))
        self.step("ratchet", name, passes=False, GROUP="1" * 40)
        self.step("candidate", "Test the group scanner and validate its own baseline", passes=False,
                  GROUP=self.base)

    def test_refuse_stale_at_emission(self):
        name = "Record completed ratchet subject"
        self.step("ratchet", name, passes=False,
                  BRANCH_RESPONSE=json.dumps({"name": "main", "protected": True, "commit": {"sha": self.group}}))
        self.step("ratchet", name, passes=False, GROUP=self.base)
        self.step("ratchet", name, passes=False, GROUP_REF=QUEUE + "-removed")
        self.assertFalse((self.runner / "output").exists())

    def test_group_baseline_cannot_authorize_new_findings(self):
        # The synthetic G has both a self-consistent baseline and an export
        # attribute. Its self-test passes, but B still reads the exact raw blob.
        repo = self.runner / "candidate"
        self.git(self.runner, "clone", "-q", str(self.remote), repo)
        workflow = ".github/workflows/new.yml"
        (repo / workflow).write_text(
            "name: regression\non: push\njobs:\n  test:\n    steps:\n      - uses: actions/checkout@v4\n"
        )
        (repo / ".gitattributes").write_text(f"{workflow} export-ignore\n")
        subprocess.run([sys.executable, "scripts/ci/workflow_security_ratchet.py", "baseline",
                        "--root", ".", "--output", ".ci/workflow-security-baseline.json"],
                       cwd=repo, check=True, capture_output=True)
        self.git(repo, "add", ".")
        self.git(repo, "commit", "-qm", "updated candidate baseline")
        group = self.git(repo, "rev-parse", "HEAD")
        self.git(self.checkout, "fetch", "-q", str(repo), group)
        self.step("candidate", "Test the group scanner and validate its own baseline", cwd=repo, GROUP=group)
        self.step("ratchet", "Read scanner inputs from raw group blobs", GROUP=group)
        self.assertEqual((self.runner / "inert-group" / workflow).read_bytes(), (repo / workflow).read_bytes())
        self.step("ratchet", "Run protected tests and both comparisons on inert group data", passes=False)
        self.assertFalse((self.runner / "group-baseline.json").exists())

    def test_trusted_comparison_requires_candidate_baseline(self):
        self.step("ratchet", "Confirm protected base and fetch the current group as Git objects")
        self.step("ratchet", "Read scanner inputs from raw group blobs")
        (self.runner / "inert-group/.ci/workflow-security-baseline.json").unlink()
        self.step("ratchet", "Run protected tests and both comparisons on inert group data", passes=False)
        self.assertFalse((self.runner / "output").exists())
