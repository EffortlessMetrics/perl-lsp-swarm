import * as assert from 'assert';
import { suspendOwnedWindowsProcess, resumeOwnedWindowsProcess } from './windowsOwnedSuspension';
import * as crypto from 'crypto';
import * as fs from 'fs';
import * as path from 'path';
import * as vscode from 'vscode';
import { parsePackagedServerVersionStdout } from '../../packagedServerVersion';
import { runBoundedProcess, type BoundedProcessResult } from '../../testAdapter';

/**
 * Shared primitives for the published-smoke journeys (packaged bundle journey
 * #4346/#6056, packaged activation-failure journey #7856): candidate-bound
 * receipt directories, packaged-server identity probes, bounded waits, and
 * provider smoke helpers that all run inside the real extension host against
 * the installed VSIX.
 */

export type ReceiptValue = Record<string, unknown>;

/** Preserve bounded probe failures without mistaking them for process absence. */
export function debuggeeCreationTimeFromProbe(
  pid: number,
  result: BoundedProcessResult,
): string | null {
  assert.ok(Number.isSafeInteger(pid) && pid > 0, 'invalid owned debuggee PID');
  if (result.outcome !== 'completed' || result.exitCode !== 0) {
    throw new Error(`owned debuggee scan failed: ${JSON.stringify({ pid, ...result })}`);
  }
  const creationTime = result.stdout.trim();
  if (!creationTime) return null;
  assert.match(creationTime, /^\d+$/, 'invalid process creation time');
  return creationTime;
}

export function platformLabel(): string {
  switch (process.platform) {
    case 'win32':
      return 'windows';
    case 'darwin':
      return 'macos';
    case 'linux':
      return 'linux';
    default:
      return process.platform;
  }
}

export function receiptsDir(): string {
  const root =
    process.env.PERL_LSP_SMOKE_RECEIPTS_DIR ??
    path.resolve(__dirname, '..', '..', '..', '..', 'target', 'receipts', 'vscode-smoke');
  const label = process.env.PERL_LSP_SMOKE_SOURCE_LABEL ?? 'packaged-bundle';
  assert.match(
    label,
    /^[A-Za-z0-9_-]+$/,
    'smoke receipt label must be a single safe path component',
  );
  const directory = path.join(root, label, platformLabel());
  fs.mkdirSync(directory, { recursive: true });
  return directory;
}

export function sha256(filePath: string): string {
  return crypto.createHash('sha256').update(fs.readFileSync(filePath)).digest('hex');
}

export type BundledServerVersion =
  | {
      status: 'ok';
      version: string;
      stdout: string;
      stderr: string;
      outcome: 'completed';
      output_truncated: boolean;
      termination_confirmed: boolean;
    }
  | {
      status: 'error';
      version?: never;
      stdout: string;
      stderr: string;
      outcome: string;
      output_truncated: boolean;
      termination_confirmed: boolean;
      message: string;
    };

const VERSION_PROBE_TIMEOUT_MS = 15_000;
const VERSION_PROBE_OUTPUT_MAX_BYTES = 64 * 1024;

export async function bundledServerVersion(binaryPath: string): Promise<BundledServerVersion> {
  const result = await runBoundedProcess(binaryPath, ['--version'], {
    shell: false,
    timeoutMs: VERSION_PROBE_TIMEOUT_MS,
    maxOutputBytes: VERSION_PROBE_OUTPUT_MAX_BYTES,
    terminationGraceMs: 500,
    terminationWatchdogMs: 5_000,
    windowsHide: true,
  });
  const terminationConfirmed =
    result.outcome !== 'spawn_error' && result.outcome !== 'termination_failed';
  const base = {
    stdout: result.stdout,
    stderr: result.stderr,
    outcome: result.outcome,
    output_truncated: result.outcome === 'output_limit',
    termination_confirmed: terminationConfirmed,
  };
  if (result.outcome !== 'completed') {
    return {
      status: 'error',
      ...base,
      message:
        result.diagnostic ??
        `bundled server --version ended with ${result.outcome} before a clean completion`,
    };
  }
  const completedBase = { ...base, outcome: 'completed' as const };
  try {
    const version = parsePackagedServerVersionStdout(result.stdout);
    if (!version) {
      return {
        status: 'error',
        ...completedBase,
        message: 'bundled server --version did not contain a semantic version',
      };
    }
    return {
      status: 'ok',
      version,
      ...completedBase,
    };
  } catch (error: unknown) {
    return {
      status: 'error',
      ...completedBase,
      message: error instanceof Error ? error.message : String(error),
    };
  }
}

