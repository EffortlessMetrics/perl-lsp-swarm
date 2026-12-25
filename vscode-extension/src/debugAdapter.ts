import * as vscode from 'vscode';
import * as path from 'path';
import * as fs from 'fs';
import {
  ExtensionOwnedWorkspaceWriteError,
  ensureWorkspaceDirectoryPath,
  replaceWorkspaceRegularFile,
  workspaceRegularFileExists,
} from './extensionOwnedWorkspaceWrite';
import {
  BinaryDownloader,
  classifyWindowsArm64Support,
  detectMusl,
  isAndroidEnvironment,
  isTermuxEnvironment,
} from './downloader';
import {
  CANONICAL_PERL_LANGUAGE_ID,
  PERL_ALIAS_LANGUAGE_ID,
  isPerlLanguageId,
} from './languageIdentity';
import { projectIncludePaths } from './projectIncludePaths';

export const VSCODE_DEBUG_TEST_COMMAND = 'perl-lsp.debugTest';
const DEBUGGING_GUIDE_URL =
  'https://github.com/EffortlessMetrics/perl-lsp/blob/master/docs/tutorials/DAP_USER_GUIDE.md';

export interface DebugTestLaunchTarget {
  label: string;
  program: string;
  args: string[];
}

function packagedDapTargetDirectoryForContext(
  context: vscode.ExtensionContext,
  isExecutable: (filePath: string) => boolean,
): string | undefined {
  const arch = process.arch === 'arm64' ? 'arm64' : process.arch === 'x64' ? 'x64' : undefined;
  const hostTargets =
    process.platform === 'linux' && arch && !isAndroidEnvironment() && !isTermuxEnvironment()
      ? [`${detectMusl() ? 'alpine' : 'linux'}-${arch}`]
      : process.platform === 'darwin' && arch
        ? [`darwin-${arch}`]
        : process.platform === 'win32' && arch
          ? arch === 'arm64'
            ? [
                'win32-arm64',
                ...(classifyWindowsArm64Support() === 'windows-11-or-newer' ? ['win32-x64'] : []),
              ]
            : ['win32-x64']
          : [];
  const dapName = process.platform === 'win32' ? 'perl-dap.exe' : 'perl-dap';

  let packagedTarget: unknown;
  try {
    const packageJson = JSON.parse(
      fs.readFileSync(path.join(context.extensionPath, 'package.json'), 'utf8'),
    ) as { __metadata?: { targetPlatform?: unknown } };
    packagedTarget = packageJson.__metadata?.targetPlatform;
    if (
      typeof packagedTarget === 'string' &&
      /^(?:linux|alpine|darwin|win32)-(?:x64|arm64)$/.test(packagedTarget)
    ) {
      return hostTargets.includes(packagedTarget) ? packagedTarget : undefined;
    }
  } catch {
    // Development test fixtures may omit package.json; inspect known payloads.
  }

  return hostTargets.find((target) =>
    isExecutable(path.join(context.extensionPath, 'bin', target, dapName)),
  );
}

// ---------------------------------------------------------------------------
// Debug configuration wizard helpers (exported for unit testing)
// ---------------------------------------------------------------------------

/** Template names available in the debug config wizard. */
export type DebugConfigTemplate =
  | 'launch-script'
  | 'attach-process'
  | 'remote-tcp-attach'
  | 'external-peer'
  | 'all';

/**
 * Deprecated selector retained as a compatibility alias for `remote-tcp-attach`
 * (#9868): the wizard never persisted template ids, but earlier extensions and
 * tests could pass `remote-ssh` programmatically. It produces the same honest
 * TCP-attach configuration — never an SSH-owned tunnel.
 */
export type LegacyDebugConfigTemplate = 'remote-ssh';

/**
 * Build the content of a `.vscode/launch.json` file for the given template.
 * Falls back to `launch-script` for unrecognised template names.
 */
export function buildLaunchJsonContent(template: DebugConfigTemplate | string): string {
  const launchScript = {
    type: 'perl',
    request: 'launch',
    name: 'Perl: Launch Script',
    program: '${file}',
    stopOnEntry: true,
    args: [],
    perlPath: 'perl',
  };

  const attachProcess = {
    type: 'perl',
    request: 'attach',
    name: 'Perl: Attach to Process',
    host: 'localhost',
    port: 13603,
    timeout: 5000,
  };

  // #9868: this is an ordinary DAP TCP attach. perl-lsp does not create, own,
  // or verify any SSH tunnel. Attach validation accepts loopback endpoints —
  // run a port forward you control for a remote debuggee — and refuses
  // private/link-local hosts at attach time (#5257).
  const remoteTcpAttach = {
    type: 'perl',
    request: 'attach',
    name: 'Perl: Remote TCP Attach',
    host: 'localhost',
    port: 13603,
    timeout: 10000,
  };

  const externalPeer = {
    type: 'perl',
    request: 'attach',
    name: 'Perl: External Debugger Peer (experimental)',
    // This host path is proven against repository fake/reference peers. A stock
    // Devel::ptkdb build still needs the partner-side protocol patch and receipt.
    externalPeer: '127.0.0.1:13604',
  };

  let configurations: object[];

  switch (template) {
    case 'attach-process':
      configurations = [attachProcess];
      break;
    // 'remote-ssh' is a legacy alias for the same honest TCP attach (#9868).
    case 'remote-tcp-attach':
    case 'remote-ssh':
      configurations = [remoteTcpAttach];
      break;
    case 'external-peer':
      configurations = [externalPeer];
      break;
    case 'all':
      configurations = [launchScript, attachProcess, remoteTcpAttach, externalPeer];
      break;
    case 'launch-script':
    default:
      configurations = [launchScript];
      break;
  }

  return JSON.stringify({ version: '0.2.0', configurations }, null, 4);
}

