import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import { execFileSync } from 'child_process';

type RegisteredJourney = () => Promise<void>;

interface Harness {
  journey: RegisteredJourney;
  calls: string[];
  firstProviderCall: Promise<void>;
  readinessEntered: Promise<void>;
  readinessArguments: Array<{ uri: string; timeoutMs?: number }>;
  activeDiagnosticListeners: () => number;
  stopCalls: () => number;
  receiptDirectory: string;
  cleanup: () => void;
}

type ProviderAnswerControl =
  | 'empty'
  | 'missing'
  | 'wrong_subject'
  | 'wrong_sigil'
  | 'wrong_range'
  | 'wrong_selection'
  | 'wrong_kind'
  | 'wrong_uri'
  | 'unexpected_children'
  | 'malformed'
  | 'duplicate'
  | 'missing_use'
  | 'extra'
  | 'reversed';

interface ProviderAnswerControls {
  hover?: ProviderAnswerControl;
  references?: ProviderAnswerControl;
  symbols?: ProviderAnswerControl;
}

function mockJourneySupportPath(
  directory: string,
  receiptDirectory: string,
  actualSupportPath: string,
): string {
  const mockPath = path.join(directory, 'journeySupport.mock.js');
  fs.writeFileSync(
    mockPath,
    `
const vscode = require('vscode');
const actual = require(${JSON.stringify(actualSupportPath)});
module.exports = {
  ...actual,
  assertProviderSucceeded: () => {},
  bundledBinaryPath: (extensionPath) => require('node:path').join(extensionPath, 'bin', 'win32-x64', 'perllsp.exe'),
  bundledServerVersion: async () => ({ status: 'ok', version: '0.17.0', stdout: '0.17.0', stderr: '', outcome: 'completed', output_truncated: false, termination_confirmed: true }),
  pathsEquivalent: () => true,
  platformLabel: () => 'windows',
  providerPosition: () => ({ line: 3, character: 3 }),
  providerResult: async (label, command, ...args) => {
    const result = await vscode.commands.executeCommand(command, ...args);
    return { status: 'ok', label, item_count: Array.isArray(result) ? result.length : 0 };
  },
  receiptsDir: () => ${JSON.stringify(receiptDirectory)},
  sha256: () => 'a'.repeat(64),
  waitForStartupMetrics: async () => ({
    lifecycle_state: 'running',
    binary_resolution_source: 'bundled',
    binary_resolution_status: 'ok',
    binary_resolution_path: 'C:/extension/bin/win32-x64/perllsp.exe',
    server_start_status: 'ok',
    initialize_status: 'ok',
    server_version: '0.17.0',
  }),
};
`,
    'utf8',
  );
  return mockPath;
}

