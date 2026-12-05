"""One-source and fail-closed checks for #19262's complete merge-surface proof."""
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import tempfile
import unittest
from unittest import mock

import yaml

ROOT = Path(__file__).resolve().parents[2]
BASELINE = '032468df9b9912ab847e5f5243b7f4897b8465b9'
SCRIPT = ROOT / 'scripts/ci/required-merge-surface.sh'
RIPR_CHECKPOINT_SUFFIX = r'''
# Same-run RIPR+ checkpoint runtime controls.
set -o pipefail
cargo test -p xtask --bin xtask --locked -- \
  --exact \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_binds_analysis_environment_and_external_cargo_inputs \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_binds_ignored_and_untracked_inputs \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_readback_refuses_wrong_written_bytes \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_rejects_external_input_and_cached_checkpoint \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_requires_repository_root_subject \
  tasks::ripr_evidence::tests::ripr_plus_checkpoint_binds_rendered_root_and_policy_spellings \
  tasks::ripr_evidence::tests::ripr_plus_checkpoint_refuses_input_mutation_during_analysis \
  tasks::ripr_evidence::tests::ripr_plus_checkpoint_rejects_changed_source_policy_tool_run_and_failed_producer \
  tasks::ripr_evidence::tests::ripr_plus_checkpoint_uses_two_sensor_calls_and_keeps_full_check_semantics \
  --test-threads=1 --color never | tee "$RUNNER_TEMP/ripr-plus-checkpoint-runtime.log"
grep -Eq '^test result: ok\. 9 passed; 0 failed; 0 ignored; 0 measured; [0-9]+ filtered out; finished in ' \
  "$RUNNER_TEMP/ripr-plus-checkpoint-runtime.log"
for test_name in \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_binds_analysis_environment_and_external_cargo_inputs \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_binds_ignored_and_untracked_inputs \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_readback_refuses_wrong_written_bytes \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_rejects_external_input_and_cached_checkpoint \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_requires_repository_root_subject \
  tasks::ripr_evidence::tests::ripr_plus_checkpoint_binds_rendered_root_and_policy_spellings \
  tasks::ripr_evidence::tests::ripr_plus_checkpoint_refuses_input_mutation_during_analysis \
  tasks::ripr_evidence::tests::ripr_plus_checkpoint_rejects_changed_source_policy_tool_run_and_failed_producer \
  tasks::ripr_evidence::tests::ripr_plus_checkpoint_uses_two_sensor_calls_and_keeps_full_check_semantics; do
  grep -Fx "test $test_name ... ok" "$RUNNER_TEMP/ripr-plus-checkpoint-runtime.log"
done
'''.strip()


def original_steps():
    yml = subprocess.check_output([
        'git', '-C', str(ROOT), 'show', f'{BASELINE}:.github/workflows/ci.yml',
    ]).decode('utf-8')
    steps = yaml.safe_load(yml)['jobs']['check-all-targets']['steps']
    assert len(steps) == 43
    selected = [s for s in steps if s.get('name', '').endswith('(required merge surface)')]
    assert len(selected) == 38
    return selected


def producer_commands(script=SCRIPT):
    text = script.read_text(encoding='utf-8')
    starts = list(re.finditer(r'^# required merge surface command \d+: .*$', text, re.M))
    commands = []
    for index, marker in enumerate(starts):
        start = marker.end() + 1
        end = starts[index + 1].start() if index + 1 < len(starts) else len(text)
        segment = text[start:end]
        # Ignore only the producer's own comment and progress bookkeeping.
        lines = [line for line in segment.splitlines()
                 if not line.startswith('_step_index=')]
        commands.append('\n'.join(lines).strip())
    return commands


def fixture_tool(name):
    path = shutil.which(name)
    if path is None:
        raise RuntimeError(f'required merge-surface fixture needs real prerequisite: {name}')
    return path


