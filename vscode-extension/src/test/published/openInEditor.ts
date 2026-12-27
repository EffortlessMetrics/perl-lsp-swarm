import * as assert from 'assert';
import * as vscode from 'vscode';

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
