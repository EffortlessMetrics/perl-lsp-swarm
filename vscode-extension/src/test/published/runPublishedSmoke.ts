import * as fs from 'fs';
import * as crypto from 'crypto';
import * as https from 'https';
import * as os from 'os';
import * as path from 'path';
import { execSync, spawnSync } from 'child_process';
import {
  downloadAndUnzipVSCode,
  resolveCliArgsFromVSCodeExecutablePath,
  runTests,
} from '@vscode/test-electron';
import { resolveVSCodeTestVersion } from '../vscodeHostVersion';
import { downloadVsCodeHostOrWriteFailureReceipt } from '../vscodeHostResolution';
import { runWithoutForcedWorkspaceTrust } from '../runVsCodeTests';
import { workspaceSmokeLaunchArgs, workspaceSmokeTrustMode } from '../workspaceSmokeOptions';

const EXTENSION_ID = 'EffortlessMetrics.perl-lsp-rs';

class CandidateBoundPlatformUnavailableError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'CandidateBoundPlatformUnavailableError';
  }
}

type ExtensionSource = 'marketplace' | 'open-vsx' | 'vsix';

function envValue(name: string): string {
  return process.env[name]?.trim() ?? '';
}

export function hasCompleteCandidateIdentity(env: NodeJS.ProcessEnv): boolean {
  const candidateId = env.PERL_LSP_CANDIDATE_ID?.trim() ?? '';
  const artifactSetId = env.PERL_LSP_ARTIFACT_SET_ID?.trim() ?? '';
  const sourceSha = env.PERL_LSP_CURRENT_SOURCE_SHA?.trim() ?? '';
  const manifest = env.PERL_LSP_CANDIDATE_ARTIFACT_MANIFEST?.trim() ?? '';
  // A source SHA also identifies a standalone first-hour run. Candidate-only
  // fields opt into the stronger identity contract, which remains all-or-none.
  if (!candidateId && !artifactSetId && !manifest) {
    return false;
  }
  if (!candidateId || !artifactSetId || !sourceSha || !manifest) {
    throw new Error(
      'Candidate-bound packaged smoke requires candidate ID, frozen product SHA, artifact-set ID, and artifact manifest together.',
    );
  }
  return true;
}

export interface CandidateBoundInstallContext {
  source: ExtensionSource;
  version: string;
  vsixPath: string;
  candidateBound: boolean;
}

export function assertCandidateBoundInstallSource({
  source,
  version,
  vsixPath,
  candidateBound,
}: CandidateBoundInstallContext): void {
  if (!candidateBound) {
    return;
  }
  if (source === 'marketplace') {
    throw new Error(
      version
        ? 'Candidate-bound installed acceptance refuses Marketplace installs because the installed extension VSIX digest cannot be observed; use source=vsix with an exact VSIX path and observed digest.'
        : 'Candidate-bound installed acceptance refuses Marketplace latest; use source=vsix with an exact VSIX path and observed digest.',
    );
  }
  if (source === 'open-vsx' && !version) {
    throw new Error(
      'Candidate-bound installed acceptance requires an exact Open VSX version so the downloaded VSIX can be observed and hashed.',
    );
  }
  if (source === 'vsix' && !vsixPath) {
    throw new Error(
      'Candidate-bound installed acceptance requires PERL_LSP_PUBLISHED_VSIX_PATH for an observed VSIX artifact.',
    );
  }
}

export function assertCandidateBoundPlatform(
  platform: string,
  candidateBound: boolean,
  completeCandidateIdentity = false,
): void {
  if (candidateBound && platform === 'win32' && !completeCandidateIdentity) {
    throw new CandidateBoundPlatformUnavailableError(
      'Candidate-bound Windows installed acceptance requires candidate ID, artifact-set ID, frozen product SHA, and artifact manifest before bundled-server digest binding.',
    );
  }
  if (candidateBound && platform !== 'linux' && platform !== 'win32') {
    throw new CandidateBoundPlatformUnavailableError(
      `Candidate-bound installed acceptance is supported only on Linux and Windows; refusing ${platform} bundled-server digest binding.`,
    );
  }
}

