import * as assert from 'assert';
import * as fs from 'fs';
import * as path from 'path';
import * as vscode from 'vscode';
import {
  eventually,
  startInstalledExtension,
  writeInstalledJourneyReceipt,
  type InstalledExtensionApi,
} from './installedJourneySupport';
import { observeExtensionPrompts, type PromptObserver } from './installedPromptObserver';
import type { ReceiptValue } from './journeySupport';

/**
 * A small project and its installed extension, shared by the journeys that each prove one
 * everyday check of #17126.
 */

const MODULE = [
  'package Everyday::Basket;',
  'use strict;',
  'use warnings;',
  '',
  'sub new { my ($class) = @_; return bless { prices => [] }, $class; }',
  '',
  'sub total_price {',
  '    my ($self) = @_;',
  '    my $sum = 0;',
  '    $sum += $_ for @{ $self->{prices} };',
  '    return $sum;',
  '}',
  '',
  '1;',
  '',
].join('\n');

/** Nothing opens or loads this module, so only the project index can know its function. */
const UNUSED_MODULE =
  'package Everyday::Unused;\nuse strict;\nuse warnings;\n\nsub known_to_the_index { return 1; }\n\n1;\n';

export const EVERYDAY_SCRIPT = [
  'use strict;',
  'use warnings;',
  "use lib 'lib';",
  'use Everyday::Basket;',
  '',
  'my $basket = Everyday::Basket->new;',
  'my $total = Everyday::Basket::total_price($basket);',
  'print $total, "\\n";',
  '',
].join('\n');

export interface ReadinessApi extends InstalledExtensionApi {
  getActiveDocumentReadiness: () => { indexState: string; fullyReady: boolean };
  stop: () => Promise<void>;
}

export function workspaceRoot(): string {
  const root = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
  assert.ok(root, 'an installed journey needs a workspace folder');
  return root;
}

export function installedExtension(): vscode.Extension<unknown> {
  const extension = vscode.extensions.getExtension('EffortlessMetrics.perl-lsp-rs');
  assert.ok(extension, 'the packaged extension is not installed');
  return extension;
}

/** Wait for the whole project, not only the open file. Returns the wait in milliseconds. */
export function projectReady(api: ReadinessApi): Promise<number> {
  return eventually(
    'whole-project readiness',
    () => {
      const { indexState, fullyReady } = api.getActiveDocumentReadiness();
      return { indexState, fullyReady };
    },
    { indexState: 'ready', fullyReady: true },
    60_000,
  );
}

/** The text of `Perl: Show Workspace Status`, where a user looks to see if results count. */
export async function workspaceStatus(prompts: PromptObserver): Promise<string> {
  const mark = prompts.prompts.length;
  const shown = (): string | undefined =>
    prompts.since(mark).find((prompt) => prompt.message.startsWith('Perl LSP workspace status'))
      ?.message;
  void vscode.commands.executeCommand('perl-lsp.showWorkspaceStatus');
  await eventually('workspace status message', () => shown() !== undefined, true);
  await vscode.commands.executeCommand('notifications.clearAll');
  return shown() ?? '';
}

export class EverydayProject {
  private readonly scriptPath = path.join(workspaceRoot(), 'everyday.pl');
  private readonly moduleDirectory = path.join(workspaceRoot(), 'lib', 'Everyday');

  private constructor(
    public readonly document: vscode.TextDocument,
    public readonly api: ReadinessApi,
    public readonly prompts: PromptObserver,
    private readonly identity: ReceiptValue,
  ) {}

  public static async open(): Promise<EverydayProject> {
    const root = workspaceRoot();
    fs.mkdirSync(path.join(root, 'lib', 'Everyday'), { recursive: true });
    fs.writeFileSync(path.join(root, 'lib', 'Everyday', 'Basket.pm'), MODULE);
    fs.writeFileSync(path.join(root, 'lib', 'Everyday', 'Unused.pm'), UNUSED_MODULE);
    fs.writeFileSync(path.join(root, 'everyday.pl'), EVERYDAY_SCRIPT);
    const extension = installedExtension();
    assert.equal(extension.isActive, false, 'startup messages must be observed from the beginning');
    const prompts = observeExtensionPrompts(extension);
    const document = await vscode.workspace.openTextDocument(path.join(root, 'everyday.pl'));
    const { api, identity } = await startInstalledExtension(document);
    return new EverydayProject(document, api as ReadinessApi, prompts, identity);
  }

  /** Replace the whole script in one edit, without saving. */
  public async edit(text: string): Promise<void> {
    const change = new vscode.WorkspaceEdit();
    const end = this.document.lineAt(this.document.lineCount - 1).range.end;
    change.replace(this.document.uri, new vscode.Range(new vscode.Position(0, 0), end), text);
    assert.ok(await vscode.workspace.applyEdit(change));
    assert.equal(this.document.getText(), text);
  }

  public positionAfter(text: string): vscode.Position {
    const index = this.document.getText().lastIndexOf(text);
    assert.notEqual(index, -1, `the document must contain ${text}`);
    return this.document.positionAt(index + text.length);
  }

  public async close(passed: boolean, observations: ReceiptValue[]): Promise<void> {
    this.prompts.dispose();
    await vscode.window.showTextDocument(this.document);
    await vscode.commands.executeCommand('workbench.action.files.revert');
    await vscode.commands.executeCommand('workbench.action.closeAllEditors');
    fs.rmSync(this.scriptPath, { force: true });
    fs.rmSync(this.moduleDirectory, { recursive: true, force: true });
    if (passed) writeInstalledJourneyReceipt(this.identity, observations);
  }
}
