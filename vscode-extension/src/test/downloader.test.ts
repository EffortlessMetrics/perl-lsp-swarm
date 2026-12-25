/**
 * Unit tests for BinaryDownloader security and platform detection logic.
 *
 * These tests exercise pure functions and validation logic without network
 * access. We rely on the vscode mock in __mocks__/vscode.ts.
 */

import { execFileSync } from 'child_process';
import * as crypto from 'crypto';
import * as fs from 'fs';
import * as http from 'http';
import * as net from 'net';
import * as os from 'os';
import * as path from 'path';
import { EventEmitter } from 'events';
import type * as vscode from 'vscode';
import { afterEach, beforeEach, describe, expect, jest, test } from '@jest/globals';
import {
  BinaryDownloader,
  buildBinaryAssetCandidateNames,
  compareVersions,
  copyManagedFileWithRetry,
  classifyWindowsArm64Support,
  getUnsupportedWindowsArm64Message,
  findReleaseAssetName,
  lookupSha256SumsDigest,
  selectWindowsArm64Target,
  WINDOWS_ARM64_TARGET,
  WINDOWS_X64_TARGET,
  isTransientManagedInstallError,
  isDownloadCancellationMessage,
  isManagedHealthCheckFailureMessage,
  isNetworkErrorMessage,
  parseLocalVersion,
  hostManagedCompatibilityKeys,
  readGitHubToken,
  resolveGitHubAuthDisposition,
  __resetManagedInstallSingleflightForTesting,
  __resetVersionTagIgnoredWarningForTesting,
} from '../downloader';
import {
  legacyManagedBaseDir,
  managedNamespaceDir,
  managedUpdateCheckStateKey,
  managedUpdatePromptSuppressionStateKey,
  UPDATE_PROMPT_SUPPRESSION_STATE_KEY,
} from '../managedStorageIdentity';
import { buildManagedCandidateManifest } from '../managedCacheProtocol';
import type { ManagedCandidateManifest, ManagedCandidateSubject } from '../managedCacheProtocol';
import {
  MANAGED_CANDIDATE_MANIFEST_FILE,
  MANAGED_CURRENT_SELECTION_FILE,
  acquireSessionManagedHostReference,
  commitManagedCandidateSelection,
  readManagedCurrentSelection,
} from '../managedCandidateRuntime';
import { env as vscodeEnv } from './__mocks__/vscode';

/**
 * The compatibility key this test host resolves to. Managed state is namespaced
 * by it rather than by `process.platform`/`process.arch` (#9847), so tests must
 * ask for it rather than reconstruct a path shape.
 */
const HOST_COMPATIBILITY_KEY = hostManagedCompatibilityKeys()[0]!;

function hostNamespaceDir(storageRoot: string): string {
  return managedNamespaceDir(storageRoot, HOST_COMPATIBILITY_KEY)!;
}

// ---------------------------------------------------------------------------
// Helpers: build a minimal mock ExtensionContext
// ---------------------------------------------------------------------------
interface DownloaderPrivateSurface {
  isTermuxEnvironment(): boolean;
  isAndroidEnvironment(): boolean;
  detectMusl(): boolean;
  getPlatformTarget(): string;
  getLocalBinaryPath(): string;
  buildVersionedInstallDirName(versionTag: string): string;
  commitVersionedInstall(
    installDirName: string,
    compatibilityKey?: string,
    manifest?: ManagedCandidateManifest | null,
  ): boolean;
  collectStaleManagedCandidates(baseDir: string): void;
  runEnsureBinary(forceDownload: boolean): Promise<string | null>;
  calculateSHA256(filePath: string): Promise<string>;
  getLatestRelease(timeoutMs?: number): Promise<unknown>;
  getLocalVersion(binaryPath: string): Promise<string | null>;
  downloadWithProgress(
    progressTitle?: string,
    forceDownload?: boolean,
    pin?: { tag: string; target: string } | null,
  ): Promise<string>;
  httpGet(...args: never[]): EventEmitter;
}

interface TestDownloader extends DownloaderPrivateSurface {
  getLocalBinaryPath(): string;
  getLastErrorMessage(): string | undefined;
  ensureBinary(forceDownload?: boolean, progressTitle?: string): Promise<string | null>;
  checkForUpdateSilent(force?: boolean): Promise<void>;
  downloadFile(url: string, dest: string, timeoutMs?: number): Promise<void>;
}

interface FullTestContext extends vscode.ExtensionContext {
  globalState: vscode.Memento & {
    _store: Map<string, unknown>;
    setKeysForSync(keys: readonly string[]): void;
  };
}

function makeContext(storagePath?: string): vscode.ExtensionContext {
  const dir = storagePath ?? fs.mkdtempSync(path.join(os.tmpdir(), 'dl-test-'));
  return {
    globalStorageUri: { fsPath: dir } as vscode.Uri,
    extensionPath: dir,
    subscriptions: [],
  } as unknown as vscode.ExtensionContext;
}

/** Put one environment variable back, including the "was unset" case. */
function restoreEnv(name: 'GITHUB_TOKEN' | 'GH_TOKEN', value: string | undefined): void {
  if (value === undefined) {
    delete process.env[name];
  } else {
    process.env[name] = value;
  }
}

/**
 * Neutralize ambient GitHub credentials for the enclosing describe block.
 *
 * `GITHUB_TOKEN` and `GH_TOKEN` are routinely set on developer machines and CI
 * runners, and `readGitHubToken` consults both. Without this, whether a test
 * that never mentions credentials takes the authenticated path depends on the
 * host environment. Tests that need a token assign one directly; these hooks
 * put the ambient values back afterwards.
 */
function isolateGitHubTokenEnv(): void {
  let priorGitHubToken: string | undefined;
  let priorGhToken: string | undefined;

  beforeEach(() => {
    priorGitHubToken = process.env.GITHUB_TOKEN;
    priorGhToken = process.env.GH_TOKEN;
    delete process.env.GITHUB_TOKEN;
    delete process.env.GH_TOKEN;
  });

  afterEach(() => {
    restoreEnv('GITHUB_TOKEN', priorGitHubToken);
    restoreEnv('GH_TOKEN', priorGhToken);
  });
}

function makeOutputChannel(): vscode.OutputChannel {
  return {
    appendLine: jest.fn(),
    show: jest.fn(),
    dispose: jest.fn(),
  } as unknown as vscode.OutputChannel;
}