export async function withTimeout<T>(
  label: string,
  operation: PromiseLike<T>,
  timeoutMs: number,
): Promise<T> {
  let timeout: NodeJS.Timeout | undefined;
  const timeoutPromise = new Promise<never>((_, reject) => {
    timeout = setTimeout(
      () => reject(new Error(`${label} timed out after ${timeoutMs}ms`)),
      timeoutMs,
    );
  });
  try {
    return await Promise.race([Promise.resolve(operation), timeoutPromise]);
  } finally {
    if (timeout) {
      clearTimeout(timeout);
    }
  }
}

export async function waitForStartupMetrics(
  getMetrics: () => ReceiptValue,
  timeoutMs: number,
): Promise<ReceiptValue> {
  const deadline = Date.now() + timeoutMs;
  let metrics = getMetrics();
  while (
    Date.now() < deadline &&
    [metrics.binary_resolution_status, metrics.server_start_status, metrics.initialize_status].some(
      (status) => status === 'running',
    )
  ) {
    await new Promise((resolve) => setTimeout(resolve, 100));
    metrics = getMetrics();
  }
  return metrics;
}

export async function waitForActiveDocumentGeneration(
  getReadiness: (() => ReceiptValue) | undefined,
  initialGeneration: number | undefined,
  timeoutMs: number,
): Promise<ReceiptValue | undefined> {
  if (!getReadiness || initialGeneration === undefined || initialGeneration > 0) {
    return getReadiness?.();
  }
  const deadline = Date.now() + timeoutMs;
  let snapshot = getReadiness();
  while (
    Date.now() < deadline &&
    (typeof snapshot.generation !== 'number' || snapshot.generation <= initialGeneration)
  ) {
    await new Promise((resolve) => setTimeout(resolve, 25));
    snapshot = getReadiness();
  }
  if (typeof snapshot.generation === 'number' && snapshot.generation > initialGeneration) {
    return snapshot;
  }
  return {
    ...snapshot,
    status: 'not_proven',
    reason: `startup generation did not advance beyond ${initialGeneration} within ${timeoutMs}ms`,
  };
}

export async function observeActiveDocumentReadiness(
  waitForReady: ((uri: string, timeoutMs?: number) => Promise<void>) | undefined,
  uri: string,
  timeoutMs: number,
): Promise<ReceiptValue> {
  if (!waitForReady) {
    return {
      status: 'not_proven',
      reason: 'installed extension did not expose waitForActiveDocumentReady',
    };
  }
  try {
    await withTimeout('active-document readiness', waitForReady(uri, timeoutMs), timeoutMs);
  } catch (error: unknown) {
    return {
      status: 'not_proven',
      reason: error instanceof Error ? error.message : String(error),
    };
  }
  return { status: 'ready' };
}

export function bundledBinaryPath(extensionPath: string): string {
  const directory = path.join(extensionPath, 'bin', `${process.platform}-${process.arch}`);
  const names =
    process.platform === 'win32' ? ['perllsp.exe', 'perl-lsp.exe'] : ['perllsp', 'perl-lsp'];
  const binary = names
    .map((name) => path.join(directory, name))
    .find((candidate) => fs.existsSync(candidate));
  assert.ok(binary, `packaged VSIX must contain a bundled server in ${directory}`);
  return binary;
}

/** Resolve the adapter shipped beside the installed extension. */
export function bundledDapPath(extensionPath: string): string {
  const binary = process.platform === 'win32' ? 'perl-dap.exe' : 'perl-dap';
  return path.join(extensionPath, 'bin', `${process.platform}-${process.arch}`, binary);
}

export function pathsEquivalent(left: unknown, right: string): boolean {
  if (typeof left !== 'string' || left.length === 0) {
    return false;
  }
  const normalizedLeft = path.resolve(left);
  const normalizedRight = path.resolve(right);
  if (process.platform === 'win32' || process.platform === 'darwin') {
    return normalizedLeft.toLowerCase() === normalizedRight.toLowerCase();
  }
  return normalizedLeft === normalizedRight;
}

