import * as fs from 'fs';
import * as path from 'path';
import { pipeline } from 'stream/promises';
import type { Readable } from 'stream';
import * as zlib from 'zlib';
import { Parser, type EntryData, type ParseEvent } from 'tar';
import yauzl from 'yauzl';
import type { CancellationTokenLike } from './boundedHttpJson';
import {
  caseFoldIdentity,
  classifyManagedExecutableBasename,
  installedDapBasename,
  installedServerBasename,
  managedArchiveSafetyLimits,
  normalizeManagedArchiveMemberPath,
  type ManagedArchiveSafetyLimits,
  type ManagedExecutableKind,
} from './managedArchiveSafetyPolicy';

const TAR_REGULAR_TYPES = new Set(['File', 'OldFile']);
const TAR_DIRECTORY_TYPES = new Set(['Directory']);
const ZIP_STORE = 0;
const ZIP_DEFLATE = 8;
const UNIX_S_IFMT = 0xf000;
const UNIX_S_IFDIR = 0x4000;
const UNIX_S_IFREG = 0x8000;
const UNIX_MADE_UNIX = 3;
const DOS_FILE_ATTRIBUTE_DIRECTORY = 0x10;
const DOS_FILE_ATTRIBUTE_DEVICE = 0x40;
const DOS_FILE_ATTRIBUTE_REPARSE_POINT = 0x400;

export interface ExtractedManagedArchive {
  serverPath: string;
  dapPath: string | null;
  serverMember: string;
  dapMember: string | null;
}

export interface ExtractManagedArchiveOptions {
  archivePath: string;
  extractDir: string;
  format: 'tar.gz' | 'zip';
  windows: boolean;
  limits?: ManagedArchiveSafetyLimits;
  cancellationToken?: CancellationTokenLike;
}

interface InspectedMember {
  originalName: string;
  components: string[];
  size: number;
  kind: 'file' | 'directory';
  executable: ManagedExecutableKind | null;
}

interface InspectedArchive {
  members: InspectedMember[];
  server: InspectedMember;
  dap: InspectedMember | null;
}

function throwIfCancelled(token: CancellationTokenLike | undefined, message: string): void {
  if (token?.isCancellationRequested) {
    throw new Error(message);
  }
}

function removeExtractTree(extractDir: string): void {
  try {
    if (fs.lstatSync(extractDir).isSymbolicLink()) {
      fs.unlinkSync(extractDir);
      return;
    }
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code;
    if (code === 'ENOENT') {
      return;
    }
  }
  fs.rmSync(extractDir, { recursive: true, force: true });
}

function assertNotReparsePath(candidate: string): void {
  let st: fs.Stats;
  try {
    st = fs.lstatSync(candidate);
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code;
    if (code === 'ENOENT') {
      return;
    }
    throw error;
  }
  if (st.isSymbolicLink()) {
    throw new Error(`archive extraction path is a symlink or reparse point: ${candidate}`);
  }
}

function tarOverhead(limits: ManagedArchiveSafetyLimits): number {
  // ustar spends a 512-byte header plus up to 511 bytes of padding per member
  // in addition to declared file sizes. Keep that overhead inside the gunzip
  // ceiling so inspect can still observe one extra member for the count cap.
  return 512 * (limits.maxEntries * 2 + 4);
}

function inspectMember(
  originalName: string,
  size: number,
  kind: 'file' | 'directory' | 'link' | 'special',
  windows: boolean,
  limits: ManagedArchiveSafetyLimits,
): InspectedMember {
  if (kind === 'link') {
    throw new Error(`archive links are not accepted: ${originalName}`);
  }
  if (kind === 'special') {
    throw new Error(`archive special entry types are not accepted: ${originalName}`);
  }
  const components = normalizeManagedArchiveMemberPath(originalName, limits);
  if (kind === 'file') {
    if (size > limits.maxEntryBytes) {
      throw new Error(`archive entry exceeds ${limits.maxEntryBytes} bytes: ${originalName}`);
    }
  }
  const basename = components[components.length - 1];
  if (basename === undefined) {
    throw new Error(`unsafe archive member path: ${originalName}`);
  }
  return {
    originalName,
    components,
    size: kind === 'directory' ? 0 : size,
    kind,
    executable: kind === 'file' ? classifyManagedExecutableBasename(basename, windows) : null,
  };
}

