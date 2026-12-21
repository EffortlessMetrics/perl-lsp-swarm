"""Exercise the read-only precondition used by the Pages deployment workflow."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
INTENT = ROOT / "scripts/ci/pages_publish_intent.sh"
REPO = "EffortlessMetrics/perl-lsp-swarm"


class Publication(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.work = self.tmp / "work"
        self.work.mkdir()
        self.git("init", "-q")
        self.git("config", "user.name", "Fixture")
        self.git("config", "user.email", "fixture@localhost")
        (self.work / "scripts").mkdir()
        (self.work / "scripts/populate-book.sh").write_text("set -eu\ncp chapter.md book/src/chapter.md\n")
        (self.work / "book/src").mkdir(parents=True)
        (self.work / "book/src/intro.md").write_text("intro")
        (self.work / "chapter.md").write_text("chapter")
        (self.work / ".gitignore").write_text("book/book/\nbook/src/chapter.md\n")
        job = self.work / ".github/workflows/docs-deploy.yml"
        job.parent.mkdir(parents=True)
        job.write_text("      - name: Install mdBook\n        run: |\n"
                       "          cargo install mdbook --version 0.4.40 --locked || true\n"
                       "      - name: Populate documentation\n")
        self.before = self.commit()
        self.output = self.tmp / "output"
        self.metadata = self.tmp / "repo.json"
        self.branch = self.tmp / "branch.json"
        self.site = self.tmp / "site.json"
        self.site.write_text(json.dumps(dict(url=f"https://api.github.com/repos/{REPO}/pages",
                                            build_type="workflow", html_url="https://example.test/")))
        self.metadata.write_text(json.dumps(dict(id=1244101844, full_name=REPO, has_pages=True)))
        self.tool("mdbook", 'set -eu\nif [ "$1" = --version ]; then echo "mdbook v0.4.40"; exit 0; fi\ntest "$1:$2" = build:book\nmkdir -p book/book\ncp book/src/* book/book/\n')
        self.tool("gh", f'''set -eu
test "$1:$2:$3" = "api:--hostname:github.com"
case "$4" in
  repos/{REPO}) cat "$METADATA";;
  repos/{REPO}/pages) cat "$SITE";;
  repos/{REPO}/branches/main) cat "$BRANCH";;
  *) exit 1;;
esac
''')
        self.head = self.change("notes.md", "unrelated docs")
        self.branch.write_text(json.dumps(dict(name="main",protected=True,commit=dict(sha=self.head))))

    def tool(self, name, script):
        p = self.tmp / name
        p.write_text("#!/bin/sh\n"+script)
        p.chmod(0o755)

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.work, text=True).strip()

    def commit(self):
        self.git("add", ".")
        self.git("commit", "-qm", "fixture")
        return self.git("rev-parse", "HEAD")

    def change(self, path, value):
        (self.work / path).write_text(value)
        return self.commit()

    def attempt(self, event, *, before=None):
        env = os.environ | dict(PATH=f"{self.tmp}:{os.environ['PATH']}", GITHUB_SHA=self.head,
                                GITHUB_EVENT_NAME=event, BEFORE_SHA=before or self.before,
                                GITHUB_OUTPUT=str(self.output), RUNNER_TEMP=str(self.tmp),
                                METADATA=str(self.metadata), SITE=str(self.site), BRANCH=str(self.branch))
        self.output.write_text("")
        subprocess.run(["bash", "scripts/populate-book.sh"],cwd=self.work,env=env,check=True)
        subprocess.run(["mdbook", "build", "book"],cwd=self.work,env=env,check=True)
        proc = subprocess.run(["bash", str(INTENT)],cwd=self.work,env=env,text=True,capture_output=True)
        return proc, self.output.read_text()

    def test_same_book_and_changed_book_on_push(self):
        proc, output = self.attempt("push")
        self.assertEqual((proc.returncode,output),(0,""),proc.stderr)
        self.head = self.change("chapter.md", "new chapter")
        self.branch.write_text(json.dumps(dict(name="main",protected=True,commit=dict(sha=self.head))))
        proc, output = self.attempt("push")
        self.assertEqual((proc.returncode,output),(0,f"publish={self.head}\n"),proc.stderr)

    def test_renderer_transition_requires_explicit_manual_intent(self):
        path = ".github/workflows/docs-deploy.yml"
        original = (self.work / path).read_text()
        for prior_pin, known in [("0.4.39", True), ("floating", False)]:
            previous = self.change(path, original.replace("0.4.40",prior_pin))
            self.head = self.change(path, original)
            self.branch.write_text(json.dumps(dict(name="main",protected=True,commit=dict(sha=self.head))))
            proc, output = self.attempt("push",before=previous)
            self.assertEqual(proc.returncode == 0, known, proc.stderr)
            self.assertEqual(output, "")
            proc, output = self.attempt("workflow_dispatch")
            self.assertEqual((proc.returncode,output),(0,f"publish={self.head}\n"),proc.stderr)

    def test_manual_confirmation_binds_exact_live_tip(self):
        proc, output = self.attempt("workflow_dispatch")
        self.assertEqual((proc.returncode,output),(0,f"publish={self.head}\n"),proc.stderr)
        for record in [dict(name="master",protected=True,commit=dict(sha=self.head)),
                       dict(name="main",protected=False,commit=dict(sha=self.head)),
                       dict(name="main",protected=True,commit=dict(sha=self.before))]:
            self.branch.write_text(json.dumps(record))
            proc, output = self.attempt("workflow_dispatch")
            self.assertNotEqual(proc.returncode, 0)
            self.assertEqual(output, "")

    def test_missing_disabled_and_foreign_repository_cannot_publish(self):
        for record in [{}, dict(id=1244101844,full_name=REPO,has_pages=False),
                       dict(id=1,full_name=REPO,has_pages=True),
                       dict(id=1244101844,full_name="other/repo",has_pages=True),
                       dict(id=1244101844,full_name=REPO,has_pages="true")]:
            self.metadata.write_text(json.dumps(record))
            proc, output = self.attempt("workflow_dispatch")
            self.assertNotEqual(proc.returncode, 0)
            self.assertEqual(output, "")

    def test_absent_or_inaccessible_site_cannot_enter_the_environment(self):
        correct = json.loads(self.site.read_bytes())
        missing = dict(correct)
        del missing["build_type"]
        for record in [None, {}, missing, dict(correct, build_type="unknown"),
                       dict(correct, build_type="legacy"), dict(url="https://api.github.com/repos/elsewhere/docs/pages",
                                     html_url="https://elsewhere.test")]:
            if record is None:
                self.site.unlink()
            else:
                self.site.write_text(json.dumps(record))
            proc, output = self.attempt("workflow_dispatch")
            self.assertNotEqual(proc.returncode, 0)
            self.assertEqual(output, "")

    def test_missing_prior_or_unexpected_event_never_grants_a_receipt(self):
        for event, before in [("release",self.before),("pull_request",self.before),
                              ("push","0"*40),("push","f"*40),("push","invalid")]:
            proc, output = self.attempt(event,before=before)
            self.assertNotEqual(proc.returncode, 0)
            self.assertEqual(output, "")


if __name__ == "__main__":
    unittest.main()