/** Serialize the Perl fixture and locate its breakpoint in the bytes written to disk. */
export function buildPackagedDapFixture(): { bytes: Buffer; breakpointLine: number } {
  const breakpointStatement = 'my $deadline = time + 120;';
  const bytes = Buffer.from(
    [
      'use strict;',
      'use warnings;',
      'my ($pid_file, $release_file, $environment_file) = @ARGV;',
      'open my $environment, q{>}, $environment_file or die "environment file: $!";',
      String.raw`print {$environment} "PERL_RL=$ENV{PERL_RL}\nPERLDB_OPTS=$ENV{PERLDB_OPTS}\n"; close $environment or die "environment close: $!";`,
      'open my $pid, q{>}, $pid_file or die "pid file: $!";',
      'print {$pid} $$; close $pid or die "pid close: $!";',
      breakpointStatement,
      'while (!-e $release_file && time < $deadline) { select undef, undef, undef, 0.1; }',
      'open my $ended, q{>}, $pid_file or die "exit marker: $!";',
      'print {$ended} "completed-without-stop"; close $ended or die "exit marker close: $!";',
      '',
    ].join('\n'),
    'utf8',
  );
  const physicalLines = bytes.toString('utf8').split('\n');
  const index = physicalLines.indexOf(breakpointStatement);
  assert.ok(index >= 0 && index === physicalLines.lastIndexOf(breakpointStatement));
  return { bytes, breakpointLine: index + 1 };
}

/** Read only a live identity published to this journey's unique marker. */
export async function observePublishedDebuggee<T>(
  pidFile: string,
  observe: (pid: number) => Promise<T | null>,
): Promise<T | undefined> {
  let raw: string;
  try {
    raw = fs.readFileSync(pidFile, 'utf8').trim();
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return undefined;
    throw error;
  }
  const pid = /^\d+$/.test(raw) ? Number(raw) : 0;
  if (!Number.isSafeInteger(pid) || pid <= 0) return undefined;
  return (await observe(pid)) ?? undefined;
}

type TrackedBreakpoint = { id?: number; verified?: boolean };

type BreakpointMessage = {
  type?: string;
  command?: string;
  seq?: number;
  request_seq?: number;
  success?: boolean;
  event?: string;
  arguments?: { source?: { path?: string }; breakpoints?: Array<{ line?: number }> };
  body?: {
    breakpoint?: TrackedBreakpoint;
    breakpoints?: TrackedBreakpoint[];
    reason?: string;
    threadId?: number;
    hitBreakpointIds?: number[];
  };
};

/** Bind the first stop in this editor session to its verified fixture breakpoint. */
export function requirePackagedBreakpointStop(
  trace: ReadonlyArray<{ direction: string; message?: unknown }>,
  program: string,
  line: number,
): { breakpoint_id: number; thread_id: number } {
  let requestSequence: number | undefined;
  const verifiedIds = new Set<number>();
  let requestedId: number | undefined;
  for (const { direction, message } of trace) {
    if (!message || typeof message !== 'object') continue;
    const record = message as BreakpointMessage;
    if (direction === 'in' && record.type === 'request' && record.command === 'setBreakpoints') {
      const { source, breakpoints } = record.arguments ?? {};
      if (pathsEquivalent(source?.path, program)) {
        requestedId = undefined;
        verifiedIds.clear();
        requestSequence =
          breakpoints?.length === 1 && breakpoints[0]?.line === line ? record.seq : undefined;
      }
    }
    if (direction !== 'out') continue;
    if (
      record.type === 'response' &&
      record.command === 'setBreakpoints' &&
      record.success === true &&
      typeof record.request_seq === 'number' &&
      record.request_seq === requestSequence
    ) {
      requestSequence = undefined;
      const breakpoints = record.body?.breakpoints;
      const breakpoint = breakpoints?.length === 1 ? breakpoints[0] : undefined;
      // The response supersedes verification events received while the request was pending.
      verifiedIds.clear();
      requestedId = breakpoint?.id;
      if (requestedId !== undefined && breakpoint?.verified === true) verifiedIds.add(requestedId);
    } else if (record.type === 'event' && record.event === 'breakpoint') {
      const breakpoint = record.body?.breakpoint;
      if (breakpoint?.id !== undefined && record.body?.reason === 'removed') {
        verifiedIds.delete(breakpoint.id);
        if (requestedId === breakpoint.id) requestedId = undefined;
      } else if (breakpoint?.id !== undefined && record.body?.reason === 'changed') {
        if (breakpoint.verified === true) verifiedIds.add(breakpoint.id);
        else verifiedIds.delete(breakpoint.id);
      }
    } else if (record.type === 'event' && record.event === 'stopped') {
      assert.equal(
        record.body?.reason,
        'breakpoint',
        'first DAP stop must be the source breakpoint',
      );
      assert.ok(
        requestedId !== undefined &&
          Number.isSafeInteger(requestedId) &&
          verifiedIds.has(requestedId),
        'fixture breakpoint was not verified before the first stop',
      );
      assert.deepEqual(
        record.body?.hitBreakpointIds,
        [requestedId],
        'wrong breakpoint hit identity',
      );
      const threadId = record.body?.threadId;
      assert.ok(typeof threadId === 'number' && Number.isSafeInteger(threadId) && threadId > 0);
      return { breakpoint_id: requestedId, thread_id: threadId };
    }
  }
  throw new Error('installed DAP trace contained no stopped event');
}