/**
 * Return true if a `.vscode/launch.json` exists under the given workspace root.
 */
export function hasLaunchJson(workspaceRoot: string): boolean {
  const launchPath = path.join(workspaceRoot, '.vscode', 'launch.json');
  return workspaceRegularFileExists(workspaceRoot, launchPath);
}

/**
 * The wizard's template choices as pure data (exported so unit tests can pin
 * the user-facing copy, #9868).
 *
 * The remote entry deliberately describes an ordinary DAP TCP attach to a
 * loopback endpoint, typically exposed by a port forward the user runs. The
 * adapter resolves the configured host and refuses private/link-local
 * addresses at attach time (#5257), so no choice copy may claim direct
 * non-loopback reachability. perl-lsp never creates, owns, or verifies an SSH
 * connection or tunnel, so no choice copy may claim otherwise.
 */
export interface DebugConfigTemplateChoice {
  label: string;
  description: string;
  detail: string;
  template: DebugConfigTemplate;
}

export function debugConfigTemplateChoices(): DebugConfigTemplateChoice[] {
  return [
    {
      label: '$(play) Launch Script',
      description: 'Run the active Perl file under the debugger',
      detail: 'Adds a "Launch Script" configuration — the most common starting point.',
      template: 'launch-script',
    },
    {
      label: '$(plug) Attach to Process',
      description: 'Connect to a running Perl process over TCP',
      detail: 'Adds an "Attach" configuration targeting localhost:13603.',
      template: 'attach-process',
    },
    {
      label: '$(remote) Remote TCP Attach',
      description:
        'Attach to a Perl debugger endpoint over TCP via loopback (run a port forward for a remote debuggee)',
      detail:
        'Adds a remote TCP attach configuration. Attach validation refuses private/link-local hosts (LAN or VPN addresses), so keep the host on loopback — such as localhost for a port forward you run to the debuggee.',
      template: 'remote-tcp-attach',
    },
    {
      label: '$(beaker) External Debugger Peer (experimental)',
      description: 'Connect to a peer implementation that already speaks the peer protocol',
      detail:
        'Developer preview. Host behavior is proven against repository peers; stock Devel::ptkdb compatibility is not yet proven.',
      template: 'external-peer',
    },
    {
      label: '$(list-flat) All Templates',
      description: 'Include native, attach, remote, and experimental peer configurations',
      detail:
        'Launch Script + Attach to Process + Remote TCP Attach + External Debugger Peer (experimental).',
      template: 'all',
    },
  ];
}

/**
 * Interactively create a `.vscode/launch.json` via a QuickPick wizard.
 * Called by the `perl-lsp.createDebugConfig` command.
 */
export async function createDebugConfigWizard(): Promise<void> {
  const workspaceFolders = vscode.workspace.workspaceFolders;
  if (!workspaceFolders || workspaceFolders.length === 0) {
    vscode.window.showErrorMessage(
      'Open a workspace folder first before creating a debug configuration.',
    );
    return;
  }

  // If multiple workspace folders exist, let the user pick one.
  let workspaceRoot: string;
  if (workspaceFolders.length === 1) {
    const onlyFolder = workspaceFolders[0];
    if (!onlyFolder) {
      return;
    }
    workspaceRoot = onlyFolder.uri.fsPath;
  } else {
    interface WorkspaceFolderItem extends vscode.QuickPickItem {
      fsPath: string;
    }

    const items: WorkspaceFolderItem[] = workspaceFolders.map((f) => ({
      label: f.name,
      description: f.uri.fsPath,
      fsPath: f.uri.fsPath,
    }));

    const picked = await vscode.window.showQuickPick(items, {
      placeHolder: 'Select workspace folder',
    });
    if (!picked) {
      return;
    }
    workspaceRoot = picked.fsPath;
  }

  const launchPath = path.join(workspaceRoot, '.vscode', 'launch.json');

  let replacingExisting = false;
  if (hasLaunchJson(workspaceRoot)) {
    const choice = await vscode.window.showWarningMessage(
      'A `.vscode/launch.json` already exists. Overwrite it?',
      'Overwrite',
      'Open Existing',
      'Cancel',
    );
    if (choice === 'Open Existing') {
      const doc = await vscode.workspace.openTextDocument(launchPath);
      await vscode.window.showTextDocument(doc);
      return;
    }
    if (choice !== 'Overwrite') {
      return;
    }
    replacingExisting = true;
  }

  interface TemplateItem extends vscode.QuickPickItem {
    template: DebugConfigTemplate;
    label: string;
    description: string;
    detail: string;
  }

  const templateItems: TemplateItem[] = debugConfigTemplateChoices();

  const selected = await vscode.window.showQuickPick(templateItems, {
    placeHolder: 'Choose a debug configuration template',
    title: 'Perl: Create Debug Configuration',
  });

  if (!selected) {
    return;
  }

  const content = buildLaunchJsonContent(selected.template);

  try {
    const vscodDir = path.join(workspaceRoot, '.vscode');
    await ensureWorkspaceDirectoryPath(workspaceRoot, vscodDir);
    await replaceWorkspaceRegularFile(workspaceRoot, launchPath, content, {
      replace: replacingExisting ? 'overwrite' : 'create-only',
    });
  } catch (err: unknown) {
    if (err instanceof ExtensionOwnedWorkspaceWriteError) {
      vscode.window.showErrorMessage(err.message);
      return;
    }
    const message = err instanceof Error ? err.message : String(err);
    vscode.window.showErrorMessage(`Failed to write launch.json: ${message}`);
    return;
  }

  const friendlyName = selected.label.replace(/\$\([^)]+\)\s*/g, '');
  const choice = await vscode.window.showInformationMessage(
    `Created .vscode/launch.json with "${friendlyName}" template.`,
    'Open File',
  );

  if (choice === 'Open File') {
    const doc = await vscode.workspace.openTextDocument(launchPath);
    await vscode.window.showTextDocument(doc);
  }
}

