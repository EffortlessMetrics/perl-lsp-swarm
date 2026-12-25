import * as assert from 'assert';
import { spawnSync } from 'child_process';
import * as fs from 'fs';
import * as path from 'path';
import * as vscode from 'vscode';
import { runBoundedProcess } from '../../testAdapter';
import {
  activateInstalledExtension,
  OptionalPerlTools,
  openWithPackagedServer,
  perlOutput,
  perlOutputAfter,
  workspaceRoot,
  writeCheckReceipt,
  type InstalledExtension,
} from './installedCheckSupport';
import { withTimeout, type ReceiptValue } from './journeySupport';

/**
 * `doctor_optional_tools` (#17126): the installed extension's Health Check, and `--doctor` on the
 * server packaged with it, are healthy without perltidy and Perl::Critic. When the tools exist,
 * perltidy is reported and Perl::Critic is still never run.
 *
 * The `--doctor` tests need #19824, which stops it looking for and running `perlcritic`.
 */

interface HealthCheck {
  readonly ok: boolean;
  readonly checks: ReadonlyArray<{ label: string; status: string; detail: string }>;
}

function row(health: HealthCheck, label: string): { status: string; detail: string } {
  const found = health.checks.find((check) => check.label === label);
  assert.ok(found, `Health Check has no ${label} row: ${JSON.stringify(health)}`);
  return found;
}

suite('Installed health check without optional tools', function () {
  this.timeout(180_000);

  const observations: ReceiptValue = {};
  const tools = new OptionalPerlTools();
  let installed: InstalledExtension;
  let failed = false;

  async function runHealthCheck(): Promise<{ health: HealthCheck; output: string }> {
    const start = (await perlOutput()).length;
    const health = await withTimeout(
      'Health Check',
      vscode.commands.executeCommand<HealthCheck>('perl-lsp.runHealthCheck'),
      60_000,
    );
    const output = await perlOutputAfter(start, /LSP runtime: /);
    return { health, output };
  }

  function assertHealthy(health: HealthCheck): void {
    const text = JSON.stringify(health, null, 2);
    assert.equal(health.ok, true, text);
    assert.deepEqual(
      health.checks.filter((check) => check.status === 'error'),
      [],
      text,
    );
    assert.equal(row(health, 'LSP binary').status, 'ok', text);
    assert.equal(row(health, 'LSP runtime').status, 'ok', text);
    assert.equal(row(health, 'perlcritic').status, 'ok', text);
    assert.match(row(health, 'perlcritic').detail, /does not require an external binary/i);
  }

  async function runDoctor(): Promise<{ text: string; json: Record<string, unknown> }> {
    const run = async (args: string[]): Promise<string> => {
      const result = await runBoundedProcess(installed.serverPath, args, {
        cwd: workspaceRoot(),
        shell: false,
        timeoutMs: 30_000,
        maxOutputBytes: 256 * 1024,
        terminationGraceMs: 500,
        terminationWatchdogMs: 5_000,
        windowsHide: true,
      });
      assert.equal(result.outcome, 'completed', JSON.stringify(result));
      assert.equal(result.exitCode, 0, JSON.stringify(result));
      return result.stdout;
    };
    const text = await run(['--doctor']);
    const json = JSON.parse(await run(['--doctor', '--json'])) as Record<string, unknown>;
    return { text, json };
  }

  function assertCriticNotLookedFor(doctor: { text: string; json: Record<string, unknown> }): void {
    assert.deepEqual(doctor.json.perlcritic, {
      binary: null,
      source: 'retired',
      version: null,
      error: null,
    });
    assert.doesNotMatch(
      doctor.text,
      /perlcritic[^\n]*not found|install[^\n]*(?:perlcritic|Perl::Critic)/i,
    );
  }

  suiteSetup(async () => {
    tools.makeAbsent();
    installed = await activateInstalledExtension();
    const file = path.join(workspaceRoot(), 'doctor_optional_tools.pl');
    fs.writeFileSync(file, 'use strict;\nuse warnings;\nprint "ok\\n";\n');
    await openWithPackagedServer(installed, file);
  });

  teardown(function () {
    failed ||= this.currentTest?.state === 'failed';
  });

  suiteTeardown(async () => {
    try {
      if (installed) {
        writeCheckReceipt(
          'doctor_optional_tools',
          installed,
          failed ? 'failed' : 'completed',
          observations,
        );
      }
    } finally {
      tools.dispose();
      await vscode.commands.executeCommand('workbench.action.closeAllEditors');
      fs.rmSync(path.join(workspaceRoot(), 'doctor_optional_tools.pl'), { force: true });
    }
  });

  test('Health Check passes without perltidy and Perl::Critic', async () => {
    tools.makeAbsent();
    const { health, output } = await runHealthCheck();
    observations.health_check_absent = health;
    assertHealthy(health);
    const perltidy = row(health, 'perltidy');
    assert.notEqual(perltidy.status, 'error');
    assert.match(perltidy.detail, /native formatting .*does not require perltidy/i);
    assert.doesNotMatch(output, /install[^\n]*(?:perlcritic|Perl::Critic)/i);
  });

  test('Health Check reports perltidy when it exists and never runs Perl::Critic', async () => {
    tools.makePresent();
    tools.clearCalls();
    const { health } = await runHealthCheck();
    observations.health_check_present = { health, calls: tools.calls() };
    assertHealthy(health);
    assert.equal(row(health, 'perltidy').status, 'ok', JSON.stringify(health));
    // The perltidy call proves that the stand-ins were reachable and recording.
    assert.deepEqual(tools.calls(), ['perltidy --version']);
  });

  test('packaged --doctor passes without perltidy and Perl::Critic', async () => {
    tools.makeAbsent();
    const doctor = await runDoctor();
    observations.doctor_absent = doctor.json;
    assert.equal((doctor.json.perltidy as { binary?: unknown }).binary, null);
    assertCriticNotLookedFor(doctor);
  });

  test('packaged --doctor never runs an installed Perl::Critic', async () => {
    tools.makePresent();
    tools.clearCalls();
    const doctor = await runDoctor();
    const calls = tools.calls();
    observations.doctor_present = { report: doctor.json, calls };
    assert.ok(
      calls.some((call) => call.startsWith('perltidy')),
      JSON.stringify(calls),
    );
    assert.deepEqual(
      calls.filter((call) => !call.startsWith('perltidy')),
      [],
      'the health report must not run Perl::Critic',
    );
    assertCriticNotLookedFor(doctor);

    // The stand-in does record a call, so the empty list above means something.
    const windows = process.platform === 'win32';
    spawnSync(
      windows ? `"${tools.standIn('perlcritic')}"` : tools.standIn('perlcritic'),
      ['--control'],
      {
        shell: windows,
        windowsHide: true,
      },
    );
    assert.ok(tools.calls().includes('perlcritic --control'), JSON.stringify(tools.calls()));
  });
});