function fakeVscode(
  extensionPath: string,
  workspacePath: string,
  readiness: Promise<void>,
  calls: string[],
  firstProviderCall: () => void,
  readinessEntered: () => void,
  readinessArguments: Array<{ uri: string; timeoutMs?: number }>,
  exposeReadiness: boolean,
  generationStartDelayMs: number,
  initialGeneration: number,
  rejectDiagnosticEdit: boolean,
  providerControls: ProviderAnswerControls,
): Record<string, unknown> {
  let generation = initialGeneration;
  let stopCallCount = 0;
  let diagnosticPath: string | undefined;
  let diagnosticEdited = false;
  const diagnosticHandlers = new Set<(event: { uris: readonly unknown[] }) => void>();
  let documentText = '\n\n\nmy $value = 42;\nprint $value;\n';
  const document = {
    uri: {
      fsPath: undefined as string | undefined,
      toString: () => 'file:///workspace/packaged_daily_driver.pl',
    },
    get lineCount(): number {
      return documentText.split('\n').length;
    },
    getText: () => documentText,
    positionAt: (offset: number) => {
      const prefix = documentText.slice(0, offset).split('\n');
      return { line: prefix.length - 1, character: prefix[prefix.length - 1]?.length ?? 0 };
    },
  };
  const diagnosticDocument = {
    uri: { fsPath: '', toString: () => `file://${diagnosticDocument.uri.fsPath}` },
    version: 1,
    lineCount: 3,
  };
  const strictDiagnostic = {
    code: 'PL100',
    source: 'perl-lsp',
    message: "Consider adding 'use strict;'",
    range: { start: { line: 0, character: 0 }, end: { line: 0, character: 0 } },
  };
  const freshDiagnostic = {
    code: 'PL102',
    source: 'perl-lsp',
    message: 'Unused variable $fresh_unused',
    range: { start: { line: 1, character: 4 }, end: { line: 1, character: 17 } },
  };
  const sameDocumentUri = (
    uri: { fsPath?: string; toString?: () => string } | undefined,
  ): boolean =>
    uri?.fsPath === document.uri.fsPath && uri?.toString?.() === document.uri.toString();
  const settings: Record<string, unknown> = {};
  const configuration = {
    inspect: (key: string) => ({
      globalValue: settings[key],
      workspaceValue: settings[`ws:${key}`],
    }),
    get: (key: string, defaultValue?: unknown) =>
      settings[`ws:${key}`] ?? settings[key] ?? defaultValue,
    update: async (key: string, value: unknown, target?: number) => {
      if (target === 1) {
        if (value === undefined) {
          delete settings[key];
        } else {
          settings[key] = value;
        }
        return;
      }
      const workspaceKey = `ws:${key}`;
      if (value === undefined) {
        delete settings[workspaceKey];
      } else {
        settings[workspaceKey] = value;
      }
    },
  };
  let activeEditor: { document: { getText: () => string } } | undefined;
  const renderCoexistenceReport = (): string => {
    const engine = configuration.get('critic.engine');
    if (engine === 'legacy') {
      return [
        '# Perl LSP coexistence status',
        '',
        '## legacy_first_party_critic_setting_active',
        '',
        '- Scope: user',
      ].join('\n');
    }
    return [
      '# Perl LSP coexistence status',
      '',
      'No conflicts detected among the facts this product can observe.',
    ].join('\n');
  };
  const extensionApi = {
    getLanguageClientStartupMetrics: () => ({
      lifecycle_state: 'running',
      binary_resolution_source: 'bundled',
      binary_resolution_status: 'ok',
      binary_resolution_path: 'C:/extension/bin/win32-x64/perllsp.exe',
      server_start_status: 'ok',
      initialize_status: 'ok',
      server_version: '0.17.0',
    }),
    getActiveDocumentReadiness: () => ({
      generation,
      indexState: 'building',
      fullyReady: false,
    }),
    waitForActiveDocumentReady: async (uri: string, timeoutMs?: number) => {
      readinessArguments.push(timeoutMs === undefined ? { uri } : { uri, timeoutMs });
      readinessEntered();
      if (generation === 0) {
        throw new Error('readiness waiter was registered before startup generation');
      }
      return await readiness;
    },
    stop: async () => {
      stopCallCount += 1;
    },
  };
  if (!exposeReadiness) {
    delete (extensionApi as { waitForActiveDocumentReady?: unknown }).waitForActiveDocumentReady;
  }
  class WorkspaceEdit {
    deletePath: string | undefined;
    readonly inserted: Array<{
      uri: { toString: () => string };
      position: { line: number; character: number };
      newText: string;
    }> = [];
    readonly textEdits: Array<{
      range: {
        start: { line: number; character: number };
        end: { line: number; character: number };
      };
      newText: string;
    }> = [];

    insert(
      uri: { toString: () => string },
      position: { line: number; character: number },
      newText: string,
    ): void {
      this.inserted.push({ uri, position, newText });
    }

    set(
      _uri: unknown,
      edits: Array<{
        range: {
          start: { line: number; character: number };
          end: { line: number; character: number };
        };
        newText: string;
      }>,
    ): void {
      this.textEdits.push(...edits);
    }

    deleteFile(uri: { fsPath: string }): void {
      this.deletePath = uri.fsPath;
    }

    entries(): Array<[unknown, unknown]> {
      return this.textEdits.length > 0 ? [[document.uri, this.textEdits]] : [];
    }
  }
  class Position {
    constructor(
      readonly line: number,
      readonly character: number,
    ) {}
  }
  class Location {
    constructor(
      readonly uri: typeof document.uri,
      readonly range: {
        start: { line: number; character: number };
        end: { line: number; character: number };
      },
    ) {}
  }
  return {
    activeDiagnosticListeners: () => diagnosticHandlers.size,
    stopCalls: () => stopCallCount,
    ConfigurationTarget: { Global: 1 },
    SymbolKind: { Variable: 12, Function: 11 },
    WorkspaceEdit,
    Position,
    Location,
    // The packaged journey (`packagedBundleJourney.test.ts`) reaches for
    // `vscode.Uri.file(...)` from its cleanup path (#15558, #15572). The local
    // double must keep the `Uri` surface in lock-step with the shared mock
    // (`src/test/__mocks__/vscode.ts`); otherwise a future journey change can
    // silently outrun the registration test's double again.
    Uri: {
      parse: (value: string) => ({ toString: () => value, fsPath: value }),
      file: (fsPath: string) => ({
        fsPath,
        toString: () => `file://${fsPath}`,
        scheme: 'file',
      }),
    },
    workspace: {
      workspaceFolders: [{ uri: { fsPath: workspacePath } }],
      getConfiguration: () => configuration,
      openTextDocument: async (filePath: string | { content?: string; language?: string }) => {
        if (typeof filePath !== 'string') {
          const content = filePath.content ?? '';
          return {
            getText: () => content,
            uri: { fsPath: 'coexistence-report.md', toString: () => 'untitled:coexistence-report' },
          };
        }
        if (path.basename(filePath).startsWith('packaged_diagnostic_')) {
          diagnosticPath = filePath;
          diagnosticDocument.uri.fsPath = filePath;
          return diagnosticDocument;
        }
        document.uri.fsPath = filePath;
        documentText = fs.readFileSync(filePath, 'utf8');
        if (generation === 0) {
          setTimeout(() => {
            generation = 1;
          }, generationStartDelayMs);
        }
        return document;
      },
      applyEdit: async (edit?: WorkspaceEdit) => {
        if (edit?.deletePath) {
          if (!edit.deletePath.startsWith(`${workspacePath}${path.sep}`)) {
            return false;
          }
          if (!fs.existsSync(edit.deletePath)) return false;
          fs.rmSync(edit.deletePath, { force: true });
        }
        for (const textEdit of edit?.textEdits ?? []) {
          const lines = documentText.split('\n');
          const line = lines[textEdit.range.start.line];
          if (line === undefined) return false;
          const start = textEdit.range.start.character;
          const end = textEdit.range.end.character;
          if (start < 0 || end < start || end > line.length) return false;
          lines[textEdit.range.start.line] =
            line.slice(0, start) + textEdit.newText + line.slice(end);
          documentText = lines.join('\n');
        }
        for (const inserted of edit?.inserted ?? []) {
          if (
            diagnosticPath &&
            inserted.uri.toString() === diagnosticDocument.uri.toString() &&
            inserted.position.line === diagnosticDocument.lineCount &&
            inserted.position.character === 0 &&
            inserted.newText === '# probe\n'
          ) {
            diagnosticDocument.version += 1;
            // A versioned edit produces a fresh publication in the real
            // journey; the double must fire the same required change event
            // the installed server emits for the probed version.
            for (const handler of diagnosticHandlers) {
              handler({ uris: [diagnosticDocument.uri] });
            }
            continue;
          }
          if (
            diagnosticPath &&
            inserted.uri.toString() === diagnosticDocument.uri.toString() &&
            inserted.position.line === 0 &&
            inserted.position.character === 0
          ) {
            if (rejectDiagnosticEdit) return false;
            diagnosticDocument.version += 1;
            diagnosticEdited = true;
            for (const handler of diagnosticHandlers) {
              handler({ uris: [diagnosticDocument.uri] });
            }
            continue;
          }
          if (
            !sameDocumentUri(inserted.uri) ||
            inserted.position.line !== document.lineCount ||
            inserted.position.character !== 0
          ) {
            return false;
          }
          documentText += inserted.newText;
        }
        return true;
      },
      isTrusted: true,
    },
    window: {
      get activeTextEditor() {
        return activeEditor;
      },
      showTextDocument: async (opened: { getText: () => string }) => {
        activeEditor = { document: opened };
        return opened;
      },
    },
    extensions: {
      getExtension: () => ({
        id: 'EffortlessMetrics.perl-lsp-rs',
        extensionPath,
        packageJSON: {
          version: '0.17.0',
          contributes: {
            configuration: [
              {
                properties: {
                  'perl-lsp.autoDownload': {},
                  'perl-lsp.serverPath': {},
                  'perl-lsp.critic.enabled': {},
                  'perl-lsp.critic.engine': {},
                },
              },
            ],
          },
        },
        activate: async () => extensionApi,
      }),
    },
    commands: {
      executeCommand: async (command: string, ...args: unknown[]) => {
        if (command === 'workbench.action.revertAndCloseActiveEditor') return undefined;
        if (command === 'perl-lsp.showCoexistenceStatus') {
          calls.push(command);
          const report = renderCoexistenceReport();
          activeEditor = {
            document: {
              getText: () => report,
            },
          };
          return undefined;
        }
        calls.push(command);
        firstProviderCall();
        if (command === 'vscode.executeDocumentRenameProvider') {
          const [uri, position, newName] = args as [
            { toString?: () => string },
            { line?: number; character?: number },
            string,
          ];
          if (
            !sameDocumentUri(uri) ||
            position?.line !== 3 ||
            position?.character !== 3 ||
            newName !== 'renamed_value'
          ) {
            return undefined;
          }
          return {
            entries: () => [
              [
                document.uri,
                [
                  {
                    range: { start: { line: 3, character: 3 }, end: { line: 3, character: 9 } },
                    newText: '$renamed_value',
                  },
                  {
                    range: { start: { line: 4, character: 6 }, end: { line: 4, character: 12 } },
                    newText: '$renamed_value',
                  },
                ],
              ],
            ],
          };
        }
        if (command === 'vscode.executeCompletionItemProvider') {
          return { items: [{ label: '$value' }] };
        }
        if (command === 'vscode.executeDefinitionProvider') {
          return [
            new Location(document.uri, {
              start: { line: 3, character: 3 },
              end: { line: 3, character: 9 },
            }),
          ];
        }
        if (command === 'vscode.executeHoverProvider') {
          const [uri, position] = args as [
            { toString?: () => string },
            { line?: number; character?: number },
          ];
          if (!sameDocumentUri(uri) || position?.line !== 3 || position?.character !== 3) {
            throw new Error('hover must query the fixture declaration at 3:3');
          }
          const control = providerControls.hover;
          if (control === 'empty') return [];
          if (control === 'missing') return undefined;
          const symbol =
            control === 'wrong_subject'
              ? '$value_other'
              : control === 'wrong_sigil'
                ? '$$value'
                : '$value';
          return [
            {
              contents: [
                { value: control === 'malformed' ? 17 : `**Scalar Variable**\n\n\`${symbol}\`` },
              ],
              ...(control === 'wrong_range'
                ? { range: { start: { line: 0, character: 0 }, end: { line: 0, character: 3 } } }
                : {}),
            },
          ];
        }
        if (command === 'vscode.executeReferenceProvider') {
          const [queryUri, position] = args as [
            { toString?: () => string },
            { line?: number; character?: number },
          ];
          if (!sameDocumentUri(queryUri) || position?.line !== 3 || position?.character !== 3) {
            throw new Error('references must query the fixture declaration at 3:3');
          }
          const control = providerControls.references;
          if (control === 'empty') return [];
          if (control === 'missing') return null;
          const uri =
            control === 'wrong_subject'
              ? { ...document.uri, toString: () => 'file:///workspace/unrelated.pl' }
              : document.uri;
          const declaration = new Location(uri, {
            start: { line: 3, character: 3 },
            end: { line: control === 'wrong_range' ? 4 : 3, character: 9 },
          });
          const use = new Location(document.uri, {
            start: { line: 4, character: 6 },
            end: { line: 4, character: 12 },
          });
          if (control === 'duplicate') return [declaration, declaration];
          if (control === 'missing_use') return [declaration];
          if (control === 'extra') return [declaration, use, use];
          if (control === 'reversed') return [use, declaration];
          return [declaration, use];
        }
        if (command === 'vscode.executeDocumentSymbolProvider') {
          if (!sameDocumentUri(args[0] as Parameters<typeof sameDocumentUri>[0])) {
            throw new Error('symbols must query the owned daily-driver fixture');
          }
          const control = providerControls.symbols;
          if (control === 'empty') return [];
          if (control === 'missing') return undefined;
          const range = {
            start: { line: 3, character: 3 },
            end: { line: control === 'wrong_range' ? 4 : 3, character: 9 },
          };
          const symbol = {
            name: control === 'wrong_subject' ? '$unrelated' : '$value',
            kind: control === 'wrong_kind' ? 11 : 12,
            range: control === 'malformed' ? null : range,
            selectionRange: {
              start: { line: 3, character: control === 'wrong_selection' ? 3 : 4 },
              end: { line: 3, character: 9 },
            },
            children: control === 'unexpected_children' ? [{ name: '$nested' }] : [],
            location: new Location(
              control === 'wrong_uri'
                ? { ...document.uri, toString: () => 'file:///workspace/unrelated.pl' }
                : document.uri,
              range,
            ),
          };
          return control === 'extra' ? [symbol, { ...symbol, name: '$extra' }] : [symbol];
        }
        return [];
      },
    },
    languages: {
      getDiagnostics: (uri: { fsPath?: string }) =>
        uri.fsPath === diagnosticPath
          ? diagnosticEdited
            ? [freshDiagnostic]
            : [strictDiagnostic]
          : [],
      onDidChangeDiagnostics: (handler: (event: { uris: readonly unknown[] }) => void) => {
        diagnosticHandlers.add(handler);
        return { dispose: () => diagnosticHandlers.delete(handler) };
      },
    },
  };
}

