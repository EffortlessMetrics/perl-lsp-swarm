/**
 * OnboardingManager — first-run setup experience and environment health check.
 *
 * Responsibilities:
 * - Detect first run via `context.globalState` key `perl-lsp.welcomed`.
 * - Run a multi-step health check: Perl version, perltidy, LSP binary.
 * - Expose individual check methods so tests can exercise them in isolation.
 */

import * as fs from 'fs';
import { execFile } from 'child_process';
import * as vscode from 'vscode';

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/** The oldest Perl the debugger supports, as `$]` prints it. */
const OLDEST_DEBUGGER_PERL = 5.01;

/** Severity level for a single health-check item. */
export enum HealthCheckStatus {
  Ok = 'ok',
  Warning = 'warning',
  Error = 'error',
}

/** Result of one health-check step. */
export interface HealthCheckResult {
  /** Short display name shown in the notification/output. */
  label: string;
  /** True when the check passed without errors or warnings. */
  ok: boolean;
  /** Severity: Ok / Warning / Error. */
  status: HealthCheckStatus;
  /** Human-readable detail (version string, error message, etc.). */
  detail: string;
}

// ---------------------------------------------------------------------------
// Startup failure classifier
// ---------------------------------------------------------------------------

/** User-facing boundary when the diagnostic instrument cannot establish a cause. */
export const STARTUP_DIAGNOSTICS_UNAVAILABLE_MESSAGE =
  'Perl Language Server failed to start, and the setup health check could not determine the cause. ' +
  'Check the Output panel for details, then run the Health Check or reinstall the server binary.';

/**
 * Given the results of a health check, return a specific user-facing error
 * string when the evidence establishes a root cause.
 *
 * Priority: explicit binary error > unavailable binary evidence > unknown crash.
 * Perl is optional for the core language server and cannot explain its startup failure.
 */
export function classifyStartupFailure(results: HealthCheckResult[]): string {
  const binaryResult = results.find((r) => r.label === 'LSP binary');

  // Use the explicit binary error for missing, nonfile, and inspection failures.
  if (
    binaryResult &&
    binaryResult.ok === false &&
    binaryResult.status === HealthCheckStatus.Error
  ) {
    const detail = binaryResult.detail.trimEnd();
    const detailWithPeriod = detail.endsWith('.') ? detail : `${detail}.`;
    return (
      'Perl Language Server binary (perllsp) is unavailable. ' +
      detailWithPeriod +
      ' Check the Output panel for download details or reinstall the extension.'
    );
  }

  // Missing binary evidence means the instrument did not establish a cause.
  if (!binaryResult) {
    return STARTUP_DIAGNOSTICS_UNAVAILABLE_MESSAGE;
  }

  // No explicit binary root cause was established — unknown crash.
  return (
    'Perl Language Server failed to start. ' +
    'Check the Output panel for details. ' +
    'You can also try reinstalling the extension or running the Health Check from the command palette.'
  );
}

// ---------------------------------------------------------------------------
// Internal exec helper type
// ---------------------------------------------------------------------------

type ExecCheckFn = (cmd: string, args: string[]) => Promise<{ stdout: string; stderr: string }>;

interface ExecInvocation {
  command: string;
  args: string[];
}

// ---------------------------------------------------------------------------
// OnboardingManager
// ---------------------------------------------------------------------------

export class OnboardingManager {
  private readonly context: vscode.ExtensionContext;
  private readonly outputChannel: vscode.OutputChannel;

  /**
   * Replaceable exec function.  In production this wraps `child_process.execFile`;
   * in tests it is replaced with a jest mock via `mgr._execCheck = jest.fn(...)`.
   */
  _execCheck: ExecCheckFn;

  constructor(context: vscode.ExtensionContext, outputChannel: vscode.OutputChannel) {
    this.context = context;
    this.outputChannel = outputChannel;
    this._execCheck = defaultExecCheck;
  }

  // ---------------------------------------------------------------------------
  // First-run state
  // ---------------------------------------------------------------------------

  /**
   * Returns `true` on the very first activation (welcome flag not yet stored).
   */
  shouldShowWelcome(): boolean {
    return !this.context.globalState.get<boolean>('perl-lsp.welcomed', false);
  }

  /**
   * First-run welcome toast is for uncertain startup. When the language server
   * already reached `running`, skip the stacked health-check prompt (#18432).
   */
  shouldOfferWelcomeNotification(languageServerRunning: boolean): boolean {
    return this.shouldShowWelcome() && !languageServerRunning;
  }

  /**
   * Persist the welcomed flag so the welcome view only appears once per install.
   */
  async markWelcomed(): Promise<void> {
    await this.context.globalState.update('perl-lsp.welcomed', true);
  }