/**
 * Check for missing debug configuration on first Perl file open and offer
 * a one-time prompt to create it.
 *
 * The prompt is only shown once per VS Code session (tracked via the
 * `_debugConfigPromptShown` module-level flag).
 */
let _debugConfigPromptShown = false;

export async function offerDebugConfigOnFirstPerlOpen(
  document: vscode.TextDocument,
): Promise<void> {
  if (_debugConfigPromptShown) {
    return;
  }
  if (!isPerlLanguageId(document.languageId)) {
    return;
  }

  const workspaceFolders = vscode.workspace.workspaceFolders;
  if (!workspaceFolders || workspaceFolders.length === 0) {
    return;
  }

  const firstFolder = workspaceFolders[0];
  if (!firstFolder) {
    return;
  }

  const workspaceRoot = firstFolder.uri.fsPath;
  if (hasLaunchJson(workspaceRoot)) {
    return;
  }

  _debugConfigPromptShown = true;

  const choice = await vscode.window.showInformationMessage(
    'No Perl debug configuration found. Would you like to set up debugging?',
    'Create Debug Config',
    'Not Now',
  );

  if (choice === 'Create Debug Config') {
    await createDebugConfigWizard();
  }
}

/** Reset the per-session prompt flag (used in tests). */
export function resetDebugConfigPromptFlag(): void {
  _debugConfigPromptShown = false;
}

export const VSCODE_RUN_TEST_COMMAND = 'perl-lsp.runTests';

/**
 * Give a launch the module path it needs, through the `PERL5LIB` entry of its
 * `env`. perl-dap honours that entry and nothing else: it keeps `includePaths`
 * as report data only (PLSP-SPEC-0022).
 *
 * `includePaths` in the launch configuration is the person's own list, even
 * when empty. Without one, and without their own `PERL5LIB`, the launch finds
 * modules where the editor does.
 */
export function addModulePathToLaunch(
  config: vscode.DebugConfiguration,
  folder: vscode.WorkspaceFolder | undefined,
): void {
  const env: unknown = config.env ?? {};
  if (typeof env !== 'object' || env === null || Array.isArray(env)) {
    return; // perl-dap explains what is wrong with it.
  }
  const own = (env as Record<string, unknown>).PERL5LIB;
  const ownEntries = typeof own === 'string' && own !== '' ? own.split(path.delimiter) : [];

  let directories: string[] = [];
  // Launch files that this extension wrote before contain an empty list.
  if (Array.isArray(config.includePaths) && config.includePaths.length > 0) {
    directories = (config.includePaths as unknown[])
      .filter((entry): entry is string => typeof entry === 'string' && entry.trim() !== '')
      .map((entry) =>
        // VS Code replaces `${workspaceFolder}` and the like after this step.
        path.isAbsolute(entry) || entry.startsWith('${') || !folder
          ? entry
          : path.resolve(folder.uri.fsPath, entry),
      );
  } else if (own === undefined && folder) {
    directories = projectIncludePaths(folder.uri);
  }
  if (directories.length === 0) {
    return;
  }

  const entries = [...new Set([...directories, ...ownEntries])];
  config.env = { ...env, PERL5LIB: entries.join(path.delimiter) };
}

