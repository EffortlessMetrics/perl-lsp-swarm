"""Exercise the staged root cutover and the live auxiliary workflow event contract.

This is source rehearsal. Neither patch application nor adapter metadata admits
product execution or satisfies a native required context.
"""
from contextlib import contextmanager
import copy
import json
import os
from pathlib import Path
import shlex
import subprocess
import tempfile
import tomllib
import unittest

import yaml

from scripts.ci import validate_gate_enforcement_contract as catalog
from scripts.ci import test_request_qualification as adapter_fixture

ROOT = Path(__file__).resolve().parents[2]
PATCH = ROOT / '.ci/staged/17903-root-triggers.patch'
# The historical manual-dispatch proposal predates the current native group routes.
REHEARSAL_BASE = 'c0f1524410e458fc11ecfcec447d89f3155cb3bd'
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


def git(root, *args):
    env = {key: value for key, value in os.environ.items() if not key.startswith('GIT_')}
    command = ['git', '-C', str(root), *args]
    result = subprocess.run(command, env=env, check=False, capture_output=True, text=True)
    if result.returncode != 0:
        rendered = ' '.join(command)
        raise AssertionError(
            f"command failed ({result.returncode}): {rendered}\n"
            f"stdout:\n{result.stdout}\n"
            f"stderr:\n{result.stderr}"
        )
    return result.stdout


@contextmanager
def staged_tree(*, project=True):
    """Rehearse #17903 on its immutable pre-cutover input, without checking it out in ROOT."""
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        git(root, 'init', '-q', '--template=')
        objects = git(ROOT, 'rev-parse', '--path-format=absolute', '--git-path', 'objects').strip()
        (root / '.git/objects/info/alternates').write_text(objects + '\n', encoding='utf-8')
        git(root, 'checkout', REHEARSAL_BASE, '--', '.github/workflows', POLICY,
            *[path for path in DISPATCH_PATHS if not path.startswith('.github/workflows/')])
        git(root, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
            'commit', '-qm', f'historical source rehearsal at {REHEARSAL_BASE}')
        if project:
            git(root, 'apply', '--unidiff-zero', '--check', str(PATCH))
            git(root, 'apply', '--unidiff-zero', str(PATCH))
        yield root


class NativeRootWorkflowTests(unittest.TestCase):
    def test_live_product_roots_keep_their_native_group_entry(self):
        for path in ROOTS:
            with self.subTest(path=path):
                events = yaml.load((ROOT / path).read_bytes(), Loader=yaml.BaseLoader)['on']
                expected = {'pull_request', 'workflow_dispatch', 'merge_group', 'push'}
                self.assertEqual(events['push'], {'branches': ['main', 'master']})
                self.assertEqual(events['pull_request'], {'branches':['main'], 'types':['labeled']})
                if path.endswith('/ripr.yml'):
                    expected.add('schedule')
                self.assertEqual(set(events), expected)
                self.assertEqual(events['merge_group']['types'], ['checks_requested'])
                self.assertIn('main', events['merge_group'].get('branches', ['main']))


