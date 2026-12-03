"""Exercise the session CLI against real Git worktrees. No remote or runner is used."""
from pathlib import Path
import os
import subprocess
import tempfile
import unittest

CLI = Path(__file__).resolve().parents[2] / "scripts" / "session-feedback"


class SessionFeedbackTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        # A hook or enclosing worktree may export an index or object store.
        # Only the disposable repository may receive fixture commits.
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        self.env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
        self.git("init", "-q", "-b", "base")
        self.git("config", "user.name", "Fixture")
        self.git("config", "user.email", "fixture@example.invalid")
        self.base = self.commit("a.txt", "base\n")

    def git(self, *args):
        return subprocess.check_output(
            ["git", *args], cwd=self.root, env=self.env, text=True
        ).strip()

    def commit(self, path, content):
        (self.root / path).write_text(content)
        self.git("add", "--", path)
        self.git("commit", "-qm", path)
        return self.git("rev-parse", "HEAD")

    def feedback(self, *extra, success=True):
        p = subprocess.run(
            [str(CLI), "base", *extra], cwd=self.root, env=self.env,
            text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        )
        self.assertEqual(p.returncode == 0, success, p.stdout)
        return p.stdout

    def test_dirty_and_untracked_work(self):
        self.git("checkout", "-qb", "topic")
        self.feedback()
        (self.root / "untracked.txt").write_text("<<<<<<< left\n")
        self.assertIn("untracked.txt", self.feedback(success=False))
        (self.root / "untracked.txt").unlink()
        (self.root / "a.txt").write_text("edit with space \n")
        self.feedback(success=False)
        (self.root / "a.txt").write_text("edit\n")
        self.feedback()
        self.feedback("--expect-head", self.base, success=False)

    def test_pinned_refuses_hidden_index_entries(self):
        for flag in ("assume-unchanged", "skip-worktree"):
            with self.subTest(flag=flag):
                self.git("update-index", "--" + flag, "a.txt")
                self.feedback("--expect-head", self.base, success=False)
                self.git("update-index", "--no-" + flag, "a.txt")
        self.feedback("--expect-head", self.base)

    def test_hidden_staged_finding(self):
        self.git("checkout", "-qb", "topic")
        (self.root / "a.txt").write_text("<<<<<<< index\n")
        self.git("add", "a.txt")
        (self.root / "a.txt").write_text("base\n")
        self.feedback(success=False)

    def test_conflicting_merge_needs_a_staged_resolution(self):
        self.git("checkout", "-qb", "topic")
        self.commit("a.txt", "left\n")
        self.git("checkout", "-qb", "other", "base")
        self.commit("a.txt", "right\n")
        with self.assertRaises(subprocess.CalledProcessError):
            self.git("merge", "topic")
        (self.root / "a.txt").write_text("resolved\n")
        self.assertIn("unmerged", self.feedback(success=False))
        self.git("add", "a.txt")
        self.feedback()

    def test_stacked_and_mixed_candidates_rebind(self):
        self.git("checkout", "-qb", "first")
        first = self.commit("one.txt", "one\n")
        self.feedback("--expect-head", first)
        self.git("checkout", "-qb", "stacked")
        stacked = self.commit("two.txt", "two\n")
        self.assertIn(self.base, self.feedback("--expect-head", stacked))
        self.feedback("--expect-head", first, success=False)

        self.git("checkout", "-qb", "other", "base")
        other = self.commit("other.txt", "three\n")
        self.feedback("--expect-head", other)
        self.git("merge", "--no-ff", "--no-edit", "stacked")
        group = self.git("rev-parse", "HEAD")
        self.feedback("--expect-head", stacked, success=False)
        self.feedback("--expect-head", group)
        self.git("commit", "--allow-empty", "-qm", "regenerated group")
        self.assertEqual(self.git("rev-parse", "HEAD^{tree}"), self.git("rev-parse", group + "^{tree}"))
        self.feedback("--expect-head", group, success=False)
        self.feedback("--expect-head", self.git("rev-parse", "HEAD"))

    def test_candidate_set_is_explicit_and_propagates_admission_and_live_failures(self):
        tools = self.root / "scripts"
        tools.mkdir()
        admitted = tools / "cargo-admitted"
        admitted.write_text(
            '#!/bin/sh\necho "$*" >> trace\n'
            'if [ "$1" = --preflight ]; then exit "${PREFLIGHT_EXIT:-0}"; fi\n'
            'exit "${VALIDATOR_EXIT:-0}"\n'
        )
        admitted.chmod(0o755)
        trace = self.root / "trace"
        self.feedback()
        self.assertFalse(trace.exists())
        cmd = "run -p xtask --bin pr-candidate-set --profile agent --locked -- --live"
        for preflight, live in [(1, 0), (0, 1), (0, 0)]:
            with self.subTest(preflight=preflight, live=live):
                self.env.update(PREFLIGHT_EXIT=str(preflight), VALIDATOR_EXIT=str(live))
                self.feedback("--candidate-set", success=not (preflight or live))
                self.assertEqual(trace.read_text().splitlines(),
                                 ["--preflight " + cmd] + ([] if preflight else [cmd]))
                trace.unlink()

    def test_targeted_cargo_preflight_and_refusal(self):
        self.git("checkout", "-qb", "topic")
        (self.root / "scripts").mkdir()
        bindir = self.root / "tools"
        bindir.mkdir()
        def executable(path, body):
            path.write_text("#!/bin/sh\n" + body)
            path.chmod(0o755)
        # Selectors and storage admission are a process-boundary contract.
        executable(bindir / "cargo", 'echo "cargo $*" >> trace\n')
        executable(self.root / "scripts" / "cargo-admitted",
                   'echo "admitted $*" >> trace\nexit "${ADMIT_EXIT:-0}"\n')
        self.env["PATH"] = str(bindir) + os.pathsep + self.env["PATH"]
        self.feedback("--package=", success=False)
        self.feedback("--test=", success=False)
        self.feedback("--package=", "--test=", success=False)
        self.feedback("--package=--all", "--lib", success=False)
        self.feedback("--package", "*", "--lib", success=False)
        self.feedback("--package", "perl-parser", "--test", "*", success=False)
        self.assertFalse((self.root / "trace").exists())
        self.env["ADMIT_EXIT"] = "2"
        args = ["--package", "perl-parser", "--test", "entry"]
        self.feedback(*args, success=False)
        expected = "test -p perl-parser --profile agent --locked --test entry"
        self.assertEqual((self.root / "trace").read_text().splitlines(),
                         ["admitted --preflight " + expected])
        (self.root / "trace").unlink()
        self.env["ADMIT_EXIT"] = "0"
        self.feedback(*args)
        self.assertEqual((self.root / "trace").read_text().splitlines(),
                         ["admitted --preflight " + expected, "cargo fmt --check -p perl-parser",
                          "admitted " + expected])


if __name__ == "__main__":
    unittest.main()
