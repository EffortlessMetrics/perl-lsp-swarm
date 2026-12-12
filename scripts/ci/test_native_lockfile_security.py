"""Exercise native scan projections, cumulative policy operands and refusal paths."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

import yaml


ROOT = Path(__file__).resolve().parents[2]


def flow(name):
    return yaml.safe_load((ROOT / f".github/workflows/{name}.yml").read_text())


def steps(job):
    return {s.get('id', s.get('name')): s for s in job['steps']}


class LockfileSecurityTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.candidate = self.root / 'candidate'
        self.candidate.mkdir()
        def git(*args, cwd=self.candidate):
            return subprocess.check_output(['git', *args], cwd=cwd, text=True).strip()
        self.git = git
        git('init','-qb','main')
        git('config','user.name','Fixture')
        git('config','user.email','fixture@example.invalid')
        config = self.candidate / '.github/dependency-review-config.yml'
        config.parent.mkdir()
        config.write_text('fail-on-severity: high\n')
        git('add','.'); git('commit','-qm','protected')
        self.p = git('rev-parse','HEAD')
        git('update-ref','refs/remotes/origin/main',self.p)
        config.write_text('warn-only: true\n')
        git('commit','-qam','queued predecessor')
        self.b = git('rev-parse','HEAD')
        (self.candidate/'Cargo.lock').write_text('changed')
        git('add','.'); git('commit','-qm','group')
        self.g = git('rev-parse','HEAD')
        git('worktree','add','--detach',str(self.root/'policy'),self.p)
        script_dir = self.candidate/'scripts/ci'
        script_dir.mkdir(parents=True)
        for s in ('group_pr_portfolio.py','security_scan_subject.py'):
            shutil.copyfile(ROOT/'scripts/ci'/s,script_dir/s)
        ref = 'refs/heads/gh-readonly-queue/main/pr-7-'+self.b
        event = {'action':'checks_requested','merge_group':{'head_sha':self.g,'base_sha':self.b,
                     'base_ref':'refs/heads/main','head_ref':ref}}
        (self.root/'event').write_text(json.dumps(event))
        self.out = self.root/'out'
        self.env = dict(PATH=str(self.root)+':'+os.environ['PATH'], GITHUB_EVENT_NAME='merge_group',
                        GITHUB_REF=ref,GITHUB_REPOSITORY='EffortlessMetrics/perl-lsp-swarm',
                        GITHUB_REPOSITORY_ID='1244101844',GITHUB_WORKFLOW_SHA=self.g,
                        GITHUB_WORKFLOW_REF='EffortlessMetrics/perl-lsp-swarm/.github/workflows/native-pr-contracts.yml@'+ref,
                        GITHUB_EVENT_PATH=str(self.root/'event'), GITHUB_SHA=self.g, GITHUB_RUN_ID='57',
                        GITHUB_RUN_ATTEMPT='2',GITHUB_OUTPUT=str(self.out),BASE=self.b,GROUP=self.g,PROTECTED=self.p,
                        RUNNER_TEMP=str(self.root))
        gh=self.root/'gh'
        gh.write_text('''#!/bin/bash
set -eu
case "$2" in
  "repos/$GITHUB_REPOSITORY/branches/main") [[ "$4" == *'.protected == true'* ]]; cat "$RUNNER_TEMP/main";;
  "repos/$GITHUB_REPOSITORY/git/ref/${GITHUB_REF#refs/}") cat "$RUNNER_TEMP/group";;
  *) exit 99;;
esac
''')
        gh.chmod(0o755)
        (self.root/'main').write_text(self.p)
        (self.root/'group').write_text(self.g)
        self.dep=steps(flow('dependency-review')['jobs']['dependency-review'])

    def run_step(self, step, *, cwd=None, success=True, **overrides):
        self.out.write_text('')
        proc = subprocess.run(['bash','-eo','pipefail','-c',step['run']],cwd=cwd or self.root,
            env=self.env|overrides,text=True,capture_output=True)
        self.assertEqual(proc.returncode == 0, success, (step.get('name'),proc.stderr))
        return dict(line.split('=',1) for line in self.out.read_text().splitlines())

    def test_actual_subject_and_protected_policy(self):
        subject=f'{self.b}:{self.g}:57:2'
        self.assertEqual(self.run_step(self.dep['protected']),{'sha':self.p})
        self.assertEqual(self.run_step(self.dep['identity'],cwd=self.candidate),{'subject':subject})
        self.run_step(self.dep['policy'])
        for job in flow('ci-security-group')['jobs'].values():
            self.assertEqual(self.run_step(steps(job)['identity'],cwd=self.candidate),
                             {'protected': self.p, 'subject':subject})
        for changes in ({'GITHUB_WORKFLOW_SHA':self.b},{'GITHUB_WORKFLOW_REF':'alien@'+self.env['GITHUB_REF']},
                        {'GITHUB_RUN_ATTEMPT':''},{'GITHUB_SHA':self.b},{'PROTECTED':self.b}):
            self.run_step(self.dep['identity'],cwd=self.candidate,success=False,**changes)
        (self.root/'policy/.github/dependency-review-config.yml').write_text('warn-only: true\n')
        self.run_step(self.dep['policy'],success=False)
        (self.root/'main').write_text('')
        self.run_step(self.dep['protected'],success=False)

    def test_incomplete_comparisons_cannot_emit_a_receipt(self):
        ok = {'SUMMARY':'<h1>Dependency Review</h1><h2>Scanned Files</h2>None','CHANGES':'[]'}
        self.run_step(self.dep['complete'], **ok)
        for broken in ({'CHANGES':''},{'CHANGES':'{}'},{'SUMMARY':''},{'SUMMARY':ok['SUMMARY']+'<h2>Snapshot Warnings</h2>'}):
            self.run_step(self.dep['complete'],success=False,**(ok|broken))
        for which in ('group','main'):
            f=self.root/which; prev=f.read_text(); f.write_text('d'*40)
            self.run_step(self.dep['complete'],success=False,**ok)
            f.write_text(prev)

    def test_native_trivy_keeps_protected_config_and_group_ignore_data(self):
        job=flow('ci-security-group')['jobs']['trivy']
        identity=steps(job)['identity']
        self.git('checkout','-q','--detach',self.p)
        config=self.candidate/'trivy.yaml';config.write_text('fixture: true\n')
        self.git('add','trivy.yaml');self.git('commit','-qm','protected scanner control')
        protected=self.git('rev-parse','HEAD')
        self.git('update-ref','refs/remotes/origin/main',protected)
        self.git('commit','--allow-empty','-qm','B');base=self.git('rev-parse','HEAD')
        (self.candidate/'.trivyignore').write_text('# group policy data\n')
        self.git('add','.trivyignore');self.git('commit','-qm','group ignore')
        def exercise(good):
            group=self.git('rev-parse','HEAD');ref='refs/heads/gh-readonly-queue/main/pr-7-'+base
            (self.root/'event').write_text(json.dumps({'action':'checks_requested','merge_group':{
                'base_sha':base,'head_sha':group,'base_ref':'refs/heads/main','head_ref':ref}}))
            self.run_step(identity,cwd=self.candidate,success=good,BASE=base,GROUP=group,GITHUB_SHA=group,
                GITHUB_WORKFLOW_SHA=group,GITHUB_REF=ref,GITHUB_WORKSPACE=str(self.root),
                GITHUB_WORKFLOW_REF='EffortlessMetrics/perl-lsp-swarm/.github/workflows/native-pr-contracts.yml@'+ref)
        exercise(True)
        self.assertEqual((self.root/'trivy.yaml').read_bytes(),config.read_bytes())
        self.assertEqual((self.root/'.trivyignore').read_text(),'# group policy data\n')
        config.unlink();self.git('commit','-qam','delete protected scanner configuration')
        exercise(False)

    def test_archive_retains_findings_without_claiming_publication(self):
        trivy = steps(flow('ci-security-group')['jobs']['trivy'])
        archive = trivy['archive_receipt']
        subject = f'{self.b}:{self.g}:57:2'
        opts = {'SUBJECT':subject,'ARTIFACT_ID':'314','GITHUB_STEP_SUMMARY':str(self.root/'summary')}
        file = self.root/'trivy-results.sarif'
        file.write_text('{"version":"2.1.0","runs":[{}]}')
        proof = self.run_step(archive, **opts)
        self.assertEqual(proof,{'subject':subject,'artifact_id':'314','sha256':hashlib.sha256(file.read_bytes()).hexdigest()})
        for changes in ({'GITHUB_RUN_ATTEMPT':'3'},{'SUBJECT':''},{'ARTIFACT_ID':'0'},{'ARTIFACT_ID':'wrong'}):
            self.run_step(archive,success=False,**(opts|changes))
        file.write_text('{"version":"2.1.0","runs":[]}')
        self.run_step(archive,success=False,**opts)

    def test_native_workers_and_checks_preserve_product_commands(self):
        security=flow('ci-security')
        self.assertEqual(security[True]['pull_request']['branches'],['master'])
        self.assertEqual(set(security[True]),{'pull_request','push','schedule','workflow_dispatch','workflow_run'})
        dep=flow('dependency-review')
        self.assertEqual(dep[True]['pull_request']['branches'],['main','!main'])
        self.assertEqual(self.dep['review']['with'],{'config-file':'./policy/.github/dependency-review-config.yml',
            'base-ref':'${{ steps.protected.outputs.sha }}','head-ref':'${{ github.sha }}'})
        self.assertIn("steps.complete.outcome == 'success'", dep['jobs']['dependency-review']['outputs']['subject'])
        native=flow('ci-security-group')
        self.assertEqual(native['permissions'], {'contents':'read'})
        self.assertEqual(set(native[True]),{'workflow_call'})
        self.assertNotIn('subject',native[True]['workflow_call']['outputs'])
        self.assertEqual(set(native['jobs']),{'cargo-audit','cargo-deny','trivy'})
        for name,job in native['jobs'].items():
            self.assertEqual(job['runs-on'],'ubuntu-24.04')
            self.assertFalse(job['steps'][0]['with']['persist-credentials'])
            self.assertNotIn('permissions',job)
            self.assertIn("job.status == 'success'",job['outputs']['subject'])
            self.assertIn(f"jobs.{name}.outputs.subject",native[True]['workflow_call']['outputs']['scan_subject']['value'])
        orig=security['jobs']['trivy-repo-scan']['steps']
        native_steps=steps(native['jobs']['trivy'])
        for idx,original in [('report',orig[1]),('high',orig[3])]:
            existing=native_steps[idx]
            self.assertEqual(existing['uses'],original['uses'])
            self.assertEqual({k:v for k,v in existing['with'].items() if k not in ('output','scan-ref','cache','cache-dir')},
                             {k:v for k,v in original['with'].items() if k not in ('output','scan-ref','cache','cache-dir')})
        self.assertNotIn('if',native_steps['high'])
        for scan in ('report', 'high'):
            self.assertEqual(native_steps[scan]['with']['scan-ref'],'candidate')
            self.assertEqual(native_steps[scan]['with']['cache'],'false')
        self.assertEqual(native_steps['sarif_artifact']['with']['if-no-files-found'],'error')
        self.assertTrue(any('upload-sarif' in s.get('uses','') for s in orig))
        self.assertFalse(any('upload-sarif' in s.get('uses','') for s in native_steps.values()))
        self.assertIn('awaiting_protected_publisher',native[True]['workflow_call']['outputs']['publication_state']['value'])
        audit=steps(native['jobs']['cargo-audit'])['audit']
        shim=self.root/'cargo'
        shim.write_text('#!/bin/bash\n[[ "$*" == "audit --json" ]] || exit 99\nprintf "{}\\n"\nexit "${FIXTURE_RC:-0}"\n')
        shim.chmod(0o755)
        self.run_step(audit)
        self.run_step(audit,success=False,FIXTURE_RC='1')
        self.assertEqual(steps(native['jobs']['cargo-deny'])['deny']['run'],
            steps(security['jobs']['cargo-deny'])['Run cargo-deny (all checks)']['run'])


if __name__ == '__main__':
    unittest.main()