  // ---------------------------------------------------------------------------
  // Individual checks
  // ---------------------------------------------------------------------------

  /** Check whether optional Perl tooling is on PATH and return its version. */
  async checkPerlInstalled(): Promise<HealthCheckResult> {
    const label = 'Perl interpreter';
    try {
      const { stdout } = await this._execCheck('perl', ['-e', 'print $]']);
      const version = stdout.trim() || '(unknown)';
      this.outputChannel.appendLine(`[onboarding] Perl version: ${version}`);
      if (Number(version) < OLDEST_DEBUGGER_PERL) {
        return {
          label,
          ok: false,
          status: HealthCheckStatus.Warning,
          detail:
            `Perl ${version} found on PATH, but the debugger needs Perl 5.10 or newer. ` +
            'Editing works without it. To debug, install a newer Perl and put it first on PATH, ' +
            'or set `perlPath` in launch.json.',
        };
      }
      return {
        label,
        ok: true,
        status: HealthCheckStatus.Ok,
        detail: `Perl ${version} found`,
      };
    } catch (err: unknown) {
      const msg = err instanceof Error ? err.message : String(err);
      this.outputChannel.appendLine(`[onboarding] Perl not found: ${msg}`);
      return {
        label,
        ok: false,
        status: HealthCheckStatus.Warning,
        detail:
          'Perl not found on PATH. The core language server does not require Perl; install it only for the test runner and debugger (Windows: strawberryperl.com, macOS: `brew install perl`, Linux: use your distro package manager).',
      };
    }
  }

  /**
   * Check whether `perltidy` is on PATH.
   *
   * `perltidy` is only needed for the optional external/compatibility formatter
   * mode; native formatting (the default engine) works without it. Its absence
   * is therefore healthy unless the person has configured a profile for it. A
   * `perltidy` that is there and fails is a *warning*, never an error.
   */
  async checkPerltidyInstalled(): Promise<HealthCheckResult> {
    const label = 'perltidy';
    try {
      const { stdout } = await this._execCheck('perltidy', ['--version']);
      const version = stdout.trim() || '(unknown)';
      this.outputChannel.appendLine(`[onboarding] perltidy: ${version}`);
      return {
        label,
        ok: true,
        status: HealthCheckStatus.Ok,
        detail: `perltidy found (${version})`,
      };
    } catch (err: unknown) {
      const msg = err instanceof Error ? err.message : String(err);
      this.outputChannel.appendLine(`[onboarding] perltidy check failed: ${msg}`);
      const profile = vscode.workspace
        .getConfiguration('perl-lsp')
        .get<string>('perltidyConfig', '');
      if (isCommandMissing(err) && !profile?.trim()) {
        return {
          label,
          ok: true,
          status: HealthCheckStatus.Ok,
          detail:
            'perltidy was not found. It is optional: native formatting is the default and does not need it.',
        };
      }
      return {
        label,
        ok: false,
        status: HealthCheckStatus.Warning,
        detail:
          (isSpawnNotFound(err)
            ? 'The perltidy check could not start because a required command was not found. '
            : 'The perltidy check failed. ') +
          'Check the Output panel for details and run `perltidy --version` in a terminal to diagnose PATH, permissions, or tool configuration. ' +
          'Native formatting is the default and does not require perltidy. ' +
          'If perltidy is not installed and you need external/compatibility formatting, install it via: cpanm Perl::Tidy',
      };
    }
  }

  /** Observe historical Critic settings without executing a compatibility tool. */
  async checkPerlcriticSetup(): Promise<HealthCheckResult> {
    const observations: string[] = [];
    const scopes: { label: string; uri?: vscode.Uri }[] = [
      { label: 'workspace/default settings' },
      ...(vscode.workspace.workspaceFolders ?? []).map((folder) => ({
        label: `folder ${folder.name}`,
        uri: folder.uri,
      })),
    ];
    for (const scope of scopes) {
      const config = vscode.workspace.getConfiguration('perl-lsp', scope.uri);
      const old = config.get<{ enabled?: unknown; profile?: unknown }>('perlcritic', {});
      const engine = config.get<unknown>('critic.engine');
      const externalEngine =
        typeof engine === 'string' &&
        ['legacy', 'external', 'perlcritic'].includes(engine.trim().toLowerCase());
      const oldProfile = typeof old?.profile === 'string' && old.profile.trim().length > 0;
      if (old?.enabled === true || oldProfile || externalEngine) {
        observations.push(scope.label);
      }
    }

    const needsReview = observations.length > 0;
    return {
      label: 'perlcritic',
      ok: !needsReview,
      status: needsReview ? HealthCheckStatus.Warning : HealthCheckStatus.Ok,
      detail:
        'Native Critic does not require an external binary. ' +
        (needsReview
          ? `Historical external Critic settings need review/migration (${observations.join('; ')}). ` +
            'This health check does not execute Perl::Critic or validate external profiles; ' +
            'it does not change settings or command behavior.'
          : 'No external Critic setup is needed for native analysis.'),
    };
  }