def install_fixture_tool(name, directory):
    source = fixture_tool(name)
    destination = directory / name
    if name == 'python3':
        # Relocatable Python discovers its stdlib relative to the executable.
        # Keep the real interpreter in place while isolating command discovery.
        destination.write_text(
            '#!/usr/bin/env bash\nexec ' + shlex.quote(source) + ' "$@"\n',
            encoding='utf-8',
        )
        destination.chmod(0o755)
    else:
        shutil.copy2(source, destination)


def run_with_tools(script, tools, extra_env=None):
    output_dir = tempfile.TemporaryDirectory()
    tools_dir = Path(output_dir.name)
    env = os.environ.copy()
    for tool in ['bash', 'dirname', 'mkdir', 'rm', 'awk', 'grep', *tools]:
        if tool != 'cargo':
            install_fixture_tool(tool, tools_dir)
    if 'cargo' in tools:
        # This fixture checks the missing-tool refusal after the guard, not a
        # real build. Keep the guard's version probe separate from executions.
        fake_cargo = tools_dir / 'cargo'
        fake_cargo.write_text(
            '#!/usr/bin/env bash\n'
            'if [[ "$*" == "--version" ]]; then\n'
            '    printf "cargo 1.100.0\\n"\n'
            '    exit 0\n'
            'fi\n'
            'exit 97\n', encoding='utf-8')
        fake_cargo.chmod(0o755)
    env['PATH'] = str(tools_dir)
    env['RUNNER_TEMP'] = str(tools_dir)
    if extra_env:
        env.update(extra_env)
    return output_dir, subprocess.run([fixture_tool('bash'), str(script)], cwd=ROOT, env=env,
                                      capture_output=True, text=True, timeout=120)