function smokePlatformLabel(): string {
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

function smokeReceiptLabel(): string {
  const label = envValue('PERL_LSP_SMOKE_SOURCE_LABEL') || 'packaged-bundle';
  if (!/^[A-Za-z0-9_-]+$/.test(label)) {
    throw new Error(`Smoke receipt label must be a single safe path component, got ${label}`);
  }
  return label;
}

function configureInstalledAcceptanceReceipt(
  extensionTestsEnv: NodeJS.ProcessEnv,
  receiptsRoot: string,
): void {
  if (process.env.PERL_LSP_PACKAGED_BUNDLE_SMOKE !== '1') {
    return;
  }

  const candidateId = envValue('PERL_LSP_CANDIDATE_ID');
  const artifactSetId = envValue('PERL_LSP_ARTIFACT_SET_ID');
  const frozenProductSha = envValue('PERL_LSP_CURRENT_SOURCE_SHA');
  const artifactManifest = envValue('PERL_LSP_CANDIDATE_ARTIFACT_MANIFEST');
  const candidateIdentityPresent = Boolean(
    candidateId || artifactSetId || frozenProductSha || artifactManifest,
  );
  if (
    candidateIdentityPresent &&
    (!candidateId || !artifactSetId || !frozenProductSha || !artifactManifest)
  ) {
    throw new Error(
      'Candidate-bound packaged smoke requires candidate ID, frozen product SHA, artifact-set ID, and artifact manifest together.',
    );
  }
  if (candidateIdentityPresent) {
    const label = smokeReceiptLabel();
    extensionTestsEnv.PERL_LSP_VERIFIED_OUTPUT = path.join(
      receiptsRoot,
      label,
      smokePlatformLabel(),
      'verified_child_receipt.json',
    );
  }
}

function toolchainNpmVersion(): string {
  const npmUserAgent = process.env.npm_config_user_agent ?? '';
  const configuredVersion = /(?:^|\s)npm\/([^\s]+)/.exec(npmUserAgent)?.[1];
  if (configuredVersion) {
    return configuredVersion;
  }
  try {
    return execSync('npm --version', {
      encoding: 'utf8',
      windowsHide: true,
    }).trim();
  } catch {
    return 'unknown';
  }
}

function selectedVsixSha256(installTarget: string): string | undefined {
  if (!fs.existsSync(installTarget) || !fs.statSync(installTarget).isFile()) {
    return undefined;
  }
  return crypto.createHash('sha256').update(fs.readFileSync(installTarget)).digest('hex');
}

function snapshotInstallTarget(
  source: ExtensionSource,
  installTarget: string,
  downloadDir: string,
): { installTarget: string; vsixSha256?: string } {
  if (source === 'marketplace') {
    return { installTarget };
  }
  // Capture once before installation. The private child directory preserves the
  // archive basename without replacing an Open VSX download in its parent.
  const bytes = fs.readFileSync(installTarget);
  const vsixSha256 = crypto.createHash('sha256').update(bytes).digest('hex');
  const snapshotDir = fs.mkdtempSync(path.join(downloadDir, 'vsix-snapshot-'));
  const snapshotPath = path.join(snapshotDir, path.basename(installTarget));
  fs.writeFileSync(snapshotPath, bytes, { flag: 'wx' });
  return { installTarget: snapshotPath, vsixSha256 };
}

function assertVsixSnapshot(installTarget: string, vsixSha256: string | undefined): void {
  if (vsixSha256 === undefined) {
    return;
  }
  if (selectedVsixSha256(installTarget) !== vsixSha256) {
    throw new Error(`Published VSIX snapshot changed or disappeared: ${installTarget}`);
  }
}

function publishedSource(): ExtensionSource {
  const source = envValue('PERL_LSP_PUBLISHED_EXTENSION_SOURCE') || 'marketplace';
  if (source === 'marketplace' || source === 'open-vsx' || source === 'vsix') {
    return source;
  }

  throw new Error(`Unsupported PERL_LSP_PUBLISHED_EXTENSION_SOURCE=${source}`);
}

function validateExtensionId(extensionId: string): void {
  if (!/^[A-Za-z0-9][A-Za-z0-9-]*\.[A-Za-z0-9][A-Za-z0-9-]*$/.test(extensionId)) {
    throw new Error(`Extension id must be publisher.name, got ${extensionId}`);
  }
}

function validatePublishedVersion(version: string): void {
  if (!/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(version)) {
    throw new Error(`Published extension version must be a SemVer package version, got ${version}`);
  }
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => {
    setTimeout(resolve, ms);
  });
}

