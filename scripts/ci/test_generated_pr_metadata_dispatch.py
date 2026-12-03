"""Execute the generated-PR shell consumers with a recording GitHub adapter.

No network, credentials, product builds or hosted dispatch are used. YAML is read
with the installed PyYAML loader; production catalog authority remains unchanged.
"""
from functools import cached_property
from pathlib import Path
import json
import os
import subprocess
import tempfile
import unittest
import yaml

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = {
    'post-merge-status.yml': ('automation/post-merge-status',
                              ['pr-title-check.yml', 'gate-enforcement-contract.yml']),
    'aggregate-ci-lane-history.yml': ('automation/ci-lane-history',
                                      ['pr-title-check.yml', 'validate-ci-lane-history.yml',
                                       'gate-enforcement-contract.yml']),
}
STUB = '''#!/usr/bin/env python3
import json, os, pathlib, sys
args = sys.argv[1:]
log = pathlib.Path(os.environ['GH_SPY_LOG'])
with log.open('a') as out:
    out.write(json.dumps(args) + '\\n')
if args[:2] == ['pr', 'view']:
    if args != ['pr', 'view', '123', '--json', 'baseRefOid,headRefOid']:
        sys.exit(96)
    if os.environ.get('FAIL_LOOKUP') == '1':
        sys.exit(1)
    count = sum(1 for line in log.read_text(encoding='utf-8').splitlines() if json.loads(line)[:2] == ['pr', 'view'])
    head = 'b' * 40 if count < int(os.environ.get('MOVE_AT', '999')) else 'c' * 40
    print(json.dumps({'baseRefOid': 'a' * 40, 'headRefOid': head}))
    sys.exit(0)
if args[:2] == ['workflow', 'run']:
    sys.exit(1 if args[2] == os.environ.get('FAIL_WORKFLOW') else 0)
sys.exit(99)
'''


def dispatch_step(path):
    workflow = yaml.load(path.read_text(encoding='utf-8'), Loader=yaml.BaseLoader)
    return next(step for step in workflow['jobs']['open-pr']['steps']
                if step.get('name') == 'Raise CI on the generated PR')


