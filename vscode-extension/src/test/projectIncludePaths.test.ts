import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import * as vscode from 'vscode';
import { projectIncludeArgs, projectIncludePaths } from '../projectIncludePaths';
import { failureLine, proveArguments } from '../testAdapter';

const getConfiguration = vscode.workspace.getConfiguration as jest.Mock;
const getWorkspaceFolder = vscode.workspace.getWorkspaceFolder as jest.Mock;

describe('project include paths', () => {
  let root: string;
  let original: ((...args: unknown[]) => unknown) | undefined;

  function configure(includePaths?: unknown): void {
    getConfiguration.mockImplementation(() => ({
      get: (key: string, fallback: unknown) =>
        key === 'includePaths' && includePaths !== undefined ? includePaths : fallback,
      inspect: () => undefined,
    }));
  }

  beforeEach(() => {
    original = getConfiguration.getMockImplementation() as typeof original;
    root = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-include-'));
    getWorkspaceFolder.mockReturnValue({ uri: { fsPath: root } });
    configure();
  });

  afterEach(() => {
    getConfiguration.mockImplementation(original as never);
    getWorkspaceFolder.mockReturnValue(undefined);
    fs.rmSync(root, { recursive: true, force: true });
  });

  const inProject = (...parts: string[]) => vscode.Uri.file(path.join(root, ...parts));

  test('uses the default folders that exist', () => {
    fs.mkdirSync(path.join(root, 'lib'));

    expect(projectIncludePaths(inProject('t', 'a.t'))).toEqual([path.join(root, 'lib')]);
    expect(projectIncludeArgs(inProject('t', 'a.t'))).toEqual(['-I', path.join(root, 'lib')]);
  });

  test('ignores entries that leave the project, name it, or are not text', () => {
    fs.mkdirSync(path.join(root, 'inc'));
    fs.mkdirSync(path.join(root, '..inc'));
    configure(['inc', './inc', '..inc', '.', '..', os.tmpdir(), 7, ' ']);

    expect(projectIncludePaths(inProject('a.pl'))).toEqual([
      path.join(root, 'inc'),
      path.join(root, '..inc'),
    ]);
  });

  test('adds nothing for a file outside any folder', () => {
    getWorkspaceFolder.mockReturnValue(undefined);

    expect(projectIncludeArgs(inProject('a.pl'))).toEqual([]);
  });

  test('prove gets the folders before the test it runs', () => {
    fs.mkdirSync(path.join(root, 'lib'));
    const file = inProject('t', 'a.t');
    const options = ['-v', '--nocolor', '-I', path.join(root, 'lib')];

    expect(proveArguments(file, false)).toEqual([...options, file.fsPath]);
    expect(proveArguments(file, true)).toEqual([...options, '-']);
  });
});

describe('where a failed test is marked', () => {
  const cwd = path.resolve('/work');
  const file = path.join(cwd, 't', 'cart.t');

  test.each([
    ["#   Failed test 'total'\n#   at t/cart.t line 15.\n#   at t/cart.t line 20.", 14],
    [`Died at ${path.join(cwd, 'lib', 'Cart.pm')} line 3.\nfailed at ${file} line 4.`, 3],
    ['Died at lib/Cart.pm line 3.', 0],
    // A warning before the failed check, with and without a name.
    [
      "Use of uninitialized value at t/cart.t line 2.\n\n#   Failed test 'total'\n#   at t/cart.t line 4.",
      3,
    ],
    ['odd at t/cart.t line 2.\n#   Failed test at t/cart.t line 4.', 3],
    // The check failed in a helper; the next one failed here.
    [
      "#   Failed test 'a'\n#   at t/lib/H.pm line 9.\n#   Failed test 'b'\n#   at t/cart.t line 6.",
      5,
    ],
    // `die` ends the output, and its text may contain "at".
    ['odd at t/cart.t line 2.\nno data at start at t/cart.t line 3.', 2],
    // A stack trace names the nearest call in the test first.
    [
      'bad at lib/Cart.pm line 3.\n\tCart::add(1) called at t/cart.t line 5\n\tmain::go() called at t/cart.t line 9',
      4,
    ],
    // The first of several errors in a file that does not compile.
    [
      'Global symbol "$a1" at t/cart.t line 3.\nGlobal symbol "$a2" at t/cart.t line 7.\nExecution of t/cart.t aborted due to compilation errors.',
      2,
    ],
    ['', 0],
  ])('%j', (stderr, line) => {
    expect(failureLine(stderr, file, cwd)).toBe(line);
  });
});
