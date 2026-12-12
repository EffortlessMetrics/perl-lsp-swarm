"""Exact controls for the independently sourced, Evaluate-only installation probe."""

import importlib.util
import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("probe", HERE / "independent_setup_probe.py")
probe = importlib.util.module_from_spec(spec)
spec.loader.exec_module(probe)


class InstallationProbe(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.receipt = Path(self.temp.name) / "receipt"
        self.group = "e" * 40
        self.ref = f"refs/heads/gh-readonly-queue/main/pr-7-{probe.HEAD}"
        self.env = {"GITHUB_EVENT_NAME": "merge_group", "GITHUB_REPOSITORY": probe.REPO,
                    "GITHUB_REPOSITORY_ID": str(probe.REPO_ID), "GITHUB_SHA": self.group,
                    "GITHUB_REF": self.ref, "GITHUB_RUN_ID": "123", "GITHUB_RUN_ATTEMPT": "1",
                    "EXECUTION_OUTCOME": "success"}
        self.event = {"repository": {"id": probe.REPO_ID}, "action": "checks_requested",
                      "merge_group": {"head_ref": self.ref, "head_sha": self.group,
                                      "base_ref": "refs/heads/main", "base_sha": probe.BASE}}
        self.pr = {"number": 7, "state": "open", "draft": False, "merge_commit_sha": self.group,
                   "head": {"repo": {"id": probe.REPO_ID}, "sha": probe.HEAD},
                   "base": {"repo": {"id": probe.REPO_ID}, "ref": "main", "sha": probe.BASE}}
        self.commit = {"sha": self.group, "tree": {"sha": probe.TREE}, "parents": [{"sha": probe.BASE}]}
        self.members = {"totalCount": 1, "nodes": [{"id": "entry",
                                                    "pullRequest": {"number": 7, "headRefOid": probe.HEAD}}]}
        self.api = {f"repos/{probe.REPO}/branches/main": {"commit": {"sha": probe.BASE}},
                    f"repos/{probe.REPO}/pulls/7": self.pr,
                    f"repos/{probe.REPO}/git/ref/{self.ref[5:]}": {"object": {"sha": self.group}},
                    f"repos/{probe.REPO}/git/commits/{self.group}": self.commit,
                    "graphql": {"data": {"repository": {"pullRequest": {"mergeQueueEntry":
                                 {"id": "entry", "mergeQueue": {"entries": self.members}}}}}}}

    def invoke(self, mode, suite=probe.parser_driver):
        probe.run(mode, self.receipt, self.env, self.event, lambda path, *args: self.api[path], suite)

    def head(self):
        self.env.update(GITHUB_EVENT_NAME="pull_request", GITHUB_REF="refs/pull/7/merge")
        self.event.update(action="opened", number=7, pull_request=self.pr.copy())

    def test_admission_never_executes_group_and_refuses_stale_head(self):
        self.head()
        suite = Mock(side_effect=AssertionError)
        self.invoke("execute", suite)
        self.invoke("verify", suite)
        self.event["pull_request"]["head"] = {"sha": "0" * 40}
        with self.assertRaisesRegex(ValueError, "stale"):
            self.invoke("verify", suite)
        suite.assert_not_called()

    def test_original_parser_driver_runs_on_pinned_inputs(self):
        self.invoke("execute")
        self.invoke("verify")
        self.assertEqual(json.loads(self.receipt.read_text())["results"], {"parser_driver_tests": 35})

    def test_missing_or_incomplete_evidence(self):
        with self.assertRaises(FileNotFoundError):
            self.invoke("verify")
        with self.assertRaisesRegex(ValueError, "missing selected"):
            self.invoke("execute", lambda: {})
        self.invoke("execute")
        raw = json.loads(self.receipt.read_text())
        raw["results"] = {}
        self.receipt.write_text(json.dumps(raw))
        with self.assertRaisesRegex(ValueError, "receipt mismatch"):
            self.invoke("verify")

    def test_prior_attempt_or_failed_producer(self):
        self.invoke("execute")
        self.env["GITHUB_RUN_ATTEMPT"] = "2"
        with self.assertRaisesRegex(ValueError, "receipt mismatch"):
            self.invoke("verify")
        self.env.update(GITHUB_RUN_ATTEMPT="1", EXECUTION_OUTCOME="skipped")
        with self.assertRaisesRegex(ValueError, "failed or skipped"):
            self.invoke("verify")

    def test_second_member_after_proof(self):
        self.invoke("execute")
        self.members["totalCount"] = 2
        with self.assertRaisesRegex(ValueError, "queue membership changed"):
            self.invoke("verify")

    def test_base_or_ref_replacement(self):
        self.api[f"repos/{probe.REPO}/branches/main"]["commit"]["sha"] = "0" * 40
        with self.assertRaisesRegex(ValueError, "base moved"):
            self.invoke("execute")
        self.api[f"repos/{probe.REPO}/branches/main"]["commit"]["sha"] = probe.BASE
        self.api[f"repos/{probe.REPO}/git/ref/{self.ref[5:]}"]["object"]["sha"] = "1" * 40
        with self.assertRaisesRegex(ValueError, "stale group ref"):
            self.invoke("execute")

    def test_candidate_workflow_removal_changes_actual_git_tree(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            def git(*args, data=None):
                return subprocess.check_output(["git", "-C", str(root), *args], input=data)
            git("init", "-q", "--bare")
            records = subprocess.check_output(["git", "-C", str(HERE), "ls-tree", "--full-tree", "-z", probe.HEAD])
            entries = [row for row in records.split(b"\0") if row]
            def tree(rows):
                return git("mktree", "-z", "--missing", data=b"\0".join(rows) + b"\0").decode().strip()
            self.assertEqual(tree(entries), probe.TREE)
            removed = [row for row in entries if not row.endswith(b"\t.github")]
            self.assertEqual(len(removed), len(entries) - 1)
            self.commit["tree"]["sha"] = tree(removed)
            with self.assertRaisesRegex(ValueError, "unreviewed group tree"):
                self.invoke("execute", Mock(side_effect=AssertionError))

    def test_changed_receipt_phase(self):
        self.invoke("execute")
        self.head()
        with self.assertRaisesRegex(ValueError, "receipt mismatch"):
            self.invoke("verify")


if __name__ == "__main__":
    unittest.main()
