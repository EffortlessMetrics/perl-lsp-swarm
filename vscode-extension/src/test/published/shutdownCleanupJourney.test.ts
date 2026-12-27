import * as assert from 'assert';
import * as path from 'path';
import * as vscode from 'vscode';
import { diagnosticSummaries, eventually } from './installedJourneySupport';
import { EVERYDAY_SCRIPT, EverydayProject, installedExtension } from './everydayProject';
import {
  bundledBinaryPath,
  scanServerProcessIdentities,
  withTimeout,
  type ReceiptValue,
} from './journeySupport';

/**
 * `shutdown_cleanup` (#17126): restarting leaves exactly one server, stopping leaves none, and a
 * new server starts from the current text instead of an earlier server's results. Test processes
 * are covered by `testOutcomesJourney`, install locks by `managedServerJourney`, and closing VS
 * Code by the activation-failure and crash-recovery journeys.
 */
suite('Installed shutdown cleanup', function () {
  this.timeout(180_000);

  test('no server and no old result outlives a restart or a stop', async () => {
    const project = await EverydayProject.open();
    const binDirectory = path.dirname(bundledBinaryPath(installedExtension().extensionPath));
    const servers = async (): Promise<number[]> =>
      (await scanServerProcessIdentities(binDirectory)).map((process) => process.pid);
    const problems = (): string[] => diagnosticSummaries(project.document.uri);
    const observations: ReceiptValue[] = [];
    let passed = false;
    try {
      const seen = await servers();
      assert.equal(seen.length, 1);

      // A user who presses Restart again before the first one finishes.
      await withTimeout(
        'overlapping restarts',
        Promise.all([1, 2, 3].map(() => vscode.commands.executeCommand('perl-lsp.restart'))),
        90_000,
      );
      await eventually('one server after restarts', async () => (await servers()).length, 1);
      const [restarted] = await servers();
      assert.ok(restarted !== undefined && !seen.includes(restarted), 'restart must replace it');

      const broken = EVERYDAY_SCRIPT.replace('print $total', 'print $totle');
      await project.edit(broken);
      await eventually('misspelled variable', problems, ['PL102@6:3-9', 'PL103@7:6-12']);
      await project.api.stop();
      await eventually('no server after stop', servers, []);
      await eventually('no problems from a stopped server', problems, []);

      // Repaired while nothing runs, so only an old result could still report the problem.
      await project.edit(EVERYDAY_SCRIPT);
      await withTimeout('start', vscode.commands.executeCommand('perl-lsp.restart'), 60_000);
      await vscode.window.showTextDocument(project.document);
      await project.api.waitForActiveDocumentReady(project.document.uri.toString(), 60_000);
      const reported: string[] = [];
      const until = Date.now() + 3_000;
      while (Date.now() < until) {
        reported.push(...problems());
        await new Promise((resolve) => setTimeout(resolve, 50));
      }
      assert.deepEqual(reported, [], 'a problem from the earlier server came back');
      // The silence above only counts if this server reports problems at all.
      await project.edit(broken);
      await eventually('problem from the new server', problems, ['PL102@6:3-9', 'PL103@7:6-12']);
      assert.equal((await servers()).length, 1);
      observations.push({ servers_seen: [...seen, restarted], after_stop: 0 });
      passed = true;
    } finally {
      await project.close(passed, observations);
    }
  });
});
