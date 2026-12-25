import * as assert from 'assert';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import * as vscode from 'vscode';
import {
  bundledBinaryPath,
  pathsEquivalent,
  receiptsDir,
  sha256,
  waitForStartupMetrics,
  withTimeout,
  type ReceiptValue,
} from './journeySupport';

/**
 * Shared steps for the installed checks that #17126 lists as `result_state_distinctions`,
 * `native_only_critic` and `doctor_optional_tools`. Everything here runs inside a real VS Code
 * against the installed extension and the server packaged with it.
 */

const EXTENSION_ID = 'EffortlessMetrics.perl-lsp-rs';
const OPTIONAL_TOOLS = ['perltidy', 'perlcritic'] as const;
type OptionalTool = (typeof OPTIONAL_TOOLS)[number];

export interface ReadinessSnapshot {
  readonly generation: number;
  readonly indexState: string;
  readonly fullyReady: boolean;
}

interface InstalledApi {
  getLanguageClientStartupMetrics(): ReceiptValue;
  getActiveDocumentReadiness(): ReadinessSnapshot;
  waitForActiveDocumentReady(uri: string, timeoutMs?: number): Promise<void>;
}

export interface InstalledExtension {
  readonly extension: vscode.Extension<InstalledApi>;
  readonly api: InstalledApi;
  readonly serverPath: string;
}

export async function waitUntil(
  label: string,
  timeoutMs: number,
  condition: () => boolean | Promise<boolean>,
): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!(await condition())) {
    if (Date.now() >= deadline) throw new Error(`${label} did not happen within ${timeoutMs}ms`);
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
}

export function workspaceRoot(): string {
  const root = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
  assert.ok(root, 'installed checks need an open workspace folder');
  return root;
}

/** Use the packaged server with every critic setting at the value a new user has. */
export async function activateInstalledExtension(): Promise<InstalledExtension> {
  const extension = vscode.extensions.getExtension<InstalledApi>(EXTENSION_ID);
  assert.ok(extension, 'the extension under test must be installed');
  const config = vscode.workspace.getConfiguration('perl-lsp');
  await config.update('autoDownload', false, vscode.ConfigurationTarget.Global);
  await config.update('serverPath', undefined, vscode.ConfigurationTarget.Global);
  await config.update('critic.enabled', undefined, vscode.ConfigurationTarget.Global);
  const api = await withTimeout('extension activation', extension.activate(), 90_000);
  return { extension, api, serverPath: bundledBinaryPath(extension.extensionPath) };
}

/** Open a document and return once the packaged server is the one that is running. */
export async function openWithPackagedServer(
  installed: InstalledExtension,
  file: string,
): Promise<vscode.TextDocument> {
  const document = await vscode.workspace.openTextDocument(file);
  await vscode.window.showTextDocument(document, { preview: false });
  await waitUntil(
    'language server start',
    60_000,
    () => installed.api.getLanguageClientStartupMetrics().lifecycle_state === 'running',
  );
  const metrics = await waitForStartupMetrics(
    () => installed.api.getLanguageClientStartupMetrics(),
    60_000,
  );
  assert.equal(metrics.binary_resolution_source, 'bundled', JSON.stringify(metrics));
  assert.ok(
    pathsEquivalent(metrics.binary_resolution_path, installed.serverPath),
    `the running server must be the packaged one: ${JSON.stringify(metrics)}`,
  );
  return document;
}

/**
 * Return once `document` is the active editor, because a command run any earlier acts on something
 * else. Showing the output panel takes focus a moment after its command returns, so keep asking.
 */
export async function focusDocument(document: vscode.TextDocument): Promise<void> {
  await waitUntil(`focus on ${document.uri.toString()}`, 10_000, async () => {
    await vscode.window.showTextDocument(document, { preview: false });
    await new Promise((resolve) => setTimeout(resolve, 100));
    return vscode.window.activeTextEditor?.document === document;
  });
}