// ---------------------------------------------------------------------------
// Platform target detection
// ---------------------------------------------------------------------------
describe('BinaryDownloader.getPlatformTarget', () => {
  let downloader: TestDownloader;
  let androidRootBackup: string | undefined;
  let androidDataBackup: string | undefined;
  let termuxVersionBackup: string | undefined;

  beforeEach(() => {
    downloader = new BinaryDownloader(
      makeContext(),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    androidRootBackup = process.env.ANDROID_ROOT;
    androidDataBackup = process.env.ANDROID_DATA;
    termuxVersionBackup = process.env.TERMUX_VERSION;
    // Isolate the target-triple unit from ambient platform detection so these
    // tests are deterministic regardless of host or sibling-test state. The
    // Termux test overrides isTermuxEnvironment explicitly below; libc tests
    // exercise the non-Android Linux path and must not be shadowed by leaked
    // detector state.
    jest.spyOn(downloader as TestDownloader, 'isTermuxEnvironment').mockReturnValue(false);
    jest.spyOn(downloader as TestDownloader, 'isAndroidEnvironment').mockReturnValue(false);
  });

  afterEach(() => {
    // Assigning `undefined` to a process.env key stores the *string*
    // "undefined", which is truthy — that leaked a permanent Termux/Android
    // host into every later test in this file. Unset instead.
    restoreEnv('ANDROID_ROOT', androidRootBackup);
    restoreEnv('ANDROID_DATA', androidDataBackup);
    restoreEnv('TERMUX_VERSION', termuxVersionBackup);
    jest.restoreAllMocks();
  });

  function restoreEnv(name: string, value: string | undefined): void {
    if (value === undefined) {
      delete process.env[name];
    } else {
      process.env[name] = value;
    }
  }

  function getPlatformTarget(dl: TestDownloader): string {
    return dl.getPlatformTarget();
  }

  function mockConfig(overrides: Record<string, unknown>): void {
    const vscode = require('vscode');
    vscode.workspace.getConfiguration.mockImplementationOnce(() => ({
      get: jest.fn((key: string, defaultValue?: unknown) => {
        if (key in overrides) {
          return overrides[key];
        }
        return defaultValue;
      }),
      update: jest.fn(),
    }));
  }

  test('returns a non-empty target triple', () => {
    const target = getPlatformTarget(downloader);
    expect(target).toBeTruthy();
    expect(typeof target).toBe('string');
    expect(target.length).toBeGreaterThan(0);
  });

  test('target contains architecture component', () => {
    const target = getPlatformTarget(downloader);
    expect(target).toMatch(/^(x86_64|aarch64|arm64)/);
  });

  test('target contains platform component', () => {
    const target = getPlatformTarget(downloader);
    expect(target).toMatch(/(apple-darwin|unknown-linux|pc-windows)/);
  });

  test('uses linux-android target in Termux environments', () => {
    if (process.platform !== 'linux') {
      return;
    }

    jest.spyOn(downloader as TestDownloader, 'isTermuxEnvironment').mockReturnValue(true);
    const target = getPlatformTarget(downloader);
    expect(target).toMatch(/-linux-android$/);
  });

  test('linuxLibc=glibc selects GNU Linux release target', () => {
    if (process.platform !== 'linux') {
      return;
    }

    mockConfig({ linuxLibc: 'glibc' });
    jest.spyOn(downloader as TestDownloader, 'detectMusl').mockReturnValue(true);

    expect(getPlatformTarget(downloader)).toMatch(/-unknown-linux-gnu$/);
  });

  test('linuxLibc=musl selects musl Linux release target', () => {
    if (process.platform !== 'linux') {
      return;
    }

    mockConfig({ linuxLibc: 'musl' });
    jest.spyOn(downloader as TestDownloader, 'detectMusl').mockReturnValue(false);

    expect(getPlatformTarget(downloader)).toMatch(/-unknown-linux-musl$/);
  });

  test('linuxLibc=auto follows musl detection', () => {
    if (process.platform !== 'linux') {
      return;
    }

    mockConfig({ linuxLibc: 'auto' });
    jest.spyOn(downloader as TestDownloader, 'detectMusl').mockReturnValue(true);

    expect(getPlatformTarget(downloader)).toMatch(/-unknown-linux-musl$/);
  });

  // The sibling platform tests above bail out when the host does not match, so
  // the Windows branch would never execute on Linux CI. Override the process
  // descriptors instead, so these assertions run on every host.
  function withProcess<T>(platform: string, arch: string, fn: () => T): T {
    const platformDescriptor = Object.getOwnPropertyDescriptor(process, 'platform');
    const archDescriptor = Object.getOwnPropertyDescriptor(process, 'arch');
    Object.defineProperty(process, 'platform', { value: platform, configurable: true });
    Object.defineProperty(process, 'arch', { value: arch, configurable: true });
    try {
      return fn();
    } finally {
      if (platformDescriptor) {
        Object.defineProperty(process, 'platform', platformDescriptor);
      }
      if (archDescriptor) {
        Object.defineProperty(process, 'arch', archDescriptor);
      }
    }
  }

  test('Windows on ARM64 prefers the native ARM64 target', () => {
    expect(withProcess('win32', 'arm64', () => getPlatformTarget(downloader))).toBe(
      WINDOWS_ARM64_TARGET,
    );
  });

  // getPlatformTarget has no asset list, so it can no longer reject anything:
  // whether emulation is even needed depends on the specific release. It must
  // return the preferred target for every Windows build, including the ones
  // that cannot emulate x64. The rejection is asserted against
  // selectWindowsArm64Target below, which is where it now lives.
  test('Windows 10 ARM64 no longer rejects before the release is known', () => {
    expect(classifyWindowsArm64Support('win32', 'arm64', '10.0.19045')).toBe(
      'windows-10-or-earlier',
    );
    expect(classifyWindowsArm64Support('win32', 'arm64', '10.0.21999')).toBe(
      'windows-10-or-earlier',
    );
    expect(classifyWindowsArm64Support('win32', 'arm64', '10.0.22000')).toBe('windows-11-or-newer');
    expect(classifyWindowsArm64Support('win32', 'arm64', 'unknown')).toBe('unknown');
    expect(getUnsupportedWindowsArm64Message('win32', 'arm64', '10.0.19045')).toMatch(
      /Windows ARM64 x64 emulation requires Windows 11.*Windows 10 ARM64 cannot run/,
    );

    expect(withProcess('win32', 'arm64', () => getPlatformTarget(downloader))).toBe(
      WINDOWS_ARM64_TARGET,
    );
    expect(withProcess('win32', 'arm64', () => getPlatformTarget(downloader))).toBe(
      WINDOWS_ARM64_TARGET,
    );
  });

  test('future Windows version formats remain supported on ARM64', () => {
    expect(classifyWindowsArm64Support('win32', 'arm64', '10.1.0')).toBe('windows-11-or-newer');
    expect(classifyWindowsArm64Support('win32', 'arm64', '11.0.0')).toBe('windows-11-or-newer');
  });

  test('Windows on x64 is unaffected', () => {
    expect(withProcess('win32', 'x64', () => getPlatformTarget(downloader))).toBe(
      'x86_64-pc-windows-msvc',
    );
  });

  // Assert the exact published target rather than the absence of the one
  // historical bad substring. `not.toContain('aarch64')` would let any other
  // unbuilt triple through — i686-pc-windows-msvc from a new fallback branch,
  // or arm64-pc-windows-msvc spelled with Node's arch name.
  //
  // The release matrix is the authority for which targets exist, and it is read
  // directly by assert_only_built_windows_targets in
  // scripts/tests/test-install-target-selection.sh. This unit test cannot read
  // that matrix without coupling the extension suite to a repository path, so it
  // pins the single value the matrix currently yields; the shell gate is what
  // fails if the matrix and this constant ever diverge.
  test('every Windows arch resolves to a target the release matrix builds', () => {
    const built = new Set([WINDOWS_X64_TARGET, WINDOWS_ARM64_TARGET]);
    for (const arch of ['arm64', 'x64', 'ia32', 'ppc64']) {
      const target = withProcess('win32', arch, () => getPlatformTarget(downloader));
      expect(built.has(target)).toBe(true);
    }
    // arm64 must map to the native target specifically, not merely to some
    // built target -- a containment-only assertion would pass on the old
    // always-x64 mapping this change replaces.
    expect(withProcess('win32', 'arm64', () => getPlatformTarget(downloader))).toBe(
      WINDOWS_ARM64_TARGET,
    );
    expect(withProcess('win32', 'x64', () => getPlatformTarget(downloader))).toBe(
      WINDOWS_X64_TARGET,
    );
  });

  // --- selectWindowsArm64Target: the per-release decision -------------------
  //
  // Every case here fails against the previous always-x64 mapping: that code
  // had no notion of a native asset, and rejected Windows 10 ARM64 before any
  // release was consulted.

  const arm64Asset = { name: `perllsp-0.18.0-${WINDOWS_ARM64_TARGET}.zip` };
  const x64Asset = { name: `perllsp-0.18.0-${WINDOWS_X64_TARGET}.zip` };

  test('prefers the native ARM64 asset when the release carries it', () => {
    const selection = selectWindowsArm64Target(
      [arm64Asset, x64Asset],
      '0.18.0',
      '.zip',
      '10.0.22631',
    );
    expect(selection.target).toBe(WINDOWS_ARM64_TARGET);
    expect(selection.emulated).toBe(false);
    expect(selection.error).toBeUndefined();
  });

  // The regression that motivated this change. Windows 10 ARM64 runs a native
  // ARM64 binary perfectly well; the build floor is a property of x64
  // emulation. The old code refused this install outright.
  test('Windows 10 ARM64 installs the native asset instead of being refused', () => {
    const selection = selectWindowsArm64Target(
      [arm64Asset, x64Asset],
      '0.18.0',
      '.zip',
      '10.0.19045',
    );
    expect(selection.target).toBe(WINDOWS_ARM64_TARGET);
    expect(selection.emulated).toBe(false);
    expect(selection.error).toBeUndefined();
  });

  test('an undetectable Windows build still gets the native asset', () => {
    const selection = selectWindowsArm64Target([arm64Asset], '0.18.0', '.zip', 'unknown');
    expect(selection.target).toBe(WINDOWS_ARM64_TARGET);
    expect(selection.error).toBeUndefined();
  });

  // Degrading gracefully is mandatory: the ARM64 target was added to the
  // release matrix after the most recent release, so no published tag carries
  // that asset. Requiring it would break installing every existing version.
  test('falls back to x64 emulation when the release has no native asset', () => {
    const selection = selectWindowsArm64Target([x64Asset], '0.17.0', '.zip', '10.0.22631');
    expect(selection.target).toBe(WINDOWS_X64_TARGET);
    expect(selection.emulated).toBe(true);
    expect(selection.error).toBeUndefined();
    expect(selection.reason).toMatch(/no native ARM64/i);
  });

  test('errors only when the native asset is absent AND x64 cannot be emulated', () => {
    const selection = selectWindowsArm64Target([x64Asset], '0.17.0', '.zip', '10.0.19045');
    expect(selection.error).toMatch(/no native ARM64 Windows build/);
    expect(selection.error).toMatch(/Windows ARM64 x64 emulation requires Windows 11/);
    expect(selection.emulated).toBe(true);
  });

  test('the selection reason is reportable for every outcome', () => {
    for (const release of ['10.0.22631', '10.0.19045', 'unknown']) {
      for (const assets of [[arm64Asset, x64Asset], [x64Asset]]) {
        const selection = selectWindowsArm64Target(assets, '0.18.0', '.zip', release);
        expect(typeof selection.reason).toBe('string');
        expect(selection.reason.length).toBeGreaterThan(0);
      }
    }
  });
});

describe('BinaryDownloader internal ARM64 mirror compatibility', () => {
  test('synthesizes both ARM64 and x64 candidates for internal mirrors', async () => {
    const downloader = new BinaryDownloader(makeContext(), makeOutputChannel()) as unknown as {
      getInternalRelease: (
        baseUrl: string,
        version: string,
      ) => Promise<{
        internal?: boolean;
        assets: Array<{ name: string }>;
      }>;
    };

    const platformDescriptor = Object.getOwnPropertyDescriptor(process, 'platform');
    const archDescriptor = Object.getOwnPropertyDescriptor(process, 'arch');
    Object.defineProperty(process, 'platform', { value: 'win32', configurable: true });
    Object.defineProperty(process, 'arch', { value: 'arm64', configurable: true });
    try {
      const release = await downloader.getInternalRelease(
        'https://mirror.example/perl-lsp',
        'v0.17.0',
      );
      const names = release.assets.map((asset) => asset.name);
      expect(release.internal).toBe(true);
      expect(names).toContain(`perllsp-0.17.0-${WINDOWS_ARM64_TARGET}.zip`);
      expect(names).toContain(`perllsp-0.17.0-${WINDOWS_X64_TARGET}.zip`);
    } finally {
      if (platformDescriptor) {
        Object.defineProperty(process, 'platform', platformDescriptor);
      }
      if (archDescriptor) {
        Object.defineProperty(process, 'arch', archDescriptor);
      }
    }
  });
});

// ---------------------------------------------------------------------------
// Local binary path construction
// ---------------------------------------------------------------------------
describe('BinaryDownloader.getLocalBinaryPath', () => {
  test('binary path is namespaced by the host compatibility key, not platform/arch', () => {
    const ctx = makeContext('/tmp/test-storage');
    const downloader = new BinaryDownloader(ctx, makeOutputChannel()) as unknown as TestDownloader;
    const binaryPath: string = downloader.getLocalBinaryPath();

    expect(binaryPath.startsWith(hostNamespaceDir('/tmp/test-storage'))).toBe(true);
    // The pre-#9847 key must not be what selects the directory: on Linux it
    // cannot distinguish GNU from musl.
    expect(binaryPath).not.toContain(
      legacyManagedBaseDir('/tmp/test-storage', process.platform, process.arch),
    );
  });

  test('binary name is perllsp (or perllsp.exe on win32)', () => {
    const ctx = makeContext('/tmp/test-storage');
    const downloader = new BinaryDownloader(ctx, makeOutputChannel()) as unknown as TestDownloader;
    const binaryPath: string = downloader.getLocalBinaryPath();
    const basename = path.basename(binaryPath);

    if (process.platform === 'win32') {
      expect(basename).toBe('perllsp.exe');
    } else {
      expect(basename).toBe('perllsp');
    }
  });
});

// ---------------------------------------------------------------------------
// Static DAP path helper
// ---------------------------------------------------------------------------
describe('BinaryDownloader.getLocalDapPath', () => {
  test('returns path containing perl-dap binary name', () => {
    const ctx = makeContext('/tmp/dap-storage');
    const dapPath = BinaryDownloader.getLocalDapPath(ctx);
    const basename = path.basename(dapPath);

    if (process.platform === 'win32') {
      expect(basename).toBe('perl-dap.exe');
    } else {
      expect(basename).toBe('perl-dap');
    }
  });

  test('DAP path is in same directory as LSP binary', () => {
    const ctx = makeContext('/tmp/dap-storage');
    const dapPath = BinaryDownloader.getLocalDapPath(ctx);
    const downloader = new BinaryDownloader(ctx, makeOutputChannel()) as unknown as TestDownloader;
    const lspPath: string = downloader.getLocalBinaryPath();

    expect(path.dirname(dapPath)).toBe(path.dirname(lspPath));
  });
});

// ---------------------------------------------------------------------------
// Managed binary installation
// ---------------------------------------------------------------------------
describe('BinaryDownloader managed file install', () => {
  test('classifies transient file-lock errors as retryable', () => {
    expect(
      isTransientManagedInstallError(Object.assign(new Error('locked'), { code: 'EBUSY' })),
    ).toBe(true);
    expect(
      isTransientManagedInstallError(Object.assign(new Error('denied'), { code: 'EPERM' })),
    ).toBe(true);
    expect(
      isTransientManagedInstallError(Object.assign(new Error('missing'), { code: 'ENOENT' })),
    ).toBe(false);
  });

  test('retries transient file-lock errors while installing managed binaries', async () => {
    const logs: string[] = [];
    let attempts = 0;
    const transientError = Object.assign(new Error('locked'), { code: 'EBUSY' });
    const copyFile = jest.fn(() => {
      attempts += 1;
      if (attempts === 1) {
        throw transientError;
      }
    });

    await copyManagedFileWithRetry(
      'source',
      'destination',
      'perllsp',
      (message) => logs.push(message),
      [0],
      copyFile,
    );

    expect(attempts).toBe(2);
    expect(copyFile).toHaveBeenCalledTimes(2);
    expect(logs).toEqual([expect.stringContaining('Retrying perllsp install')]);
  });

  test('does not retry non-transient managed install errors', async () => {
    const logs: string[] = [];
    const missingError = Object.assign(new Error('missing'), { code: 'ENOENT' });
    const copyFile = jest.fn(() => {
      throw missingError;
    });

    await expect(
      copyManagedFileWithRetry(
        'source',
        'destination',
        'perllsp',
        (message) => logs.push(message),
        [0],
        copyFile,
      ),
    ).rejects.toThrow('missing');

    expect(copyFile).toHaveBeenCalledTimes(1);
    expect(logs).toEqual([]);
  });

  test('long-tail retry budget allows up to 8 transient failures before succeeding', async () => {
    // Locks the post-0.13.3 retry budget (covers Defender first-time signature
    // scans on freshly extracted release artifacts). The default budget has 8
    // delay slots; 9 attempts total (initial + 8 retries).
    const logs: string[] = [];
    let attempts = 0;
    const transient = Object.assign(new Error('locked'), { code: 'EBUSY' });
    const copyFile = jest.fn(() => {
      attempts += 1;
      if (attempts <= 8) {
        throw transient;
      }
    });

    await copyManagedFileWithRetry(
      'src',
      'dst',
      'perllsp',
      (message) => logs.push(message),
      [0, 0, 0, 0, 0, 0, 0, 0],
      copyFile,
    );

    expect(attempts).toBe(9);
    expect(copyFile).toHaveBeenCalledTimes(9);
    expect(logs.length).toBe(8);
  });

  test('budget exhaustion eventually surfaces the transient error', async () => {
    const logs: string[] = [];
    const transient = Object.assign(new Error('locked'), { code: 'EBUSY' });
    const copyFile = jest.fn(() => {
      throw transient;
    });

    await expect(
      copyManagedFileWithRetry(
        'src',
        'dst',
        'perllsp',
        (message) => logs.push(message),
        [0, 0, 0],
        copyFile,
      ),
    ).rejects.toMatchObject({ code: 'EBUSY' });

    expect(copyFile).toHaveBeenCalledTimes(4);
  });

  test('all four transient codes are retried (EBUSY/EPERM/EACCES/ETXTBSY)', async () => {
    const codes = ['EBUSY', 'EPERM', 'EACCES', 'ETXTBSY'];
    for (const code of codes) {
      let attempts = 0;
      const transient = Object.assign(new Error(`locked:${code}`), { code });
      const copyFile = jest.fn(() => {
        attempts += 1;
        if (attempts === 1) {
          throw transient;
        }
      });

      await copyManagedFileWithRetry(
        'src',
        'dst',
        'perllsp',
        () => {
          /* drop */
        },
        [0],
        copyFile,
      );

      expect(attempts).toBe(2);
    }
  });
});

// ---------------------------------------------------------------------------
// Versioned managed install layout
// ---------------------------------------------------------------------------
describe('Versioned managed install layout', () => {
  let storageRoot: string;
  let baseDir: string;
  let downloader: TestDownloader;

  const lspBinaryName = process.platform === 'win32' ? 'perllsp.exe' : 'perllsp';
  const dapBinaryName = process.platform === 'win32' ? 'perl-dap.exe' : 'perl-dap';

  beforeEach(() => {
    storageRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'managed-install-test-'));
    const ctx = makeContext(storageRoot);
    downloader = new BinaryDownloader(ctx, makeOutputChannel()) as unknown as TestDownloader;
    baseDir = hostNamespaceDir(storageRoot);
    fs.mkdirSync(baseDir, { recursive: true });
  });

  afterEach(() => {
    if (storageRoot && fs.existsSync(storageRoot)) {
      fs.rmSync(storageRoot, { recursive: true, force: true });
    }
  });

  test('getLocalBinaryPath falls back to the flat layout when no pointer exists', () => {
    const flat = path.join(baseDir, lspBinaryName);
    fs.writeFileSync(flat, 'fake binary');

    expect(downloader.getLocalBinaryPath()).toBe(flat);
  });

  test('getLocalBinaryPath returns versioned path when pointer points at existing dir', () => {
    const versionedName = 'v0.13.3-2026-05-03T00-00-00-000Z';
    const versionedDir = path.join(baseDir, versionedName);
    fs.mkdirSync(versionedDir);
    fs.writeFileSync(path.join(baseDir, 'current'), versionedName + '\n');

    expect(downloader.getLocalBinaryPath()).toBe(path.join(versionedDir, lspBinaryName));
  });

  test('pointer with .. is rejected and falls back to flat layout', () => {
    fs.writeFileSync(path.join(baseDir, 'current'), '..\n');

    expect(downloader.getLocalBinaryPath()).toBe(path.join(baseDir, lspBinaryName));
  });

  test('pointer with path separator is rejected', () => {
    fs.writeFileSync(path.join(baseDir, 'current'), 'evil/sub\n');

    expect(downloader.getLocalBinaryPath()).toBe(path.join(baseDir, lspBinaryName));
  });

  test('pointer to nonexistent dir is rejected', () => {
    fs.writeFileSync(path.join(baseDir, 'current'), 'absent-dir\n');

    expect(downloader.getLocalBinaryPath()).toBe(path.join(baseDir, lspBinaryName));
  });

  test('empty pointer falls back to flat layout', () => {
    fs.writeFileSync(path.join(baseDir, 'current'), '\n');

    expect(downloader.getLocalBinaryPath()).toBe(path.join(baseDir, lspBinaryName));
  });

  test('static getLocalDapPath honors the pointer when present', () => {
    const versionedName = 'v0.13.3-stamp';
    fs.mkdirSync(path.join(baseDir, versionedName));
    fs.writeFileSync(path.join(baseDir, 'current'), versionedName);

    const ctx = makeContext(storageRoot);
    expect(BinaryDownloader.getLocalDapPath(ctx)).toBe(
      path.join(baseDir, versionedName, dapBinaryName),
    );
  });

  test('static getLocalDapPath falls back to flat layout when pointer absent', () => {
    const ctx = makeContext(storageRoot);
    expect(BinaryDownloader.getLocalDapPath(ctx)).toBe(path.join(baseDir, dapBinaryName));
  });

  test('buildVersionedInstallDirName produces a unique name per call (force-reinstall safety)', () => {
    const a = downloader.buildVersionedInstallDirName('v0.13.3');
    // Spin until the OS clock advances at least 1ms so the ISO stamp differs.
    const start = Date.now();
    while (Date.now() === start) {
      /* spin */
    }
    const b = downloader.buildVersionedInstallDirName('v0.13.3');

    expect(a).not.toBe(b);
    expect(a.startsWith('v0.13.3-')).toBe(true);
    expect(b.startsWith('v0.13.3-')).toBe(true);
  });

  test('buildVersionedInstallDirName sanitizes unsafe tag characters', () => {
    const name = downloader.buildVersionedInstallDirName('weird/tag with spaces');
    expect(name).toMatch(/^[A-Za-z0-9._-]+$/);
    expect(name.includes('/')).toBe(false);
    expect(name.includes(' ')).toBe(false);
  });

  test('commitVersionedInstall writes pointer atomically and cleans up tmp', () => {
    const installDirName = 'v0.13.3-stamp';
    fs.mkdirSync(path.join(baseDir, installDirName));

    downloader.commitVersionedInstall(installDirName);

    const pointer = path.join(baseDir, 'current');
    expect(fs.existsSync(pointer)).toBe(true);
    expect(fs.readFileSync(pointer, 'utf8').trim()).toBe(installDirName);
    expect(fs.existsSync(`${pointer}.tmp`)).toBe(false);
  });

  test('commitVersionedInstall overwrites a stale pointer', () => {
    fs.writeFileSync(path.join(baseDir, 'current'), 'stale-name\n');
    fs.mkdirSync(path.join(baseDir, 'v0.13.4-stamp'));

    downloader.commitVersionedInstall('v0.13.4-stamp');

    expect(fs.readFileSync(path.join(baseDir, 'current'), 'utf8').trim()).toBe('v0.13.4-stamp');
  });

  test('collectStaleManagedCandidates keeps current plus prior and deletes proven-stale generations', () => {
    // Digest seeds must stay hex so the minted candidate ids are canonical.
    const candidateSubject = (seed: string): ManagedCandidateSubject => ({
      release: 'v0.13.3',
      version: `v0.13.3-${seed}`,
      target: HOST_COMPATIBILITY_KEY,
      topology_digest: seed.repeat(64).slice(0, 64),
      perllsp_digest: 'f'.repeat(64),
      perl_dap_digest: null,
    });
    const installCandidateDir = (
      dirName: string,
      seed: string,
      ageSeconds: number,
    ): { dir: string; manifest: ManagedCandidateManifest } => {
      const dir = path.join(baseDir, dirName);
      fs.mkdirSync(dir, { recursive: true });
      const manifest = buildManagedCandidateManifest(candidateSubject(seed));
      fs.writeFileSync(path.join(dir, MANAGED_CANDIDATE_MANIFEST_FILE), JSON.stringify(manifest));
      const stamp = Date.now() / 1000 - ageSeconds;
      fs.utimesSync(dir, stamp, stamp);
      return { dir, manifest };
    };

    const current = installCandidateDir('v0.13.3-d', 'a', 0);
    const prior = installCandidateDir('v0.13.2-c', 'b', 60);
    const stale1 = installCandidateDir('v0.13.1-b', 'c', 120);
    const stale2 = installCandidateDir('v0.13.0-a', 'd', 180);
    commitManagedCandidateSelection(baseDir, current.manifest, () => {
      /* quiet */
    });

    downloader.collectStaleManagedCandidates(baseDir);

    expect(fs.existsSync(current.dir)).toBe(true); // current_default
    expect(fs.existsSync(prior.dir)).toBe(true); // previous-known-good fallback
    expect(fs.existsSync(stale1.dir)).toBe(false); // stale_unreferenced
    expect(fs.existsSync(stale2.dir)).toBe(false); // stale_unreferenced
  });

  test('collectStaleManagedCandidates preserves current when it is the only versioned dir', () => {
    const dir = path.join(baseDir, 'v0.13.3-d');
    fs.mkdirSync(dir);
    const manifest = buildManagedCandidateManifest({
      release: 'v0.13.3',
      version: 'v0.13.3',
      target: HOST_COMPATIBILITY_KEY,
      topology_digest: '1'.repeat(64),
      perllsp_digest: '2'.repeat(64),
      perl_dap_digest: null,
    });
    fs.writeFileSync(path.join(dir, MANAGED_CANDIDATE_MANIFEST_FILE), JSON.stringify(manifest));
    commitManagedCandidateSelection(baseDir, manifest, () => {
      /* quiet */
    });

    downloader.collectStaleManagedCandidates(baseDir);

    expect(fs.existsSync(dir)).toBe(true);
  });

  test('collectStaleManagedCandidates ignores files at base dir (legacy flat binaries survive)', () => {
    const flatBin = path.join(baseDir, lspBinaryName);
    fs.writeFileSync(flatBin, 'legacy');
    const dir = path.join(baseDir, 'v0.13.3-d');
    fs.mkdirSync(dir);
    const manifest = buildManagedCandidateManifest({
      release: 'v0.13.3',
      version: 'v0.13.3',
      target: HOST_COMPATIBILITY_KEY,
      topology_digest: '3'.repeat(64),
      perllsp_digest: '4'.repeat(64),
      perl_dap_digest: null,
    });
    fs.writeFileSync(path.join(dir, MANAGED_CANDIDATE_MANIFEST_FILE), JSON.stringify(manifest));
    commitManagedCandidateSelection(baseDir, manifest, () => {
      /* quiet */
    });

    downloader.collectStaleManagedCandidates(baseDir);

    expect(fs.existsSync(flatBin)).toBe(true);
  });

  test('commitVersionedInstall also commits the policy selection record when given a manifest', () => {
    const installDirName = 'v0.13.3-stamp';
    fs.mkdirSync(path.join(baseDir, installDirName));
    const manifest = buildManagedCandidateManifest({
      release: 'v0.13.3',
      version: 'v0.13.3',
      target: HOST_COMPATIBILITY_KEY,
      topology_digest: '5'.repeat(64),
      perllsp_digest: '6'.repeat(64),
      perl_dap_digest: null,
    });

    downloader.commitVersionedInstall(installDirName, undefined, manifest);

    const pointer = path.join(baseDir, 'current');
    expect(fs.readFileSync(pointer, 'utf8').trim()).toBe(installDirName);
    expect(fs.existsSync(`${pointer}.tmp`)).toBe(false);
    const selection = readManagedCurrentSelection(baseDir);
    expect(selection?.selection_generation).toBe(1);
    expect(selection?.candidate_id).toBe(manifest.candidate_id);
    expect(fs.existsSync(`${path.join(baseDir, MANAGED_CURRENT_SELECTION_FILE)}.tmp`)).toBe(false);
  });

  test('commitVersionedInstall without a manifest writes the pointer only (legacy shape unchanged)', () => {
    const installDirName = 'v0.13.3-stamp';
    fs.mkdirSync(path.join(baseDir, installDirName));

    downloader.commitVersionedInstall(installDirName);

    expect(fs.readFileSync(path.join(baseDir, 'current'), 'utf8').trim()).toBe(installDirName);
    expect(fs.existsSync(path.join(baseDir, MANAGED_CURRENT_SELECTION_FILE))).toBe(false);
  });

  test('pointer rename failure restores the prior managed candidate', () => {
    const oldName = 'v0.13.3-old';
    const newName = 'v0.13.4-new';
    const oldManifest = buildManagedCandidateManifest({
      release: 'v0.13.3',
      version: 'v0.13.3',
      target: HOST_COMPATIBILITY_KEY,
      topology_digest: '5'.repeat(64),
      perllsp_digest: '6'.repeat(64),
      perl_dap_digest: null,
    });
    const newManifest = buildManagedCandidateManifest({
      release: 'v0.13.4',
      version: 'v0.13.4',
      target: HOST_COMPATIBILITY_KEY,
      topology_digest: '7'.repeat(64),
      perllsp_digest: '8'.repeat(64),
      perl_dap_digest: null,
    });
    for (const [name, manifest] of [
      [oldName, oldManifest],
      [newName, newManifest],
    ] as const) {
      const dir = path.join(baseDir, name);
      fs.mkdirSync(dir);
      fs.writeFileSync(path.join(dir, MANAGED_CANDIDATE_MANIFEST_FILE), JSON.stringify(manifest));
    }
    expect(downloader.commitVersionedInstall(oldName, undefined, oldManifest)).toBe(true);
    const rawFs = require('fs') as typeof fs;
    const actualRename = rawFs.renameSync;
    const rename = jest.spyOn(rawFs, 'renameSync').mockImplementation((source, destination) => {
      if (source === path.join(baseDir, 'current.tmp')) {
        throw new Error('simulated pointer lock');
      }
      return actualRename(source, destination);
    });
    try {
      expect(downloader.commitVersionedInstall(newName, undefined, newManifest)).toBe(false);
    } finally {
      rename.mockRestore();
    }
    expect(fs.readFileSync(path.join(baseDir, 'current'), 'utf8').trim()).toBe(oldName);
    expect(readManagedCurrentSelection(baseDir)?.candidate_id).toBe(oldManifest.candidate_id);
    expect(readManagedCurrentSelection(baseDir)?.selection_generation).toBe(3);
    expect(fs.existsSync(path.join(baseDir, 'current.tmp'))).toBe(false);
  });

  test('getLocalBinaryPath resolves the policy-governed current candidate', () => {
    const currentName = 'v0.13.4-stamp';
    const currentDir = path.join(baseDir, currentName);
    fs.mkdirSync(currentDir);
    fs.writeFileSync(path.join(currentDir, lspBinaryName), 'current bytes');
    const manifest = buildManagedCandidateManifest({
      release: 'v0.13.4',
      version: 'v0.13.4',
      target: HOST_COMPATIBILITY_KEY,
      topology_digest: '7'.repeat(64),
      perllsp_digest: '8'.repeat(64),
      perl_dap_digest: null,
    });
    fs.writeFileSync(
      path.join(currentDir, MANAGED_CANDIDATE_MANIFEST_FILE),
      JSON.stringify(manifest),
    );
    commitManagedCandidateSelection(baseDir, manifest, () => {
      /* quiet */
    });
    // No legacy `current` pointer at all: resolution must come from the
    // policy-governed branch.

    expect(downloader.getLocalBinaryPath()).toBe(path.join(currentDir, lspBinaryName));
  });

  test('getLocalBinaryPath stays bound to a live-referenced candidate after current moves', () => {
    const previousSessionId = vscodeEnv.sessionId;
    try {
      vscodeEnv.sessionId = 'window-a';
      const oldName = 'v0.13.3-old';
      const oldDir = path.join(baseDir, oldName);
      fs.mkdirSync(oldDir);
      fs.writeFileSync(path.join(oldDir, lspBinaryName), 'old bytes');
      const oldManifest = buildManagedCandidateManifest({
        release: 'v0.13.3',
        version: 'v0.13.3',
        target: HOST_COMPATIBILITY_KEY,
        topology_digest: '9'.repeat(64),
        perllsp_digest: 'a'.repeat(64),
        perl_dap_digest: null,
      });
      fs.writeFileSync(
        path.join(oldDir, MANAGED_CANDIDATE_MANIFEST_FILE),
        JSON.stringify(oldManifest),
      );
      const oldStamp = Date.now() / 1000 - 120;
      fs.utimesSync(oldDir, oldStamp, oldStamp);

      const newName = 'v0.13.4-new';
      const newDir = path.join(baseDir, newName);
      fs.mkdirSync(newDir);
      fs.writeFileSync(path.join(newDir, lspBinaryName), 'new bytes');
      const newManifest = buildManagedCandidateManifest({
        release: 'v0.13.4',
        version: 'v0.13.4',
        target: HOST_COMPATIBILITY_KEY,
        topology_digest: 'b'.repeat(64),
        perllsp_digest: 'c'.repeat(64),
        perl_dap_digest: null,
      });
      fs.writeFileSync(
        path.join(newDir, MANAGED_CANDIDATE_MANIFEST_FILE),
        JSON.stringify(newManifest),
      );
      commitManagedCandidateSelection(baseDir, newManifest, () => {
        /* quiet */
      });
      // This session already launched the old candidate and holds a live
      // reference: moving the default must not rebind it.
      acquireSessionManagedHostReference(baseDir, 'window-a', oldManifest.candidate_id, () => {
        /* quiet */
      });

      expect(downloader.getLocalBinaryPath()).toBe(path.join(oldDir, lspBinaryName));
    } finally {
      vscodeEnv.sessionId = previousSessionId;
    }
  });

  test('a policy-governed namespace never falls back to the pointer after restart_required', () => {
    const previousSessionId = vscodeEnv.sessionId;
    try {
      vscodeEnv.sessionId = 'window-stuck';
      const currentName = 'v0.13.4-current';
      const currentDir = path.join(baseDir, currentName);
      fs.mkdirSync(currentDir);
      fs.writeFileSync(path.join(currentDir, lspBinaryName), 'current bytes');
      const currentManifest = buildManagedCandidateManifest({
        release: 'v0.13.4',
        version: 'v0.13.4',
        target: HOST_COMPATIBILITY_KEY,
        topology_digest: '1'.repeat(64),
        perllsp_digest: '2'.repeat(64),
        perl_dap_digest: null,
      });
      fs.writeFileSync(
        path.join(currentDir, MANAGED_CANDIDATE_MANIFEST_FILE),
        JSON.stringify(currentManifest),
      );
      // The pointer would happily resolve the current dir...
      fs.writeFileSync(path.join(baseDir, 'current'), `${currentName}\n`);
      // ...but this session holds a live reference to a candidate that no
      // longer exists in the catalog: policy says restart_required, and the
      // pointer must not silently rebind the session instead.
      const absentManifest = buildManagedCandidateManifest({
        release: 'v0.13.0',
        version: 'v0.13.0',
        target: HOST_COMPATIBILITY_KEY,
        topology_digest: '3'.repeat(64),
        perllsp_digest: '4'.repeat(64),
        perl_dap_digest: null,
      });
      commitManagedCandidateSelection(baseDir, currentManifest, () => {
        /* quiet */
      });
      acquireSessionManagedHostReference(
        baseDir,
        'window-stuck',
        absentManifest.candidate_id,
        () => {
          /* quiet */
        },
      );

      // The namespace is refused, so resolution falls past it to the flat
      // legacy layout rather than launching the pointer-named binary.
      expect(downloader.getLocalBinaryPath()).toBe(path.join(baseDir, lspBinaryName));
    } finally {
      vscodeEnv.sessionId = previousSessionId;
    }
  });

  test('a policy-governed namespace resolves current despite a structurally invalid sibling manifest', () => {
    const currentName = 'v0.13.4-current';
    const currentDir = path.join(baseDir, currentName);
    fs.mkdirSync(currentDir);
    fs.writeFileSync(path.join(currentDir, lspBinaryName), 'current bytes');
    const currentManifest = buildManagedCandidateManifest({
      release: 'v0.13.4',
      version: 'v0.13.4',
      target: HOST_COMPATIBILITY_KEY,
      topology_digest: '5'.repeat(64),
      perllsp_digest: '6'.repeat(64),
      perl_dap_digest: null,
    });
    fs.writeFileSync(
      path.join(currentDir, MANAGED_CANDIDATE_MANIFEST_FILE),
      JSON.stringify(currentManifest),
    );
    fs.writeFileSync(path.join(baseDir, 'current'), `${currentName}\n`);
    commitManagedCandidateSelection(baseDir, currentManifest, () => {
      /* quiet */
    });
    // A structurally invalid manifest sibling is filtered by the landed
    // host-selection policy (it poisons GC, not selection): resolution stays
    // governed, the valid current wins on its own, and the pointer is not
    // consulted.
    const broken = path.join(baseDir, 'broken');
    fs.mkdirSync(broken);
    fs.writeFileSync(
      path.join(broken, MANAGED_CANDIDATE_MANIFEST_FILE),
      JSON.stringify({ schema_version: 'managed_candidate_manifest.v1', candidate_id: 'nope' }),
    );

    expect(downloader.getLocalBinaryPath()).toBe(path.join(currentDir, lspBinaryName));
  });

  test('a refused selection commit leaves the activation pointer unmoved', () => {
    const oldName = 'v0.13.3-old';
    const oldDir = path.join(baseDir, oldName);
    fs.mkdirSync(oldDir);
    const oldManifest = buildManagedCandidateManifest({
      release: 'v0.13.3',
      version: 'v0.13.3',
      target: HOST_COMPATIBILITY_KEY,
      topology_digest: '7'.repeat(64),
      perllsp_digest: '8'.repeat(64),
      perl_dap_digest: null,
    });
    fs.writeFileSync(
      path.join(oldDir, MANAGED_CANDIDATE_MANIFEST_FILE),
      JSON.stringify(oldManifest),
    );
    commitManagedCandidateSelection(baseDir, oldManifest, () => {
      /* quiet */
    });
    downloader.commitVersionedInstall(oldName, undefined, oldManifest);
    expect(fs.readFileSync(path.join(baseDir, 'current'), 'utf8').trim()).toBe(oldName);

    // Corrupt the selection record into bytes this version cannot interpret
    // the way a torn write would: the commit must refuse rather than reset
    // the generation counter, and the pointer must not move past it.
    fs.writeFileSync(path.join(baseDir, MANAGED_CURRENT_SELECTION_FILE), '{torn write');
    const newName = 'v0.13.4-new';
    fs.mkdirSync(path.join(baseDir, newName));
    const newManifest = buildManagedCandidateManifest({
      release: 'v0.13.4',
      version: 'v0.13.4',
      target: HOST_COMPATIBILITY_KEY,
      topology_digest: '9'.repeat(64),
      perllsp_digest: 'a'.repeat(64),
      perl_dap_digest: null,
    });
    fs.writeFileSync(
      path.join(baseDir, newName, MANAGED_CANDIDATE_MANIFEST_FILE),
      JSON.stringify(newManifest),
    );

    expect(downloader.commitVersionedInstall(newName, undefined, newManifest)).toBe(false);

    // The pointer must not claim an activation the policy record refutes,
    // and the unreadable evidence is left exactly as it was found.
    expect(fs.readFileSync(path.join(baseDir, 'current'), 'utf8').trim()).toBe(oldName);
    expect(fs.readFileSync(path.join(baseDir, MANAGED_CURRENT_SELECTION_FILE), 'utf8')).toBe(
      '{torn write',
    );

    // Recovery from unreadable selection evidence is an explicit repair
    // (remove the torn record), never another commit over it; afterwards the
    // commit lands coherently from a fresh generation.
    fs.rmSync(path.join(baseDir, MANAGED_CURRENT_SELECTION_FILE));
    downloader.commitVersionedInstall(newName, undefined, newManifest);
    expect(fs.readFileSync(path.join(baseDir, 'current'), 'utf8').trim()).toBe(newName);
    expect(readManagedCurrentSelection(baseDir)?.candidate_id).toBe(newManifest.candidate_id);
  });

  test('a null manifest refuses activation instead of moving the pointer past the policy', () => {
    const oldName = 'v0.13.3-old';
    const oldDir = path.join(baseDir, oldName);
    fs.mkdirSync(oldDir);
    const oldManifest = buildManagedCandidateManifest({
      release: 'v0.13.3',
      version: 'v0.13.3',
      target: HOST_COMPATIBILITY_KEY,
      topology_digest: 'b'.repeat(64),
      perllsp_digest: 'c'.repeat(64),
      perl_dap_digest: null,
    });
    fs.writeFileSync(
      path.join(oldDir, MANAGED_CANDIDATE_MANIFEST_FILE),
      JSON.stringify(oldManifest),
    );
    downloader.commitVersionedInstall(oldName, undefined, oldManifest);
    expect(fs.readFileSync(path.join(baseDir, 'current'), 'utf8').trim()).toBe(oldName);

    // A failed manifest mint is a null manifest: activating the install
    // anyway would leave the pointer naming a dir the policy cannot see.
    downloader.commitVersionedInstall('v0.13.4-orphan', undefined, null);

    expect(fs.readFileSync(path.join(baseDir, 'current'), 'utf8').trim()).toBe(oldName);
    expect(readManagedCurrentSelection(baseDir)?.candidate_id).toBe(oldManifest.candidate_id);
  });

  test('install lands side-by-side with a flat layout and the pointer activates it', () => {
    // Seed a legacy 0.13.2-style flat binary that a long-running user would have.
    const flatBin = path.join(baseDir, lspBinaryName);
    fs.writeFileSync(flatBin, 'legacy 0.13.2 bytes');

    // Pre-migration, getLocalBinaryPath returns the flat path.
    expect(downloader.getLocalBinaryPath()).toBe(flatBin);

    // Simulate a successful 0.13.3 reinstall that lands in a versioned dir
    // and atomically promotes the pointer.
    const versionedName = 'v0.13.3-stamp';
    fs.mkdirSync(path.join(baseDir, versionedName));
    fs.writeFileSync(path.join(baseDir, versionedName, lspBinaryName), 'fresh 0.13.3 bytes');
    downloader.commitVersionedInstall(versionedName);

    // Post-migration, getLocalBinaryPath returns the versioned path.
    expect(downloader.getLocalBinaryPath()).toBe(path.join(baseDir, versionedName, lspBinaryName));

    // Legacy flat binary is preserved on disk (does not get auto-cleaned).
    expect(fs.existsSync(flatBin)).toBe(true);
  });
});