export async function providerResult(
  label: string,
  command: string,
  ...args: unknown[]
): Promise<ReceiptValue> {
  const started = performance.now();
  try {
    const result = await withTimeout(
      label,
      vscode.commands.executeCommand(command, ...args),
      15_000,
    );
    const record: ReceiptValue = {
      status: 'ok',
      duration_ms: Math.round(performance.now() - started),
    };
    if (Array.isArray(result)) {
      record.item_count = result.length;
    } else if (result && typeof result === 'object' && 'items' in result) {
      const items = (result as { items?: unknown }).items;
      record.item_count = Array.isArray(items) ? items.length : 0;
    } else if (result === undefined || result === null) {
      record.result = 'empty';
    } else {
      record.result = 'present';
    }
    return record;
  } catch (error: unknown) {
    return {
      status: 'error',
      duration_ms: Math.round(performance.now() - started),
      message: error instanceof Error ? error.message : String(error),
    };
  }
}

export function providerPosition(
  document: vscode.TextDocument,
  probe: string = '$value',
): vscode.Position {
  const offset = document.getText().indexOf(probe);
  assert.notEqual(offset, -1, `packaged journey fixture must contain the ${probe} probe`);
  return document.positionAt(offset);
}

/** Independent two-occurrence oracle for the packaged daily-driver fixture. */
export function assertDailyDriverRenameEdits(
  source: string,
  edits: ReadonlyArray<{
    range: {
      start: { line: number; character: number };
      end: { line: number; character: number };
    };
    newText: string;
  }>,
): void {
  const lines = source.split('\n');
  assert.equal(lines[3], 'my $value = 42;', 'rename fixture declaration changed');
  assert.equal(lines[4], 'print $value;', 'rename fixture use changed');
  assert.equal(edits.length, 2, 'rename must cover exactly the declaration and use');
  const ordered = [...edits].sort((left, right) => left.range.start.line - right.range.start.line);
  for (const [index, edit] of ordered.entries()) {
    const line = index + 3;
    const sigilStart = index === 0 ? 3 : 6;
    assert.equal(edit.range.start.line, line, 'rename changed the wrong occurrence');
    assert.equal(edit.range.end.line, line, 'rename crosses a line boundary');
    assert.equal(edit.range.end.character, sigilStart + 6, 'rename changed the wrong span');
    const includesSigil = edit.range.start.character === sigilStart;
    assert.ok(includesSigil || edit.range.start.character === sigilStart + 1, 'wrong rename start');
    assert.equal(edit.newText, includesSigil ? '$renamed_value' : 'renamed_value');
  }
}

export function assertProviderSucceeded(label: string, result: ReceiptValue): void {
  assert.notEqual(result.status, 'error', `${label}: ${JSON.stringify(result)}`);
}

/**
 * Observable command-registry truth for the activation-failure journey
 * (#7856): the retained support surfaces that must survive a rolled-back
 * attempt (#7854 wiring contract), plus the internal commands activation
 * registers without a manifest contribution.
 */
export const RETAINED_SUPPORT_COMMAND_IDS = [
  'perl-lsp.showWhatsNew',
  'perl-lsp.openConfigurationGuide',
  'perl-lsp.checkForUpdate',
  'perl-lsp.reportIssue',
  'perl-lsp.showCoexistenceStatus',
] as const;