function selectExecutables(
  members: InspectedMember[],
  limits: ManagedArchiveSafetyLimits,
): { server: InspectedMember; dap: InspectedMember | null } {
  if (members.length > limits.maxEntries) {
    throw new Error(`archive exceeds ${limits.maxEntries} entries`);
  }

  let cumulative = 0;
  const normalized = new Set<string>();
  const folded = new Set<string>();
  const servers: InspectedMember[] = [];
  const daps: InspectedMember[] = [];

  for (const member of members) {
    cumulative += member.size;
    if (cumulative > limits.maxUncompressedBytes) {
      throw new Error(`archive exceeds ${limits.maxUncompressedBytes} uncompressed bytes`);
    }
    const joined = member.components.join('/');
    if (normalized.has(joined)) {
      throw new Error(`duplicate archive member: ${joined}`);
    }
    normalized.add(joined);
    const fold = caseFoldIdentity(member.components);
    if (folded.has(fold)) {
      throw new Error(`case-colliding archive member: ${joined}`);
    }
    folded.add(fold);
    if (member.executable === 'server') {
      servers.push(member);
    } else if (member.executable === 'dap') {
      daps.push(member);
    }
  }

  if (servers.length === 0) {
    throw new Error('Binary not found in archive');
  }
  if (servers.length > 1) {
    throw new Error(
      `ambiguous executable identity: ${servers.map((member) => member.originalName).join(', ')}`,
    );
  }
  if (daps.length > 1) {
    throw new Error(
      `ambiguous executable identity: ${daps.map((member) => member.originalName).join(', ')}`,
    );
  }

  const server = servers[0];
  if (server === undefined) {
    throw new Error('Binary not found in archive');
  }
  return { server, dap: daps[0] ?? null };
}

function zipUnixMode(
  entry: Pick<yauzl.Entry, 'versionMadeBy' | 'externalFileAttributes'>,
): number | null {
  const made = Math.floor(entry.versionMadeBy / 256);
  if (made !== UNIX_MADE_UNIX) {
    return null;
  }
  return (entry.externalFileAttributes >>> 16) & 0xffff;
}

function classifyZipEntry(
  entry: Pick<yauzl.Entry, 'fileName' | 'versionMadeBy' | 'externalFileAttributes'>,
): 'file' | 'directory' | 'link' | 'special' {
  if (entry.fileName.endsWith('/')) {
    return 'directory';
  }
  if ((entry.externalFileAttributes & DOS_FILE_ATTRIBUTE_REPARSE_POINT) !== 0) {
    return 'link';
  }
  if ((entry.externalFileAttributes & DOS_FILE_ATTRIBUTE_DEVICE) !== 0) {
    return 'special';
  }
  if ((entry.externalFileAttributes & DOS_FILE_ATTRIBUTE_DIRECTORY) !== 0) {
    return 'directory';
  }
  const mode = zipUnixMode(entry);
  if (mode === null) {
    return 'file';
  }
  const type = mode & UNIX_S_IFMT;
  if (type === UNIX_S_IFDIR) {
    return 'directory';
  }
  if (type === UNIX_S_IFREG || type === 0) {
    return 'file';
  }
  if (type === 0xa000) {
    return 'link';
  }
  return 'special';
}

const ZIP_EOCD_SIGNATURE = 0x06054b50;
const ZIP_EOCD_MIN_BYTES = 22;
const ZIP_EOCD_MAX_COMMENT = 65535;

function zipCentralDirectoryBudget(limits: ManagedArchiveSafetyLimits): number {
  return (limits.maxEntries + 1) * (46 + limits.maxPathBytes + 32);
}