class SublimeDapWorkflowTests(unittest.TestCase):
    path = ".github/workflows/sublime-dap-real-host.yml"

    @classmethod
    def setUpClass(cls):
        source = (ROOT / cls.path).read_text(encoding="utf-8")
        cls.workflow = yaml.load(source, Loader=yaml.BaseLoader)

    def test_pr_lifecycle_has_no_entry_to_the_host_job(self):
        # Excluding both PR event families at the workflow boundary covers
        # draft/ready open, reopen, synchronize, ready transitions and labels.
        self.assertEqual(set(self.workflow["on"]), {"merge_group", "push", "workflow_dispatch"})

    def test_native_group_and_scoped_main_push_keep_the_host_job(self):
        events = self.workflow["on"]
        self.assertEqual(events["merge_group"], {"types": ["checks_requested"]})
        self.assertEqual(set(events["push"]), {"branches", "paths"})
        self.assertEqual(events["push"]["branches"], ["main"])
        self.assertCountEqual(events["push"]["paths"], [
            "clients/sublime/**", "scripts/sublime/**", "crates/perl-dap/**",
            "crates/perl-lsp-rs-core/**", "Cargo.toml", "Cargo.lock", self.path,
        ])
        job = self.workflow["jobs"]["exact-source-runtime-and-host"]
        self.assertNotIn("if", job)
        self.assertEqual(job["env"]["PERLLSP_SOURCE_SHA"], "${{ github.sha }}")
        self.assertEqual(job["runs-on"], "ubuntu-latest")

    def test_integrated_subject_runs_the_journey_and_publishes_its_receipts(self):
        steps = self.workflow["jobs"]["exact-source-runtime-and-host"]["steps"]
        named = {step["name"]: step for step in steps if "name" in step}
        journey = named["Run the real Sublime Debugger adapter journey"]
        self.assertEqual(journey["run"], "python scripts/sublime/run_unit_tests.py LSP-perllsp")
        validate = named["Validate the bound host and runtime receipts"]
        self.assertEqual(shlex.split(validate["run"].replace("\\\n", " ")), [
            "python", "clients/sublime/validate_sublime_dap_receipt.py",
            "$PERLLSP_SUBLIME_DAP_RUNTIME_RECEIPT", "$PERLLSP_SUBLIME_DAP_HOST_RECEIPT",
        ])
        upload = named["Publish the exact-source DAP receipts"]
        self.assertTrue(upload["uses"].startswith("actions/upload-artifact@"))
        self.assertEqual(upload["with"]["path"], "target/sublime-dap/*.json")
        self.assertEqual(upload["with"]["if-no-files-found"], "error")
        for step in (journey, validate, upload):
            self.assertNotIn("if", step)
            self.assertNotIn("continue-on-error", step)
        self.assertLess(steps.index(journey), steps.index(validate))
        self.assertLess(steps.index(validate), steps.index(upload))


class StagedTriggerCutoverTests(unittest.TestCase):
    def assert_closed(self, root):
        for path in ROOTS:
            self.assertFalse(catalog.read_workflow(root, path).events & ORDINARY, path)

    def test_real_patch_closes_ordinary_roots_using_native_catalog(self):
        with staged_tree(project=False) as original, staged_tree() as root:
            for path in ROOTS:
                before = catalog.read_workflow(original, path)
                after = catalog.read_workflow(root, path)
                self.assertTrue(before.events & ORDINARY, path)
                self.assertFalse(after.events & ORDINARY, path)
                self.assertIn('workflow_dispatch', after.events)
                # No product command, result job, formatter, conflict marker or
                # artifact obligation disappears under a trigger cleanup.
                self.assertEqual(before.jobs, after.jobs, path)
                self.assertEqual((original / path).read_text(encoding='utf-8').split('jobs:\n', 1)[1],
                                 (root / path).read_text(encoding='utf-8').split('jobs:\n', 1)[1])
            self.assertEqual(catalog.read_workflow(root, ROOTS[0]).events,
                             frozenset({'workflow_dispatch'}))
            self.assertEqual(catalog.read_workflow(root, ROOTS[2]).events,
                             frozenset({'workflow_dispatch'}))

    def test_root_policy_rollback_restores_exact_original_bytes(self):
        with staged_tree() as root:
            git(root, 'apply', '--unidiff-zero', '--reverse', '--check', str(PATCH))
            git(root, 'apply', '--unidiff-zero', '--reverse', str(PATCH))
            for path in (*ROOTS, POLICY, *DISPATCH_PATHS):
                self.assertEqual(git(root, 'hash-object', path).strip(),
                                 git(root, 'rev-parse', f'HEAD:{path}').strip(), path)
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
        with staged_tree(project=False) as original:
            before = tomllib.loads((original / POLICY).read_text(encoding='utf-8'))
        with staged_tree() as root:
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

    def test_projected_native_contract_remains_structurally_valid(self):
        with staged_tree() as root:
            git(root, 'add', '.')
            git(root, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
                'commit', '-qm', 'projected source only')
            result = catalog.validate(root, root / POLICY)
            self.assertEqual(result['status'], 'SUCCESS', result['findings'])
            self.assertEqual(result['live_enforcement_status'], 'NOT_PROVEN')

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
