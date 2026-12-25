import * as assert from 'assert';
import { randomUUID } from 'crypto';
import * as fs from 'fs';
import * as path from 'path';
import { isDeepStrictEqual } from 'util';
import * as vscode from 'vscode';
import {
  definitionTargets,
  delay,
  describeTarget,
  diagnosticSummaries,
  eventually,
  startInstalledExtension,
  writeInstalledJourneyReceipt,
} from './installedJourneySupport';
import { scanServerProcessIdentities, withTimeout, type ReceiptValue } from './journeySupport';
import { openInEditor } from './openInEditor';

/**
 * Installed `unicode_crlf_edit_save_requery` (#17126, #9388).
 *
 * Every queried symbol follows an emoji (two UTF-16 units, four UTF-8 bytes),
 * an accented letter and a combining mark on its own line, so counting bytes
 * or code points gives a different column. Each edit moves the answer, so an
 * answer for the earlier text can never match.
 */
const PREFIX = "my $face = '😀é e\u0301'; ";
const DECLARATION = `${PREFIX}my $count = 1;`;
const USE = "print '😀é e\u0301', $face, $count;";
const ORIGINAL = ['use strict;', 'use warnings;', 'use utf8;', '', DECLARATION, USE, ''];

suite('Installed Unicode and CRLF editing', function () {
  this.timeout(180_000);

  test('answers for the current text across edit, save, restart and reopen', async function () {
    const folder = vscode.workspace.workspaceFolders?.[0];
    assert.ok(folder, 'the journey requires a workspace folder');
    const name = `unicode_crlf_${randomUUID().slice(0, 8)}.pl`;
    const file = path.join(folder.uri.fsPath, name);
    const observations: ReceiptValue[] = [];
    const notAtOnce: string[] = [];
    fs.writeFileSync(file, ORIGINAL.join('\r\n'), { flag: 'wx' });

    try {
      let document = await openInEditor(file);
      const { uri } = document;
      assert.equal(document.eol, vscode.EndOfLine.CRLF, 'the fixture must open as CRLF');
      const { api, identity } = await startInstalledExtension(document);

      /** Range of `needle` on a line, in the editor's own UTF-16 coordinates. */
      const target = (line: number, needle: string): string => {
        const start = document.lineAt(line).text.lastIndexOf(needle);
        assert.notEqual(start, -1, `line ${line} must contain ${needle}`);
        return describeTarget(uri, new vscode.Range(line, start, line, start + needle.length));
      };
      const inside = (line: number, needle: string): vscode.Position =>
        new vscode.Position(line, document.lineAt(line).text.lastIndexOf(needle) + 2);
      const references = async (position: vscode.Position): Promise<string[]> =>
        (
          (await withTimeout(
            'references',
            vscode.commands.executeCommand<vscode.Location[]>(
              'vscode.executeReferenceProvider',
              uri,
              position,
            ),
            15_000,
          )) ?? []
        )
          .map((location) => describeTarget(location.uri, location.range))
          .sort();

      /**
       * The first answer, with no wait or retry, must be the current one. A
       * wrong first answer is collected rather than thrown, so one late answer
       * cannot hide what the later steps do; every collected answer fails the
       * journey at the end. An answer that never becomes current fails here.
       */
      const requireCurrent = async (
        phase: string,
        declaration: number,
        use: number,
        symbol: string,
      ): Promise<void> => {
        const position = inside(use, symbol);
        const requests: Array<[string, () => Promise<string[]>, string[]]> = [
          ['definition', () => definitionTargets(uri, position), [target(declaration, symbol)]],
          [
            'references',
            () => references(position),
            [target(declaration, symbol), target(use, symbol)].sort(),
          ],
        ];
        // Ask everything before waiting for anything, so each answer is a first one.
        const firsts = await Promise.all(requests.map(([, ask]) => ask()));
        for (const [index, [request, ask, expected]] of requests.entries()) {
          const first = firsts[index] ?? [];
          if (!isDeepStrictEqual(first, expected)) {
            notAtOnce.push(
              `${phase}: first ${request} was ${JSON.stringify(first)}, expected ${JSON.stringify(expected)}`,
            );
          }
          await eventually(`${phase}: ${request}`, ask, expected);
          observations.push({ phase, version: document.version, request, first, expected });
        }
      };
      const requireDiagnostics = async (phase: string, expected: string[]): Promise<void> => {
        await eventually(`${phase}: diagnostics`, () => diagnosticSummaries(uri), expected);
        observations.push({ phase, diagnostics: expected });
      };
      const applyEdit = async (edit: (change: vscode.WorkspaceEdit) => void): Promise<void> => {
        const change = new vscode.WorkspaceEdit();
        edit(change);
        assert.ok(await vscode.workspace.applyEdit(change), 'the editor rejected an edit');
      };
      const requireSaved = async (phase: string): Promise<void> => {
        const expected = document.getText();
        assert.ok(await document.save(), `${phase}: save failed`);
        assert.equal(document.isDirty, false, `${phase}: the document is still dirty`);
        assert.equal(document.getText(), expected, `${phase}: saving changed the text`);
        assert.ok(
          fs.readFileSync(file).equals(Buffer.from(expected, 'utf8')),
          `${phase}: the file on disk is not the exact UTF-8 text`,
        );
        assert.equal(
          expected.replaceAll('\r\n', '').search(/[\r\n]/),
          -1,
          `${phase}: a line ending is no longer CRLF`,
        );
      };

      await requireCurrent('opened', 4, 5, '$count');
      // Nothing to report looks the same as not checked yet, so it must last.
      for (let repeat = 0; repeat < 4; repeat += 1) {
        await requireDiagnostics('opened', []);
        await delay(500);
      }

      // Move the declaration down a line and right by an emoji, then ask at once.
      const before = await definitionTargets(uri, inside(5, '$count'));
      await applyEdit((change) => {
        change.insert(uri, new vscode.Position(4, 0), "# 😀 début\r\nmy $wave = '👋🏽'; ");
      });
      assert.ok(document.isDirty, 'the edit must be unsaved');
      await requireCurrent('edited, unsaved', 5, 6, '$count');
      assert.notDeepEqual(before, [target(5, '$count')], 'the edit must move the answer');
      await requireSaved('first save');
      await requireCurrent('saved', 5, 6, '$count');

      // Rename only the declaration: its old name no longer has one.
      const declared = document.lineAt(5).text.lastIndexOf('$count');
      const stale = target(5, '$count');
      await applyEdit((change) => {
        change.replace(uri, new vscode.Range(5, declared, 5, declared + '$count'.length), '$tally');
      });
      const orphan = await definitionTargets(uri, inside(6, '$count'));
      assert.ok(!orphan.includes(stale), `the removed declaration was still returned: ${stale}`);
      await eventually(
        'undeclared variable definition',
        () => definitionTargets(uri, inside(6, '$count')),
        [],
      );
      observations.push({ phase: 'declaration renamed', definition: orphan, rejected: stale });
      const undeclared = document.lineAt(6).text.lastIndexOf('$count');
      await eventually(
        'undeclared variable diagnostic',
        () =>
          diagnosticSummaries(uri).filter((entry) =>
            entry.endsWith(`@6:${undeclared}-${undeclared + 6}`),
          ).length,
        1,
      );
      observations.push({ phase: 'declaration renamed', diagnostics: diagnosticSummaries(uri) });

      await applyEdit((change) => {
        change.replace(uri, new vscode.Range(6, undeclared, 6, undeclared + 6), '$tally');
      });
      await requireCurrent('use renamed', 5, 6, '$tally');
      await requireSaved('second save');
      await requireCurrent('saved again', 5, 6, '$tally');
      await requireDiagnostics('saved again', ['PL102@5:3-8']);

      /** Hover, completion and outline must also use the current text. */
      const requireOtherAnswers = async (phase: string, use: number): Promise<void> => {
        const position = inside(use, '$tally');
        const hovers = await withTimeout(
          'hover',
          vscode.commands.executeCommand<vscode.Hover[]>(
            'vscode.executeHoverProvider',
            uri,
            position,
          ),
          15_000,
        );
        const hover = hovers
          .flatMap((entry) => entry.contents)
          .map((entry) => (typeof entry === 'string' ? entry : entry.value))
          .join('\n');
        assert.ok(hover.includes('$tally'), `${phase}: hover was ${JSON.stringify(hover)}`);
        const completion = await withTimeout(
          'completion',
          vscode.commands.executeCommand<vscode.CompletionList>(
            'vscode.executeCompletionItemProvider',
            uri,
            // Right after the sigil, where any name could follow.
            position.translate(0, -1),
          ),
          15_000,
        );
        const labels = completion.items.map((item) =>
          typeof item.label === 'string' ? item.label : item.label.label,
        );
        assert.ok(labels.includes('$tally'), `${phase}: completion was ${labels.join(', ')}`);
        assert.ok(!labels.includes('$count'), `${phase}: completion offered the old name`);
        // VS Code answers this from the same cached outline its Outline view shows.
        // Collected like a late answer, so that the edit after it is still checked.
        try {
          await eventually(
            `${phase}: document symbols`,
            async () => {
              const outline = await withTimeout(
                'document symbols',
                vscode.commands.executeCommand<vscode.DocumentSymbol[] | undefined>(
                  'vscode.executeDocumentSymbolProvider',
                  uri,
                ),
                15_000,
              );
              return (outline ?? []).map((entry) => `${entry.name}@${entry.range.start.line}`);
            },
            ['$wave', '$face', '$tally'].map((name) => `${name}@${use - 1}`),
            5_000,
          );
        } catch (error: unknown) {
          notAtOnce.push(error instanceof Error ? error.message : String(error));
          return;
        }
        observations.push({ phase, hover: true, completion: '$tally', symbols: true });
      };
      await requireOtherAnswers('saved again', 6);

      // Restart with unsaved text: the new server must get the editor's text,
      // not the file on disk, and must keep up with the next edit.
      await applyEdit((change) => change.insert(uri, new vscode.Position(4, 0), '# 😀 avant\r\n'));
      assert.ok(document.isDirty, 'the text must be unsaved at restart');
      const serverDirectory = path.dirname(String(identity.binary_resolution_path));
      const runningServer = async (): Promise<number> => {
        let servers: Awaited<ReturnType<typeof scanServerProcessIdentities>> = [];
        // The old process may need a moment to exit.
        await eventually(
          'one server process',
          async () => {
            servers = await scanServerProcessIdentities(serverDirectory);
            return servers.length;
          },
          1,
        );
        return servers[0]!.pid;
      };
      const oldServer = await runningServer();
      await withTimeout('restart', vscode.commands.executeCommand('perl-lsp.restart'), 90_000);
      await eventually(
        'server running after restart',
        () => api.getLanguageClientStartupMetrics().lifecycle_state,
        'running',
        90_000,
      );
      await api.waitForActiveDocumentReady(uri.toString(), 90_000);
      assert.notEqual(await runningServer(), oldServer, 'the restart kept the old server');
      assert.ok(document.isDirty, 'the restart must not save the text');
      await requireCurrent('restarted, unsaved', 6, 7, '$tally');
      await requireDiagnostics('restarted, unsaved', ['PL102@6:3-8']);
      await requireOtherAnswers('restarted, unsaved', 7);
      await applyEdit((change) => change.insert(uri, new vscode.Position(4, 0), '# 😀 après\r\n'));
      await requireCurrent('edited after restart', 7, 8, '$tally');
      await requireSaved('save after restart');

      await vscode.commands.executeCommand('workbench.action.closeActiveEditor');
      await eventually('document closed', () => document.isClosed, true);
      const saved = document.getText();
      document = await openInEditor(file);
      assert.equal(document.getText(), saved, 'reopening changed the text');
      await api.waitForActiveDocumentReady(uri.toString(), 90_000);
      await requireCurrent('reopened', 7, 8, '$tally');
      await requireDiagnostics('reopened', ['PL102@7:3-8']);

      assert.deepEqual(notAtOnce, [], 'some answers were late or never became current');
      writeInstalledJourneyReceipt(identity, observations);
    } finally {
      await vscode.commands.executeCommand('workbench.action.revertAndCloseActiveEditor');
      fs.rmSync(file, { force: true });
    }
  });
});