/**
 * Reject oversized zip membership from the End of Central Directory before
 * the reader materializes every entry. ZIP64 (0xFFFF/0xFFFFFFFF sentinels) is
 * fail-closed: current managed Windows artifacts are not ZIP64, and those
 * sentinels are how a multi-million-entry zip bomb is declared.
 */
function preflightZipMembership(archivePath: string, limits: ManagedArchiveSafetyLimits): void {
  const stat = fs.statSync(archivePath);
  if (stat.size < ZIP_EOCD_MIN_BYTES) {
    throw new Error('malformed zip archive: truncated end of central directory');
  }
  const scan = Math.min(stat.size, ZIP_EOCD_MIN_BYTES + ZIP_EOCD_MAX_COMMENT);
  const buf = Buffer.alloc(scan);
  const fd = fs.openSync(archivePath, 'r');
  try {
    fs.readSync(fd, buf, 0, scan, stat.size - scan);
  } finally {
    fs.closeSync(fd);
  }

  let eocd = -1;
  for (let i = buf.length - ZIP_EOCD_MIN_BYTES; i >= 0; i -= 1) {
    if (buf.readUInt32LE(i) !== ZIP_EOCD_SIGNATURE) {
      continue;
    }
    const commentLength = buf.readUInt16LE(i + 20);
    if (i + ZIP_EOCD_MIN_BYTES + commentLength === buf.length) {
      eocd = i;
      break;
    }
  }
  if (eocd < 0) {
    throw new Error('malformed zip archive: missing end of central directory');
  }

  const entriesOnDisk = buf.readUInt16LE(eocd + 8);
  const totalEntries = buf.readUInt16LE(eocd + 10);
  const cdSize = buf.readUInt32LE(eocd + 12);
  if (
    entriesOnDisk === 0xffff ||
    totalEntries === 0xffff ||
    cdSize === 0xffffffff ||
    entriesOnDisk > limits.maxEntries ||
    totalEntries > limits.maxEntries ||
    cdSize > zipCentralDirectoryBudget(limits)
  ) {
    throw new Error(`archive exceeds ${limits.maxEntries} entries`);
  }
}

async function openManagedZip(archivePath: string): Promise<yauzl.ZipFile> {
  return yauzl.openPromise(archivePath, {
    lazyEntries: true,
    decodeStrings: true,
    strictFileNames: true,
    validateEntrySizes: true,
  });
}

function rethrowZipError(error: unknown): never {
  const message = error instanceof Error ? error.message : String(error);
  if (
    message.startsWith('invalid relative path:') ||
    message.startsWith('invalid characters in fileName:') ||
    message.startsWith('absolute path:')
  ) {
    throw new Error(
      `unsafe archive member path: ${message.slice(message.indexOf(':') + 1).trim()}`,
    );
  }
  throw error instanceof Error ? error : new Error(message);
}

async function inspectZip(
  archivePath: string,
  windows: boolean,
  limits: ManagedArchiveSafetyLimits,
  token: CancellationTokenLike | undefined,
): Promise<InspectedArchive> {
  preflightZipMembership(archivePath, limits);
  const zip = await openManagedZip(archivePath);
  const members: InspectedMember[] = [];
  try {
    for await (const entry of zip.eachEntry()) {
      throwIfCancelled(token, 'Archive extraction cancelled');
      if (members.length >= limits.maxEntries) {
        throw new Error(`archive exceeds ${limits.maxEntries} entries`);
      }
      members.push(
        inspectMember(
          entry.fileName,
          entry.uncompressedSize,
          classifyZipEntry(entry),
          windows,
          limits,
        ),
      );
    }
  } catch (error) {
    rethrowZipError(error);
  } finally {
    zip.close();
  }
  const selected = selectExecutables(members, limits);
  return { members, server: selected.server, dap: selected.dap };
}