/** Restart through the user's command and wait for the replacement to serve the document. */
export async function restartServer(
  installed: InstalledExtension,
  document: vscode.TextDocument,
): Promise<void> {
  const before = installed.api.getActiveDocumentReadiness().generation;
  await withTimeout('server restart', vscode.commands.executeCommand('perl-lsp.restart'), 60_000);
  await waitUntil(
    'replacement server start',
    60_000,
    () => installed.api.getActiveDocumentReadiness().generation > before,
  );
  await installed.api.waitForActiveDocumentReady(document.uri.toString(), 60_000);
}

/** The Perl output panel, exactly as the user reads it. */
export async function perlOutput(): Promise<string> {
  await vscode.commands.executeCommand('perl-lsp.showOutput');
  let output: vscode.TextDocument | undefined;
  await waitUntil('Perl output panel', 10_000, () => {
    output = vscode.workspace.textDocuments.find(
      (document) =>
        document.uri.scheme === 'output' &&
        document.uri.toString().toLowerCase().includes(EXTENSION_ID.toLowerCase()),
    );
    return output !== undefined;
  });
  assert.ok(output);
  return output.getText();
}

/** Wait for a line the product writes after `start`, and return the text written since then. */
export async function perlOutputAfter(
  start: number,
  expected: RegExp,
  timeoutMs = 10_000,
): Promise<string> {
  let written = '';
  await waitUntil(`Perl output matching ${String(expected)}`, timeoutMs, async () => {
    written = (await perlOutput()).slice(start);
    return expected.test(written);
  });
  return written;
}

export function replaceDocument(document: vscode.TextDocument, text: string): Thenable<boolean> {
  const edit = new vscode.WorkspaceEdit();
  edit.replace(document.uri, new vscode.Range(0, 0, document.lineCount, 0), text);
  return vscode.workspace.applyEdit(edit);
}

/** Record what this check saw, bound to the exact package and server that produced it. */
export function writeCheckReceipt(
  check: string,
  installed: InstalledExtension,
  outcome: 'completed' | 'failed',
  observations: ReceiptValue,
): void {
  const receipt = {
    schema_version: 'installed_check.v1',
    check,
    outcome,
    vscode_version: vscode.version,
    platform: process.platform,
    architecture: process.arch,
    extension_version: (installed.extension.packageJSON as { version?: unknown }).version,
    vsix_sha256: process.env.PERL_LSP_VSIX_SHA256 ?? null,
    server_sha256: sha256(installed.serverPath),
    observations,
  };
  fs.writeFileSync(
    path.join(receiptsDir(), `${check}_receipt.json`),
    `${JSON.stringify(receipt, null, 2)}\n`,
  );
}

function executableOn(directory: string, name: string): boolean {
  const names =
    process.platform === 'win32'
      ? ['.exe', '.com', '.cmd', '.bat', ''].map((suffix) => name + suffix)
      : [name];
  return names.some((candidate) => fs.existsSync(path.join(directory, candidate)));
}

/**
 * Controls whether `perltidy` and `perlcritic` can be found by the extension and by every server
 * it starts afterwards. The stand-ins write each call to a log. The `perlcritic` stand-in, and a
 * stand-in `Perl::Critic` module, also report a made-up violation, so using either one would both
 * leave a log line and change the results.
 */
export class OptionalPerlTools {
  private readonly directory = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-optional-tools-'));
  private readonly bin = path.join(this.directory, 'bin');
  private readonly lib = path.join(this.directory, 'lib');
  private readonly log = path.join(this.directory, 'calls.log');
  private readonly saved = {
    PATH: process.env.PATH,
    PERL5LIB: process.env.PERL5LIB,
    SHELL: process.env.SHELL,
  };

