import * as assert from 'assert';
import * as fs from 'fs';
import * as path from 'path';
import * as vscode from 'vscode';
import {
  bundledBinaryPath,
  pathsEquivalent,
  platformLabel,
  sha256,
  withTimeout,
  type ReceiptValue,
} from './journeySupport';

/**
 * Shared start and receipt for the installed capability journeys (#17126)
 * registered in `scripts/installed-journeys.js`.
 */

export interface InstalledExtensionApi {
  getLanguageClientStartupMetrics: () => ReceiptValue;
  waitForActiveDocumentReady: (uri: string, timeoutMs?: number) => Promise<void>;
}

export function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/**
 * Open a file the way a user does. `workspace.openTextDocument` would keep its
 * text open for minutes after the tab closes, so closing it would not be seen.
 */
export async function openInEditor(file: string): Promise<vscode.TextDocument> {
  const uri = vscode.Uri.file(file);
  await vscode.commands.executeCommand('vscode.open', uri);
  const document = vscode.window.activeTextEditor?.document;
  assert.ok(document && document.uri.fsPath === uri.fsPath, `${file} did not open`);
  return document;
}

/** Activate the installed extension on `document` and require its bundled server to be running. */
export async function startInstalledExtension(
  document: vscode.TextDocument,
  timeoutMs = 90_000,
): Promise<{ api: InstalledExtensionApi; identity: ReceiptValue }> {
  const deadline = Date.now() + timeoutMs;
  const extension = vscode.extensions.getExtension('EffortlessMetrics.perl-lsp-rs');
  assert.ok(extension, 'the packaged extension is not installed');
  const api = (await withTimeout(
    'installed extension activation',
    extension.activate(),
    timeoutMs,
  )) as InstalledExtensionApi;
  await vscode.window.showTextDocument(document);
  for (;;) {
    const state = api.getLanguageClientStartupMetrics().lifecycle_state;
    if (state === 'running') break;
    assert.ok(
      state !== 'failed' && state !== 'stopped' && Date.now() < deadline,
      `language server did not reach running: ${JSON.stringify(api.getLanguageClientStartupMetrics())}`,
    );
    await delay(100);
  }
  await api.waitForActiveDocumentReady(document.uri.toString(), Math.max(1, deadline - Date.now()));

  const startup = api.getLanguageClientStartupMetrics();
  const serverPath = bundledBinaryPath(extension.extensionPath);
  assert.equal(startup.binary_resolution_source, 'bundled');
  assert.ok(pathsEquivalent(startup.binary_resolution_path, serverPath));
  return {
    api,
    identity: {
      binary_resolution_source: startup.binary_resolution_source,
      binary_resolution_status: startup.binary_resolution_status,
      binary_resolution_path: startup.binary_resolution_path,
      installed_server_sha256: sha256(serverPath),
      extension_version: extension.packageJSON?.version ?? null,
    },
  };
}

/** Write the receipt the runner binds to this run. Call only after every assertion has passed. */
export function writeInstalledJourneyReceipt(
  identity: ReceiptValue,
  observations: ReceiptValue[],
): void {
  const receiptPath = process.env.PERL_LSP_INSTALLED_JOURNEY_RECEIPT;
  if (!receiptPath) return;
  fs.mkdirSync(path.dirname(receiptPath), { recursive: true });
  const temporary = `${receiptPath}.tmp-${process.pid}`;
  fs.writeFileSync(
    temporary,
    `${JSON.stringify(
      {
        schema_version: 'installed_journey.v1',
        journey: process.env.PERL_LSP_INSTALLED_JOURNEY ?? null,
        run_id: process.env.PERL_LSP_INSTALLED_JOURNEY_RUN_ID ?? null,
        outcome: 'completed',
        source_revision: process.env.PERL_LSP_CURRENT_SOURCE_SHA ?? null,
        server_source_revision: process.env.PERL_LSP_SERVER_SOURCE_SHA ?? null,
        vsix_sha256: process.env.PERL_LSP_VSIX_SHA256 ?? null,
        platform: platformLabel(),
        vscode_version: vscode.version,
        ...identity,
        observations,
      },
      null,
      2,
    )}\n`,
  );
  fs.renameSync(temporary, receiptPath);
}

/** A target as `file name:line:start-end`, with zero-based UTF-16 columns. */
export function describeTarget(uri: vscode.Uri, range: vscode.Range): string {
  return range.isSingleLine
    ? `${path.basename(uri.fsPath)}:${range.start.line}:${range.start.character}-${range.end.character}`
    : `${path.basename(uri.fsPath)}:${range.start.line}:${range.start.character}-${range.end.line}:${range.end.character}`;
}

export async function definitionTargets(
  uri: vscode.Uri,
  position: vscode.Position,
): Promise<string[]> {
  const answer = await withTimeout(
    'definition',
    vscode.commands.executeCommand<Array<vscode.Location | vscode.LocationLink>>(
      'vscode.executeDefinitionProvider',
      uri,
      position,
    ),
    15_000,
  );
  return (answer ?? [])
    .map((target) =>
      'targetUri' in target
        ? describeTarget(target.targetUri, target.targetSelectionRange ?? target.targetRange)
        : describeTarget(target.uri, target.range),
    )
    .sort();
}

export function diagnosticSummaries(uri: vscode.Uri): string[] {
  return vscode.languages
    .getDiagnostics(uri)
    .map((diagnostic) => {
      const code =
        typeof diagnostic.code === 'object' && diagnostic.code !== null
          ? diagnostic.code.value
          : diagnostic.code;
      return `${String(code)}@${diagnostic.range.start.line}:${diagnostic.range.start.character}-${diagnostic.range.end.character}`;
    })
    .sort();
}

/** Poll until `observe` returns exactly `expected`; the last answer is reported on timeout. */
export async function eventually<T>(
  label: string,
  observe: () => T | PromiseLike<T>,
  expected: T,
  timeoutMs = 20_000,
): Promise<number> {
  const started = Date.now();
  for (;;) {
    const observed = await observe();
    try {
      assert.deepStrictEqual(observed, expected);
      return Date.now() - started;
    } catch {
      if (Date.now() - started >= timeoutMs) {
        assert.deepStrictEqual(observed, expected, `${label} after ${timeoutMs}ms`);
      }
    }
    await delay(100);
  }
}