// ---------------------------------------------------------------------------
// Singleflight managed install
// ---------------------------------------------------------------------------
describe('Singleflight managed install', () => {
  beforeEach(() => {
    __resetManagedInstallSingleflightForTesting();
  });

  afterEach(() => {
    __resetManagedInstallSingleflightForTesting();
    jest.restoreAllMocks();
  });

  function makeDeferred<T>(): { promise: Promise<T>; resolve: (v: T) => void } {
    let resolve!: (v: T) => void;
    const promise = new Promise<T>((r) => {
      resolve = r;
    });
    return { promise, resolve };
  }

  test('two concurrent ensure calls share one runEnsureBinary invocation', async () => {
    const downloader = new BinaryDownloader(
      makeContext(),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    const deferred = makeDeferred<string | null>();
    const runSpy = jest.spyOn(downloader, 'runEnsureBinary').mockReturnValue(deferred.promise);

    const p1 = downloader.ensureBinary(false);
    const p2 = downloader.ensureBinary(false);

    // Yield once so the second call observes the active install set by the first.
    await new Promise<void>((r) => setImmediate(r));

    deferred.resolve('/path/from/first');
    const [r1, r2] = await Promise.all([p1, p2]);

    expect(runSpy).toHaveBeenCalledTimes(1);
    expect(r1).toBe('/path/from/first');
    expect(r2).toBe('/path/from/first');
  });

  test('two concurrent force calls share one runEnsureBinary invocation', async () => {
    const downloader = new BinaryDownloader(
      makeContext(),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    const deferred = makeDeferred<string | null>();
    const runSpy = jest.spyOn(downloader, 'runEnsureBinary').mockReturnValue(deferred.promise);

    const p1 = downloader.ensureBinary(true);
    const p2 = downloader.ensureBinary(true);

    await new Promise<void>((r) => setImmediate(r));

    deferred.resolve('/path/from/force');
    const [r1, r2] = await Promise.all([p1, p2]);

    expect(runSpy).toHaveBeenCalledTimes(1);
    expect(r1).toBe('/path/from/force');
    expect(r2).toBe('/path/from/force');
  });

  test('a force joiner receives the owning cancellation reason', async () => {
    const owner = new BinaryDownloader(
      makeContext(),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    const joiner = new BinaryDownloader(
      makeContext(),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    const deferred = makeDeferred<string | null>();
    jest.spyOn(owner, 'runEnsureBinary').mockReturnValue(deferred.promise);
    const joinRun = jest.spyOn(joiner, 'runEnsureBinary');

    const first = owner.ensureBinary(true);
    const second = joiner.ensureBinary(true);
    (owner as unknown as { lastErrorMessage: string }).lastErrorMessage = 'Download cancelled';
    deferred.resolve(null);

    expect(await first).toBeNull();
    expect(await second).toBeNull();
    expect(joiner.getLastErrorMessage()).toBe('Download cancelled');
    expect(joinRun).not.toHaveBeenCalled();
  });

  test('force during ensure waits for ensure to finish then runs its own install', async () => {
    const downloader = new BinaryDownloader(
      makeContext(),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    const ensureDeferred = makeDeferred<string | null>();
    const forceDeferred = makeDeferred<string | null>();
    const runSpy = jest
      .spyOn(downloader, 'runEnsureBinary')
      .mockReturnValueOnce(ensureDeferred.promise)
      .mockReturnValueOnce(forceDeferred.promise);

    const ensureCall = downloader.ensureBinary(false);
    await new Promise<void>((r) => setImmediate(r));
    const forceCall = downloader.ensureBinary(true);

    // Force has not yet started a new install — it is waiting on the active ensure.
    await new Promise<void>((r) => setImmediate(r));
    expect(runSpy).toHaveBeenCalledTimes(1);

    ensureDeferred.resolve('/path/from/ensure');
    expect(await ensureCall).toBe('/path/from/ensure');

    // Now the force call runs its own install.
    await new Promise<void>((r) => setImmediate(r));
    expect(runSpy).toHaveBeenCalledTimes(2);

    forceDeferred.resolve('/path/from/force');
    expect(await forceCall).toBe('/path/from/force');
  });

  test('singleflight state is cleared after each install settles', async () => {
    const downloader = new BinaryDownloader(
      makeContext(),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    const runSpy = jest
      .spyOn(downloader, 'runEnsureBinary')
      .mockResolvedValueOnce('/path/first')
      .mockResolvedValueOnce('/path/second');

    expect(await downloader.ensureBinary(false)).toBe('/path/first');
    expect(await downloader.ensureBinary(false)).toBe('/path/second');

    expect(runSpy).toHaveBeenCalledTimes(2);
  });

  test('failure of an in-flight install does not poison subsequent calls', async () => {
    const downloader = new BinaryDownloader(
      makeContext(),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    const runSpy = jest
      .spyOn(downloader, 'runEnsureBinary')
      .mockRejectedValueOnce(new Error('install boom'))
      .mockResolvedValueOnce('/path/recovered');

    await expect(downloader.ensureBinary(false)).rejects.toThrow('install boom');
    expect(await downloader.ensureBinary(false)).toBe('/path/recovered');

    expect(runSpy).toHaveBeenCalledTimes(2);
  });

  test('force after force settles cleanly with two separate installs', async () => {
    const downloader = new BinaryDownloader(
      makeContext(),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    const runSpy = jest
      .spyOn(downloader, 'runEnsureBinary')
      .mockResolvedValueOnce('/path/force-1')
      .mockResolvedValueOnce('/path/force-2');

    expect(await downloader.ensureBinary(true)).toBe('/path/force-1');
    expect(await downloader.ensureBinary(true)).toBe('/path/force-2');

    expect(runSpy).toHaveBeenCalledTimes(2);
  });
});

// ---------------------------------------------------------------------------
// SHA-256 checksum calculation
// ---------------------------------------------------------------------------
describe('BinaryDownloader.calculateSHA256', () => {
  let tmpFile: string;

  afterEach(() => {
    if (tmpFile && fs.existsSync(tmpFile)) {
      fs.unlinkSync(tmpFile);
    }
  });

  test('computes correct SHA256 for known content', async () => {
    tmpFile = path.join(os.tmpdir(), `sha-test-${Date.now()}`);
    const content = 'hello world\n';
    fs.writeFileSync(tmpFile, content);

    const expected = crypto.createHash('sha256').update(content).digest('hex');

    const downloader = new BinaryDownloader(
      makeContext(),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    const actual = await downloader.calculateSHA256(tmpFile);

    expect(actual).toBe(expected);
  });

  test('computes correct SHA256 for empty file', async () => {
    tmpFile = path.join(os.tmpdir(), `sha-empty-${Date.now()}`);
    fs.writeFileSync(tmpFile, '');

    const expected = crypto.createHash('sha256').update('').digest('hex');

    const downloader = new BinaryDownloader(
      makeContext(),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    const actual = await downloader.calculateSHA256(tmpFile);

    expect(actual).toBe(expected);
  });

  test('computes correct SHA256 for binary content', async () => {
    tmpFile = path.join(os.tmpdir(), `sha-bin-${Date.now()}`);
    const buf = Buffer.from([0x00, 0xff, 0xde, 0xad, 0xbe, 0xef]);
    fs.writeFileSync(tmpFile, buf);

    const expected = crypto.createHash('sha256').update(buf).digest('hex');

    const downloader = new BinaryDownloader(
      makeContext(),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    const actual = await downloader.calculateSHA256(tmpFile);

    expect(actual).toBe(expected);
  });
});

// ---------------------------------------------------------------------------
// Download URL security validation (downloadFile method)
// ---------------------------------------------------------------------------
describe('BinaryDownloader download URL security', () => {
  let downloader: TestDownloader;
  let tmpDir: string;

  beforeEach(() => {
    tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'dl-sec-'));
    downloader = new BinaryDownloader(
      makeContext(),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    // Stub the HTTP transport so the "allowed" (loopback) cases reject on a
    // synthetic connection error instead of opening a REAL socket to
    // 127.0.0.x:9999. The security checks in downloadFile() run before .get(),
    // so rejections for disallowed protocols/hosts are unaffected; only the
    // post-check connection is replaced. This removes the real-network + 500ms
    // timeout race that made these tests flaky under parallel CI load.
    const makeRefusedRequest = (): EventEmitter => {
      const req = Object.assign(new EventEmitter(), {
        destroy: () => undefined,
        end: () => undefined,
      });
      process.nextTick(() =>
        req.emit(
          'error',
          Object.assign(new Error('connect ECONNREFUSED (stubbed)'), { code: 'ECONNREFUSED' }),
        ),
      );
      return req;
    };
    jest.spyOn(downloader, 'httpGet').mockImplementation(() => makeRefusedRequest());
  });

  afterEach(() => {
    fs.rmSync(tmpDir, { recursive: true, force: true });
    jest.restoreAllMocks();
  });

  const dest = () => path.join(tmpDir, 'test-download');

  test('rejects FTP protocol', async () => {
    await expect(downloader.downloadFile('ftp://example.com/file', dest(), 1000)).rejects.toThrow(
      /Unsupported protocol/,
    );
  });

  test('rejects file:// protocol', async () => {
    await expect(downloader.downloadFile('file:///etc/passwd', dest(), 1000)).rejects.toThrow(
      /Unsupported protocol/,
    );
  });

  test('rejects data: protocol', async () => {
    await expect(downloader.downloadFile('data:text/plain,hello', dest(), 1000)).rejects.toThrow(
      /Unsupported protocol/,
    );
  });

  test('rejects HTTP for remote hosts', async () => {
    await expect(
      downloader.downloadFile('http://evil.example.com/malware', dest(), 1000),
    ).rejects.toThrow(/Security violation.*Insecure HTTP/);
  });

  test('rejects HTTP for remote IP addresses', async () => {
    await expect(downloader.downloadFile('http://192.168.1.1/file', dest(), 1000)).rejects.toThrow(
      /Security violation.*Insecure HTTP/,
    );
  });

  test('allows HTTP for localhost (fails on connection, not security)', async () => {
    await expect(
      downloader.downloadFile('http://localhost:9999/file', dest(), 500),
    ).rejects.not.toThrow(/Security violation/);
  });

  test('allows HTTP for 127.0.0.1', async () => {
    await expect(
      downloader.downloadFile('http://127.0.0.1:9999/file', dest(), 500),
    ).rejects.not.toThrow(/Security violation/);
  });

  test('allows HTTP for 127.x.y.z loopback range', async () => {
    await expect(
      downloader.downloadFile('http://127.0.0.2:9999/file', dest(), 500),
    ).rejects.not.toThrow(/Security violation/);
  });

  // NOTE: Node 24 URL.hostname includes brackets for IPv6 (e.g. "[::1]"),
  // so the loopback check for '::1' does not match. This documents the
  // current behavior; fixing it is tracked separately.
  test('rejects HTTP for IPv6 loopback due to bracket mismatch (known limitation)', async () => {
    await expect(downloader.downloadFile('http://[::1]:9999/file', dest(), 500)).rejects.toThrow(
      /Security violation/,
    );
  });

  test('allows HTTP for subdomain of localhost', async () => {
    await expect(
      downloader.downloadFile('http://foo.localhost:9999/file', dest(), 500),
    ).rejects.not.toThrow(/Security violation/);
  });

  test('rejects invalid URL format', async () => {
    await expect(downloader.downloadFile('not-a-url', dest(), 1000)).rejects.toThrow(/Invalid URL/);
  });
});

// ---------------------------------------------------------------------------
// Download stream lifecycle
// ---------------------------------------------------------------------------
describe('BinaryDownloader download stream lifecycle', () => {
  type TestFile = EventEmitter & {
    destroy: jest.Mock;
    close: jest.Mock;
    write: jest.Mock;
    end: jest.Mock;
  };
  type TestRequest = EventEmitter & {
    destroy: jest.Mock;
  };
  type TestResponse = EventEmitter & {
    statusCode: number;
    headers: Record<string, string>;
    destroy: jest.Mock;
    resume: jest.Mock;
  };
  type DownloaderSeams = {
    downloadFile: (url: string, dest: string, timeoutMs?: number) => Promise<void>;
    createWriteStream: (dest: string) => TestFile;
    removePartialFile: (dest: string) => Promise<void>;
    httpGet: (...args: unknown[]) => TestRequest;
  };

  let downloader: TestDownloader;
  let tmpDir: string;

  beforeEach(() => {
    tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'dl-stream-'));
    downloader = new BinaryDownloader(
      makeContext(),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
  });

  afterEach(() => {
    fs.rmSync(tmpDir, { recursive: true, force: true });
    jest.restoreAllMocks();
  });

  function observeUncaughtErrors(): { errors: unknown[]; dispose: () => void } {
    const errors: unknown[] = [];
    const handler = (error: unknown): void => {
      errors.push(error);
    };
    process.once('uncaughtException', handler);
    return {
      errors,
      dispose: () => process.removeListener('uncaughtException', handler),
    };
  }

  test('does not open a dest stream before a response, and still cleans up request failure', async () => {
    const destination = path.join(tmpDir, 'partial.bin');
    const seams = downloader as unknown as DownloaderSeams;
    const createWriteStream = jest.spyOn(seams, 'createWriteStream');
    const removePartialFile = jest.spyOn(seams, 'removePartialFile');

    const request = new EventEmitter() as TestRequest;
    request.destroy = jest.fn();
    const requestError = Object.assign(new Error('request failed'), { code: 'ECONNRESET' });
    jest.spyOn(seams, 'httpGet').mockImplementation(() => {
      process.nextTick(() => {
        request.emit('error', requestError);
      });
      return request;
    });

    const uncaught = observeUncaughtErrors();
    try {
      await expect(seams.downloadFile('http://localhost/file', destination, 1000)).rejects.toBe(
        requestError,
      );
      await new Promise<void>((resolve) => setImmediate(resolve));

      expect(createWriteStream).not.toHaveBeenCalled();
      expect(removePartialFile).toHaveBeenCalledTimes(1);
      expect(uncaught.errors).toEqual([]);
    } finally {
      uncaught.dispose();
    }
  });

  test('cleans up exactly once when the download times out', async () => {
    const destination = path.join(tmpDir, 'timed-out.bin');
    const seams = downloader as unknown as DownloaderSeams;
    const createWriteStream = jest.spyOn(seams, 'createWriteStream');
    const removePartialFile = jest.spyOn(seams, 'removePartialFile');
    const request = new EventEmitter() as TestRequest;
    request.destroy = jest.fn();
    jest.spyOn(seams, 'httpGet').mockReturnValue(request);

    const uncaught = observeUncaughtErrors();
    try {
      await expect(seams.downloadFile('http://localhost/file', destination, 10)).rejects.toThrow(
        'Download timeout after 0.01 seconds',
      );
      await new Promise<void>((resolve) => setImmediate(resolve));

      expect(request.destroy).toHaveBeenCalled();
      expect(createWriteStream).not.toHaveBeenCalled();
      expect(removePartialFile).toHaveBeenCalledTimes(1);
      expect(uncaught.errors).toEqual([]);
    } finally {
      uncaught.dispose();
    }
  });

  test('removes a partial file once when the response stream errors', async () => {
    const destination = path.join(tmpDir, 'partial-response.bin');
    const seams = downloader as unknown as DownloaderSeams;
    const file = new EventEmitter() as TestFile;
    file.destroy = jest.fn();
    file.close = jest.fn();
    file.write = jest.fn();
    file.end = jest.fn();
    jest.spyOn(seams, 'createWriteStream').mockReturnValue(file);
    const removePartialFile = jest.spyOn(seams, 'removePartialFile');

    const response = new EventEmitter() as TestResponse;
    response.statusCode = 200;
    response.headers = {};
    response.destroy = jest.fn();
    response.resume = jest.fn();
    const streamError = Object.assign(new Error('partial response failed'), { code: 'EPIPE' });
    const request = new EventEmitter() as TestRequest;
    request.destroy = jest.fn();
    jest.spyOn(seams, 'httpGet').mockImplementation((_https, _url, _options, callback) => {
      process.nextTick(() => {
        (callback as (value: unknown) => void)(response);
        process.nextTick(() => response.emit('error', streamError));
      });
      return request;
    });

    await expect(seams.downloadFile('http://localhost/file', destination, 1000)).rejects.toBe(
      streamError,
    );
    expect(removePartialFile).toHaveBeenCalledTimes(1);
  });
});

// ---------------------------------------------------------------------------
// Release metadata fetch timeout
// ---------------------------------------------------------------------------
describe('BinaryDownloader getLatestRelease timeout', () => {
  isolateGitHubTokenEnv();

  type TestRequest = EventEmitter & {
    destroy: jest.Mock;
  };
  // A real http.IncomingMessage always carries a status, and getLatestRelease
  // now rejects non-success responses before parsing, so the fixture supplies
  // one too.
  type TestResponse = EventEmitter & {
    statusCode?: number;
    headers: Record<string, string>;
    destroy: jest.Mock;
  };
  type TestCancellation = {
    isCancellationRequested: boolean;
    onCancellationRequested: (listener: () => void) => { dispose: () => void };
  };
  type DownloaderSeams = {
    getLatestRelease: (timeoutMs?: number, token?: TestCancellation) => Promise<unknown>;
    getInternalRelease: (baseUrl: string, version: string) => Promise<unknown>;
    httpGet: (...args: unknown[]) => TestRequest;
  };

  function makeResponse(statusCode = 200): TestResponse {
    const response = new EventEmitter() as TestResponse;
    response.statusCode = statusCode;
    response.headers = {};
    response.destroy = jest.fn();
    return response;
  }

  let downloader: TestDownloader;
  let restoreProcessHost: (() => void) | undefined;

  beforeEach(() => {
    downloader = new BinaryDownloader(
      makeContext(),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    // Fixtures name x86_64-unknown-linux-gnu .tar.gz assets; pin the host so
    // these controls are independent of the machine running the suite. The
    // target mock alone is not enough: getLatestRelease also derives the
    // archive extension and the ARM64 emulation check from process.platform
    // and process.arch, so a Windows runner would match .zip asset names
    // against these .tar.gz fixtures and every selection control would
    // refuse for a reason the fixture never chose.
    jest
      .spyOn(downloader as unknown as { getPlatformTarget: () => string }, 'getPlatformTarget')
      .mockReturnValue('x86_64-unknown-linux-gnu');
    const platformDescriptor = Object.getOwnPropertyDescriptor(process, 'platform');
    const archDescriptor = Object.getOwnPropertyDescriptor(process, 'arch');
    Object.defineProperty(process, 'platform', { value: 'linux', configurable: true });
    Object.defineProperty(process, 'arch', { value: 'x64', configurable: true });
    restoreProcessHost = () => {
      if (platformDescriptor) {
        Object.defineProperty(process, 'platform', platformDescriptor);
      }
      if (archDescriptor) {
        Object.defineProperty(process, 'arch', archDescriptor);
      }
    };
    const vscode = require('vscode');
    vscode.workspace.getConfiguration.mockReturnValue({
      get: jest.fn((key: string, defaultValue?: unknown) => {
        if (key === 'channel') {
          return 'latest';
        }
        if (key === 'downloadBaseUrl') {
          return '';
        }
        return defaultValue;
      }),
      update: jest.fn(),
    });
  });

  afterEach(() => {
    restoreProcessHost?.();
    restoreProcessHost = undefined;
    __resetVersionTagIgnoredWarningForTesting();
    jest.restoreAllMocks();
  });

  test('rejects when the release fetch times out', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    const request = new EventEmitter() as TestRequest;
    request.destroy = jest.fn();
    jest.spyOn(seams, 'httpGet').mockReturnValue(request);

    await expect(seams.getLatestRelease(10)).rejects.toThrow(
      'Release fetch timeout after 0.01 seconds',
    );
    expect(request.destroy).toHaveBeenCalledTimes(1);
  });

  test('resolves a successful release response and clears the pending timer', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    const release = {
      tag_name: 'v1.2.3',
      prerelease: false,
      assets: [
        {
          name: 'perllsp-1.2.3-x86_64-unknown-linux-gnu.tar.gz',
          browser_download_url:
            'https://example.invalid/perllsp-1.2.3-x86_64-unknown-linux-gnu.tar.gz',
        },
      ],
    };
    const response = makeResponse();
    const request = new EventEmitter() as TestRequest;
    request.destroy = jest.fn();
    jest.spyOn(seams, 'httpGet').mockImplementation((_https, _url, _options, callback) => {
      (callback as (value: unknown) => void)(response);
      process.nextTick(() => {
        // The latest channel now fetches the release list; the selector picks.
        response.emit('data', JSON.stringify([release]));
        response.emit('end');
      });
      return request;
    });

    await expect(seams.getLatestRelease(1000)).resolves.toEqual(release);
    expect(request.destroy).not.toHaveBeenCalled();
  });

  // The array response is only requested for `channel === 'stable'`. These
  // three controls pin the fail-closed selection: an explicit `prerelease:
  // false` is required, and neither a prerelease nor a release that omits the
  // field may be installed for a user who selected stable.
  function stableChannelConfig(): void {
    const vscode = require('vscode');
    vscode.workspace.getConfiguration.mockReturnValue({
      get: jest.fn((key: string, defaultValue?: unknown) => {
        if (key === 'channel') {
          return 'stable';
        }
        if (key === 'downloadBaseUrl') {
          return '';
        }
        return defaultValue;
      }),
      update: jest.fn(),
    });
  }

  function respondWithReleaseList(seams: DownloaderSeams, releases: unknown[]): void {
    const response = makeResponse();
    const request = new EventEmitter() as TestRequest;
    request.destroy = jest.fn();
    jest.spyOn(seams, 'httpGet').mockImplementation((_https, _url, _options, callback) => {
      (callback as (value: unknown) => void)(response);
      process.nextTick(() => {
        response.emit('data', JSON.stringify(releases));
        response.emit('end');
      });
      return request;
    });
  }

  test('selects the release that explicitly declares prerelease false', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    stableChannelConfig();
    respondWithReleaseList(seams, [
      { tag_name: 'v2.0.0-rc.1', prerelease: true, assets: [] },
      {
        tag_name: 'v1.9.0',
        prerelease: false,
        assets: [
          {
            name: 'perllsp-1.9.0-x86_64-unknown-linux-gnu.tar.gz',
            browser_download_url:
              'https://example.invalid/perllsp-1.9.0-x86_64-unknown-linux-gnu.tar.gz',
          },
        ],
      },
    ]);

    await expect(seams.getLatestRelease(1000)).resolves.toMatchObject({ tag_name: 'v1.9.0' });
  });

  test('a historical mistagged release cannot poison the stable route (hosted-smoke regression)', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    stableChannelConfig();
    // Mirrors the live EffortlessMetrics/perl-lsp release history: v0.13.1
    // carries prerelease:true on a stable-semver tag.
    respondWithReleaseList(seams, [
      {
        tag_name: 'v1.9.0',
        prerelease: false,
        assets: [
          {
            name: 'perllsp-1.9.0-x86_64-unknown-linux-gnu.tar.gz',
            browser_download_url:
              'https://example.invalid/perllsp-1.9.0-x86_64-unknown-linux-gnu.tar.gz',
          },
        ],
      },
      { tag_name: 'v0.13.1', prerelease: true, assets: [] },
    ]);

    await expect(seams.getLatestRelease(1000)).resolves.toMatchObject({ tag_name: 'v1.9.0' });
  });

  test('an explicit tag pin of a mistagged historical release still installs (smoke shape)', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    // The hosted managed-binary smoke pins channel=tag, versionTag=v0.13.1.
    // The mistag quarantine protects recency channels; an exact pin chooses
    // one specific artifact and must keep working.
    const vscode = require('vscode');
    vscode.workspace.getConfiguration.mockReturnValue({
      get: jest.fn((key: string, defaultValue?: unknown) => {
        if (key === 'channel') {
          return 'tag';
        }
        if (key === 'versionTag') {
          return 'v0.13.1';
        }
        if (key === 'downloadBaseUrl') {
          return '';
        }
        return defaultValue;
      }),
      update: jest.fn(),
    });
    const response = makeResponse();
    const request = new EventEmitter() as TestRequest;
    request.destroy = jest.fn();
    jest.spyOn(seams, 'httpGet').mockImplementation((_https, _url, _options, callback) => {
      (callback as (value: unknown) => void)(response);
      process.nextTick(() => {
        response.emit(
          'data',
          JSON.stringify({
            tag_name: 'v0.13.1',
            prerelease: true,
            assets: [
              {
                name: 'perllsp-0.13.1-x86_64-unknown-linux-gnu.tar.gz',
                browser_download_url:
                  'https://example.invalid/perllsp-0.13.1-x86_64-unknown-linux-gnu.tar.gz',
              },
            ],
          }),
        );
        response.emit('end');
      });
      return request;
    });

    await expect(seams.getLatestRelease(1000)).resolves.toMatchObject({ tag_name: 'v0.13.1' });
  });

  test('refuses to install a prerelease when the stable channel has no stable release', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    stableChannelConfig();
    respondWithReleaseList(seams, [
      { tag_name: 'v2.0.0-rc.2', prerelease: true, assets: [] },
      { tag_name: 'v2.0.0-rc.1', prerelease: true, assets: [] },
    ]);

    await expect(seams.getLatestRelease(1000)).rejects.toThrow('No stable release found');
  });

  test('does not treat a release that omits prerelease as stable', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    stableChannelConfig();
    respondWithReleaseList(seams, [{ tag_name: 'v1.9.0', assets: [] }]);

    // The omitted prerelease flag is unresolved metadata: the adapter maps it
    // fail-closed, the record then disagrees with its parsed semver, and the
    // selector refuses the whole input rather than guessing.
    await expect(seams.getLatestRelease(1000)).rejects.toThrow(
      'Managed release metadata is not proven',
    );
  });

  test('reports a missing release when GitHub answers 404', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    const response = makeResponse(404);
    const request = new EventEmitter() as TestRequest;
    request.destroy = jest.fn();
    jest.spyOn(seams, 'httpGet').mockImplementation((_https, _url, _options, callback) => {
      (callback as (value: unknown) => void)(response);
      process.nextTick(() => {
        response.emit('data', JSON.stringify({ message: 'Not Found' }));
        response.emit('end');
      });
      return request;
    });

    await expect(seams.getLatestRelease(1000)).rejects.toThrow('No releases found');
  });

  test('names the configured pin when the tag route answers 404 (#16533)', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    // A fat-fingered tag is the one wrong setting; the refusal must name it
    // instead of reporting that the project publishes nothing.
    const vscode = require('vscode');
    vscode.workspace.getConfiguration.mockReturnValue({
      get: jest.fn((key: string, defaultValue?: unknown) => {
        if (key === 'channel') {
          return 'tag';
        }
        if (key === 'versionTag') {
          return 'v0.99.99';
        }
        if (key === 'downloadBaseUrl') {
          return '';
        }
        return defaultValue;
      }),
      update: jest.fn(),
    });
    const response = makeResponse(404);
    const request = new EventEmitter() as TestRequest;
    request.destroy = jest.fn();
    jest.spyOn(seams, 'httpGet').mockImplementation((_https, _url, _options, callback) => {
      (callback as (value: unknown) => void)(response);
      process.nextTick(() => {
        response.emit('data', JSON.stringify({ message: 'Not Found' }));
        response.emit('end');
      });
      return request;
    });

    await expect(seams.getLatestRelease(1000)).rejects.toThrow(
      'No release found for the configured tag "v0.99.99"; check the perl-lsp.versionTag setting.',
    );
  });

  test('an empty versionTag on the tag channel refuses with the pin remedy, not policy jargon (#16533)', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    const vscode = require('vscode');
    vscode.workspace.getConfiguration.mockReturnValue({
      get: jest.fn((key: string, defaultValue?: unknown) => {
        if (key === 'channel') {
          return 'tag';
        }
        if (key === 'downloadBaseUrl') {
          return '';
        }
        // versionTag falls through to the '' default.
        return defaultValue;
      }),
      update: jest.fn(),
    });
    const httpGetSpy = jest.spyOn(seams, 'httpGet');

    await expect(seams.getLatestRelease(1000)).rejects.toThrow(
      'perl-lsp.channel is "tag" but perl-lsp.versionTag is empty; ' +
        'set versionTag (for example v0.12.1) to pin a release.',
    );
    // The empty tag short-circuits the fetch; the refusal comes from the
    // selector's closed policy without a network round trip.
    expect(httpGetSpy).not.toHaveBeenCalled();
  });

  test.each([
    ['null', null],
    ["''", ''],
    ['whitespace-only', '   '],
  ])(
    'an absent versionTag on the tag channel refuses on the internal mirror (%s) (#16533)',
    async (_label: string, versionTag: string | null) => {
      const seams = downloader as unknown as DownloaderSeams;
      const vscode = require('vscode');
      vscode.workspace.getConfiguration.mockReturnValue({
        get: jest.fn((key: string, defaultValue?: unknown) => {
          if (key === 'channel') {
            return 'tag';
          }
          if (key === 'versionTag') {
            return versionTag;
          }
          if (key === 'downloadBaseUrl') {
            return 'https://mirror.example.test/releases';
          }
          return defaultValue;
        }),
        update: jest.fn(),
      });
      const internalReleaseSpy = jest.spyOn(seams, 'getInternalRelease');

      // Nullish, empty, and whitespace-only tags are all an unfinished pin.
      // Observe the actual mirror boundary, not the generic HTTP seam that the
      // broken fallback would also leave unused on the getInternalRelease path.
      await expect(seams.getLatestRelease(1000)).rejects.toThrow(
        'perl-lsp.channel is "tag" but perl-lsp.versionTag is empty; ' +
          'set versionTag (for example v0.12.1) to pin a release.',
      );
      expect(internalReleaseSpy).not.toHaveBeenCalled();
    },
  );

  test('mirror + tag preserves a configured tag (#16533)', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    const vscode = require('vscode');
    vscode.workspace.getConfiguration.mockReturnValue({
      get: jest.fn((key: string, defaultValue?: unknown) => {
        if (key === 'channel') {
          return 'tag';
        }
        if (key === 'versionTag') {
          return 'v0.12.1';
        }
        if (key === 'downloadBaseUrl') {
          return 'https://mirror.example.test/releases';
        }
        return defaultValue;
      }),
      update: jest.fn(),
    });
    const release = { tag_name: 'v0.12.1', assets: [] };
    const internalReleaseSpy = jest.spyOn(seams, 'getInternalRelease').mockResolvedValue(release);

    await expect(seams.getLatestRelease(1000)).resolves.toBe(release);
    expect(internalReleaseSpy).toHaveBeenCalledTimes(1);
    expect(internalReleaseSpy).toHaveBeenCalledWith(
      'https://mirror.example.test/releases',
      'v0.12.1',
    );
  });

  test('mirror + latest retains the latest fallback (#16533)', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    const vscode = require('vscode');
    vscode.workspace.getConfiguration.mockReturnValue({
      get: jest.fn((key: string, defaultValue?: unknown) => {
        if (key === 'channel') {
          return 'latest';
        }
        if (key === 'downloadBaseUrl') {
          return 'https://mirror.example.test/releases';
        }
        // versionTag falls through to the '' default.
        return defaultValue;
      }),
      update: jest.fn(),
    });
    const release = { tag_name: 'latest', assets: [] };
    const internalReleaseSpy = jest.spyOn(seams, 'getInternalRelease').mockResolvedValue(release);

    await expect(seams.getLatestRelease(1000)).resolves.toBe(release);
    expect(internalReleaseSpy).toHaveBeenCalledTimes(1);
    expect(internalReleaseSpy).toHaveBeenCalledWith(
      'https://mirror.example.test/releases',
      'latest',
    );
  });

  test('a versionTag outside the tag channel warns once per session that it is ignored (#16533)', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    const vscode = require('vscode');
    vscode.workspace.getConfiguration.mockReturnValue({
      get: jest.fn((key: string, defaultValue?: unknown) => {
        if (key === 'channel') {
          return 'latest';
        }
        if (key === 'versionTag') {
          return 'v0.12.1';
        }
        if (key === 'downloadBaseUrl') {
          return '';
        }
        return defaultValue;
      }),
      update: jest.fn(),
    });
    respondWithReleaseList(seams, [
      {
        tag_name: 'v1.9.0',
        prerelease: false,
        assets: [
          {
            name: 'perllsp-1.9.0-x86_64-unknown-linux-gnu.tar.gz',
            browser_download_url:
              'https://example.invalid/perllsp-1.9.0-x86_64-unknown-linux-gnu.tar.gz',
          },
        ],
      },
    ]);
    const outputChannel = (downloader as unknown as { outputChannel: { appendLine: jest.Mock } })
      .outputChannel;

    await expect(seams.getLatestRelease(1000)).resolves.toMatchObject({ tag_name: 'v1.9.0' });
    // A second selection in the same session must not repeat the warning.
    respondWithReleaseList(seams, [
      {
        tag_name: 'v1.9.0',
        prerelease: false,
        assets: [
          {
            name: 'perllsp-1.9.0-x86_64-unknown-linux-gnu.tar.gz',
            browser_download_url:
              'https://example.invalid/perllsp-1.9.0-x86_64-unknown-linux-gnu.tar.gz',
          },
        ],
      },
    ]);
    await expect(seams.getLatestRelease(1000)).resolves.toMatchObject({ tag_name: 'v1.9.0' });

    const pinWarnings = outputChannel.appendLine.mock.calls.filter(
      ([line]) =>
        typeof line === 'string' && line.includes('versionTag') && line.includes('ignored'),
    );
    expect(pinWarnings).toHaveLength(1);
    expect(pinWarnings[0]![0]).toContain('v0.12.1');
    expect(pinWarnings[0]![0]).toContain('tag');
  });

  test('rejects release metadata that does not match the expected schema', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    const response = makeResponse();
    const request = new EventEmitter() as TestRequest;
    request.destroy = jest.fn();
    jest.spyOn(seams, 'httpGet').mockImplementation((_https, _url, _options, callback) => {
      (callback as (value: unknown) => void)(response);
      process.nextTick(() => {
        response.emit('data', JSON.stringify({ tag_name: 'v1.2.3', assets: 'not-an-array' }));
        response.emit('end');
      });
      return request;
    });

    await expect(seams.getLatestRelease(1000)).rejects.toThrow(
      'Release metadata response has an invalid schema',
    );
  });

  test('stops an in-flight metadata request when the progress token cancels', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    const response = makeResponse();
    const request = new EventEmitter() as TestRequest;
    request.destroy = jest.fn();
    const listeners = new Set<() => void>();
    const token: TestCancellation = {
      isCancellationRequested: false,
      onCancellationRequested: (listener) => {
        listeners.add(listener);
        return { dispose: () => listeners.delete(listener) };
      },
    };

    jest.spyOn(seams, 'httpGet').mockImplementation((_https, _url, _options, callback) => {
      (callback as (value: unknown) => void)(response);
      // The body never completes; only cancellation can settle this request.
      process.nextTick(() => {
        response.emit('data', '{');
        token.isCancellationRequested = true;
        for (const listener of [...listeners]) {
          listener();
        }
      });
      return request;
    });

    await expect(seams.getLatestRelease(60000, token)).rejects.toThrow('Release fetch cancelled');
    expect(request.destroy).toHaveBeenCalledTimes(1);
  });

  test('encodes a configured release tag before it reaches the API path', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    const response = makeResponse();
    const request = new EventEmitter() as TestRequest;
    request.destroy = jest.fn();

    const vscode = require('vscode');
    vscode.workspace.getConfiguration.mockReturnValue({
      get: jest.fn((key: string, defaultValue?: unknown) => {
        if (key === 'channel') {
          return 'tag';
        }
        if (key === 'versionTag') {
          return '../../../other-repo/releases/latest?x=1';
        }
        if (key === 'downloadBaseUrl') {
          return '';
        }
        return defaultValue;
      }),
      update: jest.fn(),
    });

    let capturedUrl = '';
    jest.spyOn(seams, 'httpGet').mockImplementation((_https, url, _options, callback) => {
      capturedUrl = url as string;
      (callback as (value: unknown) => void)(response);
      process.nextTick(() => {
        response.emit(
          'data',
          JSON.stringify({ tag_name: 'v1.2.3', prerelease: false, assets: [] }),
        );
        response.emit('end');
      });
      return request;
    });

    // The selector enforces the exact configured tag: a 200 echo whose
    // tag_name does not match the configuration is refused, not normalized.
    await expect(seams.getLatestRelease(1000)).rejects.toThrow(
      'No compatible managed release found',
    );

    expect(capturedUrl).toBe(
      'https://api.github.com/repos/EffortlessMetrics/perl-lsp/releases/tags/' +
        '..%2F..%2F..%2Fother-repo%2Freleases%2Flatest%3Fx%3D1',
    );
  });

  test('hands the progress cancellation token to the metadata request', async () => {
    const seams = downloader as unknown as DownloaderSeams & {
      downloadWithProgress: () => Promise<string>;
    };
    const vscode = require('vscode');
    let progressToken: TestCancellation | undefined;
    vscode.window.withProgress.mockImplementationOnce(
      async (_options: unknown, task: (progress: unknown, token: unknown) => Promise<unknown>) => {
        progressToken = {
          isCancellationRequested: false,
          onCancellationRequested: jest.fn(() => ({ dispose: jest.fn() })),
        };
        return task({ report: jest.fn() }, progressToken);
      },
    );
    const getLatestRelease = jest
      .spyOn(seams, 'getLatestRelease')
      .mockRejectedValue(new Error('metadata seam reached'));

    await expect(seams.downloadWithProgress()).rejects.toThrow('metadata seam reached');
    expect(getLatestRelease).toHaveBeenCalledWith(30000, progressToken);
  });

  test('rejects a metadata body that exceeds the release envelope', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    const response = makeResponse();
    const request = new EventEmitter() as TestRequest;
    request.destroy = jest.fn();
    jest.spyOn(seams, 'httpGet').mockImplementation((_https, _url, _options, callback) => {
      (callback as (value: unknown) => void)(response);
      process.nextTick(() => {
        // Two chunks of 768 KiB cross the 1 MiB envelope mid-stream.
        response.emit('data', Buffer.alloc(768 * 1024, 0x61));
        response.emit('data', Buffer.alloc(768 * 1024, 0x61));
        response.emit('end');
      });
      return request;
    });

    await expect(seams.getLatestRelease(60000)).rejects.toThrow('exceeded 1048576 bytes');
    expect(request.destroy).toHaveBeenCalledTimes(1);
  });

  test('rejects with the request error before the timeout fires', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    const request = new EventEmitter() as TestRequest;
    request.destroy = jest.fn();
    const requestError = Object.assign(new Error('connection refused'), { code: 'ECONNREFUSED' });
    jest.spyOn(seams, 'httpGet').mockImplementation(() => {
      process.nextTick(() => request.emit('error', requestError));
      return request;
    });

    await expect(seams.getLatestRelease(1000)).rejects.toBe(requestError);
    expect(request.destroy).not.toHaveBeenCalled();
  });

  test('omits GitHub bearer credentials when proxyStrictSSL is disabled', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    const response = makeResponse();
    const request = new EventEmitter() as TestRequest;
    request.destroy = jest.fn();
    process.env.GITHUB_TOKEN = 'test-token-should-not-leak';

    const vscode = require('vscode');
    vscode.workspace.getConfiguration.mockReturnValue({
      get: jest.fn((key: string, defaultValue?: unknown) => {
        if (key === 'channel') {
          return 'latest';
        }
        if (key === 'downloadBaseUrl') {
          return '';
        }
        if (key === 'proxyStrictSSL') {
          return false;
        }
        return defaultValue;
      }),
      update: jest.fn(),
    });

    let capturedOptions: { headers?: Record<string, string> } | undefined;
    jest.spyOn(seams, 'httpGet').mockImplementation((_https, _url, options, callback) => {
      capturedOptions = options as { headers?: Record<string, string> };
      (callback as (value: unknown) => void)(response);
      process.nextTick(() => {
        response.emit(
          'data',
          JSON.stringify([
            {
              tag_name: 'v1.2.3',
              prerelease: false,
              assets: [
                {
                  name: 'perllsp-1.2.3-x86_64-unknown-linux-gnu.tar.gz',
                  browser_download_url:
                    'https://example.invalid/perllsp-1.2.3-x86_64-unknown-linux-gnu.tar.gz',
                },
              ],
            },
          ]),
        );
        response.emit('end');
      });
      return request;
    });

    await seams.getLatestRelease(1000);
    expect(capturedOptions?.headers?.Authorization).toBeUndefined();
  });

  /**
   * The credential decision is named rather than inferred (#15493): the reason
   * the token was dropped reaches the log, and the token itself never does.
   */
  test('records why credentials were withheld without logging the token', async () => {
    // This control reads the log, so it needs its own channel rather than the
    // shared fixture's discarded one.
    const channel = makeOutputChannel();
    const localDownloader = new BinaryDownloader(
      makeContext(),
      channel,
    ) as unknown as TestDownloader;
    jest
      .spyOn(localDownloader as unknown as { getPlatformTarget: () => string }, 'getPlatformTarget')
      .mockReturnValue('x86_64-unknown-linux-gnu');
    const seams = localDownloader as unknown as DownloaderSeams;
    const response = makeResponse();
    const request = new EventEmitter() as TestRequest;
    request.destroy = jest.fn();
    process.env.GITHUB_TOKEN = 'test-token-should-not-leak';

    const vscode = require('vscode');
    vscode.workspace.getConfiguration.mockReturnValue({
      get: jest.fn((key: string, defaultValue?: unknown) => {
        if (key === 'channel') {
          return 'latest';
        }
        if (key === 'downloadBaseUrl') {
          return '';
        }
        if (key === 'proxyStrictSSL') {
          return false;
        }
        return defaultValue;
      }),
      update: jest.fn(),
    });

    jest.spyOn(seams, 'httpGet').mockImplementation((_https, _url, _options, callback) => {
      (callback as (value: unknown) => void)(response);
      process.nextTick(() => {
        response.emit(
          'data',
          JSON.stringify([
            {
              tag_name: 'v1.2.3',
              prerelease: false,
              assets: [
                {
                  name: 'perllsp-1.2.3-x86_64-unknown-linux-gnu.tar.gz',
                  browser_download_url:
                    'https://example.invalid/perllsp-1.2.3-x86_64-unknown-linux-gnu.tar.gz',
                },
              ],
            },
          ]),
        );
        response.emit('end');
      });
      return request;
    });

    await seams.getLatestRelease(1000);
    const logged = (channel.appendLine as unknown as jest.Mock).mock.calls
      .map((call) => String(call[0]))
      .join('\n');
    expect(logged).toMatch(/withheld/i);
    expect(logged).toMatch(/http\.proxyStrictSSL/);
    expect(logged).not.toContain('test-token-should-not-leak');
  });

  test('sends GitHub bearer credentials when certificate validation is on', async () => {
    const seams = downloader as unknown as DownloaderSeams;
    const response = makeResponse();
    const request = new EventEmitter() as TestRequest;
    request.destroy = jest.fn();
    process.env.GITHUB_TOKEN = 'test-token-should-be-sent';

    const vscode = require('vscode');
    vscode.workspace.getConfiguration.mockReturnValue({
      get: jest.fn((key: string, defaultValue?: unknown) => {
        if (key === 'channel') {
          return 'latest';
        }
        if (key === 'downloadBaseUrl') {
          return '';
        }
        if (key === 'proxyStrictSSL') {
          return true;
        }
        return defaultValue;
      }),
      update: jest.fn(),
    });

    let capturedOptions: { headers?: Record<string, string> } | undefined;
    jest.spyOn(seams, 'httpGet').mockImplementation((_https, _url, options, callback) => {
      capturedOptions = options as { headers?: Record<string, string> };
      (callback as (value: unknown) => void)(response);
      process.nextTick(() => {
        response.emit(
          'data',
          JSON.stringify([
            {
              tag_name: 'v1.2.3',
              prerelease: false,
              assets: [
                {
                  name: 'perllsp-1.2.3-x86_64-unknown-linux-gnu.tar.gz',
                  browser_download_url:
                    'https://example.invalid/perllsp-1.2.3-x86_64-unknown-linux-gnu.tar.gz',
                },
              ],
            },
          ]),
        );
        response.emit('end');
      });
      return request;
    });

    await seams.getLatestRelease(1000);
    expect(capturedOptions?.headers?.Authorization).toBe('Bearer test-token-should-be-sent');
  });
});

