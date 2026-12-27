import * as assert from 'assert';
import * as vscode from 'vscode';
import { diagnosticSummaries, eventually } from './installedJourneySupport';
import { EVERYDAY_SCRIPT, EverydayProject, workspaceStatus } from './everydayProject';
import { withTimeout } from './journeySupport';

/**
 * `diagnostics` (#17126): no problems means the file was checked and is clean. When the server
 * cannot check it, the extension says so instead of reporting zero problems.
 */
suite('Installed diagnostics', function () {
  this.timeout(180_000);

  test('a file that was not checked is not reported as clean', async () => {
    const project = await EverydayProject.open();
    const { api, document, prompts } = project;
    const problems = (): string[] => diagnosticSummaries(document.uri);
    const statusSays = (line: RegExp): Promise<number> =>
      eventually(`status ${line}`, async () => line.test(await workspaceStatus(prompts)), true);
    let observation: Record<string, unknown> | undefined;
    try {
      await eventually('clean file', problems, []);
      await statusSays(/^Diagnostics: 0 errors$/m);
      const clean = await workspaceStatus(prompts);
      assert.match(clean, /^Active document: ready$/m);

      const broken = EVERYDAY_SCRIPT.replace('print $total', 'print $totle');
      const expected = ['PL102@6:3-9', 'PL103@7:6-12'];
      await project.edit(broken);
      await eventually('misspelled variable', problems, expected);
      await statusSays(/^Diagnostics: 1 error$/m);

      await api.stop();
      await statusSays(/^Server state: stopped$/m);
      const stopped = await workspaceStatus(prompts);
      assert.doesNotMatch(stopped, /^Diagnostics:/m, 'a stopped server must not count problems');
      assert.doesNotMatch(stopped, /^Active document: ready$/m);

      await withTimeout('restart', vscode.commands.executeCommand('perl-lsp.restart'), 60_000);
      await vscode.window.showTextDocument(document);
      await api.waitForActiveDocumentReady(document.uri.toString(), 60_000);
      await eventually('misspelled variable after restart', problems, expected);
      await project.edit(EVERYDAY_SCRIPT);
      await eventually('repaired file', problems, []);
      observation = { clean, problems: expected, stopped };
    } finally {
      await project.close(observation !== undefined, observation ? [observation] : []);
    }
  });
});