  constructor() {
    fs.mkdirSync(this.bin, { recursive: true });
    fs.mkdirSync(path.join(this.lib, 'Perl'), { recursive: true });
    fs.writeFileSync(this.log, '');
    this.writeStandIn('perltidy', 'This is perltidy, v20250105', 0);
    this.writeStandIn(
      'perlcritic',
      'made-up external violation at line 1, column 1. (Severity: 5)',
      2,
    );
    fs.writeFileSync(
      path.join(this.lib, 'Perl', 'Critic.pm'),
      [
        'package Perl::Critic;',
        `open my $log, '>>', '${this.log.replaceAll('\\', '/')}' or die $!;`,
        'print {$log} "Perl::Critic module loaded\\n";',
        'close $log;',
        '1;',
        '',
      ].join('\n'),
    );
  }

  private writeStandIn(tool: OptionalTool, output: string, exitCode: number): void {
    if (process.platform === 'win32') {
      fs.writeFileSync(
        path.join(this.bin, `${tool}.cmd`),
        `@echo off\r\n>>"${this.log}" echo ${tool} %*\r\necho ${output.replace(/[()]/g, '^$&')}\r\nexit /b ${exitCode}\r\n`,
      );
      return;
    }
    fs.writeFileSync(
      path.join(this.bin, tool),
      `#!/bin/sh\nprintf '%s\\n' "${tool} $*" >> '${this.log}'\nprintf '%s\\n' '${output}'\nexit ${exitCode}\n`,
      { mode: 0o755 },
    );
  }

  makeAbsent(): void {
    process.env.PATH = (this.saved.PATH ?? '')
      .split(path.delimiter)
      .filter((directory) => directory && !OPTIONAL_TOOLS.some((t) => executableOn(directory, t)))
      .join(path.delimiter);
    if (this.saved.PERL5LIB === undefined) delete process.env.PERL5LIB;
    else process.env.PERL5LIB = this.saved.PERL5LIB;
    // The health check retries a missing tool through a login shell, which rebuilds PATH and could
    // find a copy that was filtered out above.
    delete process.env.SHELL;
    for (const tool of OPTIONAL_TOOLS)
      assert.equal(this.find(tool), undefined, `${tool} must be absent`);
  }

  makePresent(): void {
    this.makeAbsent();
    process.env.PATH = [this.bin, process.env.PATH].join(path.delimiter);
    process.env.PERL5LIB = [this.lib, this.saved.PERL5LIB].filter(Boolean).join(path.delimiter);
    for (const tool of OPTIONAL_TOOLS)
      assert.equal(this.find(tool), this.bin, `${tool} must be found`);
  }

  private find(tool: OptionalTool): string | undefined {
    return (process.env.PATH ?? '')
      .split(path.delimiter)
      .find((directory) => directory && executableOn(directory, tool));
  }

  /** Every stand-in call so far. */
  calls(): string[] {
    return fs.readFileSync(this.log, 'utf8').split(/\r?\n/).filter(Boolean);
  }

  clearCalls(): void {
    fs.writeFileSync(this.log, '');
  }

  /** The stand-in as a path, for proving that a call really is recorded. */
  standIn(tool: OptionalTool): string {
    return path.join(this.bin, process.platform === 'win32' ? `${tool}.cmd` : tool);
  }

  /** Whether a running server inherited the stand-ins. Linux only: `/proc` is the evidence. */
  visibleTo(pid: number): boolean | 'not_observable' {
    if (process.platform !== 'linux') return 'not_observable';
    const environment = fs.readFileSync(`/proc/${pid}/environ`, 'utf8').split('\0');
    const value = environment.find((entry) => entry.startsWith('PATH='))?.slice('PATH='.length);
    return (value ?? '').split(path.delimiter).includes(this.bin);
  }

  dispose(): void {
    for (const [name, value] of Object.entries(this.saved)) {
      if (value === undefined) delete process.env[name];
      else process.env[name] = value;
    }
    fs.rmSync(this.directory, { recursive: true, force: true });
  }
}