  /**
   * Check whether the LSP binary has been downloaded / located.
   *
   * @param serverPath  Path returned by `getServerPath`, or `null` if not found.
   */
  checkBinaryDownloaded(serverPath: string | null): HealthCheckResult {
    const label = 'LSP binary';
    if (!serverPath) {
      return {
        label,
        ok: false,
        status: HealthCheckStatus.Error,
        detail: 'perl-lsp binary not found. Check Output for download details.',
      };
    }
    try {
      const stat = fs.statSync(serverPath, { throwIfNoEntry: false });
      if (!stat) {
        return {
          label,
          ok: false,
          status: HealthCheckStatus.Error,
          detail: `perl-lsp binary path does not exist on disk: ${serverPath}`,
        };
      }
      if (!stat.isFile()) {
        return {
          label,
          ok: false,
          status: HealthCheckStatus.Error,
          detail: `perl-lsp binary path is not a regular file: ${serverPath}`,
        };
      }
    } catch {
      return {
        label,
        ok: false,
        status: HealthCheckStatus.Error,
        detail: `Unable to inspect perl-lsp binary path: ${serverPath}`,
      };
    }
    return {
      label,
      ok: true,
      status: HealthCheckStatus.Ok,
      detail: `Binary found: ${serverPath}`,
    };
  }

  // ---------------------------------------------------------------------------
  // Composite health check
  // ---------------------------------------------------------------------------

  /**
   * Run all setup health checks and return an ordered list of results.
   *
   * @param serverPath  Path to the LSP binary, or `null` if unavailable.
   */
  async runSetupHealthCheck(serverPath: string | null): Promise<HealthCheckResult[]> {
    this.outputChannel.appendLine('[onboarding] Running setup health check...');

    const [perlResult, perltidyResult, perlcriticResult] = await Promise.all([
      this.checkPerlInstalled(),
      this.checkPerltidyInstalled(),
      this.checkPerlcriticSetup(),
    ]);

    const binaryResult = this.checkBinaryDownloaded(serverPath);

    const results: HealthCheckResult[] = [
      perlResult,
      perltidyResult,
      perlcriticResult,
      binaryResult,
    ];

    for (const r of results) {
      const icon =
        r.status === HealthCheckStatus.Ok
          ? '[OK]'
          : r.status === HealthCheckStatus.Warning
            ? '[WARN]'
            : '[ERROR]';
      this.outputChannel.appendLine(`[onboarding] ${icon} ${r.label}: ${r.detail}`);
    }

    return results;
  }

  // ---------------------------------------------------------------------------
  // Startup diagnostics
  // ---------------------------------------------------------------------------

  /**
   * Run a targeted health check after an LSP startup failure and return a
   * user-facing error string that names a specific root cause when established.
   *
   * Missing or failed diagnostic evidence remains explicit rather than being
   * converted into a missing-Perl diagnosis.
   *
   * @param serverPath  Path to the LSP binary, or `null` if unavailable.
   */
  async runStartupDiagnostics(serverPath: string | null): Promise<string> {
    try {
      const results = await this.runSetupHealthCheck(serverPath);
      return classifyStartupFailure(results);
    } catch (err: unknown) {
      const msg = err instanceof Error ? err.message : String(err);
      this.outputChannel.appendLine(`[onboarding] Startup diagnostics failed: ${msg}`);
      return STARTUP_DIAGNOSTICS_UNAVAILABLE_MESSAGE;
    }
  }

  // ---------------------------------------------------------------------------
  // Welcome notification
  // ---------------------------------------------------------------------------

  /**
   * Show a first-run welcome notification and offer to run the health check.
   *
   * @param serverPath  Path to the LSP binary for the health check.
   */
  async showWelcomeNotification(serverPath: string | null): Promise<void> {
    await this.markWelcomed();

    const selection = await vscode.window.showInformationMessage(
      'Welcome to Perl Language Server! Run a setup health check to verify your environment.',
      'Run Health Check',
      'Show Output',
      'Dismiss',
    );

    if (selection === 'Run Health Check') {
      if (serverPath) {
        await vscode.commands.executeCommand('perl-lsp.runHealthCheck', serverPath);
      } else {
        await vscode.commands.executeCommand('perl-lsp.runHealthCheck');
      }
    } else if (selection === 'Show Output') {
      this.outputChannel.show();
    }
  }
}

