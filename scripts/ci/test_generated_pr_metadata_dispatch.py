"""Execute installed and historical generated-PR shell consumers with a recorder.

No network, credentials, product builds or hosted dispatch are used. YAML is read
with the installed PyYAML loader; production catalog authority remains unchanged.
The #17903 projected tree is an inactive historical rehearsal, not the selected
native PR/G cutover. Both generations must exclude retired title dispatch.
"""
from pathlib import Path
import json
import os
import subprocess
import tempfile
import unittest
import yaml
from scripts.ci.test_staged_qualification_workflow_cutover import staged_tree

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = {
    'post-merge-status.yml': ('automation/post-merge-status',
                              ['gate-enforcement-contract.yml']),
    'aggregate-ci-lane-history.yml': ('automation/ci-lane-history',
                                      ['validate-ci-lane-history.yml',
                                       'gate-enforcement-contract.yml']),
}
PRODUCT_WORKFLOWS = ['ci.yml', 'em-ci-routed-rust.yml', 'ripr.yml']
BASE = 'a' * 40
HEAD = 'b' * 40
STUB = '''#!/usr/bin/env python3
import json, os, pathlib, sys
args = sys.argv[1:]
log = pathlib.Path(os.environ['GH_SPY_LOG'])
with log.open('a') as out:
    out.write(json.dumps(args) + '\\n')
if args[:2] == ['pr', 'view']:
    if os.environ.get('FAIL_LOOKUP') == '1':
        sys.exit(1)
    if 'PR_JSON' in os.environ:
        print(os.environ['PR_JSON'])
        sys.exit(0)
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
    return next(step for job in workflow['jobs'].values() for step in job.get('steps', [])
                if step.get('name') == 'Raise CI on the generated PR')


class GeneratedMetadataDispatchTests(unittest.TestCase):
    def setUp(self):
        # Exercise the unapplied historical leaf as well as tracked callers.
        # Successful rehearsal does not admit this old manual-only generation.
        self.root = self.enterContext(staged_tree())

    def run_step(self, workflow, *, source_root=None, **overrides):
        step = dispatch_step((source_root or self.root) / '.github/workflows' / workflow)
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            (directory / 'gh').write_text(STUB, encoding='utf-8')
            (directory / 'gh').chmod(0o755)
            log = directory / 'calls.jsonl'
            branch, _ = WORKFLOWS[workflow]
            # Isolated environment contains only fixture identities; no real token.
            env = dict(PATH=str(directory) + os.pathsep + '/usr/bin:/bin',
                       GH_SPY_LOG=str(log), BRANCH=branch, PR_NUMBER='123',
                       CREATED_HEAD_SHA=HEAD, BASE_SHA=BASE,
                       GENERATED_HEAD_SHA=HEAD, **overrides)
            run = subprocess.run(['bash', '--noprofile', '--norc', '-c', step['run']], env=env,
                                 cwd=directory,
                                 capture_output=True, text=True, timeout=10)
            calls = [json.loads(line) for line in log.read_text(encoding='utf-8').splitlines()]
            return run, calls

    def expected_dispatches(self, workflow, names, *, installed=False):
        branch, _ = WORKFLOWS[workflow]
        calls = []
        for name in names:
            args = ['workflow', 'run', name, '--ref', branch]
            binds_subject = name == 'ci.yml' or (
                workflow == 'post-merge-status.yml' and name == 'ripr.yml')
            if installed and binds_subject:
                args += ['-f', 'base_sha=' + BASE, '-f', 'head_sha=' + HEAD]
            calls.append(args)
        return calls

    def test_installed_generation_retains_required_dispatch_and_exact_ci_inputs(self):
        for workflow, (_, metadata) in WORKFLOWS.items():
            with self.subTest(workflow=workflow):
                run, calls = self.run_step(workflow, source_root=ROOT)
                self.assertEqual(run.returncode, 0, run.stderr)
                dispatches = [call for call in calls if call[:2] == ['workflow', 'run']]
                self.assertEqual(dispatches, self.expected_dispatches(
                    workflow, [*PRODUCT_WORKFLOWS, *metadata], installed=True))
                if workflow == 'aggregate-ci-lane-history.yml':
                    lookups = [call for call in calls if call[:2] == ['pr', 'view']]
                    self.assertEqual(lookups, [
                        ['pr', 'view', '123', '--json', 'baseRefOid,headRefOid'],
                    ] * 3)

    def test_publication_dispatches_exact_metadata_set_without_product(self):
        for workflow, (_, expected) in WORKFLOWS.items():
            with self.subTest(workflow=workflow):
                run, calls = self.run_step(workflow)
                self.assertEqual(run.returncode, 0, run.stderr)
                dispatches = [call for call in calls if call[:2] == ['workflow', 'run']]
                self.assertEqual(dispatches, self.expected_dispatches(workflow, expected))
                self.assertTrue(all(call[:2] in (['workflow', 'run'], ['pr', 'view']) for call in calls))

    def test_dispatch_failure_stays_red_and_attempts_remaining_metadata(self):
        for workflow, (_, expected) in WORKFLOWS.items():
            for failed in expected:
                with self.subTest(workflow=workflow, failed=failed):
                    run, calls = self.run_step(workflow, FAIL_WORKFLOW=failed)
                    self.assertEqual(run.returncode, 1)
                    self.assertEqual([call for call in calls if call[:2] == ['workflow', 'run']],
                                     self.expected_dispatches(workflow, expected))

    def test_installed_dispatch_failure_stays_red_and_attempts_all_retained_workflows(self):
        for workflow, (_, metadata) in WORKFLOWS.items():
            expected = [*PRODUCT_WORKFLOWS, *metadata]
            for failed in expected:
                with self.subTest(workflow=workflow, failed=failed):
                    run, calls = self.run_step(workflow, source_root=ROOT, FAIL_WORKFLOW=failed)
                    self.assertEqual(run.returncode, 1)
                    self.assertEqual([call for call in calls if call[:2] == ['workflow', 'run']],
                                     self.expected_dispatches(workflow, expected, installed=True))

    def test_installed_lane_lookup_refusal_preserves_other_dispatches(self):
        for options in ({'FAIL_LOOKUP': '1'}, {'MOVE_AT': '1'}, {'MOVE_AT': '2'},
                        {'PR_JSON': '{}'}, {'PR_JSON': '{"headRefOid": "' + HEAD + '"}'},
                        {'PR_JSON': 'invalid json'}):
            with self.subTest(options=options):
                workflow = 'aggregate-ci-lane-history.yml'
                run, calls = self.run_step(workflow, source_root=ROOT, **options)
                self.assertEqual(run.returncode, 1)
                expected = [*PRODUCT_WORKFLOWS[1:], *WORKFLOWS[workflow][1]]
                self.assertEqual([call for call in calls if call[:2] == ['workflow', 'run']],
                                 self.expected_dispatches(workflow, expected, installed=True))

    def test_installed_lane_post_dispatch_head_move_stays_red(self):
        workflow = 'aggregate-ci-lane-history.yml'
        run, calls = self.run_step(workflow, source_root=ROOT, MOVE_AT='3')
        self.assertEqual(run.returncode, 1)
        expected = [*PRODUCT_WORKFLOWS, *WORKFLOWS[workflow][1]]
        self.assertEqual([call for call in calls if call[:2] == ['workflow', 'run']],
                         self.expected_dispatches(workflow, expected, installed=True))

    def test_lane_history_lookup_failure_and_head_movement_stay_red(self):
        for options in ({'FAIL_LOOKUP': '1'}, {'MOVE_AT': '1'}, {'MOVE_AT': '2'}):
            with self.subTest(options=options):
                run, calls = self.run_step('aggregate-ci-lane-history.yml', **options)
                self.assertEqual(run.returncode, 1)
                self.assertEqual([call[2] for call in calls if call[:2] == ['workflow', 'run']],
                                 WORKFLOWS['aggregate-ci-lane-history.yml'][1])

    def test_publication_conditions_preserve_refusal_guards(self):
        for root in (ROOT, self.root):
            for workflow in WORKFLOWS:
                condition = dispatch_step(root / '.github/workflows' / workflow)['if']
                self.assertIn("steps.create-pr.outputs.pull-request-number != '0'", condition)
            self.assertIn("steps.freshness.outputs.publish == 'true'",
                          dispatch_step(root / '.github/workflows/post-merge-status.yml')['if'])


if __name__ == '__main__':
    unittest.main()
