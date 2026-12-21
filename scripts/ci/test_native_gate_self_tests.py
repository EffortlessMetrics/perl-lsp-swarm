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
PACK = 'isolated-fixture-self-tests'
SHELL = 'bash scripts/ci/run_isolated_gate_self_test.sh {0}'
FIXTURES = {
    'installer_path_contract': 'bash scripts/tests/test-install-path-contract.sh',
    'installer_source_version_binding': 'bash scripts/tests/test-install-source-version-binding.sh',
    'windows_fresh_path_oracle': 'bash scripts/tests/test-windows-fresh-path-oracle.sh',
    'rebuild_11983_reject_identity': 'python3 scripts/tests/test-rebuild-11983-reject-identities.py',
    'release_turnkey_handoff': 'bash scripts/tests/test-release-turnkey-handoff.sh',
    'fuzz_bounded_discovery': 'bash -n scripts/fuzz-bounded\nbash scripts/tests/test-fuzz-bounded.sh',
    'pr_plan_head_name_guard': 'bash scripts/tests/test-pr-plan-head-name-guard.sh',
    'security_scan_receipt': 'bash scripts/security_scan_test.sh',
    'flake_extractor_contract': 'python3 -B .ci/scripts/test_extract_failed_tests.py',
}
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
        self.assertEqual(len(jobs) - 1 + len(FIXTURES), 26)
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
                receipt = job['steps'][-1]
                self.assertEqual(receipt['id'], 'group_receipt')
                self.assertEqual(receipt['if'], "success() && github.event_name == 'merge_group'")
                if name != PACK:
                    self.assertEqual(receipt['run'], COMMAND)
                else:
                    self.assertTrue(receipt['run'].rstrip().endswith(COMMAND))
                if name != 'publish-dry-run-self-test':
                    expected.append(f'&& jobs.{name}.outputs.group_subject == {anchor}')
        expected.append(f"&& {anchor} || '' " + '}}')
        self.assertEqual(events['workflow_call']['outputs']['subject']['value'], ' '.join(expected))
        self.assertIn('python3 -B -m unittest scripts.ci.test_native_gate_self_tests',
                      [step.get('run') for job in jobs.values() for step in job['steps']])

    def test_native_ci_and_installer_entry_inputs_have_exact_path_filters(self):
        workflow = yaml.safe_load(WORKFLOW.read_bytes())
        command = next(step['run'] for job in workflow['jobs'].values() for step in job['steps']
                       if step.get('name') == 'Test the native CI and installer workflow entries')
        suites = {module.replace('.', '/') + '.py' for module in command.split()
                  if module.startswith('scripts.ci.')}
        self.assertEqual(suites, {'scripts/ci/test_native_ci_group.py',
                                  'scripts/ci/test_verify_bootstrap_pr.py',
                                  'scripts/ci/test_pr_admission_policy_source.py'})
        inputs = {
            'scripts/ci/verify_bootstrap_pr.py', 'scripts/ci/facade_group_scope.py',
            'scripts/ci/test_native_facade_group_scope.py', '.github/workflows/ci.yml',
            '.github/workflows/ci-landed.yml', '.github/workflows/em-ci-routed-rust.yml',
            '.github/workflows/ripr.yml',
        }
        paths = workflow[True]['pull_request']['paths']
        self.assertEqual((suites | inputs) - set(paths), set())

    def test_isolated_step_commands_and_receipt_join(self):
        doc = yaml.safe_load(WORKFLOW.read_bytes())
        self.assertIn(SHELL.split()[1], doc[True]['pull_request']['paths'])
        steps = doc['jobs'][PACK]['steps']
        fixtures = {step['id']: step for step in steps if step.get('shell') == SHELL}
        self.assertEqual({key: step['run'].strip() for key, step in fixtures.items()}, FIXTURES)
        suite_minutes = sum(step['timeout-minutes'] for step in fixtures.values())
        self.assertGreaterEqual(doc['jobs'][PACK]['timeout-minutes'] - suite_minutes, 5)
        joined = steps[-1]
        self.assertEqual(set(joined['env']), {'EXPECTED'} | {key.upper() for key in fixtures})
        for key, step in fixtures.items():
            self.assertEqual(step['if'], "${{ !cancelled() && steps.checkout.outcome == 'success' }}")
            self.assertEqual(step['timeout-minutes'], 5 if key == 'flake_extractor_contract' else 10)
            self.assertEqual(joined['env'][key.upper()], '${{ steps.' + key + '.outputs.subject }}')
        with tempfile.TemporaryDirectory() as td:
            path = Path(td)
            repo = path / 'repository'
            (repo / 'scripts/ci').mkdir(parents=True)
            receipt_path = Path(COMMAND.split()[-1])
            (repo / receipt_path).write_bytes((ROOT / receipt_path).read_bytes())
            (repo / '.gitattributes').write_text('*.sh text eol=lf\n')
            (repo / 'check.sh').write_bytes(b'echo fixture\n')
            subprocess.run(['git', 'init', '-q'], cwd=repo, check=True)
            subprocess.run(['git', 'add', '.'], cwd=repo, check=True)
            subprocess.run(['git', '-c', 'user.name=test', '-c', 'user.email=test@example.invalid',
                            'commit', '-qm', 'fixture'], cwd=repo, check=True)
            head = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=repo, text=True).strip()
            subject = f'{BASE}:{head}:76:2'
            output, event, command = (path / name for name in ('output', 'event.json', 'command.sh'))
            event.write_text(json.dumps({'action': 'checks_requested', 'merge_group': {
                'base_sha': BASE, 'base_ref': 'refs/heads/main', 'head_sha': head, 'head_ref': REF}}))
            env = dict(os.environ, GITHUB_SHA=head, GITHUB_REF=REF, GITHUB_EVENT_NAME='merge_group',
                       GITHUB_OUTPUT=str(output), GITHUB_EVENT_PATH=str(event), RUNNER_TEMP=td,
                       GITHUB_RUN_ID='76', GITHUB_RUN_ATTEMPT='2')

            def run(argv, variables):
                output.write_text('')
                return subprocess.run(argv, cwd=repo, env=variables, text=True, capture_output=True)

            # A user template can override tracked LF attributes during checkout.
            template = path / 'template'
            (template / 'info').mkdir(parents=True)
            (template / 'info/attributes').write_text('*.sh text eol=crlf\n')
            command.write_text('git show HEAD:check.sh | cmp - check.sh\n')
            shell = ['bash', ROOT / SHELL.split()[1], str(command)]
            config = path / 'gitconfig'
            subprocess.run(['git', 'config', '--file', str(config), 'init.templateDir', str(template)],
                           check=True)
            for inherited in ({'GIT_TEMPLATE_DIR': str(template)}, {'GIT_CONFIG_GLOBAL': str(config)}):
                with self.subTest(inherited=inherited):
                    result = run(shell, env | inherited)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(output.read_text(), f'subject={subject}\n')

            # Each invocation has a private checkout, Git refs, scratch and home.
            # No GitHub command file is available to the tested process.
            marker = 'native-self-test-scratch'
            command.write_text(f'test ! -e {marker} && test ! -e "$HOME/{marker}"\n'
                               f'touch {marker} "$HOME/{marker}"\n'
                               'git update-ref refs/test/private HEAD\n'
                               'test -z "${GITHUB_OUTPUT:-}" && test -z "${GITHUB_ENV:-}"\n')
            for _ in range(2):
                result = run(shell, env)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(output.read_text(), f'subject={subject}\n')
            self.assertFalse((repo / marker).exists())
            self.assertFalse(list(path.glob('gate-self-test.*')))
            command.write_text('exit 7\n')
            self.assertEqual(run(shell, env).returncode, 7)
            self.assertEqual(output.read_text(), '')
            command.write_text('true\n')
            for change in ({'GITHUB_SHA': BASE}, {'GITHUB_RUN_ATTEMPT': '0'}):
                self.assertNotEqual(run(shell, env | change).returncode, 0)
                self.assertEqual(output.read_text(), '')
            for event_name in ('workflow_dispatch', 'pull_request'):
                self.assertEqual(run(shell, env | {'GITHUB_EVENT_NAME': event_name}).returncode, 0)
                self.assertEqual(output.read_text(), '')

            inputs = env | {'EXPECTED': subject} | {key.upper(): subject for key in fixtures}
            receipt = ['bash', '-ec', joined['run']]
            self.assertEqual(run(receipt, inputs).returncode, 0)
            self.assertEqual(output.read_text(), f'subject={subject}\n')
            for key in fixtures:
                for wrong in ('', subject.replace(':76:2', ':76:1')):
                    self.assertNotEqual(run(receipt, inputs | {key.upper(): wrong}).returncode, 0)
                    self.assertEqual(output.read_text(), '')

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