// ---------------------------------------------------------------------------
// Default exec implementation (production)
// ---------------------------------------------------------------------------

function defaultExecCheck(
  cmd: string,
  args: string[],
): Promise<{ stdout: string; stderr: string }> {
  const initialInvocation = { command: cmd, args };
  return runExecInvocation(initialInvocation).catch(async (err: unknown) => {
    const windowsFallback = await resolveWindowsInvocationFallback(initialInvocation, err);
    if (windowsFallback) {
      return runExecInvocation(windowsFallback);
    }

    const unixShellFallback = resolveUnixShellInvocationFallback(initialInvocation, err);
    if (unixShellFallback) {
      return runExecInvocation(unixShellFallback);
    }

    throw err;
  });
}

function runExecInvocation(
  invocation: ExecInvocation,
): Promise<{ stdout: string; stderr: string }> {
  return new Promise((resolve, reject) => {
    execFile(invocation.command, invocation.args, { timeout: 5000 }, (err, stdout, stderr) => {
      if (err) {
        reject(err);
      } else {
        resolve({ stdout, stderr });
      }
    });
  });
}

async function resolveWindowsInvocationFallback(
  invocation: ExecInvocation,
  err: unknown,
): Promise<ExecInvocation | null> {
  if (
    process.platform !== 'win32' ||
    !isSpawnNotFound(err) ||
    invocation.command.includes('\\') ||
    invocation.command.includes('/')
  ) {
    return null;
  }

  const candidate = await resolveWindowsCommandCandidate(invocation.command);
  if (!candidate) {
    return null;
  }

  return buildWindowsExecInvocation(candidate, invocation.args);
}

function isSpawnNotFound(err: unknown): boolean {
  return Boolean(
    err &&
    typeof err === 'object' &&
    'code' in err &&
    (err as { code?: unknown }).code === 'ENOENT',
  );
}

/** Not found directly, or not found by the login shell the check falls back to. */
function isCommandMissing(err: unknown): boolean {
  return isSpawnNotFound(err) || (err as { code?: unknown } | null)?.code === 127;
}

function resolveWindowsCommandCandidate(command: string): Promise<string | null> {
  return new Promise((resolve) => {
    execFile('where.exe', [command], { timeout: 5000 }, (err, stdout) => {
      if (err) {
        resolve(null);
        return;
      }
      resolve(selectWindowsCommandCandidate(stdout));
    });
  });
}

export function resolveUnixShellInvocationFallback(
  invocation: ExecInvocation,
  err: unknown,
): ExecInvocation | null {
  if (
    process.platform === 'win32' ||
    !isSpawnNotFound(err) ||
    invocation.command.includes('/') ||
    invocation.command.includes('\\')
  ) {
    return null;
  }

  const shell = process.env.SHELL?.trim();
  if (!shell) {
    return null;
  }

  return {
    command: shell,
    // Warp and other terminals often expose PATH/tooling via shell startup
    // scripts; using login-shell exec improves compatibility for health checks.
    args: ['-lc', toPosixShellCommand(invocation.command, invocation.args)],
  };
}

export function toPosixShellCommand(command: string, args: string[]): string {
  return [command, ...args].map(escapePosixShellArg).join(' ');
}

function escapePosixShellArg(value: string): string {
  return `'${value.replace(/'/g, `'\\''`)}'`;
}

export function selectWindowsCommandCandidate(stdout: string): string | null {
  const candidates = stdout
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);

  if (candidates.length === 0) {
    return null;
  }

  return candidates.reduce((best, candidate) => {
    return windowsCommandPriority(candidate) > windowsCommandPriority(best) ? candidate : best;
  });
}

function buildWindowsExecInvocation(command: string, args: string[]): ExecInvocation {
  if (isWindowsBatchWrapper(command)) {
    return {
      command: 'cmd.exe',
      args: ['/d', '/s', '/c', command, ...args],
    };
  }

  return { command, args };
}

function isWindowsBatchWrapper(command: string): boolean {
  const lower = command.toLowerCase();
  return lower.endsWith('.bat') || lower.endsWith('.cmd');
}

function windowsCommandPriority(command: string): number {
  const lower = command.toLowerCase();
  if (lower.endsWith('.exe')) {
    return 5;
  }
  if (lower.endsWith('.com')) {
    return 4;
  }
  if (lower.endsWith('.cmd')) {
    return 3;
  }
  if (lower.endsWith('.bat')) {
    return 2;
  }
  if (/\.[^\\/]+$/.test(lower)) {
    return 1;
  }
  return 0;
}
