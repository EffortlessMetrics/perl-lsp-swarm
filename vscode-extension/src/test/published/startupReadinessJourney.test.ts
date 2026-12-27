import * as assert from 'assert';
import * as path from 'path';
import * as vscode from 'vscode';
import { definitionTargets } from './installedJourneySupport';
import { EverydayProject, projectReady, workspaceStatus } from './everydayProject';

/**
 * `startup_readiness` (#17126): opening a Perl file in a healthy project makes the whole project
 * ready, says so, and does not complain.
 */
suite('Installed startup readiness', function () {
  this.timeout(180_000);

  test('the whole project becomes ready without a warning', async () => {
    const project = await EverydayProject.open();
    let observation: Record<string, unknown> | undefined;
    try {
      const waited = await projectReady(project.api);
      // Readiness has to mean something: an answer from a file that was never opened.
      const [target] = await definitionTargets(
        project.document.uri,
        project.positionAfter('::total_pr'),
      );
      assert.match(target ?? '', /^Basket\.pm:6:/);

      // The definition can be looked up on demand; this function is only found through the index.
      const symbols = await vscode.commands.executeCommand<vscode.SymbolInformation[]>(
        'vscode.executeWorkspaceSymbolProvider',
        'known_to_the_index',
      );
      assert.deepEqual(
        symbols.map(({ location }) => path.basename(location.uri.fsPath)),
        ['Unused.pm'],
      );

      const status = await workspaceStatus(project.prompts);
      assert.match(status, /^Server state: running$/m);
      assert.match(status, /^Workspace index: ready$/m);
      assert.match(status, /^Active document: ready$/m);

      const { prompts } = project.prompts;
      assert.deepEqual(
        prompts.filter((prompt) => prompt.kind !== 'information'),
        [],
        'a healthy start must not warn',
      );
      const greetings = prompts.filter((prompt) => prompt.message !== status);
      assert.ok(greetings.length <= 1, `a first start greets once: ${JSON.stringify(greetings)}`);
      observation = { waited_ms: waited, status, greetings, cross_file_target: target };
    } finally {
      await project.close(observation !== undefined, observation ? [observation] : []);
    }
  });
});