function loadRegisteredJourney(
  source: string,
  harness: { calls: string[]; receiptDirectory: string; vscode: Record<string, unknown> },
): RegisteredJourney {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-4346-registered-'));
  const sourceRoot = path.join(directory, 'src');
  const sourcePath = path.join(sourceRoot, 'test', 'published', 'packagedBundleJourney.test.ts');
  const supportSourcePath = path.join(sourceRoot, 'test', 'published', 'journeySupport.ts');
  const suspensionSourcePath = path.join(
    sourceRoot,
    'test',
    'published',
    'windowsOwnedSuspension.ts',
  );
  const serverVersionSourcePath = path.join(sourceRoot, 'packagedServerVersion.ts');
  const adapterSourcePath = path.join(sourceRoot, 'testAdapter.ts');
  fs.mkdirSync(path.dirname(sourcePath), { recursive: true });
  fs.copyFileSync(
    path.resolve(__dirname, '../../src/test/published/journeySupport.ts'),
    supportSourcePath,
  );
  fs.copyFileSync(
    path.resolve(__dirname, '../../src/test/published/windowsOwnedSuspension.ts'),
    suspensionSourcePath,
  );
  fs.copyFileSync(
    path.resolve(__dirname, '../../src/packagedServerVersion.ts'),
    serverVersionSourcePath,
  );
  fs.copyFileSync(path.resolve(__dirname, '../../src/testAdapter.ts'), adapterSourcePath);
  fs.writeFileSync(sourcePath, source, 'utf8');
  const outputRoot = path.join(directory, 'out');
  try {
    execFileSync(
      process.execPath,
      [
        path.resolve(__dirname, '../../node_modules/typescript/lib/tsc.js'),
        sourcePath,
        supportSourcePath,
        suspensionSourcePath,
        serverVersionSourcePath,
        adapterSourcePath,
        '--rootDir',
        sourceRoot,
        '--target',
        'ES2022',
        '--module',
        'commonjs',
        '--noCheck',
        '--noResolve',
        '--ignoreConfig',
        '--outDir',
        outputRoot,
      ],
      { windowsHide: true, stdio: 'pipe' },
    );
  } catch (error: unknown) {
    const details = error as { stderr?: Buffer; stdout?: Buffer };
    throw new Error(
      `packaged journey transpilation failed: ${details.stderr?.toString() ?? ''}${details.stdout?.toString() ?? ''}${error}`,
    );
  }
  const actualSupportPath = path.join(outputRoot, 'test', 'published', 'journeySupport.js');
  const supportPath = mockJourneySupportPath(
    directory,
    harness.receiptDirectory,
    actualSupportPath,
  );
  const compiledJourneyPath = path.join(
    outputRoot,
    'test',
    'published',
    'packagedBundleJourney.test.js',
  );
  const transpiled = fs
    .readFileSync(compiledJourneyPath, 'utf8')
    .replace(/require\("\.\/journeySupport"\)/g, `require(${JSON.stringify(supportPath)})`);
  fs.writeFileSync(compiledJourneyPath, transpiled, 'utf8');

  let journey: RegisteredJourney | undefined;
  const previousSuite = (globalThis as { suite?: unknown }).suite;
  const previousTest = (globalThis as { test?: unknown }).test;
  (globalThis as { suite?: unknown }).suite = (_name: string, callback: () => void) =>
    callback.call({ timeout: () => undefined });
  (globalThis as { test?: unknown }).test = (name: string, callback: RegisteredJourney) => {
    if (
      name === 'records bundled identity, provider use, edit re-query, and safe mutation outcomes'
    ) {
      if (journey) throw new Error('packaged LSP journey registered more than once');
      journey = callback;
    }
  };
  try {
    jest.isolateModules(() => {
      // The published journey is loaded through the same suite/test registration
      // boundary as runPublishedSmoke.ts; only VS Code and journeySupport are controlled.
      jest.doMock('vscode', () => harness.vscode, { virtual: true });
      require(compiledJourneyPath);
    });
  } finally {
    (globalThis as { suite?: unknown }).suite = previousSuite;
    (globalThis as { test?: unknown }).test = previousTest;
    jest.dontMock('vscode');
    fs.rmSync(directory, { recursive: true, force: true });
  }
  if (!journey) throw new Error('packaged journey did not register a test callback');
  return journey;
}

