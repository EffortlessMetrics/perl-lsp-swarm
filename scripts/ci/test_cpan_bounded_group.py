"""Exercise bounded CPAN path selection and both verdicts on the native group."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from scripts.ci import cpan_bounded_group as cpan


class BoundedCpanTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.repo = Path(temporary.name)
        previous = Path.cwd()
        self.addCleanup(os.chdir, previous)
        os.chdir(self.repo)
        self.git("init", "-q")
        self.git("config", "user.name", "Test")
        self.git("config", "user.email", "test@example.invalid")
        self.git("commit", "--allow-empty", "-qm", "base")
        self.event_file = self.repo / "event.json"
        self.enterContext(patch.dict(os.environ, {
            "GITHUB_EVENT_NAME": "merge_group", "GITHUB_EVENT_PATH": str(self.event_file),
            "GITHUB_RUN_ID": "19", "GITHUB_RUN_ATTEMPT": "2",
        }))

    def git(self, *args):
        return subprocess.check_output(["git", *args], text=True).strip()

    def change(self, path):
        test_file = self.repo / path
        test_file.parent.mkdir(parents=True, exist_ok=True)
        test_file.write_text("fixture\n")
        self.git("add", "--", path)
        self.git("commit", "-qm", path)
        head = self.git("rev-parse", "HEAD")
        os.environ["GITHUB_SHA"] = head
        base = self.git("rev-parse", "HEAD^")
        self.event_file.write_text(json.dumps({
            "action": "checks_requested", "merge_group": {
                "head_sha": head, "base_sha": base, "base_ref": "refs/heads/main",
            },
        }))
        return f"{base}:{head}:19:2"

    def test_selects_original_paths_and_the_producers_and_contracts_itself(self):
        paths = (
            ".ci/cpan-top-1000-distributions.txt", ".ci/cpan-top-50-distributions.txt",
            "xtask/src/main.rs", "xtask/src/tasks/mod.rs", "xtask/src/tasks/cpan_corpus.rs",
            ".github/workflows/ci-group.yml", ".github/workflows/post-merge-corpus-ratchet.yml",
            "scripts/ci/cpan_bounded_group.py", "scripts/ci/test_cpan_bounded_group.py",
            "xtask/tests/corpus_ratchet_checkpoint_policy.rs",
        )
        for path in paths:
            with self.subTest(path=path):
                self.change(path)
                self.assertEqual(cpan.select(), "true")
        self.change("README.md")
        self.assertEqual(cpan.select(), "false")

    def test_exact_selector_subject_precedes_selected_and_skipped_verdicts(self):
        subject = self.change("README.md")
        for choice, result in (("true", "success"), ("false", "skipped")):
            outputs = {"tested_sha": os.environ["GITHUB_SHA"], "cpan_bounded": choice}
            leaf = {"result": result, "outputs": {"group_subject": subject if choice == "true" else ""}}
            base, head, run, attempt = subject.split(":")
            for witness in (None, "", f"{head}:{head}:{run}:{attempt}", f"{base}:{base}:{run}:{attempt}",
                            f"{base}:{head}:18:{attempt}", f"{base}:{head}:{run}:1", subject):
                with self.subTest(choice=choice, witness=witness):
                    selector = dict(outputs)
                    if witness is not None:
                        selector["perimeter_subject"] = witness
                    os.environ["CPAN_SELECTOR"] = json.dumps({"result": "success", "outputs": selector})
                    needs = {"cpan-corpus-bounded": leaf, "other": {"result": "failure"}}
                    if witness == subject:
                        self.assertEqual(cpan.verify(needs), {"other": {"result": "failure"}})
                    else:
                        with self.assertRaisesRegex(ValueError, "scope did not prove"):
                            cpan.verify(needs)


if __name__ == "__main__":
    unittest.main()
