import * as vscode from 'vscode';
import type * as https from 'https';
import type * as http from 'http';
import * as fs from 'fs';
import * as path from 'path';
import * as crypto from 'crypto';
import * as os from 'os';
import * as child_process from 'child_process';
import { BoundedJsonStatusError, fetchBoundedJson } from './boundedHttpJson';
import { downloadBoundedFile, unlinkPartialDownloadDest } from './boundedFileDownload';
import { extractManagedArchive } from './managedArchiveExtract';
import {
  createManagedHttpRequest,
  MANAGED_PROXY_ERROR_PREFIX,
  redactCredentialUrl,
  type ManagedProxySources,
} from './managedHttpTransport';
import {
  MANAGED_ARCHIVE_MAX_COMPRESSED_BYTES,
  MANAGED_CHECKSUM_FILE_MAX_BYTES,
} from './managedArchiveSafetyPolicy';
import type { ManagedCandidateManifest } from './managedCacheProtocol';
import {
  acquireManagedCacheMutationLock,
  buildManagedCacheMutationAttempt,
  ManagedCacheMutationBusyError,
  ManagedCacheMutationCancelledError,
} from './managedCacheLock';
import {
  MANAGED_CURRENT_SELECTION_FILE,
  collectStaleManagedCandidates,
  commitManagedCandidateSelection,
  enumerateManagedCandidateCatalog,
  readManagedCurrentSelection,
  readInstalledManagedCandidateManifest,
  readSessionManagedHostReference,
  writeInstalledManagedCandidateManifest,
} from './managedCandidateRuntime';
import { resolveManagedCandidateForHost } from './managedCandidateSelection';
import { buildManagedReleaseExpectation, toManagedReleaseRecords } from './managedReleaseAdapter';
import {
  selectManagedRelease,
  type ManagedReleaseChannel,
  type ManagedReleaseExpectation,
  type RefusedManagedRelease,
} from './managedReleaseSelector';
import {
  admissibleManagedCompatibilityKeys,
  buildManagedCompatibilityKey,
  classifyLegacyManagedCandidate,
  legacyManagedBaseDir,
  managedNamespaceDir,
  managedUpdateCheckExtensionVersionStateKey,
  managedUpdateCheckStateKey,
  probeBinaryIdentity,
  LEGACY_UPDATE_CHECK_STATE_KEY,
  managedUpdatePromptSuppressionStateKey,
  UPDATE_PROMPT_SUPPRESSION_STATE_KEY,
  type ManagedEmulation,
} from './managedStorageIdentity';
import {
  decideManagedUpdateCheck,
  type ManagedUpdateCheckDecision,
  type ManagedUpdateCheckIntent,
} from './managedUpdateCheckAdmission';
import {
  composeCheckSkippedOutcome,
  composeUpdatedReloadRequiredOutcome,
  composeUpdatedReloadUnverifiedOutcome,
  composeUpToDateOutcome,
  getSessionManagedUpdateOutcomeDedupe,
  projectManagedUpdateOutcome,
  type ManagedUpdateOutcome,
  type ManagedUpdatePresentation,
} from './managedUpdateOutcome';

interface ReleaseAsset {
  name: string;
  browser_download_url: string;
}

interface Release {
  tag_name: string;
  prerelease?: boolean;
  draft?: boolean;
  /** Synthetic metadata produced for an internal download mirror. */
  internal?: boolean;
  assets: ReleaseAsset[];
}

/**
 * Validate release metadata before any asset selection reads it. Remote JSON is
 * untrusted input, so shape is checked rather than asserted with a cast.
 */
function isReleaseShape(value: unknown): value is Release {
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    return false;
  }
  const candidate = value as Partial<Release>;
  return (
    typeof candidate.tag_name === 'string' &&
    Array.isArray(candidate.assets) &&
    candidate.assets.every(
      (asset) =>
        Boolean(asset) &&
        typeof asset.name === 'string' &&
        typeof asset.browser_download_url === 'string',
    )
  );
}

// Retry budget for transient managed-install file locks. Total wait grows to
// ~31s so first-time Windows Defender signature scans of freshly extracted
// perllsp.exe (5–15s on cold caches) and end-of-life lock release for a
// running perllsp.exe both fit comfortably.
const MANAGED_INSTALL_RETRY_DELAYS_MS = [100, 250, 500, 1000, 2000, 4000, 8000, 16000];
const TRANSIENT_MANAGED_INSTALL_ERROR_CODES = new Set(['EBUSY', 'EPERM', 'EACCES', 'ETXTBSY']);
const WINDOWS_11_MIN_BUILD = 22000;

export type WindowsArm64Support =
  | 'not-applicable'
  | 'windows-11-or-newer'
  | 'windows-10-or-earlier'
  | 'unknown';

export function parseWindowsBuildNumber(release: string): number | null {
  const match = /^(\d+)\.(\d+)\.(\d+)/.exec(release);
  if (!match) {
    return null;
  }

  const major = Number(match[1]);
  const minor = Number(match[2]);
  const build = Number(match[3]);
  if (![major, minor, build].every(Number.isSafeInteger)) {
    return null;
  }

  // Keep future Windows versions fail-open for ARM64 x64 emulation while
  // preserving the Windows 10 build boundary. A newer major/minor version is
  // represented as at least the Windows 11 minimum for classification.
  if (major > 10 || (major === 10 && minor > 0)) {
    return Math.max(build, WINDOWS_11_MIN_BUILD);
  }

  return build;
}

export function classifyWindowsArm64Support(
  platform = process.platform,
  arch = process.arch,
  release = os.release(),
): WindowsArm64Support {
  if (platform !== 'win32' || arch !== 'arm64') {
    return 'not-applicable';
  }

  const build = parseWindowsBuildNumber(release);
  if (build === null) {
    return 'unknown';
  }

  return build >= WINDOWS_11_MIN_BUILD ? 'windows-11-or-newer' : 'windows-10-or-earlier';
}

export function getUnsupportedWindowsArm64Message(
  platform = process.platform,
  arch = process.arch,
  release = os.release(),
): string | undefined {
  const support = classifyWindowsArm64Support(platform, arch, release);
  if (support !== 'windows-10-or-earlier' && support !== 'unknown') {
    return undefined;
  }

  const detected = release
    ? `detected OS release ${release}`
    : 'the Windows build could not be detected';
  return (
    `Windows ARM64 x64 emulation requires Windows 11 (build ${WINDOWS_11_MIN_BUILD} or newer); ${detected}. ` +
    'Windows 10 ARM64 cannot run the published x86_64 binary. Build from source with ' +
    '`cargo install --locked --path crates/perllsp` and configure perl-lsp.serverPath instead.'
  );
}

export const WINDOWS_X64_TARGET = 'x86_64-pc-windows-msvc';
export const WINDOWS_ARM64_TARGET = 'aarch64-pc-windows-msvc';

export interface WindowsArm64Selection {
  /** The target triple to download. */
  target: string;
  /** True when the native ARM64 asset was absent and x64 emulation was chosen. */
  emulated: boolean;
  /** Set when neither path is usable; the caller must fail with this message. */
  error?: string;
  /** Human-readable reason, for the output channel. */
  reason: string;
}

/**
 * Choose the Windows ARM64 download target for one specific release.
 *
 * The release matrix builds a native `aarch64-pc-windows-msvc` since #5208, so
 * prefer it. This must stay a *preference* rather than a requirement: that
 * target was added on 2026-08-03 and no release has been cut since, so the
 * asset has never actually been produced, and every existing release carries
 * only the x64 archive. Requiring it would break installing any published tag.
 *
 * The Windows 11 build floor gates ONLY the emulation fallback. It is a
 * property of running x64 code on ARM64, not of ARM64 itself — a native ARM64
 * binary runs fine on Windows 10 ARM64. Applying it to the native path is the
 * defect this function exists to prevent: it refused an install that works and
 * sent the user to a source build they did not need (#6196).
 */
export function selectWindowsArm64Target(
  assets: ReadonlyArray<{ name: string }>,
  versionOrTag: string,
  ext: string,
  release = os.release(),
): WindowsArm64Selection {
  if (findReleaseAssetName(assets, versionOrTag, WINDOWS_ARM64_TARGET, ext)) {
    return {
      target: WINDOWS_ARM64_TARGET,
      emulated: false,
      reason: `Using the native ARM64 Windows build (${WINDOWS_ARM64_TARGET}).`,
    };
  }

  const unsupported = getUnsupportedWindowsArm64Message('win32', 'arm64', release);
  if (unsupported) {
    return {
      target: WINDOWS_X64_TARGET,
      emulated: true,
      error:
        `${versionOrTag} ships no native ARM64 Windows build (${WINDOWS_ARM64_TARGET}), ` +
        `so the x86_64 build would have to run under emulation. ${unsupported}`,
      reason: 'No native ARM64 asset, and this Windows build cannot emulate x64.',
    };
  }

  return {
    target: WINDOWS_X64_TARGET,
    emulated: true,
    reason:
      `${versionOrTag} ships no native ARM64 Windows build; using ${WINDOWS_X64_TARGET}, ` +
      'which runs under the x64 emulation in Windows 11 on ARM.',
  };
}

// Module-level singleflight: coalesce concurrent managed-install calls so
// activation auto-download, manual reinstall, and silent update-check do not
// race the same destination path. Multiple BinaryDownloader instances are
// constructed across call sites, so this state lives at module scope.
type ManagedInstallReason = 'force' | 'ensure';
interface ActiveManagedInstall {
  promise: Promise<string | null>;
  reason: ManagedInstallReason;
  owner: BinaryDownloader;
}
let activeManagedInstall: ActiveManagedInstall | undefined;

export function __resetManagedInstallSingleflightForTesting(): void {
  activeManagedInstall = undefined;
}

/** How long one failed or premature post-upgrade check holds back the next (#9098). */
const EXTENSION_UPDATE_CHECK_RETRY_MS = 60 * 60 * 1000;

/** Progress label for a first-run (or repair) managed download. */
const DOWNLOAD_PROGRESS_TITLE = 'Downloading Perl Language Server';
/**
 * Progress label for an update install (#16531). An update that looks exactly
 * like a first-run download gives an autoUpdate user no signal that the
 * feature — not a stray download — is doing the work.
 */
const UPDATE_PROGRESS_TITLE = 'Updating Perl Language Server';

/**
 * Session guard for the `versionTag`-ignored warning (#16533). One warning per
 * extension-host session: the mismatch is configuration, not progress, so it
 * must not repeat on every update check or download.
 */
let versionTagIgnoredWarningShown = false;

export function __resetVersionTagIgnoredWarningForTesting(): void {
  versionTagIgnoredWarningShown = false;
}

function delay(ms: number): Promise<void> {
  return new Promise((resolve) => {
    setTimeout(resolve, ms);
  });
}

export function isTransientManagedInstallError(error: unknown): boolean {
  const code =
    typeof error === 'object' && error !== null && 'code' in error
      ? String((error as { code?: unknown }).code ?? '')
      : '';
  return TRANSIENT_MANAGED_INSTALL_ERROR_CODES.has(code);
}

export async function copyManagedFileWithRetry(
  sourcePath: string,
  destinationPath: string,
  label: string,
  log: (message: string) => void,
  retryDelaysMs = MANAGED_INSTALL_RETRY_DELAYS_MS,
  copyFile: (source: string, destination: string) => void = fs.copyFileSync,
): Promise<void> {
  for (let attempt = 0; ; attempt += 1) {
    try {
      copyFile(sourcePath, destinationPath);
      return;
    } catch (error: unknown) {
      const canRetry = attempt < retryDelaysMs.length && isTransientManagedInstallError(error);
      if (!canRetry) {
        throw error;
      }

      const message = error instanceof Error ? error.message : String(error);
      const delayMs = retryDelaysMs[attempt];
      if (delayMs === undefined) {
        throw new Error('Managed install retry delay is missing for a retryable failure.');
      }
      log(
        `Retrying ${label} install after transient file lock (${message}); waiting ${delayMs}ms.`,
      );
      await delay(delayMs);
    }
  }
}

/** Only requests to this origin may carry the GitHub API bearer credential. */
const GITHUB_API_ORIGIN = 'https://api.github.com/';

/**
 * Why a managed-release request did or did not carry GitHub API credentials.
 *
 * Certificate validation (`http.proxyStrictSSL`) and credential attachment are
 * two separate policies. They used to share one boolean by accident: the
 * strict-TLS flag was passed positionally into an `includeAuth` parameter, so
 * editing either policy silently moved the other and nothing in the code named
 * the rule being applied (#15493). Resolving the decision into this disposition
 * keeps the two policies independent and lets callers explain the outcome.
 */
export type GitHubAuthDisposition =
  | 'sent'
  | 'no_token'
  | 'not_github_api_host'
  | 'withheld_unverified_tls';

