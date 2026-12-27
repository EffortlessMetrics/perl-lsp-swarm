import * as assert from 'assert';
import * as fs from 'fs';
import * as path from 'path';
import * as vscode from 'vscode';
import {
  activateInstalledExtension,
  focusDocument,
  openWithPackagedServer,
  waitUntil,
  workspaceRoot,
  writeCheckReceipt,
  type InstalledExtension,
} from './installedCheckSupport';
import { pathsEquivalent, withTimeout, type ReceiptValue } from './journeySupport';

/**
 * `result_state_distinctions` (#17126): exact, truly empty, not ready, fallback, unsupported,
 * refused and failed requests must stay distinguishable on the user-visible path (#4346).
 *
 * Each test makes one real request, checks what came back, and then checks what the user can be
 * told about it: the message the editor shows, plus the explanation from `Perl: Explain Provider
 * Result`. The wording is not fixed here. Each state must name itself and differ from the other six,
 * and the not-ready, empty and fallback states must not claim the confidence of an exact answer.
 */

const SOURCE = [
  'use strict;',
  'use warnings;',
  "use lib 'result_states_lib';",
  'use ResultStates::Math;',
  '',
  'my $value = 42;',
  'print $value;',
  '',
  'my $sum = ResultStates::Math::total($value);',
  'print missing_helper($sum);',
  '',
  'sub local_helper { return 1 }',
  'local_helper();',
  'local_helper();',
  '',
].join('\n');

const MODULE = [
  'package ResultStates::Math;',
  'use strict;',
  'use warnings;',
  '',
  'sub total { my ($x) = @_; return $x; }',
  '',
  '1;',
  '',
].join('\n');

/**
 * Enough code that a request sent as soon as the server runs arrives during indexing, but well
 * under what the server's ten-second scan budget covers.
 */
const FILLER_MODULES = 1500;
const FILLER_SUBS = 20;

const STATES = [
  'not_ready',
  'exact',
  'empty',
  'fallback',
  'unsupported',
  'refused',
  'error',
] as const;
type ResultState = (typeof STATES)[number];
type Provider = 'goto_definition' | 'references' | 'rename';

interface Told {
  /** What the editor or command says by itself. Empty when it says nothing. */
  readonly editor: string;
  /** What `Perl: Explain Provider Result` says afterwards. */
  readonly explanation: string;
}

interface DecisionReceipt {
  readonly user_message?: string;
}

interface SafeDeleteResult {
  readonly decision?: string;
  readonly user_message?: string;
}

function writeFillerModules(library: string): void {
  for (let index = 0; index < FILLER_MODULES; index += 1) {
    const group = `G${String(index % 50)}`;
    const directory = path.join(library, 'ResultStates', group);
    if (index < 50) fs.mkdirSync(directory, { recursive: true });
    const lines = [`package ResultStates::${group}::M${index};`, 'use strict;', 'use warnings;'];
    for (let sub = 0; sub < FILLER_SUBS; sub += 1) {
      lines.push(
        `sub routine_${index}_${sub} { my ($self, $x) = @_; my $y = $x + ${sub}; return $y; }`,
      );
    }
    fs.writeFileSync(path.join(directory, `M${index}.pm`), `${lines.join('\n')}\n1;\n`);
  }
}

