"""One-source and fail-closed checks for #19262's complete merge-surface proof."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[2]
BASELINE = '032468df9b9912ab847e5f5243b7f4897b8465b9'
SCRIPT = ROOT / 'scripts/ci/required-merge-surface.sh'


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


def run_with_tools(script, tools, extra_env=None):
    output_dir = tempfile.TemporaryDirectory()
    tools_dir = Path(output_dir.name)
    env = os.environ.copy()
    for tool in ['bash', 'dirname', 'mkdir', 'rm', 'awk', 'grep', *tools]:
        shutil.copy2(shutil.which(tool), tools_dir / tool)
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
    return output_dir, subprocess.run([shutil.which('bash'), str(script)], cwd=ROOT, env=env,
                                      capture_output=True, text=True, timeout=120)


class RequiredMergeSurfaceTests(unittest.TestCase):
    def test_original_commands_are_an_unchanged_ordered_prefix(self):
        expected = [step['run'].strip() for step in original_steps()]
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
        steps = data['jobs']['check-all-targets']['steps']
        self.assertEqual(len(steps), 9)
        self.assertEqual(steps[0]['if'], "github.event_name == 'pull_request' && github.base_ref == 'main'")
        self.assertEqual(steps[2]['if'], "github.event_name == 'merge_group'")
        for index in [1, 3, 4, 5, 6, 7]:
            self.assertEqual(steps[index]['if'], "github.event_name != 'pull_request' || github.base_ref != 'main'")
            self.assertNotIn('continue-on-error', steps[index])
        self.assertEqual(steps[6]['run'], 'just check-all-targets')
        self.assertEqual(steps[7]['run'], 'bash scripts/ci/required-merge-surface.sh')
        self.assertEqual(steps[8]['if'], 'always()')
        self.assertEqual(sum(s.get('name', '').endswith('(required merge surface)') for s in steps), 0)

    def test_pull_request_preview_reads_the_ordered_merge_parents(self):
        job = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())['jobs']['check-all-targets']
        command = next(step['run'] for step in job['steps'] if step.get('id') == 'admission')
        base, head, preview = ('a' * 40, 'b' * 40, 'c' * 40)
        args = dict(PR_NUMBER='12', GITHUB_REF='refs/pull/12/merge', GITHUB_REPOSITORY='owner/repo',
                    BASE_SHA=base, HEAD_SHA=head, GITHUB_SHA=preview)
        body = json.dumps(dict(sha=preview, parents=[{'sha': base}, {'sha': head}]))
        stub = ('gh() { [[ "$1" == api && "$2" == repos/owner/repo/commits/refs/pull/12/merge ]] '
                '&& printf "%s" "$REPLY" && return "$API_RC"; }\n')
        malformed_parents = [
            {'first': {'sha': base}, 'second': {'sha': head}},
            [], [{'sha': base}], [{'sha': base}, {'sha': head}, {'sha': head}],
            [{'sha': head}, {'sha': base}], [base, head], [{'sha': base}, {}],
            [{'sha': base}, {'sha': 17}], None,
        ]
        for reply, rc, override, valid in [
            *((json.dumps(dict(sha=preview, parents=value)), '0', {}, False) for value in malformed_parents),
            (body, '0', {}, True), ('', '0', {}, False), (body, '1', {}, False),
            (body, '0', {'HEAD_SHA': base}, False), (body, '0', {'BASE_SHA': head}, False),
            (body, '0', {'GITHUB_SHA': head}, False), (body, '0', {'GITHUB_REF': 'refs/heads/main'}, False),
        ]:
            with self.subTest(reply=reply, rc=rc, override=override):
                result = subprocess.run(['bash', '-c', stub + command], capture_output=True,
                                        env=dict(os.environ, **args, REPLY=reply, API_RC=rc) | override)
                self.assertEqual(result.returncode == 0, valid)

    def test_compile_terminal_checks_current_product_and_separates_admission(self):
        import hashlib
        job = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())['jobs']['check-all-targets']
        command = next(step['run'] for step in job['steps'] if step.get('id') == 'phase')
        sha = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=ROOT, text=True).strip()
        base = subprocess.check_output(['git', 'rev-parse', 'HEAD^'], cwd=ROOT, text=True).strip()
        count = len(producer_commands())
        receipt = dict(schema_version=1, kind='required_merge_surface_admission', result='pass',
                       exit_code=0, tracked_tree_clean=True, head=sha, head_at_receipt=sha,
                       script_sha256=hashlib.sha256(SCRIPT.read_bytes()).hexdigest(),
                       commands_attempted=count, commands_required=count)
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            (work / 'scripts/ci').mkdir(parents=True)
            shutil.copy(SCRIPT, work / 'scripts/ci')
            out = work / 'output'
            path = work / 'target/receipts/required-merge-surface.json'
            path.parent.mkdir(parents=True)
            git_dir = subprocess.check_output(['git', 'rev-parse', '--absolute-git-dir'],
                                              cwd=ROOT, text=True).strip()
            env = dict(os.environ, GIT_DIR=git_dir, GITHUB_EVENT_NAME='merge_group', BASE=base,
                       GITHUB_SHA=sha, GITHUB_RUN_ID='72', GITHUB_RUN_ATTEMPT='3',
                       GITHUB_BASE_REF='', ADMISSION='skipped', NATIVE='success', COMPILE='success',
                       SURFACE='success', GITHUB_OUTPUT=str(out))

            def check(changes, accepted, packet=receipt):
                path.unlink(missing_ok=True)
                if packet is not None:
                    path.write_text(json.dumps(packet))
                out.write_text('')
                result = subprocess.run(['bash', '-c', command], env=env | changes,
                                        cwd=work, text=True, capture_output=True)
                self.assertEqual(result.returncode == 0, accepted, (changes, result.stderr))
                self.assertEqual(bool(out.read_text()), accepted)
                return out.read_text()

            self.assertIn(f'merge_group:{base}:{sha}:72:3', check({}, True))
            for key in ['NATIVE', 'COMPILE', 'SURFACE']:
                for bad in ['', 'skipped', 'cancelled', 'failure']:
                    check({key: bad}, False)
            for change in [{'ADMISSION': 'success'}, {'GITHUB_SHA': base}, {'BASE': 'a' * 40}]:
                check(change, False)
            check({}, False, None)
            for key, value in [('head', base), ('head_at_receipt', base), ('commands_attempted', 38),
                               ('commands_required', 38), ('script_sha256', ''), ('exit_code', 1),
                               ('tracked_tree_clean', False), ('result', 'not_proven')]:
                check({}, False, receipt | {key: value})
            for event in ('push', 'workflow_dispatch', 'pull_request'):
                check(dict(GITHUB_EVENT_NAME=event, GITHUB_BASE_REF='master', NATIVE='skipped'), True)
            pr = dict(GITHUB_EVENT_NAME='pull_request', GITHUB_BASE_REF='main', ADMISSION='success',
                      COMPILE='skipped', SURFACE='skipped', NATIVE='skipped')
            self.assertIn('pr-admission:', check(pr, True, None))
            check(pr | {'ADMISSION': 'failure'}, False)
            check(pr | {'COMPILE': 'success'}, False)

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
        text = SCRIPT.read_text(encoding='utf-8').replace(
            '  --test-threads=1 --color never', '  --test-threads=2 --color never', 1,
        )
        self.assertNotEqual(text, SCRIPT.read_text(encoding='utf-8'))
        altered.write_text(text, encoding='utf-8')
        expected = [step['run'].strip() for step in original_steps()]
        self.assertNotEqual(producer_commands(altered)[:len(expected)], expected)

    def test_missing_runner_temp_is_intentional_not_proven(self):
        keeper, result = run_with_tools(SCRIPT, [], {'RUNNER_TEMP': ''})
        self.addCleanup(keeper.cleanup)
        self.assertEqual(result.returncode, 80)
        self.assertIn('RUNNER_TEMP must name an existing artifact directory', result.stderr)
        self.assertIn('NOT_PROVEN', result.stderr)

    def test_untracked_and_ignored_foreign_inputs_are_not_green(self):
        for relative in [
            'proof-foreign-input-do-not-commit.md',
            'xtask/src/tasks/standalone_vectors/temp_oracle.rs',
        ]:
            with self.subTest(relative=relative):
                foreign = ROOT / relative
                self.assertFalse(foreign.exists(), f'refusing to overwrite {relative}')
                foreign.write_text('# Synthetic foreign input; proof must refuse it.\n', encoding='utf-8')
                self.addCleanup(foreign.unlink)
                tools = ['cargo', 'just', 'git', 'python3', 'jq']
                keeper, result = run_with_tools(SCRIPT, tools)
                self.addCleanup(keeper.cleanup)
                self.assertEqual(result.returncode, 86, result.stderr)
                self.assertIn('NOT_PROVEN', result.stderr)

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
            shutil.copy2(shutil.which(tool), bin_dir / tool)
        env = os.environ.copy()
        env['PATH'] = str(bin_dir) + os.pathsep + env['PATH']
        env['RUNNER_TEMP'] = str(Path(keeper.name) / 'artifacts')
        Path(env['RUNNER_TEMP']).mkdir()
        env['MERGE_SURFACE_SPY'] = str(spy)
        for command in [['bash', str(SCRIPT)], [shutil.which('just'), 'prove-required-merge-surface']]:
            with self.subTest(command=command):
                spy.write_text('', encoding='utf-8')
                result = subprocess.run(command, cwd=ROOT, env=env, capture_output=True, text=True, timeout=120)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(spy.read_text(encoding='utf-8').count('gates_1469_pr_required_static_checks'), 1)
        receipt = json.loads((ROOT / 'target/receipts/required-merge-surface.json').read_text(encoding='utf-8'))
        self.assertEqual(receipt['result'], 'not_proven')
        self.assertNotEqual(receipt['exit_code'], 0)
        self.assertEqual(receipt['commands_attempted'], 1)

    def test_producer_is_tracked_and_receipt_ignored(self):
        subprocess.run(['git', '-C', str(ROOT), 'ls-files', '--error-unmatch', '--',
                        'scripts/ci/required-merge-surface.sh'], check=True, capture_output=True)
        subprocess.run(['git', '-C', str(ROOT), 'check-ignore', '--quiet', '--',
                        'target/receipts/required-merge-surface.json'], check=True)


if __name__ == '__main__':
    unittest.main()