/** Activation-registered commands that carry no `contributes.commands` entry. */
export const INTERNAL_ACTIVATION_COMMAND_IDS = ['perl-lsp.showBinaryIdentity'] as const;

/**
 * Every command id a committed activation is expected to register, derived
 * from the installed manifest so a newly contributed command joins the check
 * automatically: all contributed commands plus the known internal ones, minus
 * the retained support surfaces. The failure leg additionally proves the
 * COMPLETE claim — nothing beyond the retained set survives rollback — through
 * a before/after registry diff, so an unlisted or future registration cannot
 * slip past the sampled rows.
 */
export function mandatoryActivationCommandIds(packageJSON: {
  contributes?: { commands?: Array<{ command?: unknown }> };
}): string[] {
  const contributed = (packageJSON.contributes?.commands ?? [])
    .map((entry) => entry.command)
    .filter((command): command is string => typeof command === 'string' && command.length > 0);
  const retained = new Set<string>(RETAINED_SUPPORT_COMMAND_IDS);
  return [...new Set([...contributed, ...INTERNAL_ACTIVATION_COMMAND_IDS])].filter(
    (command) => !retained.has(command),
  );
}

const PROCESS_SCAN_TIMEOUT_MS = 20_000;
const PROCESS_SCAN_OUTPUT_MAX_BYTES = 4 * 1024 * 1024;

/**
 * Enumerate running OS processes launched from `directory` (the installed
 * extension's bundled-server directory). The scan is a bounded child process:
 * PowerShell `Get-Process` on Windows, `ps` elsewhere. The scan is fail-closed
 * on the scanner's own signals: a bounded-run failure or a nonzero exit code
 * throws, so a broken scanner never masquerades as "no processes". Stderr
 * text with a zero exit code is deliberately ignored — advisory output (for
 * example a shell deprecation notice) is not evidence about the process
 * table, and failing on it would make the scan spuriously fragile.
 */
export interface BundledServerProcessIdentity {
  pid: number;
  path: string;
  creationTimeFileTime?: string;
  /** Linux boot ID plus process start ticks; Windows retains FILETIME above. */
  creationIdentity?: string;
}

