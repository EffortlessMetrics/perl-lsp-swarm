import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import type { Readable } from 'stream';
import * as zlib from 'zlib';
import yauzl from 'yauzl';
import { extractManagedArchive } from '../managedArchiveExtract';
import type { CancellationTokenLike, DisposableLike } from '../boundedHttpJson';
import type { ManagedArchiveSafetyLimits } from '../managedArchiveSafetyPolicy';

class TestCancellationToken implements CancellationTokenLike {
  isCancellationRequested = false;
  private readonly listeners = new Set<() => void>();

  onCancellationRequested(listener: () => void): DisposableLike {
    this.listeners.add(listener);
    return {
      dispose: () => {
        this.listeners.delete(listener);
      },
    };
  }

  cancel(): void {
    this.isCancellationRequested = true;
    for (const listener of [...this.listeners]) {
      listener();
    }
  }
}

const TEST_LIMITS: ManagedArchiveSafetyLimits = {
  maxCompressedBytes: 64 * 1024,
  maxUncompressedBytes: 64,
  maxEntryBytes: 48,
  maxEntries: 4,
  maxPathBytes: 255,
  maxPathDepth: 3,
};

function octalField(value: number, length: number): string {
  return `${value.toString(8).padStart(length - 1, '0')}\0`;
}

function checksumUstar(header: Buffer): number {
  let sum = 0;
  for (const byte of header) {
    sum += byte;
  }
  return sum;
}

function ustarHeader(opts: {
  name: string;
  size: number;
  type: string;
  linkname?: string;
}): Buffer {
  const header = Buffer.alloc(512);
  header.write(opts.name, 0, 100, 'utf8');
  header.write(octalField(0o644, 8), 100, 8, 'ascii');
  header.write(octalField(0, 8), 108, 8, 'ascii');
  header.write(octalField(0, 8), 116, 8, 'ascii');
  header.write(octalField(opts.size, 12), 124, 12, 'ascii');
  header.write(octalField(Math.floor(Date.now() / 1000), 12), 136, 12, 'ascii');
  header.fill(0x20, 148, 156);
  header.write(opts.type, 156, 1, 'ascii');
  if (opts.linkname !== undefined) {
    header.write(opts.linkname, 157, 100, 'utf8');
  }
  header.write('ustar\0', 257, 6, 'ascii');
  header.write('00', 263, 2, 'ascii');
  const sum = checksumUstar(header);
  header.write(`${sum.toString(8).padStart(6, '0')}\0 `, 148, 8, 'ascii');
  return header;
}

function tarBytes(
  entries: ReadonlyArray<{ name: string; type: string; content?: string; linkname?: string }>,
): Buffer {
  const parts: Buffer[] = [];
  for (const entry of entries) {
    const content = Buffer.from(entry.content ?? '', 'utf8');
    const size = entry.type === '0' ? content.length : 0;
    const headerArgs =
      entry.linkname === undefined
        ? { name: entry.name, size, type: entry.type }
        : { name: entry.name, size, type: entry.type, linkname: entry.linkname };
    parts.push(ustarHeader(headerArgs));
    if (entry.type === '0') {
      parts.push(content);
      const pad = (512 - (content.length % 512)) % 512;
      if (pad > 0) {
        parts.push(Buffer.alloc(pad));
      }
    }
  }
  parts.push(Buffer.alloc(1024));
  return Buffer.concat(parts);
}

function writeTarGz(
  dest: string,
  entries: ReadonlyArray<{ name: string; type: string; content?: string; linkname?: string }>,
): void {
  fs.writeFileSync(dest, zlib.gzipSync(tarBytes(entries)));
}