/** The GitHub token this host offers, if any. */
export function readGitHubToken(): string | undefined {
  return process.env.GITHUB_TOKEN || process.env.GH_TOKEN || undefined;
}

/**
 * Decide whether one managed-release request may carry the GitHub credential.
 *
 * `withheld_unverified_tls` is a deliberate refusal, not a side effect: with
 * `http.proxyStrictSSL` disabled the connection's certificate is not validated,
 * so any host able to intercept it could read a bearer token. The request still
 * proceeds, unauthenticated and subject to the anonymous rate limit.
 */
export function resolveGitHubAuthDisposition(params: {
  readonly url: string;
  readonly hasToken: boolean;
  readonly strictTls: boolean;
}): GitHubAuthDisposition {
  if (!params.url.startsWith(GITHUB_API_ORIGIN)) {
    return 'not_github_api_host';
  }
  if (!params.hasToken) {
    return 'no_token';
  }
  if (!params.strictTls) {
    return 'withheld_unverified_tls';
  }
  return 'sent';
}

/**
 * Headers for one managed-release API request. The credential rides on the
 * already-resolved disposition, so this builder makes no policy decision.
 */
function githubApiHeaders(authDisposition: GitHubAuthDisposition): Record<string, string> {
  const headers: Record<string, string> = {
    'User-Agent': 'vscode-perl-lsp',
    Accept: 'application/vnd.github+json',
  };

  if (authDisposition === 'sent') {
    const token = readGitHubToken();
    if (token) {
      headers.Authorization = `Bearer ${token}`;
    }
  }

  return headers;
}

export function buildBinaryAssetCandidateNames(
  versionOrTag: string,
  target: string,
  ext: string,
): string[] {
  const normalizedVersion = versionOrTag.replace(/^v/, '');
  const tagVersion = `v${normalizedVersion}`;
  const candidates = [
    `perllsp-${normalizedVersion}-${target}${ext}`,
    `perllsp-${versionOrTag}-${target}${ext}`,
    `perllsp-${tagVersion}-${target}${ext}`,
    `perllsp-${target}${ext}`,
    `perl-lsp-${normalizedVersion}-${target}${ext}`,
    `perl-lsp-${versionOrTag}-${target}${ext}`,
    `perl-lsp-${tagVersion}-${target}${ext}`,
    `perl-lsp-${target}${ext}`,
  ];

  return [...new Set(candidates)];
}

export function findReleaseAssetName(
  assets: ReadonlyArray<{ name: string }>,
  versionOrTag: string,
  target: string,
  ext: string,
): string | undefined {
  for (const name of buildBinaryAssetCandidateNames(versionOrTag, target, ext)) {
    if (assets.some((asset) => asset.name === name)) {
      return name;
    }
  }

  return undefined;
}

/**
 * Result of looking an asset up in a `sha256sum(1)`-format SHA256SUMS manifest
 * (#9839). `absent` means no well-formed entry names the requested asset;
 * `conflicting` means several well-formed entries name it; both are fail-closed
 * outcomes for the caller.
 */
export type Sha256SumsLookup =
  | { status: 'found'; digest: string }
  | { status: 'absent' }
  | { status: 'malformed' }
  | { status: 'conflicting' };

// A genuine `sha256sum` entry anchors the 64-hex digest at the start of the
// line, requires whitespace between digest and file field, and optionally
// carries coreutils' binary-mode marker (outside the file field). Anything
// else never supplies a digest (#9839).
const SHA256_SUMS_ENTRY = /^(\S+)[ \t]+(?:\*?)(.*)$/;
const SHA256_DIGEST = /^[0-9a-f]{64}$/;

/**
 * Resolve the expected SHA-256 digest for `assetName` from a SHA256SUMS text.
 *
 * Anchored whole-token verification (#9839): an entry counts only when its
 * leading token is exactly a SHA-256 digest and its file field exactly equals
 * `assetName`. Lines that merely contain the asset name or a digest string as
 * a substring cannot satisfy verification.
 */
export function lookupSha256SumsDigest(checksums: string, assetName: string): Sha256SumsLookup {
  const digests = new Set<string>();
  let matchingEntries = 0;
  let malformedEntries = 0;

  for (const rawLine of checksums.split('\n')) {
    const line = rawLine.replace(/\r$/, '');
    const entry = SHA256_SUMS_ENTRY.exec(line);

    if (!entry) {
      continue;
    }

    const [, digestToken, fileName] = entry;

    if (!digestToken || fileName !== assetName) {
      continue;
    }

    matchingEntries += 1;
    if (!SHA256_DIGEST.test(digestToken)) {
      malformedEntries += 1;
      continue;
    }
    digests.add(digestToken.toLowerCase());
  }

  if (matchingEntries === 0) {
    return { status: 'absent' };
  }

  if (matchingEntries > 1) {
    return { status: 'conflicting' };
  }

  if (malformedEntries > 0) {
    return { status: 'malformed' };
  }

  const [resolvedDigest] = digests;

  if (!resolvedDigest) {
    return { status: 'absent' };
  }

  return { status: 'found', digest: resolvedDigest };
}

const EMPTY_TAG_PIN_REMEDY =
  'perl-lsp.channel is "tag" but perl-lsp.versionTag is empty; ' +
  'set versionTag (for example v0.12.1) to pin a release.';

/**
 * Map a managed-release-selector refusal to the established user-facing error
 * messages (#9925). The stable-channel `no_compatible_release` message is
 * pinned by existing behavior; every other refusal surfaces the selector's
 * typed detail instead of a route-local guess.
 */
function describeManagedReleaseRefusal(
  refusal: RefusedManagedRelease,
  channel: ManagedReleaseChannel,
): string {
  if (refusal.reason === 'no_compatible_release' && channel === 'stable') {
    return 'No stable release found';
  }
  switch (refusal.reason) {
    case 'no_compatible_release':
      return `No compatible managed release found: ${refusal.detail}`;
    case 'release_metadata_not_proven':
      return `Managed release metadata is not proven: ${refusal.detail}`;
    case 'configured_incompatible':
      return `Configured release is not compatible: ${refusal.detail}`;
    case 'invalid_policy':
      // A tag channel with no configured tag is half-finished pin configuration
      // (#16533). The actionable remedy is the versionTag setting; the generic
      // policy wrapper and the generic banner's manual-binary fallback both
      // point somewhere that cannot fix it. The typed `configuredTag` field,
      // not the selector's detail prose, identifies this case so the selector
      // can reword its message without silently dropping the remedy.
      if (channel === 'tag' && (refusal.configuredTag ?? '').trim() === '') {
        return EMPTY_TAG_PIN_REMEDY;
      }
      return `Invalid managed release policy: ${refusal.detail}`;
  }
}

/**
 * Whether an error means "GitHub has no release record for this exact request"
 * (HTTP 404, as a status or as a Not Found response body).
 *
 * `fetchReleaseMetadata` converts both shapes to `No releases found`
 * (#16533); the tag route rewrites that message to name the configured pin.
 */
function isMissingReleaseRecordError(error: unknown): boolean {
  if (error instanceof BoundedJsonStatusError && error.statusCode === 404) {
    return true;
  }
  return error instanceof Error && error.message === 'No releases found';
}

/**
 * Parse the local version string from `perllsp --version` stdout.
 *
 * The binary prints three lines; only the first is needed:
 *   perllsp 0.12.0
 *   Git tag: v0.12.0
 *   Perl Language Server using perl-parser v3
 *
 * Returns the semver string (e.g. "0.12.0") or null if the format is unexpected.
 */
export function parseLocalVersion(versionOutput: string): string | null {
  const firstLine = versionOutput.split('\n')[0]?.trim() ?? '';
  const match = /^(?:perllsp|perl-lsp)\s+(\S+)/.exec(firstLine);
  return match?.[1] ?? null;
}

/**
 * Numeric semver comparison. Strips a leading 'v' from either argument.
 * Returns -1 if a < b, 0 if equal, 1 if a > b.
 */
export function compareVersions(a: string, b: string): -1 | 0 | 1 {
  const normalize = (v: string) =>
    v
      .replace(/^v/, '')
      .split('.')
      .map((n) => parseInt(n, 10));
  const [aMaj, aMin, aPat] = normalize(a);
  const [bMaj, bMin, bPat] = normalize(b);
  for (const [x, y] of [
    [aMaj, bMaj],
    [aMin, bMin],
    [aPat, bPat],
  ] as [number, number][]) {
    if (x < y) {
      return -1;
    }
    if (x > y) {
      return 1;
    }
  }
  return 0;
}

export function isTermuxEnvironment(): boolean {
  return Boolean(
    process.env.TERMUX_VERSION ||
    process.env.PREFIX?.includes('/com.termux/') ||
    fs.existsSync('/data/data/com.termux/files/usr'),
  );
}

export function isAndroidEnvironment(): boolean {
  if (process.platform !== 'linux') {
    return false;
  }

  return (
    typeof process.env.ANDROID_ROOT === 'string' ||
    typeof process.env.ANDROID_DATA === 'string' ||
    typeof process.env.TERMUX_VERSION === 'string' ||
    os.release().toLowerCase().includes('android')
  );
}

export function detectMusl(): boolean {
  const ldd = child_process.spawnSync('ldd', ['--version'], {
    encoding: 'utf8',
    timeout: 1000,
  });
  const lddOutput = `${ldd.stdout ?? ''}${ldd.stderr ?? ''}`.toLowerCase();
  if (lddOutput.includes('musl')) {
    return true;
  }
  if (lddOutput.includes('glibc') || lddOutput.includes('gnu libc')) {
    return false;
  }

  const getconf = child_process.spawnSync('getconf', ['GNU_LIBC_VERSION'], {
    encoding: 'utf8',
    timeout: 1000,
  });
  if (getconf.status === 0) {
    return false;
  }

  // Check for Alpine or musl when active-libc probes are unavailable.
  if (fs.existsSync('/etc/alpine-release')) {
    return true;
  }

  // Check for musl libc
  const muslLibs = [
    '/lib/libc.musl-x86_64.so.1',
    '/lib/libc.musl-aarch64.so.1',
    '/lib/ld-musl-x86_64.so.1',
    '/lib/ld-musl-aarch64.so.1',
  ];

  return muslLibs.some((lib) => fs.existsSync(lib));
}

type TargetLog = (message: string) => void;

/**
 * Environment probes used by target resolution.
 *
 * Kept injectable because target resolution is the one place where a test must
 * be able to describe a host it is not running on — a GNU host proving musl
 * behavior, for instance.
 */
export interface PlatformDetectionSeams {
  isTermux(): boolean;
  isAndroid(): boolean;
  detectMusl(): boolean;
}

const DEFAULT_PLATFORM_DETECTION: PlatformDetectionSeams = {
  isTermux: isTermuxEnvironment,
  isAndroid: isAndroidEnvironment,
  detectMusl,
};

export function resolveLinuxLibcTarget(
  log: TargetLog,
  seams: PlatformDetectionSeams = DEFAULT_PLATFORM_DETECTION,
): 'gnu' | 'musl' {
  const config = vscode.workspace.getConfiguration('perl-lsp');
  const rawValue = config.get<string>('linuxLibc', 'auto');
  const value = rawValue.trim().toLowerCase();

  if (value === 'gnu' || value === 'glibc') {
    return 'gnu';
  }

  if (value === 'musl') {
    return 'musl';
  }

  if (value !== 'auto') {
    log(`Unknown perl-lsp.linuxLibc value "${rawValue}", falling back to auto`);
  }

  return seams.detectMusl() ? 'musl' : 'gnu';
}

/**
 * The target triple this host prefers, independent of any release's asset list.
 *
 * Module-level because managed-state resolution needs it from static call
 * sites that have no downloader instance: the storage namespace is a property
 * of the host's compatibility identity, not of who happens to be asking.
 */
