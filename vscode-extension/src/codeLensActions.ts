import * as vscode from 'vscode';
import { VSCODE_DEBUG_TEST_COMMAND, VSCODE_RUN_TEST_COMMAND } from './debugAdapter';
import { projectIncludeArgs } from './projectIncludePaths';

export const VSCODE_RUN_SCRIPT_COMMAND = 'perl-lsp.runScript';
export const VSCODE_SHOW_REFERENCES_COMMAND = 'perl-lsp.showReferences';

/**
 * Server lens commands and the extension commands that carry them out.
 *
 * The server runs these commands too, but only returns data that nothing in
 * VS Code displays, so a click looked like it did nothing (#18435). `prove`
 * can only run whole files, so a subtest lens runs its file; the Test Explorer
 * then shows the result of each subtest.
 */
const EXTENSION_COMMANDS: ReadonlyMap<string, string> = new Map([
  ['perl.debugTest', VSCODE_DEBUG_TEST_COMMAND],
  ['perl.debugTestFile', VSCODE_DEBUG_TEST_COMMAND],
  ['perl.runTest', VSCODE_RUN_TEST_COMMAND],
  ['perl.runTestFile', VSCODE_RUN_TEST_COMMAND],
  ['perl.runSubtest', VSCODE_RUN_TEST_COMMAND],
  ['perl.runScript', VSCODE_RUN_SCRIPT_COMMAND],
]);

type LensLike = { range?: unknown; command?: vscode.Command; data?: unknown };

/** Turns the server's code lenses into lenses that work when clicked. */
export class CodeLensActions {
  /** Which document an unresolved lens came from; resolving is not told. */
  private readonly documents = new WeakMap<object, vscode.TextDocument>();

  fromDocument<T extends LensLike>(lenses: T[], document: vscode.TextDocument): T[] {
    return lenses.map((lens) => {
      const rewritten = this.rewrite(lens, document);
      this.documents.set(rewritten, document);
      return rewritten;
    });
  }

  resolved<T extends LensLike>(lens: T, original: LensLike): T {
    return this.rewrite(lens, this.documents.get(original), original.data);
  }

  private rewrite<T extends LensLike>(
    lens: T,
    document: vscode.TextDocument | undefined,
    data: unknown = lens.data,
  ): T {
    const command = lens.command;
    if (!command) {
      return lens;
    }

    if (command.command === 'editor.action.findReferences' && document) {
      const position = symbolPosition(lens, document, data);
      if (position) {
        lens.command = {
          ...command,
          command: VSCODE_SHOW_REFERENCES_COMMAND,
          arguments: [document.uri, position],
        };
      }
      return lens;
    }

    const replacement = EXTENSION_COMMANDS.get(command.command);
    if (replacement) {
      const [target] = (command.arguments ?? []) as unknown[];
      // Before its first parse the server names a subtest without its file.
      const needsFile = command.command === 'perl.runSubtest' || target === undefined;
      const args = needsFile && document ? [document.uri.toString()] : command.arguments;
      lens.command = {
        ...command,
        command: replacement,
        ...(args ? { arguments: args } : {}),
      };
    }
    return lens;
  }
}

/** Where the lens's symbol is named. The lens itself starts at `sub` or `package`. */
function symbolPosition(
  lens: LensLike,
  document: vscode.TextDocument,
  data: unknown,
): vscode.Position | undefined {
  const start = (lens.range as vscode.Range | undefined)?.start;
  if (!start || start.line >= document.lineCount) {
    return undefined;
  }
  const name = (data as { name?: unknown } | undefined)?.name;
  // After the keyword, so that `sub b` does not find the `b` of `sub`.
  const text = document.lineAt(start.line).text;
  const keyword = /^\S+\s+/.exec(text.slice(start.character))?.[0] ?? '';
  const found =
    typeof name === 'string' ? text.indexOf(name, start.character + keyword.length) : -1;
  return found < 0 ? start : new vscode.Position(start.line, found);
}

/** Show the references the lens counted, in the editor's references view. */
export async function showReferencesCommand(
  uri: vscode.Uri,
  position: vscode.Position,
): Promise<void> {
  const locations = await vscode.commands.executeCommand<vscode.Location[]>(
    'vscode.executeReferenceProvider',
    uri,
    position,
  );
  await vscode.commands.executeCommand(
    'editor.action.showReferences',
    uri,
    position,
    locations ?? [],
  );
}

/** Run a script in the terminal, where it can print, read input and be stopped. */
export async function runScriptCommand(target: unknown): Promise<void> {
  if (typeof target !== 'string' || target === '') {
    void vscode.window.showErrorMessage('Cannot run this script: its file is not known.');
    return;
  }
  const uri = vscode.Uri.parse(target);
  if (uri.scheme !== 'file') {
    void vscode.window.showWarningMessage('Save the script to a file before you run it.');
    return;
  }
  const document = vscode.workspace.textDocuments.find(
    (open) => open.uri.toString() === uri.toString(),
  );
  if (document?.isDirty && !(await document.save())) {
    return;
  }

  const folder = vscode.workspace.getWorkspaceFolder(uri);
  const execution = new vscode.ProcessExecution(
    'perl',
    [...projectIncludeArgs(uri), uri.fsPath],
    folder ? { cwd: folder.uri.fsPath } : undefined,
  );
  const task = new vscode.Task(
    { type: 'perl-lsp' },
    folder ?? vscode.TaskScope.Global,
    `Run ${vscode.workspace.asRelativePath(uri, false)}`,
    'perl-lsp',
    execution,
  );
  task.presentationOptions = {
    reveal: vscode.TaskRevealKind.Always,
    panel: vscode.TaskPanelKind.Shared,
    clear: true,
    showReuseMessage: false,
  };
  await vscode.tasks.executeTask(task);
}
