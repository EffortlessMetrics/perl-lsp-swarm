import * as vscode from 'vscode';
import {
  CodeLensActions,
  VSCODE_RUN_SCRIPT_COMMAND,
  VSCODE_SHOW_REFERENCES_COMMAND,
  runScriptCommand,
  showReferencesCommand,
} from '../codeLensActions';
import { VSCODE_DEBUG_TEST_COMMAND, VSCODE_RUN_TEST_COMMAND } from '../debugAdapter';

const FILE = 'file:///work/t/cart.t';

function documentWith(...lines: string[]): vscode.TextDocument {
  return {
    uri: vscode.Uri.parse(FILE),
    lineCount: lines.length,
    lineAt: (line: number) => ({ text: lines[line] }),
  } as unknown as vscode.TextDocument;
}

function clicked(command: string, args?: unknown[], data?: unknown) {
  const range = new vscode.Range(0, 0, 0, 3);
  return { range, command: { title: 'T', command, ...(args ? { arguments: args } : {}) }, data };
}

describe('links above the code', () => {
  beforeEach(() => jest.clearAllMocks());

  test.each([
    ['perl.runTest', [`${FILE}::test_a`], VSCODE_RUN_TEST_COMMAND, [`${FILE}::test_a`]],
    ['perl.debugTest', [`${FILE}::test_a`], VSCODE_DEBUG_TEST_COMMAND, [`${FILE}::test_a`]],
    ['perl.runTestFile', [FILE], VSCODE_RUN_TEST_COMMAND, [FILE]],
    ['perl.debugTestFile', [FILE], VSCODE_DEBUG_TEST_COMMAND, [FILE]],
    ['perl.runSubtest', ['adds an item'], VSCODE_RUN_TEST_COMMAND, [FILE]],
    ['perl.runScript', [FILE], VSCODE_RUN_SCRIPT_COMMAND, [FILE]],
    ['perl.runScript', undefined, VSCODE_RUN_SCRIPT_COMMAND, [FILE]],
  ])('%s with %j runs in the editor', (server, args, command, expected) => {
    const [lens] = new CodeLensActions().fromDocument([clicked(server, args)], documentWith(''));

    expect(lens?.command).toEqual({ title: 'T', command, arguments: expected });
  });

  test('leaves commands it does not know alone', () => {
    const lens = clicked('perl.goToDefinition', [1]);

    expect(new CodeLensActions().fromDocument([lens], documentWith(''))[0]?.command).toEqual({
      title: 'T',
      command: 'perl.goToDefinition',
      arguments: [1],
    });
  });

  test.each([
    ['total', 6],
    ['b', 6],
  ])('a reference count resolved later points at the name in its document: %s', (name, column) => {
    const actions = new CodeLensActions();
    const document = documentWith(`  sub ${name} { }`);
    const unresolved: { range: vscode.Range; data: unknown; command?: vscode.Command } = {
      range: new vscode.Range(0, 2, 0, 15),
      data: { name, kind: 'subroutine' },
    };
    const [provided] = actions.fromDocument([unresolved], document);
    if (!provided) {
      throw new Error('the lens was dropped');
    }

    const answer = { ...clicked('editor.action.findReferences', [0, 2]), range: unresolved.range };
    const resolved = actions.resolved(answer, provided);

    expect(resolved.command?.command).toBe(VSCODE_SHOW_REFERENCES_COMMAND);
    expect(resolved.command?.arguments).toEqual([document.uri, new vscode.Position(0, column)]);
  });

  test('showing references hands the found places to the references view', async () => {
    const execute = vscode.commands.executeCommand as jest.Mock;
    const places = [{ uri: 'a' }];
    execute.mockResolvedValueOnce(places).mockResolvedValueOnce(undefined);
    const uri = vscode.Uri.parse(FILE);
    const position = new vscode.Position(0, 6);

    await showReferencesCommand(uri, position);

    expect(execute.mock.calls).toEqual([
      ['vscode.executeReferenceProvider', uri, position],
      ['editor.action.showReferences', uri, position, places],
    ]);
  });
});

describe('running a script', () => {
  const parse = vscode.Uri.parse;
  const script = { scheme: 'file', fsPath: '/work/bin/shop.pl', toString: () => 'file:///shop' };

  beforeEach(() => {
    jest.clearAllMocks();
    vscode.Uri.parse = (() => script) as never;
    (vscode.workspace.getWorkspaceFolder as jest.Mock).mockReturnValue({
      uri: { fsPath: '/work' },
    });
  });

  afterEach(() => {
    vscode.Uri.parse = parse;
    Object.assign(vscode.workspace, { textDocuments: [] });
    (vscode.workspace.getWorkspaceFolder as jest.Mock).mockReturnValue(undefined);
  });

  test('saves the script and runs it in the terminal from the project folder', async () => {
    const save = jest.fn(async () => true);
    Object.assign(vscode.workspace, { textDocuments: [{ uri: script, isDirty: true, save }] });

    await runScriptCommand('file:///shop');

    expect(save).toHaveBeenCalledTimes(1);
    const task = (vscode.tasks.executeTask as jest.Mock).mock.calls[0]?.[0];
    expect(task?.execution.command).toBe('perl');
    expect(task?.execution.args).toEqual(['/work/bin/shop.pl']);
    expect(task?.execution.options).toEqual({ cwd: '/work' });
  });

  test('does not run an old copy when saving fails', async () => {
    const save = jest.fn(async () => false);
    Object.assign(vscode.workspace, { textDocuments: [{ uri: script, isDirty: true, save }] });

    await runScriptCommand('file:///shop');

    expect(vscode.tasks.executeTask).not.toHaveBeenCalled();
  });

  test('says why a script without a file cannot run', async () => {
    await runScriptCommand(undefined);

    expect(vscode.window.showErrorMessage).toHaveBeenCalledTimes(1);
    expect(vscode.tasks.executeTask).not.toHaveBeenCalled();
  });
});
