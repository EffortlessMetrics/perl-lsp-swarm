"""Exercise the unapplied trigger diff using the native workflow catalog.

This is source rehearsal. Neither patch application nor adapter metadata admits
product execution or satisfies a native required context.
"""
from contextlib import contextmanager
import copy
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import tomllib
import unittest

import yaml

from scripts.ci import validate_gate_enforcement_contract as catalog
from scripts.ci import test_request_qualification as adapter_fixture

ROOT = Path(__file__).resolve().parents[2]
HISTORICAL_COMMIT = 'da02a99ba8eb3c5eedebadc9ab14bf49e6be0070'
HISTORICAL_PATCH = '.ci/staged/17903-root-triggers.patch'
HISTORICAL_SHA256 = 'c22fd7139702b36522094869d560077850d236f916c550ee136f102d15acbe55'

PATCH = ROOT / '.ci/staged/17903-root-triggers.patch'
COMBINED_COMPAT_PATCH = ROOT / '.ci/staged/17903-root-triggers-combined.patch'
ROOTS = ('.github/workflows/ci.yml', '.github/workflows/ripr.yml',
         '.github/workflows/em-ci-routed-rust.yml')
POLICY = '.ci/policies/required-checks.toml'
DISPATCH_PATHS = ('.github/workflows/aggregate-ci-lane-history.yml',
                  '.github/workflows/post-merge-status.yml',
                  'scripts/ci/test_merge_group_title_workflow.js',
                  'xtask/tests/lane_history_ci_dispatch_contract.rs',
                  'xtask/tests/merge_group_title_producer.rs',
                  'xtask/tests/post_merge_status_regen_tests.rs')
ORDINARY = {'pull_request', 'pull_request_target', 'merge_group', 'push'}


def git_result(root, *args, binary=False):
    env = {key: value for key, value in os.environ.items() if not key.startswith('GIT_')}
    env.update(GIT_ALLOW_PROTOCOL='', GIT_NO_LAZY_FETCH='1', GIT_NO_REPLACE_OBJECTS='1')
    return subprocess.run(['git', '-C', str(root), *args], env=env,
                          check=False, capture_output=True, text=not binary)


def git(root, *args, binary=False):
    result = git_result(root, *args, binary=binary)
    if result.returncode:
        raise AssertionError(f'git {args} failed ({result.returncode}): {result.stderr}')
    return result.stdout


def selected_patch(root):
    return root / HISTORICAL_PATCH


def historical_provider():
    explicit = os.environ.get('PERL_LSP_17903_HISTORY')
    provider = Path(explicit) if explicit else ROOT
    if explicit and git(provider, 'rev-parse', 'HEAD').strip() != HISTORICAL_COMMIT:
        raise AssertionError('historical checkout HEAD must be the reviewed #17903 commit')
    found = git_result(provider, 'rev-parse', '--verify', HISTORICAL_COMMIT + '^{commit}')
    if found.returncode or found.stdout.strip() != HISTORICAL_COMMIT:
        raise AssertionError(f'missing {HISTORICAL_COMMIT}; supply a pinned PERL_LSP_17903_HISTORY checkout')
    return provider


def commit(root, message):
    git(root, 'add', '.')
    git(root, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
        'commit', '-qm', message)


@contextmanager
def historical_tree():
    """Read only Git blobs from the pin; never import code from the donor worktree."""
    provider = historical_provider()
    workflows = git(provider, 'ls-tree', '-r', '--name-only', HISTORICAL_COMMIT, '--', '.github/workflows').splitlines()
    files = {p for p in workflows if p.endswith(('.yml', '.yaml'))}
    files.update((POLICY, HISTORICAL_PATCH, *DISPATCH_PATHS))
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        for name in sorted(files):
            target = root / name
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(git(provider, 'cat-file', 'blob', f'{HISTORICAL_COMMIT}:{name}', binary=True))
        if hashlib.sha256(selected_patch(root).read_bytes()).hexdigest() != HISTORICAL_SHA256:
            raise AssertionError('historical cutover patch differs from its reviewed bytes')
        git(root, 'init', '-q', '--template=')
        commit(root, 'pinned historical workflow catalog and cutover input')
        yield root


def applicable_patch(root, *patches):
    """A mismatch admits the next known input; missing or unreadable evidence is fatal."""
    for patch in patches:
        result = git_result(root, 'apply', '--index', '--unidiff-zero', '--check', str(patch))
        if result.returncode == 0:
            return patch
        if result.returncode != 1:
            raise AssertionError(f'cannot inspect patch {patch.name}: {result.stderr}')
    raise ValueError('no exact historical patch applies')


@contextmanager
def staged_tree():
    with historical_tree() as root:
        patch = selected_patch(root)
        # --index also rejects a worktree that differs from the pinned input.
        applicable_patch(root, patch)
        git(root, 'apply', '--index', '--unidiff-zero', str(patch))
        yield root