export function resolvePlatformTarget(
  log: TargetLog,
  seams: PlatformDetectionSeams = DEFAULT_PLATFORM_DETECTION,
): string {
  const platform = process.platform;
  const arch = process.arch;

  // Map Node.js platform/arch to exact cargo-dist target triples
  if (platform === 'darwin') {
    return arch === 'arm64' ? 'aarch64-apple-darwin' : 'x86_64-apple-darwin';
  } else if (platform === 'linux') {
    // Check Termux first: isTermuxEnvironment() is the authoritative Termux
    // detector.  isAndroidEnvironment() also matches TERMUX_VERSION and would
    // shadow this branch if checked first, routing to the old arch-map path
    // instead of the uniform `${archPrefix}-linux-android` form.
    const archPrefix = arch === 'arm64' ? 'aarch64' : 'x86_64';
    if (seams.isTermux()) {
      return `${archPrefix}-linux-android`;
    }
    if (seams.isAndroid()) {
      const androidArchMap: Record<string, string> = {
        arm64: 'aarch64-linux-android',
        x64: 'x86_64-linux-android',
        ia32: 'i686-linux-android',
        arm: 'armv7-linux-androideabi',
      };
      return androidArchMap[arch] ?? `${arch}-linux-android`;
    }
    const libc = resolveLinuxLibcTarget(log, seams);
    log(`Linux binary target libc: ${libc}`);
    return `${archPrefix}-unknown-linux-${libc}`;
  } else if (platform === 'win32') {
    // The *preferred* target, which is not necessarily the one downloaded.
    // Windows builds both x86_64-pc-windows-msvc and, since #5208, a native
    // aarch64-pc-windows-msvc, so ARM64 prefers the native build here.
    //
    // Whether that asset exists in a given release is decided later by
    // selectWindowsArm64Target, against that release's actual asset list.
    // This function has no asset list, so it must not reject anything: the
    // Windows 10 ARM64 rejection belongs on the emulation fallback path
    // only, and applying it here refused installs that work (#6196).
    if (arch === 'arm64') {
      return WINDOWS_ARM64_TARGET;
    }
    return WINDOWS_X64_TARGET;
  }

  // Fallback to the old logic
  const platformMap: Record<string, string> = {
    darwin: 'apple-darwin',
    linux: 'unknown-linux-gnu',
    win32: 'pc-windows-msvc',
  };

  const archMap: Record<string, string> = {
    x64: 'x86_64',
    arm64: 'aarch64',
  };

  const rustPlatform = platformMap[platform] || platform;
  const rustArch = archMap[arch] || arch;

  return `${rustArch}-${rustPlatform}`;
}

/**
 * Compatibility keys this host may consume, most preferred first.
 *
 * Resolution walks this list; installation writes into exactly one of its
 * entries. A host with more than one admissible key (Windows ARM64) can hold a
 * native and an emulated candidate side by side without either overwriting the
 * other's `current` pointer.
 */
export function hostManagedCompatibilityKeys(
  log: TargetLog = () => {},
  seams: PlatformDetectionSeams = DEFAULT_PLATFORM_DETECTION,
): string[] {
  return admissibleManagedCompatibilityKeys(
    process.platform,
    process.arch,
    resolvePlatformTarget(log, seams),
  );
}

/** Schema for the per-install record binding bytes to the namespace holding them. */
export interface ManagedInstallTargetRecord {
  schema_version: 'managed_install_target.v1';
  compatibility_key: string;
  target: string;
  emulation: ManagedEmulation | null;
}

export const MANAGED_INSTALL_TARGET_FILE = 'target.json';

/**
 * Namespace for a host whose target triple is not canonical.
 *
 * Such a host cannot share bytes with anything, so it gets its own quarantined
 * namespace rather than being folded into a neighbour's.
 */
export const UNSUPPORTED_COMPATIBILITY_KEY = 'unsupported-host-target';

/**
 * Cancellation thrown by the bounded transports and the download progress
 * wrapper (#16532): `Download cancelled`, `Archive download cancelled`,
 * `Release fetch cancelled`. These are user choices, not failures, so they
 * must be classified before any error guidance.
 */
export function isDownloadCancellationMessage(message: string): boolean {
  return /cancelled$/i.test(message.trim());
}

/**
 * Transport-level failure signatures routed to network guidance (#16534).
 *
 * Beyond the original connection-refused/timeout set, this covers DNS
 * failures (ENOTFOUND, EAI_AGAIN), unreachable networks and resets, and TLS
 * certificate failures — Node surfaces those with "cert"/"certificate" in the
 * message (or in codes like SELF_SIGNED_CERT_IN_CHAIN), so a lowercase
 * substring check covers both spellings. "ssl" covers TLS-protocol failures
 * such as handshakes answered with non-TLS bytes. "managed download proxy" is
 * the stable prefix of the proxy-aware transport's bounded dispositions
 * (unsupported configuration, refused CONNECT, unreachable proxy) so proxy
 * failures reach the same guidance (#7804).
 */
const NETWORK_ERROR_PATTERNS = [
  'econnrefused',
  'etimedout',
  'enotfound',
  'eai_again',
  'enetunreach',
  'econnreset',
  'timeout',
  'cert',
  'ssl',
  MANAGED_PROXY_ERROR_PREFIX.toLowerCase(),
] as const;

export function isNetworkErrorMessage(message: string): boolean {
  const lowered = message.toLowerCase();
  return NETWORK_ERROR_PATTERNS.some((pattern) => lowered.includes(pattern));
}

export class BinaryDownloader {
  private static readonly REPO_OWNER = 'EffortlessMetrics';
  private static readonly REPO_NAME = 'perl-lsp';
  private static readonly BINARY_NAME = 'perllsp';
  /** Release metadata envelope. Real GitHub release JSON is far below this. */
  private static readonly MAX_RELEASE_METADATA_BYTES = 1024 * 1024;
  private lastErrorMessage: string | undefined;
  /**
   * The credential disposition of a release-metadata request that was refused
   * with HTTP 403, if one was. Only that request can carry credentials, so only
   * it can produce a credential-related remedy.
   */
  private releaseMetadata403Disposition: GitHubAuthDisposition | undefined;
  /**
   * True only while this instance is inside its own download run.
   *
   * `checkForUpdateSilent` reaches `fetchReleaseMetadata` too, outside the
   * singleflight contract. Today every caller builds it a fresh downloader, so
   * it cannot reach another run's record — but that is an accident of call-site
   * arrangement, not a rule. Gating the write on the owned run makes it one.
   */
  private ownedDownloadRunActive = false;
  /** The server version that stays in use if the update being installed fails. */
  private keptServerVersion: string | undefined;
  /** Background output dedupe for identical update outcomes (#16804). */
  private readonly updateOutcomeDedupe = getSessionManagedUpdateOutcomeDedupe();

  constructor(
    private readonly context: vscode.ExtensionContext,
    private readonly outputChannel: vscode.OutputChannel,
  ) {}

  getTargetTriple(): string {
    return this.getPlatformTarget();
  }

  getLastErrorMessage(): string | undefined {
    return this.lastErrorMessage;
  }

  /** The GitHub API endpoint that lists this product's releases. */
  private static releasesApiUrl(): string {
    return `${GITHUB_API_ORIGIN}repos/${BinaryDownloader.REPO_OWNER}/${BinaryDownloader.REPO_NAME}/releases`;
  }

  /**
   * Remedy sentence for an HTTP 403 from the release API.
   *
   * "Set GITHUB_TOKEN" is wrong advice for a user who already set one and had
   * it withheld because certificate validation is off (#15493): the setting to
   * change is `http.proxyStrictSSL`, not the environment.
   *
   * The remedy follows the request that was actually refused, not the current
   * settings. A 403 can also come from the archive or checksum download, which
   * never carry credentials; re-enabling certificate validation would not
   * change those, so they keep the generic advice.
   */
  private rateLimitRemedy(): string {
    if (this.releaseMetadata403Disposition === 'withheld_unverified_tls') {
      return (
        'The release check ran without your GitHub token because "http.proxyStrictSSL" is disabled, ' +
        'which turns off certificate validation; re-enable it so the token can be used over a verified connection.'
      );
    }

    // A 403 is not always a rate limit (#16534): proxies, VPNs, and captive
    // portals return 403 too, so name the proxy alongside the rate-limit advice.
    return (
      'This may be a GitHub rate limit: wait a few minutes, or set the GITHUB_TOKEN environment variable to increase your rate limit. ' +
      'A proxy or VPN can also return HTTP 403 — check the "http.proxy" setting if one is configured.'
    );
  }

  async ensureBinary(
    forceDownload = false,
    progressTitle: string = DOWNLOAD_PROGRESS_TITLE,
  ): Promise<string | null> {
    this.lastErrorMessage = undefined;
    const myReason: ManagedInstallReason = forceDownload ? 'force' : 'ensure';

    // Singleflight: if an install is already running, decide whether to
    // join it or run our own afterward. A pending force install always
    // satisfies all callers; an ensure call always joins; a force call
    // that arrives while an ensure is in flight waits for it then runs
    // its own to honor the explicit reinstall intent.
    if (activeManagedInstall) {
      const active = activeManagedInstall;
      const activeReason = active.reason;
      this.outputChannel.appendLine(
        `Managed install already in progress (${activeReason}); ${myReason} call will join.`,
      );
      const joined = await active.promise.catch(() => null);
      if (!forceDownload || activeReason === 'force') {
        this.lastErrorMessage = active.owner.getLastErrorMessage();
        return joined;
      }
      this.outputChannel.appendLine(
        'Joined ensure-install completed; running explicit force-reinstall now.',
      );
    }

    // Clear the 403 record here rather than on entry: a force call that joins
    // an in-flight ensure sits in the await above while that other run records
    // its own metadata disposition. Resetting on entry would both leak that
    // value into this run's remedy and wipe the in-flight run's own record.
    this.releaseMetadata403Disposition = undefined;
    const promise = this.runEnsureBinary(forceDownload, progressTitle);
    activeManagedInstall = { promise, reason: myReason, owner: this };
    try {
      return await promise;
    } finally {
      if (activeManagedInstall && activeManagedInstall.promise === promise) {
        activeManagedInstall = undefined;
      }
    }
  }

  private async runEnsureBinary(
    forceDownload: boolean,
    progressTitle: string = DOWNLOAD_PROGRESS_TITLE,
  ): Promise<string | null> {
    this.ownedDownloadRunActive = true;
    try {
      return await this.runEnsureBinaryInner(forceDownload, progressTitle);
    } finally {
      this.ownedDownloadRunActive = false;
    }
  }

  private async runEnsureBinaryInner(
    forceDownload: boolean,
    progressTitle: string = DOWNLOAD_PROGRESS_TITLE,
  ): Promise<string | null> {
    const config = vscode.workspace.getConfiguration('perl-lsp');
    const channel = config.get<string>('channel', 'latest');
    const versionTag = config.get<string>('versionTag', '');

    // If channel is 'tag' and versionTag is specified, use that specific version
    if (channel === 'tag' && versionTag) {
      this.outputChannel.appendLine(`Using specific version: ${versionTag}`);
    }

    // Check if binary already exists
    const existingPath = this.getLocalBinaryPath();
    if (!forceDownload && existingPath && fs.existsSync(existingPath)) {
      this.outputChannel.appendLine(`Using existing binary: ${existingPath}`);
      return existingPath;
    }

    if (forceDownload && existingPath && fs.existsSync(existingPath)) {
      this.outputChannel.appendLine(`Refreshing existing binary: ${existingPath}`);
    }

    // Show status bar while downloading
    const statusBar = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 100);
    statusBar.text = '$(sync~spin) Perl LSP: downloading binary...';
    statusBar.tooltip = 'Downloading Perl Language Server... Click to show logs';
    statusBar.command = 'perl-lsp.showOutput';
    statusBar.show();