async function inspectTar(
  archivePath: string,
  windows: boolean,
  limits: ManagedArchiveSafetyLimits,
  token: CancellationTokenLike | undefined,
): Promise<InspectedArchive> {
  const members: InspectedMember[] = [];
  await walkTar(archivePath, limits, token, (event) => {
    if (event.type !== 'entry') {
      return;
    }
    const { entry } = event;
    if (members.length >= limits.maxEntries) {
      throw new Error(`archive exceeds ${limits.maxEntries} entries`);
    }
    const kind = classifyTarEntry(entry);
    members.push(inspectMember(entry.path, entry.size, kind, windows, limits));
  });
  const selected = selectExecutables(members, limits);
  return { members, server: selected.server, dap: selected.dap };
}

function classifyTarEntry(entry: EntryData): 'file' | 'directory' | 'link' | 'special' {
  if (TAR_REGULAR_TYPES.has(entry.type)) {
    return 'file';
  }
  if (TAR_DIRECTORY_TYPES.has(entry.type)) {
    return 'directory';
  }
  if (entry.type === 'SymbolicLink' || entry.type === 'Link') {
    return 'link';
  }
  return 'special';
}

async function walkTar(
  archivePath: string,
  limits: ManagedArchiveSafetyLimits,
  token: CancellationTokenLike | undefined,
  onEvent: (event: ParseEvent) => void | Promise<void>,
): Promise<void> {
  throwIfCancelled(token, 'Archive extraction cancelled');
  // Feed the raw parser once. Keep reading through the gzip trailer even after
  // tar EOF so gzip integrity and the inflated byte budget cover the whole file.
  const parser = new Parser({ strict: true });
  const drain = async (): Promise<void> => {
    for (let event = parser.next(); event !== undefined; event = parser.next()) {
      throwIfCancelled(token, 'Archive extraction cancelled');
      await onEvent(event);
    }
  };
  // Bound total expansion independent of stream read-ahead and chunk sizes.
  const compressed = fs.statSync(archivePath).size;
  const input = fs.createReadStream(archivePath);
  const overhead = tarOverhead(limits);
  let inflated = 0;
  try {
    await pipeline(input, zlib.createGunzip(), async (source) => {
      for await (const chunk of source) {
        throwIfCancelled(token, 'Archive extraction cancelled');
        inflated += chunk.length;
        if (inflated > limits.maxUncompressedBytes + overhead) {
          throw new Error(`archive exceeds ${limits.maxUncompressedBytes} uncompressed bytes`);
        }
        if (inflated > 32 * compressed + overhead) {
          throw new Error('archive exceeds maximum decompression ratio');
        }
        parser.push(chunk);
        await drain();
      }
      parser.end();
      await drain();
      throwIfCancelled(token, 'Archive extraction cancelled');
    });
  } catch (error) {
    // Only the parser and gzip decoder diagnose malformed input. In particular,
    // keep filesystem errors from the async writer intact for the installer.
    if (
      typeof error === 'object' &&
      error !== null &&
      ('tarCode' in error ||
        ('code' in error && typeof error.code === 'string' && error.code.startsWith('Z_')))
    ) {
      const message = error instanceof Error ? error.message : String(error);
      throw new Error(`malformed tar.gz archive: ${message}`);
    }
    throw error;
  }
}

function writeBoundedBuffer(
  destPath: string,
  data: Buffer,
  remaining: number,
  maxEntryBytes: number,
): number {
  if (data.length > maxEntryBytes) {
    throw new Error(`archive entry exceeds ${maxEntryBytes} bytes: ${path.basename(destPath)}`);
  }
  if (data.length > remaining) {
    throw new Error(`archive exceeds remaining uncompressed budget (${remaining} bytes)`);
  }
  assertNotReparsePath(destPath);
  fs.mkdirSync(path.dirname(destPath), { recursive: true });
  assertNotReparsePath(destPath);
  fs.writeFileSync(destPath, data);
  return data.length;
}