class StagedTriggerCutoverTests(unittest.TestCase):
    def assert_closed(self, root):
        for path in ROOTS:
            self.assertFalse(catalog.read_workflow(root, path).events & ORDINARY, path)

    def test_real_patch_closes_ordinary_roots_using_native_catalog(self):
        with historical_tree() as pinned, staged_tree() as root:
            for path in ROOTS:
                before = catalog.read_workflow(pinned, path)
                after = catalog.read_workflow(root, path)
                self.assertTrue(before.events & ORDINARY, path)
                self.assertFalse(after.events & ORDINARY, path)
                self.assertIn('workflow_dispatch', after.events)
                # No product command, result job, formatter, conflict marker or
                # artifact obligation disappears under a trigger cleanup.
                self.assertEqual(before.jobs, after.jobs, path)
                self.assertEqual(git(root, 'show', 'HEAD:' + path).split('jobs:\n', 1)[1],
                                 (root / path).read_text(encoding='utf-8').split('jobs:\n', 1)[1])
            self.assertEqual(catalog.read_workflow(root, ROOTS[0]).events,
                             frozenset({'workflow_dispatch'}))
            self.assertEqual(catalog.read_workflow(root, ROOTS[2]).events,
                             frozenset({'workflow_dispatch'}))

    def test_root_policy_rollback_restores_exact_original_bytes(self):
        with staged_tree() as root:
            git(root, 'apply', '--index', '--unidiff-zero', '--reverse', '--check', str(selected_patch(root)))
            git(root, 'apply', '--index', '--unidiff-zero', '--reverse', str(selected_patch(root)))
            for path in (*ROOTS, POLICY, *DISPATCH_PATHS):
                self.assertEqual((root / path).read_bytes(), git(root, 'show', 'HEAD:' + path, binary=True), path)
            self.assertEqual(git(root, 'diff', '--exit-code'), '')

    def test_reintroduced_ready_or_synchronize_outside_ci_is_detected(self):
        for path in ROOTS[1:]:
            with self.subTest(path=path), staged_tree() as root:
                target = root / path
                target.write_text(target.read_text(encoding='utf-8').replace('on:\n',
                    'on:\n  pull_request:\n    types: [ready_for_review, synchronize]\n', 1),
                    encoding='utf-8')
                with self.assertRaises(AssertionError):
                    self.assert_closed(root)

    def test_cache_schedule_and_result_metadata_are_retained_not_exempted(self):
        with staged_tree() as root:
            workflow = catalog.read_workflow(root, ROOTS[1])
            self.assertEqual(workflow.events, frozenset({'workflow_dispatch', 'schedule'}))
            self.assertIn('seed-cache', workflow.jobs)
            self.assertIn("github.event_name != 'schedule'", workflow.jobs['route-ripr'].condition)
            self.assertIn("github.event_name == 'schedule'", workflow.jobs['seed-cache'].condition)
            # Native diagnostic intentionally still refuses this mixed cache/
            # qualification root. Preserve that honest NOT_PROVEN boundary.
            findings = catalog.qualification_source_findings({ROOTS[1]: workflow}, [ROOTS[1]])
            self.assertIn('qualification_automatic_entry', {finding.code for finding in findings})

    def test_policy_changes_only_event_projection_keeps_mandatory_producers(self):
        with staged_tree() as root:
            before = tomllib.loads(git(root, 'show', 'HEAD:' + POLICY))
            after = tomllib.loads((root / POLICY).read_text(encoding='utf-8'))
        self.assertEqual(before.keys(), after.keys())
        for key in before:
            if key not in {'check', 'checks'}:
                self.assertEqual(before[key], after[key])

        def canonical(rows):
            return sorted(json.dumps(row, sort_keys=True) for row in rows)

        retired = '.github/workflows/merge-group-title-check.yml'
        expected_by_key = {}
        for key in ('check', 'checks'):
            expected = []
            retired_rows = []
            for row in before[key]:
                if row['workflow'] == retired:
                    retired_rows.append(row)
                    continue
                if key == 'checks' and row['workflow'] in ROOTS:
                    events = [event for event in row['events'] if event not in ORDINARY]
                    row = {**row, 'events': events or ['workflow_dispatch']}
                expected.append(row)
            self.assertEqual(1, len(retired_rows), retired_rows)
            expected_by_key[key] = canonical(expected)
            self.assertEqual(expected_by_key[key], canonical(after[key]))

        corrupted = copy.deepcopy(after)
        victim = next(row for row in corrupted['checks'] if row.get('job') == 'check-all-targets')
        victim['job'] = 'wrong-job'
        victim['required'] = False
        with self.assertRaises(AssertionError):
            self.assertEqual(expected_by_key['checks'], canonical(corrupted['checks']))

    def test_modern_catalog_rejects_only_retired_publishers_in_the_historical_projection(self):
        with staged_tree() as root:
            git(root, 'add', '.')
            git(root, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
                'commit', '-qm', 'projected source only')
            result = catalog.validate(root, root / POLICY)
            # The four historical static jobs cannot issue the current,
            # conditional opening contexts. All other catalog checks still apply.
            self.assertEqual(result['status'], 'BLOCKED')
            self.assertCountEqual(
                [(finding['code'], finding['subject']) for finding in result['findings']],
                [('invalid_bootstrap_publisher', name) for name in (
                    'Perl LSP Rust Small Result', 'ripr+ New Gap Gate',
                    'Compile All Targets (bit-rot guard)', 'Conflict marker check')])
            self.assertEqual(result['live_enforcement_status'], 'NOT_PROVEN')

    def test_archived_and_current_staged_artifacts_are_distinct(self):
        # These two tracked artifacts describe older transitions. Their presence
        # cannot prove the split CI caller or either native leaf on HEAD.
        self.assertEqual(hashlib.sha256(PATCH.read_bytes()).hexdigest(),
                         '13d5e17a7011cdfef57791c389fbe8a57bbce0c0c7d454c38dd2b12c6dd0cc34')
        self.assertEqual(hashlib.sha256(COMBINED_COMPAT_PATCH.read_bytes()).hexdigest(),
                         '452ace78fa19edcda53896e9672f0a2aa12ebf3f5c91d1c9207bd6838b5bfb39')
        with historical_tree() as historical:
            primary = selected_patch(historical)
            self.assertEqual(applicable_patch(historical, primary, PATCH), primary)
            self.assertEqual(applicable_patch(historical, PATCH, primary), primary)
            with self.assertRaisesRegex(ValueError, 'no exact historical patch'):
                applicable_patch(historical, PATCH, COMBINED_COMPAT_PATCH)
            with self.assertRaisesRegex(AssertionError, 'cannot inspect'):
                applicable_patch(historical, historical / 'missing.patch', primary)
            target = historical / '.github/workflows/post-merge-status.yml'
            raw = target.read_bytes()
            expected = b'for workflow in ci.yml em-ci-routed-rust.yml ripr.yml pr-title-check.yml gate-enforcement-contract.yml; do'
            self.assertEqual(raw.count(expected), 1)
            target.write_bytes(raw.replace(expected, expected.replace(b'pr-title-check', b'pr-title-checx')))
            commit(historical, 'one-byte historical preimage fault')
            with self.assertRaisesRegex(ValueError, 'no exact historical patch'):
                applicable_patch(historical, primary)
        # The probe reads the installed candidate's tracked index without
        # changing it. New or modified unrelated files cannot earn a match.
        with self.assertRaisesRegex(ValueError, 'no exact historical patch'):
            applicable_patch(ROOT, PATCH, COMBINED_COMPAT_PATCH)

    def test_installed_pr_phase_defers_product_work_and_group_retains_required_producers(self):
        def workflow(file):
            return yaml.safe_load((ROOT / '.github/workflows' / file).read_bytes())

        pr = workflow('ci.yml')
        group = workflow('ci-group.yml')
        ripr = workflow('ripr.yml')
        rust = workflow('em-ci-routed-rust.yml')
        self.assertEqual(set(pr[True]), {'pull_request', 'workflow_dispatch'})
        self.assertEqual(group[True], {'merge_group': {'types': ['checks_requested']}})
        self.assertEqual(set(rust[True]), {'pull_request', 'workflow_call', 'workflow_dispatch'})
        self.assertEqual(set(ripr[True]), {'pull_request', 'workflow_call', 'schedule', 'workflow_dispatch'})
        for source in (pr, rust, ripr):
            self.assertEqual(source[True]['pull_request'], {'branches': ['main'], 'types': ['opened']})
        installed = catalog.validate(ROOT, ROOT / POLICY)
        self.assertEqual(installed['status'], 'SUCCESS', installed['findings'])
        self.assertEqual(installed['live_enforcement_status'], 'NOT_PROVEN')
        self.assertIn('seed-cache', ripr['jobs'])

        guard = pr['jobs']['draft-pr-check']
        steps = {step.get('id'): step for step in guard['steps']}
        phase = steps['pr-phase']
        self.assertEqual(phase['if'], "github.event_name == 'pull_request'")
        self.assertEqual(steps['guard']['if'], "github.event_name != 'pull_request'")
        self.assertIn('steps.pr-phase.outputs.run_ci', guard['outputs']['run_ci'])
        self.assertIn("github.event.pull_request.draft == false", guard['if'])
        self.assertIn("github.event.action == 'opened'", guard['if'])
        self.assertIn("github.event.pull_request.head.ref == format(", guard['if'])
        self.assertEqual(guard['outputs']['bootstrap'], '${{ steps.pr-phase.outputs.bootstrap }}')
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp) / 'output'
            result = subprocess.run(['bash', '-eu', '-o', 'pipefail', '-c', phase['run']],
                                    env={**os.environ, 'GITHUB_OUTPUT': str(output)}, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(output.read_text().splitlines(), ['bootstrap=true', 'run_ci=false'])

        expected = {
            'Compile All Targets (bit-rot guard)': ('ci-group.yml', 'integration-required'),
            'Conflict marker check': ('ci-group.yml', 'conflict-markers'),
            'validate-title': ('ci-group.yml', 'validate-title'),
            'Perl LSP Rust Small Result': ('ci-group.yml', 'rust-small-result'),
            'ripr+ New Gap Gate': ('ci-group.yml', 'ripr-group-result'),
        }
        rows = tomllib.loads((ROOT / POLICY).read_text())['checks']
        def verify_required(rows):
            active = [r for r in rows if r['required'] and 'merge_group' in r['events']]
            self.assertCountEqual(
                [(r['name'], r['workflow'], r['job'], r['workflow_result']) for r in active],
                [(name, '.github/workflows/' + wf, job, 'propagate') for name, (wf, job) in expected.items()])
            for name, (wf, job) in expected.items():
                producer = workflow(wf)['jobs'][job]
                self.assertEqual(producer['name'], name)
                self.assertFalse(producer.get('continue-on-error', False))

        verify_required(rows)
        with self.assertRaises(AssertionError):
            verify_required([r for r in rows if r.get('job') != 'integration-required'])
        with self.assertRaises(AssertionError):
            verify_required([dict(r, job='ripr') if r.get('job') == 'ripr-group-result' else r for r in rows])
        jobs = group['jobs']
        self.assertEqual(set(jobs['ci-result']['needs']), {'integration-required', 'ripr-group-result'})
        self.assertEqual(set(jobs['ripr-group-result']['needs']), {'ripr-proof', 'ripr-recovery'})
        for key in ('ripr-proof', 'ripr-recovery'):
            self.assertEqual(jobs[key]['uses'], './.github/workflows/ripr.yml')
            self.assertNotIn('secrets', jobs[key])
        self.assertEqual(jobs['rust-small-proof']['uses'], './.github/workflows/em-ci-routed-rust.yml')
        self.assertEqual(jobs['rust-small-result']['needs'], 'rust-small-proof')
        self.assertIn('rust-small-result', jobs['merge-gate']['needs'])
        self.assertIn('validate-title', jobs['merge-gate']['needs'])
        terminal = jobs['integration-required']
        self.assertIn('merge-gate', terminal['needs'])
        check = next(step for step in terminal['steps'] if 'INTEGRATION_RESULT' in step.get('env', {}))
        self.assertEqual(check['env']['INTEGRATION_RESULT'], '${{ needs.merge-gate.result }}')
        self.assertEqual(check['env']['INTEGRATION_SUBJECT'], '${{ needs.merge-gate.outputs.subject }}')
        subject = '1' * 40 + ':' + '2' * 40 + ':17:1'
        env = {**os.environ, 'COMPILE_RESULT': 'success', 'INTEGRATION_RESULT': 'success',
               'COMPILE_SUBJECT': subject, 'INTEGRATION_SUBJECT': subject, 'SEMVER_SUBJECT': subject,
               'SUBJECT': subject}
        for changes, succeeds in [({}, True), ({'COMPILE_RESULT': 'failure'}, False),
                                  ({'INTEGRATION_RESULT': 'cancelled'}, False),
                                  ({'INTEGRATION_RESULT': ''}, False),
                                  ({'INTEGRATION_SUBJECT': subject[:-1] + '2'}, False)]:
            result = subprocess.run(['bash', '-eu', '-o', 'pipefail', '-c', check['run']],
                                    env=env | changes, capture_output=True)
            self.assertEqual(result.returncode == 0, succeeds, (changes, result.stderr))

    def test_actual_adapter_refuses_product_admission_before_dispatch(self):
        api = adapter_fixture.GitHub()
        adapter = adapter_fixture.adapter.Adapter(api, adapter_fixture.SUBJECT)
        result = adapter.request()
        self.assertEqual(result['status'], 'NOT_PROVEN')
        self.assertEqual(result['qualification_result'], 'NOT_PROVEN')
        self.assertNotEqual(result['subject']['control'], result['subject']['head'])
        self.assertEqual(result['subject']['workflow_path'],
                         '.github/workflows/qualification-rehearsal.yml')
        self.assertTrue(api.calls)
        self.assertTrue(all(method == 'GET' for method, *_ in api.calls))
        self.assertIn('#10057', result['reason'])


if __name__ == '__main__':
    unittest.main()