function downloadFile(url: string, destination: string, redirects = 0): Promise<void> {
  if (redirects > 5) {
    return Promise.reject(new Error(`Too many redirects while downloading ${url}`));
  }

  return new Promise((resolve, reject) => {
    const request = https.get(url, (response) => {
      const statusCode = response.statusCode ?? 0;
      const location = response.headers.location;
      if (statusCode >= 300 && statusCode < 400 && location) {
        response.resume();
        const redirectedUrl = new URL(location, url).toString();
        downloadFile(redirectedUrl, destination, redirects + 1).then(resolve, reject);
        return;
      }

      if (statusCode !== 200) {
        response.resume();
        reject(new Error(`GET ${url} failed with HTTP ${statusCode}`));
        return;
      }

      const output = fs.createWriteStream(destination);
      response.pipe(output);
      output.on('finish', () => {
        output.close();
        resolve();
      });
      output.on('error', reject);
    });

    request.on('error', reject);
    request.setTimeout(60_000, () => {
      request.destroy(new Error(`Timed out downloading ${url}`));
    });
  });
}

async function downloadFileWithRetry(url: string, destination: string): Promise<void> {
  let lastFailure = '';

  for (let attempt = 1; attempt <= 12; attempt += 1) {
    try {
      await downloadFile(url, destination);
      return;
    } catch (error: unknown) {
      lastFailure = error instanceof Error ? error.message : String(error);
      if (fs.existsSync(destination)) {
        fs.rmSync(destination, { force: true });
      }
      if (attempt < 12) {
        await sleep(20_000);
      }
    }
  }

  throw new Error(`Failed to download published extension from ${url}\n${lastFailure}`);
}

export interface PublishedInstallAttemptResult {
  status: number | null;
  error?: NodeJS.ErrnoException | undefined;
  stdout?: string | null | undefined;
  stderr?: string | null | undefined;
}

export function isDeterministicPublishedInstallFailure(
  result: PublishedInstallAttemptResult,
): boolean {
  if (result.status === 0) {
    return false;
  }
  const output = `${result.stdout ?? ''}\n${result.stderr ?? ''}`;
  return (
    result.status === 127 ||
    result.error?.code === 'ENOENT' ||
    /error while loading shared libraries:|cannot open shared object file/i.test(output) ||
    /To use Visual Studio Code with the Windows Subsystem for Linux/i.test(output)
  );
}

export async function retryPublishedInstall(
  install: () => PublishedInstallAttemptResult,
  wait: (milliseconds: number) => Promise<void> = sleep,
): Promise<void> {
  let lastFailure = '';
  for (let attempt = 1; attempt <= 12; attempt += 1) {
    const result = install();
    if (result.status === 0) {
      return;
    }
    lastFailure = [
      `attempt ${attempt}`,
      `exit ${result.status ?? 'unknown'}`,
      result.error instanceof Error ? result.error.message : '',
      result.stdout,
      result.stderr,
    ]
      .filter(Boolean)
      .join('\n');
    if (isDeterministicPublishedInstallFailure(result)) {
      throw new Error(`Published extension install failed deterministically\n${lastFailure}`);
    }
    if (attempt < 12) {
      await wait(20_000);
    }
  }
  throw new Error(`Failed to install published extension after 12 attempts\n${lastFailure}`);
}

async function resolveInstallTarget(source: ExtensionSource, tempDir: string): Promise<string> {
  const version = envValue('PERL_LSP_PUBLISHED_EXTENSION_VERSION');
  const extensionId = envValue('PERL_LSP_PUBLISHED_EXTENSION_ID') || EXTENSION_ID;
  validateExtensionId(extensionId);

  if (version) {
    validatePublishedVersion(version);
  }

  if (source === 'marketplace') {
    return version ? `${extensionId}@${version}` : extensionId;
  }

  if (source === 'vsix') {
    const vsixPath = envValue('PERL_LSP_PUBLISHED_VSIX_PATH');
    if (!vsixPath) {
      throw new Error('PERL_LSP_PUBLISHED_VSIX_PATH is required when source is vsix');
    }
    return path.resolve(vsixPath);
  }

  if (!version) {
    throw new Error('PERL_LSP_PUBLISHED_EXTENSION_VERSION is required when source is open-vsx');
  }

  const [namespace, extensionName] = extensionId.split('.');

  const fileName = `${namespace}.${extensionName}-${version}.vsix`;
  const url = `https://open-vsx.org/api/${namespace}/${extensionName}/${version}/file/${fileName}`;
  const destination = path.join(tempDir, fileName);
  await downloadFileWithRetry(url, destination);
  return destination;
}

