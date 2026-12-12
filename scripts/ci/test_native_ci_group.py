"""Execute the native CI guards, exact-commit scanner and cumulative facade selector offline."""
from copy import deepcopy
import json
import os
from pathlib import Path
import subprocess
import unittest

import yaml

from scripts.ci.test_native_facade_group_scope import NativeGitFixture


ROOT = Path(__file__).resolve().parents[2]
FLOW = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_bytes())
JOBS = FLOW['jobs']


class NativeCI(NativeGitFixture):
    def setUp(self):
        super().setUp()
        self.ref = 'refs/heads/gh-readonly-queue/main/pr-7-example'
        self.event = {'action':'checks_requested', 'merge_group':{
            'head_sha':self.head, 'head_ref':self.ref, 'base_sha':self.base, 'base_ref':'refs/heads/main'}}
        self.event_file = self.repo/'event'
        self.subject = f'{self.base}:{self.head}:29:2'
        self.env = {**os.environ, 'GITHUB_SHA':self.head,'GITHUB_REF':self.ref,
                    'GITHUB_EVENT_NAME':'merge_group','GITHUB_EVENT_PATH':str(self.event_file),
                    'GITHUB_REPOSITORY':'EffortlessMetrics/perl-lsp-swarm','GITHUB_REPOSITORY_ID':'1244101844',
                    'GITHUB_WORKFLOW_REF':f'EffortlessMetrics/perl-lsp-swarm/.github/workflows/ci.yml@{self.ref}',
                    'GITHUB_WORKFLOW_SHA':self.head,'GITHUB_RUN_ID':'29','GITHUB_RUN_ATTEMPT':'2',
                    'GITHUB_OUTPUT':str(self.output), 'CI_BASE':self.base,
                    'REQUESTED_HEAD':'','REQUESTED_BASE':''}

    def step(self,job,index,env=None,event=None):
        if isinstance(index, str):
            index = next(i for i, step in enumerate(JOBS[job]['steps']) if index in (step.get('id'), step.get('name')))
        self.output.write_text('')
        self.event_file.write_text(json.dumps(self.event if event is None else event))
        return subprocess.run(['bash','-eo','pipefail','-c',JOBS[job]['steps'][index]['run']],cwd=self.repo,
                              env={**self.env,**(env or {})},capture_output=True,text=True)

    def test_ripr_bootstrap_verification_runs_on_each_pr_job(self):
        source = yaml.safe_load((ROOT / '.github/workflows/ripr.yml').read_bytes())
        jobs = source['jobs']
        for job, step_id in [('route-ripr', 'bootstrap'), ('ripr-github', 'prework')]:
            step = next(s for s in jobs[job]['steps'] if s.get('id') == step_id)
            self.assertEqual(step['if'], "github.event_name == 'pull_request'")
            self.assertIn('scripts/ci/verify_bootstrap_pr.py', source['env']['PAID_PR_ENTRY'])
            self.assertIn('exec bash --noprofile --norc -c "$PAID_PR_ENTRY"', step['run'])

    def test_entry_and_landed_obligations(self):
        self.assertEqual(set(FLOW[True]),{'pull_request','merge_group','workflow_dispatch','push'})
        self.assertEqual(FLOW[True]['pull_request'],{'branches':['main'],'types':['labeled']})
        self.assertEqual(JOBS['draft-pr-check']['steps'][-1]['run'],'python3 -I scripts/ci/facade_group_scope.py')
        self.assertEqual(FLOW[True]['push'], {'branches':['main','master']})
        for job,command in [('public-api-pr','just public-api-check'),
                            ('source-commit-api-ledger','python3 scripts/ci/check_source_commit_api.py')]:
            self.assertTrue(any(command in step.get('run','') for step in JOBS[job]['steps']))
        for job in ('check-all-targets','conflict-markers'):
            self.assertIn("github.event_name != 'pull_request'", JOBS[job]['if'])
            self.assertIn('always()', JOBS[job]['if'])
            self.assertEqual(JOBS[job]['steps'][1]['with']['ref'],'${{ github.sha }}')
            self.assertEqual(JOBS[job]['runs-on'],'ubuntu-24.04')
            self.assertTrue(JOBS[job]['name'].startswith("${{ (github.event_name == 'merge_group' || (github.event_name == 'pull_request' && github.run_attempt == 1 && needs.draft-pr-check.result == 'success'"))
        # These independent advisory workflows used to be separate PR checks.
        self.assertNotIn('native-pr-contracts', JOBS)
        self.assertNotIn('workflow-security-group', JOBS)
        self.assertEqual(set(JOBS['check-all-targets']['needs']),
                         {'draft-pr-check', 'preflight-latest-check', 'conflict-markers'})

    def test_actual_landed_push_guard_and_compile_prerequisites(self):
        # A new squash after failed queue work, a multi-commit update and a
        # same-SHA landing each run against the actual branch transition.
        group = self.head
        self.git('reset', '--hard', self.base)
        self.write('docs/field-note.md', 'squashed change after failed group\n')
        squash = self.commit('landed squash')
        self.write('docs/field-note.md', 'additional direct maintenance\n')
        direct = self.commit('direct maintenance')
        for branch, head in [('main', squash), ('main', direct), ('master', group)]:
            with self.subTest(branch=branch, head=head):
                ref = 'refs/heads/' + branch
                event = dict(ref=ref, before=self.base, after=head, deleted=False)
                env = dict(GITHUB_EVENT_NAME='push', GITHUB_REF=ref, GITHUB_SHA=head, CI_BASE=self.base)
                self.assertEqual(self.step('draft-pr-check', 'guard', env, event).returncode, 0)
                subject = f'{self.base}:{head}:29:2'
                self.assertEqual(self.output.read_text(), f'subject={subject}\nrun_ci=true\n')
                env.update(GUARD_SUBJECT=subject, RUN_CI='true', API_SCOPE='')
                self.assertEqual(self.step('preflight-latest-check', 0, env, event).returncode, 0)
                env.update(GUARD_RESULT='success', PREFLIGHT_RESULT='success', IS_LATEST='true',
                           PREFLIGHT_SUBJECT=subject, CONFLICT_SUBJECT=subject, CONFLICT_RESULT='success')
                self.assertEqual(self.step('check-all-targets', 0, env, event).returncode, 0)
                for key, value in [('before', head), ('after', self.base), ('ref', 'refs/heads/unrelated'), ('deleted', True)]:
                    self.assertNotEqual(self.step('draft-pr-check', 'guard', env, event | {key:value}).returncode, 0)
                    self.assertEqual(self.output.read_text(), '')
                self.assertNotEqual(self.step('check-all-targets', 0, env | {'CONFLICT_SUBJECT': group}, event).returncode, 0)

    def test_preflight_refuses_a_base_move_since_the_bootstrap_guard(self):
        gh = self.repo / 'gh'
        gh.write_text("""#!/bin/bash
set -eu
[[ "$1:$2:$3:$4:$5" == api:--hostname:github.com:repos/EffortlessMetrics/perl-lsp-swarm/branches/main:--jq ]]
jq -r "$6" provider.json
exit "${PROVIDER_EXIT:-0}"
""")
        gh.chmod(0o755)
        env = dict(GITHUB_EVENT_NAME='pull_request', PR_HEAD=self.head, CI_BASE=self.base,
                   BOOTSTRAP_SUBJECT=f'{self.base}:{self.head}:{self.head}:29:2',
                   GUARD_SUBJECT=self.subject, RUN_CI='true', API_SCOPE='',
                   PATH=str(self.repo) + os.pathsep + os.environ['PATH'])
        result = self.step('draft-pr-check', 'guard', env)
        self.assertEqual(result.returncode, 0, result.stderr)
        for base, name, protected, status, ok in [
            (self.base, 'main', True, '0', True), (self.head, 'main', True, '0', False),
            (self.base, 'master', True, '0', False), (self.base, 'main', False, '0', False),
            (self.base, 'main', True, '1', False), ('', 'main', True, '0', False),
        ]:
            with self.subTest(base=base, name=name, protected=protected, status=status):
                (self.repo / 'provider.json').write_text(json.dumps(
                    dict(name=name, protected=protected, commit={'sha':base})))
                result = self.step('preflight-latest-check', 'check', env | {'PROVIDER_EXIT':status})
                self.assertEqual(result.returncode == 0, ok, result.stderr)
                self.assertEqual(self.output.read_text(),
                                 f'subject={self.subject}\nis_latest=true\n' if ok else '')

    def test_native_admission_and_attempt(self):
        good=self.step('draft-pr-check','guard')
        self.assertEqual(good.returncode,0,good.stderr)
        self.assertEqual(self.output.read_text(),f'subject={self.subject}\nrun_ci=true\n')
        for field,val in [('head_sha',''),('head_sha',self.base),('base_sha',self.head),('base_ref','refs/heads/else'),
                          ('head_ref','refs/heads/main')]:
            with self.subTest(field=field,val=val):
                event=deepcopy(self.event);event['merge_group'][field]=val
                self.assertNotEqual(self.step('draft-pr-check','guard',event=event).returncode,0)
                self.assertEqual(self.output.read_text(),'')
        prereq=dict(GUARD_SUBJECT=self.subject,RUN_CI='true',API_SCOPE='false')
        self.assertEqual(self.step('preflight-latest-check',0,prereq).returncode,0)
        for env in ({'GUARD_SUBJECT':''},{'GITHUB_RUN_ATTEMPT':'3'},{'API_SCOPE':''}):
            self.assertNotEqual(self.step('preflight-latest-check',0,{**prereq,**env}).returncode,0)
            self.assertEqual(self.output.read_text(),'')

    def test_terminals_reject_missing_cancelled_skipped_or_stale_evidence(self):
        good=dict(GUARD_RESULT='success',PREFLIGHT_RESULT='success',RUN_CI='true',IS_LATEST='true',
                  GUARD_SUBJECT=self.subject,PREFLIGHT_SUBJECT=self.subject,CONFLICT_RESULT='success',
                  CONFLICT_SUBJECT=self.subject)
        for job in ('conflict-markers','check-all-targets'):
            self.assertEqual(self.step(job,0,good).returncode,0)
            keys=['GUARD_RESULT','PREFLIGHT_RESULT','RUN_CI','IS_LATEST','GUARD_SUBJECT','PREFLIGHT_SUBJECT']
            if job=='check-all-targets':
                keys.extend(['CONFLICT_RESULT','CONFLICT_SUBJECT'])
            for key in keys:
                for bad in ('','skipped','cancelled','failure',self.subject[:-1]+'1'):
                    with self.subTest(job=job,key=key,bad=bad):
                        self.assertNotEqual(self.step(job,0,{**good,key:bad}).returncode,0)
                        self.assertEqual(self.output.read_text(),'')
        self.assertEqual(self.step('check-all-targets','Verify checkout before compiling').returncode,0)
        self.assertNotEqual(self.step('check-all-targets','Verify checkout before compiling',{'GITHUB_SHA':self.base}).returncode,0)

    def test_exact_committed_marker_scan(self):
        clean=self.step('conflict-markers','scan')
        self.assertEqual(clean.returncode,0,clean.stderr)
        self.assertEqual(self.output.read_text(),f'subject={self.subject}\n')
        self.assertNotEqual(self.step('conflict-markers','scan',{'GITHUB_SHA':self.base}).returncode,0)
        self.write('docs/name with spaces', '<<<<<<< branch\n')
        sha=self.commit('committed conflict')
        self.assertNotEqual(self.step('conflict-markers','scan',{'GITHUB_SHA':sha}).returncode,0)
        self.assertEqual(self.output.read_text(),'')
        self.write('docs/name with spaces', 'worktree repair only\n')
        self.assertNotEqual(self.step('conflict-markers','scan',{'GITHUB_SHA':sha}).returncode,0)
        self.git('checkout','--','docs/name with spaces')
        blob=self.git('rev-parse','HEAD:docs/name with spaces')
        (self.repo/'.git'/'objects'/blob[:2]/blob[2:]).unlink()
        self.assertNotEqual(self.step('conflict-markers','scan',{'GITHUB_SHA':sha}).returncode,0)
        self.assertEqual(self.output.read_text(),'')

if __name__=='__main__':
    unittest.main()