async function readZipEntryBounded(
  zip: yauzl.ZipFile,
  entry: yauzl.Entry,
  remaining: number,
  maxEntryBytes: number,
  token: CancellationTokenLike | undefined,
): Promise<Buffer> {
  if (entry.compressionMethod !== ZIP_STORE && entry.compressionMethod !== ZIP_DEFLATE) {
    throw new Error(
      `unsupported zip compression method ${entry.compressionMethod}: ${entry.fileName}`,
    );
  }
  throwIfCancelled(token, 'Archive extraction cancelled');
  let cancelled = token?.isCancellationRequested ?? false;
  let stream: Readable | undefined;
  let rejectCancellation: ((reason: Error) => void) | undefined;
  const cancellationPromise = token
    ? new Promise<never>((_, reject) => {
        rejectCancellation = reject;
      })
    : undefined;
  const cancellationDisposable = token?.onCancellationRequested(() => {
    cancelled = true;
    stream?.destroy();
    rejectCancellation?.(new Error('Archive extraction cancelled'));
  });
  try {
    const openedStream = zip.openReadStreamPromise(entry).then((opened) => {
      stream = opened;
      if (cancelled || token?.isCancellationRequested) {
        opened.destroy();
      }
      return opened;
    });
    stream = await (cancellationPromise
      ? Promise.race([openedStream, cancellationPromise])
      : openedStream);
    if (cancelled || token?.isCancellationRequested) {
      stream.destroy();
      throw new Error('Archive extraction cancelled');
    }
    const chunks: Buffer[] = [];
    let total = 0;
    for await (const chunk of stream as AsyncIterable<Buffer | Uint8Array>) {
      if (cancelled || token?.isCancellationRequested) {
        stream.destroy();
        throw new Error('Archive extraction cancelled');
      }
      const data = Buffer.from(chunk);
      total += data.length;
      if (total > maxEntryBytes || total > remaining) {
        stream.destroy();
        throw new Error(`archive entry exceeds ${maxEntryBytes} bytes: ${entry.fileName}`);
      }
      chunks.push(data);
    }
    if (cancelled || token?.isCancellationRequested) {
      throw new Error('Archive extraction cancelled');
    }
    return Buffer.concat(chunks, total);
  } catch (error) {
    if (cancelled || token?.isCancellationRequested) {
      throw new Error('Archive extraction cancelled');
    }
    throw error;
  } finally {
    cancellationDisposable?.dispose();
  }
}

async function extractZipMembers(
  archivePath: string,
  extractDir: string,
  inspected: InspectedArchive,
  windows: boolean,
  limits: ManagedArchiveSafetyLimits,
  token: CancellationTokenLike | undefined,
): Promise<ExtractedManagedArchive> {
  const zip = await openManagedZip(archivePath);
  let remaining = limits.maxUncompressedBytes;
  let serverPath: string | null = null;
  let dapPath: string | null = null;
  try {
    for await (const entry of zip.eachEntry()) {
      throwIfCancelled(token, 'Archive extraction cancelled');
      let destName: string | null = null;
      if (entry.fileName === inspected.server.originalName) {
        destName = installedServerBasename(windows);
      } else if (inspected.dap !== null && entry.fileName === inspected.dap.originalName) {
        destName = installedDapBasename(windows);
      }
      if (destName === null) {
        continue;
      }
      const data = await readZipEntryBounded(zip, entry, remaining, limits.maxEntryBytes, token);
      const destPath = path.join(extractDir, destName);
      remaining -= writeBoundedBuffer(destPath, data, remaining, limits.maxEntryBytes);
      if (destName === installedServerBasename(windows)) {
        serverPath = destPath;
      } else {
        dapPath = destPath;
      }
    }
  } catch (error) {
    rethrowZipError(error);
  } finally {
    zip.close();
  }
  throwIfCancelled(token, 'Archive extraction cancelled');
  if (serverPath === null) {
    throw new Error(`archive member missing at extract time: ${inspected.server.originalName}`);
  }
  if (inspected.dap !== null && dapPath === null) {
    throw new Error(`archive member missing at extract time: ${inspected.dap.originalName}`);
  }
  return {
    serverPath,
    dapPath,
    serverMember: inspected.server.originalName,
    dapMember: inspected.dap?.originalName ?? null,
  };
}