// ---------------------------------------------------------------------------
// GitHub credential policy (#15493)
// ---------------------------------------------------------------------------
describe('GitHub API credential policy', () => {
  isolateGitHubTokenEnv();

  const apiUrl = 'https://api.github.com/repos/EffortlessMetrics/perl-lsp/releases';

  test('attaches the credential to a GitHub API host over verified TLS', () => {
    expect(resolveGitHubAuthDisposition({ url: apiUrl, hasToken: true, strictTls: true })).toBe(
      'sent',
    );
  });

  test('withholds the credential when certificate validation is disabled', () => {
    expect(resolveGitHubAuthDisposition({ url: apiUrl, hasToken: true, strictTls: false })).toBe(
      'withheld_unverified_tls',
    );
  });

  test('reports the absent token separately from a transport refusal', () => {
    expect(resolveGitHubAuthDisposition({ url: apiUrl, hasToken: false, strictTls: true })).toBe(
      'no_token',
    );
    expect(resolveGitHubAuthDisposition({ url: apiUrl, hasToken: false, strictTls: false })).toBe(
      'no_token',
    );
  });

  test('never offers the credential to another host', () => {
    for (const url of [
      'https://api.github.com.evil.invalid/repos/x/y/releases',
      'https://objects.githubusercontent.com/release.tar.gz',
      'https://internal.invalid/releases',
      'http://api.github.com/repos/x/y/releases',
    ]) {
      expect(resolveGitHubAuthDisposition({ url, hasToken: true, strictTls: true })).toBe(
        'not_github_api_host',
      );
    }
  });

  test('reads either supported token variable', () => {
    expect(readGitHubToken()).toBeUndefined();

    process.env.GH_TOKEN = 'gh-token';
    expect(readGitHubToken()).toBe('gh-token');

    process.env.GITHUB_TOKEN = 'github-token';
    expect(readGitHubToken()).toBe('github-token');

    process.env.GITHUB_TOKEN = '';
    expect(readGitHubToken()).toBe('gh-token');
  });
});