function storedZip(entries: ReadonlyArray<[string, string]>, uncompressedLies?: number[]): Buffer {
  const locals: Buffer[] = [];
  const central: Buffer[] = [];
  let offset = 0;
  entries.forEach(([name, contents], index) => {
    const nameBytes = Buffer.from(name, 'utf8');
    const data = Buffer.from(contents, 'utf8');
    const crc = zlib.crc32(data);
    const declaredUncompressed = uncompressedLies?.[index] ?? data.length;

    const local = Buffer.alloc(30);
    local.writeUInt32LE(0x04034b50, 0);
    local.writeUInt16LE(20, 4);
    local.writeUInt32LE(crc, 14);
    local.writeUInt32LE(data.length, 18);
    local.writeUInt32LE(data.length, 22);
    local.writeUInt16LE(nameBytes.length, 26);
    locals.push(local, nameBytes, data);

    const header = Buffer.alloc(46);
    header.writeUInt32LE(0x02014b50, 0);
    header.writeUInt16LE(20, 4);
    header.writeUInt16LE(20, 6);
    header.writeUInt32LE(crc, 16);
    header.writeUInt32LE(data.length, 20);
    header.writeUInt32LE(declaredUncompressed, 24);
    header.writeUInt16LE(nameBytes.length, 28);
    header.writeUInt32LE(offset, 42);
    central.push(header, nameBytes);
    offset += local.length + nameBytes.length + data.length;
  });

  const centralBytes = Buffer.concat(central);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(entries.length, 8);
  end.writeUInt16LE(entries.length, 10);
  end.writeUInt32LE(centralBytes.length, 12);
  end.writeUInt32LE(offset, 16);
  return Buffer.concat([...locals, centralBytes, end]);
}

function storedZipWithDosAttributes(name: string, contents: string, attributes: number): Buffer {
  const bytes = storedZip([[name, contents]]);
  const eocd = bytes.lastIndexOf(Buffer.from([0x50, 0x4b, 0x05, 0x06]));
  if (eocd < 0) {
    throw new Error('stored ZIP fixture has no end of central directory');
  }
  const centralOffset = bytes.readUInt32LE(eocd + 16);
  bytes.writeUInt32LE(attributes, centralOffset + 38);
  return bytes;
}

function unixSymlinkZip(name: string, target: string): Buffer {
  const nameBytes = Buffer.from(name, 'utf8');
  const data = Buffer.from(target, 'utf8');
  const crc = zlib.crc32(data);
  const local = Buffer.alloc(30);
  local.writeUInt32LE(0x04034b50, 0);
  local.writeUInt16LE(20, 4);
  local.writeUInt32LE(crc, 14);
  local.writeUInt32LE(data.length, 18);
  local.writeUInt32LE(data.length, 22);
  local.writeUInt16LE(nameBytes.length, 26);
  const header = Buffer.alloc(46);
  header.writeUInt32LE(0x02014b50, 0);
  header.writeUInt16LE((3 << 8) | 20, 4); // UNIX made-by
  header.writeUInt16LE(20, 6);
  header.writeUInt32LE(crc, 16);
  header.writeUInt32LE(data.length, 20);
  header.writeUInt32LE(data.length, 24);
  header.writeUInt16LE(nameBytes.length, 28);
  header.writeUInt32LE(0xa0000000, 38); // S_IFLNK in high 16 bits
  header.writeUInt32LE(0, 42);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(1, 8);
  end.writeUInt16LE(1, 10);
  end.writeUInt32LE(header.length + nameBytes.length, 12);
  end.writeUInt32LE(local.length + nameBytes.length + data.length, 16);
  return Buffer.concat([local, nameBytes, data, header, nameBytes, end]);
}

function windowsReparseZip(name: string, target: string): Buffer {
  const nameBytes = Buffer.from(name, 'utf8');
  const data = Buffer.from(target, 'utf8');
  const crc = zlib.crc32(data);
  const local = Buffer.alloc(30);
  local.writeUInt32LE(0x04034b50, 0);
  local.writeUInt16LE(20, 4);
  local.writeUInt32LE(crc, 14);
  local.writeUInt32LE(data.length, 18);
  local.writeUInt32LE(data.length, 22);
  local.writeUInt16LE(nameBytes.length, 26);
  const header = Buffer.alloc(46);
  header.writeUInt32LE(0x02014b50, 0);
  header.writeUInt16LE((11 << 8) | 20, 4); // NTFS made-by
  header.writeUInt16LE(20, 6);
  header.writeUInt32LE(crc, 16);
  header.writeUInt32LE(data.length, 20);
  header.writeUInt32LE(data.length, 24);
  header.writeUInt16LE(nameBytes.length, 28);
  header.writeUInt32LE(0x00000400, 38); // FILE_ATTRIBUTE_REPARSE_POINT
  header.writeUInt32LE(0, 42);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(1, 8);
  end.writeUInt16LE(1, 10);
  end.writeUInt32LE(header.length + nameBytes.length, 12);
  end.writeUInt32LE(local.length + nameBytes.length + data.length, 16);
  return Buffer.concat([local, nameBytes, data, header, nameBytes, end]);
}

