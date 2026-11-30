import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import { execFileSync } from 'child_process';
import {
  buildVsixCandidatePayloadManifest,
  canonicalVsixPayloadJson,
  deriveVsixTargetProjection,
  type VsixProjectionInput,
} from '../vsixPackageProjection';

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
  workspaceFiles: () => string[];
  startupConfigurations: () => Array<string | null>;
  formattingStates: () => Array<{ text: string; version: number }>;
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
  | 'reversed'
  | 'wrong_text'
  | 'overlap'
  | 'out_of_bounds'
  | 'requery_edits'
  | 'reject_apply'
  | 'partial_apply'
  | 'command'
  | 'disabled'
  | 'wrong_diagnostic'
  | 'wrong_diagnostic_range'
  | 'editless_competitor'
  | 'editless_only'
  | 'editless_requery'
  | 'stale_requery'
  | 'stale_diagnostics'
  | 'empty_diagnostics'
  | 'missing_event'
  | 'unexpected_edits'
  | 'error';

interface ProviderAnswerControls {
  hover?: ProviderAnswerControl;
  references?: ProviderAnswerControl;
  symbols?: ProviderAnswerControl;
  workspace_symbols?: ProviderAnswerControl;
  formatting?: ProviderAnswerControl;
  code_action?: ProviderAnswerControl;
}

interface PackagedIdentityControls {
  extensionId?: string;
  extensionVersion?: string;
  bundledVersion?: string;
  initializedVersion?: string;
  mappedRelease?: string;
  embeddedPayload?: boolean;
  producer?:
    | 'missing_payload'
    | 'missing_projection'
    | 'wrong_source'
    | 'wrong_candidate'
    | 'wrong_server_hash'
    | 'embedded_mismatch';
}

interface FormattingLaunchControls {
  leg: 'default' | 'disabled';
  config?: 'missing' | 'wrong';
}

