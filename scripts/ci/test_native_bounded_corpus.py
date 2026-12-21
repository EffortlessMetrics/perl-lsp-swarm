"""Exercise the bounded corpus workflow commands and their native receipt boundary."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock

import yaml

from scripts.ci import group_pr_portfolio as portfolio

ROOT = Path(__file__).resolve().parents[2]
SOURCE = '.github/workflows/post-merge-corpus-ratchet.yml'
LEAF = '.github/workflows/post-merge-corpus-bounded.yml'
DOC = yaml.safe_load((ROOT / LEAF).read_bytes())
JOB = DOC['jobs']['sweep']
STEPS = JOB['steps']


class NativeBoundedCorpusTests(unittest.TestCase):
    def test_event_and_authority(self):
        original = yaml.safe_load((ROOT / SOURCE).read_bytes())
        events = original[True]
        self.assertEqual(set(events), {'pull_request', 'schedule', 'workflow_dispatch'})
        self.assertEqual(events['pull_request']['branches'], ['master'])
        self.assertEqual(set(events['pull_request']['paths']), {
            '.ci/cpan-top-50-distributions.txt', '.ci/cpan-top-1000-distributions.txt',
            'xtask/src/main.rs', 'xtask/src/tasks/mod.rs', SOURCE, LEAF,
            'scripts/ci/test_native_bounded_corpus.py',
        })
        self.assertEqual(set(DOC[True]), {'workflow_call'})
        self.assertEqual(DOC['permissions'], {'contents': 'read'})
        self.assertEqual(set(DOC['jobs']), {'sweep'})
        self.assertEqual(JOB['runs-on'], 'ubuntu-24.04')
        self.assertEqual(JOB['if'], "github.event_name == 'merge_group' && github.event.action == 'checks_requested'")
        self.assertEqual(STEPS[0]['with'], {'ref': '${{ github.sha }}', 'persist-credentials': False})
        self.assertEqual(DOC[True]['workflow_call']['outputs']['subject']['value'], '${{ jobs.sweep.outputs.group_subject }}')
        self.assertEqual(JOB['outputs'], {'group_subject': '${{ steps.portfolio_receipt.outputs.subject }}'})
        sweep, upload, receipt = STEPS[-3:]
        self.assertNotIn('if', sweep)
        self.assertNotIn('if', upload)
        self.assertNotIn('continue-on-error', JOB)
        self.assertFalse(any('continue-on-error' in step for step in STEPS))
        self.assertEqual(upload['with']['if-no-files-found'], 'error')
        self.assertEqual(upload['with']['path'], '${{ runner.temp }}/bounded-sweep.json')
        producer = original['jobs']['corpus-ratchet-bounded']['steps']
        self.assertEqual(upload['uses'], producer[-1]['uses'])
        self.assertEqual(STEPS[1], producer[1])
        self.assertEqual(receipt['id'], 'portfolio_receipt')
        self.assertEqual(receipt['if'], "success() && github.event_name == 'merge_group'")
        self.assertEqual(receipt['run'], 'python3 -IB scripts/ci/self_test_group_receipt.py')

    def test_selector_rejects_unknown_filters_and_selects_only_governed_changes(self):
        name = Path(SOURCE).stem
        doc = (ROOT / SOURCE).read_bytes()
        def selected(changed, source):
            def git(command, *args):
                if command == 'diff':
                    return changed.encode() + b'\0'
                self.assertEqual(command, 'show')
                return source if args[0].startswith('G:') else doc
            with mock.patch.object(portfolio, 'git', git):
                return portfolio.selection('B', 'G', {name})
        for path in yaml.safe_load(doc)[True]['pull_request']['paths']:
            with self.subTest(path=path):
                self.assertEqual(selected(path, doc), [name])
        self.assertEqual(selected('docs/unrelated.md', doc), [])
        unsupported = doc.replace(b'.ci/cpan-top-50-distributions.txt', b'!unsupported')
        with self.assertRaises(ValueError):
            selected('docs/unrelated.md', unsupported)

    def test_actual_shell_requires_successful_install_and_exact_nonempty_sweep(self):
        cases = ('ok', 'install-failed', 'sweep-failed', 'missing', 'stale', 'empty', 'malformed', 'wrong-profile')
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            subprocess.run(['git', 'init', '-q', tmp], check=True)
            subprocess.run(['git', '-C', tmp, '-c', 'user.name=Fixture', '-c',
                            'user.email=fixture@example.invalid', 'commit', '-qm', 'group', '--allow-empty'], check=True)
            group = subprocess.check_output(['git', '-C', tmp, 'rev-parse', '--short', 'HEAD'], text=True).strip()
            # Record the real workflow argv; supply only the two Cargo entry points' I/O.
            cargo = work / 'cargo'
            cargo.write_text("""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
args = sys.argv[1:]
with Path('calls').open('a') as log:
    print(json.dumps(args), file=log)
case = os.environ['CASE']
if args[2] == 'install':
    if case == 'install-failed': sys.exit(1)
    (Path(args[-1]) / 'lib/perl5').mkdir(parents=True, exist_ok=True)
elif args[2] == 'sweep':
    if case == 'sweep-failed': sys.exit(1)
    data = dict(schema_version=1, corpus_profile='cpan', total_files=3, clean_files=2, commit=os.environ['SHORT'])
    if case == 'stale': data['commit'] = 'old'
    if case == 'empty': data.update(total_files=0, clean_files=0)
    if case == 'wrong-profile': data['corpus_profile'] = 'system'
    if case != 'missing':
        Path(args[-1]).write_text('bad json' if case == 'malformed' else json.dumps(data))
else:
    sys.exit(2)
""")
            cargo.chmod(0o755)
            for case in cases:
                with self.subTest(case=case):
                    (work/'bounded-sweep.json').unlink(missing_ok=True)
                    (work/'calls').unlink(missing_ok=True)
                    env = dict(os.environ, PATH=tmp+os.pathsep+os.environ['PATH'], CASE=case,
                               GITHUB_WORKSPACE=tmp, RUNNER_TEMP=tmp, SHORT=group)
                    result = subprocess.run(['bash', '-c', STEPS[-3]['run']], cwd=work, env=env, capture_output=True)
                    self.assertEqual(result.returncode == 0, case == 'ok', result.stderr)
                    calls = [json.loads(line) for line in (work/'calls').read_text().splitlines()]
                    expected = [['xtask', 'cpan-corpus', 'install', '--dist-list',
                                 '.ci/cpan-top-50-distributions.txt', '--install-dir', 'target/cpan-corpus-bounded']]
                    if case != 'install-failed':
                        expected.append(['xtask', 'cpan-corpus', 'sweep', '--install-dir',
                                         'target/cpan-corpus-bounded', '--output', f'{tmp}/bounded-sweep.json'])
                    self.assertEqual(calls, expected)
