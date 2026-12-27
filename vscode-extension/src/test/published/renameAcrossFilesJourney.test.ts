import * as assert from 'assert';
import * as fs from 'fs';
import * as path from 'path';
import * as vscode from 'vscode';
import {
  definitionTargets,
  describeTarget,
  eventually,
  startInstalledExtension,
  writeInstalledJourneyReceipt,
  type InstalledExtensionApi,
} from './installedJourneySupport';
import { withTimeout, type ReceiptValue } from './journeySupport';

/**
 * `safe_rename_or_refusal` (#17126): renaming a function changes its declaration and every use in
 * other files, and nothing else. A rename that cannot be done safely changes nothing and says why.
 */

const FILES: Readonly<Record<string, string>> = {
  'lib/Till/Sum.pm': [
    'package Till::Sum;',
    'use strict;',
    'use warnings;',
    '',
    'sub total_price { my ($x) = @_; my $y = 1; return $x + $y; }',
    'sub other_price { return total_price(1); }',
    '',
    '1;',
    '',
  ].join('\n'),
  // Same function name in another package: a text search would rename this one too.
  'lib/Till/Lookalike.pm': [
    'package Till::Lookalike;',
    'use strict;',
    'use warnings;',
    '',
    'sub total_price { return 0; }',
    '',
    '1;',
    '',
  ].join('\n'),
  'till.pl': [
    'use strict;',
    'use warnings;',
    "use lib 'lib';",
    'use Till::Sum;',
    'use Till::Lookalike;',
    '',
    'print Till::Sum::total_price(2);',
    'print Till::Lookalike::total_price();',
    'print "total_price";',
    '',
  ].join('\n'),
};

const RENAMED: Readonly<Record<string, string>> = {
  'lib/Till/Sum.pm': (FILES['lib/Till/Sum.pm'] ?? '').replaceAll('total_price', 'grand_total'),
  'lib/Till/Lookalike.pm': FILES['lib/Till/Lookalike.pm'] ?? '',
  'till.pl': (FILES['till.pl'] ?? '').replace('Till::Sum::total_price', 'Till::Sum::grand_total'),
};

suite('Installed rename across files', function () {
  this.timeout(180_000);

  const root = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath ?? '';
  const uriOf = (name: string): vscode.Uri => vscode.Uri.file(path.join(root, name));
  const observations: ReceiptValue[] = [];
  let script: vscode.TextDocument;
  let library: vscode.TextDocument;
  let identity: ReceiptValue;
  let passed = 0;

  function positionIn(document: vscode.TextDocument, text: string, offset: number) {
    const index = document.getText().indexOf(text);
    assert.notEqual(index, -1, `the document must contain ${text}`);
    return document.positionAt(index + offset);
  }

  async function contents(): Promise<Record<string, string>> {
    const found: Record<string, string> = {};
    for (const name of Object.keys(FILES)) {
      found[name] = (await vscode.workspace.openTextDocument(uriOf(name))).getText();
    }
    return found;
  }

  function rename(
    document: vscode.TextDocument,
    position: vscode.Position,
    newName: string,
  ): Promise<vscode.WorkspaceEdit | undefined> {
    return withTimeout(
      `rename to ${newName}`,
      vscode.commands.executeCommand<vscode.WorkspaceEdit | undefined>(
        'vscode.executeDocumentRenameProvider',
        document.uri,
        position,
        newName,
      ),
      30_000,
    );
  }

  suiteSetup(async () => {
    assert.notEqual(root, '', 'the journey needs a workspace folder');
    for (const [name, text] of Object.entries(FILES)) {
      fs.mkdirSync(path.dirname(path.join(root, name)), { recursive: true });
      fs.writeFileSync(path.join(root, name), text);
    }
    script = await vscode.workspace.openTextDocument(uriOf('till.pl'));
    const started = await startInstalledExtension(script);
    identity = started.identity;
    const api = started.api as InstalledExtensionApi & {
      getActiveDocumentReadiness: () => { fullyReady: boolean };
    };
    await eventually(
      'whole-project readiness',
      () => api.getActiveDocumentReadiness().fullyReady,
      true,
      60_000,
    );
    library = await vscode.workspace.openTextDocument(uriOf('lib/Till/Sum.pm'));
  });

  teardown(function () {
    if (this.currentTest?.state === 'passed') passed += 1;
  });

  suiteTeardown(async function () {
    await vscode.workspace.saveAll(false);
    await vscode.commands.executeCommand('workbench.action.closeAllEditors');
    fs.rmSync(path.join(root, 'till.pl'), { force: true });
    fs.rmSync(path.join(root, 'lib', 'Till'), { recursive: true, force: true });
    if (passed === this.test?.parent?.tests.length) {
      writeInstalledJourneyReceipt(identity, observations);
    }
  });

  for (const refusal of [
    {
      title: 'a name Perl does not allow',
      at: 'total_price {',
      newName: '9 lives',
      reason: /9 lives|not a valid|invalid/i,
    },
    {
      title: 'a name the package already uses',
      at: 'total_price {',
      newName: 'other_price',
      reason: /other_price/,
    },
    {
      title: 'a variable name already in use beside it',
      at: '$x + $y',
      newName: '$y',
      reason: /\$y/,
    },
    {
      title: 'something that is not a name',
      at: 'return $x',
      newName: 'give_back',
      reason: /return|cannot be renamed|can't be renamed|no .*symbol/i,
    },
  ]) {
    test(`refuses ${refusal.title} and says why`, async () => {
      let edit: vscode.WorkspaceEdit | undefined;
      let told = '';
      try {
        edit = await rename(library, positionIn(library, refusal.at, 1), refusal.newName);
      } catch (error: unknown) {
        told = error instanceof Error ? error.message : String(error);
      }
      assert.deepEqual(edit?.entries() ?? [], [], 'a refused rename must not offer edits');
      assert.deepEqual(await contents(), FILES, 'a refused rename must not change a file');
      assert.match(told, refusal.reason, 'the editor must say why the rename was refused');
      observations.push({ refused: refusal.title, new_name: refusal.newName, told });
    });
  }

  test('renames a function in every file that uses it and nothing else', async () => {
    const edit = await rename(library, positionIn(library, 'total_price {', 1), 'grand_total');
    assert.ok(edit, 'the rename must return an edit');
    const planned = edit
      .entries()
      .flatMap(([uri, edits]) => edits.map((change) => describeTarget(uri, change.range)))
      .sort();
    assert.ok(await vscode.workspace.applyEdit(edit));
    assert.deepEqual(await contents(), RENAMED);
    assert.deepEqual(planned, ['Sum.pm:4:4-15', 'Sum.pm:5:25-36', 'till.pl:6:17-28']);

    // Ask again: the new name must lead to the declaration, from the other file.
    const use = positionIn(script, 'grand_total', 'grand'.length);
    const target = (await definitionTargets(script.uri, use)).map((found) =>
      found.split(':', 2).join(':'),
    );
    assert.deepEqual(target, ['Sum.pm:4']);
    observations.push({ renamed: planned, requery: target });
  });
});