function mockJourneySupportPath(
  directory: string,
  receiptDirectory: string,
  actualSupportPath: string,
  identity: PackagedIdentityControls,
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
  bundledServerVersion: async () => ({ status: 'ok', version: ${JSON.stringify(identity.bundledVersion ?? '0.17.0')}, stdout: ${JSON.stringify(identity.bundledVersion ?? '0.17.0')}, stderr: '', outcome: 'completed', output_truncated: false, termination_confirmed: true }),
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
    server_version: ${JSON.stringify(identity.initializedVersion ?? '0.17.0')},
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
  identity: PackagedIdentityControls = {},
): Record<string, unknown> {
  let generation = initialGeneration;
  let stopCallCount = 0;
  let diagnosticPath: string | undefined;
  let diagnosticEdited = false;
  let formattingDisabled = false;
  const startupConfigurations: Array<string | null> = [];
  const diagnosticHandlers = new Set<(event: { uris: readonly unknown[] }) => void>();
  const extraDocuments = new Map<
    string,
    {
      uri: { fsPath: string; toString: () => string };
      text: string;
      version: number;
      readonly lineCount: number;
      getText: () => string;
      positionAt: (offset: number) => { line: number; character: number };
    }
  >();
  const extraDocument = (prefix: string) =>
    [...extraDocuments.values()].find((item) => path.basename(item.uri.fsPath).startsWith(prefix));
  const formattedText = 'my $x = 1;\nour @y;\nstate %z;\n';
  const brokenText = 'sub broken {\n';
  const freshnessPrefix = 'use strict;\nmy $packaged_action_after = 1;\n';
  const parseDiagnostic = {
    code: 'PL002',
    source: 'perl-lsp',
    message: 'Unclosed `{` -- check for a missing `}` to close the block',
    range: { start: { line: 0, character: 11 }, end: { line: 0, character: 12 } },
  };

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
      server_version: identity.initializedVersion ?? '0.17.0',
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
    textEditUri: { toString: () => string } | undefined;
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
      uri: { toString: () => string },
      edits: Array<{
        range: {
          start: { line: number; character: number };
          end: { line: number; character: number };
        };
        newText: string;
      }>,
    ): void {
      this.textEditUri = uri;
      this.textEdits.push(...edits);
    }

    deleteFile(uri: { fsPath: string }): void {
      this.deletePath = uri.fsPath;
    }

    entries(): Array<[unknown, unknown]> {
      return this.textEdits.length > 0 ? [[this.textEditUri, this.textEdits]] : [];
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
    startupConfigurations: () => startupConfigurations,
    formattingStates: () =>
      [...extraDocuments.values()]
        .filter((item) => path.basename(item.uri.fsPath).startsWith('packaged_formatting_'))
        .map((item) => ({ text: item.text, version: item.version })),
    ConfigurationTarget: { Global: 1 },
    SymbolKind: { Variable: 12, Function: 11 },
    WorkspaceEdit,
    Position,
    Range: class Range {
      constructor(
        readonly start: Position,
        readonly end: Position,
      ) {}
    },
    CodeActionKind: { QuickFix: { value: 'quickfix' } },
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
        if (
          /^packaged_(?:formatting|workspace_symbol|code_action)_/.test(path.basename(filePath))
        ) {
          const opened = {
            uri: { fsPath: filePath, toString: () => `file://${filePath}` },
            text: fs.readFileSync(filePath, 'utf8'),
            version: 1,
            get lineCount() {
              return this.text.split('\n').length;
            },
            getText() {
              return this.text;
            },
            positionAt(offset: number) {
              const prefix = this.text.slice(0, offset).split('\n');
              return { line: prefix.length - 1, character: prefix[prefix.length - 1]?.length ?? 0 };
            },
          };
          extraDocuments.set(opened.uri.toString(), opened);
          return opened;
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
        const extra = extraDocuments.get(edit?.textEditUri?.toString() ?? '');
        if (extra && edit?.textEdits.length) {
          const formatting = path.basename(extra.uri.fsPath).startsWith('packaged_formatting_');
          const action = path.basename(extra.uri.fsPath).startsWith('packaged_code_action_');
          const control = formatting ? providerControls.formatting : providerControls.code_action;
          const applyingAction = action && extra.text === brokenText;
          if (control === 'reject_apply' && (formatting || applyingAction)) return false;
          const offset = (position: { line: number; character: number }) => {
            const lines = extra.text.split('\n');
            const line = lines[position.line];
            if (line === undefined || position.character < 0 || position.character > line.length) {
              throw new Error('test double received an out-of-bounds text edit');
            }
            return (
              lines.slice(0, position.line).reduce((sum, item) => sum + item.length + 1, 0) +
              position.character
            );
          };
          const replacements = edit.textEdits
            .map((item) => ({
              start: offset(item.range.start),
              end: offset(item.range.end),
              newText: item.newText,
            }))
            .sort((left, right) => right.start - left.start);
          for (const replacement of replacements) {
            extra.text =
              extra.text.slice(0, replacement.start) +
              replacement.newText +
              extra.text.slice(replacement.end);
          }
          if (control === 'partial_apply' && formatting) extra.text = 'my $x = 1;\n';
          if (control === 'partial_apply' && applyingAction) extra.text = brokenText;
          extra.version += 1;
          if (action) for (const handler of diagnosticHandlers) handler({ uris: [extra.uri] });
          return true;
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
          const extra = extraDocuments.get(inserted.uri.toString());
          if (extra) {
            if (
              inserted.position.line !== 0 ||
              inserted.position.character !== 0 ||
              inserted.newText !== freshnessPrefix
            )
              return false;
            extra.text = inserted.newText + extra.text;
            extra.version += 1;
            if (providerControls.code_action !== 'missing_event') {
              for (const handler of diagnosticHandlers) handler({ uris: [extra.uri] });
            }
            continue;
          }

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
        id: identity.extensionId ?? 'EffortlessMetrics.perl-lsp-rs',
        extensionPath,
        packageJSON: {
          version: identity.extensionVersion ?? '0.17.0',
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
        activate: async () => {
          const configPath = path.join(workspacePath, '.perl-lsp.toml');
          const config = fs.existsSync(configPath) ? fs.readFileSync(configPath, 'utf8') : null;
          startupConfigurations.push(config);
          formattingDisabled = config === '[formatting]\nenabled = false\n';
          return extensionApi;
        },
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
        if (command === 'vscode.executeWorkspaceSymbolProvider') {
          const opened = extraDocument('packaged_workspace_symbol_');
          const name = opened?.text.match(/^sub (\w+) /)?.[1];
          if (!opened || !name || args[0] !== name)
            throw new Error('workspace symbols must query the exact unique fixture name');
          const control = providerControls.workspace_symbols;
          if (control === 'empty') return [];
          if (control === 'missing') return undefined;
          const result = {
            name: control === 'wrong_subject' ? 'unrelated' : name,
            kind: control === 'wrong_kind' ? 12 : 11,
            location:
              control === 'malformed'
                ? null
                : {
                    uri:
                      control === 'wrong_uri'
                        ? { toString: () => 'file:///unrelated.pl' }
                        : opened.uri,
                    range: {
                      start: { line: 0, character: 0 },
                      end: {
                        line: 0,
                        character:
                          opened.text.trimEnd().length + (control === 'wrong_range' ? 1 : 0),
                      },
                    },
                  },
          };
          return control === 'duplicate' ? [result, result] : [result];
        }
        if (command === 'vscode.executeFormatDocumentProvider') {
          const opened = extraDocument('packaged_formatting_');
          // The previous observer queried the daily-driver fixture; retain its
          // healthy behavior while proving the new callback against that baseline.
          if (!opened) return [];
          if (
            (args[0] as { toString: () => string }).toString() !== opened.uri.toString() ||
            JSON.stringify(args[1]) !== JSON.stringify({ tabSize: 4, insertSpaces: true })
          ) {
            throw new Error('formatting must query the owned golden fixture with explicit options');
          }
          const control = providerControls.formatting;
          if (control === 'error') throw new Error('fixture formatting provider error');
          if (control === 'empty') return [];
          if (control === 'missing') return undefined;
          if (control === 'malformed') return { edits: [] };
          if (formattingDisabled && control === undefined) return [];
          if (opened.text === formattedText && control !== 'requery_edits') return [];
          const result = {
            range: {
              start: { line: 0, character: 0 },
              end: { line: control === 'out_of_bounds' ? 99 : 3, character: 0 },
            },
            newText: control === 'wrong_text' ? formattedText.replace('= 1', '= 2') : formattedText,
          };
          return control === 'overlap' ? [result, result] : [result];
        }
        if (command === 'vscode.executeCodeActionProvider') {
          const opened = extraDocument('packaged_code_action_');
          if (
            !opened ||
            (args[0] as { toString: () => string }).toString() !== opened.uri.toString() ||
            args[2] !== 'quickfix'
          )
            throw new Error('code actions must query the owned PL002 fixture and quickfix kind');
          const control = providerControls.code_action;
          const editless = { title: 'Add closing brace', command: 'fixture.editless' };
          if (control === 'empty') return [];
          if (control === 'missing') return undefined;
          if (opened.text !== brokenText && control === 'editless_requery') return [editless];
          if (opened.text !== brokenText && control !== 'stale_requery') return [];
          if (control === 'editless_only') return [editless];
          const result = {
            title: 'Add closing brace',
            kind: { value: control === 'wrong_kind' ? 'refactor' : 'quickfix' },
            diagnostics: [
              {
                ...parseDiagnostic,
                code: control === 'wrong_diagnostic' ? 'PL100' : 'PL002',
                range:
                  control === 'wrong_diagnostic_range'
                    ? strictDiagnostic.range
                    : parseDiagnostic.range,
              },
            ],
            ...(control === 'disabled' ? { disabled: { reason: 'not available' } } : {}),
            ...(control === 'command'
              ? { command: { command: 'unsafe.command', title: 'unsafe' } }
              : {}),
            edit: {
              entries: () => [
                [
                  control === 'wrong_uri' ? { toString: () => 'file:///unrelated.pl' } : opened.uri,
                  [
                    {
                      range: {
                        start: { line: 1, character: 0 },
                        end: { line: control === 'wrong_range' ? 0 : 1, character: 0 },
                      },
                      newText: control === 'wrong_text' ? '\n}\nmalicious();' : '\n}',
                    },
                  ],
                ],
              ],
            },
          };
          if (control === 'editless_competitor') return [result, editless];
          return control === 'duplicate' ? [result, result] : [result];
        }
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
      getDiagnostics: (uri: { fsPath?: string; toString?: () => string }) => {
        const extra = extraDocuments.get(uri.toString?.() ?? '');
        if (extra && path.basename(extra.uri.fsPath).startsWith('packaged_code_action_')) {
          if (extra.text.startsWith(freshnessPrefix)) {
            if (providerControls.code_action === 'stale_diagnostics')
              return [parseDiagnostic, strictDiagnostic];
            if (providerControls.code_action === 'empty_diagnostics') return [];
            return [{ ...freshDiagnostic, message: 'Unused variable $packaged_action_after' }];
          }
          return extra.text === brokenText
            ? [parseDiagnostic, strictDiagnostic]
            : extra.text.includes('use strict;')
              ? []
              : [strictDiagnostic];
        }
        return uri.fsPath === diagnosticPath
          ? diagnosticEdited
            ? [freshDiagnostic]
            : [strictDiagnostic]
          : [];
      },
      onDidChangeDiagnostics: (handler: (event: { uris: readonly unknown[] }) => void) => {
        diagnosticHandlers.add(handler);
        return { dispose: () => diagnosticHandlers.delete(handler) };
      },
    },
  };
}

function loadRegisteredJourney(
  source: string,
  harness: {
    calls: string[];
    receiptDirectory: string;
    vscode: Record<string, unknown>;
    identity: PackagedIdentityControls;
  },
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
  const projectionSourcePath = path.join(sourceRoot, 'vsixPackageProjection.ts');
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
  fs.copyFileSync(
    path.resolve(__dirname, '../../src/vsixPackageProjection.ts'),
    projectionSourcePath,
  );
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
        projectionSourcePath,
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
    harness.identity,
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
  identity: PackagedIdentityControls = {},
  formatting?: FormattingLaunchControls,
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
    identity,
  );
  const registeredJourney = loadRegisteredJourney(source, {
    calls,
    receiptDirectory,
    vscode,
    identity,
  });
  const identityEnvironment = mappedIdentityEnvironment(extensionPath, identity);
  if (formatting) {
    const configPath = path.join(workspacePath, '.perl-lsp.toml');
    if (formatting.config === 'wrong') {
      fs.writeFileSync(configPath, '[formatting]\nenabled = true\n');
    } else if (formatting.leg === 'disabled' && formatting.config !== 'missing') {
      fs.writeFileSync(configPath, '[formatting]\nenabled = false\n');
    }
    const profile = path.join(receiptDirectory, 'profile');
    const extensions = path.join(receiptDirectory, 'extensions');
    fs.mkdirSync(profile);
    fs.mkdirSync(extensions);
    Object.assign(identityEnvironment, {
      PERL_LSP_PACKAGED_FORMATTING_LEG: formatting.leg,
      PERL_LSP_SMOKE_WORKSPACE: workspacePath,
      PERL_LSP_SMOKE_USER_DATA_DIR: profile,
      PERL_LSP_SMOKE_EXTENSIONS_DIR: extensions,
    });
  }
  const journey: RegisteredJourney = async function (this: unknown) {
    const prior = Object.fromEntries(
      Object.keys(identityEnvironment).map((key) => [key, process.env[key]]),
    );
    for (const [key, value] of Object.entries(identityEnvironment)) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
    try {
      await registeredJourney.call(this);
    } finally {
      for (const [key, value] of Object.entries(prior)) {
        if (value === undefined) delete process.env[key];
        else process.env[key] = value;
      }
    }
  };
  return {
    journey,
    calls,
    firstProviderCall,
    readinessEntered,
    readinessArguments,
    activeDiagnosticListeners: vscode.activeDiagnosticListeners as () => number,
    stopCalls: vscode.stopCalls as () => number,
    receiptDirectory,
    workspaceFiles: () => fs.readdirSync(workspacePath),
    startupConfigurations: vscode.startupConfigurations as () => Array<string | null>,
    formattingStates: vscode.formattingStates as () => Array<{ text: string; version: number }>,
    cleanup: () => {
      fs.rmSync(receiptDirectory, { recursive: true, force: true });
      fs.rmSync(workspacePath, { recursive: true, force: true });
      fs.rmSync(extensionPath, { recursive: true, force: true });
    },
  };
}