const VALID_POSIX = [
  { name: 'perllsp-0.17.0-x86_64-unknown-linux-gnu/', type: '5' },
  {
    name: 'perllsp-0.17.0-x86_64-unknown-linux-gnu/perllsp',
    type: '0',
    content: 'server-bytes',
  },
  {
    name: 'perllsp-0.17.0-x86_64-unknown-linux-gnu/perl-dap',
    type: '0',
    content: 'dap-bytes',
  },
  { name: 'perllsp-0.17.0-x86_64-unknown-linux-gnu/README.md', type: '0', content: 'docs' },
];

describe('extractManagedArchive', () => {
  let tmpDir: string;
  let extractDir: string;
  let sentinelPath: string;

  beforeEach(() => {
    tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'managed-ar-'));
    extractDir = path.join(tmpDir, 'extracted');
    sentinelPath = path.join(tmpDir, 'outside-sentinel');
    fs.writeFileSync(sentinelPath, 'untouched');
  });

  afterEach(() => {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  });

  function assertOutsideUnchanged(): void {
    expect(fs.readFileSync(sentinelPath, 'utf8')).toBe('untouched');
    expect(fs.existsSync(path.join(tmpDir, 'outside'))).toBe(false);
    expect(fs.existsSync(extractDir)).toBe(false);
  }

  test('extracts only the documented executables from a nested tar.gz', async () => {
    const archivePath = path.join(tmpDir, 'ok.tar.gz');
    writeTarGz(archivePath, VALID_POSIX);
    const result = await extractManagedArchive({
      archivePath,
      extractDir,
      format: 'tar.gz',
      windows: false,
      limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntryBytes: 256, maxEntries: 8 },
    });
    expect(fs.readFileSync(result.serverPath, 'utf8')).toBe('server-bytes');
    expect(result.dapPath && fs.readFileSync(result.dapPath, 'utf8')).toBe('dap-bytes');
    expect(fs.existsSync(path.join(extractDir, 'README.md'))).toBe(false);
    expect(fs.readdirSync(extractDir).sort()).toEqual(['perl-dap', 'perllsp']);
    expect(fs.readFileSync(sentinelPath, 'utf8')).toBe('untouched');
  });

  test('streams a multi-chunk tar executable and skips the next member', async () => {
    const archivePath = path.join(tmpDir, 'stream.tar.gz');
    const content = Array.from({ length: 20000 }, (_, i) => String(i)).join(',');
    writeTarGz(archivePath, [
      { name: 'bin/perllsp', type: '0', content },
      { name: 'bin/README', type: '0', content: 'not executable' },
      { name: 'bin/perl-dap', type: '0', content: 'dap' },
    ]);
    const result = await extractManagedArchive({
      archivePath,
      extractDir,
      format: 'tar.gz',
      windows: false,
    });
    expect(result.serverMember).toBe('bin/perllsp');
    expect(result.dapMember).toBe('bin/perl-dap');
    expect(fs.readFileSync(result.serverPath, 'utf8')).toBe(content);
    expect(result.dapPath && fs.readFileSync(result.dapPath, 'utf8')).toBe('dap');
    expect(fs.readdirSync(extractDir).sort()).toEqual(['perl-dap', 'perllsp']);
  });

  test('rejects a truncated tar member even when the gzip stream is intact', async () => {
    const archivePath = path.join(tmpDir, 'short.tar.gz');
    const tar = tarBytes([{ name: 'perllsp', type: '0', content: 'server' }]);
    fs.writeFileSync(archivePath, zlib.gzipSync(tar.subarray(0, 512 + 3)));
    await expect(
      extractManagedArchive({ archivePath, extractDir, format: 'tar.gz', windows: false }),
    ).rejects.toThrow(/malformed tar.gz archive: .*truncated input/i);
    assertOutsideUnchanged();
  });

  test.each([
    ['a cut gzip trailer', (gz: Buffer) => gz.subarray(0, gz.length - 4)],
    [
      'a corrupt gzip CRC',
      (gz: Buffer) => {
        const bad = Buffer.from(gz);
        bad.writeUInt8(bad.readUInt8(bad.length - 8) ^ 0xff, bad.length - 8);
        return bad;
      },
    ],
  ])('rejects %s after a complete tar stream', async (_label, damage) => {
    const archivePath = path.join(tmpDir, 'trailer.tar.gz');
    fs.writeFileSync(archivePath, damage(zlib.gzipSync(tarBytes(VALID_POSIX))));
    await expect(
      extractManagedArchive({ archivePath, extractDir, format: 'tar.gz', windows: false }),
    ).rejects.toThrow(/malformed tar.gz archive/i);
    assertOutsideUnchanged();
  });

  test('checks the decompression ratio before writing a tar executable', async () => {
    const archivePath = path.join(tmpDir, 'ratio.tar.gz');
    writeTarGz(archivePath, [{ name: 'perllsp', type: '0', content: 'x'.repeat(128 * 1024) }]);
    const open = jest.spyOn(fs.promises, 'open');
    try {
      await expect(
        extractManagedArchive({ archivePath, extractDir, format: 'tar.gz', windows: false }),
      ).rejects.toThrow(/exceeds maximum decompression ratio/);
      expect(open).not.toHaveBeenCalled();
      assertOutsideUnchanged();
    } finally {
      open.mockRestore();
    }
  });

  test('preserves filesystem errors during tar writes and removes the partial file', async () => {
    const archivePath = path.join(tmpDir, 'disk-full.tar.gz');
    writeTarGz(archivePath, VALID_POSIX);
    const diskFull = Object.assign(new Error('no space left on device'), {
      code: 'ENOSPC',
      syscall: 'write',
    });
    const open = fs.promises.open;
    const spy = jest.spyOn(fs.promises, 'open').mockImplementationOnce(async (...args) => {
      const handle = await open(...args);
      jest.spyOn(handle, 'writeFile').mockRejectedValueOnce(diskFull);
      return handle;
    });
    try {
      await expect(
        extractManagedArchive({ archivePath, extractDir, format: 'tar.gz', windows: false }),
      ).rejects.toBe(diskFull);
      assertOutsideUnchanged();
    } finally {
      spy.mockRestore();
    }
  });

  test('cancels after a tar write and removes the partial executable', async () => {
    const archivePath = path.join(tmpDir, 'cancelled.tar.gz');
    writeTarGz(archivePath, VALID_POSIX);
    const serverPath = path.join(extractDir, 'perllsp');
    let sawWrite = false;
    const token: CancellationTokenLike = {
      get isCancellationRequested() {
        sawWrite ||= (fs.statSync(serverPath, { throwIfNoEntry: false })?.size ?? 0) > 0;
        return sawWrite;
      },
      onCancellationRequested: () => ({ dispose() {} }),
    };
    await expect(
      extractManagedArchive({
        archivePath,
        extractDir,
        format: 'tar.gz',
        windows: false,
        cancellationToken: token,
      }),
    ).rejects.toThrow('Archive extraction cancelled');
    expect(sawWrite).toBe(true);
    assertOutsideUnchanged();
  });

  test('extracts only the documented executables from a windows zip', async () => {
    const archivePath = path.join(tmpDir, 'ok.zip');
    fs.writeFileSync(
      archivePath,
      storedZip([
        ['perllsp.exe', 'win-server'],
        ['perl-dap.exe', 'win-dap'],
        ['README.md', 'docs'],
      ]),
    );
    const result = await extractManagedArchive({
      archivePath,
      extractDir,
      format: 'zip',
      windows: true,
      limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntryBytes: 256, maxEntries: 8 },
    });
    expect(fs.readFileSync(result.serverPath, 'utf8')).toBe('win-server');
    expect(result.dapPath && fs.readFileSync(result.dapPath, 'utf8')).toBe('win-dap');
    expect(fs.readdirSync(extractDir).sort()).toEqual(['perl-dap.exe', 'perllsp.exe']);
  });

  test('rejects a tiny tar.gz that expands past the cumulative uncompressed ceiling', async () => {
    const archivePath = path.join(tmpDir, 'bomb.tar.gz');
    writeTarGz(archivePath, [{ name: 'perllsp', type: '0', content: 'x'.repeat(65) }]);
    await expect(
      extractManagedArchive({
        archivePath,
        extractDir,
        format: 'tar.gz',
        windows: false,
        limits: TEST_LIMITS,
      }),
    ).rejects.toThrow(/exceeds 64 uncompressed bytes|exceeds 48 bytes/);
    assertOutsideUnchanged();
  });

  test('rejects an archive past the entry-count ceiling', async () => {
    const archivePath = path.join(tmpDir, 'many.tar.gz');
    writeTarGz(archivePath, [
      { name: 'perllsp', type: '0', content: 'srv' },
      { name: 'a', type: '0', content: '1' },
      { name: 'b', type: '0', content: '2' },
      { name: 'c', type: '0', content: '3' },
      { name: 'd', type: '0', content: '4' },
    ]);
    await expect(
      extractManagedArchive({
        archivePath,
        extractDir,
        format: 'tar.gz',
        windows: false,
        limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntries: 4 },
      }),
    ).rejects.toThrow('exceeds 4 entries');
    assertOutsideUnchanged();
  });

  test('rejects a zip past the entry-count ceiling before extracting members', async () => {
    const archivePath = path.join(tmpDir, 'many.zip');
    fs.writeFileSync(
      archivePath,
      storedZip([
        ['perllsp.exe', 'srv'],
        ['a.txt', '1'],
        ['b.txt', '2'],
        ['c.txt', '3'],
        ['d.txt', '4'],
      ]),
    );
    await expect(
      extractManagedArchive({
        archivePath,
        extractDir,
        format: 'zip',
        windows: true,
        limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntries: 4 },
      }),
    ).rejects.toThrow('exceeds 4 entries');
    assertOutsideUnchanged();
  });

  test('rejects zip64 entry-count sentinels before materializing the table', async () => {
    const archivePath = path.join(tmpDir, 'zip64.zip');
    const bytes = Buffer.from(
      storedZip([
        ['perllsp.exe', 'srv'],
        ['README.md', 'docs'],
      ]),
    );
    bytes.writeUInt16LE(0xffff, bytes.length - 14);
    bytes.writeUInt16LE(0xffff, bytes.length - 12);
    fs.writeFileSync(archivePath, bytes);
    await expect(
      extractManagedArchive({
        archivePath,
        extractDir,
        format: 'zip',
        windows: true,
        limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntries: 8 },
      }),
    ).rejects.toThrow('exceeds 8 entries');
    assertOutsideUnchanged();
  });

  test('rejects parent-path and absolute-path tar members before writing outside the root', async () => {
    const parentArchive = path.join(tmpDir, 'parent.tar.gz');
    writeTarGz(parentArchive, [
      { name: '../outside', type: '0', content: 'escaped' },
      { name: 'perllsp', type: '0', content: 'srv' },
    ]);
    await expect(
      extractManagedArchive({
        archivePath: parentArchive,
        extractDir,
        format: 'tar.gz',
        windows: false,
        limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntries: 8 },
      }),
    ).rejects.toThrow(/unsafe archive member path/);
    assertOutsideUnchanged();

    const absArchive = path.join(tmpDir, 'abs.tar.gz');
    writeTarGz(absArchive, [
      { name: '/tmp/evil', type: '0', content: 'escaped' },
      { name: 'perllsp', type: '0', content: 'srv' },
    ]);
    await expect(
      extractManagedArchive({
        archivePath: absArchive,
        extractDir,
        format: 'tar.gz',
        windows: false,
        limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntries: 8 },
      }),
    ).rejects.toThrow(/unsafe archive member path/);
    assertOutsideUnchanged();
  });

  test('rejects a zip member that escapes with ..', async () => {
    const archivePath = path.join(tmpDir, 'escape.zip');
    fs.writeFileSync(
      archivePath,
      storedZip([
        ['perllsp.exe', 'srv'],
        ['../outside', 'escaped'],
      ]),
    );
    await expect(
      extractManagedArchive({
        archivePath,
        extractDir,
        format: 'zip',
        windows: true,
        limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntries: 8 },
      }),
    ).rejects.toThrow(/unsafe archive member path/);
    assertOutsideUnchanged();
  });

  test('rejects a zip member containing a backslash before extraction', async () => {
    const archivePath = path.join(tmpDir, 'backslash.zip');
    fs.writeFileSync(
      archivePath,
      storedZip([
        ['perllsp.exe', 'srv'],
        ['nested\\outside', 'escaped'],
      ]),
    );
    await expect(
      extractManagedArchive({
        archivePath,
        extractDir,
        format: 'zip',
        windows: true,
        limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntries: 8 },
      }),
    ).rejects.toThrow(/unsafe archive member path/);
    assertOutsideUnchanged();
  });

  test('rejects a DOS directory-bit executable member without a trailing slash', async () => {
    const archivePath = path.join(tmpDir, 'dos-directory.zip');
    fs.writeFileSync(archivePath, storedZipWithDosAttributes('perllsp.exe', '', 0x10));
    await expect(
      extractManagedArchive({
        archivePath,
        extractDir,
        format: 'zip',
        windows: true,
        limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntries: 8 },
      }),
    ).rejects.toThrow('Binary not found in archive');
    assertOutsideUnchanged();
  });

  test('rejects tar symlinks and hardlinks that point outside the extraction root', async () => {
    const symlinkArchive = path.join(tmpDir, 'sym.tar.gz');
    writeTarGz(symlinkArchive, [
      { name: 'perllsp', type: '0', content: 'srv' },
      { name: 'link-out', type: '2', linkname: '../outside-sentinel' },
    ]);
    await expect(
      extractManagedArchive({
        archivePath: symlinkArchive,
        extractDir,
        format: 'tar.gz',
        windows: false,
        limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntries: 8 },
      }),
    ).rejects.toThrow(/archive links are not accepted/);
    assertOutsideUnchanged();

    const hardlinkArchive = path.join(tmpDir, 'hard.tar.gz');
    writeTarGz(hardlinkArchive, [
      { name: 'perllsp', type: '0', content: 'srv' },
      { name: 'alias', type: '1', linkname: '../outside-sentinel' },
    ]);
    await expect(
      extractManagedArchive({
        archivePath: hardlinkArchive,
        extractDir,
        format: 'tar.gz',
        windows: false,
        limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntries: 8 },
      }),
    ).rejects.toThrow(/archive links are not accepted/);
    assertOutsideUnchanged();
  });

  test('rejects a zip unix symlink entry', async () => {
    const archivePath = path.join(tmpDir, 'sym.zip');
    fs.writeFileSync(archivePath, unixSymlinkZip('perllsp.exe', '../outside-sentinel'));
    await expect(
      extractManagedArchive({
        archivePath,
        extractDir,
        format: 'zip',
        windows: true,
        limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntries: 8 },
      }),
    ).rejects.toThrow(/archive links are not accepted/);
    assertOutsideUnchanged();
  });

  test('rejects a zip windows reparse/junction member before writing', async () => {
    const archivePath = path.join(tmpDir, 'reparse.zip');
    fs.writeFileSync(archivePath, windowsReparseZip('perllsp.exe', '../outside-sentinel'));
    await expect(
      extractManagedArchive({
        archivePath,
        extractDir,
        format: 'zip',
        windows: true,
        limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntries: 8 },
      }),
    ).rejects.toThrow(/archive links are not accepted/);
    assertOutsideUnchanged();
  });

  test('rejects extractDir when it is a host symlink or junction alias', async () => {
    const decoy = path.join(tmpDir, 'decoy');
    fs.mkdirSync(decoy);
    try {
      fs.symlinkSync(decoy, extractDir, process.platform === 'win32' ? 'junction' : undefined);
    } catch (error) {
      const err = error as NodeJS.ErrnoException;
      if (process.platform === 'win32' && (err.code === 'EPERM' || err.errno === 1314)) {
        process.stderr.write(
          'skipping Windows junction fixture: SeCreateSymbolicLinkPrivilege is not held\n',
        );
        return;
      }
      throw error;
    }
    expect(fs.lstatSync(extractDir).isSymbolicLink()).toBe(true);

    const archivePath = path.join(tmpDir, 'ok.tar.gz');
    writeTarGz(archivePath, VALID_POSIX);
    await expect(
      extractManagedArchive({
        archivePath,
        extractDir,
        format: 'tar.gz',
        windows: false,
        limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntryBytes: 256, maxEntries: 8 },
      }),
    ).rejects.toThrow(/symlink or reparse point/);
    expect(fs.readFileSync(sentinelPath, 'utf8')).toBe('untouched');
    expect(fs.existsSync(path.join(decoy, 'perllsp'))).toBe(false);
    expect(fs.existsSync(path.join(decoy, 'perl-dap'))).toBe(false);
  });

  test('rejects a FIFO tar entry', async () => {
    const archivePath = path.join(tmpDir, 'fifo.tar.gz');
    writeTarGz(archivePath, [
      { name: 'perllsp', type: '0', content: 'srv' },
      { name: 'pipe', type: '6' },
    ]);
    await expect(
      extractManagedArchive({
        archivePath,
        extractDir,
        format: 'tar.gz',
        windows: false,
        limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntries: 8 },
      }),
    ).rejects.toThrow(/archive special entry types are not accepted/);
    assertOutsideUnchanged();
  });

  test('fails duplicate and case-colliding perllsp identities instead of traversal order', async () => {
    const duplicateArchive = path.join(tmpDir, 'dup.tar.gz');
    writeTarGz(duplicateArchive, [
      { name: 'pkg/perllsp', type: '0', content: 'one' },
      { name: 'other/perl-lsp', type: '0', content: 'two' },
    ]);
    await expect(
      extractManagedArchive({
        archivePath: duplicateArchive,
        extractDir,
        format: 'tar.gz',
        windows: false,
        limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntries: 8 },
      }),
    ).rejects.toThrow(/ambiguous executable identity/);
    assertOutsideUnchanged();

    const caseArchive = path.join(tmpDir, 'case.tar.gz');
    writeTarGz(caseArchive, [
      { name: 'pkg/perllsp', type: '0', content: 'one' },
      { name: 'pkg/Perllsp', type: '0', content: 'two' },
    ]);
    await expect(
      extractManagedArchive({
        archivePath: caseArchive,
        extractDir,
        format: 'tar.gz',
        windows: false,
        limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntries: 8 },
      }),
    ).rejects.toThrow(/case-colliding archive member|ambiguous executable identity/);
    assertOutsideUnchanged();
  });

  test('rejects cancellation during extraction and leaves no extracted candidate', async () => {
    const archivePath = path.join(tmpDir, 'ok.tar.gz');
    writeTarGz(archivePath, VALID_POSIX);
    const token = new TestCancellationToken();
    token.cancel();
    await expect(
      extractManagedArchive({
        archivePath,
        extractDir,
        format: 'tar.gz',
        windows: false,
        limits: { ...TEST_LIMITS, maxUncompressedBytes: 1024, maxEntryBytes: 256, maxEntries: 8 },
        cancellationToken: token,
      }),
    ).rejects.toThrow('Archive extraction cancelled');
    assertOutsideUnchanged();
  });

  test('cancels after ZIP streaming begins and destroys the extraction tree', async () => {
    const archivePath = path.join(tmpDir, 'cancelled.zip');
    fs.writeFileSync(archivePath, storedZip([['perllsp.exe', 'x'.repeat(256 * 1024)]]));
    const token = new TestCancellationToken();
    let streamStarted = false;
    const originalOpenReadStream = yauzl.ZipFile.prototype.openReadStreamPromise;
    const openReadStream = jest.spyOn(yauzl.ZipFile.prototype, 'openReadStreamPromise');
    openReadStream.mockImplementation(async function (this: yauzl.ZipFile, entry) {
      const stream = await originalOpenReadStream.call(this, entry);
      stream.once('data', () => {
        streamStarted = true;
        token.cancel();
      });
      return stream;
    });
    try {
      await expect(
        extractManagedArchive({
          archivePath,
          extractDir,
          format: 'zip',
          windows: true,
          limits: {
            ...TEST_LIMITS,
            maxUncompressedBytes: 512 * 1024,
            maxEntryBytes: 512 * 1024,
          },
          cancellationToken: token,
        }),
      ).rejects.toThrow('Archive extraction cancelled');
    } finally {
      openReadStream.mockRestore();
    }
    expect(streamStarted).toBe(true);
    expect(token.isCancellationRequested).toBe(true);
    assertOutsideUnchanged();
  });

  test('cancels while opening a ZIP stream and destroys a late stream', async () => {
    const archivePath = path.join(tmpDir, 'cancelled-before-stream.zip');
    fs.writeFileSync(archivePath, storedZip([['perllsp.exe', 'x'.repeat(256 * 1024)]]));
    const token = new TestCancellationToken();
    let enterOpen: () => void = () => {};
    const openEntered = new Promise<void>((resolve) => {
      enterOpen = resolve;
    });
    let releaseOpen: () => void = () => {};
    const openReleased = new Promise<void>((resolve) => {
      releaseOpen = resolve;
    });
    let streamReady: () => void = () => {};
    const streamOpened = new Promise<void>((resolve) => {
      streamReady = resolve;
    });
    let lateStream: Readable | undefined;
    const originalOpenReadStream = yauzl.ZipFile.prototype.openReadStreamPromise;
    const openReadStream = jest.spyOn(yauzl.ZipFile.prototype, 'openReadStreamPromise');
    openReadStream.mockImplementation(async function (this: yauzl.ZipFile, entry) {
      enterOpen();
      const opened = await originalOpenReadStream.call(this, entry);
      streamReady();
      await openReleased;
      lateStream = opened;
      return opened;
    });
    const extraction = extractManagedArchive({
      archivePath,
      extractDir,
      format: 'zip',
      windows: true,
      limits: {
        ...TEST_LIMITS,
        maxUncompressedBytes: 512 * 1024,
        maxEntryBytes: 512 * 1024,
      },
      cancellationToken: token,
    });
    const bounded = async <T>(promise: Promise<T>): Promise<T | 'timeout'> => {
      let watchdog: ReturnType<typeof setTimeout> | undefined;
      try {
        return await Promise.race([
          promise,
          new Promise<'timeout'>((resolve) => {
            watchdog = setTimeout(() => resolve('timeout'), 1000);
          }),
        ]);
      } finally {
        if (watchdog !== undefined) {
          clearTimeout(watchdog);
        }
      }
    };
    let outcome: 'rejected' | 'resolved' | 'timeout' = 'timeout';
    try {
      const entered = await bounded(openEntered);
      const opened = entered === 'timeout' ? 'timeout' : await bounded(streamOpened);
      if (opened !== 'timeout') {
        token.cancel();
        const result = await bounded(
          extraction.then(
            () => 'resolved' as const,
            () => 'rejected' as const,
          ),
        );
        outcome = result === 'timeout' ? 'timeout' : result;
      }
    } finally {
      releaseOpen();
      await bounded(
        extraction.then(
          () => undefined,
          () => undefined,
        ),
      );
      for (let attempt = 0; attempt < 5 && lateStream === undefined; attempt += 1) {
        await new Promise<void>((resolve) => setImmediate(resolve));
      }
      openReadStream.mockRestore();
    }
    expect(outcome).toBe('rejected');
    expect(lateStream?.destroyed).toBe(true);
    assertOutsideUnchanged();
  });

  test('cancels when ZIP enumeration completes after streaming the selected member', async () => {
    const archivePath = path.join(tmpDir, 'cancelled-after-enumeration.zip');
    fs.writeFileSync(archivePath, storedZip([['perllsp.exe', 'x'.repeat(256 * 1024)]]));
    const token = new TestCancellationToken();
    let streamOpened = false;
    const originalOpenReadStream = yauzl.ZipFile.prototype.openReadStreamPromise;
    const openReadStream = jest.spyOn(yauzl.ZipFile.prototype, 'openReadStreamPromise');
    openReadStream.mockImplementation(async function (this: yauzl.ZipFile, entry) {
      const stream = await originalOpenReadStream.call(this, entry);
      streamOpened = true;
      return stream;
    });
    const originalEachEntry = yauzl.ZipFile.prototype.eachEntry;
    const eachEntry = jest.spyOn(yauzl.ZipFile.prototype, 'eachEntry');
    eachEntry.mockImplementation(function (this: yauzl.ZipFile) {
      const iterator = originalEachEntry.call(this);
      return (async function* () {
        for await (const entry of iterator) {
          yield entry;
        }
        if (streamOpened) {
          token.cancel();
        }
      })();
    });
    try {
      await expect(
        extractManagedArchive({
          archivePath,
          extractDir,
          format: 'zip',
          windows: true,
          limits: {
            ...TEST_LIMITS,
            maxUncompressedBytes: 512 * 1024,
            maxEntryBytes: 512 * 1024,
          },
          cancellationToken: token,
        }),
      ).rejects.toThrow('Archive extraction cancelled');
    } finally {
      eachEntry.mockRestore();
      openReadStream.mockRestore();
    }
    expect(streamOpened).toBe(true);
    expect(token.isCancellationRequested).toBe(true);
    assertOutsideUnchanged();
  });

  test('admits a fixture at the injected uncompressed ceiling', async () => {
    const archivePath = path.join(tmpDir, 'near.tar.gz');
    writeTarGz(archivePath, [{ name: 'perllsp', type: '0', content: 'x'.repeat(48) }]);
    const result = await extractManagedArchive({
      archivePath,
      extractDir,
      format: 'tar.gz',
      windows: false,
      limits: { ...TEST_LIMITS, maxUncompressedBytes: 48, maxEntryBytes: 48, maxEntries: 4 },
    });
    expect(fs.readFileSync(result.serverPath, 'utf8')).toHaveLength(48);
    expect(result.dapPath).toBeNull();
  });
});