async function installExtension(
  vscodeExecutablePath: string,
  installTarget: string,
  userDataDir: string,
  extensionsDir: string,
  vsixSha256: string | undefined,
): Promise<void> {
  const resolvedCliArgs = resolveCliArgsFromVSCodeExecutablePath(vscodeExecutablePath);
  const cliPath = resolvedCliArgs[0];
  if (cliPath === undefined) {
    throw new Error(`Unable to resolve the VS Code CLI for ${vscodeExecutablePath}`);
  }
  const cliArgs = resolvedCliArgs.slice(1);
  const args = [
    ...cliArgs,
    `--user-data-dir=${userDataDir}`,
    `--extensions-dir=${extensionsDir}`,
    '--install-extension',
    installTarget,
    '--force',
  ];
  const command = process.platform === 'win32' ? process.env.ComSpec || 'cmd.exe' : cliPath;
  const commandArgs = process.platform === 'win32' ? ['/d', '/s', '/c', cliPath, ...args] : args;
  try {
    await retryPublishedInstall(() => {
      assertVsixSnapshot(installTarget, vsixSha256);
      const result = spawnSync(command, commandArgs, {
        encoding: 'utf8',
        windowsHide: true,
      });
      return {
        status: result.status,
        error: result.error,
        stdout: result.stdout,
        stderr: result.stderr,
      };
    });
  } catch (error: unknown) {
    const message = error instanceof Error ? error.message : String(error);
    throw new Error(`Failed to install published extension ${installTarget}\n${message}`);
  }
}

export function configureCurrentSourceSmoke(
  userDataDir: string,
  extensionsDir: string,
  workspaceTrustMode: 'disabled' | 'untrusted',
): void {
  const serverPath = envValue('PERL_LSP_FIRST_HOUR_SERVER_PATH');
  if (!serverPath) {
    return;
  }

  if (!fs.existsSync(serverPath)) {
    throw new Error(`Current-source server binary does not exist: ${serverPath}`);
  }

  const settingsDir = path.join(userDataDir, 'User');
  fs.mkdirSync(settingsDir, { recursive: true });
  const settings: Record<string, unknown> = {
    'perl-lsp.autoDownload': false,
    // The supplied server is staged into the VSIX. Select that installed copy
    // so the first-hour receipt observes the binary the extension actually runs.
    'perl-lsp.serverPath': '',
    'perl-lsp.includePaths': [],
    'perl-lsp.critic.enabled': false,
  };
  if (workspaceTrustMode === 'untrusted') {
    settings['security.workspace.trust.enabled'] = true;
    settings['security.workspace.trust.startupPrompt'] = 'never';
  }
  fs.writeFileSync(path.join(settingsDir, 'settings.json'), JSON.stringify(settings, null, 2));
  process.env.PERL_LSP_PUBLISHED_EXTENSIONS_DIR = extensionsDir;
}

/**
 * Fixed installed-profile settings for the packaged activation-failure journey
 * (#7856): the same isolated profile is shared by the failure leg and the
 * retry leg, so both must resolve the server from the packaged bundle with
 * downloads disabled — the retry receipt proves the activated server IS the
 * bundled candidate, never an ambient or downloaded binary.
 */
function configureActivationFailureSmoke(userDataDir: string): void {
  if (process.env.PERL_LSP_ACTIVATION_FAILURE_SMOKE !== '1') {
    return;
  }
  const settingsDir = path.join(userDataDir, 'User');
  fs.mkdirSync(settingsDir, { recursive: true });
  const settings: Record<string, unknown> = {
    'perl-lsp.autoDownload': false,
    'perl-lsp.serverPath': '',
    'perl-lsp.includePaths': [],
    'perl-lsp.critic.enabled': false,
    'update.showReleaseNotes': false,
  };
  fs.writeFileSync(path.join(settingsDir, 'settings.json'), JSON.stringify(settings, null, 2));
}

/**
 * Fixed installed-profile settings for the packaged crash-recovery journey
 * (#7848): both legs share one isolated profile and must resolve the server
 * from the packaged bundle with downloads disabled, so every generation the
 * journey kills and every replacement it observes IS the bundled candidate —
 * never an ambient or downloaded binary.
 */