// ---------------------------------------------------------------------------
// Asset name validation (path traversal prevention)
// ---------------------------------------------------------------------------
describe('asset name validation', () => {
  test('valid asset names pass the regex', () => {
    const validNames = [
      'perllsp-v0.12.0-x86_64-unknown-linux-gnu.tar.gz',
      'perllsp-v0.12.0-aarch64-apple-darwin.tar.gz',
      'perllsp-v0.12.0-x86_64-pc-windows-msvc.zip',
      'SHA256SUMS',
    ];
    const pattern = /^[a-zA-Z0-9_.-]+$/;
    for (const name of validNames) {
      expect(pattern.test(name) && !name.includes('..')).toBe(true);
    }
  });

  test('malicious asset names are rejected', () => {
    const maliciousNames = [
      '../../../etc/passwd',
      'perllsp/../../../etc/shadow',
      'perllsp; rm -rf /',
      'perllsp\x00.tar.gz',
      'perllsp$(whoami).tar.gz',
    ];
    const pattern = /^[a-zA-Z0-9_.-]+$/;
    for (const name of maliciousNames) {
      expect(pattern.test(name) && !name.includes('..')).toBe(false);
    }
  });
});

// ---------------------------------------------------------------------------
// Release asset candidate selection
// ---------------------------------------------------------------------------
describe('release asset candidate selection', () => {
  test('finds non-v Windows asset for v-prefixed release tag', () => {
    const assetName = 'perllsp-0.13.1-x86_64-pc-windows-msvc.zip';
    const found = findReleaseAssetName(
      [{ name: assetName }, { name: 'SHA256SUMS' }],
      'v0.13.1',
      'x86_64-pc-windows-msvc',
      '.zip',
    );

    expect(found).toBe(assetName);
  });

  test('finds non-v Linux asset for v-prefixed release tag', () => {
    const assetName = 'perllsp-0.13.1-x86_64-unknown-linux-gnu.tar.gz';
    const found = findReleaseAssetName(
      [{ name: assetName }, { name: 'SHA256SUMS' }],
      'v0.13.1',
      'x86_64-unknown-linux-gnu',
      '.tar.gz',
    );

    expect(found).toBe(assetName);
  });

  test('prefers release workflow non-v asset before v-prefixed alias', () => {
    const candidates = buildBinaryAssetCandidateNames('v0.13.1', 'x86_64-pc-windows-msvc', '.zip');

    expect(candidates[0]).toBe('perllsp-0.13.1-x86_64-pc-windows-msvc.zip');
    expect(candidates).toContain('perllsp-v0.13.1-x86_64-pc-windows-msvc.zip');
  });
});

// ---------------------------------------------------------------------------
// SHA256SUMS anchored digest lookup (#9839)
//
// A line only counts when the digest is a whole leading token and the file
// name field exactly equals the requested asset. Substring containment let a
// crafted filename that merely contained the requested name (or an embedded
// digest string) satisfy verification with an attacker-chosen digest.
// ---------------------------------------------------------------------------
describe('SHA256SUMS anchored digest lookup', () => {
  const GOOD_DIGEST = 'ab'.repeat(32);
  const EVIL_DIGEST = 'cd'.repeat(32);
  const ASSET_NAME = 'perllsp-0.13.1-x86_64-pc-windows-msvc.zip';

  test('rejects crafted decoy whose filename embeds a valid digest plus the requested suffix (#9839 falsifier)', () => {
    // Today's substring match resolves `evil.asset` to EVIL_DIGEST because the
    // decoy filename contains it; the embedded "valid" digest makes the craft
    // look genuine at a glance.
    const sums = `${EVIL_DIGEST}  xx${GOOD_DIGEST}evil.asset\n`;

    expect(lookupSha256SumsDigest(sums, 'evil.asset')).toEqual({ status: 'absent' });
  });

  test('decoy line containing the asset name as a substring cannot shadow the real entry', () => {
    const sums = [
      `${EVIL_DIGEST}  prefix-${ASSET_NAME}.bak`,
      `${GOOD_DIGEST}  ${ASSET_NAME}`,
      '',
      '',
    ].join('\n');

    expect(lookupSha256SumsDigest(sums, ASSET_NAME)).toEqual({
      status: 'found',
      digest: GOOD_DIGEST,
    });
  });

  test('resolves genuine sha256sum entries across binary modes, tabs, and CRLF', () => {
    const binaryMarker = `${GOOD_DIGEST} *${ASSET_NAME}\n`;
    expect(lookupSha256SumsDigest(binaryMarker, ASSET_NAME)).toEqual({
      status: 'found',
      digest: GOOD_DIGEST,
    });

    const tabSeparated = `${GOOD_DIGEST}\t${ASSET_NAME}\n`;
    expect(lookupSha256SumsDigest(tabSeparated, ASSET_NAME)).toEqual({
      status: 'found',
      digest: GOOD_DIGEST,
    });

    const amongOthers = [
      `${'11'.repeat(32)}  unrelated.tar.gz`,
      `${GOOD_DIGEST}  ${ASSET_NAME}`,
      `${'22'.repeat(32)}  another.zip`,
      '',
    ].join('\n');
    expect(lookupSha256SumsDigest(amongOthers, ASSET_NAME)).toEqual({
      status: 'found',
      digest: GOOD_DIGEST,
    });
  });

  test('rejects uppercase digest characters as non-canonical', () => {
    const uppercaseDigest = GOOD_DIGEST.toUpperCase();
    const sums = `${uppercaseDigest}  ${ASSET_NAME}\r\n`;

    expect(lookupSha256SumsDigest(sums, ASSET_NAME)).toEqual({ status: 'malformed' });
  });

  test('fails closed on malformed lines even when they mention the asset name', () => {
    const malformedEntries = [
      // Digest one character short.
      `${GOOD_DIGEST.slice(0, 63)}  ${ASSET_NAME}`,
      // Digest one character long.
      `${GOOD_DIGEST}a  ${ASSET_NAME}`,
      // Non-hex character inside the digest token.
      `${GOOD_DIGEST.slice(0, 31) + 'g' + GOOD_DIGEST.slice(32)}  ${ASSET_NAME}`,
    ];

    for (const sums of malformedEntries) {
      expect(lookupSha256SumsDigest(`${sums}\n`, ASSET_NAME)).toEqual({ status: 'malformed' });
    }

    const ignoredCases = [
      // Digest glued to the filename without a separator.
      `${GOOD_DIGEST}${ASSET_NAME}`,
      // Reversed (BSD-style) ordering is not sha256sum format.
      `${ASSET_NAME}  ${GOOD_DIGEST}`,
      // Indented entry never comes from sha256sum output.
      `  ${GOOD_DIGEST}  ${ASSET_NAME}`,
      // Prose mentioning the asset carries no digest token.
      `checksum for ${ASSET_NAME} pending`,
      // Empty manifest.
      '',
      // Comment-style line.
      `# ${GOOD_DIGEST}  ${ASSET_NAME}`,
    ];

    for (const sums of ignoredCases) {
      expect(lookupSha256SumsDigest(`${sums}\n`, ASSET_NAME)).toEqual({ status: 'absent' });
    }
  });

  test('duplicate entries are conflicting and fail closed, even when they agree', () => {
    const conflicting = [`${GOOD_DIGEST}  ${ASSET_NAME}`, `${EVIL_DIGEST}  ${ASSET_NAME}`, ''].join(
      '\n',
    );
    expect(lookupSha256SumsDigest(conflicting, ASSET_NAME)).toEqual({ status: 'conflicting' });

    const agreeing = [`${GOOD_DIGEST}  ${ASSET_NAME}`, `${GOOD_DIGEST}  ${ASSET_NAME}`, ''].join(
      '\n',
    );
    expect(lookupSha256SumsDigest(agreeing, ASSET_NAME)).toEqual({ status: 'conflicting' });

    const validAndMalformed = [
      `${GOOD_DIGEST}  ${ASSET_NAME}`,
      `${GOOD_DIGEST.slice(0, 63)}  ${ASSET_NAME}`,
      '',
    ].join('\n');
    expect(lookupSha256SumsDigest(validAndMalformed, ASSET_NAME)).toEqual({
      status: 'conflicting',
    });
  });
});