/** Parse the Linux process start identity from one `/proc/<pid>/stat` row. */
export function parseLinuxProcessStat(
  stat: string,
  pid: number,
  bootId: string,
): { pid: number; creationIdentity: string } {
  const statPid = /^\s*(\d+)\s+\(/.exec(stat)?.[1];
  if (statPid !== String(pid))
    throw new Error('Linux process stat PID does not match the observed PID');
  const closingParen = stat.lastIndexOf(')');
  if (closingParen < 0) throw new Error('Linux process stat has no closing command delimiter');
  const fields = stat
    .slice(closingParen + 1)
    .trim()
    .split(/\s+/);
  const startTicks = fields[19];
  if (!startTicks || !/^\d+$/.test(startTicks)) {
    throw new Error('Linux process stat has no numeric start time');
  }
  if (!/^\w[\w.-]*$/.test(bootId)) throw new Error('Linux process boot identity is malformed');
  return { pid, creationIdentity: `${bootId}:${startTicks}` };
}

export function isLinuxProcessGoneError(error: unknown): boolean {
  if (error === null || (typeof error !== 'object' && typeof error !== 'function')) {
    return false;
  }
  const code = (error as NodeJS.ErrnoException).code;
  return code === 'ENOENT' || code === 'ESRCH';
}

/** Enumerate perl-dap children rooted in the installed bundled-adapter directory. */
export async function scanBundledDapProcessIdentities(
  directory: string,
): Promise<BundledServerProcessIdentity[]> {
  const resolved = path.resolve(directory);
  if (process.platform !== 'win32' && process.platform !== 'linux') return [];
  const windows = process.platform === 'win32';
  const bootId = windows
    ? undefined
    : fs.readFileSync('/proc/sys/kernel/random/boot_id', 'utf8').trim();
  if (!windows && !bootId)
    throw new Error('Linux bundled DAP scan could not read the boot identity');
  const result = await runBoundedProcess(
    windows ? 'powershell.exe' : 'ps',
    windows
      ? [
          '-NoProfile',
          '-NonInteractive',
          '-Command',
          '(Get-Process -Name perl-dap -ErrorAction SilentlyContinue) | ' +
            'ForEach-Object { if ($_.Path) { "$($_.Id)`t$($_.Path)`t$($_.StartTime.ToFileTimeUtc())" } }',
        ]
      : ['-eo', 'pid=,args='],
    {
      shell: false,
      timeoutMs: PROCESS_SCAN_TIMEOUT_MS,
      maxOutputBytes: PROCESS_SCAN_OUTPUT_MAX_BYTES,
      terminationGraceMs: 1_000,
      terminationWatchdogMs: 5_000,
      windowsHide: true,
    },
  );
  if (result.outcome !== 'completed' || result.exitCode !== 0) {
    throw new Error(
      `bundled DAP pid scan failed (${result.outcome}, exit ${String(result.exitCode)}): ${(result.stderr || result.diagnostic || '').slice(0, 300)}`,
    );
  }
  const prefix = resolved.endsWith(path.sep) ? resolved : resolved + path.sep;
  const needle = prefix.toLowerCase();
  return result.stdout
    .split(/\r?\n/)
    .map((line) => {
      const trimmed = line.trim();
      const match = windows
        ? /^(\d+)\t(.+)\t(\d+)$/.exec(trimmed)
        : /^(\d+)[ \t]+(.+)$/.exec(trimmed);
      if (!match) return null;
      const pid = Number.parseInt(match[1] ?? '', 10);
      const rawCommand = (match[2] ?? '').trim();
      const rawPath = windows ? match[2] : rawCommand.split(/[ \t]/, 1)[0];
      if (!Number.isInteger(pid) || !rawPath) return null;
      if (windows) {
        return { pid, executable: rawPath.trim(), creationTimeFileTime: match[3] };
      }
      const expectedPrefix = `${prefix}perl-dap`;
      if (rawCommand !== expectedPrefix && !rawCommand.startsWith(`${expectedPrefix} `))
        return null;
      let executable: string;
      let identity: BundledServerProcessIdentity;
      try {
        executable = fs.readlinkSync(`/proc/${pid}/exe`);
        const stat = fs.readFileSync(`/proc/${pid}/stat`, 'utf8');
        identity = { ...parseLinuxProcessStat(stat, pid, bootId ?? ''), path: executable };
      } catch (error: unknown) {
        if (isLinuxProcessGoneError(error)) return null;
        throw error;
      }
      if (!identity.path) return null;
      return {
        pid: identity.pid,
        executable: identity.path,
        creationIdentity: identity.creationIdentity,
      };
    })
    .map((match) => {
      if (!match) return null;
      const { pid, executable, creationTimeFileTime, creationIdentity } = match;
      return {
        pid,
        path: executable,
        ...(creationTimeFileTime === undefined ? {} : { creationTimeFileTime }),
        ...(creationIdentity === undefined ? {} : { creationIdentity }),
      };
    })
    .filter(
      (
        entry,
      ): entry is {
        pid: number;
        path: string;
        creationTimeFileTime?: string;
        creationIdentity?: string;
      } => entry !== null,
    )
    .filter((entry) => {
      const candidate = process.platform === 'win32' ? entry.path.toLowerCase() : entry.path;
      return candidate.startsWith(process.platform === 'win32' ? needle : prefix);
    });
}

/**
 * Enumerate running OS server processes launched from `directory` WITH their
 * process identities (pid + executable path). The crash-recovery journey
 * (#7848) terminates the exact server process from the harness — never
 * through the extension's user restart command — so it needs the pid, not
 * just the path rows `scanProcessesUnderDirectory` returns. Fail-closed on
 * scanner signals, exactly like the path-only scan.
 */
export async function scanServerProcessIdentities(
  directory: string,
): Promise<BundledServerProcessIdentity[]> {
  const resolved = path.resolve(directory);
  let command: string;
  let args: string[];
  if (process.platform === 'win32') {
    command = 'powershell.exe';
    args = [
      '-NoProfile',
      '-NonInteractive',
      '-Command',
      '(Get-Process -Name perllsp,perl-lsp -ErrorAction SilentlyContinue) | ' +
        'ForEach-Object { if ($_.Path) { "$($_.Id)`t$($_.Path)`t$($_.StartTime.ToFileTimeUtc())" } }',
    ];
  } else {
    command = 'ps';
    args = ['-eo', 'pid=,args='];
  }
  const result = await runBoundedProcess(command, args, {
    shell: false,
    timeoutMs: PROCESS_SCAN_TIMEOUT_MS,
    maxOutputBytes: PROCESS_SCAN_OUTPUT_MAX_BYTES,
    terminationGraceMs: 1_000,
    terminationWatchdogMs: 5_000,
    windowsHide: true,
  });
  if (result.outcome !== 'completed') {
    throw new Error(
      `bundled-server pid scan did not complete (${result.outcome}): ${result.diagnostic ?? ''}`,
    );
  }
  if (result.exitCode !== 0) {
    throw new Error(
      `bundled-server pid scan exited ${result.exitCode}: ${(result.stderr || '').slice(0, 300)}`,
    );
  }
  const caseInsensitive = process.platform === 'win32' || process.platform === 'darwin';
  // Match the directory boundary, not a bare prefix: `/path/to/dir-other`
  // must not match a scan for `/path/to/dir`.
  const separator = process.platform === 'win32' ? '\\' : '/';
  const bounded = resolved.endsWith(separator) ? resolved : resolved + separator;
  const needle = caseInsensitive ? bounded.toLowerCase() : bounded;
  // `ps -eo pid=,args=` pads its columns with spaces while the PowerShell
  // probe emits id/path tab-separated: accept any whitespace separator so
  // both hosts parse (a tab-only parser silently drops every Linux row).
  return result.stdout
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0)
    .map((line) => {
      const match = /^(\d+)[ \t]+(.+)$/.exec(line);
      const windowsMatch = process.platform === 'win32' ? /^(\d+)\t(.+)\t(\d+)$/.exec(line) : null;
      const pidText = windowsMatch?.[1] ?? match?.[1];
      const executable = (windowsMatch?.[2] ?? match?.[2])?.trim();
      if (pidText === undefined || executable === undefined) {
        return null;
      }
      const pid = Number.parseInt(pidText, 10);
      if (pid <= 0 || executable.length === 0) {
        return null;
      }
      const haystack = caseInsensitive ? executable.toLowerCase() : executable;
      if (!haystack.startsWith(needle)) {
        return null;
      }
      // The PowerShell probe emits the pure executable path, while POSIX
      // `ps args` appends the server arguments (`perllsp --stdio`): identity
      // and digest checks need the real file, so reduce the POSIX row to the
      // invoked binary — the scanned directory plus the binary name.
      if (process.platform === 'win32') {
        const creationTimeFileTime = windowsMatch?.[3];
        return creationTimeFileTime === undefined
          ? { pid, path: executable }
          : { pid, path: executable, creationTimeFileTime };
      }
      const remainder = executable.slice(resolved.length);
      const binaryName = remainder.split(/[ \t]/, 1)[0];
      return binaryName === undefined || binaryName.length === 0
        ? { pid, path: executable }
        : { pid, path: resolved + binaryName };
    })
    .filter((entry): entry is BundledServerProcessIdentity => entry !== null);
}