class RequiredMergeSurfaceTests(unittest.TestCase):
    def test_original_commands_and_reviewed_ripr_suffix_are_exact(self):
        expected = [step['run'].strip() for step in original_steps()]
        expected[17] += '\n\n' + RIPR_CHECKPOINT_SUFFIX
        actual = producer_commands()
        self.assertEqual(actual[:len(expected)], expected)
        self.assertGreaterEqual(len(actual), 38)

    def test_appending_a_contract_command_needs_only_the_producer(self):
        keeper = tempfile.TemporaryDirectory()
        self.addCleanup(keeper.cleanup)
        altered = Path(keeper.name) / 'required-merge-surface.sh'
        current_commands = producer_commands()
        next_command = len(current_commands) + 1
        altered.write_text(
            SCRIPT.read_text(encoding='utf-8')
            + f'\n# required merge surface command {next_command}: Future contract (required merge surface)\n'
            + '_step_index=$((_step_index + 1))\n'
            + 'cargo test -p xtask --test future_contract --locked -- --nocapture\n',
            encoding='utf-8',
        )
        actual = producer_commands(altered)
        self.assertEqual(actual[:-1], current_commands)
        self.assertEqual(len(actual), len(current_commands) + 1)

    def test_ci_retains_setup_compile_and_exactly_one_shared_producer(self):
        data = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text(encoding='utf-8'))
        job = data['jobs']['check-all-targets']
        steps = job['steps']
        self.assertEqual(job['name'], "${{ (github.event_name == 'workflow_dispatch' || "
                         "needs.draft-pr-check.outputs.bootstrap == 'true') && 'Compile All Targets (bit-rot guard)' "
                         "|| 'Compile targets (bootstrap inactive)' }}")
        group = yaml.safe_load((ROOT / '.github/workflows/ci-group.yml').read_text(encoding='utf-8'))
        self.assertEqual(group['jobs']['integration-required']['name'], 'Compile All Targets (bit-rot guard)')
        self.assertIn('check-all-targets', group['jobs']['integration-required']['needs'])
        self.assertEqual(steps[2], {
            'name': 'Run the installer authority and composite-action contracts on its exact preview',
            'if': "github.event_name == 'pull_request'",
            'env': {'BASE_SHA': '${{ github.event.pull_request.base.sha }}',
                    'HEAD_SHA': '${{ github.event.pull_request.head.sha }}',
                    'PREVIEW_SHA': '${{ github.sha }}'},
            'run': 'bash scripts/ci/installer_auxiliary_contracts.sh "$BASE_SHA" "$HEAD_SHA" "$PREVIEW_SHA"',
        })
        self.assertEqual(steps[-1]['name'], 'Verify the reviewed installation opening')
        self.assertEqual(steps[-1]['if'], "github.event_name == 'pull_request'")
        self.assertIn('scripts/ci/verify_installer_opening.py', steps[-1]['run'])
        steps = steps[:2] + steps[3:-1]
        self.assertEqual(len(steps), 10)
        self.assertEqual(job['needs'], ['draft-pr-check', 'preflight-latest-check', 'conflict-markers', 'rust-formatting', 'public-api-pr'])
        self.assertEqual(job['if'], "always() && (needs.draft-pr-check.outputs.bootstrap == 'true' || "
                         "(github.event_name == 'workflow_dispatch' && !cancelled() && "
                         "needs.draft-pr-check.outputs.run_ci == 'true' && "
                         "needs.preflight-latest-check.outputs.is_latest == 'true'))")
        self.assertNotIn('continue-on-error', job)
        self.assertEqual(steps[0]['name'], 'Require cheap prerequisite proof')
        self.assertIn('actions/checkout@', steps[1]['uses'])
        self.assertEqual(steps[1]['with']['fetch-depth'], 0)
        self.assertNotIn('ref', steps[1]['with'])
        self.assertEqual(steps[2], {
            'name': 'Verify required merge-group prerequisites before Cargo',
            'if': "github.event_name == 'merge_group'",
            'env': {'DRAFT_RESULT': '${{ needs.draft-pr-check.result }}',
                    'RUN_CI': '${{ needs.draft-pr-check.outputs.run_ci }}',
                    'PREFLIGHT_RESULT': '${{ needs.preflight-latest-check.result }}',
                    'IS_LATEST': '${{ needs.preflight-latest-check.outputs.is_latest }}'},
            'shell': 'bash',
            'run': 'git cat-file blob "$GITHUB_SHA:scripts/ci/required_merge_group_suites.py" | python3 -IB - --preflight\n'
                   "python3 -B -m unittest discover -s scripts/ci -p test_required_merge_group_suites.py\n",
        })
        self.assertEqual(steps[6]['name'], 'Compile all targets (catches integration-test + bench bit-rot)')
        self.assertEqual(steps[6]['run'], 'just check-all-targets')
        self.assertEqual(steps[7]['run'], 'bash scripts/ci/required-merge-surface.sh')
        self.assertEqual(steps[7]['id'], 'required_surface')
        self.assertNotIn('continue-on-error', steps[7])
        self.assertEqual(steps[8], {
            'name': 'Run required xtask library and core runner suites on the native merge group',
            'if': "github.event_name == 'merge_group'",
            'shell': 'bash',
            'run': 'git cat-file blob "$GITHUB_SHA:scripts/ci/required_merge_group_suites.py" | python3 -IB -',
        })
        self.assertEqual(steps[9]['with']['path'], 'target/receipts/required-merge-surface.json')
        self.assertEqual(steps[9]['if'], "${{ !cancelled() && (steps.required_surface.outcome == 'success' || steps.required_surface.outcome == 'failure') }}")
        self.assertIs(steps[9]['continue-on-error'], True)
        upload_inputs = steps[9]['with']
        self.assertEqual(upload_inputs['name'],
                         'required-merge-surface-${{ github.run_id }}-${{ github.run_attempt }}-${{ github.sha }}')
        self.assertEqual(upload_inputs['if-no-files-found'], 'warn')
        self.assertEqual(sum(s.get('name', '').endswith('(required merge surface)') for s in steps), 0)

    def test_admission_route_is_separate_from_pr_fast_and_non_skippable(self):
        justfile = (ROOT / 'justfile').read_text(encoding='utf-8')
        self.assertRegex(justfile, r'(?m)^prove-required-merge-surface:$')
        self.assertRegex(justfile, r'(?m)^ci-contracts: prove-required-merge-surface$')
        self.assertIn('bash scripts/ci/required-merge-surface.sh', justfile)
        policy = (ROOT / '.ci/gate-policy.yaml').read_text(encoding='utf-8')
        self.assertNotIn('required-merge-surface.sh', policy)
        self.assertIn('target_duration_seconds: 180', policy)

    def seed_stale_pass_receipt(self):
        receipt = ROOT / 'target/receipts/required-merge-surface.json'
        receipt.parent.mkdir(parents=True, exist_ok=True)
        receipt.write_text('{"result":"pass","head":"stale"}\n', encoding='utf-8')
        return receipt

    def test_filtered_step_is_not_green(self):
        receipt = self.seed_stale_pass_receipt()
        keeper, result = run_with_tools(SCRIPT, [], {'REQUIRED_MERGE_SURFACE_ONLY': 'one'})
        self.addCleanup(keeper.cleanup)
        self.assertEqual(result.returncode, 81)
        self.assertIn('NOT_PROVEN', result.stderr)
        self.assertFalse(receipt.exists(), 'an early refusal must invalidate stale green proof')

    def test_missing_toolchain_is_not_green(self):
        receipt = self.seed_stale_pass_receipt()
        keeper, result = run_with_tools(SCRIPT, ['cargo', 'git', 'python3', 'jq'])
        self.addCleanup(keeper.cleanup)
        self.assertEqual(result.returncode, 82)
        self.assertIn('required tool just is unavailable', result.stderr)
        self.assertIn('NOT_PROVEN', result.stderr)
        self.assertFalse(receipt.exists(), 'an early refusal must invalidate stale green proof')

    def test_filtered_command_body_fails_equivalence_check(self):
        keeper = tempfile.TemporaryDirectory()
        self.addCleanup(keeper.cleanup)
        altered = Path(keeper.name) / 'required-merge-surface.sh'
        original = SCRIPT.read_text(encoding='utf-8')
        body = producer_commands()[0]
        changed = body.replace(
            '  --test-threads=1 --color never', '  --test-threads=2 --color never', 1,
        )
        self.assertNotEqual(body, changed)
        text = original.replace(body, changed, 1)
        self.assertNotEqual(text, original)
        altered.write_text(text, encoding='utf-8')
        expected = [step['run'].strip() for step in original_steps()]
        expected[17] += '\n\n' + RIPR_CHECKPOINT_SUFFIX
        self.assertNotEqual(producer_commands(altered)[:len(expected)], expected)

    def test_missing_runner_temp_is_intentional_not_proven(self):
        keeper, result = run_with_tools(SCRIPT, [], {'RUNNER_TEMP': ''})
        self.addCleanup(keeper.cleanup)
        self.assertEqual(result.returncode, 80)
        self.assertIn('RUNNER_TEMP must name an existing artifact directory', result.stderr)
        self.assertIn('NOT_PROVEN', result.stderr)

    def test_original_guard_refuses_changed_ripr_or_other_original_group(self):
        source = SCRIPT.read_text(encoding='utf-8')
        guard = source.split(
            '# Reject a filtered or edited original command even if its marker survives.', 1
        )[1].split("python3 - <<'PY'\n", 1)[1].split('\nPY\n', 1)[0]
        baseline = subprocess.check_output([
            'git', '-C', str(ROOT), 'show', f'{BASELINE}:.github/workflows/ci.yml',
        ])
        commands = producer_commands()
        original_ripr = original_steps()[17]['run'].strip()
        ripr = commands[17]
        mutations = [
            ('missing original RIPR command', ripr, RIPR_CHECKPOINT_SUFFIX),
            ('changed original RIPR command', ripr, ripr.replace(
                original_ripr, original_ripr + ' omitted_test', 1)),
            ('missing checkpoint suffix', ripr, original_ripr),
            ('unreviewed checkpoint suffix', ripr, ripr + '\n: unreviewed'),
            ('wrong checkpoint count', ripr, ripr.replace('9 passed;', '8 passed;', 1)),
            ('missing checkpoint pipefail', ripr, ripr.replace('set -o pipefail\n', '', 1)),
        ]
        mutations.extend(
            (f'changed original group {index + 1}', body, body + '\n: unreviewed')
            for index, body in enumerate(commands[:38]) if index != 17
        )
        # Execute the real admission guard with the actual historical baseline;
        # only its candidate-file read is supplied by each isolated mutant.
        with mock.patch('subprocess.check_output', return_value=baseline):
            with mock.patch('pathlib.Path.read_text', return_value=source):
                exec(guard, {})
            for name, old, new in mutations:
                with self.subTest(name=name):
                    mutated = source.replace(old, new, 1)
                    self.assertNotEqual(mutated, source)
                    with mock.patch('pathlib.Path.read_text', return_value=mutated):
                        with self.assertRaisesRegex(SystemExit, 'original command missing or edited'):
                            exec(guard, {})

    def test_untracked_and_ignored_foreign_inputs_are_not_green(self):
        for relative, ignored, expected_status, diagnostic in [
            ('proof-foreign-input-do-not-commit.md', False, 86,
             'non-ignored untracked files invalidate exact-head proof'),
            ('xtask/src/tasks/standalone_vectors/temp_oracle.rs', True, 1,
             'standalone-vector inputs differ from HEAD: xtask/src/tasks/standalone_vectors/temp_oracle.rs'),
        ]:
            with self.subTest(relative=relative):
                # Establish the earlier guards before introducing exactly one input.
                # A dirty composed tree or the previous case must not mask this seam.
                self.assertEqual(subprocess.run(
                    ['git', 'diff', '--quiet', 'HEAD', '--', '.'], cwd=ROOT,
                ).returncode, 0, 'fixture requires a committed, clean tracked subject')
                self.assertEqual(subprocess.check_output(
                    ['git', 'status', '--porcelain', '--untracked-files=normal'],
                    cwd=ROOT, text=True,
                ), '', 'fixture requires no pre-existing untracked inputs')
                foreign = ROOT / relative
                self.assertFalse(foreign.exists(), f'refusing to overwrite {relative}')
                try:
                    foreign.write_text('# Synthetic foreign input; proof must refuse it.\n', encoding='utf-8')
                    self.assertEqual(subprocess.run(
                        ['git', 'check-ignore', '--quiet', '--', relative], cwd=ROOT,
                    ).returncode, 0 if ignored else 1)
                    tools = ['cargo', 'just', 'git', 'python3', 'jq']
                    keeper, result = run_with_tools(SCRIPT, tools)
                    self.addCleanup(keeper.cleanup)
                    self.assertEqual(result.returncode, expected_status, result.stderr)
                    self.assertIn('NOT_PROVEN', result.stderr)
                    self.assertIn(diagnostic, result.stderr)
                finally:
                    foreign.unlink(missing_ok=True)

    def test_deliberate_command_failure_is_red_in_script_and_local_admission(self):
        keeper = tempfile.TemporaryDirectory()
        self.addCleanup(keeper.cleanup)
        bin_dir = Path(keeper.name) / 'bin'
        bin_dir.mkdir()
        spy = Path(keeper.name) / 'attempt.log'
        fake_cargo = bin_dir / 'cargo'
        fake_cargo.write_text(
            '#!/usr/bin/env bash\n'
            'if [[ "$*" == "--version" ]]; then\n'
            '    printf "cargo 1.100.0\\n"\n'
            '    exit 0\n'
            'fi\n'
            'printf "cargo %s\\n" "$*" >> "$MERGE_SURFACE_SPY"\n'
            'exit 97\n', encoding='utf-8')
        fake_cargo.chmod(0o755)
        for tool in ['bash', 'git', 'just', 'python3', 'jq']:
            install_fixture_tool(tool, bin_dir)
        env = os.environ.copy()
        env['PATH'] = str(bin_dir) + os.pathsep + env['PATH']
        env['RUNNER_TEMP'] = str(Path(keeper.name) / 'artifacts')
        Path(env['RUNNER_TEMP']).mkdir()
        env['MERGE_SURFACE_SPY'] = str(spy)
        for command in [['bash', str(SCRIPT)], [fixture_tool('just'), 'prove-required-merge-surface']]:
            with self.subTest(command=command):
                spy.write_text('', encoding='utf-8')
                result = subprocess.run(command, cwd=ROOT, env=env, capture_output=True, text=True, timeout=120)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(spy.read_text(encoding='utf-8').count('gates_1469_pr_required_static_checks'), 1,
                                 result.stdout + result.stderr)
        receipt = json.loads((ROOT / 'target/receipts/required-merge-surface.json').read_text(encoding='utf-8'))
        self.assertEqual(receipt['result'], 'not_proven')
        self.assertNotEqual(receipt['exit_code'], 0)
        self.assertEqual(receipt['commands_attempted'], 1)

    def test_missing_hosted_diagnostic_preserves_final_command_verdict(self):
        # Exercise the installed EXIT trap on a clean disposable Git subject.
        # Command status and progress are inputs here; this does not run the suite.
        source = SCRIPT.read_text(encoding='utf-8')
        finalizer = source[source.index('_finish() {'):source.index('# required merge surface command 1:')]
        required = len(producer_commands())
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            producer = root / SCRIPT.relative_to(ROOT)
            producer.parent.mkdir(parents=True)
            shutil.copyfile(SCRIPT, producer)
            (root / '.gitignore').write_text('/target/\n', encoding='utf-8')
            for args in (['init', '-q'], ['add', '.'],
                         ['-c', 'user.name=Fixture', '-c', 'user.email=test@example.invalid',
                          'commit', '-qm', 'Fixture']):
                subprocess.run(['git', *args], cwd=root, check=True, capture_output=True)
            receipt = root / 'target/receipts/required-merge-surface.json'
            for blocked, attempted, command_rc, actions, job, expected_rc in (
                (False, required, 0, 'true', 'check-all-targets', 0),
                (False, required - 1, 0, 'true', 'check-all-targets', 1),
                (True, required, 97, 'true', 'check-all-targets', 1),
                (True, required - 1, 0, 'true', 'check-all-targets', 1),
                (True, required, 0, 'true', 'check-all-targets', 0),
                (True, required, 0, '', 'check-all-targets', 1),
                (True, required, 0, 'true', 'different-job', 1),
            ):
                with self.subTest(blocked=blocked, attempted=attempted, command_rc=command_rc,
                                  actions=actions, job=job):
                    receipt.unlink(missing_ok=True)
                    if blocked:
                        receipt.with_suffix('.tmp').mkdir(parents=True, exist_ok=True)
                    shell = ('set -euo pipefail\nsubject_sha=$(git rev-parse HEAD)\n_step_index=$1\n'
                             + finalizer + '\nexit "$2"')
                    result = subprocess.run(
                        ['bash', '-c', shell, 'fixture', str(attempted), str(command_rc)],
                        cwd=root, env={**os.environ, 'GITHUB_ACTIONS': actions, 'GITHUB_JOB': job},
                        capture_output=True, text=True, timeout=30,
                    )
                    self.assertEqual(result.returncode, expected_rc, result.stderr)
                    verdict = 'pass' if expected_rc == 0 else 'not_proven'
                    self.assertIn(f'required-merge-surface: {verdict};', result.stdout)
                    if blocked:
                        self.assertFalse(receipt.exists())
                    else:
                        packet = json.loads(receipt.read_bytes())
                        self.assertEqual(packet['result'], 'pass' if expected_rc == 0 else 'not_proven')
                        self.assertEqual(packet['exit_code'], expected_rc)

    def test_producer_is_tracked_and_receipt_ignored(self):
        subprocess.run(['git', '-C', str(ROOT), 'ls-files', '--error-unmatch', '--',
                        'scripts/ci/required-merge-surface.sh'], check=True, capture_output=True)
        subprocess.run(['git', '-C', str(ROOT), 'check-ignore', '--quiet', '--',
                        'target/receipts/required-merge-surface.json'], check=True)


if __name__ == '__main__':
    unittest.main()