// ---------------------------------------------------------------------------
// musl detection
// ---------------------------------------------------------------------------
describe('BinaryDownloader.detectMusl', () => {
  test('detectMusl returns a boolean', () => {
    const downloader = new BinaryDownloader(
      makeContext(),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    const result = downloader.detectMusl();
    expect(typeof result).toBe('boolean');
  });
});

// ---------------------------------------------------------------------------
// parseLocalVersion — pure function
// ---------------------------------------------------------------------------
describe('parseLocalVersion', () => {
  test('extracts version from standard --version output', () => {
    const out = 'perllsp 0.12.0\nGit tag: v0.12.0\nPerl Language Server using perl-parser v3\n';
    expect(parseLocalVersion(out)).toBe('0.12.0');
  });

  test('returns null on unexpected format', () => {
    expect(parseLocalVersion('something else entirely')).toBeNull();
  });

  test('handles trailing whitespace on first line', () => {
    expect(parseLocalVersion('perllsp 0.12.1  \n')).toBe('0.12.1');
  });

  test('returns null on empty string', () => {
    expect(parseLocalVersion('')).toBeNull();
  });

  test('handles single-line output with no newline', () => {
    expect(parseLocalVersion('perllsp 0.13.0')).toBe('0.13.0');
  });

  test('handles Windows CRLF line endings', () => {
    // On Windows, execFile stdout may use \r\n; trim() strips the \r from the first line.
    const out = 'perllsp 0.12.0\r\nGit tag: v0.12.0\r\n';
    expect(parseLocalVersion(out)).toBe('0.12.0');
  });
});

// ---------------------------------------------------------------------------
// compareVersions — pure function
// ---------------------------------------------------------------------------
describe('compareVersions', () => {
  test('equal versions return 0', () => {
    expect(compareVersions('0.12.0', '0.12.0')).toBe(0);
  });

  test('v-prefix on remote is stripped', () => {
    expect(compareVersions('0.12.0', 'v0.12.0')).toBe(0);
  });

  test('v-prefix on local is stripped', () => {
    expect(compareVersions('v0.12.0', '0.12.0')).toBe(0);
  });

  test('patch bump: local older returns -1', () => {
    expect(compareVersions('0.12.0', '0.12.1')).toBe(-1);
  });

  test('minor bump with larger number not fooled by lexicographic compare', () => {
    // lexicographic "9" > "10" — numeric must return -1
    expect(compareVersions('0.9.0', '0.10.0')).toBe(-1);
  });

  test('local ahead of remote returns 1', () => {
    expect(compareVersions('0.13.0', '0.12.0')).toBe(1);
  });

  test('major bump detected correctly', () => {
    expect(compareVersions('0.12.0', '1.0.0')).toBe(-1);
  });

  test('patch downgrade returns 1', () => {
    expect(compareVersions('0.12.1', '0.12.0')).toBe(1);
  });

  test('malformed local version (NaN components) returns 0 — no spurious notification', () => {
    // If parseInt produces NaN, NaN < x and NaN > x are both false,
    // so the loop exits unchanged and the function returns 0 (treat as equal).
    // This prevents a malformed binary stdout from triggering a spurious update prompt.
    expect(compareVersions('not-a-version', '0.12.0')).toBe(0);
  });

  test('malformed remote version (NaN components) returns 0 — no spurious notification', () => {
    expect(compareVersions('0.12.0', 'not-a-version')).toBe(0);
  });

  test('pre-release suffix is ignored by parseInt — treats 0.12.0-rc1 same as 0.12.0', () => {
    // parseInt('0-rc1', 10) === 0, so patch component is 0 for both sides.
    // Document this known limitation: rc builds are treated as equal to their release.
    expect(compareVersions('0.12.0-rc1', '0.12.0')).toBe(0);
  });
});

// ---------------------------------------------------------------------------
// checkForUpdateSilent — integration of version check + notification
// ---------------------------------------------------------------------------
describe('checkForUpdateSilent', () => {
  // Build a full context mock that includes globalState storage.
  function makeFullContext(storagePath?: string): FullTestContext {
    const dir = storagePath ?? fs.mkdtempSync(path.join(os.tmpdir(), 'dl-full-'));
    const store = new Map<string, unknown>();
    return {
      globalStorageUri: { fsPath: dir } as vscode.Uri,
      extensionPath: dir,
      subscriptions: [],
      globalState: {
        get: jest.fn((key: string, defaultValue?: unknown) =>
          store.has(key) ? store.get(key) : defaultValue,
        ),
        update: jest.fn((key: string, value: unknown) => {
          store.set(key, value);
          return Promise.resolve();
        }),
        setKeysForSync: jest.fn(),
        _store: store,
      },
    } as unknown as FullTestContext;
  }

  let ctx: FullTestContext;
  let outputChannel: vscode.OutputChannel;
  let downloader: TestDownloader;
  let tmpBinary: string;

  beforeEach(() => {
    // Reset all mocks so call counts don't bleed between tests.
    jest.clearAllMocks();

    ctx = makeFullContext();
    outputChannel = {
      appendLine: jest.fn(),
      show: jest.fn(),
      dispose: jest.fn(),
    } as unknown as vscode.OutputChannel;
    downloader = new BinaryDownloader(ctx, outputChannel) as unknown as TestDownloader;

    // Place a stub binary in the expected auto-download location so
    // fs.existsSync passes.
    const binaryName = process.platform === 'win32' ? 'perllsp.exe' : 'perllsp';
    const binDir = hostNamespaceDir(ctx.globalStorageUri.fsPath);
    fs.mkdirSync(binDir, { recursive: true });
    tmpBinary = path.join(binDir, binaryName);
    fs.writeFileSync(tmpBinary, '#!/bin/sh\necho "perllsp 0.12.0"');
  });

  afterEach(() => {
    // Clean up temp storage directory
    try {
      fs.rmSync(ctx.globalStorageUri.fsPath, { recursive: true, force: true });
    } catch {
      // ignore
    }
    jest.restoreAllMocks();
  });

  // Helper: configure getConfiguration mock to return specific values.
  function mockConfig(overrides: Record<string, unknown>): void {
    const vscode = require('vscode');
    vscode.workspace.getConfiguration.mockReturnValue({
      get: jest.fn((key: string, defaultValue?: unknown) => {
        if (key in overrides) return overrides[key];
        return defaultValue;
      }),
      update: jest.fn(),
    });
  }

  test('no-ops when channel is "tag" (user pinned a version)', async () => {
    mockConfig({ channel: 'tag' });
    const getLatestSpy = jest.spyOn(downloader, 'getLatestRelease');

    await downloader.checkForUpdateSilent();

    expect(getLatestSpy).not.toHaveBeenCalled();
  });

  test('no-ops when serverPath is user-configured', async () => {
    mockConfig({ channel: 'latest', serverPath: '/custom/perllsp' });
    const getLatestSpy = jest.spyOn(downloader, 'getLatestRelease');

    await downloader.checkForUpdateSilent();

    expect(getLatestSpy).not.toHaveBeenCalled();
  });

  test('no-ops when updateCheckInterval is 0 (disabled)', async () => {
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 0 });
    const getLatestSpy = jest.spyOn(downloader, 'getLatestRelease');

    await downloader.checkForUpdateSilent();

    expect(getLatestSpy).not.toHaveBeenCalled();
  });

  test('no-ops when updateCheckInterval is negative (treated as disabled)', async () => {
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: -1 });
    const getLatestSpy = jest.spyOn(downloader, 'getLatestRelease');

    await downloader.checkForUpdateSilent();

    expect(getLatestSpy).not.toHaveBeenCalled();
  });

  test('no-ops when the interval has not elapsed', async () => {
    // Set lastUpdateCheck to "just now" so elapsed < interval
    ctx.globalState._store.set('perl-lsp.lastUpdateCheck', Date.now());
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24 });
    const getLatestSpy = jest.spyOn(downloader, 'getLatestRelease');

    await downloader.checkForUpdateSilent();

    expect(getLatestSpy).not.toHaveBeenCalled();
  });

  test('no-ops when versions are equal — no notification shown', async () => {
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24 });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.12.0',
      assets: [],
    });
    const vscode = require('vscode');
    vscode.window.showInformationMessage.mockResolvedValue(undefined);

    await downloader.checkForUpdateSilent();

    expect(vscode.window.showInformationMessage).not.toHaveBeenCalled();
  });

  test('no-ops when local version is ahead — no notification shown', async () => {
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24 });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.13.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.12.0',
      assets: [],
    });
    const vscode = require('vscode');
    vscode.window.showInformationMessage.mockResolvedValue(undefined);

    await downloader.checkForUpdateSilent();

    expect(vscode.window.showInformationMessage).not.toHaveBeenCalled();
  });

  test('shows notification when remote version is newer', async () => {
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24, autoUpdate: false });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.13.0',
      assets: [],
    });
    const vscode = require('vscode');
    vscode.window.showInformationMessage.mockResolvedValue(undefined);

    await downloader.checkForUpdateSilent();

    expect(vscode.window.showInformationMessage).toHaveBeenCalledWith(
      expect.stringContaining('0.13.0'),
      'Update',
      'Dismiss',
      "Don't ask again",
    );
  });

  test('notification message contains installed version', async () => {
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24, autoUpdate: false });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.13.0',
      assets: [],
    });
    const vscode = require('vscode');
    vscode.window.showInformationMessage.mockResolvedValue(undefined);

    await downloader.checkForUpdateSilent();

    expect(vscode.window.showInformationMessage).toHaveBeenCalledWith(
      expect.stringContaining('0.12.0'),
      expect.anything(),
      expect.anything(),
      expect.anything(),
    );
  });

  test('"Don\'t ask again" records the compatibility-scoped prompt-suppression key without touching updateCheckInterval', async () => {
    // #16536: suppression used to write updateCheckInterval: 0 globally, which
    // also disabled interval checks and any later perl-lsp.autoUpdate=true.
    // It must suppress only the prompt.
    //
    // #16803: the row must also be compatibility-scoped. One unscoped
    // `globalState` object is shared by every host (Remote-SSH, WSL, roaming
    // profiles), so an unscoped suppression row silences a different target's
    // prompt — the same defect #9847 fixed for the cadence timestamp.
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24, autoUpdate: false });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.13.0',
      assets: [],
    });
    const vscode = require('vscode');
    vscode.window.showInformationMessage.mockResolvedValue("Don't ask again");

    await downloader.checkForUpdateSilent();

    const scopedKey = managedUpdateCheckStateKey(HOST_COMPATIBILITY_KEY)!;
    const scopedPromptKey = managedUpdatePromptSuppressionStateKey(HOST_COMPATIBILITY_KEY)!;
    expect(ctx.globalState.update).toHaveBeenCalledWith(scopedPromptKey, true);
    expect(ctx.globalState._store.get(scopedPromptKey)).toBe(true);
    // The unscoped row is a read-only migration seed and is never written, so
    // it cannot remain a competing current authority.
    expect(ctx.globalState._store.get(UPDATE_PROMPT_SUPPRESSION_STATE_KEY)).toBeUndefined();
    // The configuration surface is never written by the prompt.
    const configMock = vscode.workspace.getConfiguration.mock.results.at(-1)!.value;
    expect(configMock.update).not.toHaveBeenCalled();
    // And the scoped update-check timestamp still advances.
    expect(ctx.globalState._store.get(scopedKey)).toEqual(expect.any(Number));
  });

  test('a scoped suppression for one host does not silence a different host target (#16803)', async () => {
    // #9847's defect class, still live for the prompt row: the suppression is
    // attributed to one compatibility key, so a second target sharing the same
    // global state object must still be offered the update.
    //
    // The suppressed key must be genuinely foreign to *this* host, or on a
    // Linux runner the "foreign" key is the host's own and the test passes for
    // the wrong reason.
    const foreignHostKey = HOST_COMPATIBILITY_KEY.endsWith('-musl')
      ? 'x86_64-unknown-linux-gnu'
      : 'x86_64-unknown-linux-musl';
    expect(foreignHostKey).not.toBe(HOST_COMPATIBILITY_KEY);
    ctx.globalState._store.set(managedUpdatePromptSuppressionStateKey(foreignHostKey)!, true);
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24, autoUpdate: false });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.13.0',
      assets: [],
    });
    const vscode = require('vscode');
    vscode.window.showInformationMessage.mockResolvedValue(undefined);

    await downloader.checkForUpdateSilent();

    // This host is not the one that was suppressed, so the prompt still runs.
    expect(vscode.window.showInformationMessage).toHaveBeenCalledWith(
      expect.stringContaining('0.13.0 is available'),
      'Update',
      'Dismiss',
      "Don't ask again",
    );
  });

  test('a suppressed prompt still lets interval checks run — but shows no prompt (#16536)', async () => {
    ctx.globalState._store.set(UPDATE_PROMPT_SUPPRESSION_STATE_KEY, true);
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24, autoUpdate: false });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    const getLatestSpy = jest
      .spyOn(downloader, 'getLatestRelease')
      .mockResolvedValue({ tag_name: 'v0.13.0', assets: [] });
    const vscode = require('vscode');

    await downloader.checkForUpdateSilent();

    // The check itself still happens; only the notification is suppressed.
    expect(getLatestSpy).toHaveBeenCalled();
    expect(vscode.window.showInformationMessage).not.toHaveBeenCalled();
    expect(outputChannel.appendLine).toHaveBeenCalledWith(
      expect.stringContaining('prompts are suppressed'),
    );
  });

  test('a suppressed prompt does not disable autoUpdate (#16536)', async () => {
    ctx.globalState._store.set(UPDATE_PROMPT_SUPPRESSION_STATE_KEY, true);
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24, autoUpdate: true });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.13.0',
      assets: [],
    });
    const ensureSpy = jest.spyOn(downloader, 'ensureBinary').mockResolvedValue('/path/to/perllsp');
    const vscode = require('vscode');

    await downloader.checkForUpdateSilent();

    // Suppression only governs the availability prompt: the automatic install
    // still runs (with its update progress label) and reports the staged
    // binary through the #16531 reload confirmation, not the offer prompt.
    expect(ensureSpy).toHaveBeenCalledWith(true, 'Updating Perl Language Server');
    expect(vscode.window.showInformationMessage).toHaveBeenCalledWith(
      'perllsp 0.12.0 downloaded. Reload the window to switch to it.',
      'Reload Window',
    );
  });

  test('a manual check disabled mid-flight still offers the update (#16803)', async () => {
    // The decision ran with autoUpdate on, then the user disabled it while
    // the version reads were in flight. The re-read must not demote this
    // manual check to a log-only suppression: a manual check owes the user
    // an offer even when prompts are suppressed.
    ctx.globalState._store.set(UPDATE_PROMPT_SUPPRESSION_STATE_KEY, true);
    const vscode = require('vscode');
    let autoUpdateReads = 0;
    vscode.workspace.getConfiguration.mockImplementation(() => ({
      get: jest.fn((key: string, defaultValue?: unknown) => {
        if (key === 'autoUpdate') {
          autoUpdateReads += 1;
          return autoUpdateReads === 1;
        }
        const overrides: Record<string, unknown> = {
          channel: 'latest',
          serverPath: '',
          updateCheckInterval: 24,
        };
        if (key in overrides) return overrides[key];
        return defaultValue;
      }),
      update: jest.fn(),
    }));
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.13.0',
      assets: [],
    });
    vscode.window.showInformationMessage.mockResolvedValue('Dismiss');

    await downloader.checkForUpdateSilent(true);

    expect(vscode.window.showInformationMessage).toHaveBeenCalledWith(
      expect.stringContaining('0.13.0 is available'),
      'Update',
      'Dismiss',
      "Don't ask again",
    );
  });

  test('silent failure — logs error but shows no notification on network error', async () => {
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24 });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    jest.spyOn(downloader, 'getLatestRelease').mockRejectedValue(new Error('ETIMEDOUT'));
    const vscode = require('vscode');
    vscode.window.showInformationMessage.mockResolvedValue(undefined);

    await downloader.checkForUpdateSilent();

    expect(vscode.window.showInformationMessage).not.toHaveBeenCalled();
    expect(outputChannel.appendLine).toHaveBeenCalledWith(
      expect.stringContaining('[update-check]'),
    );
  });

  test('silent failure — logs error but shows no notification when getLocalVersion returns null', async () => {
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24 });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue(null);
    const getLatestSpy = jest.spyOn(downloader, 'getLatestRelease');
    const vscode = require('vscode');
    vscode.window.showInformationMessage.mockResolvedValue(undefined);

    await downloader.checkForUpdateSilent();

    // getLatestRelease should NOT be called if local version cannot be read
    expect(getLatestSpy).not.toHaveBeenCalled();
    expect(vscode.window.showInformationMessage).not.toHaveBeenCalled();
  });

  test("records the update-check timestamp under this target's scoped key", async () => {
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24 });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.12.0',
      assets: [],
    });

    const scopedKey = managedUpdateCheckStateKey(HOST_COMPATIBILITY_KEY)!;
    const before = Date.now();
    await downloader.checkForUpdateSilent();
    const after = Date.now();

    expect(ctx.globalState.update).toHaveBeenCalledWith(scopedKey, expect.any(Number));
    const recorded = ctx.globalState._store.get(scopedKey) as number;
    expect(recorded).toBeGreaterThanOrEqual(before);
    expect(recorded).toBeLessThanOrEqual(after);
    // The unscoped pre-#9847 key must not be advanced: it is shared by every
    // compatibility target sitting in one global state object.
    expect(ctx.globalState._store.get('perl-lsp.lastUpdateCheck')).toBeUndefined();
  });

  test("a foreign target's recent check does not suppress this target's check", async () => {
    // A sibling host — same global state, different compatibility key — checked
    // for updates a moment ago. That must not silence this host (#9847).
    const foreignKey = managedUpdateCheckStateKey(
      HOST_COMPATIBILITY_KEY.endsWith('-musl')
        ? 'x86_64-unknown-linux-gnu'
        : 'x86_64-unknown-linux-musl',
    )!;
    ctx.globalState._store.set(foreignKey, Date.now());
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24 });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    const getLatestSpy = jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.12.0',
      assets: [],
    });

    await downloader.checkForUpdateSilent();

    expect(getLatestSpy).toHaveBeenCalled();
  });

  test('the unscoped pre-#9847 timestamp still suppresses an immediate check', async () => {
    // Upgrading the extension must not force every installed host to check at
    // once; the legacy value seeds this target's first scoped decision.
    ctx.globalState._store.set('perl-lsp.lastUpdateCheck', Date.now());
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24 });
    const getLatestSpy = jest.spyOn(downloader, 'getLatestRelease');

    await downloader.checkForUpdateSilent();

    expect(getLatestSpy).not.toHaveBeenCalled();
  });

  test('strips "v" prefix from remote tag_name before comparison', async () => {
    // Remote tag is "v0.12.0"; local is "0.12.0" — should be treated as equal.
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24 });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.12.0',
      assets: [],
    });
    const vscode = require('vscode');
    vscode.window.showInformationMessage.mockResolvedValue(undefined);

    await downloader.checkForUpdateSilent();

    // Must NOT show notification — they are equal after normalization
    expect(vscode.window.showInformationMessage).not.toHaveBeenCalled();
  });

  test('autoUpdate=true installs, then confirms the staged update with a reload prompt (#16531)', async () => {
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24, autoUpdate: true });
    jest
      .spyOn(downloader, 'getLocalVersion')
      .mockResolvedValueOnce('0.12.0')
      .mockResolvedValue('0.13.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.13.0',
      assets: [],
    });
    const ensureSpy = jest.spyOn(downloader, 'ensureBinary').mockResolvedValue('/path/to/perllsp');
    const vscode = require('vscode');

    await downloader.checkForUpdateSilent();

    // The availability prompt is skipped, but the install is not silent: the
    // user is told what was staged and how to switch to it.
    expect(ensureSpy).toHaveBeenCalledWith(true, 'Updating Perl Language Server');
    expect(vscode.window.showInformationMessage).toHaveBeenCalledWith(
      'perllsp 0.13.0 downloaded. Reload the window to switch to it.',
      'Reload Window',
    );
  });

  test('a failed update install does not claim an update was downloaded (#16531)', async () => {
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24, autoUpdate: true });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.13.0',
      assets: [],
    });
    jest.spyOn(downloader, 'ensureBinary').mockResolvedValue(null);
    const vscode = require('vscode');

    await downloader.checkForUpdateSilent();

    // The failure banner is runEnsureBinary's own error surface; the success
    // confirmation must not fire for a null install.
    expect(vscode.window.showInformationMessage).not.toHaveBeenCalled();
  });

  test('choosing "Reload Window" reloads the window to switch to the staged binary (#16531)', async () => {
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24, autoUpdate: true });
    jest
      .spyOn(downloader, 'getLocalVersion')
      .mockResolvedValueOnce('0.12.0')
      .mockResolvedValue('0.13.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.13.0',
      assets: [],
    });
    jest.spyOn(downloader, 'ensureBinary').mockResolvedValue('/path/to/perllsp');
    const vscode = require('vscode');
    vscode.window.showInformationMessage.mockResolvedValue('Reload Window');

    await downloader.checkForUpdateSilent();
    // Let the message's button handler settle.
    await new Promise((resolve) => setImmediate(resolve));

    expect(vscode.commands.executeCommand).toHaveBeenCalledWith('workbench.action.reloadWindow');
  });

  test('"Update" button click installs, then confirms the staged update with a reload prompt (#16531)', async () => {
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24, autoUpdate: false });
    jest
      .spyOn(downloader, 'getLocalVersion')
      .mockResolvedValueOnce('0.12.0')
      .mockResolvedValue('0.13.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.13.0',
      assets: [],
    });
    const ensureSpy = jest.spyOn(downloader, 'ensureBinary').mockResolvedValue('/path/to/perllsp');
    const vscode = require('vscode');
    vscode.window.showInformationMessage.mockResolvedValue('Update');

    await downloader.checkForUpdateSilent();

    expect(ensureSpy).toHaveBeenCalledWith(true, 'Updating Perl Language Server');
    expect(vscode.window.showInformationMessage).toHaveBeenCalledWith(
      'perllsp 0.13.0 downloaded. Reload the window to switch to it.',
      'Reload Window',
    );
  });

  test('dismissing an available update leaves selection and reload untouched', async () => {
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24, autoUpdate: false });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.13.0',
      assets: [],
    });
    const ensureSpy = jest.spyOn(downloader, 'ensureBinary');
    const vscode = require('vscode');
    vscode.window.showInformationMessage.mockResolvedValue('Dismiss');

    await downloader.checkForUpdateSilent();

    expect(ensureSpy).not.toHaveBeenCalled();
    expect(vscode.window.showInformationMessage).toHaveBeenCalledTimes(1);
    expect(vscode.commands.executeCommand).not.toHaveBeenCalledWith(
      'workbench.action.reloadWindow',
    );
  });

  test('confirmation names the installed binary when release metadata changes after the offer', async () => {
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24, autoUpdate: false });
    jest
      .spyOn(downloader, 'getLocalVersion')
      .mockResolvedValueOnce('0.12.0')
      .mockResolvedValue('0.14.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.13.0',
      assets: [],
    });
    jest.spyOn(downloader, 'ensureBinary').mockResolvedValue('/managed/v0.14.0/perllsp');
    const vscode = require('vscode');
    vscode.window.showInformationMessage.mockResolvedValueOnce('Update');

    await downloader.checkForUpdateSilent();

    expect(vscode.window.showInformationMessage).toHaveBeenCalledWith(
      'perllsp 0.13.0 is available (installed: 0.12.0)',
      'Update',
      'Dismiss',
      "Don't ask again",
    );
    expect(vscode.window.showInformationMessage).toHaveBeenCalledWith(
      'perllsp 0.14.0 downloaded. Reload the window to switch to it.',
      'Reload Window',
    );
  });

  test('an unreadable installed version cannot produce a versioned reload promise', async () => {
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24, autoUpdate: true });
    jest
      .spyOn(downloader, 'getLocalVersion')
      .mockResolvedValueOnce('0.12.0')
      .mockResolvedValue(null);
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.13.0',
      assets: [],
    });
    jest.spyOn(downloader, 'ensureBinary').mockResolvedValue('/managed/v0.13.0/perllsp');
    const vscode = require('vscode');

    await downloader.checkForUpdateSilent();

    expect(vscode.window.showInformationMessage).not.toHaveBeenCalled();
    expect(vscode.window.showWarningMessage).toHaveBeenCalledWith(
      expect.stringContaining('installed version could not be verified'),
      'View Logs',
    );
  });

  // #16530: the manual command used to reset only the legacy unscoped state
  // key while the interval guard reads the compatibility-scoped key, so a
  // recent background check silently no-op'd the command. The forced path
  // bypasses the interval guards entirely.
  test('forced check bypasses the interval guard even with a fresh scoped timestamp', async () => {
    const scopedKey = managedUpdateCheckStateKey(HOST_COMPATIBILITY_KEY)!;
    ctx.globalState._store.set(scopedKey, Date.now());
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24 });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    const getLatestSpy = jest
      .spyOn(downloader, 'getLatestRelease')
      .mockResolvedValue({ tag_name: 'v0.12.0', assets: [] });

    await downloader.checkForUpdateSilent(true);

    expect(getLatestSpy).toHaveBeenCalled();
  });

  test('forced check bypasses the legacy unscoped timestamp seed too', async () => {
    ctx.globalState._store.set('perl-lsp.lastUpdateCheck', Date.now());
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24 });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    const getLatestSpy = jest
      .spyOn(downloader, 'getLatestRelease')
      .mockResolvedValue({ tag_name: 'v0.12.0', assets: [] });

    await downloader.checkForUpdateSilent(true);

    expect(getLatestSpy).toHaveBeenCalled();
  });

  test('forced check reports "You are up to date" when nothing newer exists', async () => {
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24 });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.12.0',
      assets: [],
    });
    const vscode = require('vscode');
    vscode.window.showInformationMessage.mockResolvedValue(undefined);

    await downloader.checkForUpdateSilent(true);

    expect(vscode.window.showInformationMessage).toHaveBeenCalledWith(
      'You are up to date (0.12.0).',
    );
  });

  test('failed forced release fetch reports failure without delaying background checks', async () => {
    const scopedKey = managedUpdateCheckStateKey(HOST_COMPATIBILITY_KEY)!;
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24 });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    jest.spyOn(downloader, 'getLatestRelease').mockRejectedValue(new Error('offline'));
    const vscode = require('vscode');
    vscode.window.showWarningMessage.mockResolvedValue(undefined);

    await downloader.checkForUpdateSilent(true);

    expect(ctx.globalState._store.has(scopedKey)).toBe(false);
    expect(vscode.window.showWarningMessage).toHaveBeenCalledWith(
      expect.stringContaining('failed'),
      'View Logs',
    );
  });

  test.each([
    ['configured server path', { serverPath: '/custom/perllsp' }, 'serverPath'],
    ['missing managed binary', { serverPath: '' }, 'missing'],
  ])('forced check explains %s instead of silently returning', async (_label, config, reason) => {
    mockConfig(config);
    if (reason === 'missing') fs.rmSync(tmpBinary);
    const vscode = require('vscode');

    await downloader.checkForUpdateSilent(true);

    const notices = [
      ...vscode.window.showInformationMessage.mock.calls,
      ...vscode.window.showWarningMessage.mock.calls,
    ];
    expect(
      notices.some((call: unknown[]) => typeof call[0] === 'string' && call[0].includes(reason)),
    ).toBe(true);
  });

  test('background check stays silent when up to date even after a forced check ran', async () => {
    // The no-prompt contract of the background path is unchanged by the
    // forced reporting above.
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24 });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.12.0',
      assets: [],
    });
    const vscode = require('vscode');
    vscode.window.showInformationMessage.mockResolvedValue(undefined);

    await downloader.checkForUpdateSilent();

    expect(vscode.window.showInformationMessage).not.toHaveBeenCalled();
  });

  test('forced check explains that checks are disabled while channel is pinned to tag', async () => {
    mockConfig({ channel: 'tag', versionTag: 'v0.12.0' });
    const getLatestSpy = jest.spyOn(downloader, 'getLatestRelease');
    const vscode = require('vscode');
    vscode.window.showInformationMessage.mockResolvedValue(undefined);

    await downloader.checkForUpdateSilent(true);

    expect(vscode.window.showInformationMessage).toHaveBeenCalledWith(
      expect.stringContaining('tag'),
    );
    expect(vscode.window.showInformationMessage).toHaveBeenCalledWith(
      expect.stringContaining('v0.12.0'),
    );
    expect(getLatestSpy).not.toHaveBeenCalled();
  });

  test('background path with channel pinned to tag stays silent', async () => {
    mockConfig({ channel: 'tag', versionTag: 'v0.12.0' });
    const getLatestSpy = jest.spyOn(downloader, 'getLatestRelease');
    const vscode = require('vscode');
    vscode.window.showInformationMessage.mockResolvedValue(undefined);

    await downloader.checkForUpdateSilent();

    expect(getLatestSpy).not.toHaveBeenCalled();
    expect(vscode.window.showInformationMessage).not.toHaveBeenCalled();
  });

  test('forced check offers the update prompt even when prompts were suppressed', async () => {
    // The manual command is explicit intent: "Don't ask again" governs
    // automatic prompts, not a check the user just requested.
    ctx.globalState._store.set(UPDATE_PROMPT_SUPPRESSION_STATE_KEY, true);
    mockConfig({ channel: 'latest', serverPath: '', updateCheckInterval: 24, autoUpdate: false });
    jest.spyOn(downloader, 'getLocalVersion').mockResolvedValue('0.12.0');
    jest.spyOn(downloader, 'getLatestRelease').mockResolvedValue({
      tag_name: 'v0.13.0',
      assets: [],
    });
    const vscode = require('vscode');
    vscode.window.showInformationMessage.mockResolvedValue(undefined);

    await downloader.checkForUpdateSilent(true);

    expect(vscode.window.showInformationMessage).toHaveBeenCalledWith(
      expect.stringContaining('0.13.0'),
      'Update',
      'Dismiss',
      "Don't ask again",
    );
  });
});

// ---------------------------------------------------------------------------
// Update install progress labeling (#16531)
// ---------------------------------------------------------------------------
describe('update install progress labeling', () => {
  afterEach(() => {
    jest.restoreAllMocks();
  });

  function makeDownloader(): { downloader: TestDownloader; cleanup: () => void } {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'dl-progress-'));
    const downloader = new BinaryDownloader(
      makeContext(dir),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    return { downloader, cleanup: () => fs.rmSync(dir, { recursive: true, force: true }) };
  }

  test('an update install labels the progress as updating, not first-run downloading', async () => {
    const { downloader, cleanup } = makeDownloader();
    try {
      const progressSpy = jest
        .spyOn(downloader, 'downloadWithProgress')
        .mockResolvedValue('/path/to/perllsp');

      await downloader.ensureBinary(true, 'Updating Perl Language Server');

      expect(progressSpy.mock.calls).toEqual([['Updating Perl Language Server', true, null]]);
    } finally {
      cleanup();
    }
  });

  test('a first-run download keeps the established progress label', async () => {
    const { downloader, cleanup } = makeDownloader();
    try {
      const progressSpy = jest
        .spyOn(downloader, 'downloadWithProgress')
        .mockResolvedValue('/path/to/perllsp');

      await downloader.ensureBinary(false);

      expect(progressSpy.mock.calls).toEqual([['Downloading Perl Language Server', false, null]]);
    } finally {
      cleanup();
    }
  });
});