async function extractTarMembers(
  archivePath: string,
  extractDir: string,
  inspected: InspectedArchive,
  windows: boolean,
  limits: ManagedArchiveSafetyLimits,
  token: CancellationTokenLike | undefined,
): Promise<ExtractedManagedArchive> {
  const wanted = new Map<string, string>();
  wanted.set(inspected.server.originalName, installedServerBasename(windows));
  if (inspected.dap !== null) {
    wanted.set(inspected.dap.originalName, installedDapBasename(windows));
  }

  let output: fs.promises.FileHandle | undefined;
  let remaining = limits.maxUncompressedBytes;
  let written = 0;
  try {
    await walkTar(archivePath, limits, token, async (event) => {
      if (event.type === 'entry') {
        const destName = wanted.get(event.entry.path);
        if (destName === undefined) {
          return;
        }
        if (classifyTarEntry(event.entry) !== 'file') {
          throw new Error(`archive member changed at extract time: ${event.entry.path}`);
        }
        const destPath = path.join(extractDir, destName);
        assertNotReparsePath(destPath);
        output = await fs.promises.open(destPath, 'wx');
        wanted.delete(event.entry.path);
        written = 0;
      } else if (output && event.type === 'body') {
        written += event.data.length;
        remaining -= event.data.length;
        if (written > limits.maxEntryBytes || remaining < 0) {
          throw new Error(`archive entry exceeds ${limits.maxEntryBytes} bytes`);
        }
        // Body bytes alias the parser input. Finish each write before advancing.
        await output.writeFile(event.data);
      } else if (output && event.type === 'entryEnd') {
        await output.close();
        output = undefined;
      }
    });
  } finally {
    await output?.close();
  }
  for (const missing of wanted.keys()) {
    throw new Error(`archive member missing at extract time: ${missing}`);
  }

  const serverPath = path.join(extractDir, installedServerBasename(windows));
  if (!fs.existsSync(serverPath)) {
    throw new Error('Binary not found in archive');
  }
  const dapDest = path.join(extractDir, installedDapBasename(windows));
  const dapPath = inspected.dap !== null && fs.existsSync(dapDest) ? dapDest : null;
  return {
    serverPath,
    dapPath,
    serverMember: inspected.server.originalName,
    dapMember: inspected.dap?.originalName ?? null,
  };
}

/**
 * Inspect a managed-install archive against the versioned envelope, then extract
 * only the unique server executable and optional DAP into `extractDir`.
 *
 * Failure deletes `extractDir`. Callers still own the parent temp directory.
 */
export async function extractManagedArchive(
  options: ExtractManagedArchiveOptions,
): Promise<ExtractedManagedArchive> {
  const limits = options.limits ?? managedArchiveSafetyLimits();
  const { archivePath, extractDir, format, windows, cancellationToken } = options;

  throwIfCancelled(cancellationToken, 'Archive extraction cancelled');
  assertNotReparsePath(extractDir);
  fs.mkdirSync(extractDir, { recursive: true });
  assertNotReparsePath(extractDir);

  try {
    const inspected =
      format === 'zip'
        ? await inspectZip(archivePath, windows, limits, cancellationToken)
        : await inspectTar(archivePath, windows, limits, cancellationToken);

    throwIfCancelled(cancellationToken, 'Archive extraction cancelled');

    if (format === 'zip') {
      return await extractZipMembers(
        archivePath,
        extractDir,
        inspected,
        windows,
        limits,
        cancellationToken,
      );
    }
    return await extractTarMembers(
      archivePath,
      extractDir,
      inspected,
      windows,
      limits,
      cancellationToken,
    );
  } catch (error) {
    removeExtractTree(extractDir);
    throw error;
  }
}
