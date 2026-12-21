"""Exercise the production cumulative facade selector with only Python's standard library."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]


class NativeGitFixture(unittest.TestCase):
    def setUp(self):
        self.storage = tempfile.TemporaryDirectory()
        self.addCleanup(self.storage.cleanup)
        self.repo = Path(self.storage.name)
        self.git('init', '-q')
        self.git('config', 'user.name', 'Fixture')
        self.git('config', 'user.email', 'fixture@example.invalid')
        self.write('.ci/public-api-baselines/ratchet-crates.txt', 'perl-lexer\n')
        self.write('.ci/public-api-baselines/perl-lexer.txt', 'pub fn perl_lexer::tokens()\n')
        self.write('docs/field-note.md', 'original\n')
        self.base = self.commit('protected base')
        self.git('update-ref', 'refs/remotes/origin/main', self.base)
        self.write('docs/field-note.md', 'a candidate note\n')
        self.head = self.commit('native group')
        self.output = self.repo/'github-output'

    def git(self, *args):
        return subprocess.check_output(['git', *args], cwd=self.repo).decode().strip()

    def write(self,path,text):
        target=self.repo/path
        target.parent.mkdir(parents=True,exist_ok=True)
        target.write_text(text)

    def commit(self,message):
        self.git('add','--','.ci','docs')
        self.git('commit','-qm',message)
        return self.git('rev-parse','HEAD')


class NativeFacadeScope(NativeGitFixture):
    def scope(self,sha,base):
        self.output.write_text('')
        subprocess.run([sys.executable,'-I',ROOT/'scripts/ci/facade_group_scope.py'],check=True,cwd=self.repo,
                       env={**os.environ, 'GITHUB_OUTPUT':str(self.output),'GITHUB_SHA':sha,'GROUP_BASE':base,'PROTECTED_REF':'refs/heads/main'},
                       capture_output=True)
        return self.output.read_text()

    def test_invalid_ratchet_inventories_widen_scope(self):
        inventory = '.ci/public-api-baselines/ratchet-crates.txt'
        for case in ('missing', 'directory', 'empty', 'duplicate'):
            with self.subTest(case=case):
                self.git('reset','--hard',self.head)
                path=self.repo/inventory
                path.unlink()
                if case=='directory':
                    self.write(inventory+'/invalid','bad type')
                elif case=='empty':
                    self.write(inventory,'# empty list\n')
                elif case=='duplicate':
                    self.write(inventory,'perl-lexer\nperl-lexer\n')
                candidate=self.commit(case)
                # Even against a protected tip of exactly these bytes, no change
                # may be credited as out of scope with an invalid inventory.
                self.git('update-ref','refs/remotes/origin/main',candidate)
                self.assertEqual(self.scope(candidate,candidate),'selected=true\n')

    def test_cumulative_facade_scope(self):
        self.assertEqual(self.scope(self.head,self.base),'selected=false\n')
        self.write('crates/perl-lexer/src/lib.rs','pub fn changed() {}\n')
        self.git('add','crates')
        predecessor=self.commit('earlier queue member changes facade')
        self.write('docs/field-note.md','last member only changes prose\n')
        sha=self.commit('stacked group')
        self.assertEqual(self.scope(sha,predecessor),'selected=true\n')
        self.git('update-ref','-d','refs/remotes/origin/main')
        self.assertEqual(self.scope(sha,predecessor),'selected=true\n')