// ---------------------------------------------------------------------------
// A download is selected only after its server passes the health check (#19858)
// ---------------------------------------------------------------------------
// The fake servers are shell scripts, which Windows cannot run as perllsp.exe.
const describeOnPosix = process.platform === 'win32' ? describe.skip : describe;
describeOnPosix('Managed install health check', () => {
  const HEALTHY = '#!/bin/sh\necho "ok 1.0.0"\n';
  const BROKEN = 'this is not a program';
  let root: string;
  let downloader: TestDownloader;
  let offered: string;

  beforeEach(() => {
    __resetManagedInstallSingleflightForTesting();
    root = fs.mkdtempSync(path.join(os.tmpdir(), 'dl-health-'));
    downloader = newWindow();
    // A mock without an answer returns undefined, but VS Code always returns a promise.
    require('vscode').window.showErrorMessage.mockReset().mockResolvedValue(undefined);
  });

  afterEach(() => {
    fs.rmSync(root, { recursive: true, force: true });
  });

  async function withPin(
    tag: string,
    run: () => Promise<void>,
    overrides: Record<string, string> = {},
  ): Promise<void> {
    const settings: Record<string, string> = { channel: 'tag', versionTag: tag, ...overrides };
    const config = require('vscode').workspace.getConfiguration;
    const original = config.getMockImplementation();
    config.mockReturnValue({
      get: (key: string, fallback: unknown) => settings[key] ?? fallback,
    });
    try {
      await run();
    } finally {
      config.mockImplementation(original);
    }
  }

  /** A downloader with real archives and extraction; only the network is replaced. */
  function newWindow(tag = 'v1.0.0', server?: string): TestDownloader {
    const created = new BinaryDownloader(
      makeContext(path.join(root, 'storage')),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    const asset = `perl-lsp-${tag}-${created.getPlatformTarget()}.tar.gz`;
    jest.spyOn(created, 'getLatestRelease').mockResolvedValue({
      tag_name: tag,
      assets: [asset, 'SHA256SUMS'].map((name) => ({ name, browser_download_url: name })),
    });
    jest.spyOn(created, 'downloadFile').mockImplementation(async (url, dest) => {
      const archive = path.join(root, 'release.tar.gz');
      if (url === 'SHA256SUMS') {
        const digest = crypto.createHash('sha256').update(fs.readFileSync(archive)).digest('hex');
        fs.writeFileSync(dest, `${digest}  ${asset}\n`);
        return;
      }
      fs.writeFileSync(path.join(root, 'perllsp'), server ?? offered, { mode: 0o755 });
      fs.writeFileSync(path.join(root, 'perl-dap'), adapter(tag), { mode: 0o755 });
      execFileSync('tar', ['-czf', archive, '-C', root, 'perllsp', 'perl-dap']);
      fs.copyFileSync(archive, dest);
    });
    return created;
  }

  function adapter(tag: string): string {
    return '#!/bin/sh\necho "perl-dap ' + tag + '"\n';
  }

  function expectPair(server: string | null, tag: string, bytes: string): void {
    expect(server).not.toBeNull();
    const dir = path.dirname(server!);
    const manifest: ManagedCandidateManifest = JSON.parse(
      fs.readFileSync(path.join(dir, MANAGED_CANDIDATE_MANIFEST_FILE), 'utf8'),
    );
    expect(manifest.subject.release).toBe(tag);
    for (const [name, payload, digest] of [
      ['perllsp', bytes, manifest.subject.perllsp_digest],
      ['perl-dap', adapter(tag), manifest.subject.perl_dap_digest],
    ] as const) {
      const file = path.join(dir, name);
      fs.accessSync(file, fs.constants.X_OK);
      expect(fs.readFileSync(file, 'utf8')).toBe(payload);
      expect(digest).toBe('sha256:' + crypto.createHash('sha256').update(payload).digest('hex'));
    }
  }

  function installs(): string[] {
    return fs
      .readdirSync(hostNamespaceDir(path.join(root, 'storage')))
      .filter((name) => name.startsWith('v1.0.0-'));
  }

  function shownErrors(): string[] {
    return require('vscode').window.showErrorMessage.mock.calls.map((call: string[]) => call[0]);
  }

  test('a changed pin replaces the old subject, then reuses only the new pair offline', async () => {
    offered = HEALTHY;
    const old = await downloader.ensureBinary(true);
    expect(old).not.toBeNull();
    const tag = 'v1.1.0-rc.1';
    await withPin(tag, async () => {
      const upgrade = newWindow(tag);
      offered = '#!/bin/sh\necho "ok 1.1.0-rc.1"\n';
      const selected = await upgrade.ensureBinary();
      expectPair(selected, tag, offered);
      expect(selected).not.toBe(old);
      expect(upgrade.downloadFile).toHaveBeenCalledTimes(2);
      const offline = newWindow(tag);
      expect(await offline.ensureBinary()).toBe(selected);
      expect(offline.getLatestRelease).not.toHaveBeenCalled();
      expect(offline.downloadFile).not.toHaveBeenCalled();
    });
  });

  test('a broken pinned replacement leaves the previous choice intact without launching it as the pin', async () => {
    offered = HEALTHY;
    const previous = await downloader.ensureBinary(true);
    const base = hostNamespaceDir(path.join(root, 'storage'));
    const selection = readManagedCurrentSelection(base);
    offered = BROKEN;
    const tag = 'v1.1.0';
    await withPin(tag, async () => {
      const upgrade = newWindow(tag);
      expect(await upgrade.ensureBinary()).toBeNull();
      expect(upgrade.getLastErrorMessage()).toMatch(/health/i);
      expect(readManagedCurrentSelection(base)).toEqual(selection);
    });
    expect(await newWindow().ensureBinary()).toBe(previous);
  });

  test.each(['server', 'adapter', 'server mode', 'adapter mode', 'manifest'] as const)(
    'a matching tag cannot authorize a changed %s',
    async (fault) => {
      offered = HEALTHY;
      const tag = 'v1.0.0';
      const old = await downloader.ensureBinary(true);
      expectPair(old, tag, offered);
      const dir = path.dirname(old!);
      if (fault === 'manifest') {
        const filename = path.join(dir, MANAGED_CANDIDATE_MANIFEST_FILE);
        const manifest = JSON.parse(fs.readFileSync(filename, 'utf8'));
        delete manifest.verification;
        fs.writeFileSync(filename, JSON.stringify(manifest));
      } else {
        const file = fault.startsWith('server') ? old! : path.join(dir, 'perl-dap');
        if (fault.endsWith('mode')) {
          fs.chmodSync(file, 0o644);
        } else {
          fs.appendFileSync(file, 'different');
        }
      }
      await withPin(tag, async () => {
        const retry = newWindow(tag);
        const result = await retry.ensureBinary();
        expect(retry.getLatestRelease).toHaveBeenCalledTimes(1);
        expectPair(result, tag, offered);
        expect(result).not.toBe(old);
        expect(await newWindow().ensureBinary()).toBe(result);
      });
    },
  );

  test.each(['', '   ', 'v1.1.0'])(
    'refuses a warm cache and metadata inconsistent with pin "%s"',
    async (pin) => {
      offered = HEALTHY;
      const previous = await downloader.ensureBinary(true);
      await withPin(pin, async () => {
        const attempt = newWindow();
        expect(await attempt.ensureBinary()).toBeNull();
        expect(attempt.getLastErrorMessage()).toMatch(/versionTag/);
        expect(attempt.downloadFile).not.toHaveBeenCalled();
        expect(attempt.getLocalBinaryPath()).toBe(previous);
      });
    },
  );

  test('the mirror honors its versionTag even outside the tag channel', async () => {
    offered = HEALTHY;
    await downloader.ensureBinary(true);
    const tag = 'v1.1.0';
    await withPin(
      tag,
      async () => {
        const mirror = newWindow(tag);
        expectPair(await mirror.ensureBinary(), tag, offered);
        expect(mirror.downloadFile).toHaveBeenCalledTimes(2);
      },
      { channel: 'latest', downloadBaseUrl: 'https://mirror.example.invalid' },
    );
  });

  // Change settings during a specific phase of the first install.
  async function overlap(
    nextTag: string,
    nextLibc: string,
    phase: 'metadata' | 'transfer' = 'transfer',
  ): Promise<[string | null, string | null]> {
    const oldTag = 'v1.0.0';
    const nextBytes = '#!/bin/sh\necho "ok replacement"\n';
    let pair!: [string | null, string | null];
    await withPin(
      oldTag,
      async () => {
        const first = newWindow(oldTag, HEALTHY);
        let transfer!: () => void;
        const started = new Promise<void>((resolve) => {
          transfer = resolve;
        });
        const mock = jest.mocked(first.downloadFile);
        const download = mock.getMockImplementation()!;
        mock.mockImplementationOnce(async (...args) => {
          transfer();
          await download(...args);
        });
        const old = first.ensureBinary(phase === 'metadata');
        if (phase === 'transfer') {
          await started;
        } else {
          expect(first.getLatestRelease).toHaveBeenCalledTimes(1);
          expect(first.downloadFile).not.toHaveBeenCalled();
        }
        await withPin(
          nextTag,
          async () => {
            const second = newWindow(nextTag, nextBytes);
            pair = await Promise.all([old, second.ensureBinary()]);
            expectPair(pair[0], oldTag, HEALTHY);
            expectPair(pair[1], nextTag, nextBytes);
            expect(second.getLatestRelease).toHaveBeenCalledTimes(1);
          },
          { linuxLibc: nextLibc },
        );
      },
      { linuxLibc: 'gnu' },
    );
    return pair;
  }

  test('a second pin never inherits an in-flight download for the previous tag', async () => {
    const [first, second] = await overlap('v1.2.0', 'gnu');
    expect(second).not.toBe(first);
  });

  (process.platform === 'linux' ? test : test.skip).each(['metadata', 'transfer'] as const)(
    'a second target never inherits an in-flight download for the same tag during %s',
    async (phase) => {
      const [first, second] = await overlap('v1.0.0', 'musl', phase);
      expect(first).toContain('-linux-gnu');
      expect(second).toContain('-linux-musl');
    },
  );

  test('a server that cannot run is not selected and the working one stays', async () => {
    offered = HEALTHY;
    const working = await downloader.ensureBinary(true);
    expect(working).not.toBeNull();
    const baseDir = hostNamespaceDir(path.join(root, 'storage'));
    const selection = readManagedCurrentSelection(baseDir);
    expect(selection).not.toBeNull();

    offered = BROKEN;
    // Twice: a refused download must not push the working one out of retention.
    for (let attempt = 0; attempt < 2; attempt += 1) {
      expect(await downloader.ensureBinary(true)).toBeNull();
      expect(isManagedHealthCheckFailureMessage(downloader.getLastErrorMessage() ?? '')).toBe(true);
    }

    expect(readManagedCurrentSelection(baseDir)).toEqual(selection);
    expect(installs()).toEqual([path.basename(path.dirname(working!))]);
    expect(shownErrors()).toEqual([
      expect.stringContaining('failed its health check, so it was not installed'),
      expect.stringContaining('failed its health check, so it was not installed'),
    ]);
    // The next start resolves and reuses the working server.
    expect(await newWindow().ensureBinary(false)).toBe(working);
  });

  test('a download cancelled during its health check is not selected', async () => {
    offered = HEALTHY;
    const working = await downloader.ensureBinary(true);
    const baseDir = hostNamespaceDir(path.join(root, 'storage'));
    const selection = readManagedCurrentSelection(baseDir);

    const token = {
      isCancellationRequested: false,
      onCancellationRequested: jest.fn(() => ({ dispose: jest.fn() })),
    };
    const report = ({ message }: { message?: string }): void => {
      token.isCancellationRequested ||= message === 'Checking server health...';
    };
    require('vscode').window.withProgress.mockImplementationOnce(
      (_options: unknown, task: (progress: unknown, token: unknown) => Promise<unknown>) =>
        task({ report }, token),
    );

    expect(await downloader.ensureBinary(true)).toBeNull();
    expect(token.isCancellationRequested).toBe(true);
    expect(downloader.getLastErrorMessage()).toBe('Download cancelled');
    expect(shownErrors()).toEqual([]);
    expect(readManagedCurrentSelection(baseDir)).toEqual(selection);
    expect(installs()).toEqual([path.basename(path.dirname(working!))]);
  });

  test('a broken first download is refused, so the next start can download again', async () => {
    offered = BROKEN;
    expect(await downloader.ensureBinary(false)).toBeNull();
    expect(installs()).toEqual([]);

    offered = HEALTHY;
    const installed = await newWindow().ensureBinary(false);
    expect(installed).not.toBeNull();
    expect(fs.readFileSync(installed!, 'utf8')).toBe(HEALTHY);
  });
});

// ---------------------------------------------------------------------------
// ensureBinary error classification — actionable messages (#3274)
// ---------------------------------------------------------------------------
describe('ensureBinary error classification', () => {
  isolateGitHubTokenEnv();

  let ctx: FullTestContext;
  let outputChannel: vscode.OutputChannel;
  let downloader: TestDownloader;

  function makeFullContext(storagePath?: string): FullTestContext {
    const dir = storagePath ?? fs.mkdtempSync(path.join(os.tmpdir(), 'dl-err-'));
    const store = new Map<string, unknown>();
    return {
      globalStorageUri: { fsPath: dir } as vscode.Uri,
      extensionPath: dir,
      subscriptions: [],
      globalState: {
        get: jest.fn((key: string, defaultValue?: unknown) =>
          store.has(key) ? store.get(key) : defaultValue,
        ),
        update: jest.fn(() => Promise.resolve()),
        setKeysForSync: jest.fn(),
        _store: store,
      },
    } as unknown as FullTestContext;
  }

  beforeEach(() => {
    jest.clearAllMocks();
    ctx = makeFullContext();
    outputChannel = {
      appendLine: jest.fn(),
      show: jest.fn(),
      dispose: jest.fn(),
    } as unknown as vscode.OutputChannel;
    downloader = new BinaryDownloader(ctx, outputChannel) as unknown as TestDownloader;

    // Prevent actual download attempts
    jest.spyOn(downloader, 'downloadWithProgress').mockRejectedValue(new Error('placeholder'));
  });

  afterEach(() => {
    try {
      fs.rmSync(ctx.globalStorageUri.fsPath, { recursive: true, force: true });
    } catch {
      /* ignore */
    }
    jest.restoreAllMocks();
  });

  function setupDownloadError(errorMessage: string) {
    return jest
      .spyOn(downloader, 'downloadWithProgress')
      .mockRejectedValue(new Error(errorMessage));
  }

  test('network timeout shows message containing proxy/VPN guidance and manual install path', async () => {
    setupDownloadError('Download timeout after 30 seconds');
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    expect(vscode.window.showErrorMessage).toHaveBeenCalledWith(
      expect.stringMatching(/proxy|VPN|network/i),
      expect.anything(),
      expect.anything(),
    );
    // Must mention the manual install setting
    const call = vscode.window.showErrorMessage.mock.calls[0];
    expect(call[0]).toMatch(/perl-lsp\.serverPath/);
  });

  test('ETIMEDOUT shows message containing proxy/VPN guidance and manual install path', async () => {
    setupDownloadError('connect ETIMEDOUT 140.82.121.3:443');
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const call = vscode.window.showErrorMessage.mock.calls[0];
    expect(call[0]).toMatch(/proxy|VPN|network/i);
    expect(call[0]).toMatch(/perl-lsp\.serverPath/);
  });

  test('ECONNREFUSED shows message containing proxy/VPN guidance and manual install path', async () => {
    setupDownloadError('connect ECONNREFUSED 127.0.0.1:443');
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const call = vscode.window.showErrorMessage.mock.calls[0];
    expect(call[0]).toMatch(/perl-lsp\.serverPath/);
  });

  test('arch mismatch shows message naming the attempted target', async () => {
    setupDownloadError(
      'No binary found for platform: arm64-unknown-linux-gnu. Available assets: perllsp-x86_64-unknown-linux-gnu.tar.gz',
    );
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const call = vscode.window.showErrorMessage.mock.calls[0];
    // Must include the platform string and the manual install setting
    expect(call[0]).toMatch(/arm64-unknown-linux-gnu/);
    expect(call[0]).toMatch(/perl-lsp\.serverPath/);
  });

  test('termux platform mismatch shows Termux-specific source-build guidance', async () => {
    setupDownloadError(
      'No binary found for platform: aarch64-linux-android. Available assets: perllsp-x86_64-unknown-linux-gnu.tar.gz',
    );
    jest.spyOn(downloader, 'isTermuxEnvironment').mockReturnValue(true);
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const call = vscode.window.showErrorMessage.mock.calls[0];
    expect(call[0]).toMatch(/Termux|Android/i);
    expect(call[0]).toMatch(/pkg install rust/i);
    expect(call[0]).toMatch(/perl-lsp\.serverPath/);
  });

  test('HTTP 403 rate limit shows GitHub rate limit guidance', async () => {
    setupDownloadError('Failed to download: HTTP 403');
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const call = vscode.window.showErrorMessage.mock.calls[0];
    expect(call[0]).toMatch(/403|rate.?limit|GITHUB_TOKEN/i);
    expect(call[0]).toMatch(/perl-lsp\.serverPath/);
  });

  // #16534: a plain 403 is not always a rate limit — proxies, VPNs, and
  // captive portals return 403 too, so the banner must not blame the rate
  // limit unconditionally.
  test('non-withheld HTTP 403 names GitHub/network-proxy and keeps both remedies', async () => {
    setupDownloadError('Failed to download: HTTP 403');
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const message = vscode.window.showErrorMessage.mock.calls[0][0] as string;
    expect(message).toMatch(/blocked by GitHub or your network\/proxy/);
    expect(message).not.toMatch(/HTTP 403 — GitHub rate limit/);
    // The rate-limit sentence survives alongside the new proxy hint.
    expect(message).toMatch(/set the GITHUB_TOKEN environment variable/);
    expect(message).toMatch(/proxy or VPN/);
    expect(message).toMatch(/http\.proxy/);
    expect(message).toMatch(/perl-lsp\.serverPath/);
  });

  // #16534: the network branch only matched ECONNREFUSED|ETIMEDOUT|timeout and
  // every other transport failure fell through to the generic dialog.
  test.each([
    ['DNS failure', 'getaddrinfo ENOTFOUND api.github.com'],
    ['DNS temporary failure', 'request failed, reason: getaddrinfo EAI_AGAIN api.github.com'],
    ['unreachable network', 'connect ENETUNREACH 140.82.121.3:443'],
    ['connection reset', 'read ECONNRESET'],
    ['TLS certificate failure', 'unable to verify the first certificate'],
    ['self-signed certificate', 'self signed certificate in certificate chain'],
    ['timeout', 'Download timeout after 30 seconds'],
    ['connection refused', 'connect ECONNREFUSED 140.82.121.3:443'],
  ])('network failure (%s) renders the network-unreachable guidance', async (_label, error) => {
    setupDownloadError(error);
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const message = vscode.window.showErrorMessage.mock.calls[0][0] as string;
    expect(message).toMatch(/network unreachable/i);
    expect(message).toMatch(/Perl: Reinstall Server Binary/);
    expect(message).toMatch(/VPN|proxy/i);
    expect(message).toMatch(/perl-lsp\.serverPath/);
  });

  /**
   * A 403 is diagnosed against the credential decision the refused request
   * actually used (#15493). Telling a user to set GITHUB_TOKEN is wrong advice
   * when the token exists and was withheld because certificate validation is
   * disabled — and the `proxyStrictSSL` remedy is equally wrong for a 403 from
   * the archive or checksum download, which never carries credentials.
   */
  function withStrictSSL(strictSSL: boolean): void {
    const vscode = require('vscode');
    vscode.workspace.getConfiguration.mockImplementation(() => ({
      get: jest.fn((key: string, defaultValue?: unknown) =>
        key === 'proxyStrictSSL' ? strictSSL : defaultValue,
      ),
      has: jest.fn(() => false),
      inspect: jest.fn(),
      update: jest.fn(),
    }));
  }

  /**
   * Drive a real release-metadata request that GitHub refuses with 403, so the
   * remedy is derived from the disposition that request actually used rather
   * than from a stubbed error string.
   */
  function setupReleaseMetadata403(): void {
    (
      downloader as unknown as { downloadWithProgress: { mockRestore?: () => void } }
    ).downloadWithProgress.mockRestore?.();

    jest
      .spyOn(downloader as unknown as { getPlatformTarget: () => string }, 'getPlatformTarget')
      .mockReturnValue('x86_64-unknown-linux-gnu');

    jest
      .spyOn(downloader as unknown as { httpGet: (...args: unknown[]) => unknown }, 'httpGet')
      .mockImplementation((..._args: unknown[]) => {
        const callback = _args[3] as (value: unknown) => void;
        const response = new EventEmitter() as EventEmitter & {
          statusCode: number;
          headers: Record<string, string>;
          destroy: jest.Mock;
        };
        response.statusCode = 403;
        response.headers = {};
        response.destroy = jest.fn();
        callback(response);
        process.nextTick(() => response.emit('end'));
        const request = new EventEmitter() as EventEmitter & { destroy: jest.Mock };
        request.destroy = jest.fn();
        return request;
      });
  }

  test('metadata 403 names proxyStrictSSL when a present token was withheld', async () => {
    process.env.GITHUB_TOKEN = 'test-token-should-not-leak';
    withStrictSSL(false);
    setupReleaseMetadata403();
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const message = vscode.window.showErrorMessage.mock.calls[0][0] as string;
    expect(message).toMatch(/http\.proxyStrictSSL/);
    // The user already set a token; repeating that advice sends them to the
    // wrong setting.
    expect(message).not.toMatch(/set the GITHUB_TOKEN environment variable/);
    expect(message).not.toContain('test-token-should-not-leak');
    expect(message).toMatch(/perl-lsp\.serverPath/);
  });

  test('metadata 403 keeps the token advice when no token was withheld', async () => {
    // Certificate validation is off, but there is no credential to withhold
    // (the hooks cleared both variables), so the anonymous rate limit really is
    // the whole story.
    withStrictSSL(false);
    setupReleaseMetadata403();
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const message = vscode.window.showErrorMessage.mock.calls[0][0] as string;
    expect(message).toMatch(/set the GITHUB_TOKEN environment variable/);
    expect(message).not.toMatch(/http\.proxyStrictSSL/);
  });

  test('metadata 403 keeps the token advice when the token was sent', async () => {
    process.env.GITHUB_TOKEN = 'test-token-should-not-leak';
    withStrictSSL(true);
    setupReleaseMetadata403();
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const message = vscode.window.showErrorMessage.mock.calls[0][0] as string;
    expect(message).toMatch(/set the GITHUB_TOKEN environment variable/);
    expect(message).not.toMatch(/http\.proxyStrictSSL/);
    expect(message).not.toContain('test-token-should-not-leak');
  });

  /**
   * A force call that arrives while an ensure install is in flight waits for
   * it, then runs its own. The 403 record belongs to the run that owns it: the
   * waiting call must not inherit the in-flight run's disposition, and must not
   * wipe it out from under that run either.
   */
  test('a force run joined behind an ensure does not inherit its 403 disposition', async () => {
    type Seams = {
      releaseMetadata403Disposition?: string;
      runEnsureBinary: (forceDownload: boolean) => Promise<string | null>;
    };
    const seams = downloader as unknown as Seams;

    let releaseEnsure!: () => void;
    const gate = new Promise<void>((resolve) => {
      releaseEnsure = resolve;
    });

    let dispositionSeenByForceRun: string | undefined = 'never-ran';
    const runSpy = jest.spyOn(seams, 'runEnsureBinary');
    // The in-flight ensure records a metadata 403 while the force call waits.
    runSpy.mockImplementationOnce(async () => {
      await gate;
      seams.releaseMetadata403Disposition = 'withheld_unverified_tls';
      throw new Error('Release fetch failed: HTTP 403');
    });
    // The force call's own run must start from a clean record.
    runSpy.mockImplementationOnce(async () => {
      dispositionSeenByForceRun = seams.releaseMetadata403Disposition;
      return null;
    });

    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    const ensureCall = downloader.ensureBinary(false).catch(() => null);
    await Promise.resolve();
    const forceCall = downloader.ensureBinary(true).catch(() => null);
    await Promise.resolve();
    releaseEnsure();
    await ensureCall;
    await forceCall;

    expect(dispositionSeenByForceRun).toBeUndefined();
  });

  /**
   * `checkForUpdateSilent` reaches `fetchReleaseMetadata` outside the
   * singleflight contract. Only a download run reports a remedy, so only a
   * download run may record one.
   */
  test('a metadata 403 outside an owned download run records nothing', async () => {
    process.env.GITHUB_TOKEN = 'test-token-should-not-leak';
    withStrictSSL(false);

    type Seams = {
      releaseMetadata403Disposition?: string;
      fetchReleaseMetadata: (url: string, timeoutMs: number, token?: unknown) => Promise<unknown>;
      httpGet: (...args: unknown[]) => unknown;
    };
    const seams = downloader as unknown as Seams;

    jest.spyOn(seams, 'httpGet').mockImplementation((..._args: unknown[]) => {
      const callback = _args[3] as (value: unknown) => void;
      const response = new EventEmitter() as EventEmitter & {
        statusCode: number;
        headers: Record<string, string>;
        destroy: jest.Mock;
      };
      response.statusCode = 403;
      response.headers = {};
      response.destroy = jest.fn();
      callback(response);
      process.nextTick(() => response.emit('end'));
      const request = new EventEmitter() as EventEmitter & { destroy: jest.Mock };
      request.destroy = jest.fn();
      return request;
    });

    // No ensureBinary around this call: it stands for the silent update check.
    await expect(
      seams.fetchReleaseMetadata(
        'https://api.github.com/repos/EffortlessMetrics/perl-lsp/releases',
        1000,
      ),
    ).rejects.toThrow();

    expect(seams.releaseMetadata403Disposition).toBeUndefined();
  });

  test('non-metadata 403 keeps the generic advice even with a withheld credential', async () => {
    // The archive and checksum downloads never carry credentials, so
    // re-enabling certificate validation cannot resolve a 403 from them. The
    // remedy must follow the refused request, not the current settings.
    process.env.GITHUB_TOKEN = 'test-token-should-not-leak';
    withStrictSSL(false);
    setupDownloadError('Failed to download: HTTP 403');
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const message = vscode.window.showErrorMessage.mock.calls[0][0] as string;
    expect(message).not.toMatch(/http\.proxyStrictSSL/);
    expect(message).toMatch(/set the GITHUB_TOKEN environment variable/);
  });

  test('HTTP 404 shows not-found guidance with download URL', async () => {
    setupDownloadError('Failed to download: HTTP 404');
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const call = vscode.window.showErrorMessage.mock.calls[0];
    expect(call[0]).toMatch(/404|not found/i);
    expect(call[0]).toMatch(/perl-lsp\.serverPath/);
  });

  test('checksum failure shows corruption message and retry guidance', async () => {
    setupDownloadError(
      'Security check failed: Checksum verification failed (file may be corrupted or tampered with).',
    );
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const call = vscode.window.showErrorMessage.mock.calls[0];
    expect(call[0]).toMatch(/checksum|corrupt|retry/i);
    expect(call[0]).toMatch(/perl-lsp\.serverPath/);
  });

  // #16532: the checksum banner said "Please retry" with no retry affordance.
  test('checksum retry uses the reinstall command that owns health and startup', async () => {
    const downloadSpy = setupDownloadError(
      'Security check failed: Checksum verification failed (file may be corrupted or tampered with).',
    );
    const vscode = require('vscode');
    vscode.window.showErrorMessage
      .mockResolvedValueOnce('Retry Download')
      .mockResolvedValue(undefined);

    await downloader.ensureBinary();
    // Let the dialog handler dispatch the registered workflow.
    await new Promise((resolve) => setTimeout(resolve, 0));

    const call = vscode.window.showErrorMessage.mock.calls[0];
    const buttons: string[] = call.slice(1);
    expect(buttons).toContain('Retry Download');
    expect(vscode.commands.executeCommand).toHaveBeenCalledWith('perl-lsp.reinstall');
    expect(downloadSpy.mock.calls.length).toBe(1);
  });

  test('missing SHA256SUMS metadata names the manifest and mirror setting without claiming corruption (#16532)', async () => {
    // The downloaded bytes were never judged when the manifest itself is
    // absent — the message must not read as "download may be corrupted".
    setupDownloadError('Security check failed: No SHA256SUMS file found in release assets.');
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const message = vscode.window.showErrorMessage.mock.calls[0][0] as string;
    expect(message).toMatch(/SHA256SUMS/);
    expect(message).toMatch(/perl-lsp\.downloadBaseUrl/);
    expect(message).toMatch(/perl-lsp\.serverPath/);
    expect(message).not.toMatch(/corrupt/i);
  });

  test('a missing SHA256SUMS entry for the asset is metadata-missing, not corruption (#16532)', async () => {
    // Previously lumped into the corruption message; the manifest exists but
    // has no usable entry for this archive.
    setupDownloadError(
      'Security check failed: Checksum for perllsp-x86_64-unknown-linux-gnu.tar.gz not found in SHA256SUMS file.',
    );
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const message = vscode.window.showErrorMessage.mock.calls[0][0] as string;
    expect(message).toMatch(/SHA256SUMS/);
    expect(message).toMatch(/perl-lsp\.downloadBaseUrl/);
    expect(message).not.toMatch(/corrupt/i);
    // Still routes to checksum guidance, never the generic dialog.
    expect(message).toMatch(/checksum/i);
    expect(message).toMatch(/perl-lsp\.serverPath/);
  });

  test.each([
    'Security check failed: Conflicting checksum entries for perllsp.tar.gz',
    'Security check failed: Malformed checksum entry for perllsp.tar.gz',
  ])('invalid manifest metadata never claims archive corruption: %s', async (error) => {
    setupDownloadError(error);
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const message = vscode.window.showErrorMessage.mock.calls[0][0] as string;
    expect(message).toMatch(/SHA256SUMS/);
    expect(message).toMatch(/metadata is missing or invalid/);
    expect(message).not.toMatch(/corrupt/i);
  });

  test('a digest mismatch still reports possible corruption with retry guidance', async () => {
    // The genuine verification-failure branch keeps its corruption verdict.
    setupDownloadError(
      'Security check failed: Checksum verification failed (file may be corrupted or tampered with).',
    );
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const message = vscode.window.showErrorMessage.mock.calls[0][0] as string;
    expect(message).toMatch(/corrupt/i);
    expect(message).toMatch(/retry/i);
  });

  // #16532: the cancel strings from the progress wrapper and the bounded
  // transports matched no classification branch and landed in the generic
  // failure dialog. Cancellation is a user choice, not a failure.
  test.each(['Download cancelled', 'Archive download cancelled', 'Release fetch cancelled'])(
    'cancellation ("%s") shows an info line, never the failure dialog',
    async (cancelMessage) => {
      setupDownloadError(cancelMessage);
      const vscode = require('vscode');
      vscode.window.showErrorMessage.mockResolvedValue(undefined);
      vscode.window.showInformationMessage.mockResolvedValue(undefined);

      const result = await downloader.ensureBinary();

      expect(result).toBeNull();
      expect(vscode.window.showErrorMessage).not.toHaveBeenCalled();
      expect(vscode.window.showInformationMessage).toHaveBeenCalledWith(
        'Perl LSP download cancelled.',
      );
    },
  );

  test('checksum-not-found in SHA256SUMS shows corruption message (case-insensitive match)', async () => {
    // This error has capital-C "Checksum" — verifies the classifier uses case-insensitive matching
    setupDownloadError(
      'Security check failed: Checksum for perllsp-x86_64-unknown-linux-gnu.tar.gz not found in SHA256SUMS file.',
    );
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const call = vscode.window.showErrorMessage.mock.calls[0];
    expect(call[0]).toMatch(/checksum|corrupt|retry/i);
    expect(call[0]).toMatch(/perl-lsp\.serverPath/);
  });

  test('missing SHA256SUMS file routes to checksum guidance not generic error', async () => {
    // 'Security check failed: No SHA256SUMS file found in release assets.' contains 'SHA256SUMS'
    // but not 'checksum' (any case) — the classifier must catch it explicitly
    setupDownloadError('Security check failed: No SHA256SUMS file found in release assets.');
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const call = vscode.window.showErrorMessage.mock.calls[0];
    expect(call[0]).toMatch(/checksum|corrupt|retry/i);
    expect(call[0]).toMatch(/perl-lsp\.serverPath/);
  });

  test('archive extraction failure shows tar/zip guidance', async () => {
    setupDownloadError('Failed to extract archive: tar exited with code 1');
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const call = vscode.window.showErrorMessage.mock.calls[0];
    expect(call[0]).toMatch(/extract|tar|zip/i);
    expect(call[0]).toMatch(/perl-lsp\.serverPath/);
  });

  test('unknown error still mentions manual install path', async () => {
    setupDownloadError('some unexpected error occurred');
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const call = vscode.window.showErrorMessage.mock.calls[0];
    expect(call[0]).toMatch(/perl-lsp\.serverPath/);
  });

  test('error message always offers "Install Manually" button', async () => {
    setupDownloadError('some unexpected error occurred');
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue(undefined);

    await downloader.ensureBinary();

    const call = vscode.window.showErrorMessage.mock.calls[0];
    const buttons: string[] = call.slice(1);
    expect(buttons).toContain('Install Manually');
  });

  test('"Install Manually" button opens the manual install URL', async () => {
    setupDownloadError('some unexpected error occurred');
    const vscode = require('vscode');
    vscode.window.showErrorMessage.mockResolvedValue('Install Manually');

    await downloader.ensureBinary();

    expect(vscode.env.openExternal).toHaveBeenCalledWith(
      expect.objectContaining({ toString: expect.any(Function) }),
    );
    const uriArg = vscode.env.openExternal.mock.calls[0][0];
    expect(uriArg.toString()).toMatch(/github\.com.*perl-lsp/i);
  });
});

// ---------------------------------------------------------------------------
// Download failure classifiers (#16532, #16534)
// ---------------------------------------------------------------------------
describe('download failure classifiers', () => {
  test('isNetworkErrorMessage covers the widened transport failure set (#16534)', () => {
    const networkFailures = [
      'connect ECONNREFUSED 140.82.121.3:443',
      'connect ETIMEDOUT 140.82.121.3:443',
      'getaddrinfo ENOTFOUND api.github.com',
      'getaddrinfo EAI_AGAIN api.github.com',
      'connect ENETUNREACH 140.82.121.3:443',
      'read ECONNRESET',
      'Download timeout after 30 seconds',
      'unable to verify the first certificate',
      'SELF_SIGNED_CERT_IN_CHAIN',
      'certificate is not yet valid',
      // TLS-protocol failures such as a handshake answered with non-TLS bytes.
      'SSL routines::wrong version number',
      // Proxy dispositions from the managed transport (#7804).
      'Managed download proxy connect refused: HTTP 407 (proxy credentials or access denied) for http://***@proxy.corp:3128',
      'Managed download proxy configuration is unsupported: SOCKS proxies are not supported by the managed transport (socks5h://***@gateway:1080)',
      'Managed download proxy connect failed: connect ECONNREFUSED 127.0.0.1:3128 (http://***@proxy.corp:3128)',
    ];
    for (const message of networkFailures) {
      expect(isNetworkErrorMessage(message)).toBe(true);
    }
  });

  test('isNetworkErrorMessage does not claim unrelated failures', () => {
    const notNetwork = [
      'Download cancelled',
      'Failed to download: HTTP 403',
      'Failed to download: HTTP 404',
      'Security check failed: No SHA256SUMS file found in release assets.',
      'No binary found for platform: x86_64-unknown-linux-gnu',
      'Failed to extract archive: tar exited with code 1',
    ];
    for (const message of notNetwork) {
      expect(isNetworkErrorMessage(message)).toBe(false);
    }
  });

  test('isDownloadCancellationMessage matches every bounded-transport cancel string (#16532)', () => {
    const cancellations = [
      'Download cancelled',
      'Archive download cancelled',
      'Release fetch cancelled',
    ];
    for (const message of cancellations) {
      expect(isDownloadCancellationMessage(message)).toBe(true);
    }
  });

  test('isDownloadCancellationMessage does not match real failures', () => {
    const failures = [
      'Download timeout after 30 seconds',
      'Archive download exceeded 524288000 compressed bytes',
      'Release fetch returned invalid JSON',
      'cancelled by the server', // not a trailing cancel marker
    ];
    for (const message of failures) {
      expect(isDownloadCancellationMessage(message)).toBe(false);
    }
  });
});

// ---------------------------------------------------------------------------
// Redirect handling through the managed transport (#7804)
// ---------------------------------------------------------------------------
describe('BinaryDownloader.downloadFile redirects', () => {
  type TestRequest = EventEmitter & {
    destroy: jest.Mock;
  };
  type TestResponse = EventEmitter & {
    statusCode: number;
    headers: Record<string, string>;
    destroy: jest.Mock;
    resume: jest.Mock;
  };
  type DownloaderSeams = {
    downloadFile: (url: string, dest: string, timeoutMs?: number) => Promise<void>;
    httpGet: (...args: unknown[]) => TestRequest;
  };

  const PAYLOAD = 'REDIRECT_PAYLOAD_BYTES';

  let downloader: TestDownloader;
  let seams: DownloaderSeams;
  let tmpDir: string;
  let origin: http.Server;
  let originSockets: Set<net.Socket>;
  let originPort: number;
  let payloadRequests: string[];

  function restoreDefaultConfigurationMock(): void {
    const vscode = require('vscode');
    vscode.workspace.getConfiguration.mockImplementation((_section?: string) => ({
      get: jest.fn((_key: string, defaultValue?: unknown) => defaultValue),
      has: jest.fn(() => false),
      inspect: jest.fn(),
      update: jest.fn(),
    }));
  }

  async function closeServer(server: net.Server, sockets: Set<net.Socket>): Promise<void> {
    for (const socket of sockets) {
      socket.destroy();
    }
    await new Promise<void>((resolve) => {
      server.close(() => resolve());
    });
  }

  beforeEach(async () => {
    tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'dl-redirect-'));
    downloader = new BinaryDownloader(
      makeContext(),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    seams = downloader as unknown as DownloaderSeams;
    payloadRequests = [];

    origin = http.createServer((req, res) => {
      payloadRequests.push(req.url ?? '');
      if (req.url === '/redirect-relative') {
        res.writeHead(302, { location: '/payload.bin' });
        res.end();
      } else if (req.url === '/redirect-absolute') {
        res.writeHead(302, { location: `http://127.0.0.1:${originPort}/payload.bin` });
        res.end();
      } else if (req.url === '/loop') {
        res.writeHead(302, { location: '/loop' });
        res.end();
      } else if (req.url === '/payload.bin') {
        res.writeHead(200, { 'content-length': String(PAYLOAD.length) });
        res.end(PAYLOAD);
      } else {
        res.writeHead(404);
        res.end('missing');
      }
    });
    originSockets = new Set<net.Socket>();
    origin.on('connection', (socket) => {
      originSockets.add(socket);
      socket.on('close', () => originSockets.delete(socket));
    });
    await new Promise<void>((resolve) => {
      origin.listen(0, '127.0.0.1', () => resolve());
    });
    originPort = (origin.address() as net.AddressInfo).port;
  });

  afterEach(async () => {
    await closeServer(origin, originSockets);
    fs.rmSync(tmpDir, { recursive: true, force: true });
    jest.restoreAllMocks();
    restoreDefaultConfigurationMock();
  });

  test('follows a relative Location header by resolving it against the current URL', async () => {
    const dest = path.join(tmpDir, 'relative.bin');

    await seams.downloadFile(`http://127.0.0.1:${originPort}/redirect-relative`, dest, 4000);

    expect(fs.readFileSync(dest, 'utf8')).toBe(PAYLOAD);
    expect(payloadRequests).toEqual(['/redirect-relative', '/payload.bin']);
  }, 10000);

  test('follows an absolute Location header to another origin path', async () => {
    const dest = path.join(tmpDir, 'absolute.bin');

    await seams.downloadFile(`http://127.0.0.1:${originPort}/redirect-absolute`, dest, 4000);

    expect(fs.readFileSync(dest, 'utf8')).toBe(PAYLOAD);
    expect(payloadRequests).toEqual(['/redirect-absolute', '/payload.bin']);
  }, 10000);

  test('redirect loops remain bounded', async () => {
    const dest = path.join(tmpDir, 'loop.bin');

    await expect(
      seams.downloadFile(`http://127.0.0.1:${originPort}/loop`, dest, 4000),
    ).rejects.toThrow('Too many redirects');
    // The default budget of 5 redirects plus the initial request.
    expect(payloadRequests).toHaveLength(6);
  }, 10000);

  function fakeRedirectResponse(statusCode: number, location: string): void {
    const request = new EventEmitter() as TestRequest;
    request.destroy = jest.fn();
    const response = new EventEmitter() as TestResponse;
    response.statusCode = statusCode;
    response.headers = { location };
    response.destroy = jest.fn();
    response.resume = jest.fn();
    jest.spyOn(seams, 'httpGet').mockImplementation((_https, _url, _options, callback) => {
      process.nextTick(() => {
        (callback as (value: unknown) => void)(response);
      });
      return request;
    });
  }

  test('rejects an HTTPS-to-HTTP redirect before any request is made', async () => {
    fakeRedirectResponse(301, 'http://evil.example/payload.bin');
    const dest = path.join(tmpDir, 'downgrade.bin');

    await expect(
      seams.downloadFile('https://releases.example/payload.bin', dest, 1000),
    ).rejects.toThrow('Security violation: Redirect from HTTPS to HTTP prevented');
    // The refused target was never contacted: the only httpGet call was the
    // original HTTPS one, and no new request followed the redirect.
    expect(seams.httpGet).toHaveBeenCalledTimes(1);
  });

  test('rejects redirects to unsupported protocols', async () => {
    fakeRedirectResponse(302, 'ftp://evil.example/payload.bin');
    const dest = path.join(tmpDir, 'protocol.bin');

    await expect(
      seams.downloadFile('https://releases.example/payload.bin', dest, 1000),
    ).rejects.toThrow('Security violation: Redirect to unsupported protocol: ftp:');
  });

  test('rejects an unresolvable redirect location as a bounded security failure', async () => {
    fakeRedirectResponse(302, 'http://[::z/payload.bin');
    const dest = path.join(tmpDir, 'unresolvable.bin');

    await expect(
      seams.downloadFile('https://releases.example/payload.bin', dest, 1000),
    ).rejects.toThrow(/Security violation: Redirect location is not a resolvable URL/);
  });
});