function configureCrashRecoverySmoke(userDataDir: string): void {
  if (process.env.PERL_LSP_CRASH_RECOVERY_SMOKE !== '1') {
    return;
  }
  const settingsDir = path.join(userDataDir, 'User');
  fs.mkdirSync(settingsDir, { recursive: true });
  const settings: Record<string, unknown> = {
    'perl-lsp.autoDownload': false,
    'perl-lsp.serverPath': '',
    'perl-lsp.includePaths': [],
    'perl-lsp.critic.enabled': false,
    'update.showReleaseNotes': false,
  };
  fs.writeFileSync(path.join(settingsDir, 'settings.json'), JSON.stringify(settings, null, 2));
}

// The first host is expected to die only because Reload Window terminated
// it. A rejected reload command also leaves the stage and dispatched
// markers behind, so those two alone cannot classify the interruption: the
// journey records that failure in its own marker, and its presence here
// means the first host failed, not that it was interrupted.
export function isExpectedReloadInterruption(receiptsRoot: string): boolean {
  return (
    fs.existsSync(path.join(receiptsRoot, 'update-closure-stage.json')) &&
    fs.existsSync(path.join(receiptsRoot, 'update-closure-reload-dispatched')) &&
    !fs.existsSync(path.join(receiptsRoot, 'update-closure-reload-failed'))
  );
}

