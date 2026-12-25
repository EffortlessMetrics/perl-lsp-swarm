import * as vscode from 'vscode';

const DOWNLOAD = 'Download Server';
const OPEN_SETTINGS = 'Open Settings';

export interface ServerNotFound {
  /** A `perl-lsp.serverPath` that was set but cannot be used. */
  readonly configuredPath: string | null;
  readonly configuredPathProblem: string | null;
  /** The downloader has already shown why it failed and what to do. */
  readonly downloadFailureReported: boolean;
}

/** Say once that there is no language server to start, and offer the way out. */
export function presentServerNotFound(situation: ServerNotFound): void {
  const { configuredPath, configuredPathProblem, downloadFailureReported } = situation;
  if (configuredPath) {
    const problem = configuredPathProblem ?? 'does not exist';
    void offer(
      `Perl Language Server not found: your perl-lsp.serverPath points to "${configuredPath}", which ${problem}. Fix the path or clear the setting to auto-download.`,
      OPEN_SETTINGS,
    );
  } else if (!downloadFailureReported) {
    void offer(
      'The Perl language server is not installed, so completion, navigation and diagnostics are off. Download it, or set "perl-lsp.serverPath" to a copy you already have.',
      DOWNLOAD,
      OPEN_SETTINGS,
    );
  }
}

async function offer(message: string, ...actions: string[]): Promise<void> {
  const choice = await vscode.window.showErrorMessage(message, ...actions);
  if (choice === DOWNLOAD) {
    await vscode.commands.executeCommand('perl-lsp.reinstall');
  } else if (choice === OPEN_SETTINGS) {
    await vscode.commands.executeCommand('workbench.action.openSettings', 'perl-lsp.serverPath');
  }
}