export interface BoundedTerminationResult {
  outcome: 'terminated' | 'already_gone' | 'error';
  detail: string;
}

/**
 * Terminate the exact server process FROM THE HARNESS (#7848): an external,
 * unexpected process death the extension must observe through its own
 * Running→Stopped crash path. This is deliberately NOT the extension's user
 * restart command and not the activation API's stop seam — the issue's
 * negative controls forbid substituting either for the crash.
 * Node emulates SIGKILL on Windows as unconditional single-process termination.
 * Delivery is not an exit/recovery oracle: callers must still observe process
 * disappearance, replacement generation, overlap and cleanup independently.
 */
export async function terminateServerProcess(pid: number): Promise<BoundedTerminationResult> {
  if (!Number.isInteger(pid) || pid <= 0) {
    return { outcome: 'error', detail: `invalid pid ${JSON.stringify(pid)}` };
  }
  try {
    process.kill(pid, 'SIGKILL');
    return { outcome: 'terminated', detail: `SIGKILL pid ${pid}` };
  } catch (error: unknown) {
    const message = error instanceof Error ? error.message : String(error);
    if (typeof error === 'object' && error !== null && 'code' in error && error.code === 'ESRCH') {
      return { outcome: 'already_gone', detail: `pid ${pid} already gone (ESRCH)` };
    }
    return { outcome: 'error', detail: message };
  }
}