function mappedIdentityEnvironment(
  extensionPath: string,
  identity: PackagedIdentityControls,
): NodeJS.ProcessEnv {
  if (identity.mappedRelease === undefined) return {};
  const sourceSha = 'b'.repeat(40);
  const candidateId = 'registered-mapped-rc';
  const projectionInput: VsixProjectionInput = {
    releaseTopologySha256: 'd'.repeat(64),
    includeUniversalManaged: false,
    targets: [
      {
        target: 'x86_64-pc-windows-msvc',
        os: 'windows',
        architecture: 'x86_64',
        libc: null,
        archiveName: `perllsp-${identity.mappedRelease}-x86_64-pc-windows-msvc.zip`,
        requiredMembers: ['perllsp.exe', 'perl-dap.exe'],
      },
    ],
  };
  const projection = deriveVsixTargetProjection(projectionInput)[0];
  if (!projection) throw new Error('mapped identity fixture has no projection');
  const payloadSource = identity.producer === 'wrong_source' ? 'c'.repeat(40) : sourceSha;
  const payloadCandidate =
    identity.producer === 'wrong_candidate' ? 'another-candidate' : candidateId;
  const payload = buildVsixCandidatePayloadManifest({
    schema: 'vsix_candidate_payload.v2',
    preRelease: true,
    extension: {
      id: 'EffortlessMetrics.perl-lsp-rs',
      version: '0.17.0',
      sourceSha: payloadSource,
    },
    candidate: { id: payloadCandidate, release: identity.mappedRelease, sourceSha: payloadSource },
    releaseTopologySha256: projectionInput.releaseTopologySha256,
    projection,
    packageInventorySha256: 'c'.repeat(64),
    server: {
      candidateId: payloadCandidate,
      target: 'x86_64-pc-windows-msvc',
      member: 'perllsp.exe',
      sha256: identity.producer === 'wrong_server_hash' ? 'f'.repeat(64) : 'a'.repeat(64),
      identityRef: 'registered-fixture:binaries/perllsp',
    },
    dap: {
      candidateId: payloadCandidate,
      target: 'x86_64-pc-windows-msvc',
      member: 'perl-dap.exe',
      sha256: 'e'.repeat(64),
      identityRef: 'registered-fixture:binaries/perl-dap',
    },
  });
  const manifestPath = path.join(extensionPath, 'producer-payload.json');
  const projectionPath = path.join(extensionPath, 'producer-projection.json');
  if (identity.producer !== 'missing_payload') {
    fs.writeFileSync(manifestPath, canonicalVsixPayloadJson(payload));
  }
  fs.writeFileSync(projectionPath, JSON.stringify(projectionInput));
  if (identity.embeddedPayload || identity.producer === 'embedded_mismatch') {
    const embedded =
      identity.producer === 'embedded_mismatch'
        ? { ...payload, candidate: { ...payload.candidate, release: '0.18.0-rc.2' } }
        : payload;
    fs.writeFileSync(
      path.join(extensionPath, 'vsix-candidate-payload.json'),
      canonicalVsixPayloadJson(embedded),
    );
  }
  return {
    PERL_LSP_CANDIDATE_PAYLOAD_MANIFEST: manifestPath,
    PERL_LSP_VSIX_PROJECTION_INPUT:
      identity.producer === 'missing_projection' ? undefined : projectionPath,
    PERL_LSP_CANDIDATE_ID: candidateId,
    PERL_LSP_CURRENT_SOURCE_SHA: sourceSha,
    PERL_LSP_ARTIFACT_SET_ID: 'registered-artifact-set',
    PERL_LSP_VSIX_SHA256: 'a'.repeat(64),
    PERL_LSP_CANDIDATE_ARTIFACT_MANIFEST: JSON.stringify({
      candidate_id: candidateId,
      frozen_product_sha: sourceSha,
      artifact_set_id: 'registered-artifact-set',
      platform: 'windows',
      vsix_sha256: 'a'.repeat(64),
      bundled_server_sha256: 'a'.repeat(64),
    }),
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

  function assertAllDocumentsReachedReadiness(
    args: Array<{ uri: string; timeoutMs?: number }>,
  ): void {
    expect(args).toHaveLength(5);
    expect(args[0]).toEqual({
      uri: 'file:///workspace/packaged_daily_driver.pl',
      timeoutMs: 30_000,
    });
    expect(args[1]).toMatchObject({ timeoutMs: 30_000 });
    expect(args[1]?.uri).toContain('packaged_diagnostic_');
    for (const [index, prefix] of [
      'packaged_formatting_',
      'packaged_workspace_symbol_',
      'packaged_code_action_',
    ].entries()) {
      expect(args[index + 2]).toMatchObject({ timeoutMs: 30_000 });
      expect(args[index + 2]?.uri).toContain(prefix);
    }
  }

  // Each test transpiles the packaged journey with the real pinned tsc inside
  // makeHarness, so the jest-level timeout must budget compiler startups, not
  // just the assertions. The readiness timing assertions below keep their own
  // 1s watchdogs; this bound only covers the transpile + execution envelope.
  const transpileTimeoutMs = 120_000;

  const mappedRelease = '0.18.0-rc.1';

  function formattingHarness(
    formatting: FormattingLaunchControls,
    control?: ProviderAnswerControl,
  ): Promise<Harness> {
    return makeHarness(
      journeySource(),
      Promise.resolve(),
      true,
      0,
      1,
      false,
      control === undefined ? {} : { formatting: control },
      { mappedRelease, bundledVersion: mappedRelease, initializedVersion: mappedRelease },
      formatting,
    );
  }

  test(
    'registered formatting pair binds identical unformatted bytes and artifacts to startup config',
    async () => {
      const receipts: Array<Record<string, unknown>> = [];
      const directories: string[] = [];
      const sourceHash = '21e9a2415dd20a598490a1c9fc62135d9a875e4567b71492168f2b4d49a9f3ba';
      for (const leg of ['default', 'disabled'] as const) {
        const harness = await formattingHarness({ leg });
        try {
          await harness.journey.call({ timeout: () => undefined });
          const receipt = readReceipt(harness.receiptDirectory);
          const formatting = (receipt.requests as Record<string, unknown>).formatting;
          expect(receipt.product_blockers).toEqual([]);
          expect(formatting).toMatchObject({
            status: 'ok',
            leg,
            source_sha256: sourceHash,
            edit_count: leg === 'disabled' ? 0 : 1,
            before_version: 1,
            after_version: leg === 'disabled' ? 1 : 2,
            startup_configuration: {
              leg,
              present: leg === 'disabled',
              checked_before_activation: true,
            },
          });
          if (leg === 'disabled')
            expect(formatting).toMatchObject({ unchanged_sha256: sourceHash });
          expect(harness.startupConfigurations()).toEqual([
            leg === 'disabled' ? '[formatting]\nenabled = false\n' : null,
          ]);
          expect(harness.formattingStates()).toEqual([
            {
              text:
                leg === 'disabled'
                  ? 'my $x=1;\nour @y;\nstate %z;\n'
                  : 'my $x = 1;\nour @y;\nstate %z;\n',
              version: leg === 'disabled' ? 1 : 2,
            },
          ]);
          expect(harness.workspaceFiles()).toEqual(leg === 'disabled' ? ['.perl-lsp.toml'] : []);
          expect(harness.stopCalls()).toBe(1);
          receipts.push(receipt);
          directories.push(harness.receiptDirectory);
        } finally {
          harness.cleanup();
        }
      }
      expect(directories[0]).not.toBe(directories[1]);
      expect(receipts[0]?.artifact_hashes).toEqual(receipts[1]?.artifact_hashes);
      expect(receipts[0]?.repository_sha).toEqual(receipts[1]?.repository_sha);
      expect(receipts[0]?.version_expectation).toMatchObject({
        candidate: { id: 'registered-mapped-rc', release: mappedRelease },
      });
      expect(receipts[1]?.version_expectation).toMatchObject({
        candidate: { id: 'registered-mapped-rc', release: mappedRelease },
      });
      const startup = receipts.map(
        (receipt) =>
          ((receipt.requests as Record<string, unknown>).formatting as Record<string, unknown>)
            .startup_configuration as Record<string, unknown>,
      );
      for (const field of ['workspace', 'user_data', 'extensions'])
        expect(startup[0]?.[field]).not.toBe(startup[1]?.[field]);
    },
    transpileTimeoutMs,
  );

  test.each([
    ['default', 'empty'],
    ['default', 'wrong_text'],
    ['default', 'missing'],
    ['default', 'error'],
    ['disabled', 'unexpected_edits'],
    ['disabled', 'missing'],
    ['disabled', 'malformed'],
    ['disabled', 'error'],
  ] as const)(
    'registered formatting %s leg rejects %s',
    async (leg, control) => {
      const harness = await formattingHarness({ leg }, control);
      try {
        await expect(harness.journey.call({ timeout: () => undefined })).rejects.toThrow(
          'formatting',
        );
        const receipt = readReceipt(harness.receiptDirectory);
        expect(receipt.product_blockers).toEqual([
          expect.objectContaining({ label: 'formatting' }),
        ]);
        expect((receipt.requests as Record<string, unknown>).formatting).toMatchObject({
          leg,
          status: control === 'error' ? 'error' : 'wrong_answer',
          startup_configuration: { leg, checked_before_activation: true },
        });
        expect(harness.formattingStates()).toEqual([
          { text: 'my $x=1;\nour @y;\nstate %z;\n', version: 1 },
        ]);
        expect(harness.stopCalls()).toBe(1);
        expect(harness.activeDiagnosticListeners()).toBe(0);
      } finally {
        harness.cleanup();
      }
    },
    transpileTimeoutMs,
  );

  test.each(['missing', 'wrong'] as const)(
    'registered disabled formatting rejects %s startup configuration before activation',
    async (config) => {
      const harness = await formattingHarness({ leg: 'disabled', config });
      try {
        await expect(harness.journey.call({ timeout: () => undefined })).rejects.toThrow(
          'formatting startup configuration',
        );
        expect(harness.startupConfigurations()).toEqual([]);
        expect(harness.stopCalls()).toBe(0);
        expect(harness.activeDiagnosticListeners()).toBe(0);
      } finally {
        harness.cleanup();
      }
    },
    transpileTimeoutMs,
  );

  test.each([
    ['accepts matching RC', {}, []],
    ['accepts matching embedded RC', { embeddedPayload: true }, []],
    [
      'rejects numeric extension version from the probe',
      { bundledVersion: '0.17.0' },
      ['bundled_server_version'],
    ],
    [
      'rejects numeric extension version from initialize',
      { initializedVersion: '0.17.0' },
      ['activated_server_version'],
    ],
    [
      'rejects both stale numeric server reports',
      { bundledVersion: '0.17.0', initializedVersion: '0.17.0' },
      ['bundled_server_version', 'activated_server_version'],
    ],
    [
      'rejects a different extension version',
      { extensionVersion: '0.17.1' },
      ['extension_identity'],
    ],
    [
      'rejects a different extension id',
      { extensionId: 'OtherPublisher.perl-lsp-rs' },
      ['extension_identity'],
    ],
  ] as const)(
    'mapped RC identity %s through the registered callback',
    async (_name, changed, expectedBlockers) => {
      const identity: PackagedIdentityControls = {
        mappedRelease,
        bundledVersion: mappedRelease,
        initializedVersion: mappedRelease,
        ...changed,
      };
      const harness = await makeHarness(
        journeySource(),
        Promise.resolve(),
        true,
        0,
        1,
        false,
        {},
        identity,
      );
      try {
        const run = harness.journey.call({ timeout: () => undefined });
        if (expectedBlockers.length > 0) await expect(run).rejects.toThrow(expectedBlockers[0]);
        else await run;
        const receipt = readReceipt(harness.receiptDirectory);
        expect(
          (receipt.product_blockers as Array<{ label: string }>).map((row) => row.label),
        ).toEqual(expectedBlockers);
        expect(receipt.version_expectation).toMatchObject({
          status: 'ok',
          source: 'candidate_payload_manifest',
          extension: { id: 'EffortlessMetrics.perl-lsp-rs', version: '0.17.0' },
          candidate: { id: 'registered-mapped-rc', release: mappedRelease },
        });
        expect(receipt.server_identity).toMatchObject({
          expected_version: mappedRelease,
          version: identity.bundledVersion,
          version_match: identity.bundledVersion === mappedRelease,
          activated_version: identity.initializedVersion,
          activated_version_match: identity.initializedVersion === mappedRelease,
        });
        expect(receipt.vsix_identity).toMatchObject({
          expected_extension_id: 'EffortlessMetrics.perl-lsp-rs',
          expected_version: '0.17.0',
          identity_match:
            (identity.extensionId ?? 'EffortlessMetrics.perl-lsp-rs') ===
              'EffortlessMetrics.perl-lsp-rs' &&
            (identity.extensionVersion ?? '0.17.0') === '0.17.0',
        });
        expect(harness.stopCalls()).toBe(1);
        expect(harness.workspaceFiles()).toEqual([]);
        expect(harness.activeDiagnosticListeners()).toBe(0);
      } finally {
        harness.cleanup();
      }
    },
    transpileTimeoutMs,
  );

  test.each([
    'missing_payload',
    'missing_projection',
    'wrong_source',
    'wrong_candidate',
    'wrong_server_hash',
    'embedded_mismatch',
  ] as const)(
    'mapped RC producer identity rejects %s through the registered callback',
    async (producer) => {
      const harness = await makeHarness(
        journeySource(),
        Promise.resolve(),
        true,
        0,
        1,
        false,
        {},
        {
          mappedRelease,
          bundledVersion: mappedRelease,
          initializedVersion: mappedRelease,
          producer,
        },
      );
      try {
        await expect(harness.journey.call({ timeout: () => undefined })).rejects.toThrow(
          'candidate_payload_identity',
        );
        const receipt = readReceipt(harness.receiptDirectory);
        expect(receipt.version_expectation).toMatchObject({
          status: 'error',
          source: 'candidate_payload_manifest',
        });
        expect(receipt.product_blockers).toEqual([
          expect.objectContaining({ label: 'candidate_payload_identity' }),
        ]);
        expect(harness.stopCalls()).toBe(1);
        expect(harness.workspaceFiles()).toEqual([]);
        expect(harness.activeDiagnosticListeners()).toBe(0);
      } finally {
        harness.cleanup();
      }
    },
    transpileTimeoutMs,
  );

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
    ['workspace_symbols', 'empty'],
    ['workspace_symbols', 'missing'],
    ['workspace_symbols', 'wrong_subject'],
    ['workspace_symbols', 'wrong_kind'],
    ['workspace_symbols', 'wrong_uri'],
    ['workspace_symbols', 'wrong_range'],
    ['workspace_symbols', 'duplicate'],
    ['workspace_symbols', 'malformed'],
    ['formatting', 'empty'],
    ['formatting', 'missing'],
    ['formatting', 'wrong_text'],
    ['formatting', 'out_of_bounds'],
    ['formatting', 'overlap'],
    ['formatting', 'reject_apply'],
    ['formatting', 'partial_apply'],
    ['formatting', 'requery_edits'],
    ['code_action', 'empty'],
    ['code_action', 'missing'],
    ['code_action', 'wrong_kind'],
    ['code_action', 'wrong_uri'],
    ['code_action', 'wrong_range'],
    ['code_action', 'wrong_text'],
    ['code_action', 'wrong_diagnostic'],
    ['code_action', 'wrong_diagnostic_range'],
    ['code_action', 'duplicate'],
    ['code_action', 'editless_competitor'],
    ['code_action', 'editless_only'],
    ['code_action', 'editless_requery'],
    ['code_action', 'command'],
    ['code_action', 'disabled'],
    ['code_action', 'reject_apply'],
    ['code_action', 'partial_apply'],
    ['code_action', 'stale_requery'],
    ['code_action', 'stale_diagnostics'],
    ['code_action', 'empty_diagnostics'],
    ['code_action', 'missing_event'],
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
            result: expect.objectContaining({
              status: ['stale_diagnostics', 'empty_diagnostics', 'missing_event'].includes(control)
                ? 'error'
                : 'wrong_answer',
            }),
          }),
        ]);
        if (provider === 'code_action') {
          const action = (receipt.requests as Record<string, unknown>).code_action;
          if (control === 'duplicate' || control === 'editless_competitor') {
            expect(action).toMatchObject({ offered_fix_count: 2 });
          }
          if (control === 'editless_only' || control === 'wrong_diagnostic_range') {
            expect(action).toMatchObject({ offered_fix_count: 1 });
          }
          if (control === 'editless_requery') {
            expect(action).toMatchObject({ offered_fix_count: 1, requery_fix_count: 1 });
          }
        }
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
    'semantic receipts bind applied bytes and fresh requery through the registered callback',
    async () => {
      const harness = await makeHarness(journeySource(), Promise.resolve(), true, 0, 1);
      try {
        await harness.journey.call({ timeout: () => undefined });
        const receipt = readReceipt(harness.receiptDirectory);
        const requests = receipt.requests as Record<string, unknown>;
        expect(receipt.product_blockers).toEqual([]);
        expect(requests.formatting).toMatchObject({
          status: 'ok',
          source_sha256: '21e9a2415dd20a598490a1c9fc62135d9a875e4567b71492168f2b4d49a9f3ba',
          expected_sha256: 'ee109372cef9c10cde0b2d8387b7097b3e52c64967a403887e60c26d4baf0317',
          applied_sha256: 'ee109372cef9c10cde0b2d8387b7097b3e52c64967a403887e60c26d4baf0317',
          options: { tabSize: 4, insertSpaces: true },
          before_version: 1,
          after_version: 2,
          edit_count: 1,
          requery_edit_count: 0,
        });
        const symbols = requests.workspace_symbols as {
          query: string;
          expected: unknown;
          observed: unknown;
        };
        expect(symbols).toMatchObject({ status: 'ok', expected: { kind: 11 } });
        expect(symbols.query).toMatch(/^packaged_workspace_probe_[0-9a-f]{32}$/);
        expect(symbols.observed).toEqual([symbols.expected]);
        expect(requests.code_action).toMatchObject({
          status: 'ok',
          expected_code: 'PL002',
          offered_fix_count: 1,
          source_sha256: 'af18c82992297b9b2c595cca85f55aa86d4899cce1e83408369ae07b6240df4d',
          expected_sha256: 'b91510f213d9eb64e68db05ade87ccdcc6c48ec648dab0eab86e502e4907b2cc',
          applied_sha256: 'b91510f213d9eb64e68db05ade87ccdcc6c48ec648dab0eab86e502e4907b2cc',
          requery_source_sha256: '4ac76d6d9f8f8122dd8ee5502f2edf6bee57419b9f1267025bc5c022a2f3981b',
          before_version: 2,
          applied_version: 3,
          after_version: 4,
          before_code_count: 1,
          after_code_count: 0,
          fresh_diagnostic_code: 'PL102',
          fresh_diagnostic_symbol: '$packaged_action_after',
          fresh_diagnostic_count: 1,
          requery_fix_count: 0,
          diagnostic_report_version: 'not_exposed_by_public_vscode_api',
        });
        expect(
          harness.calls.filter((command) => command === 'vscode.executeFormatDocumentProvider'),
        ).toHaveLength(2);
        expect(
          harness.calls.filter((command) => command === 'vscode.executeCodeActionProvider'),
        ).toHaveLength(2);
        expect(
          harness.calls.filter((command) => command === 'vscode.executeWorkspaceSymbolProvider'),
        ).toHaveLength(1);
        expect(harness.activeDiagnosticListeners()).toBe(0);
        expect(harness.stopCalls()).toBe(1);
        expect(harness.workspaceFiles()).toEqual([]);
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
        assertAllDocumentsReachedReadiness(harness.readinessArguments);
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
        assertAllDocumentsReachedReadiness(harness.readinessArguments);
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