    // Download binary
    try {
      // No eager Windows 10 ARM64 rejection here. Whether emulation is even
      // needed depends on whether the target release carries a native ARM64
      // asset, which is not known until the release is fetched; rejecting up
      // front refused installs that would have succeeded natively (#6196).
      return await this.downloadWithProgress(progressTitle, forceDownload);
    } catch (error: unknown) {
      const errorMsg = error instanceof Error ? error.message : String(error);
      this.lastErrorMessage = errorMsg;
      if (isDownloadCancellationMessage(errorMsg)) {
        this.outputChannel.appendLine(`Download cancelled: ${errorMsg}`);
        void vscode.window.showInformationMessage('Perl LSP download cancelled.');
        return null;
      }
      if (error instanceof ManagedCacheMutationBusyError) {
        this.outputChannel.appendLine(`Managed cache busy: ${errorMsg}`);
        void vscode.window.showWarningMessage(
          'perl-lsp: Another window is installing or updating the managed server binary. Try again shortly.',
        );
        return null;
      }
      if (error instanceof ManagedCacheMutationCancelledError) {
        throw new Error('Download cancelled');
      }
      this.outputChannel.appendLine(`Managed binary install failed: ${errorMsg}`);

      const manualInstallUrl = 'https://github.com/EffortlessMetrics/perl-lsp#install';
      const manualInstallNote =
        'To use a manually installed binary, set the "perl-lsp.serverPath" setting to its path.';

      let message: string;
      let buttons: string[];

      if (
        errorMsg.includes('Managed binary was downloaded and verified, but selecting it failed')
      ) {
        message = `perl-lsp: ${errorMsg} Check the Perl Language Server output and retry the update.`;
        buttons = ['View Logs'];
      } else if (errorMsg.includes('Windows ARM64 x64 emulation')) {
        message = `perl-lsp: ${errorMsg} ${manualInstallNote}`;
        buttons = ['Install Manually', 'View Logs'];
      } else if (isNetworkErrorMessage(errorMsg)) {
        // Network connectivity failure — connection, DNS, proxy, VPN, firewall,
        // or TLS interception (#16534).
        message =
          'perl-lsp: Binary download failed — network unreachable. ' +
          "Check your connection, VPN, or proxy, then run 'Perl: Reinstall Server Binary' to retry. " +
          manualInstallNote;
        buttons = ['Open Proxy Settings', 'Install Manually'];
      } else if (errorMsg.includes('No binary found for platform')) {
        // Architecture or OS not supported by the release
        const platformMatch = /platform:\s*([^\s.]+)/.exec(errorMsg);
        const platformStr = platformMatch?.[1] ?? 'your platform';
        if (this.isTermuxEnvironment() || platformStr.includes('linux-android')) {
          message =
            `perl-lsp: No pre-built binary for ${platformStr} (Termux/Android). ` +
            'Install from source in Termux (for example: pkg install rust && cargo install --locked --path crates/perllsp), then configure perl-lsp.serverPath. ' +
            manualInstallNote;
        } else {
          message =
            `perl-lsp: No pre-built binary for ${platformStr}. ` +
            'Build from source or download a compatible binary manually. ' +
            manualInstallNote;
        }
        buttons = ['Install Manually'];
      } else if (errorMsg.includes('HTTP 403')) {
        // GitHub rejection or network-path refusal. The banner follows the
        // remedy: a withheld credential is not a rate-limit story, so it must
        // not be labelled as one, and a plain 403 is not always a rate limit
        // either (#16534).
        const withheldCredential = this.releaseMetadata403Disposition === 'withheld_unverified_tls';
        const banner = withheldCredential
          ? 'perl-lsp: Download blocked (HTTP 403 — request was unauthenticated).'
          : 'perl-lsp: Download blocked (HTTP 403 — blocked by GitHub or your network/proxy).';
        message = `${banner} ${this.rateLimitRemedy()} ${manualInstallNote}`;
        buttons = ['Install Manually', 'View Logs'];
      } else if (errorMsg.includes('HTTP 404')) {
        // Release or asset not found
        message =
          'perl-lsp: Binary not found (HTTP 404). ' +
          'The release asset may not exist yet for this platform. ' +
          manualInstallNote;
        buttons = ['Install Manually', 'View Logs'];
      } else if (
        errorMsg.includes('No SHA256SUMS file found') ||
        errorMsg.includes('not found in SHA256SUMS') ||
        errorMsg.includes('Conflicting checksum entries') ||
        errorMsg.includes('Malformed checksum entry')
      ) {
        // Checksum metadata is absent or invalid (#16532): the downloaded
        // bytes were never judged, so do not imply corruption. Name the
        // manifest and the mirror setting that usually owns the gap.
        message =
          'perl-lsp: Download blocked — checksum metadata is missing or invalid. ' +
          'The release (or the "perl-lsp.downloadBaseUrl" mirror) does not provide a usable SHA256SUMS manifest entry for this archive. ' +
          'Fix the mirror configuration, wait for the release to be completed, or install manually. ' +
          manualInstallNote;
        buttons = ['Install Manually', 'View Logs'];
      } else if (errorMsg.toLowerCase().includes('checksum')) {
        // Genuine verification failure — a verdict on the bytes themselves.
        // Offer the retry the message already asks for (#16532); the
        // singleflight makes a force re-entry safe.
        message =
          'perl-lsp: Checksum verification failed — download may be corrupted. ' +
          'Please retry; if this persists, install manually. ' +
          manualInstallNote;
        buttons = ['Retry Download', 'Install Manually', 'View Logs'];
      } else if (
        errorMsg.includes('tar') ||
        errorMsg.includes('unzip') ||
        errorMsg.includes('extract')
      ) {
        // Archive extraction failure
        message =
          'perl-lsp: Archive extraction failed. ' +
          'Ensure tar (Linux/macOS) or the built-in zip support (Windows) is working. ' +
          manualInstallNote;
        buttons = ['Install Manually', 'View Logs'];
      } else {
        // Generic fallback — always surface the manual install path
        message =
          `perl-lsp: Binary download failed — ${errorMsg.split('\n')[0]}. ` + manualInstallNote;
        buttons = ['Install Manually', 'View Logs'];
      }

      if (this.keptServerVersion !== undefined) {
        const kept = `perllsp ${this.keptServerVersion} is still installed and in use.`;
        this.outputChannel.appendLine(`[update-check] ${kept}`);
        message = `${message} ${kept}`;
      }

      vscode.window.showErrorMessage(message, ...buttons).then((choice: string | undefined) => {
        if (choice === 'Install Manually') {
          vscode.env.openExternal(vscode.Uri.parse(manualInstallUrl));
        } else if (choice === 'Open Proxy Settings') {
          vscode.commands.executeCommand('workbench.action.openSettings', 'http.proxy');
        } else if (choice === 'View Logs') {
          this.outputChannel.show();
        } else if (choice === 'Retry Download') {
          // Reinstall owns the health check and lifecycle restart. A detached
          // ensureBinary call can install bytes after its caller has stopped.
          void vscode.commands.executeCommand('perl-lsp.reinstall');
        }
      });

      return null;
    } finally {
      statusBar.dispose();
    }
  }

  private async downloadWithProgress(
    progressTitle: string = DOWNLOAD_PROGRESS_TITLE,
    forceDownload = false,
  ): Promise<string> {
    return vscode.window.withProgress(
      {
        location: vscode.ProgressLocation.Notification,
        title: progressTitle,
        cancellable: true,
      },
      async (progress, token) => {
        // Get latest release info
        progress.report({ increment: 0, message: 'Fetching release information...' });
        // Pass the progress token so a cancel during the metadata request is
        // observed while it is in flight, not only after it returns.
        const release = await this.getLatestRelease(30000, token);

        if (token.isCancellationRequested) {
          throw new Error('Download cancelled');
        }

        // Determine platform and architecture
        let target = this.getPlatformTarget();
        // Non-null only when the selected target needs a host compatibility
        // shim to run. It is part of the candidate's storage identity, because
        // an emulated candidate is not interchangeable with a native one.
        let emulation: ManagedEmulation | null = null;

        // Try multiple naming patterns for our release format
        const ext = process.platform === 'win32' ? '.zip' : '.tar.gz';

        // Windows ARM64 is the one target whose choice depends on what this
        // release actually carries: prefer the native build, fall back to x64
        // emulation when it is absent. Resolved here because this is the first
        // point with the release's asset list in hand.
        if (release.internal && process.platform === 'win32' && process.arch === 'arm64') {
          // Internal mirrors historically served the x64 archive for ARM64.
          // Synthetic metadata cannot establish which mirror files really
          // exist, so do not let the native preference turn a working mirror
          // into an unverified ARM64 URL.
          target = WINDOWS_X64_TARGET;
          emulation = 'windows-arm64-emulation';
        } else if (process.platform === 'win32' && process.arch === 'arm64') {
          const selection = selectWindowsArm64Target(release.assets, release.tag_name, ext);
          this.outputChannel.appendLine(`Windows ARM64: ${selection.reason}`);
          if (selection.error) {
            throw new Error(selection.error);
          }
          target = selection.target;
          emulation = selection.emulated ? 'windows-arm64-emulation' : null;
        }

        const compatibilityKey = buildManagedCompatibilityKey({ target, emulation });
        if (compatibilityKey === null) {
          throw new Error(
            `Refusing to install: "${target}" is not a canonical compatibility target, ` +
              'so managed state cannot be namespaced safely.',
          );
        }

        const assetName = findReleaseAssetName(release.assets, release.tag_name, target, ext);
        const asset = assetName ? release.assets.find((a) => a.name === assetName) : undefined;

        if (!asset || !assetName) {
          const availableAssets = release.assets.map((a) => a.name).join(', ');
          this.outputChannel.appendLine(`Target platform: ${target}`);
          this.outputChannel.appendLine(`Available assets: ${availableAssets}`);
          if (target.includes('unknown-linux-')) {
            this.outputChannel.appendLine(
              'Linux binary selection: most distributions use gnu/glibc; Alpine Linux and musl containers use musl. ' +
                'Override with perl-lsp.linuxLibc if auto-detection chose the wrong target.',
            );
          }
          throw new Error(
            `No binary found for platform: ${target}. Available assets: ${availableAssets}`,
          );
        }

        // Security check: Validate asset name to prevent path traversal
        if (!/^[a-zA-Z0-9_.-]+$/.test(assetName) || assetName.includes('..')) {
          throw new Error(`Invalid asset name detected: ${assetName}`);
        }

        this.outputChannel.appendLine(`Found matching asset: ${assetName}`);

        const baseDir = this.getManagedBaseDirForKey(compatibilityKey);
        if (!fs.existsSync(baseDir)) {
          fs.mkdirSync(baseDir, { recursive: true });
        }

        const mutationOperation = forceDownload ? 'repair' : 'install';
        const cacheLock = await acquireManagedCacheMutationLock(
          baseDir,
          buildManagedCacheMutationAttempt(compatibilityKey, mutationOperation),
          { isCancelled: () => token.isCancellationRequested },
        );

        try {
          if (!forceDownload) {
            const reused = this.getLocalBinaryPath();
            if (reused && fs.existsSync(reused)) {
              this.outputChannel.appendLine(
                `Using existing managed binary after cross-process cache lock: ${reused}`,
              );
              return reused;
            }
          }

          // Find checksum file (SHA256SUMS file contains all checksums)
          const checksumAsset = release.assets.find((a) => a.name === 'SHA256SUMS');

          // Download to temp directory
          const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-'));
          const archivePath = path.join(tempDir, assetName);

          try {
            // Download binary archive
            progress.report({ increment: 10, message: 'Downloading binary...' });
            await this.downloadFile(
              asset.browser_download_url,
              archivePath,
              30000,
              5,
              MANAGED_ARCHIVE_MAX_COMPRESSED_BYTES,
              token,
            );

            if (token.isCancellationRequested) {
              throw new Error('Download cancelled');
            }

            // Download and verify checksum (required for security)
            if (!checksumAsset) {
              throw new Error('Security check failed: No SHA256SUMS file found in release assets.');
            }

            progress.report({ increment: 40, message: 'Verifying checksum...' });
            const checksumPath = path.join(tempDir, 'SHA256SUMS');
            await this.downloadFile(
              checksumAsset.browser_download_url,
              checksumPath,
              30000,
              5,
              MANAGED_CHECKSUM_FILE_MAX_BYTES,
              token,
            );

            // Find the checksum entry for our file
            const sumsEntry = lookupSha256SumsDigest(
              fs.readFileSync(checksumPath, 'utf8'),
              assetName,
            );

            let expectedChecksum: string;
            switch (sumsEntry.status) {
              case 'found':
                expectedChecksum = sumsEntry.digest;
                break;
              case 'conflicting':
                throw new Error(
                  `Security check failed: Conflicting checksum entries for ${assetName} in SHA256SUMS.`,
                );
              case 'malformed':
                throw new Error(
                  `Security check failed: Malformed checksum entry for ${assetName} in SHA256SUMS.`,
                );
              case 'absent':
                throw new Error(
                  `Security check failed: Checksum for ${assetName} not found in SHA256SUMS file.`,
                );
            }
            const actualChecksum = await this.calculateSHA256(archivePath);

            if (expectedChecksum !== actualChecksum) {
              throw new Error(
                'Security check failed: Checksum verification failed (file may be corrupted or tampered with).',
              );
            }
            this.outputChannel.appendLine('Checksum verified successfully');

            // Inspect then extract only the documented executables (#7432).
            progress.report({ increment: 30, message: 'Extracting binary...' });
            const extractDir = path.join(tempDir, 'extracted');
            const format = assetName.endsWith('.zip')
              ? 'zip'
              : assetName.endsWith('.tar.gz')
                ? 'tar.gz'
                : null;
            if (format === null) {
              throw new Error(`Unsupported archive format: ${assetName}`);
            }
            if (token.isCancellationRequested) {
              throw new Error('Download cancelled');
            }
            const extracted = await extractManagedArchive({
              archivePath,
              extractDir,
              format,
              windows: format === 'zip',
              cancellationToken: token,
            });
            const extractedBinary = extracted.serverPath;

            // Move to final location. Each install lands in a unique
            // versioned dir so a forced reinstall while perllsp.exe is
            // running does not have to overwrite the running file. The
            // active install is selected by an atomically-committed
            // pointer file at the base dir.
            progress.report({ increment: 15, message: 'Installing binary...' });
            const installDirName = this.buildVersionedInstallDirName(release.tag_name);
            const installDir = path.join(baseDir, installDirName);
            fs.mkdirSync(installDir, { recursive: true });
            this.writeInstallTargetRecord(installDir, compatibilityKey, target, emulation);

            const binaryName = process.platform === 'win32' ? 'perllsp.exe' : 'perllsp';
            const finalPath = path.join(installDir, binaryName);

            await copyManagedFileWithRetry(extractedBinary, finalPath, 'perllsp', (message) =>
              this.outputChannel.appendLine(message),
            );

            // Make executable on Unix
            if (process.platform !== 'win32') {
              fs.chmodSync(finalPath, 0o755);
            }

            // Best-effort: copy perl-dap when the archive carried exactly one.
            const dapName = process.platform === 'win32' ? 'perl-dap.exe' : 'perl-dap';
            const extractedDap = extracted.dapPath;
            let installedDapPath: string | null = null;
            if (extractedDap) {
              const dapDest = path.join(installDir, dapName);
              try {
                await copyManagedFileWithRetry(extractedDap, dapDest, 'perl-dap', (message) =>
                  this.outputChannel.appendLine(message),
                );
                if (process.platform !== 'win32') {
                  fs.chmodSync(dapDest, 0o755);
                }
                installedDapPath = dapDest;
                this.outputChannel.appendLine(`Debug adapter installed to: ${dapDest}`);
              } catch (e) {
                this.outputChannel.appendLine(`Note: could not install perl-dap: ${e}`);
              }
            }

            // Mint the immutable candidate identity from the verified bytes
            // (#10083): the archive checksum stands in for the release topology
            // digest, and the installed binaries' digests bind the candidate to
            // exactly the bytes this host will launch.
            const perllspDigest = await this.calculateSHA256(finalPath);
            const dapDigest =
              installedDapPath === null ? null : await this.calculateSHA256(installedDapPath);
            const manifest = writeInstalledManagedCandidateManifest(
              installDir,
              {
                release: release.tag_name,
                version: release.tag_name,
                target,
                topology_digest: actualChecksum,
                perllsp_digest: perllspDigest,
                perl_dap_digest: dapDigest,
              },
              (message) => this.outputChannel.appendLine(`Note: ${message}`),
            );

            // Atomically activate the new install. The legacy `current` dir
            // pointer stays authoritative for path resolution and rollback;
            // the versioned selection record alongside it gives collectors and
            // host selection the policy-governed view. Stale generations are
            // then pruned only through the landed retention policy.
            if (!this.commitVersionedInstall(installDirName, compatibilityKey, manifest)) {
              throw new Error(
                'Managed binary was downloaded and verified, but selecting it failed; the current selection was not changed.',
              );
            }
            this.collectStaleManagedCandidates(baseDir);

            progress.report({ increment: 5, message: 'Complete!' });
            this.outputChannel.appendLine(`Binary installed to: ${finalPath}`);

            return finalPath;
          } finally {
            // Clean up temp directory
            try {
              fs.rmSync(tempDir, { recursive: true, force: true });
            } catch (e) {
              this.outputChannel.appendLine(`Failed to clean up temp dir: ${e}`);
            }
          }
        } finally {
          cacheLock.release();
        }
      },
    );
  }

  /**
   * Select the managed release to download (#9925).
   *
   * Every managed route (first-use, repair, explicit and silent update
   * checks) funnels through here, and this method funnels every selection
   * through the one `selectManagedRelease` implementation (#9924). Transport
   * stays bounded (`fetchBoundedJson`); the GitHub `/releases/latest`
   * convenience endpoint and route-local first-element picks are gone — the
   * list endpoint feeds the selector for both `stable` and `latest`, and the
   * tag route's exact-tag response is validated by the selector instead of
   * being trusted blindly.
   */
  private async getLatestRelease(
    timeoutMs = 30000,
    cancellationToken?: vscode.CancellationToken,
  ): Promise<Release> {
    const config = vscode.workspace.getConfiguration('perl-lsp');
    const channelSetting = config.get<string>('channel', 'latest');
    const versionTag = config.get<string>('versionTag', '');
    const downloadBaseUrl = config.get<string>('downloadBaseUrl', '');

    // Handle internal base URL hosting. A pinned tag channel with no tag
    // refuses here too (#16533): substituting 'latest' would silently
    // unpin the user, so use the GitHub route's actionable remedy.
    if (downloadBaseUrl) {
      if (channelSetting === 'tag' && (versionTag ?? '').trim() === '') {
        throw new Error(EMPTY_TAG_PIN_REMEDY);
      }
      return this.getInternalRelease(downloadBaseUrl, versionTag || 'latest');
    }

    if (channelSetting !== 'stable' && channelSetting !== 'latest' && channelSetting !== 'tag') {
      throw new Error(
        `Unknown perl-lsp.channel ${JSON.stringify(channelSetting)}; expected stable, latest, or tag.`,
      );
    }
    const channel: ManagedReleaseChannel = channelSetting;

    // A pinned tag only takes effect on the tag channel (#16533). A user who
    // set versionTag expecting a pin must not silently keep tracking the
    // recency channel, so say so once per session.
    if (versionTag && channel !== 'tag' && !versionTagIgnoredWarningShown) {
      versionTagIgnoredWarningShown = true;
      this.outputChannel.appendLine(
        `[config] perl-lsp.versionTag "${versionTag}" is ignored unless perl-lsp.channel is "tag" ` +
          `(current channel: "${channel}"). Set channel to "tag" to pin this release.`,
      );
    }

    const expectation = this.managedReleaseExpectation();
    const isWindowsArm64 = process.platform === 'win32' && process.arch === 'arm64';
    // On Windows ARM64 a release can serve this host natively or through the
    // documented x64 emulation asset; the per-release choice stays with
    // selectWindowsArm64Target after selection (#9844 boundary).
    const assetTargetCandidates = isWindowsArm64
      ? [WINDOWS_ARM64_TARGET, WINDOWS_X64_TARGET]
      : [expectation.target];
    const archiveExtension = process.platform === 'win32' ? '.zip' : '.tar.gz';

    let url = '';
    if (channel === 'tag') {
      if (versionTag) {
        // Get specific release by tag. The tag is user configuration, so it is
        // encoded before it reaches the API path.
        url = `${BinaryDownloader.releasesApiUrl()}/tags/${encodeURIComponent(versionTag)}`;
      }
      // A tag channel without versionTag performs no fetch: the selector's
      // closed policy owns that refusal instead of a silent channel fallback.
    } else {
      // One list endpoint feeds the selector for both stable and latest.
      url = BinaryDownloader.releasesApiUrl();
    }

    let releases: Release[] = [];
    if (url) {
      let parsed: unknown;
      try {
        parsed = await this.fetchReleaseMetadata(url, timeoutMs, cancellationToken);
      } catch (error) {
        if (channel === 'tag' && isMissingReleaseRecordError(error)) {
          // On the exact-tag route a 404 means the configured pin has no
          // release record (#16533) — not that the project publishes nothing.
          // Name the pin so the one wrong setting is identifiable; the
          // selector's own refusal is unreachable because the 404 throws
          // before selection.
          throw new Error(
            `No release found for the configured tag "${versionTag}"; check the perl-lsp.versionTag setting.`,
          );
        }
        throw error;
      }
      if (channel === 'tag') {
        if (!isReleaseShape(parsed)) {
          throw new Error('Release metadata response has an invalid schema');
        }
        releases = [parsed];
      } else {
        if (!Array.isArray(parsed)) {
          throw new Error('Release metadata response has an invalid schema');
        }
        // One malformed legacy entry must not abort every managed route:
        // entries without a trustworthy tag/asset shape are quarantined out
        // of the candidate set and logged, matching the adapter's treatment
        // of unparseable tags.
        const malformed = parsed.filter((entry) => !isReleaseShape(entry)).length;
        if (malformed > 0) {
          this.outputChannel.appendLine(
            `Managed release metadata: quarantined ${malformed} malformed list entr${malformed === 1 ? 'y' : 'ies'}.`,
          );
        }
        releases = parsed.filter(isReleaseShape);
      }
    }

    const conversion = toManagedReleaseRecords(
      releases,
      expectation,
      assetTargetCandidates,
      archiveExtension,
      findReleaseAssetName,
      channel,
    );
    if (conversion.droppedTags.length > 0) {
      this.outputChannel.appendLine(
        `Managed release metadata: quarantined unparseable tag(s): ${conversion.droppedTags.join(', ')}`,
      );
    }
    const selection = selectManagedRelease({
      expectation,
      channel,
      explicitTag: channel === 'tag' && versionTag ? versionTag : undefined,
      releases: conversion.records,
    });
    if (selection.kind === 'refused') {
      throw new Error(describeManagedReleaseRefusal(selection, channel));
    }

    const selected = releases.find((release) => release.tag_name === selection.release.tagName);
    if (!selected) {
      throw new Error('Release metadata response has an invalid schema');
    }
    this.outputChannel.appendLine(
      `Managed release selected: ${selected.tag_name} (reason: ${selection.reason})`,
    );
    return selected;
  }

  /** Extension identity facts for the managed-release expectation. */
  private managedReleaseExpectation(): ManagedReleaseExpectation {
    const packageJSON = (this.context.extension?.packageJSON ?? {}) as {
      publisher?: string;
      name?: string;
      version?: string;
    };
    const extensionId =
      packageJSON.publisher && packageJSON.name
        ? `${packageJSON.publisher}.${packageJSON.name}`
        : 'unknown';
    return buildManagedReleaseExpectation({
      extensionId,
      extensionVersion: packageJSON.version ?? 'unknown',
      hostTarget:
        process.platform === 'win32' && process.arch === 'arm64'
          ? WINDOWS_ARM64_TARGET
          : this.getPlatformTarget(),
    });
  }

  private async fetchReleaseMetadata(
    url: string,
    timeoutMs: number,
    cancellationToken?: vscode.CancellationToken,
  ): Promise<unknown> {
    // Case-insensitive: URL normalization lowercases the scheme, so the
    // transport and the redirect-downgrade guard must classify `HTTPS://`
    // identically instead of trusting the raw string's case.
    const isHttps = /^https:/i.test(url);
    const httpConfig = vscode.workspace.getConfiguration('http');
    const proxyStrictSSL = httpConfig.get<boolean>('proxyStrictSSL', true);
    const authDisposition = resolveGitHubAuthDisposition({
      url,
      hasToken: readGitHubToken() !== undefined,
      strictTls: proxyStrictSSL,
    });
    if (authDisposition === 'withheld_unverified_tls') {
      // Record the reason, never the credential.
      this.outputChannel.appendLine(
        'Managed release metadata: GitHub credentials withheld because "http.proxyStrictSSL" is disabled, ' +
          'which turns off certificate validation. The request proceeds unauthenticated under the anonymous rate limit.',
      );
    }
    const options = {
      headers: githubApiHeaders(authDisposition),
      rejectUnauthorized: proxyStrictSSL,
    };

    let parsed: unknown;
    try {
      parsed = await fetchBoundedJson<unknown>({
        requestFactory: (listener) => this.httpGet(isHttps, url, options, listener),
        timeoutMs,
        maxBytes: BinaryDownloader.MAX_RELEASE_METADATA_BYTES,
        cancellationToken,
        operationName: 'Release fetch',
      });
    } catch (error) {
      // Preserve the established message for a missing release.
      if (error instanceof BoundedJsonStatusError && error.statusCode === 404) {
        throw new Error('No releases found');
      }
      if (
        error instanceof BoundedJsonStatusError &&
        error.statusCode === 403 &&
        this.ownedDownloadRunActive
      ) {
        // Remember the credential decision this refused request actually used.
        // A later 403 from the archive or checksum download is a different
        // request that never carries credentials, so it must not inherit this.
        // Only a download run reports a remedy, so only a download run records
        // one: a silent update check must not write into that run's state.
        this.releaseMetadata403Disposition = authDisposition;
      }
      throw error;
    }

    if (parsed && typeof parsed === 'object' && !Array.isArray(parsed) && 'message' in parsed) {
      const message = (parsed as { message?: unknown }).message;
      if (typeof message === 'string') {
        if (message.includes('Not Found')) {
          throw new Error('No releases found');
        }
        throw new Error(`GitHub API error: ${message}`);
      }
    }
    return parsed;
  }

  private async getInternalRelease(baseUrl: string, version: string): Promise<Release> {
    // For internal hosting, create a synthetic release object
    // This assumes the internal server hosts files directly without GitHub API
    const normalizedBaseUrl = baseUrl.endsWith('/') ? baseUrl.slice(0, -1) : baseUrl;
    const ext = process.platform === 'win32' ? '.zip' : '.tar.gz';
    const isWindowsArm64 = process.platform === 'win32' && process.arch === 'arm64';
    const targets = isWindowsArm64
      ? [WINDOWS_ARM64_TARGET, WINDOWS_X64_TARGET]
      : [this.getPlatformTarget()];

    // Try multiple naming patterns that might be used internally
    const possibleFilenames = [
      ...targets.flatMap((target) => buildBinaryAssetCandidateNames(version, target, ext)),
      `perllsp${ext}`,
      `perl-lsp${ext}`,
    ];

    // Create synthetic release with all possible asset URLs
    const assets: ReleaseAsset[] = possibleFilenames.map((filename) => ({
      name: filename,
      browser_download_url: `${normalizedBaseUrl}/${filename}`,
    }));

    // Add potential checksum file
    assets.push({
      name: 'SHA256SUMS',
      browser_download_url: `${normalizedBaseUrl}/SHA256SUMS`,
    });

    return {
      tag_name: version,
      internal: true,
      assets,
    };
  }

  private async downloadFile(
    url: string,
    dest: string,
    timeoutMs = 30000,
    maxRedirects = 5,
    maxBytes = MANAGED_ARCHIVE_MAX_COMPRESSED_BYTES,
    cancellationToken?: vscode.CancellationToken,
  ): Promise<void> {
    try {
      const parsedUrl = new URL(url);

      if (parsedUrl.protocol !== 'http:' && parsedUrl.protocol !== 'https:') {
        throw new Error(
          `Unsupported protocol: ${parsedUrl.protocol}. Only HTTP and HTTPS are allowed.`,
        );
      }

      // Check for local addresses (full IPv4 loopback range 127.0.0.0/8)
      // Note: URL.hostname normalizes IPv6 addresses and never includes brackets
      const ipv4LoopbackRegex = /^127(?:\.(?:25[0-5]|2[0-4][0-9]|[01]?[0-9][0-9]?)){3}$/;
      const isLocal =
        ['localhost', '::1'].includes(parsedUrl.hostname) ||
        parsedUrl.hostname.endsWith('.localhost') ||
        ipv4LoopbackRegex.test(parsedUrl.hostname);

      if (parsedUrl.protocol === 'http:' && !isLocal) {
        throw new Error(
          `Security violation: Insecure HTTP download prevented for remote host: ${parsedUrl.hostname}. Use HTTPS or a local server.`,
        );
      }
    } catch (e) {
      if (
        e instanceof Error &&
        (e.message.startsWith('Unsupported protocol') || e.message.startsWith('Security violation'))
      ) {
        throw e;
      }
      throw new Error(
        `Invalid URL format: ${url}. Error: ${e instanceof Error ? e.message : String(e)}`,
      );
    }

    const httpConfig = vscode.workspace.getConfiguration('http');
    const proxyStrictSSL = httpConfig.get<boolean>('proxyStrictSSL', true);
    const options = {
      headers: { 'User-Agent': 'vscode-perl-lsp' },
      rejectUnauthorized: proxyStrictSSL,
    };
    // Case-insensitive: URL normalization lowercases the scheme, so the
    // HTTPS→HTTP redirect-downgrade guard below must classify `HTTPS://`
    // identically to the transport instead of trusting the raw string's case.
    const isHttps = /^https:/i.test(url);
    const bounded: Parameters<typeof downloadBoundedFile>[0] = {
      requestFactory: (listener) => this.httpGet(isHttps, url, options, listener),
      dest,
      timeoutMs,
      maxBytes,
      operationName: 'Archive download',
      maxRedirects,
      followRedirect: async (location, remainingRedirects) => {
        // Location may be relative (RFC 7231 §7.1.2): resolve it against the
        // URL this hop was made for instead of feeding a baseless reference to
        // the next downloadFile, which threw `Invalid URL format` (#7804).
        let resolvedRedirect: URL;
        try {
          resolvedRedirect = new URL(location, url);
        } catch {
          throw new Error(
            `Security violation: Redirect location is not a resolvable URL: ${redactCredentialUrl(location)}`,
          );
        }
        if (resolvedRedirect.protocol !== 'http:' && resolvedRedirect.protocol !== 'https:') {
          throw new Error(
            `Security violation: Redirect to unsupported protocol: ${resolvedRedirect.protocol}`,
          );
        }
        if (isHttps && resolvedRedirect.protocol === 'http:') {
          throw new Error('Security violation: Redirect from HTTPS to HTTP prevented');
        }
        await this.downloadFile(
          resolvedRedirect.toString(),
          dest,
          timeoutMs,
          remainingRedirects,
          maxBytes,
          cancellationToken,
        );
      },
      createWriteStream: (filePath) => this.createWriteStream(filePath),
      removePartialFile: (filePath) => this.removePartialFile(filePath),
    };
    if (cancellationToken !== undefined) {
      bounded.cancellationToken = cancellationToken;
    }
    await downloadBoundedFile(bounded);
  }

  /**
   * Transport seam: the actual network GET. Routes every managed request
   * through the proxy-aware transport (#7804/#7851) so release metadata and
   * artifact fetches share one proxy resolution, TLS policy, and failure
   * classification. Extracted so tests can stub it without mocking Node's
   * `http`/`https` core modules (whose `get` exports are non-configurable).
   */
  private httpGet(
    isHttps: boolean,
    url: string,
    options: https.RequestOptions,
    callback: (response: http.IncomingMessage) => void,
  ): http.ClientRequest {
    return createManagedHttpRequest({
      isHttps,
      url,
      options,
      callback,
      proxySources: this.managedProxySources(),
    });
  }

  /**
   * The supported VS Code proxy sources for the managed transport, read from
   * the `http.*` settings once per request. The transport itself resolves the
   * route with VS Code's documented precedence (`http.noProxy`/`NO_PROXY`,
   * then `http.proxy`, then the proxy environment variables) so plain-Node
   * contexts and the patched extension host agree on one authority.
   */
  private managedProxySources(): ManagedProxySources {
    const httpConfig = vscode.workspace.getConfiguration('http');
    const settingProxyUrl = httpConfig.get<string>('proxy', '').trim();
    const settingNoProxy = httpConfig.get<string[]>('noProxy', []);
    return {
      settingProxyUrl: settingProxyUrl || undefined,
      settingNoProxy: Array.isArray(settingNoProxy) ? settingNoProxy : undefined,
      env: process.env,
    };
  }

  private createWriteStream(dest: string): fs.WriteStream {
    return fs.createWriteStream(dest);
  }

  private async removePartialFile(dest: string): Promise<void> {
    unlinkPartialDownloadDest(dest);
  }

  private async calculateSHA256(filePath: string): Promise<string> {
    return new Promise((resolve, reject) => {
      const hash = crypto.createHash('sha256');
      const stream = fs.createReadStream(filePath);

      stream.on('data', (data) => hash.update(data));
      stream.on('end', () => resolve(hash.digest('hex')));
      stream.on('error', reject);
    });
  }

  // No `release` parameter: target selection no longer depends on the OS
  // build. The Windows 11 floor moved to selectWindowsArm64Target, where it
  // gates only the x64 emulation fallback (#6196).
  private getPlatformTarget(): string {
    return resolvePlatformTarget(
      (message) => this.outputChannel.appendLine(message),
      this.platformDetectionSeams(),
    );
  }

  private getLinuxLibcTarget(): 'gnu' | 'musl' {
    return resolveLinuxLibcTarget(
      (message) => this.outputChannel.appendLine(message),
      this.platformDetectionSeams(),
    );
  }

  /**
   * Routes module-level target resolution back through this instance's own
   * probe methods, so overriding a probe overrides every decision that
   * consumes it.
   */
  private platformDetectionSeams(): PlatformDetectionSeams {
    return {
      isTermux: () => this.isTermuxEnvironment(),
      isAndroid: () => this.isAndroidEnvironment(),
      detectMusl: () => this.detectMusl(),
    };
  }

  private isAndroidEnvironment(): boolean {
    return isAndroidEnvironment();
  }

  private detectMusl(): boolean {
    return detectMusl();
  }

  private isTermuxEnvironment(): boolean {
    return isTermuxEnvironment();
  }

  /**
   * Root for managed installs owned by this host's preferred compatibility key:
   * `globalStorage/.../managed/<compatibility-key>/`. Inside it, the active
   * install is selected by the `current` pointer file.
   *
   * This is the *write* root. Resolution walks every admissible key, because a
   * Windows ARM64 host may legitimately hold a native or an emulated candidate.
   */
  private getManagedBaseDir(): string {
    return this.getManagedBaseDirForKey(this.getHostCompatibilityKey());
  }

  private getHostCompatibilityKey(): string {
    const keys = hostManagedCompatibilityKeys(
      (message) => this.outputChannel.appendLine(message),
      this.platformDetectionSeams(),
    );
    // resolvePlatformTarget always yields a canonical triple, so the preferred
    // key is present for every host the extension supports. The fallback keeps
    // an exotic platform string out of the shared namespace root rather than
    // silently writing managed state somewhere unnamed.
    return keys[0] ?? UNSUPPORTED_COMPATIBILITY_KEY;
  }

  private getManagedBaseDirForKey(key: string): string {
    return (
      managedNamespaceDir(this.context.globalStorageUri.fsPath, key) ??
      path.join(this.context.globalStorageUri.fsPath, 'managed', UNSUPPORTED_COMPATIBILITY_KEY)
    );
  }

  /**
   * Resolves the active managed install directory for this host.
   *
   * Admissible keys are walked in preference order. A namespace carrying a
   * policy-governed selection record resolves through the landed host
   * selection policy (#10083); namespaces without one (installs from before
   * that wiring) keep the pointer-based check. When no compatibility-scoped
   * namespace is populated, a pre-#9847 install may be adopted, but only
   * after its own bytes are revalidated against the key — path shape alone
   * never promotes legacy bytes (#9847).
   */
  private static readActiveManagedInstallDir(context: vscode.ExtensionContext): string | null {
    const keys = hostManagedCompatibilityKeys();
    const sessionId = vscode.env.sessionId;
    for (const key of keys) {
      const baseDir = managedNamespaceDir(context.globalStorageUri.fsPath, key);
      if (baseDir === null) {
        continue;
      }
      const governed = BinaryDownloader.resolvePolicyGovernedInstallDir(baseDir, key, sessionId);
      if (governed !== 'no-policy-record' && governed !== 'refused') {
        return governed;
      }
      // A namespace without a policy record keeps the legacy pointer
      // behavior. A namespace WITH one is policy-governed: a refusal must
      // not silently launch a candidate through the pointer the policy just
      // declined, so the key is skipped and resolution continues (#10083).
      if (governed === 'no-policy-record') {
        const active = BinaryDownloader.readPointedInstallDir(baseDir);
        if (active !== null && BinaryDownloader.installMatchesKey(active, key)) {
          return active;
        }
      }
    }
    return BinaryDownloader.adoptLegacyManagedInstallDir(context, keys);
  }

  /**
   * Resolves one namespace's active install dir through the landed
   * host-selection policy when the namespace carries a
   * `managed_current_selection.v1` record (#10083).
   *
   * A session holding a `live` host reference stays bound to the exact
   * candidate it launched (`bound_running`) even after another writer moved
   * the shared default; fresh resolutions take `selected_current`, or the
   * caller's most recently installed compatible candidate when current is
   * unusable. Every other outcome is a refusal, never a pointer fallback:
   * `restart_required` must not silently rebind a session whose live
   * reference says another candidate may still be running, incomplete
   * enumeration is not evidence, and a namespace disagreement means the dir
   * is not this host's to launch.
   */
  private static resolvePolicyGovernedInstallDir(
    baseDir: string,
    key: string,
    sessionId: string | undefined,
  ): string | 'no-policy-record' | 'refused' {
    const current = readManagedCurrentSelection(baseDir);
    if (current === null) {
      return 'no-policy-record';
    }
    const catalog = enumerateManagedCandidateCatalog(baseDir);
    if (!catalog.complete) {
      return 'refused';
    }
    const sessionReference =
      sessionId === undefined ? null : readSessionManagedHostReference(baseDir, sessionId);
    const runningCandidateId =
      sessionReference !== null && sessionReference.state === 'live'
        ? sessionReference.candidate_id
        : null;
    const outcome = resolveManagedCandidateForHost({
      current,
      candidates: catalog.entries,
      compatible_candidate_ids: [...catalog.candidateDirs.keys()],
      running_candidate_id: runningCandidateId,
    });
    if (!('candidate_id' in outcome) || outcome.kind === 'restart_required') {
      return 'refused';
    }
    const dir = catalog.candidateDirs.get(outcome.candidate_id)?.[0];
    if (dir === undefined || !BinaryDownloader.installMatchesKey(dir, key)) {
      return 'refused';
    }
    return dir;
  }

  /**
   * Reads a `current` pointer and returns the directory it names.
   *
   * Pointer content is restricted to a single dir name with no separators or
   * '..' components.
   */
  private static readPointedInstallDir(baseDir: string): string | null {
    const pointerPath = path.join(baseDir, 'current');
    if (!fs.existsSync(pointerPath)) {
      return null;
    }
    let content = '';
    try {
      content = fs.readFileSync(pointerPath, 'utf8').trim();
    } catch {
      return null;
    }
    if (!content) {
      return null;
    }
    if (!/^[A-Za-z0-9._-]+$/.test(content) || content.includes('..')) {
      return null;
    }
    const candidate = path.join(baseDir, content);
    if (!fs.existsSync(candidate)) {
      return null;
    }
    return candidate;
  }

  /**
   * Rejects an install whose own record disagrees with the namespace holding
   * it. A namespace is only meaningful if nothing inside it can claim to be a
   * different target; an install written before this record existed carries no
   * claim and is accepted on the strength of its namespace.
   */
  private static installMatchesKey(installDir: string, key: string): boolean {
    const recordPath = path.join(installDir, MANAGED_INSTALL_TARGET_FILE);
    if (!fs.existsSync(recordPath)) {
      return true;
    }
    try {
      const record = JSON.parse(fs.readFileSync(recordPath, 'utf8')) as ManagedInstallTargetRecord;
      return record.compatibility_key === key;
    } catch {
      return false;
    }
  }

  /**
   * Revalidates a pre-#9847 `bin/<platform>-<arch>` install and returns it only
   * when its bytes prove it is interchangeable with a candidate this host would
   * install today.
   *
   * The legacy directory is never moved or deleted: a host that cannot prove
   * compatibility simply downloads its own candidate, leaving the only
   * known-good install intact for whichever host it actually belongs to.
   */
  private static adoptLegacyManagedInstallDir(
    context: vscode.ExtensionContext,
    keys: readonly string[],
  ): string | null {
    const legacyBase = legacyManagedBaseDir(
      context.globalStorageUri.fsPath,
      process.platform,
      process.arch,
    );
    if (!fs.existsSync(legacyBase)) {
      return null;
    }
    const binaryName = process.platform === 'win32' ? 'perllsp.exe' : 'perllsp';
    const pointed = BinaryDownloader.readPointedInstallDir(legacyBase);
    const legacyDirs = pointed === null ? [legacyBase] : [pointed, legacyBase];
    for (const legacyDir of legacyDirs) {
      const binaryPath = path.join(legacyDir, binaryName);
      if (!fs.existsSync(binaryPath)) {
        continue;
      }
      const observed = probeBinaryIdentity(binaryPath);
      for (const key of keys) {
        if (classifyLegacyManagedCandidate(observed, key) === 'adopt') {
          return legacyDir;
        }
      }
      // The first readable candidate decides: a second directory under the same
      // legacy root holds the same host's bytes, so re-probing cannot change
      // the verdict.
      return null;
    }
    return null;
  }

  /**
   * Builds a unique install dir name from a release tag plus an ISO timestamp.
   * Uniqueness lets a forced reinstall of the same version land in a fresh
   * directory instead of overwriting the running binary on Windows.
   */
  private buildVersionedInstallDirName(versionTag: string): string {
    const sanitizedTag = (versionTag || 'unknown').replace(/[^A-Za-z0-9._-]/g, '_');
    const stamp = new Date().toISOString().replace(/[:.]/g, '-');
    return `${sanitizedTag}-${stamp}`;
  }

  /**
   * Records which compatibility key owns this install.
   *
   * The namespace already encodes the key; this record is the cross-check that
   * makes a namespace/candidate disagreement detectable instead of silent.
   * Failure to write it is not fatal — an absent record simply leaves the
   * namespace as the only claim.
   */
  private writeInstallTargetRecord(
    installDir: string,
    compatibilityKey: string,
    target: string,
    emulation: ManagedEmulation | null,
  ): void {
    const record: ManagedInstallTargetRecord = {
      schema_version: 'managed_install_target.v1',
      compatibility_key: compatibilityKey,
      target,
      emulation,
    };
    try {
      fs.writeFileSync(
        path.join(installDir, MANAGED_INSTALL_TARGET_FILE),
        `${JSON.stringify(record, null, 2)}\n`,
        { encoding: 'utf8' },
      );
    } catch (e) {
      this.outputChannel.appendLine(`Note: could not record managed install target: ${e}`);
    }
  }

  /**
   * Commits a freshly populated install dir: the versioned
   * `managed_current_selection.v1` record, then the legacy `current`
   * dir pointer. Ordering is the consistency contract (#10083): when the
   * selection record cannot be written (transient lock, full disk), the
   * pointer is left unmoved so the previous selection stays authoritative
   * in both records instead of the pointer claiming a new active install
   * the policy would refuse. The temp + rename pattern is the strongest
   * form of "commit on success" available with no extra dependencies, and
   * the pointer lives inside the compatibility namespace, so committing here
   * cannot move another target's selection.
   */
  private commitVersionedInstall(
    installDirName: string,
    compatibilityKey?: string,
    manifest?: ManagedCandidateManifest | null,
  ): boolean {
    const baseDir =
      compatibilityKey === undefined
        ? this.getManagedBaseDir()
        : this.getManagedBaseDirForKey(compatibilityKey);
    const pointerPath = path.join(baseDir, 'current');
    if (manifest === null) {
      // The install attempted to mint a candidate manifest and failed: a
      // pointer move would activate an install the policy cannot see, which
      // is the exact divergence the ordering contract exists to prevent.
      // The landed dir stays on disk as an unreferenced fallback.
      this.outputChannel.appendLine(
        `Note: managed candidate manifest is absent for ${installDirName}; ` +
          'activation refused, the previous selection stays authoritative.',
      );
      return false;
    }
    const tmpPath = `${pointerPath}.tmp`;
    // A failed pointer-temp write must not advance the policy selection.
    fs.writeFileSync(tmpPath, `${installDirName}\n`, { encoding: 'utf8' });
    const previousSelection = readManagedCurrentSelection(baseDir);
    const previousPointer = fs.existsSync(pointerPath)
      ? fs.readFileSync(pointerPath, 'utf8').trim()
      : null;
    if (manifest !== undefined) {
      const selection = commitManagedCandidateSelection(baseDir, manifest, (message) =>
        this.outputChannel.appendLine(`Note: ${message}`),
      );
      if (selection === null) {
        // Never move the pointer past a selection record the policy still
        // refutes: the previous selection remains authoritative and the
        // freshly landed dir stays on disk as an unreferenced fallback.
        this.outputChannel.appendLine(
          `Note: managed selection commit refused; activation pointer left unchanged (${installDirName} remains inactive).`,
        );
        fs.rmSync(tmpPath, { force: true });
        return false;
      }
      this.outputChannel.appendLine(
        `Managed current selection: generation ${selection.selection_generation} -> ${selection.candidate_id}`,
      );
    }
    try {
      fs.renameSync(tmpPath, pointerPath);
    } catch (error: unknown) {
      fs.rmSync(tmpPath, { force: true });
      // A failed rename follows the selection write. Restore the old
      // candidate as a new generation; if that cannot be proven, surface
      // uncertainty rather than claiming the previous selection survived.
      let restored = manifest === undefined;
      if (manifest !== undefined && previousSelection !== null && previousPointer !== null) {
        const oldManifest = readInstalledManagedCandidateManifest(
          path.join(baseDir, previousPointer),
        );
        if (oldManifest?.candidate_id === previousSelection.candidate_id) {
          restored =
            commitManagedCandidateSelection(baseDir, oldManifest, (message) =>
              this.outputChannel.appendLine(`Note: ${message}`),
            ) !== null;
        }
      } else if (manifest !== undefined && previousSelection === null && previousPointer === null) {
        try {
          fs.rmSync(path.join(baseDir, MANAGED_CURRENT_SELECTION_FILE));
          restored = true;
        } catch {
          // Report uncertain state below.
        }
      }
      if (!restored) {
        throw new Error(
          `Managed activation pointer failed and selection state is uncertain: ${String(error)}`,
        );
      }
      this.outputChannel.appendLine(
        `Note: managed activation pointer failed; previous selection restored: ${String(error)}`,
      );
      return false;
    }
    this.outputChannel.appendLine(`Active managed install: ${installDirName}`);
    return true;
  }

  /**
   * Garbage-collects this namespace's proven-stale managed generations
   * through the landed retention policy (#10083): enumeration of the
   * candidate catalog, the current-selection record, and every persisted host
   * reference, then deletion only of candidates classified
   * `stale_unreferenced`. Recency never authorizes deletion; the
   * immediately-prior generation is retained as the known-good fallback this
   * runtime has always kept. Best effort — blocked or failed collection is
   * logged but never propagates, so it cannot mask install success.
   */
  private collectStaleManagedCandidates(baseDir: string): void {
    // The documented contract is "blocked or failed collection is logged but
    // never propagates, so it cannot mask install success": enforce it here
    // rather than trusting every layer below to stay non-throwing forever.
    try {
      const result = collectStaleManagedCandidates(baseDir, (message) =>
        this.outputChannel.appendLine(message),
      );
      if (result.blockedReason !== null) {
        this.outputChannel.appendLine(`Managed candidate GC skipped: ${result.blockedReason}.`);
      }
    } catch (error: unknown) {
      const message = error instanceof Error ? error.message : String(error);
      this.outputChannel.appendLine(`Managed candidate GC failed: ${message}.`);
    }
  }

  private getLocalBinaryPath(): string {
    const binaryName = process.platform === 'win32' ? 'perllsp.exe' : 'perllsp';
    const activeDir = BinaryDownloader.readActiveManagedInstallDir(this.context);
    if (activeDir) {
      return path.join(activeDir, binaryName);
    }
    // Legacy flat layout — pre-versioned installs grandfathered.
    return path.join(this.getManagedBaseDir(), binaryName);
  }

  /**
   * Returns the path where perl-dap would be placed inside the auto-download
   * directory.  Used by debugAdapter.ts to locate the binary without
   * duplicating path logic.
   */
  static getLocalDapPath(context: vscode.ExtensionContext): string {
    const dapName = process.platform === 'win32' ? 'perl-dap.exe' : 'perl-dap';
    const activeDir = BinaryDownloader.readActiveManagedInstallDir(context);
    if (activeDir) {
      return path.join(activeDir, dapName);
    }
    return path.join(BinaryDownloader.hostManagedBaseDir(context), dapName);
  }

  /** The write root for this host, usable from static call sites. */
  private static hostManagedBaseDir(context: vscode.ExtensionContext): string {
    const key = hostManagedCompatibilityKeys()[0] ?? UNSUPPORTED_COMPATIBILITY_KEY;
    return (
      managedNamespaceDir(context.globalStorageUri.fsPath, key) ??
      path.join(context.globalStorageUri.fsPath, 'managed', UNSUPPORTED_COMPATIBILITY_KEY)
    );
  }

  /**
   * Silent background update check. Fire-and-forget from activate(), or run as
   * an explicit user command with `force`.
   *
   * Admission is owned by {@link decideManagedUpdateCheck}: this method
   * assembles the facts, acts on the returned decision, and renders it. It no
   * longer answers "should this check run?" with its own chain of early
   * returns, so a refusal always carries an exact reason instead of a silent
   * `return` (#16803).
   *
   * `force` (the manual "Check for Binary Updates" command, #16530) is the
   * `manual_force` intent: it bypasses interval and timestamp suppression, and
   * reports its outcome, but it does not bypass a pinned tag, an invalid
   * configuration, or the fact that the user owns their own binary.
   *
   * Background errors stay in the output channel; a manual check reports skips
   * and failures so the command never silently appears to do nothing.
   *
   * `runningServerPath` is the server this window actually started. A bundled
   * or `PATH` server wins over an older managed copy left on disk, so updating
   * that copy would change nothing and must not be offered.
   */
  async checkForUpdateSilent(force = false, runningServerPath?: string | null): Promise<void> {
    const config = vscode.workspace.getConfiguration('perl-lsp');
    const intent: ManagedUpdateCheckIntent = force ? 'manual_force' : 'activation_background';

    // The check interval and the prompt-suppression flag are properties of one
    // target's managed row. A GNU host must not suppress a musl host's check
    // or prompt merely because both hosts share one extension global state
    // object (#9847). The unscoped pre-#9847 cadence value is read once as a
    // seed; nothing is ever written back to it.
    const hostKey = this.getHostCompatibilityKey();
    const scopedStateKey = managedUpdateCheckStateKey(hostKey);
    const scopedPromptKey = managedUpdatePromptSuppressionStateKey(hostKey);
    const legacyCheck = this.context.globalState.get<number>(LEGACY_UPDATE_CHECK_STATE_KEY, 0);
    const scopedCheck =
      scopedStateKey === null ? 0 : this.context.globalState.get<number>(scopedStateKey, 0);
    // A pre-scope suppression is migrated once into this target's scoped
    // row and then retired, so an upgrade does not resurrect a prompt the
    // user already dismissed, but the unscoped legacy row cannot stay
    // authoritative for every other target sharing this global state.
    const legacySuppression = this.context.globalState.get<boolean>(
      UPDATE_PROMPT_SUPPRESSION_STATE_KEY,
      false,
    );
    let promptSuppressed: boolean;
    if (scopedPromptKey === null) {
      promptSuppressed = legacySuppression;
    } else {
      const scopedSuppression = this.context.globalState.get<boolean | undefined>(
        scopedPromptKey,
        undefined,
      );
      promptSuppressed = scopedSuppression ?? legacySuppression;
      if (scopedSuppression === undefined && legacySuppression) {
        await this.context.globalState.update(scopedPromptKey, true);
      }
      if (legacySuppression) {
        await this.context.globalState.update(UPDATE_PROMPT_SUPPRESSION_STATE_KEY, undefined);
      }
    }

    const binaryPath = this.getLocalBinaryPath();
    const storagePath = this.context.globalStorageUri.fsPath;
    const extensionVersion = this.installedExtensionVersion();
    const extensionVersionKey = managedUpdateCheckExtensionVersionStateKey(hostKey);
    const checkedExtensionVersion =
      extensionVersionKey === null
        ? undefined
        : this.context.globalState.get<string | undefined>(extensionVersionKey, undefined);

    // Someone who turned downloads off keeps the ordinary cadence.
    const extensionVersionUnchecked =
      extensionVersion !== undefined &&
      extensionVersion !== checkedExtensionVersion &&
      config.get<boolean>('autoDownload', true);

    const decision = decideManagedUpdateCheck({
      intent,
      channel: config.get<string>('channel', 'latest'),
      versionTag: config.get<string>('versionTag', ''),
      downloadBaseUrlConfigured: config.get<string>('downloadBaseUrl', '').trim().length > 0,
      updateCheckIntervalHours: config.get<number>('updateCheckInterval', 24),
      autoUpdate: config.get<boolean>('autoUpdate', false),
      promptSuppressed,
      configuredServerPath: config.get<string>('serverPath', ''),
      hostCompatibilityProven: scopedStateKey !== null,
      managedBinaryPath:
        binaryPath.startsWith(storagePath) &&
        (!runningServerPath || runningServerPath.startsWith(storagePath)),
      localBinaryPresent: fs.existsSync(binaryPath),
      scopedStateKey: scopedStateKey ?? '',
      lastCheckMs: scopedCheck > 0 ? scopedCheck : legacyCheck,
      extensionVersionUnchecked,
      nowMs: Date.now(),
    });

    if (decision.kind !== 'run') {
      this.reportUpdateCheckRefusal(decision);
      return;
    }

    if (
      !force &&
      extensionVersionUnchecked &&
      !this.claimExtensionCheck(hostKey, extensionVersion)
    ) {
      this.outputChannel.appendLine(
        `[update-check] The check for extension ${extensionVersion} already ran, here or in another window, less than an hour ago.`,
      );
      return;
    }

    // Background failures retain the ordinary throttle to avoid hammering, so
    // the cadence row advances before the check. A manual attempt advances it
    // only once the check actually reached the release endpoint, below: a
    // failed manual check must not delay the next background check.
    if (!force) {
      await this.context.globalState.update(decision.stateKey, Date.now());
    }

    let localVersion: string | null = null;
    try {
      localVersion = await this.getLocalVersion(binaryPath);
      if (!localVersion) {
        this.outputChannel.appendLine('[update-check] Could not read local version — skipping');
        if (force) {
          void vscode.window
            .showWarningMessage(
              'Binary update check failed: could not read the installed version.',
              'View Logs',
            )
            .then((choice) => {
              if (choice === 'View Logs') this.outputChannel.show();
            });
        }
        return;
      }

      const release = await this.getLatestRelease();
      const remoteVersion = release.tag_name.replace(/^v/, '');
      if (force) {
        await this.context.globalState.update(decision.stateKey, Date.now());
      }
      // Recorded only once a matching server exists, so an extension upgraded
      // while offline, or published before its server, looks again within hours
      // instead of waiting out the interval.
      if (
        extensionVersionKey !== null &&
        extensionVersion !== undefined &&
        compareVersions(remoteVersion, extensionVersion) >= 0
      ) {
        await this.context.globalState.update(extensionVersionKey, extensionVersion);
      }

      if (compareVersions(localVersion, remoteVersion) >= 0) {
        this.renderManagedUpdateOutcome(composeUpToDateOutcome(localVersion, force));
        return;
      }

      this.outputChannel.appendLine(
        `[update-check] New version available: ${remoteVersion} (installed: ${localVersion})`,
      );

      // The decision was taken before the version reads above; autoUpdate
      // may have been disabled while they were in flight. Re-read it so a
      // disabled auto-update never installs on a stale admission. A manual
      // check still owes the user an offer even when prompts are suppressed,
      // so the manual rule survives this fallback instead of collapsing
      // into a log-only suppression.
      // "Don't ask again" may likewise have been chosen in another window.
      const suppressedNow =
        promptSuppressed ||
        (scopedPromptKey !== null && this.context.globalState.get<boolean>(scopedPromptKey, false));
      const action =
        decision.action === 'auto_update'
          ? vscode.workspace.getConfiguration('perl-lsp').get<boolean>('autoUpdate', false)
            ? 'auto_update'
            : decision.reason === 'manual_forced'
              ? 'prompt'
              : suppressedNow
                ? 'prompt_suppressed'
                : 'prompt'
          : decision.action === 'prompt' && !force && suppressedNow
            ? 'prompt_suppressed'
            : decision.action;

      if (action === 'auto_update') {
        this.outputChannel.appendLine(`[update-check] Auto-updating to ${remoteVersion}`);
        await this.installUpdate(localVersion);
        return;
      }

      if (action === 'prompt_suppressed') {
        this.outputChannel.appendLine(
          '[update-check] Update available, but update prompts are suppressed ' +
            '("Don\'t ask again" was chosen earlier). Set perl-lsp.autoUpdate or run ' +
            "'Perl: Check for Binary Updates' to install.",
        );
        return;
      }

      const behindExtension =
        extensionVersion !== undefined && compareVersions(localVersion, extensionVersion) < 0;
      const choice = await vscode.window.showInformationMessage(
        behindExtension
          ? `The Perl extension is version ${extensionVersion}, but its language server is still ${localVersion}. ` +
              `Update to perllsp ${remoteVersion} to get the latest fixes.`
          : `perllsp ${remoteVersion} is available (installed: ${localVersion})`,
        'Update',
        'Dismiss',
        "Don't ask again",
      );

      if (choice === 'Update') {
        await this.installUpdate(localVersion);
      } else if (choice === "Don't ask again") {
        // Suppress the prompt for this compatibility target only (#16536,
        // #9847, #16803). Writing `updateCheckInterval: 0` here would also
        // disable interval checks and any later perl-lsp.autoUpdate=true.
        await this.setUpdatePromptSuppressed(true);
      }
      // 'Dismiss' is a no-op — will check again next interval
    } catch (err: unknown) {
      const msg = err instanceof Error ? err.message : String(err);
      this.outputChannel.appendLine(
        localVersion === null
          ? `[update-check] Skipping: ${msg}`
          : `[update-check] Skipping: ${msg} (perllsp ${localVersion} is still in use)`,
      );
      if (force) {
        void vscode.window
          .showWarningMessage(
            'Binary update check failed. See Perl LSP output for details.',
            'View Logs',
          )
          .then((choice) => {
            if (choice === 'View Logs') this.outputChannel.show();
          });
      }
    }
  }

  /** This extension's own version, when the host reports a usable one. */
  private installedExtensionVersion(): string | undefined {
    const version: unknown = this.context.extension?.packageJSON?.version;
    return typeof version === 'string' && /^\d+\.\d+\.\d+/.test(version) ? version : undefined;
  }

  /**
   * Take the one post-upgrade check for this extension version (#9098).
   *
   * Windows restored together all start at once and share `globalState` only
   * after a delay, so an exclusively created file decides which one checks. Its
   * age also spaces out retries. If the file cannot be written, the check runs.
   */
  private claimExtensionCheck(hostKey: string, extensionVersion: string): boolean {
    const claim = path.join(this.context.globalStorageUri.fsPath, `extension-check-${hostKey}`);
    try {
      const age = Date.now() - fs.statSync(claim).mtimeMs;
      const sameVersion = [extensionVersion, ''].includes(fs.readFileSync(claim, 'utf8'));
      if (sameVersion && age >= 0 && age < EXTENSION_UPDATE_CHECK_RETRY_MS) {
        return false;
      }
      fs.rmSync(claim, { force: true });
    } catch {
      // No claim yet.
    }
    try {
      fs.writeFileSync(claim, extensionVersion, { flag: 'wx' });
      return true;
    } catch (error: unknown) {
      return (error as NodeJS.ErrnoException).code !== 'EEXIST';
    }
  }

  /**
   * Install an update over a working server. A failed or cancelled install
   * leaves that server selected, and a failure message says so.
   */
  private async installUpdate(currentVersion: string): Promise<void> {
    this.keptServerVersion = currentVersion;
    let installed: string | null;
    try {
      installed = await this.ensureBinary(true, UPDATE_PROGRESS_TITLE);
    } finally {
      this.keptServerVersion = undefined;
    }
    if (installed) {
      await this.confirmStagedUpdate(installed);
    }
  }

  /**
   * Render one non-run admission decision.
   *
   * Every refusal names itself and reaches the user as a typed reason, so a
   * skipped or invalid check is never indistinguishable from "up to date".
   * Only a decision the user asked for raises a notification; background
   * refusals stay in the output channel.
   */
  private reportUpdateCheckRefusal(
    decision: Exclude<ManagedUpdateCheckDecision, { kind: 'run' }>,
  ): void {
    this.renderManagedUpdateOutcome(composeCheckSkippedOutcome(decision));
  }

  /**
   * Apply one projected outcome to the output channel and any owed notification.
   */
  private renderManagedUpdateOutcome(outcome: ManagedUpdateOutcome): void {
    const presentation = projectManagedUpdateOutcome(outcome);
    if (this.updateOutcomeDedupe.shouldEmitOutput(presentation)) {
      this.outputChannel.appendLine(presentation.outputChannel.line);
    }
    this.showManagedUpdateNotification(presentation);
  }

  private showManagedUpdateNotification(presentation: ManagedUpdatePresentation): void {
    const { notification, actions } = presentation;
    if (notification.visibility === 'none' || notification.summary.length === 0) {
      return;
    }
    const show = ((): typeof vscode.window.showInformationMessage => {
      switch (notification.severity) {
        case 'error':
          return vscode.window.showErrorMessage.bind(vscode.window);
        case 'warning':
          return vscode.window.showWarningMessage.bind(vscode.window);
        case 'information':
          return vscode.window.showInformationMessage.bind(vscode.window);
      }
    })();
    const prompt =
      actions.length > 0 ? show(notification.summary, ...actions) : show(notification.summary);
    void prompt.then((choice) => {
      if (choice === 'View Logs') {
        this.outputChannel.show();
      }
      if (choice === 'Reload Window') {
        void vscode.commands.executeCommand('workbench.action.reloadWindow');
      }
    });
  }

  /**
   * Record the "Don't ask again" prompt state for this host's compatibility key.
   *
   * Fails closed: with no proven compatibility key there is no namespace to
   * write, so the prompt simply reappears rather than being suppressed in a
   * shared row that also governs a different target.
   */
  private async setUpdatePromptSuppressed(suppressed: boolean): Promise<void> {
    const key = managedUpdatePromptSuppressionStateKey(this.getHostCompatibilityKey());
    if (key === null) {
      this.outputChannel.appendLine(
        '[update-check] Cannot record prompt suppression: this host has no proven compatibility key',
      );
      return;
    }
    await this.context.globalState.update(key, suppressed);
  }

  /**
   * Confirm a successful update install and offer the one action that switches
   * the running server to it (#16531).
   *
   * An update install stages a versioned directory and moves the shared
   * `current` pointer, but the running client stays bound to the exact binary
   * it launched (`bound_running`) until the host restarts. Reusing the reload
   * affordance keeps that handoff honest without duplicating the Reinstall
   * command's stop/restart flow.
   */
  private async confirmStagedUpdate(installedPath: string): Promise<void> {
    const version = await this.getLocalVersion(installedPath);
    if (!version) {
      this.renderManagedUpdateOutcome(composeUpdatedReloadUnverifiedOutcome(installedPath));
      return;
    }
    this.renderManagedUpdateOutcome(composeUpdatedReloadRequiredOutcome(version));
  }

  private async getLocalVersion(binaryPath: string): Promise<string | null> {
    return new Promise((resolve) => {
      child_process.execFile(binaryPath, ['--version'], { timeout: 5000 }, (err, stdout) => {
        if (err) {
          resolve(null);
          return;
        }
        resolve(parseLocalVersion(stdout));
      });
    });
  }
}