// ---------------------------------------------------------------------------
// The configured http.proxy now routes managed downloads (#7804)
// ---------------------------------------------------------------------------
describe('BinaryDownloader.downloadFile through the configured proxy', () => {
  const PROXIED_BODY = 'PROXY_FIXTURE_BODY_v1';
  const PROXY_CREDENTIALS = 'proxyuser:proxypass';

  let downloader: TestDownloader;
  let seams: { downloadFile: (url: string, dest: string, timeoutMs?: number) => Promise<void> };
  let tmpDir: string;
  let proxy: http.Server;
  let proxySockets: Set<net.Socket>;
  let proxyPort: number;
  let proxiedRequests: string[];

  async function listenOnLoopback(server: net.Server): Promise<number> {
    server.on('connection', (socket) => {
      proxySockets.add(socket);
      socket.on('close', () => proxySockets.delete(socket));
    });
    await new Promise<void>((resolve) => {
      server.listen(0, '127.0.0.1', () => resolve());
    });
    return (server.address() as net.AddressInfo).port;
  }

  async function closedLocalPort(): Promise<number> {
    const server = net.createServer();
    await new Promise<void>((resolve) => {
      server.listen(0, '127.0.0.1', () => resolve());
    });
    const port = (server.address() as net.AddressInfo).port;
    await new Promise<void>((resolve) => {
      server.close(() => resolve());
    });
    return port;
  }

  beforeEach(async () => {
    tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'dl-proxy-'));
    downloader = new BinaryDownloader(
      makeContext(),
      makeOutputChannel(),
    ) as unknown as TestDownloader;
    seams = downloader as unknown as {
      downloadFile: (url: string, dest: string, timeoutMs?: number) => Promise<void>;
    };
    proxiedRequests = [];
    proxySockets = new Set<net.Socket>();

    // A canned proxy: it answers absolute-form GETs itself and never forwards
    // (the target origin port is closed, so any success must have traversed
    // the proxy).
    proxy = http.createServer((req, res) => {
      proxiedRequests.push(req.url ?? '');
      res.writeHead(200, { 'content-length': String(PROXIED_BODY.length) });
      res.end(PROXIED_BODY);
    });
    proxyPort = await listenOnLoopback(proxy);
  });

  afterEach(async () => {
    for (const socket of proxySockets) {
      socket.destroy();
    }
    await new Promise<void>((resolve) => {
      proxy.close(() => resolve());
    });
    fs.rmSync(tmpDir, { recursive: true, force: true });
    jest.restoreAllMocks();
    const vscode = require('vscode');
    vscode.workspace.getConfiguration.mockImplementation((_section?: string) => ({
      get: jest.fn((_key: string, defaultValue?: unknown) => defaultValue),
      has: jest.fn(() => false),
      inspect: jest.fn(),
      update: jest.fn(),
    }));
  });

  test('routes the artifact fetch through http.proxy while the direct path is unavailable', async () => {
    // A runner-level NO_PROXY entry for the loopback (common on CI) would
    // otherwise take precedence over the fixture's `http.proxy` and silently
    // bypass the route under test; clear both spellings for this test only.
    const savedNoProxy = process.env.NO_PROXY;
    const savedNoProxyLower = process.env.no_proxy;
    delete process.env.NO_PROXY;
    delete process.env.no_proxy;
    try {
      const vscode = require('vscode');
      const deadTargetPort = await closedLocalPort();
      vscode.workspace.getConfiguration.mockReturnValue({
        get: jest.fn((key: string, defaultValue?: unknown) => {
          if (key === 'proxy') {
            return `http://${PROXY_CREDENTIALS}@127.0.0.1:${proxyPort}`;
          }
          return defaultValue;
        }),
        has: jest.fn(() => false),
        inspect: jest.fn(),
        update: jest.fn(),
      });

      const dest = path.join(tmpDir, 'proxied.bin');
      await seams.downloadFile(`http://127.0.0.1:${deadTargetPort}/asset.bin`, dest, 4000);

      expect(fs.readFileSync(dest, 'utf8')).toBe(PROXIED_BODY);
      expect(proxiedRequests).toEqual([`http://127.0.0.1:${deadTargetPort}/asset.bin`]);
    } finally {
      if (savedNoProxy === undefined) {
        delete process.env.NO_PROXY;
      } else {
        process.env.NO_PROXY = savedNoProxy;
      }
      if (savedNoProxyLower === undefined) {
        delete process.env.no_proxy;
      } else {
        process.env.no_proxy = savedNoProxyLower;
      }
    }
  }, 10000);

  test('failure messages for a credential-bearing proxy route stay credential-free', async () => {
    // Same determinism guard as the proxied-route test above: a runner-level
    // NO_PROXY loopback entry would send this test down the direct route,
    // where the credential-free assertions pass without exercising the proxy
    // error path at all.
    const savedNoProxy = process.env.NO_PROXY;
    const savedNoProxyLower = process.env.no_proxy;
    delete process.env.NO_PROXY;
    delete process.env.no_proxy;
    try {
      const vscode = require('vscode');
      const unreachableProxyPort = await closedLocalPort();
      vscode.workspace.getConfiguration.mockReturnValue({
        get: jest.fn((key: string, defaultValue?: unknown) => {
          if (key === 'proxy') {
            return `http://${PROXY_CREDENTIALS}@127.0.0.1:${unreachableProxyPort}`;
          }
          return defaultValue;
        }),
        has: jest.fn(() => false),
        inspect: jest.fn(),
        update: jest.fn(),
      });

      const dest = path.join(tmpDir, 'unreachable.bin');
      let rejection = '';
      await seams
        .downloadFile('http://127.0.0.1:9/asset.bin', dest, 4000)
        .catch((error: unknown) => {
          rejection = error instanceof Error ? error.message : String(error);
        });
      expect(rejection).toMatch(/ECONNREFUSED/);

      // The rejected error is exactly what lands in the output channel and
      // failure banners, so its contents bound what any log seam can leak.
      expect(rejection).not.toContain(PROXY_CREDENTIALS);
      expect(rejection).not.toContain('proxyuser');
      expect(rejection).not.toContain('proxypass');
    } finally {
      if (savedNoProxy === undefined) {
        delete process.env.NO_PROXY;
      } else {
        process.env.NO_PROXY = savedNoProxy;
      }
      if (savedNoProxyLower === undefined) {
        delete process.env.no_proxy;
      } else {
        process.env.no_proxy = savedNoProxyLower;
      }
    }
  }, 10000);
});