class GeneratedMetadataDispatchTests(unittest.TestCase):
    root = ROOT

    def run_step(self, workflow, *, source_root=None, **overrides):
        step = dispatch_step((source_root or self.root) / '.github/workflows' / workflow)
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            (directory / 'gh').write_text(STUB, encoding='utf-8')
            (directory / 'gh').chmod(0o755)
            log = directory / 'calls.jsonl'
            # Resolve only the actual writer's environment. Literal identities
            # here correspond to a simulated create-pr output; no token is needed.
            values = {
                '${{ github.sha }}': 'a' * 40,
                '${{ steps.create-pr.outputs.pull-request-head-sha }}': 'b' * 40,
                '${{ steps.create-pr.outputs.pull-request-number }}': '123',
            }
            env = {'PATH': str(directory) + os.pathsep + os.environ['PATH'],
                   'GH_SPY_LOG': str(log), **overrides}
            for key, value in step['env'].items():
                if key != 'GH_TOKEN':
                    env[key] = values.get(value, value)
            run = subprocess.run(['bash', '-c', step['run']], env=env,
                                 capture_output=True, text=True, timeout=10)
            calls = [json.loads(line) for line in log.read_text(encoding='utf-8').splitlines()]
            return run, calls

    def test_metadata_receivers_accept_dispatch_on_the_generated_branch(self):
        receivers = {name for _, names in WORKFLOWS.values() for name in names}
        for name in sorted(receivers):
            with self.subTest(receiver=name):
                workflow = yaml.load((self.root / '.github/workflows' / name).read_text(
                    encoding='utf-8'), Loader=yaml.BaseLoader)
                self.assertIn('workflow_dispatch', workflow['on'])
                dispatch = workflow['on']['workflow_dispatch'] or {}
                required = [key for key, spec in dispatch.get('inputs', {}).items()
                            if spec.get('required', 'false').lower() == 'true' and 'default' not in spec]
                self.assertEqual(required, [], 'the publication step supplies only --ref')

    def test_publication_dispatches_exact_metadata_set_without_product(self):
        for workflow, (branch, expected) in WORKFLOWS.items():
            with self.subTest(workflow=workflow):
                run, calls = self.run_step(workflow)
                self.assertEqual(run.returncode, 0, run.stderr)
                dispatches = [call for call in calls if call[:2] == ['workflow', 'run']]
                self.assertEqual(dispatches, [['workflow', 'run', item, '--ref', branch]
                                             for item in expected])
                self.assertTrue(all(call[:2] in (['workflow', 'run'], ['pr', 'view']) for call in calls))

    def test_dispatch_failure_stays_red_and_attempts_remaining_metadata(self):
        for workflow, (_, expected) in WORKFLOWS.items():
            for failed in expected:
                with self.subTest(workflow=workflow, failed=failed):
                    run, calls = self.run_step(workflow, FAIL_WORKFLOW=failed)
                    self.assertEqual(run.returncode, 1)
                    self.assertEqual([call[2] for call in calls if call[:2] == ['workflow', 'run']], expected)

    def test_lane_history_lookup_failure_and_head_movement_stay_red(self):
        for options in ({'FAIL_LOOKUP': '1'}, {'MOVE_AT': '1'}, {'MOVE_AT': '2'}):
            with self.subTest(options=options):
                run, calls = self.run_step('aggregate-ci-lane-history.yml', **options)
                self.assertEqual(run.returncode, 1)
                self.assertEqual([call[2] for call in calls if call[:2] == ['workflow', 'run']],
                                 WORKFLOWS['aggregate-ci-lane-history.yml'][1])

    def test_publication_conditions_preserve_refusal_guards(self):
        number = "steps.create-pr.outputs.pull-request-number != '0'"
        fresh = "steps.freshness.outputs.publish == 'true'"
        guards = {
            'post-merge-status.yml': ("needs.generate.outputs.changed == 'true'", fresh, f'{fresh} && {number}'),
            'aggregate-ci-lane-history.yml': (
                "(github.event_name == 'schedule' || github.event_name == 'workflow_dispatch') && needs.aggregate.result == 'success'",
                None, number),
        }
        for workflow, (job_guard, create_guard, publish_guard) in guards.items():
            with self.subTest(workflow=workflow):
                path = self.root / '.github/workflows' / workflow
                job = yaml.load(path.read_text(encoding='utf-8'), Loader=yaml.BaseLoader)['jobs']['open-pr']
                create = next(step for step in job['steps'] if step.get('id') == 'create-pr')
                publish = dispatch_step(path)
                self.assertLess(job['steps'].index(create), job['steps'].index(publish))
                self.assertEqual(job['if'].split(), job_guard.split())
                self.assertEqual(create.get('if'), create_guard)
                self.assertEqual(publish['if'].split(), publish_guard.split())
                for level in (job, create, publish):
                    self.assertIn(level.get('continue-on-error'), (None, 'false'))
                self.assertEqual(job['permissions']['actions'], 'write')
                self.assertEqual(publish['env']['GH_TOKEN'], '${{ github.token }}')


class HistoricalGeneratedMetadataDispatchTests(GeneratedMetadataDispatchTests):
    @cached_property
    def root(self):
        from scripts.ci.test_staged_qualification_workflow_cutover import staged_tree

        return self.enterContext(staged_tree())

    def test_historical_generation_retains_required_dispatch_and_exact_ci_inputs(self):
        from scripts.ci.test_staged_qualification_workflow_cutover import historical_tree

        baseline = self.enterContext(historical_tree())
        for workflow, (branch, metadata) in WORKFLOWS.items():
            with self.subTest(workflow=workflow):
                run, calls = self.run_step(workflow, source_root=baseline)
                self.assertEqual(run.returncode, 0, run.stderr)
                dispatches = [call for call in calls if call[:2] == ['workflow', 'run']]
                self.assertEqual([call[2] for call in dispatches],
                                 ['ci.yml', 'em-ci-routed-rust.yml', 'ripr.yml', *metadata])
                for call in dispatches:
                    expected = ['workflow', 'run', call[2], '--ref', branch]
                    if call[2] == 'ci.yml' or (workflow == 'post-merge-status.yml' and call[2] == 'ripr.yml'):
                        expected.extend(['-f', 'base_sha=' + 'a' * 40, '-f', 'head_sha=' + 'b' * 40])
                    self.assertEqual(call, expected)


if __name__ == '__main__':
    unittest.main()