async function makeHarness(
  source: string,
  readiness: Promise<void>,
  exposeReadiness = true,
  generationStartDelayMs = 0,
  initialGeneration = 0,
  rejectDiagnosticEdit = false,
  providerControls: ProviderAnswerControls = {},
): Promise<Harness> {
  const receiptDirectory = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-4346-receipts-'));
  const workspacePath = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-4346-workspace-'));
  const extensionPath = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-4346-extension-'));
  fs.mkdirSync(path.join(extensionPath, 'bin', 'win32-x64'), { recursive: true });
  fs.writeFileSync(path.join(extensionPath, 'bin', 'win32-x64', 'perllsp.exe'), 'server');
  const calls: string[] = [];
  let firstProviderResolve: (() => void) | undefined;
  const firstProviderCall = new Promise<void>((resolve) => {
    firstProviderResolve = resolve;
  });
  let readinessEnteredResolve: (() => void) | undefined;
  const readinessEntered = new Promise<void>((resolve) => {
    readinessEnteredResolve = resolve;
  });
  const readinessArguments: Array<{ uri: string; timeoutMs?: number }> = [];
  const vscode = fakeVscode(
    extensionPath,
    workspacePath,
    readiness,
    calls,
    () => firstProviderResolve?.(),
    () => readinessEnteredResolve?.(),
    readinessArguments,
    exposeReadiness,
    generationStartDelayMs,
    initialGeneration,
    rejectDiagnosticEdit,
    providerControls,
  );
  const journey = loadRegisteredJourney(source, { calls, receiptDirectory, vscode });
  return {
    journey,
    calls,
    firstProviderCall,
    readinessEntered,
    readinessArguments,
    activeDiagnosticListeners: vscode.activeDiagnosticListeners as () => number,
    stopCalls: vscode.stopCalls as () => number,
    receiptDirectory,
    cleanup: () => {
      fs.rmSync(receiptDirectory, { recursive: true, force: true });
      fs.rmSync(workspacePath, { recursive: true, force: true });
      fs.rmSync(extensionPath, { recursive: true, force: true });
    },
  };
}