/**
 * Whether this host can suspend an external process at all. Windows uses the
 * checked-in owned-child PowerShell helper; if the helper is absent, retain
 * the typed `not_proven` limitation rather than fabricating a hang.
 */
export function canSuspendServerProcesses(): boolean {
  return (
    process.platform !== 'win32' ||
    fs.existsSync(path.resolve(__dirname, '../../../../scripts/tests/windows-owned-suspend.ps1'))
  );
}

export interface SuspendResult {
  outcome: 'suspended' | 'resumed' | 'already_gone' | 'error';
  detail: string;
}

/** Suspend the exact server process, using a pinned Windows helper when needed. */
export async function suspendServerProcess(
  pid: number,
  creationTimeFileTime?: string,
): Promise<SuspendResult> {
  // process.kill(0, ...) would signal the whole process group — including the
  // extension host. Guard every caller, not just the current scan-filtered one.
  if (!Number.isInteger(pid) || pid <= 0) {
    return { outcome: 'error', detail: `invalid server pid: ${pid}` };
  }
  if (process.platform === 'win32') {
    return creationTimeFileTime === undefined
      ? { outcome: 'error', detail: 'Missing Windows process creation identity' }
      : await suspendOwnedWindowsProcess(pid, creationTimeFileTime);
  }
  try {
    process.kill(pid, 'SIGSTOP');
    return { outcome: 'suspended', detail: `SIGSTOP pid ${pid}` };
  } catch (error: unknown) {
    return {
      outcome: 'error',
      detail: error instanceof Error ? error.message : String(error),
    };
  }
}

/** Resume a suspended server process, releasing only its helper-owned handles. */
export async function resumeServerProcess(pid: number): Promise<SuspendResult> {
  if (!Number.isInteger(pid) || pid <= 0) {
    return { outcome: 'error', detail: `invalid server pid: ${pid}` };
  }
  if (process.platform === 'win32') {
    return await resumeOwnedWindowsProcess(pid);
  }
  try {
    process.kill(pid, 'SIGCONT');
    return { outcome: 'resumed', detail: `SIGCONT pid ${pid}` };
  } catch (error: unknown) {
    const code =
      typeof error === 'object' && error !== null && 'code' in error
        ? (error as { code?: unknown }).code
        : undefined;
    if (code === 'ESRCH') {
      return { outcome: 'already_gone', detail: `pid ${pid} already gone (ESRCH)` };
    }
    return {
      outcome: 'error',
      detail: error instanceof Error ? error.message : String(error),
    };
  }
}

export async function scanProcessesUnderDirectory(directory: string): Promise<string[]> {
  const resolved = path.resolve(directory);
  let command: string;
  let args: string[];
  if (process.platform === 'win32') {
    command = 'powershell.exe';
    args = [
      '-NoProfile',
      '-NonInteractive',
      '-Command',
      '(Get-Process -Name perllsp,perl-lsp -ErrorAction SilentlyContinue).Path',
    ];
  } else {
    command = 'ps';
    args = ['-eo', 'args='];
  }
  const result = await runBoundedProcess(command, args, {
    shell: false,
    timeoutMs: PROCESS_SCAN_TIMEOUT_MS,
    maxOutputBytes: PROCESS_SCAN_OUTPUT_MAX_BYTES,
    terminationGraceMs: 1_000,
    terminationWatchdogMs: 5_000,
    windowsHide: true,
  });
  if (result.outcome !== 'completed') {
    throw new Error(
      `bundled-server process scan did not complete (${result.outcome}): ${result.diagnostic ?? ''}`,
    );
  }
  if (result.exitCode !== 0) {
    throw new Error(
      `bundled-server process scan exited ${result.exitCode}: ${(result.stderr || '').slice(0, 300)}`,
    );
  }
  const caseInsensitive = process.platform === 'win32' || process.platform === 'darwin';
  // Match the directory boundary, not a bare prefix: `/path/to/dir-other`
  // must not match a scan for `/path/to/dir`.
  const separator = process.platform === 'win32' ? '\\' : '/';
  const bounded = resolved.endsWith(separator) ? resolved : resolved + separator;
  const needle = caseInsensitive ? bounded.toLowerCase() : bounded;
  return result.stdout
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => {
      if (line.length === 0) {
        return false;
      }
      const haystack = caseInsensitive ? line.toLowerCase() : line;
      return haystack.startsWith(needle);
    });
}