export function parseDebugTestLaunchTarget(test: unknown): DebugTestLaunchTarget | undefined {
  if (typeof test === 'string') {
    return parseDebugTestId(test);
  }

  if (!test || typeof test !== 'object') {
    return undefined;
  }

  const candidate = test as {
    id?: unknown;
    label?: unknown;
    uri?: { fsPath?: unknown };
    args?: unknown;
  };

  if (typeof candidate.uri?.fsPath === 'string' && candidate.uri.fsPath.trim()) {
    return {
      label:
        typeof candidate.label === 'string' && candidate.label.trim()
          ? candidate.label
          : path.basename(candidate.uri.fsPath),
      program: candidate.uri.fsPath,
      args: normalizeDebugArgs(candidate.args),
    };
  }

  if (typeof candidate.id === 'string') {
    return parseDebugTestId(candidate.id);
  }

  return undefined;
}

function parseDebugTestId(testId: string): DebugTestLaunchTarget | undefined {
  const trimmed = testId.trim();
  if (!trimmed) {
    return undefined;
  }

  const splitIndex = trimmed.lastIndexOf('::');
  const fileOrUri = splitIndex >= 0 ? trimmed.slice(0, splitIndex) : trimmed;
  const label = splitIndex >= 0 ? trimmed.slice(splitIndex + 2) : path.basename(fileOrUri);
  const program = toFsPath(fileOrUri);

  if (!program) {
    return undefined;
  }

  return { label, program, args: [] };
}

