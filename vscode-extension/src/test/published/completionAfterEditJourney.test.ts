import * as assert from 'assert';
import * as vscode from 'vscode';
import { EVERYDAY_SCRIPT, EverydayProject } from './everydayProject';
import { withTimeout, type ReceiptValue } from './journeySupport';

/**
 * `completion` (#17126): a list asked for straight after an edit holds the names in the edited
 * text, and none that the edit removed.
 */
suite('Installed completion after an edit', function () {
  this.timeout(180_000);

  test('offers the new names and drops the old', async () => {
    const project = await EverydayProject.open();
    const observations: ReceiptValue[] = [];
    let passed = false;
    try {
      for (const name of ['$discount_rate', '$discard_pile', '$discount_rate']) {
        await project.edit(`${EVERYDAY_SCRIPT}my ${name} = 5;\nprint $disc`);
        const answer = await withTimeout(
          'completion',
          vscode.commands.executeCommand<vscode.CompletionList>(
            'vscode.executeCompletionItemProvider',
            project.document.uri,
            project.positionAfter('$disc'),
          ),
          15_000,
        );
        const offered = answer.items
          .map((item) => (typeof item.label === 'string' ? item.label : item.label.label))
          .filter((label) => label.startsWith('$disc'));
        assert.deepEqual(offered, [name]);
        observations.push({ after_edit: name, offered });
      }
      passed = true;
    } finally {
      await project.close(passed, observations);
    }
  });
});