suite('Installed result states', function () {
  this.timeout(300_000);
  const checks = this.tests;

  const observations: Record<string, ReceiptValue> = {};
  const told = new Map<ResultState, Told>();
  const source = path.join(workspaceRoot(), 'result_states.pl');
  const library = path.join(workspaceRoot(), 'result_states_lib');
  const mathModule = path.join(library, 'ResultStates', 'Math.pm');
  let installed: InstalledExtension;
  let document: vscode.TextDocument;

  function positionOf(text: string, offset = 1): vscode.Position {
    const index = SOURCE.indexOf(text);
    assert.notEqual(index, -1, `fixture must contain ${text}`);
    return document.positionAt(index + offset);
  }

  /** The text a user gets from `Perl: Explain Provider Result`, without opening its popup. */
  async function explanation(provider: Provider): Promise<string> {
    const clipboard = await vscode.env.clipboard.readText();
    try {
      await withTimeout(
        `${provider} explanation`,
        vscode.commands.executeCommand('perl-lsp.copyProviderDecisionReceipt', provider),
        30_000,
      );
      const receipt = JSON.parse(await vscode.env.clipboard.readText()) as DecisionReceipt;
      assert.ok(receipt.user_message, `${provider} must have an explanation`);
      return receipt.user_message;
    } finally {
      await vscode.env.clipboard.writeText(clipboard);
    }
  }

  async function locations(
    command: 'vscode.executeDefinitionProvider' | 'vscode.executeReferenceProvider',
    position: vscode.Position,
  ): Promise<{ file: string; line: number }[]> {
    const found = await withTimeout(
      command,
      vscode.commands.executeCommand<(vscode.Location | vscode.LocationLink)[]>(
        command,
        document.uri,
        position,
      ),
      60_000,
    );
    return found.map((entry) =>
      'targetUri' in entry
        ? {
            file: entry.targetUri.fsPath,
            line: (entry.targetSelectionRange ?? entry.targetRange).start.line + 1,
          }
        : { file: entry.uri.fsPath, line: entry.range.start.line + 1 },
    );
  }

  /** Ask for a rename that must not succeed, and return what the editor says about it. */
  async function rejectedRename(position: vscode.Position, newName: string): Promise<string> {
    let edit: vscode.WorkspaceEdit | undefined;
    try {
      edit = await withTimeout(
        'rename',
        vscode.commands.executeCommand<vscode.WorkspaceEdit>(
          'vscode.executeDocumentRenameProvider',
          document.uri,
          position,
          newName,
        ),
        60_000,
      );
    } catch (error) {
      return error instanceof Error ? error.message : String(error);
    }
    assert.equal(edit?.size ?? 0, 0, 'this rename must not produce edits');
    return '';
  }

  function record(state: ResultState, result: ReceiptValue, seen: Told): string {
    told.set(state, seen);
    observations[state] = { result, told: seen };
    return `${seen.editor}\n${seen.explanation}`;
  }

  suiteSetup(async () => {
    fs.mkdirSync(path.dirname(mathModule), { recursive: true });
    fs.writeFileSync(mathModule, MODULE);
    fs.writeFileSync(source, SOURCE);
    writeFillerModules(library);
    installed = await activateInstalledExtension();
    document = await openWithPackagedServer(installed, source);
  });

  suiteTeardown(async () => {
    try {
      if (installed) {
        writeCheckReceipt(
          'result_state_distinctions',
          installed,
          checks.every((check) => check.state === 'passed') ? 'completed' : 'failed',
          observations,
        );
      }
    } finally {
      await vscode.commands.executeCommand('workbench.action.closeAllEditors');
      fs.rmSync(source, { force: true });
      fs.rmSync(library, { recursive: true, force: true });
    }
  });

  // Must stay first: every other state needs a finished index. `missing_helper` is declared
  // nowhere, but the server cannot know that yet. The `empty` test asks the same question later.
  test('not ready: a request during indexing says that the index is not finished', async () => {
    const before = installed.api.getActiveDocumentReadiness();
    const found = await locations('vscode.executeDefinitionProvider', positionOf('missing_helper'));
    const text = record(
      'not_ready',
      { before, found },
      { editor: '', explanation: await explanation('goto_definition') },
    );
    const after = installed.api.getActiveDocumentReadiness();
    assert.ok(
      !before.fullyReady && !after.fullyReady,
      `fixture must be observed during indexing: ${JSON.stringify({ before, after })}`,
    );
    assert.deepEqual(found, []);
    assert.match(text, /not (yet )?(ready|complete|finished)|still|in progress|building/i);
    assert.doesNotMatch(text, /freshness: fresh|high-confidence|confidence: high/i);
  });

  test('exact: a definition answer goes to the declaration and says that it answered', async () => {
    await waitUntil(
      'a finished index',
      180_000,
      () => installed.api.getActiveDocumentReadiness().fullyReady,
    );
    const found = await locations('vscode.executeDefinitionProvider', positionOf('total('));
    const text = record(
      'exact',
      { found },
      {
        editor: '',
        explanation: await explanation('goto_definition'),
      },
    );
    const [target] = found;
    assert.ok(target && found.length === 1, JSON.stringify(found));
    assert.ok(pathsEquivalent(target.file, mathModule), JSON.stringify(found));
    assert.equal(target.line, 5);
    assert.match(text, /answered|found/i);
    assert.doesNotMatch(text, /not (answered|found)|\bno (result|definition|match|target)/i);
  });

  test('empty: a definition with no target says that nothing was found', async () => {
    const found = await locations('vscode.executeDefinitionProvider', positionOf('missing_helper'));
    const text = record(
      'empty',
      { found },
      {
        editor: '',
        explanation: await explanation('goto_definition'),
      },
    );
    assert.deepEqual(found, []);
    assert.match(text, /\bno (result|definition|match|target)|nothing|not found|empty/i);
    assert.doesNotMatch(text, /definition answered|high-confidence|confidence: high/i);
  });

  test('fallback: references found by text search are not presented as exact', async () => {
    const found = await locations('vscode.executeReferenceProvider', positionOf('missing_helper'));
    const text = record(
      'fallback',
      { found },
      {
        editor: '',
        explanation: await explanation('references'),
      },
    );
    assert.deepEqual(
      found.map((entry) => entry.line),
      [10],
      JSON.stringify(found),
    );
    assert.match(text, /fallback|fell back|text (search|scan|match)|limited/i);
    assert.doesNotMatch(text, /source-backed|high-confidence|confidence: high/i);
  });

  test('unsupported: a package name says that it cannot be renamed', async () => {
    const editor = await rejectedRename(positionOf('ResultStates::Math;'), 'Renamed');
    const text = record('unsupported', {}, { editor, explanation: await explanation('rename') });
    assert.equal(document.getText(), SOURCE);
    assert.match(text, /can(no|')t be renamed|not supported|unsupported/i);
  });

  test('refused: deleting a used subroutine names the reason and changes nothing', async () => {
    await focusDocument(document);
    const result = await withTimeout(
      'safe delete',
      vscode.commands.executeCommand<SafeDeleteResult>('perl.previewSafeDelete', {
        textDocument: { uri: document.uri.toString() },
        position: positionOf('local_helper'),
      }),
      60_000,
    );
    const text = record('refused', result as ReceiptValue, {
      editor: result.user_message ?? '',
      explanation: '',
    });
    assert.equal(result.decision, 'blocked', JSON.stringify(result));
    assert.match(text, /refused/i);
    assert.match(text, /local_helper.*2 reference/is);
    assert.equal(document.getText(), SOURCE);
  });

  test('error: an invalid new name is reported with its reason', async () => {
    const editor = await rejectedRename(positionOf('$value = 42'), '1 bad');
    const text = record('error', {}, { editor, explanation: await explanation('rename') });
    assert.equal(document.getText(), SOURCE);
    assert.match(text, /invalid|not a valid/i);
  });

  test('no two states tell the user the same thing', () => {
    assert.deepEqual([...told.keys()].sort(), [...STATES].sort());
    const states = new Map<string, ResultState[]>();
    for (const [state, seen] of told) {
      const text = JSON.stringify(seen);
      states.set(text, [...(states.get(text) ?? []), state]);
    }
    const shared = [...states.values()].filter((group) => group.length > 1);
    assert.deepEqual(shared, [], 'these states read the same to a user');
  });
});