describe('registered packaged journey readiness contract', () => {
  function journeySource(): string {
    const sourcePath = process.env.PERL_LSP_REGISTERED_JOURNEY_SOURCE
      ? path.resolve(process.env.PERL_LSP_REGISTERED_JOURNEY_SOURCE)
      : path.resolve(__dirname, '../../src/test/published/packagedBundleJourney.test.ts');
    return fs.readFileSync(sourcePath, 'utf8');
  }

  function readReceipt(receiptDirectory: string): Record<string, unknown> {
    return JSON.parse(
      fs.readFileSync(path.join(receiptDirectory, 'packaged_bundle_journey_receipt.json'), 'utf8'),
    ) as Record<string, unknown>;
  }

  function assertProvidersNotProven(receipt: Record<string, unknown>): void {
    const requests = receipt.requests as { immediate?: Record<string, unknown> } | undefined;
    const immediate = requests?.immediate;
    expect(immediate).toBeDefined();
    for (const provider of ['completion', 'hover', 'definition', 'references', 'symbols']) {
      expect(immediate?.[provider]).toMatchObject({ status: 'not_proven' });
    }
  }

  function assertBothDocumentsReachedReadiness(
    args: Array<{ uri: string; timeoutMs?: number }>,
  ): void {
    expect(args).toHaveLength(2);
    expect(args[0]).toEqual({
      uri: 'file:///workspace/packaged_daily_driver.pl',
      timeoutMs: 30_000,
    });
    expect(args[1]).toMatchObject({ timeoutMs: 30_000 });
    expect(args[1]?.uri).toContain('packaged_diagnostic_');
  }

  // Each test transpiles the packaged journey with the real pinned tsc inside
  // makeHarness, so the jest-level timeout must budget compiler startups, not
  // just the assertions. The readiness timing assertions below keep their own
  // 1s watchdogs; this bound only covers the transpile + execution envelope.
  const transpileTimeoutMs = 120_000;

  test.each([
    ['hover', 'empty'],
    ['hover', 'missing'],
    ['hover', 'wrong_subject'],
    ['hover', 'wrong_sigil'],
    ['hover', 'wrong_range'],
    ['hover', 'malformed'],
    ['references', 'empty'],
    ['references', 'missing'],
    ['references', 'wrong_subject'],
    ['references', 'wrong_range'],
    ['references', 'duplicate'],
    ['references', 'missing_use'],
    ['references', 'extra'],
    ['symbols', 'empty'],
    ['symbols', 'missing'],
    ['symbols', 'wrong_subject'],
    ['symbols', 'wrong_kind'],
    ['symbols', 'wrong_range'],
    ['symbols', 'wrong_selection'],
    ['symbols', 'wrong_uri'],
    ['symbols', 'unexpected_children'],
    ['symbols', 'extra'],
    ['symbols', 'malformed'],
  ] as const)(
    'fixture-specific %s rejects %s through the registered callback',
    async (provider, control) => {
      const controls: ProviderAnswerControls = { [provider]: control };
      const harness = await makeHarness(
        journeySource(),
        Promise.resolve(),
        true,
        0,
        1,
        false,
        controls,
      );
      try {
        await expect(harness.journey.call({ timeout: () => undefined })).rejects.toThrow(provider);
        const receipt = readReceipt(harness.receiptDirectory);
        expect(receipt.startup).toMatchObject({
          binary_resolution_source: 'bundled',
          server_start_status: 'ok',
          initialize_status: 'ok',
        });
        expect(receipt.outcome).toBe('failed');
        expect(receipt.product_blockers).toEqual([
          expect.objectContaining({
            label: provider,
            result: expect.objectContaining({ status: 'wrong_answer' }),
          }),
        ]);
        expect(harness.stopCalls()).toBe(1);
        expect(harness.activeDiagnosticListeners()).toBe(0);
      } finally {
        harness.cleanup();
      }
    },
    transpileTimeoutMs,
  );

  test(
    'fixture-specific answers accept the named hover and unordered complete references',
    async () => {
      const harness = await makeHarness(journeySource(), Promise.resolve(), true, 0, 1, false, {
        references: 'reversed',
      });
      try {
        await harness.journey.call({ timeout: () => undefined });
        const receipt = readReceipt(harness.receiptDirectory);
        expect(receipt.product_blockers).toEqual([]);
        const immediate = (receipt.requests as { immediate: Record<string, unknown> }).immediate;
        const fixtureHash = '6131a59c55e6d91d6c293ed4fbfef73525eb2db490b8dcc0384c31ff0fe98929';
        expect(immediate.hover).toMatchObject({
          status: 'ok',
          expected_symbol: '$value',
          position: { line: 3, character: 3 },
          source_sha256: fixtureHash,
        });
        expect(immediate.references).toMatchObject({
          status: 'ok',
          source_sha256: fixtureHash,
          expected: [
            {
              uri: 'file:///workspace/packaged_daily_driver.pl',
              line: 3,
              start: 3,
              end_line: 3,
              end: 9,
            },
            {
              uri: 'file:///workspace/packaged_daily_driver.pl',
              line: 4,
              start: 6,
              end_line: 4,
              end: 12,
            },
          ],
        });
        expect(immediate.symbols).toMatchObject({
          status: 'ok',
          subject: 'file:///workspace/packaged_daily_driver.pl',
          source_sha256: fixtureHash,
          expected: {
            name: '$value',
            kind: 12,
            range: { line: 3, start: 3, end_line: 3, end: 9 },
            selection_range: { line: 3, start: 4, end_line: 3, end: 9 },
            child_count: 0,
          },
        });
        expect(harness.calls).toContain('vscode.executeHoverProvider');
        expect(harness.calls).toContain('vscode.executeReferenceProvider');
        expect(harness.stopCalls()).toBe(1);
      } finally {
        harness.cleanup();
      }
    },
    transpileTimeoutMs,
  );

  test(
    'candidate registered callback withholds providers until readiness resolves',
    async () => {
      const source = journeySource();
      let release: (() => void) | undefined;
      const readiness = new Promise<void>((resolve) => {
        release = resolve;
      });
      const harness = await makeHarness(source, readiness, true, 25);
      const run = harness.journey.call({ timeout: () => undefined });
      let watchdog: NodeJS.Timeout | undefined;
      try {
        const watchdogPromise = new Promise<never>((_, reject) => {
          watchdog = setTimeout(() => reject(new Error('readiness gate was not entered')), 1_000);
        });
        const readinessObserved = await Promise.race([
          harness.readinessEntered.then(() => 'entered' as const),
          harness.firstProviderCall.then(() => 'provider' as const),
          watchdogPromise,
        ]);
        expect(readinessObserved).toBe('entered');
        expect(harness.calls).toEqual([]);
        release?.();
        await run;
        expect(harness.calls).toContain('vscode.executeCompletionItemProvider');
        expect(harness.calls).toContain('vscode.executeDocumentSymbolProvider');
        assertBothDocumentsReachedReadiness(harness.readinessArguments);
        const receipt = JSON.parse(
          fs.readFileSync(
            path.join(harness.receiptDirectory, 'packaged_bundle_journey_receipt.json'),
            'utf8',
          ),
        ) as {
          readiness_before?: Record<string, unknown>;
          readiness_wait?: Record<string, unknown>;
          readiness_after?: Record<string, unknown>;
          requests?: { immediate_phase?: unknown };
        };
        expect(receipt.readiness_wait).toMatchObject({
          scope: 'active_document',
          status: 'ready',
        });
        expect(receipt.readiness_after).toMatchObject({
          indexState: 'building',
          fullyReady: false,
        });
        expect(receipt.requests?.immediate_phase).toBe('after_active_document_readiness');
        expect((receipt.readiness_before as { generation?: number }).generation).toBe(0);
      } finally {
        if (watchdog) clearTimeout(watchdog);
        release?.();
        await run.catch(() => undefined);
        harness.cleanup();
      }
    },
    transpileTimeoutMs,
  );

  test(
    'warm registered callback does not wait for a new generation',
    async () => {
      const readiness = Promise.resolve();
      const harness = await makeHarness(journeySource(), readiness, true, 0, 1);
      try {
        await harness.journey.call({ timeout: () => undefined });
        assertBothDocumentsReachedReadiness(harness.readinessArguments);
        expect(harness.calls).toContain('vscode.executeCompletionItemProvider');
        const receipt = readReceipt(harness.receiptDirectory);
        const requests = receipt.requests as {
          after_edit?: { status?: string };
          rename?: { status?: string };
        };
        expect(requests.after_edit?.status).toBe('ok');
        expect(requests.rename?.status).toBe('applied_text_edits_verified');
      } finally {
        harness.cleanup();
      }
    },
    transpileTimeoutMs,
  );

  test(
    'rejected diagnostic edit releases its pending diagnostics listener',
    async () => {
      const harness = await makeHarness(journeySource(), Promise.resolve(), true, 0, 1, true);
      try {
        await expect(harness.journey.call({ timeout: () => undefined })).rejects.toThrow(
          'diagnostic edit rejected',
        );
        expect(harness.activeDiagnosticListeners()).toBe(0);
        expect(harness.stopCalls()).toBe(1);
      } finally {
        harness.cleanup();
      }
    },
    transpileTimeoutMs,
  );

  test.each([
    ['rejected readiness', true],
    ['missing readiness API', false],
  ])(
    '%s withholds providers and records not proven',
    async (_label, exposeReadiness) => {
      let rejectReadiness: ((error: Error) => void) | undefined;
      const readiness = new Promise<void>((_resolve, reject) => {
        rejectReadiness = reject;
      });
      void readiness.catch(() => undefined);
      const harness = await makeHarness(journeySource(), readiness, exposeReadiness);
      const run = harness.journey.call({ timeout: () => undefined });
      let watchdog: NodeJS.Timeout | undefined;
      try {
        if (exposeReadiness) {
          const observed = await Promise.race([
            harness.readinessEntered.then(() => 'entered' as const),
            harness.firstProviderCall.then(() => 'provider' as const),
            run.then(() => 'completed' as const),
            new Promise<never>((_, reject) => {
              watchdog = setTimeout(
                () => reject(new Error('readiness gate was not entered')),
                1_000,
              );
            }),
          ]);
          expect(observed).toBe('entered');
          rejectReadiness?.(new Error('readiness refused'));
        } else {
          await Promise.race([
            run.catch(() => undefined),
            new Promise<never>((_, reject) => {
              watchdog = setTimeout(
                () => reject(new Error('missing readiness journey stalled')),
                1_000,
              );
            }),
          ]);
        }
        await expect(run).rejects.toThrow();
        expect(harness.calls).toEqual([]);
        const receipt = readReceipt(harness.receiptDirectory);
        expect(receipt.readiness_wait).toMatchObject({
          scope: 'active_document',
          status: 'not_proven',
        });
        assertProvidersNotProven(receipt);
      } finally {
        if (watchdog) clearTimeout(watchdog);
        rejectReadiness?.(new Error('readiness test teardown'));
        await run.catch(() => undefined);
        harness.cleanup();
      }
    },
    transpileTimeoutMs,
  );

  // Regression guard for #15572 / #15558: the registration test's local
  // `vscode` double must keep the same surface the published journey reaches
  // for at runtime. Asserting the shape here means a future journey change
  // that reaches for a new `vscode.*` member fails this unit test with a
  // clear pointer to the missing mock, rather than as an opaque
  // `TypeError: Cannot read properties of undefined (reading '...')` from
  // inside the transpiled journey at the next CI run.
  test('local vscode double exposes the Uri and WorkspaceEdit surface the journey uses', () => {
    const workspacePath = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-4346-shape-workspace-'));
    const extensionPath = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-4346-shape-extension-'));
    try {
      const shape = fakeVscode(
        extensionPath,
        workspacePath,
        Promise.resolve(),
        [],
        () => undefined,
        () => undefined,
        [],
        true,
        0,
        1,
        false,
        {},
      );
      expect(shape.Uri).toBeDefined();
      const uri = shape.Uri as {
        file: (p: string) => unknown;
        parse: (value: string) => unknown;
      };
      expect(typeof uri.file).toBe('function');
      expect(typeof uri.parse).toBe('function');
      const probeUri = uri.file('C:/probe');
      expect(probeUri).toMatchObject({ fsPath: 'C:/probe' });
      const edit = new (shape.WorkspaceEdit as new () => {
        deleteFile: (uri: { fsPath: string }) => void;
      })();
      expect(typeof edit.deleteFile).toBe('function');
    } finally {
      fs.rmSync(workspacePath, { recursive: true, force: true });
      fs.rmSync(extensionPath, { recursive: true, force: true });
    }
  });
});