function toFsPath(fileOrUri: string): string | undefined {
  const trimmed = fileOrUri.trim();
  if (!trimmed) {
    return undefined;
  }

  if (!trimmed.startsWith('file:')) {
    return trimmed;
  }

  try {
    const url = new URL(trimmed);
    const decodedPath = decodeURIComponent(url.pathname);
    if (process.platform === 'win32') {
      return decodedPath.replace(/^\/([A-Za-z]:)/, '$1').replace(/\//g, path.sep);
    }
    return decodedPath;
  } catch {
    const parsedUri = vscode.Uri.parse(trimmed);
    return typeof parsedUri.fsPath === 'string' && parsedUri.fsPath.trim()
      ? parsedUri.fsPath
      : undefined;
  }
}

function normalizeDebugArgs(value: unknown): string[] {
  if (!Array.isArray(value)) {
    return [];
  }

  return value.filter((entry): entry is string => typeof entry === 'string');
}

/** Regex for the shape of a `host:port` peer address (IPv4/hostname, not IPv6). */
const PEER_ADDR_RE = /^([^\s:]+):(\d+)$/;

/** A connectable TCP port: an integer in 1..=65535 (0 = "allocate" is not connectable). */
function isConnectablePort(port: unknown): port is number {
  return typeof port === 'number' && Number.isInteger(port) && port > 0 && port <= 65535;
}

function hasOwn(object: object, key: string): boolean {
  return Object.prototype.hasOwnProperty.call(object, key);
}

/**
 * Return the reason an explicitly selected non-native debugger configuration
 * cannot be honored, or `undefined` when it is valid or native.
 *
 * The descriptor factory uses this before spawning `perl-dap`. An invalid or
 * unsupported external selection must stop the launch; it must not become an
 * empty argv list that silently starts the native debugger instead.
 */
export function externalDebuggerConfigurationError(
  config: vscode.DebugConfiguration | undefined,
): string | undefined {
  if (!config) {
    return undefined;
  }

  const backend = config.debuggerBackend;
  const hasFlatPeer = hasOwn(config, 'externalPeer');

  if (backend === 'ptkdb-bootstrap') {
    return (
      'The VS Code adapter does not yet wire debuggerBackend="ptkdb-bootstrap". ' +
      'Generate the bootstrap explicitly with perl-dap --ptkdb-bootstrap-rc.'
    );
  }

  if (backend !== undefined && !['native', 'external'].includes(String(backend))) {
    return `Unsupported debuggerBackend value: ${String(backend)}`;
  }

  if (hasFlatPeer && backend === 'native') {
    return 'externalPeer conflicts with debuggerBackend="native"';
  }

  const requestsExternal = hasFlatPeer || backend === 'external';
  if (!requestsExternal) {
    // A dangling structured selection without an explicit external backend
    // would otherwise collapse into native debugging while appearing wired up.
    if (hasOwn(config, 'externalDebugger')) {
      return (
        'externalDebugger requires debuggerBackend="external" to take effect; ' +
        'this configuration would otherwise silently use native debugging'
      );
    }
    return undefined;
  }

  if (hasFlatPeer && backend === 'external') {
    return 'Use either externalPeer or debuggerBackend="external" with externalDebugger, not both';
  }

  if (hasFlatPeer) {
    if (typeof config.externalPeer !== 'string') {
      return 'externalPeer must be a HOST:PORT string';
    }
    const match = PEER_ADDR_RE.exec(config.externalPeer.trim());
    if (!match || !isConnectablePort(Number(match[2]))) {
      return 'externalPeer must use a hostname or IPv4 address and a port in 1..=65535';
    }
    return undefined;
  }

  if (
    !config.externalDebugger ||
    typeof config.externalDebugger !== 'object' ||
    Array.isArray(config.externalDebugger)
  ) {
    return 'debuggerBackend="external" requires an externalDebugger object';
  }

  const external = config.externalDebugger as {
    control?: unknown;
    host?: unknown;
    kind?: unknown;
    mode?: unknown;
    port?: unknown;
  };
  if (
    external.kind !== undefined &&
    (typeof external.kind !== 'string' || !['ptkdb', 'custom'].includes(external.kind))
  ) {
    return `Unsupported externalDebugger.kind value: ${String(external.kind)} (expected "ptkdb" or "custom")`;
  }
  const mode = typeof external.mode === 'string' ? external.mode : 'connect';
  const control = typeof external.control === 'string' ? external.control : 'mirror';
  const host =
    typeof external.host === 'string' && external.host.trim() ? external.host.trim() : '127.0.0.1';

  if (host.includes(':') || /\s/.test(host)) {
    return 'externalDebugger.host must be a hostname or IPv4 address without whitespace';
  }
  if (control !== 'mirror') {
    return 'Only mirror control is currently behavior-backed for external debugger peers';
  }

  if (mode === 'connect') {
    if (!isConnectablePort(external.port)) {
      return 'externalDebugger connect mode requires a port in 1..=65535';
    }
    return undefined;
  }

  if (mode === 'listen') {
    // Rejected at configuration time (#7313 review): perl-dap mints the
    // session token internally and deliberately never logs it, so a peer
    // started separately by the operator can never present the authenticated
    // `peer/hello`. Until a credential-delivery path exists, keep this mode
    // out of the advertised surface instead of letting the session hang until
    // the handshake timeout.
    return 'externalDebugger mode="listen" is not wired yet: perl-dap cannot deliver the peer session token to a separately launched debugger';
  }

  if (mode === 'launchPeer') {
    return 'externalDebugger mode="launchPeer" is not implemented';
  }

  return `Unsupported externalDebugger mode: ${String(mode)}`;
}

/**
 * Resolve the external-peer `HOST:PORT` a valid debug config asks perl-dap to
 * connect to, or `undefined` when the config does not request connect mode.
 */
function resolveExternalPeerAddress(
  config: vscode.DebugConfiguration | undefined,
): string | undefined {
  if (!config) {
    return undefined;
  }

  const flat = config.externalPeer;
  if (typeof flat === 'string') {
    const match = PEER_ADDR_RE.exec(flat.trim());
    if (match && isConnectablePort(Number(match[2]))) {
      return `${match[1]}:${Number(match[2])}`;
    }
  }

  if (
    config.debuggerBackend === 'external' &&
    config.externalDebugger &&
    typeof config.externalDebugger === 'object'
  ) {
    const external = config.externalDebugger as { host?: unknown; port?: unknown; mode?: unknown };
    const mode = typeof external.mode === 'string' ? external.mode : 'connect';
    const host =
      typeof external.host === 'string' && external.host.trim()
        ? external.host.trim()
        : '127.0.0.1';
    if (
      mode === 'connect' &&
      isConnectablePort(external.port) &&
      !host.includes(':') &&
      !/\s/.test(host)
    ) {
      return `${host}:${external.port}`;
    }
  }

  return undefined;
}

/**
 * Resolve the `HOST[:PORT]` bind spec for a valid `mode: "listen"`
 * external-peer config, or `undefined` for another mode.
 */
function resolveExternalPeerListenBind(
  config: vscode.DebugConfiguration | undefined,
): string | undefined {
  if (
    !config ||
    config.debuggerBackend !== 'external' ||
    !config.externalDebugger ||
    typeof config.externalDebugger !== 'object'
  ) {
    return undefined;
  }
  const external = config.externalDebugger as { host?: unknown; port?: unknown; mode?: unknown };
  if (external.mode !== 'listen') {
    return undefined;
  }
  const host =
    typeof external.host === 'string' && external.host.trim() ? external.host.trim() : '127.0.0.1';
  if (host.includes(':') || /\s/.test(host)) {
    return undefined;
  }
  // Port 0 or an absent port asks perl-dap to allocate an ephemeral port.
  return isConnectablePort(external.port) ? `${host}:${external.port}` : host;
}

/**
 * Build the argv `perl-dap` is spawned with from a validated debug config.
 *
 * The descriptor factory calls [`externalDebuggerConfigurationError`] first.
 * This function intentionally remains a pure argv projection for unit tests and
 * callers that have already validated the explicit backend selection.
 */
export function buildDapExecutableArgs(
  config: vscode.DebugConfiguration | undefined,
  hostWorkspaceRoot?: string,
  trustedRoots?: readonly string[],
): string[] {
  const peer = resolveExternalPeerAddress(config);
  if (peer) {
    return ['--external-peer', peer];
  }
  const listen = resolveExternalPeerListenBind(config);
  if (listen) {
    return ['--external-peer-listen', listen];
  }
  // The editor workspace is host-owned startup authority. Supplying it to
  // perl-dap keeps native launches usable without allowing launch.json data to
  // create or widen authority. The root is canonicalized first: the native
  // adapter rejects symlink roots, so forwarding the link would refuse every
  // launch in a symlinked workspace instead of debugging it.
  //
  // #16554: user-configured roots (`perl-lsp.debug.trustedRoots`) are
  // forwarded after the host root, one `--trusted-root` per entry, so the
  // server refusal advice is followable from editor settings. Entries are
  // canonicalized with the same realpath fallback. Folder-less launches stay
  // refused earlier (resolveDebugConfiguration) unless at least one configured
  // root supplies the launch authority the server requires.
  const args: string[] = [];
  // The native adapter rejects duplicate (raw or canonical) trusted roots at
  // startup (#16554 review), so the host root and the configured roots are
  // deduplicated by their canonical path: one flag per distinct directory.
  // Canonicalization doubles as the alias check — a configured root that
  // resolves to the same realpath as the session root is a duplicate, not a
  // second authority.
  const seenRoots = new Set<string>();
  if (hostWorkspaceRoot && hostWorkspaceRoot.trim().length > 0) {
    const canonicalRoot = canonicalizeWorkspaceRoot(hostWorkspaceRoot.trim());
    args.push('--trusted-root', canonicalRoot);
    seenRoots.add(canonicalRoot);
  }
  if (trustedRoots) {
    for (const root of trustedRoots) {
      if (typeof root === 'string' && root.trim().length > 0) {
        const canonicalRoot = canonicalizeWorkspaceRoot(root.trim());
        if (!seenRoots.has(canonicalRoot)) {
          args.push('--trusted-root', canonicalRoot);
          seenRoots.add(canonicalRoot);
        }
      }
    }
  }
  return args;
}

/** Resolve symlinks/aliases in a host workspace root, falling back to the
 * trimmed input when resolution fails (missing dir, permissions). */
export function canonicalizeWorkspaceRoot(root: string): string {
  try {
    return fs.realpathSync(root);
  } catch {
    return root;
  }
}

/** #16554: warning shown when a debug launch cannot obtain startup authority.
 * The message names the machine-scoped setting that supplies the alternative
 * authority, because this warning is the only guidance the user sees. */
export const FOLDERLESS_DEBUG_LAUNCH_MESSAGE =
  'Perl debugging requires an open workspace folder or a configured trusted root. ' +
  'Set `perl-lsp.debug.trustedRoots` (a machine-scoped setting) in your user settings, ' +
  'then reload the window.';

const TRUSTED_ROOTS_SECTION = 'perl-lsp';
const TRUSTED_ROOTS_KEY = 'debug.trustedRoots';

/**
 * The user-owned trusted roots (`perl-lsp.debug.trustedRoots`) forwarded to
 * perl-dap as launch authority (#16554).
 *
 * The setting is machine-scoped so committed workspace settings can never
 * widen launch authority. Non-string and blank entries are ignored so a
 * malformed value degrades to "no configured roots", never to a broken argv.
 */
export function configuredTrustedRoots(): string[] {
  const value: unknown = vscode.workspace
    .getConfiguration(TRUSTED_ROOTS_SECTION)
    .get(TRUSTED_ROOTS_KEY, [] as string[]);
  if (!Array.isArray(value)) {
    return [];
  }
  return value.filter(
    (entry): entry is string => typeof entry === 'string' && entry.trim().length > 0,
  );
}

/**
 * The refusal reason for a folder-less debug launch, or `undefined` when the
 * launch may proceed (#16554).
 *
 * A launch with no open workspace folder, no configured trusted root, and no
 * external peer can never obtain startup authority: perl-dap refuses it over
 * the wire with CLI flags (`--trusted-root` / `--allow-unbounded`) the
 * extension UI does not expose — a first-contact dead end. Refusing in the
 * extension, before the adapter is spawned, replaces that dead end with
 * guidance the user can act on.
 *
 * The launch stays allowed whenever the spawned adapter would carry its own
 * startup authority: a configured trusted root (forwarded by
 * `buildDapExecutableArgs`) or an external peer connection, which perl-dap
 * starts before its launch-authority gate. Re-projecting the argv here —
 * instead of listing authority sources again — keeps this predicate from
 * drifting from what the adapter is actually spawned with.
 */
export function folderlessDebugLaunchRefusal(
  config: vscode.DebugConfiguration | undefined,
  workspaceFolder?: vscode.WorkspaceFolder,
): string | undefined {
  // The launch's own folder decides, not whether any folder happens to be
  // open (#16554 review): a folderless session (VS Code passes
  // `startDebugging(undefined, …)` / `folder === undefined`) carries no
  // workspace root, so the descriptor emits no `--trusted-root` and perl-dap
  // would reach exactly the refusal this predicate exists to prevent.
  if (workspaceFolder) {
    return undefined;
  }
  if (buildDapExecutableArgs(config, undefined, configuredTrustedRoots()).length > 0) {
    return undefined;
  }
  return FOLDERLESS_DEBUG_LAUNCH_MESSAGE;
}

export class PerlDebugAdapterDescriptorFactory implements vscode.DebugAdapterDescriptorFactory {
  constructor(private readonly context: vscode.ExtensionContext) {}

  createDebugAdapterDescriptor(
    session: vscode.DebugSession,
    _executable: vscode.DebugAdapterExecutable | undefined,
  ): vscode.ProviderResult<vscode.DebugAdapterDescriptor> {
    const configurationError = externalDebuggerConfigurationError(session?.configuration);
    if (configurationError) {
      void vscode.window.showErrorMessage(
        `Perl debugger configuration error: ${configurationError} Native debugging was not started.`,
      );
      return undefined;
    }

    // Try to find perl-dap in PATH or use bundled version.
    const dapPath = this.findDebugAdapter();

    if (!dapPath) {
      vscode.window
        .showErrorMessage(
          'Perl Debug Adapter (perl-dap) not found. Debugging requires perl-dap. ' +
            'Use "Perl LSP: Reinstall" from the Command Palette to re-download it, ' +
            'or install it manually with: cargo install perl-dap.',
          'Reinstall',
          'Open Debugging Guide',
        )
        .then((sel) => {
          if (sel === 'Reinstall') {
            void vscode.commands.executeCommand('perl-lsp.reinstall');
          } else if (sel === 'Open Debugging Guide') {
            void vscode.env.openExternal(vscode.Uri.parse(DEBUGGING_GUIDE_URL));
          }
        });
      return undefined;
    }

    const args = buildDapExecutableArgs(
      session?.configuration,
      session?.workspaceFolder?.uri.fsPath,
      configuredTrustedRoots(),
    );
    return new vscode.DebugAdapterExecutable(dapPath, args, {
      env: { ...process.env, RUST_LOG: 'debug' },
    });
  }

  private findDebugAdapter(): string | undefined {
    const binary = process.platform === 'win32' ? 'perl-dap.exe' : 'perl-dap';

    // Prefer the adapter shipped by this extension. This keeps a clean
    // installed profile bound to the package it just loaded instead of an
    // unrelated adapter found in managed storage or PATH.
    const targetDirectory = packagedDapTargetDirectoryForContext(this.context, (candidate) =>
      this.isExecutable(candidate),
    );
    if (targetDirectory) {
      const bundledDap = path.join(this.context.extensionPath, 'bin', targetDirectory, binary);
      if (this.isExecutable(bundledDap)) {
        return bundledDap;
      }
    }

    // Next, check the auto-download directory (ships with perl-lsp)
    const downloadedDap = BinaryDownloader.getLocalDapPath(this.context);
    if (this.isExecutable(downloadedDap)) {
      return downloadedDap;
    }

    // Next, try to find perl-dap in PATH
    const pathDap = this.findExecutable('perl-dap');
    if (pathDap) {
      return pathDap;
    }

    // Otherwise, check common installation locations
    const possiblePaths: string[] = [
      path.join(process.env.HOME || '', '.cargo', 'bin', binary),
      path.join(process.env.CARGO_HOME || '', 'bin', binary),
    ];
    if (process.platform !== 'win32') {
      possiblePaths.push('/usr/local/bin/perl-dap', '/usr/bin/perl-dap');
    }

    for (const candidate of possiblePaths) {
      if (this.isExecutable(candidate)) {
        return candidate;
      }
    }

    return undefined;
  }

  private findExecutable(command: string): string | undefined {
    // If it's already an absolute path, check it
    if (path.isAbsolute(command)) {
      return this.isExecutable(command) ? command : undefined;
    }

    const pathEnv = process.env.PATH || '';
    const pathDirs = pathEnv.split(path.delimiter);

    // On Windows, we need to check extensions
    const isWindows = process.platform === 'win32';
    const extensions = isWindows
      ? process.env.PATHEXT
        ? process.env.PATHEXT.split(';')
        : ['.EXE', '.CMD', '.BAT', '.COM']
      : [''];

    for (const dir of pathDirs) {
      if (!dir) continue;

      for (const ext of extensions) {
        const fullPath = path.join(dir, command + ext);
        if (this.isExecutable(fullPath)) {
          return fullPath;
        }
      }
    }

    return undefined;
  }

  private isExecutable(filePath: string): boolean {
    try {
      const fsModule = require('fs');
      // Check if file exists and is a file
      const stats = fsModule.statSync(filePath);
      if (!stats.isFile()) return false;

      // On Windows, existence is enough (permissions are complex)
      // On Unix, check for execute permission
      if (process.platform !== 'win32') {
        fsModule.accessSync(filePath, fsModule.constants.X_OK);
      }
      return true;
    } catch {
      return false;
    }
  }
}

export class PerlDebugConfigurationProvider implements vscode.DebugConfigurationProvider {
  resolveDebugConfiguration(
    folder: vscode.WorkspaceFolder | undefined,
    config: vscode.DebugConfiguration,
    _token?: vscode.CancellationToken,
  ): vscode.ProviderResult<vscode.DebugConfiguration> {
    // Alias debug contract (#7699): a `type: perl5` launch configuration
    // resolves onto the one contributed `perl` debugger. Only `perl` is a
    // contributed debugger, and only its contributor may register its
    // descriptor factory — registering one for `perl5` throws at
    // activation — so the alias is rewritten here, before VS Code looks
    // the debugger up for the resolved configuration.
    if (config.type === PERL_ALIAS_LANGUAGE_ID) {
      config.type = CANONICAL_PERL_LANGUAGE_ID;
    }
    // If launch.json is missing or empty
    if (!config.type && !config.request && !config.name) {
      const editor = vscode.window.activeTextEditor;
      if (editor && isPerlLanguageId(editor.document.languageId)) {
        config.type = 'perl';
        config.name = 'Launch Perl';
        config.request = 'launch';
        config.program = '${file}';
      }
    }

    if (config.request === 'attach') {
      // TCP host/port is the only supported attach mode: the adapter refuses
      // processId attach fail-closed (#8109), so no template, snippet, or
      // schema here advertises it. External-peer fields are validated
      // separately by the descriptor factory.
      // Preserve an explicit legacy processId unchanged when forwarding an
      // existing configuration for adapter diagnostics; never default it into
      // the TCP host/port path. The adapter owns the deterministic #8109
      // refusal for that compatibility input.
      if (config.processId === undefined || config.processId === null) {
        if (!config.host) {
          config.host = 'localhost';
        }
        if (config.port === undefined || config.port === null) {
          config.port = 13603;
        }
      }
      return config;
    }

    // #16554: refuse folder-less launches before the adapter is spawned. The
    // synthesized launch above and explicit launch configurations share this
    // path; returning undefined aborts the debug session per the
    // resolveDebugConfiguration contract. Attach requests are exempt: no
    // debuggee is launched, so no workspace-rooted launch authority is needed.
    if (config.request === 'launch') {
      const refusal = folderlessDebugLaunchRefusal(config, folder);
      if (refusal) {
        void vscode.window.showWarningMessage(refusal);
        return undefined;
      }
    }

    if (!config.program) {
      return vscode.window.showInformationMessage('Cannot find a Perl file to debug').then(() => {
        return undefined;
      });
    }

    addModulePathToLaunch(config, folder);

    return config;
  }

  provideDebugConfigurations(
    _folder: vscode.WorkspaceFolder | undefined,
    _token?: vscode.CancellationToken,
  ): vscode.ProviderResult<vscode.DebugConfiguration[]> {
    return [
      {
        type: 'perl',
        request: 'launch',
        name: 'Launch Perl Script',
        program: '${file}',
        stopOnEntry: true,
        args: [],
      },
      {
        type: 'perl',
        request: 'launch',
        name: 'Launch Perl Test',
        program: '${file}',
        stopOnEntry: false,
        args: [],
        env: {
          PERL_TEST_HARNESS_DUMP_TAP: '1',
        },
      },
      {
        type: 'perl',
        request: 'attach',
        name: 'Attach by TCP',
        host: 'localhost',
        port: 13603,
        timeout: 5000,
      },
    ];
  }
}

export function activateDebugger(context: vscode.ExtensionContext) {
  // Register the debug adapter
  const provider = new PerlDebugConfigurationProvider();
  context.subscriptions.push(vscode.debug.registerDebugConfigurationProvider('perl', provider));

  const factory = new PerlDebugAdapterDescriptorFactory(context);
  context.subscriptions.push(vscode.debug.registerDebugAdapterDescriptorFactory('perl', factory));

  // Alias debug contract (#7699): a `type: perl5` launch configuration is
  // owned by this provider for resolution (so onDebugResolve:perl5 has an
  // owner) and rewritten to the contributed `perl` type there, which routes
  // it to the one canonical factory below. Registering a descriptor factory
  // for `perl5` is forbidden — only the contributor of a debugger may
  // register its factory, and this package contributes exactly one debugger.
  context.subscriptions.push(
    vscode.debug.registerDebugConfigurationProvider(PERL_ALIAS_LANGUAGE_ID, provider),
  );

  // Register debug commands
  context.subscriptions.push(
    vscode.commands.registerCommand(VSCODE_DEBUG_TEST_COMMAND, (test: unknown) => {
      const target = parseDebugTestLaunchTarget(test);
      if (!target) {
        void vscode.window.showErrorMessage(
          'Cannot debug this test: the test location could not be resolved. ' +
            'Save the file and try again, or launch the debugger manually via the Run and Debug panel.',
        );
        return undefined;
      }

      const config: vscode.DebugConfiguration = {
        type: 'perl',
        name: `Debug ${target.label}`,
        request: 'launch',
        program: target.program,
        stopOnEntry: false,
        args: target.args,
      };

      // #16554: this command synthesizes a launch too, so it refuses
      // folder-less launches under the same conditions as
      // resolveDebugConfiguration, and before any adapter is spawned. The
      // unresolvable-target error above stays first: a broken test payload
      // deserves its specific message, not the workspace guidance. The
      // launch's own folder is the one containing the debugged program —
      // resolved here instead of letting VS Code treat
      // `startDebugging(undefined, …)` as a folderless session (#16554
      // review); the containing folder, not the first folder, so a
      // multi-root workspace still roots the session where the program lives.
      const workspaceFolder = vscode.workspace.getWorkspaceFolder(vscode.Uri.file(target.program));
      const refusal = folderlessDebugLaunchRefusal(config, workspaceFolder);
      if (refusal) {
        void vscode.window.showWarningMessage(refusal);
        return undefined;
      }

      return vscode.debug.startDebugging(workspaceFolder, config);
    }),
  );

  // Register the debug configuration wizard command
  context.subscriptions.push(
    vscode.commands.registerCommand('perl-lsp.createDebugConfig', () => {
      return createDebugConfigWizard();
    }),
  );
}
