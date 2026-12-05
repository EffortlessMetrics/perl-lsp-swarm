"""Test native CI gate self-test delivery and its exact checkout receipts."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

import yaml


ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / '.github/workflows/ci-gate-self-tests.yml'
COMMAND = 'python3 -IB scripts/ci/self_test_group_receipt.py'
BASE = 'a' * 40
REF = 'refs/heads/gh-readonly-queue/main/pr-7-example'


class NativeGateSelfTests(unittest.TestCase):
    def test_all_leaves_join_on_their_own_success_only_receipts(self):
        doc = yaml.safe_load(WORKFLOW.read_bytes())
        events, jobs = doc[True], doc['jobs']
        self.assertEqual(set(events), {'workflow_call', 'pull_request', 'workflow_dispatch'})
        self.assertEqual(events['pull_request']['branches'], ['master'])
        self.assertEqual(set(events['pull_request']), {'branches', 'paths'})
        for path in ('scripts/ci/self_test_group_receipt.py', 'scripts/ci/test_native_gate_self_tests.py'):
            self.assertIn(path, events['pull_request']['paths'])
        self.assertEqual(len(jobs), 26)
        anchor = 'jobs.publish-dry-run-self-test.outputs.group_subject'
        expected = ["${{ github.event_name == 'merge_group'",
                    f"&& {anchor} == format('{{0}}:{{1}}:{{2}}:{{3}}', github.event.merge_group.base_sha, github.sha, github.run_id, github.run_attempt)"]
        for name, job in jobs.items():
            with self.subTest(job=name):
                self.assertEqual(job['runs-on'], 'ubuntu-24.04')
                self.assertFalse({'if', 'continue-on-error', 'needs'} & job.keys())
                self.assertEqual(job['outputs'], {'group_subject': '${{ steps.group_receipt.outputs.subject }}'})
                checkout = [step for step in job['steps'] if step.get('uses', '').startswith('actions/checkout@')]
                self.assertEqual(len(checkout), 1)
                self.assertEqual(checkout[0]['with']['ref'], '${{ github.sha }}')
                self.assertIs(checkout[0]['with']['persist-credentials'], False)
                self.assertEqual(job['steps'][-1], {
                    'name': 'Record completed native self-test', 'id': 'group_receipt',
                    'if': "success() && github.event_name == 'merge_group'", 'run': COMMAND,
                })
                if name != 'publish-dry-run-self-test':
                    expected.append(f'&& jobs.{name}.outputs.group_subject == {anchor}')
        expected.append(f"&& {anchor} || '' " + '}}')
        self.assertEqual(events['workflow_call']['outputs']['subject']['value'], ' '.join(expected))
        self.assertIn('python3 -B -m unittest scripts.ci.test_native_gate_self_tests',
                      [step.get('run') for job in jobs.values() for step in job['steps']])

    def test_checked_out_event_and_attempt(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            def git(*args):
                return subprocess.check_output(['git', '-C', tmp, *args], text=True).strip()
            git('init', '--quiet')
            git('-c', 'user.name=fixture', '-c', 'user.email=fixture@example.invalid',
                'commit', '--quiet', '--allow-empty', '-m', 'group')
            head = git('rev-parse', 'HEAD')
            event = {'action': 'checks_requested', 'merge_group': {
                'base_sha': BASE, 'head_sha': head, 'head_ref': REF, 'base_ref': 'refs/heads/main'}}
            env = dict(os.environ, GITHUB_EVENT_PATH=str(root / 'event.json'), GITHUB_REF=REF,
                       GITHUB_EVENT_NAME='merge_group', GITHUB_SHA=head, GITHUB_RUN_ID='99',
                       GITHUB_RUN_ATTEMPT='2', GITHUB_OUTPUT=str(root / 'output'))
            def run(payload, changes, *args):
                (root / 'event.json').write_text(json.dumps(payload))
                (root / 'output').write_text('')
                result = subprocess.run(['python3', '-IB', ROOT / COMMAND.split()[-1], *args], cwd=tmp,
                                        env=env | changes, capture_output=True)
                return result.returncode, (root / 'output').read_text()
            self.assertEqual(run(event, {}), (0, f'subject={BASE}:{head}:99:2\n'))
            for cell, key in [('ubuntu-latest', 'cell_ubuntu_latest'), ('1.125.0', 'cell_1_125_0'),
                              ('stable', 'cell_stable'), ('alias', 'cell_alias')]:
                self.assertEqual(run(event, {}, '--cell', cell), (0, f'{key}={BASE}:{head}:99:2\n'))
            for cell in ('', 'a=b', 'ubuntu_latest', 'a\nb'):
                status, output = run(event, {}, '--cell', cell)
                self.assertNotEqual(status, 0)
                self.assertEqual(output, '')
            for delta in ({'GITHUB_EVENT_NAME': 'pull_request'}, {'GITHUB_SHA': BASE},
                          {'GITHUB_REF': 'refs/heads/main'}, {'GITHUB_RUN_ID': '0'},
                          {'GITHUB_RUN_ATTEMPT': '01'}):
                with self.subTest(env=delta):
                    status, output = run(event, delta)
                    self.assertNotEqual(status, 0)
                    self.assertEqual(output, '')
            for delta in ({'base_sha': '0' * 40}, {'base_sha': 'xyz'}, {'base_sha': head},
                          {'base_ref': 'refs/heads/master'}, {'head_ref': 'refs/heads/main'},
                          {'head_sha': 'b' * 40}):
                with self.subTest(group=delta):
                    group = event['merge_group'] | delta
                    status, output = run(event | {'merge_group': group}, {'GITHUB_SHA': group['head_sha']})
                    self.assertNotEqual(status, 0)
                    self.assertEqual(output, '')
            for payload in ({}, event | {'action': 'destroyed'}):
                status, output = run(payload, {})
                self.assertNotEqual(status, 0)
                self.assertEqual(output, '')
