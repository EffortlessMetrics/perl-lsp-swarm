"""Execute the native CI guards, exact-commit scanner and cumulative facade selector offline."""
from copy import deepcopy
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import yaml


ROOT = Path(__file__).resolve().parents[2]
FLOW = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_bytes())
JOBS = FLOW['jobs']
LANDED = yaml.safe_load((ROOT / '.github/workflows/ci-landed.yml').read_bytes())


class NativeCI(unittest.TestCase):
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
        self.ref = 'refs/heads/gh-readonly-queue/main/pr-7-example'
        self.event = {'action':'checks_requested', 'merge_group':{
            'head_sha':self.head, 'head_ref':self.ref, 'base_sha':self.base, 'base_ref':'refs/heads/main'}}
        self.output = self.repo/'github-output'
        self.event_file = self.repo/'event'
        self.subject = f'{self.base}:{self.head}:29:2'
        self.env = {**os.environ, 'GITHUB_SHA':self.head,'GITHUB_REF':self.ref,
                    'GITHUB_EVENT_NAME':'merge_group','GITHUB_EVENT_PATH':str(self.event_file),
                    'GITHUB_REPOSITORY':'EffortlessMetrics/perl-lsp-swarm','GITHUB_REPOSITORY_ID':'1244101844',
                    'GITHUB_WORKFLOW_REF':f'EffortlessMetrics/perl-lsp-swarm/.github/workflows/ci.yml@{self.ref}',
                    'GITHUB_WORKFLOW_SHA':self.head,'GITHUB_RUN_ID':'29','GITHUB_RUN_ATTEMPT':'2',
                    'GITHUB_OUTPUT':str(self.output), 'CI_BASE':self.base,
                    'REQUESTED_HEAD':'','REQUESTED_BASE':''}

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

    def step(self,job,index,env=None,event=None):
        self.output.write_text('')
        self.event_file.write_text(json.dumps(self.event if event is None else event))
        return subprocess.run(['bash','-eo','pipefail','-c',JOBS[job]['steps'][index]['run']],cwd=self.repo,
                              env={**self.env,**(env or {})},capture_output=True,text=True)

    def test_entry_and_landed_obligations(self):
        self.assertEqual(set(FLOW[True]),{'merge_group','workflow_dispatch'})
        self.assertEqual(LANDED[True],{'push':{'branches':['main','master']}})
        self.assertEqual(set(LANDED['jobs']), {'public-api-pr','source-commit-api-ledger'})
        for job,command in [('public-api-pr','just public-api-check'),
                            ('source-commit-api-ledger','python3 scripts/ci/check_source_commit_api.py')]:
            for jobs in (JOBS,LANDED['jobs']):
                self.assertTrue(any(command in step.get('run','') for step in jobs[job]['steps']))
        for job in ('check-all-targets','conflict-markers'):
            self.assertEqual(JOBS[job]['if'],'always()')
            self.assertEqual(JOBS[job]['steps'][1]['with']['ref'],'${{ github.sha }}')
            self.assertEqual(JOBS[job]['runs-on'],'ubuntu-24.04')
            self.assertTrue(JOBS[job]['name'].startswith("${{ github.event_name == 'merge_group' && "))
        contract=JOBS['native-pr-contracts']
        self.assertEqual(contract['if'],"github.event_name == 'merge_group'")
        self.assertEqual(contract['permissions'],{'contents':'read','actions':'read'})
        self.assertEqual(contract['uses'],'./.github/workflows/native-pr-contracts.yml')
        security=JOBS['workflow-security-group']
        self.assertEqual(security['permissions'],{'contents':'read'})
        self.assertEqual(security['uses'],'./.github/workflows/workflow-security-group.yml')
        for dependency in ('native-pr-contracts','workflow-security-group'):
            self.assertIn(dependency,JOBS['check-all-targets']['needs'])

    def test_native_admission_and_attempt(self):
        good=self.step('draft-pr-check',0)
        self.assertEqual(good.returncode,0,good.stderr)
        self.assertEqual(self.output.read_text(),f'subject={self.subject}\nrun_ci=true\n')
        for field,val in [('head_sha',''),('head_sha',self.base),('base_sha',self.head),('base_ref','refs/heads/else'),
                          ('head_ref','refs/heads/main')]:
            with self.subTest(field=field,val=val):
                event=deepcopy(self.event);event['merge_group'][field]=val
                self.assertNotEqual(self.step('draft-pr-check',0,event=event).returncode,0)
                self.assertEqual(self.output.read_text(),'')
        prereq=dict(GUARD_SUBJECT=self.subject,RUN_CI='true',API_SCOPE='false')
        self.assertEqual(self.step('preflight-latest-check',0,prereq).returncode,0)
        for env in ({'GUARD_SUBJECT':''},{'GITHUB_RUN_ATTEMPT':'3'},{'API_SCOPE':''}):
            self.assertNotEqual(self.step('preflight-latest-check',0,{**prereq,**env}).returncode,0)
            self.assertEqual(self.output.read_text(),'')

    def test_terminals_reject_missing_cancelled_skipped_or_stale_evidence(self):
        good=dict(GUARD_RESULT='success',PREFLIGHT_RESULT='success',RUN_CI='true',IS_LATEST='true',
                  GUARD_SUBJECT=self.subject,PREFLIGHT_SUBJECT=self.subject,CONFLICT_RESULT='success',
                  CONFLICT_SUBJECT=self.subject,CONTRACTS_RESULT='success',CONTRACTS_SUBJECT=self.subject,
                  SECURITY_RESULT='success',SECURITY_SUBJECT=self.subject)
        for job in ('conflict-markers','check-all-targets'):
            self.assertEqual(self.step(job,0,good).returncode,0)
            keys=['GUARD_RESULT','PREFLIGHT_RESULT','RUN_CI','IS_LATEST','GUARD_SUBJECT','PREFLIGHT_SUBJECT']
            if job=='check-all-targets':
                keys.extend(['CONFLICT_RESULT','CONFLICT_SUBJECT','CONTRACTS_RESULT','CONTRACTS_SUBJECT','SECURITY_RESULT','SECURITY_SUBJECT'])
            for key in keys:
                for bad in ('','skipped','cancelled','failure',self.subject[:-1]+'1'):
                    with self.subTest(job=job,key=key,bad=bad):
                        self.assertNotEqual(self.step(job,0,{**good,key:bad}).returncode,0)
                        self.assertEqual(self.output.read_text(),'')
        self.assertEqual(self.step('check-all-targets',2).returncode,0)
        self.assertNotEqual(self.step('check-all-targets',2,{'GITHUB_SHA':self.base}).returncode,0)

    def test_exact_committed_marker_scan(self):
        clean=self.step('conflict-markers',2)
        self.assertEqual(clean.returncode,0,clean.stderr)
        self.assertEqual(self.output.read_text(),f'subject={self.subject}\n')
        self.assertNotEqual(self.step('conflict-markers',2,{'GITHUB_SHA':self.base}).returncode,0)
        self.write('docs/name with spaces', '<<<<<<< branch\n')
        sha=self.commit('committed conflict')
        self.assertNotEqual(self.step('conflict-markers',2,{'GITHUB_SHA':sha}).returncode,0)
        self.assertEqual(self.output.read_text(),'')
        self.write('docs/name with spaces', 'worktree repair only\n')
        self.assertNotEqual(self.step('conflict-markers',2,{'GITHUB_SHA':sha}).returncode,0)
        self.git('checkout','--','docs/name with spaces')
        blob=self.git('rev-parse','HEAD:docs/name with spaces')
        (self.repo/'.git'/'objects'/blob[:2]/blob[2:]).unlink()
        self.assertNotEqual(self.step('conflict-markers',2,{'GITHUB_SHA':sha}).returncode,0)
        self.assertEqual(self.output.read_text(),'')

    def scope(self,sha,base):
        self.output.write_text('')
        step=JOBS['draft-pr-check']['steps'][-1]
        self.assertEqual(step['run'],'python3 -I scripts/ci/facade_group_scope.py')
        subprocess.run([sys.executable,'-I',ROOT/'scripts/ci/facade_group_scope.py'],check=True,cwd=self.repo,
                       env={**self.env,'GITHUB_SHA':sha,'GROUP_BASE':base,'PROTECTED_REF':'refs/heads/main'},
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


if __name__=='__main__':
    unittest.main()
