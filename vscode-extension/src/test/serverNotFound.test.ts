import * as vscode from 'vscode';
import { presentServerNotFound } from '../serverNotFound';

const showError = vscode.window.showErrorMessage as jest.Mock;
const execute = vscode.commands.executeCommand as jest.Mock;
const settled = () => new Promise((resolve) => setImmediate(resolve));

const nothingFound = {
  configuredPath: null,
  configuredPathProblem: null,
  downloadFailureReported: false,
};

describe('no language server to start', () => {
  beforeEach(() => {
    jest.clearAllMocks();
    showError.mockResolvedValue(undefined);
  });

  test('adds nothing when the download already explained its failure', () => {
    presentServerNotFound({ ...nothingFound, downloadFailureReported: true });

    expect(showError).not.toHaveBeenCalled();
  });

  test('offers to download when nothing was tried', async () => {
    showError.mockResolvedValue('Download Server');

    presentServerNotFound(nothingFound);
    await settled();

    expect(showError.mock.calls[0]?.slice(1)).toEqual(['Download Server', 'Open Settings']);
    expect(execute).toHaveBeenCalledWith('perl-lsp.reinstall');
  });

  test('names a server path that cannot be used, even after a failed download', async () => {
    showError.mockResolvedValue('Open Settings');

    presentServerNotFound({
      configuredPath: '/opt/perllsp',
      configuredPathProblem: 'is a directory',
      downloadFailureReported: true,
    });
    await settled();

    expect(showError).toHaveBeenCalledWith(
      expect.stringContaining('"/opt/perllsp", which is a directory.'),
      'Open Settings',
    );
    expect(execute).toHaveBeenCalledWith('workbench.action.openSettings', 'perl-lsp.serverPath');
  });
});
