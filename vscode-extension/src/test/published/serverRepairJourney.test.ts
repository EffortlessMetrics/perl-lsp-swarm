import * as assert from 'assert';
import * as path from 'path';
import * as vscode from 'vscode';
import type { HealthCheckCommandResult } from '../../commandResults';
import {
  definitionTargets,
  eventually,
  startInstalledExtension,
  writeInstalledJourneyReceipt,
} from './installedJourneySupport';
import { observeExtensionPrompts } from './installedPromptObserver';
import { installedExtension, workspaceRoot } from './everydayProject';
import { bundledBinaryPath, scanServerProcessIdentities, withTimeout } from './journeySupport';

/**
 * `diagnosis_and_identity_repair` (#17126): when the configured server is missing, the extension
 * names the setting and the path, keeps working with the packaged server, and stops warning once
 * the setting is corrected, without a reload.
 *
 * A configured program that is not a server is covered by `healthCheckFailureJourney`. Recognising a server that runs but does not match the extension needs `perl/binaryIdentity`
 * (#6854, #19846) and is not proven here.
 */
suite('Installed server diagnosis and repair', function () {
  this.timeout(180_000);

  test('a wrong server path is explained, survived and corrected without a reload', async () => {
    const extension = installedExtension();
    const config = vscode.workspace.getConfiguration('perl-lsp');
    const missing = path.join(workspaceRoot(), 'no such directory', 'perllsp');
    const binDirectory = path.dirname(bundledBinaryPath(extension.extensionPath));
    const prompts = observeExtensionPrompts(extension);
    const health = (): Promise<HealthCheckCommandResult> =>
      withTimeout(
        'health check',
        vscode.commands.executeCommand<HealthCheckCommandResult>('perl-lsp.runHealthCheck'),
        60_000,
      );
    try {
      await config.update('serverPath', missing, vscode.ConfigurationTarget.Global);
      const document = await vscode.workspace.openTextDocument({
        language: 'perl',
        content: 'use strict;\nuse warnings;\nmy $value = 1;\nprint $value;\n',
      });
      await vscode.window.showTextDocument(document);
      await withTimeout('activation', extension.activate(), 60_000);

      const explains = (message: string): boolean =>
        message.includes('perl-lsp.serverPath') && message.includes(missing);
      await eventually(
        'a message that names the setting and the path',
        () => prompts.prompts.some((prompt) => explains(prompt.message)),
        true,
      );
      const told = prompts.prompts.filter((prompt) => explains(prompt.message));

      const { identity } = await startInstalledExtension(document);
      const fallback = await health();
      assert.equal(fallback.ok, true, JSON.stringify(fallback));
      const binary = fallback.checks.find((check) => check.label === 'LSP binary');
      assert.ok(
        binary?.detail.includes(bundledBinaryPath(extension.extensionPath)),
        'Health Check must name the server that is used, not the one that is missing',
      );

      const corrected = prompts.prompts.length;
      await config.update('serverPath', undefined, vscode.ConfigurationTarget.Global);
      await withTimeout('restart', vscode.commands.executeCommand('perl-lsp.restart'), 60_000);
      await startInstalledExtension(document);
      assert.equal(
        prompts.since(corrected).some((prompt) => explains(prompt.message)),
        false,
        'a corrected setting must not be complained about again',
      );
      const repaired = await health();
      assert.equal(repaired.ok, true, JSON.stringify(repaired));
      assert.equal((await scanServerProcessIdentities(binDirectory)).length, 1);
      const target = await definitionTargets(document.uri, new vscode.Position(3, 8));
      assert.deepEqual(
        target.map((found) => found.replace(/^[^:]*/, '')),
        [':2:3-9'],
      );
      writeInstalledJourneyReceipt(identity, [
        { told, fallback: fallback.checks, repaired: repaired.checks },
      ]);
    } finally {
      prompts.dispose();
      await config.update('serverPath', undefined, vscode.ConfigurationTarget.Global);
      await vscode.commands.executeCommand('workbench.action.revertAndCloseActiveEditor');
    }
  });
});
