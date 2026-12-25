import * as assert from 'assert';
import { randomUUID } from 'crypto';
import * as fs from 'fs';
import * as path from 'path';
import * as vscode from 'vscode';
import {
  definitionTargets,
  delay,
  eventually,
  startInstalledExtension,
  writeInstalledJourneyReceipt,
} from './installedJourneySupport';
import { withTimeout, type ReceiptValue } from './journeySupport';
import { openInEditor } from './openInEditor';

/**
 * Installed `file_create_rename_delete` (#17126, #4346): a module is created,
 * renamed and deleted, first by another program on disk and then through the
 * editor. After each step the old answer must be gone and must stay gone.
 */
suite('Installed module create, rename and delete', function () {
  this.timeout(240_000);
  const routes = ['disk', 'editor'] as const;
  const observations: ReceiptValue[] = [];
  const completed: string[] = [];

  for (const route of routes) {
    test(`follows a module through the ${route}`, async function () {
      const folder = vscode.workspace.workspaceFolders?.[0];
      assert.ok(folder, 'the journey requires a workspace folder');
      const root = folder.uri.fsPath;
      const id = randomUUID().slice(0, 8);
      const label = route === 'editor' ? 'Editor' : 'Disk';
      const before = `Journey${label}${id}Before`;
      const after = `Journey${label}${id}After`;
      const symbol = `journey_${route}_${id}`;
      // One new directory, not a nested pair: the editor's own file watcher can
      // miss a directory created inside another brand-new one.
      const moduleDirectory = path.join(root, `modules_${route}_${id}`);
      const beforeUri = vscode.Uri.file(path.join(moduleDirectory, `${before}.pm`));
      const afterUri = vscode.Uri.file(path.join(moduleDirectory, `${after}.pm`));
      const caller = path.join(root, `caller_${route}_${id}.pl`);
      const moduleText = (name: string): string =>
        [
          'package ' + name + ';',
          'use strict;',
          'use warnings;',
          '',
          `sub ${symbol} { return 1 }`,
          '',
          '1;',
          '',
        ].join('\n');
      const callerText = (name: string): string =>
        ['use strict;', 'use warnings;', `use ${name};`, '', `${name}::${symbol}();`, ''].join(
          '\n',
        );
      // This check is about which file answers, so a target is its file and line.
      const target = (uri: vscode.Uri): string => `${path.basename(uri.fsPath)}:4`;

      fs.mkdirSync(moduleDirectory);
      fs.writeFileSync(caller, callerText(before), { flag: 'wx' });
      try {
        const document = await openInEditor(caller);
        const { identity } = await startInstalledExtension(document);
        const observe = async (): Promise<{ definition: string[]; symbols: string[] }> => {
          const call = document.lineAt(4).text.indexOf(symbol);
          const symbols = await withTimeout(
            'workspace symbols',
            vscode.commands.executeCommand<vscode.SymbolInformation[]>(
              'vscode.executeWorkspaceSymbolProvider',
              symbol,
            ),
            15_000,
          );
          return {
            definition: (
              await definitionTargets(document.uri, new vscode.Position(4, call + 1))
            ).map((entry) => entry.split(':').slice(0, 2).join(':')),
            symbols: (symbols ?? [])
              .map((entry) => path.basename(entry.location.uri.fsPath))
              .sort(),
          };
        };
        const requireSettled = async (
          phase: string,
          definition: string[],
          symbols: string[],
        ): Promise<void> => {
          const settledMs = await eventually(phase, observe, { definition, symbols });
          // Late watcher batches must not bring an old answer back.
          for (let repeat = 0; repeat < 4; repeat += 1) {
            await delay(500);
            assert.deepEqual(await observe(), { definition, symbols }, `${phase}: answer changed`);
          }
          observations.push({ route, phase, definition, symbols, settled_ms: settledMs });
        };
        const applyEdit = async (edit: (change: vscode.WorkspaceEdit) => void): Promise<void> => {
          const change = new vscode.WorkspaceEdit();
          edit(change);
          assert.ok(await vscode.workspace.applyEdit(change), 'the editor rejected a file change');
        };

        await requireSettled('before create', [], []);

        if (route === 'editor') {
          await applyEdit((change) =>
            change.createFile(beforeUri, { contents: Buffer.from(moduleText(before)) }),
          );
        } else {
          fs.writeFileSync(beforeUri.fsPath, moduleText(before), { flag: 'wx' });
        }
        await requireSettled('created', [target(beforeUri)], [`${before}.pm`]);

        if (route === 'editor') {
          await applyEdit((change) => change.renameFile(beforeUri, afterUri));
          // The rename also updates the package and the caller, as unsaved edits.
          const module = (): vscode.TextDocument | undefined =>
            vscode.workspace.textDocuments.find((open) => open.uri.fsPath === afterUri.fsPath);
          await eventually(
            'caller and package updated',
            () => [document.getText(), module()?.getText()],
            [callerText(after), moduleText(after)],
          );
          for (const edited of [document, module()]) {
            assert.ok(await edited?.save(), 'a file changed by the rename did not save');
          }
          assert.equal(fs.readFileSync(afterUri.fsPath, 'utf8'), moduleText(after));
        } else {
          fs.renameSync(beforeUri.fsPath, afterUri.fsPath);
          fs.writeFileSync(afterUri.fsPath, moduleText(after));
          await requireSettled('renamed, caller unchanged', [], [`${after}.pm`]);
          await applyEdit((change) =>
            change.replace(
              document.uri,
              new vscode.Range(0, 0, document.lineCount, 0),
              callerText(after),
            ),
          );
        }
        assert.equal(fs.existsSync(beforeUri.fsPath), false, 'the old file still exists');
        await requireSettled('renamed', [target(afterUri)], [`${after}.pm`]);

        if (route === 'editor') {
          await applyEdit((change) => change.deleteFile(afterUri));
        } else {
          fs.rmSync(afterUri.fsPath);
        }
        assert.equal(fs.existsSync(afterUri.fsPath), false, 'the deleted file still exists');
        await requireSettled('deleted', [], []);
        completed.push(route);
        if (completed.length === routes.length) {
          writeInstalledJourneyReceipt(identity, observations);
        }
      } finally {
        await vscode.commands.executeCommand('workbench.action.revertAndCloseActiveEditor');
        fs.rmSync(caller, { force: true });
        fs.rmSync(moduleDirectory, { recursive: true, force: true });
      }
    });
  }
});