async function main(): Promise<void> {
  const source = publishedSource();
  const version = envValue('PERL_LSP_PUBLISHED_EXTENSION_VERSION');
  const candidateBound = hasCompleteCandidateIdentity(process.env);
  const formattingLeg = envValue('PERL_LSP_PACKAGED_FORMATTING_LEG');
  if (formattingLeg && formattingLeg !== 'default' && formattingLeg !== 'disabled') {
    throw new Error('PERL_LSP_PACKAGED_FORMATTING_LEG must be default or disabled.');
  }
  if (formattingLeg) {
    if (!candidateBound || process.env.PERL_LSP_PACKAGED_BUNDLE_SMOKE !== '1') {
      throw new Error('A formatting leg requires candidate-bound packaged-bundle smoke.');
    }
    const incompatible = [
      'PERL_LSP_CURRENT_SOURCE_SMOKE',
      'PERL_LSP_ACTIVATION_FAILURE_SMOKE',
      'PERL_LSP_CRASH_RECOVERY_SMOKE',
      'PERL_LSP_UPDATE_CLOSURE_SMOKE',
      'PERL_LSP_TEST_EXPLORER_SMOKE',
      'PERL_LSP_HEALTH_CHECK_FAILURE_SMOKE',
    ].filter((name) => process.env[name] === '1');
    if (incompatible.length > 0) {
      throw new Error(
        `A formatting leg has incompatible smoke selectors: ${incompatible.join(', ')}.`,
      );
    }
    if (
      [
        'PERL_LSP_SMOKE_WORKSPACE',
        'PERL_LSP_SMOKE_USER_DATA_DIR',
        'PERL_LSP_SMOKE_EXTENSIONS_DIR',
      ].some((name) => envValue(name))
    ) {
      throw new Error(
        'A formatting leg requires fresh runner-owned workspace and profile directories.',
      );
    }
  }
  assertCandidateBoundPlatform(
    process.platform === 'linux' ? 'linux' : process.platform,
    candidateBound,
    candidateBound,
  );
  assertCandidateBoundInstallSource({
    source,
    version,
    vsixPath: envValue('PERL_LSP_PUBLISHED_VSIX_PATH'),
    candidateBound,
  });
  const vscodeVersion = resolveVSCodeTestVersion(process.env.PERL_LSP_VSCODE_VERSION);
  const toolchainNodeVersion = process.version;
  const toolchainNpmVersionValue = toolchainNpmVersion();
  const configuredWorkspace = envValue('PERL_LSP_SMOKE_WORKSPACE');
  const workspaceTrustMode = workspaceSmokeTrustMode();
  const generatedWorkspacePath = configuredWorkspace
    ? undefined
    : fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-published-smoke-workspace-'));
  const workspacePath = configuredWorkspace
    ? path.resolve(configuredWorkspace)
    : generatedWorkspacePath!;
  if (!fs.existsSync(workspacePath)) {
    throw new Error(`Configured smoke workspace does not exist: ${workspacePath}`);
  }
  // The activation-failure journey (#7856) shares one isolated profile across
  // its failure and retry legs (the explicit reload path reuses the installed
  // profile): when the orchestrator provides explicit profile directories they
  // are used as-is and their lifecycle stays owned by the orchestrator.
  const sharedUserDataDir = envValue('PERL_LSP_SMOKE_USER_DATA_DIR');
  const sharedExtensionsDir = envValue('PERL_LSP_SMOKE_EXTENSIONS_DIR');
  if (Boolean(sharedUserDataDir) !== Boolean(sharedExtensionsDir)) {
    throw new Error(
      'PERL_LSP_SMOKE_USER_DATA_DIR and PERL_LSP_SMOKE_EXTENSIONS_DIR must be provided together for a shared smoke profile.',
    );
  }
  const userDataDir = sharedUserDataDir
    ? path.resolve(sharedUserDataDir)
    : fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-published-smoke-user-'));
  const extensionsDir = sharedExtensionsDir
    ? path.resolve(sharedExtensionsDir)
    : fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-published-smoke-extensions-'));
  fs.mkdirSync(userDataDir, { recursive: true });
  fs.mkdirSync(extensionsDir, { recursive: true });
  const downloadDir = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-published-smoke-download-'));
  const harnessExtensionPath = path.resolve(process.cwd(), 'src/test/published/harness');
  const extensionTestsPath = path.resolve(__dirname, './suite');
  const repoRoot = path.resolve(__dirname, '../../../..');
  const receiptsBase =
    process.env.PERL_LSP_SMOKE_RECEIPTS_DIR ||
    path.join(repoRoot, 'target', 'receipts', 'vscode-smoke');
  const receiptsRoot = formattingLeg
    ? path.join(receiptsBase, `formatting-${formattingLeg}`)
    : receiptsBase;
  fs.mkdirSync(receiptsBase, { recursive: true });
  if (process.env.PERL_LSP_UPDATE_CLOSURE_SMOKE === '1') {
    fs.rmSync(path.join(receiptsRoot, 'update-closure-stage.json'), { force: true });
    fs.rmSync(path.join(receiptsRoot, 'update-closure-result.json'), { force: true });
    fs.rmSync(path.join(receiptsRoot, 'update-closure-reload-dispatched'), { force: true });
    fs.rmSync(path.join(receiptsRoot, 'update-closure-reload-failed'), { force: true });
  }

  if (!configuredWorkspace) {
    fs.writeFileSync(
      path.join(workspacePath, 'smoke.pl'),
      'use strict;\nuse warnings;\nprint "ok\\n";\n',
    );
  }

  try {
    if (formattingLeg) {
      // The caller runs the existing transport once per leg against the same
      // artifact envelope. Refuse a stale leg directory instead of overwriting it.
      fs.mkdirSync(receiptsRoot);
      if (formattingLeg === 'disabled') {
        fs.writeFileSync(
          path.join(workspacePath, '.perl-lsp.toml'),
          '[formatting]\nenabled = false\n',
          { flag: 'wx' },
        );
      }
    }
    const hostCachePath = envValue('PERL_LSP_VSCODE_CACHE_PATH');
    const { executablePath: vscodeExecutablePath } = await downloadVsCodeHostOrWriteFailureReceipt(
      receiptsRoot,
      vscodeVersion,
      hostCachePath
        ? (options) => downloadAndUnzipVSCode({ ...options, cachePath: hostCachePath })
        : downloadAndUnzipVSCode,
    );
    const { installTarget, vsixSha256 } = snapshotInstallTarget(
      source,
      await resolveInstallTarget(source, downloadDir),
      downloadDir,
    );
    configureCurrentSourceSmoke(userDataDir, extensionsDir, workspaceTrustMode);
    configureActivationFailureSmoke(userDataDir);
    configureCrashRecoverySmoke(userDataDir);
    await installExtension(
      vscodeExecutablePath,
      installTarget,
      userDataDir,
      extensionsDir,
      vsixSha256,
    );
    assertVsixSnapshot(installTarget, vsixSha256);
    const extensionTestsEnv: NodeJS.ProcessEnv = {
      ...process.env,
      PERL_LSP_PUBLISHED_EXTENSION_ID: envValue('PERL_LSP_PUBLISHED_EXTENSION_ID') || EXTENSION_ID,
      PERL_LSP_PUBLISHED_EXTENSION_SOURCE: source,
      PERL_LSP_SMOKE_RECEIPTS_DIR: receiptsRoot,
      PERL_LSP_SMOKE_SOURCE_LABEL: process.env.PERL_LSP_SMOKE_SOURCE_LABEL || source,
      PERL_LSP_TOOLCHAIN_NODE_VERSION: toolchainNodeVersion,
      PERL_LSP_TOOLCHAIN_NPM_VERSION: toolchainNpmVersionValue,
      PERL_LSP_VSCODE_VERSION: vscodeVersion,
      PERL_LSP_UPDATE_CLOSURE_STAGE_FILE: path.join(receiptsRoot, 'update-closure-stage.json'),
    };
    if (formattingLeg) {
      // Existing path inputs describe this newly allocated launch to its receipt.
      extensionTestsEnv.PERL_LSP_SMOKE_WORKSPACE = workspacePath;
      extensionTestsEnv.PERL_LSP_SMOKE_USER_DATA_DIR = userDataDir;
      extensionTestsEnv.PERL_LSP_SMOKE_EXTENSIONS_DIR = extensionsDir;
    }
    if (
      process.env.PERL_LSP_TEST_EXPLORER_SMOKE !== '1' &&
      process.env.PERL_LSP_UPDATE_CLOSURE_SMOKE !== '1'
    ) {
      extensionTestsEnv.PERL_LSP_EXTENSION_TEST_SKIP_STARTUP = '1';
    } else {
      delete extensionTestsEnv.PERL_LSP_EXTENSION_TEST_SKIP_STARTUP;
    }
    configureInstalledAcceptanceReceipt(extensionTestsEnv, receiptsRoot);
    if (vsixSha256 === undefined) {
      delete extensionTestsEnv.PERL_LSP_VSIX_SHA256;
    } else {
      extensionTestsEnv.PERL_LSP_PUBLISHED_VSIX_PATH = installTarget;
      extensionTestsEnv.PERL_LSP_VSIX_SHA256 = vsixSha256;
    }

    const testOptions = {
      vscodeExecutablePath,
      extensionDevelopmentPath: harnessExtensionPath,
      extensionTestsPath,
      extensionTestsEnv,
      launchArgs: [
        ...workspaceSmokeLaunchArgs(workspacePath),
        `--user-data-dir=${userDataDir}`,
        `--extensions-dir=${extensionsDir}`,
      ],
    };
    const runHost = () =>
      workspaceTrustMode === 'untrusted'
        ? runWithoutForcedWorkspaceTrust(testOptions)
        : runTests(testOptions);
    if (process.env.PERL_LSP_UPDATE_CLOSURE_SMOKE === '1') {
      // Reload Window terminates the first extension test host. Re-enter with
      // the same installed VSIX and profile, then require the second-host
      // process receipt; the first host's exit alone is never success.
      let firstHostInterrupted = false;
      try {
        await runHost();
      } catch (error: unknown) {
        if (!isExpectedReloadInterruption(receiptsRoot)) {
          throw error;
        }
        firstHostInterrupted = true;
      }
      if (!firstHostInterrupted) {
        throw new Error('Reload Window did not interrupt the first installed Extension Host.');
      }
      if (!fs.existsSync(path.join(receiptsRoot, 'update-closure-result.json'))) {
        await runHost();
      }
      if (!fs.existsSync(path.join(receiptsRoot, 'update-closure-result.json'))) {
        throw new Error('Installed update reload did not produce a post-reload server receipt.');
      }
    } else {
      await runHost();
    }
  } finally {
    // Shared profile directories belong to the orchestrator that created
    // them; this invocation only reuses them across its legs.
    const ownedDirectories = sharedUserDataDir
      ? [generatedWorkspacePath, downloadDir]
      : [generatedWorkspacePath, userDataDir, extensionsDir, downloadDir];
    for (const directory of ownedDirectories) {
      if (!directory) {
        continue;
      }
      try {
        fs.rmSync(directory, { recursive: true, force: true });
      } catch (error: unknown) {
        const message = error instanceof Error ? error.message : String(error);
        process.stderr.write(`[published-smoke] cleanup failed for ${directory}: ${message}\n`);
      }
    }
  }
}

if (require.main === module) {
  main().catch((error: unknown) => {
    const message = error instanceof Error ? error.message : String(error);
    process.stderr.write(`${message}\n`);
    process.exit(error instanceof CandidateBoundPlatformUnavailableError ? 2 : 1);
  });
}
