import * as assert from 'assert';
import * as fs from 'fs';
import * as path from 'path';
import * as vscode from 'vscode';
import {
  eventually,
  startInstalledExtension,
  writeInstalledJourneyReceipt,
} from './installedJourneySupport';
import { workspaceRoot } from './everydayProject';
import { withTimeout, type ReceiptValue } from './journeySupport';

/**
 * `retained_test_entry` and the test part of `shutdown_cleanup` (#17126): Test Explorer shows a
 * failing test as failed and does not show a passing one as failed, and cancelling a run ends its
 * processes.
 *
 * VS Code has no public way to read a test's state. `testing.reRunFailTests` runs exactly the
 * tests VS Code recorded as failed, so the tests that run again are the ones it shows as failed.
 */

/** Whether `pid` still runs. A zombie has ended; it only waits for its parent to collect it. */
function isRunning(pid: number): boolean {
  try {
    process.kill(pid, 0);
  } catch {
    return false;
  }
  if (process.platform !== 'linux') return true;
  try {
    return !/^State:\s+Z/m.test(fs.readFileSync(`/proc/${pid}/status`, 'utf8'));
  } catch {
    return false;
  }
}

suite('Installed Test Explorer outcomes', function () {
  this.timeout(180_000);

  const directory = path.join(workspaceRoot(), 'outcome tests');
  const log = path.join(directory, 'runs.log');
  const observations: ReceiptValue[] = [];
  const started: number[] = [];
  let identity: ReceiptValue;
  let passed = 0;

  /** A test that records its name, process and parent process each time it runs. */
  function writeTest(name: string, body: string[]): string {
    const file = path.join(directory, name);
    fs.writeFileSync(
      file,
      [
        'use strict;',
        'use warnings;',
        'use Test::More;',
        `open my $log, ">>", ${JSON.stringify(log.replaceAll('\\', '/'))} or die $!;`,
        `print {$log} "${name} $$ @{[ getppid() ]}\\n";`,
        'close $log or die $!;',
        ...body,
        'done_testing();',
        '',
      ].join('\n'),
    );
    return file;
  }

  function runs(): { name: string; pid: number; parent: number }[] {
    if (!fs.existsSync(log)) return [];
    return fs
      .readFileSync(log, 'utf8')
      .split(/\r?\n/)
      .filter((line) => line.length > 0)
      .map((line) => {
        const [name = '', pid = '', parent = ''] = line.split(' ');
        return { name, pid: Number(pid), parent: Number(parent) };
      });
  }

  const namesRun = (): string[] =>
    runs()
      .map((run) => run.name)
      .sort();

  async function discover(): Promise<void> {
    await withTimeout(
      'test discovery',
      vscode.commands.executeCommand('testing.refreshTests'),
      30_000,
    );
  }

  /** Discovery reaches Test Explorer a moment after refresh ends, so ask until it has them all. */
  async function runAll(expected: string[]): Promise<void> {
    await eventually(
      'Run All to run every test once',
      async () => {
        fs.rmSync(log, { force: true });
        await withTimeout('Run All', vscode.commands.executeCommand('testing.runAll'), 60_000);
        return namesRun();
      },
      expected,
    );
  }

  suiteSetup(async () => {
    fs.mkdirSync(directory, { recursive: true });
    const document = await vscode.workspace.openTextDocument(
      writeTest('passing.t', ["ok(1, 'good');"]),
    );
    identity = (await startInstalledExtension(document)).identity;
  });

  teardown(function () {
    if (this.currentTest?.state === 'passed') passed += 1;
  });

  suiteTeardown(async function () {
    for (const pid of started.filter(isRunning)) process.kill(pid, 'SIGKILL');
    await vscode.commands.executeCommand('workbench.action.closeAllEditors');
    fs.rmSync(directory, { recursive: true, force: true });
    if (passed === this.test?.parent?.tests.length) {
      writeInstalledJourneyReceipt(identity, observations);
    }
  });

  test('a failing test is shown as failed and a passing test is not', async () => {
    writeTest('failing.t', ["is(1, 2, 'bad');"]);
    writeTest('dies.t', ["ok(1, 'good so far');", 'die "stopped early";']);
    await discover();
    await runAll(['dies.t', 'failing.t', 'passing.t']);

    fs.rmSync(log);
    await withTimeout(
      'rerun failed tests',
      vscode.commands.executeCommand('testing.reRunFailTests'),
      60_000,
    );
    const failed = namesRun();
    assert.deepEqual(failed, ['dies.t', 'failing.t']);

    // Repair one of them. Only the other may stay failed.
    writeTest('failing.t', ["is(2, 2, 'repaired');"]);
    await withTimeout(
      'rerun after repair',
      vscode.commands.executeCommand('testing.reRunFailTests'),
      60_000,
    );
    fs.rmSync(log);
    await withTimeout(
      'rerun what is still failed',
      vscode.commands.executeCommand('testing.reRunFailTests'),
      60_000,
    );
    const stillFailed = namesRun();
    assert.deepEqual(stillFailed, ['dies.t']);
    observations.push({ shown_as_failed: failed, after_repair: stillFailed });
  });

  test('cancelling a run ends the test and everything it started', async () => {
    fs.rmSync(directory, { recursive: true, force: true });
    fs.mkdirSync(directory, { recursive: true });
    const finished = path.join(directory, 'finished');
    writeTest('slow.t', [
      'sleep 60;',
      `open my $end, ">", ${JSON.stringify(finished.replaceAll('\\', '/'))} or die $!;`,
      "ok(1, 'finished');",
    ]);
    await discover();
    let ended = false;
    // `testing.runAll` settles when the run ends, so do not wait for it before cancelling.
    const run = (async () => {
      const deadline = Date.now() + 20_000;
      while (runs().length === 0 && Date.now() < deadline) {
        await vscode.commands.executeCommand('testing.runAll');
      }
      ended = true;
    })();
    await eventually('the slow test to start', () => runs().length, 1);
    const [slow] = runs();
    assert.ok(slow);
    assert.notEqual(slow.parent, process.pid, 'the test must run under its own harness');
    started.push(slow.pid, slow.parent);
    assert.ok(isRunning(slow.pid), 'the slow test must be running before it is cancelled');
    assert.equal(ended, false, 'the run must still be going when it is cancelled');

    const cancelled = Date.now();
    await vscode.commands.executeCommand('testing.cancelRun');
    await withTimeout('the cancelled run to end', run, 20_000);
    await eventually(
      'the cancelled test and its harness to end',
      () => [slow.pid, slow.parent].filter(isRunning),
      [],
      10_000,
    );
    assert.equal(fs.existsSync(finished), false, 'a cancelled test must not run to its end');
    assert.equal(runs().length, 1, 'cancelling must not start the test again');
    observations.push({ cancelled: 'slow.t', ended_within_ms: Date.now() - cancelled });
  });
});
