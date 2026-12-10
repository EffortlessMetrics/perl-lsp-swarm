"""Exercise the VS Code native producer/receiver entry points with small binaries."""
import hashlib
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import yaml

from scripts.ci import vscode_native_rust_pair as pair


ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / '.github/workflows/vscode-current-source-linux-smoke.yml'
JOBS = yaml.safe_load(WORKFLOW.read_bytes())['jobs']


def step(job, name):
    return next(s for s in JOBS[job]['steps'] if s['name'] == name)


class NativeRustPairTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.dist = self.root / 'perl-lsp-current-source-target/release'
        self.dist.mkdir(parents=True)
        self.head = 'a' * 40
        self.subject = f'{"b" * 40}:{self.head}:42:2'
        self.output = self.root / 'out'
        self.env = dict(os.environ, GITHUB_OUTPUT=str(self.output), EXPECTED_SUBJECT=self.subject,
                        PRODUCER_SUBJECT=self.subject, PRODUCER_RESULT='success',
                        PROCESS_RESULT='success', PRODUCER_ROUTE='shared', ARTIFACT_ID='31',
                        GITHUB_EVENT_NAME='merge_group', RUNNER_TEMP=str(self.root),
                        CARGO_TARGET_DIR=str(self.root / 'received'), NATIVE_ROUTE='shared')
        for name in pair.BINARIES:
            binary = self.dist / name
            binary.write_bytes(name.encode())
            binary.chmod(0o755)
        tools = self.root / 'tools'
        tools.mkdir()
        for name in ('cargo', 'rustc'):
            tool = tools / name
            tool.write_text('#!/bin/sh\necho fixture-tool-1.100.0\n')
            tool.chmod(0o755)
        self.env.update(PATH=str(tools)+os.pathsep+self.env['PATH'], ImageOS='ubuntu24',
                        ImageVersion='fixture.1', RUNNER_ARCH='X64')
        self.shell('native-rust', 'Hash both release binaries')
        self.env.update((k.upper(), v) for k, v in
                        (line.split('=', 1) for line in self.output.read_text().splitlines()))
        self.received = self.root / 'vscode-native-release-pair'
        self.dist.rename(self.received)
        for binary in self.received.iterdir():
            binary.chmod(0o644)

    def shell(self, job, name, *, success=True, **extra):
        result = subprocess.run(['bash', '-ec', step(job, name)['run']], cwd=ROOT,
                                env=self.env | extra, capture_output=True, text=True)
        self.assertEqual(result.returncode == 0, success, (name, result.stderr))

    def test_exact_group_installs_both_verified_executables(self):
        self.shell('current-source-linux-smoke', 'Build current Rust server')
        for name, key in pair.BINARIES.items():
            installed = self.root / 'received/release' / name
            self.assertTrue(os.access(installed, os.X_OK))
            self.assertEqual(hashlib.sha256(installed.read_bytes()).hexdigest(), self.env[key.upper()])

    def test_stale_attempt_in_archive_refuses_even_identical_binaries(self):
        (self.received / pair.SUBJECT_FILE).write_text(self.subject[:-1] + '1\n')
        self.shell('current-source-linux-smoke', 'Build current Rust server', success=False)
        self.assertFalse((self.root / 'received/release').exists())

    def test_reject_partial_foreign_extra_link_or_empty_inputs_before_install(self):
        for mutation in ('missing', 'changed', 'extra', 'link', 'empty', 'directory'):
            with self.subTest(mutation=mutation):
                binary = self.received / 'perl-dap'
                original = binary.read_bytes()
                if mutation == 'missing':
                    binary.unlink()
                elif mutation == 'changed':
                    binary.write_bytes(b'foreign')
                elif mutation == 'extra':
                    (self.received / 'extra').touch()
                elif mutation == 'link':
                    binary.unlink()
                    binary.symlink_to(self.received / 'perllsp')
                elif mutation == 'empty':
                    binary.write_bytes(b'')
                else:
                    binary.unlink()
                    binary.mkdir()
                self.shell('current-source-linux-smoke', 'Build current Rust server', success=False)
                self.assertFalse((self.root / 'received/release').exists())
                if binary.is_dir():
                    binary.rmdir()
                else:
                    binary.unlink(missing_ok=True)
                binary.write_bytes(original)
                (self.received / 'extra').unlink(missing_ok=True)

    def test_missing_or_wrong_receipts_and_red_sibling_verdict(self):
        with patch.object(pair, 'route', return_value='shared'), patch.dict(os.environ, self.env):
            pair.check_handoff()
            for key, value in (
                ('PRODUCER_SUBJECT', ''), ('PRODUCER_SUBJECT', self.subject[:-1] + '1'),
                ('PRODUCER_SUBJECT', self.subject.replace(self.head, 'c'*40)),
                ('PRODUCER_RESULT', 'failure'), ('PRODUCER_RESULT', 'cancelled'),
                ('ImageVersion', 'foreign'), ('CONTEXT_SHA256', ''),
                ('PROCESS_RESULT', ''), ('PROCESS_RESULT', 'skipped'), ('PROCESS_RESULT', 'failure'),
                ('ARTIFACT_ID', ''), ('ARTIFACT_ID', '31,32'), ('PRODUCER_ROUTE', 'per-cell'),
                ('PERLLSP_SHA256', ''), ('DAP_SHA256', 'invalid'),
            ):
                with self.subTest(key=key, value=value), patch.dict(os.environ, {key: value}):
                    with self.assertRaises(ValueError):
                        pair.check_handoff()

    def test_source_projection_defaults_to_the_original_rows_on_drift(self):
        # Simulate the Git records, including modes, filenames and NUL boundaries.
        fixture = b'100644 blob ' + b'f'*40 + b'\tcrates/perllsp/build.rs\0'
        digest = hashlib.sha256(fixture).hexdigest()
        with patch.object(subprocess, 'check_output', return_value=fixture):
            self.assertEqual(pair.projection(), digest + '\n')
        for edit, expected in ((b'', 'shared'), (b'scripts/ci/pages_publish_intent.sh', 'shared'),
                               (b'.ci/ci-cache/cache-inventory.v1.json', 'shared'),
                               (b'.github/workflows/vscode-current-source-linux-smoke.yml', 'per-cell'),
                               (b'vscode-extension/scripts/run-local-vsix-smoke.js', 'per-cell'),
                               (b'scripts/ci/vscode_native_rust_pair.py', 'per-cell'),
                               (b'.ci/unreviewed', 'per-cell'),
                               (b'Cargo.lock', 'per-cell'), (b'.cargo/config.toml', 'per-cell'),
                               (b'crates/perllsp/new.rs', 'per-cell')):
            extra = b'100644 blob ' + b'a'*40 + b'\t' + edit + b'\0' if edit else b''
            with self.subTest(edit=edit), patch.object(subprocess, 'check_output', return_value=fixture+extra):
                self.assertEqual(pair.projection() == digest + '\n', expected == 'shared')

    def test_warm_candidate_cannot_reseal_a_changed_runtime(self):
        def git(*args):
            return subprocess.check_output(['git', *args], cwd=self.root, text=True).strip()

        git('init', '-q')
        git('config', 'user.name', 'workflow fixture')
        git('config', 'user.email', 'ci@example.invalid')
        for name in (pair.HELPER, pair.WORKFLOW, pair.PROJECTION_FILE, 'runtime.rs'):
            file = self.root / name
            file.parent.mkdir(exist_ok=True, parents=True)
            file.write_text('fixture\n')
            git('add', name)
        git('commit', '-qm', 'initial projection')
        import contextlib
        with contextlib.chdir(self.root):
            Path(pair.PROJECTION_FILE).write_text(pair.projection())
            git('add', pair.PROJECTION_FILE)
            git('commit', '-qm', 'protected installed projection')
            git('update-ref', 'refs/remotes/origin/main', git('rev-parse', 'HEAD'))
            self.assertEqual(pair.route(), 'shared')
            Path('runtime.rs').write_text('changed runtime\n')
            git('add', 'runtime.rs')
            git('commit', '-qm', 'candidate runtime')
            self.assertEqual(pair.route(), 'per-cell')
            Path(pair.PROJECTION_FILE).write_text(pair.projection())
            git('add', pair.PROJECTION_FILE)
            git('commit', '-qm', 'candidate-only reseal')
            self.assertEqual(pair.route(), 'per-cell')
            git('update-ref', 'refs/remotes/origin/main', git('rev-parse', 'HEAD'))
            self.assertEqual(pair.route(), 'shared')
            git('rm', '-q', pair.PROJECTION_FILE)
            git('commit', '-qm', 'partial rollback')
            git('update-ref', 'refs/remotes/origin/main', git('rev-parse', 'HEAD'))
            self.assertEqual(pair.route(), 'per-cell')

    def test_two_process_environments_keep_separate_outcomes_and_one_cargo_target(self):
        producer = JOBS['native-rust']
        self.assertEqual(producer['if'], "github.event_name == 'merge_group'")
        log = self.root / 'calls'
        cargo = self.root / 'cargo'
        cargo.write_text('#!/bin/sh\nprintf "%s:%s:%s:%s\\n" "$PERL_LSP_VSCODE_VERSION" '
                         '"$CARGO_TARGET_DIR" "$TMPDIR" "$*" >> "$LOG"\n'
                         'test "$PERL_LSP_VSCODE_VERSION" != "$FAIL_VERSION"\n')
        cargo.chmod(0o755)
        for failing in ('1.125.0', 'stable'):
            log.write_text('')
            for version in ('1.125.0', 'stable'):
                name = f'Prove public perllsp process contracts ({version})'
                action = step('native-rust', name)
                self.assertTrue(action['continue-on-error'])
                self.assertEqual(action['env']['PERL_LSP_VSCODE_VERSION'], version)
                self.shell('native-rust', name, success=version != failing, PERL_LSP_VSCODE_VERSION=version,
                           FAIL_VERSION=failing, LOG=str(log), PATH=str(self.root)+os.pathsep+self.env['PATH'],
                           CARGO_TARGET_DIR=str(self.root / 'tests'))
            floor, stable = [line.split(':') for line in log.read_text().splitlines()]
            self.assertEqual((floor[0], stable[0]), ('1.125.0', 'stable'))
            self.assertEqual(floor[1], stable[1])
            self.assertNotEqual(floor[2], stable[2])
            self.assertEqual(floor[3], 'test -p perllsp --tests --locked -- --test-threads=1')
            self.assertEqual(stable[3], floor[3])

    def test_native_version_join_uses_actual_outputs_from_both_stable_journeys(self):
        for requested, observed, installed, passed in (
            ('1.125.0', '1.125.0', '', True), ('1.125.0', '1.124.9', '', False),
            ('1.125.0', '', '', False), ('stable', '1.130.2', '1.130.2', True),
            ('stable', '1.130.2', '1.130.1', False), ('stable', '1.130.2', '', False),
            ('stable', 'stable', 'stable', False),
        ):
            with self.subTest(requested=requested, observed=observed, installed=installed):
                self.shell('current-source-linux-smoke', 'Check observed native editor versions',
                           success=passed, REQUESTED=requested, OBSERVED=observed, INSTALLED=installed)


if __name__ == '__main__':
    unittest.main()
