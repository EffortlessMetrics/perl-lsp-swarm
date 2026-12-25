import * as assert from 'assert';
import { createHash } from 'crypto';
import * as fs from 'fs';
import * as http from 'http';
import type { AddressInfo } from 'net';
import * as os from 'os';
import * as path from 'path';
import * as vscode from 'vscode';
import type { ReinstallCommandResult } from '../../commandResults';
import { runBoundedProcess } from '../../testAdapter';
import {
  definitionTargets,
  eventually,
  startInstalledExtension,
  writeInstalledJourneyReceipt,
} from './installedJourneySupport';
import { observeExtensionPrompts, type PromptObserver } from './installedPromptObserver';
import { installedExtension, workspaceRoot } from './everydayProject';
import {
  bundledBinaryPath,
  bundledDapPath,
  scanServerProcessIdentities,
  sha256,
  withTimeout,
  type ReceiptValue,
} from './journeySupport';

/**
 * The managed-download parts of `restart_recovery_rollback` and `install_upgrade_identity`
 * (#17126): a download that is corrupt, cut short or broken leaves the working server and debugger
 * in place, and a good one replaces both together, whichever release it carries.
 *
 * Releases come from a mirror on this machine (`perl-lsp.downloadBaseUrl`), so every byte and
 * every failure is chosen here. A version upgrade and a rollback between real releases
 * belong to #5903.
 */

const WINDOWS = process.platform === 'win32';
const SERVER = WINDOWS ? 'perllsp.exe' : 'perllsp';
const DEBUGGER = WINDOWS ? 'perl-dap.exe' : 'perl-dap';

interface Release {
  readonly archive: Buffer;
  /** The digest the mirror publishes, which a corrupt archive does not match. */
  readonly published: string;
}

interface Pair {
  readonly server: string;
  readonly debugger: string;
}

const digest = (bytes: Buffer): string => createHash('sha256').update(bytes).digest('hex');

suite('Installed server downloads', function () {
  this.timeout(240_000);

  const extension = installedExtension();
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'installed-managed-server-'));
  const script = path.join(workspaceRoot(), 'managed.pl');
  const releases = new Map<string, Release>();
  /** Archive names the extension asked for since the last test began. */
  const requested: string[] = [];
  const observations: ReceiptValue[] = [];
  const pairs: Record<'old' | 'new', Pair> = {
    old: { server: '', debugger: '' },
    new: { server: '', debugger: '' },
  };
  let offered: Release | undefined;
  let mirror: http.Server;
  let prompts: PromptObserver;
  let document: vscode.TextDocument;
  let identity: ReceiptValue;
  let managedRoot = '';
  let failed = false;

  /** Pack a server and debugger the way a release does, and return the pair's digests. */
  async function pack(name: string, server: Buffer, debugAdapter: Buffer): Promise<Pair> {
    const directory = path.join(scratch, name);
    fs.mkdirSync(directory, { recursive: true });
    fs.writeFileSync(path.join(directory, SERVER), server, { mode: 0o755 });
    fs.writeFileSync(path.join(directory, DEBUGGER), debugAdapter, { mode: 0o755 });
    const archive = path.join(scratch, `${name}${WINDOWS ? '.zip' : '.tar.gz'}`);
    // Windows ships a tar that writes zip files. Name it, because Git puts another one on PATH.
    const tar = WINDOWS
      ? path.join(process.env.SystemRoot ?? 'C:\\Windows', 'System32', 'tar.exe')
      : 'tar';
    const packed = await runBoundedProcess(
      tar,
      [WINDOWS ? '-acf' : '-czf', archive, '-C', directory, SERVER, DEBUGGER],
      { shell: false, timeoutMs: 60_000, maxOutputBytes: 65_536, terminationGraceMs: 1_000 },
    );
    assert.equal(packed.exitCode, 0, packed.stderr);
    const bytes = fs.readFileSync(archive);
    releases.set(name, { archive: bytes, published: digest(bytes) });
    return { server: digest(server), debugger: digest(debugAdapter) };
  }

  function offer(name: string): void {
    offered = releases.get(name);
    assert.ok(offered, `no release named ${name}`);
  }

  async function reinstall(): Promise<ReinstallCommandResult> {
    return withTimeout(
      'reinstall',
      vscode.commands.executeCommand<ReinstallCommandResult>('perl-lsp.reinstall'),
      90_000,
    );
  }

  /** The one downloaded server that runs now, with the digests of it and the debugger beside it. */
  async function runningPair(): Promise<Pair & { path: string }> {
    let found: string[] = [];
    await eventually(
      'one downloaded server to run',
      async () => {
        found = (await scanServerProcessIdentities(managedRoot)).map((process) => process.path);
        return found.length;
      },
      1,
    );
    const [server = ''] = found;
    return {
      path: server,
      server: sha256(server),
      debugger: sha256(path.join(path.dirname(server), DEBUGGER)),
    };
  }

  async function answers(): Promise<void> {
    await vscode.window.showTextDocument(document);
    await eventually(
      'go to definition',
      () => definitionTargets(document.uri, new vscode.Position(3, 8)),
      ['managed.pl:2:3-9'],
    );
  }

  /** No temporary directory still holds a download, and no lock blocks the next install. */
  function assertNothingLeft(): void {
    const downloads = fs
      .readdirSync(os.tmpdir())
      .filter((name) => /^perl-lsp-[A-Za-z0-9]{6}$/.test(name))
      .filter((name) =>
        requested.some((archive) => fs.existsSync(path.join(os.tmpdir(), name, archive))),
      );
    assert.deepEqual(downloads, [], 'a download was left behind');
    assert.ok(!fs.existsSync(path.join(managedRoot, 'managed_mutation_lock')), 'a lock was left');
  }

  suiteSetup(async () => {
    const server = fs.readFileSync(bundledBinaryPath(extension.extensionPath));
    const debugAdapter = fs.readFileSync(bundledDapPath(extension.extensionPath));
    // Extra bytes after the end of an executable are ignored, so both releases run while every
    // file in them has its own identity.
    const mark = (bytes: Buffer, name: string): Buffer => Buffer.concat([bytes, Buffer.from(name)]);
    pairs.old = await pack('old', mark(server, 'old'), mark(debugAdapter, 'old'));
    pairs.new = await pack('new', mark(server, 'new'), mark(debugAdapter, 'new'));
    await pack('not-a-program', Buffer.from('this is not a program'), mark(debugAdapter, 'bad'));
    const good = releases.get('new');
    assert.ok(good);
    const damaged = Buffer.from(good.archive);
    damaged.writeUInt8(damaged.readUInt8(damaged.length >> 1) ^ 0xff, damaged.length >> 1);
    releases.set('damaged', { archive: damaged, published: good.published });
    const short = good.archive.subarray(0, good.archive.length >> 1);
    releases.set('cut-short', { archive: short, published: digest(short) });

    mirror = http.createServer((request, response) => {
      const name = path.posix.basename(request.url ?? '');
      if (offered && name === 'SHA256SUMS') {
        const { published } = offered;
        response.end(requested.map((asked) => `${published}  ${asked}\n`).join(''));
      } else if (offered && name !== '') {
        requested.push(name);
        response.end(offered.archive);
      } else {
        response.writeHead(404).end();
      }
    });
    await new Promise<void>((resolve) => mirror.listen(0, '127.0.0.1', resolve));

    fs.writeFileSync(script, 'use strict;\nuse warnings;\nmy $value = 1;\nprint $value;\n');
    document = await vscode.workspace.openTextDocument(script);
    prompts = observeExtensionPrompts(extension);
    identity = (await startInstalledExtension(document)).identity;
    const { port } = mirror.address() as AddressInfo;
    await vscode.workspace
      .getConfiguration('perl-lsp')
      .update('downloadBaseUrl', `http://127.0.0.1:${port}`, vscode.ConfigurationTarget.Global);
  });

  setup(() => {
    requested.length = 0;
  });

  teardown(function () {
    failed ||= this.currentTest?.state !== 'passed';
  });

  suiteTeardown(async () => {
    prompts?.dispose();
    await vscode.workspace
      .getConfiguration('perl-lsp')
      .update('downloadBaseUrl', undefined, vscode.ConfigurationTarget.Global);
    await vscode.commands.executeCommand('workbench.action.closeAllEditors');
    mirror?.close();
    mirror?.closeAllConnections();
    fs.rmSync(scratch, { recursive: true, force: true });
    fs.rmSync(script, { force: true });
    if (!failed) writeInstalledJourneyReceipt(identity, observations);
  });

  test('installs a server and its debugger together', async () => {
    offer('old');
    const installed = await reinstall();
    assert.equal(installed.ok, true, JSON.stringify(installed));
    managedRoot = path.dirname(path.dirname(installed.serverPath));
    const running = await runningPair();
    assert.deepEqual({ server: running.server, debugger: running.debugger }, pairs.old);
    await answers();
    observations.push({ installed: running });
  });

  for (const [release, complaint] of [
    ['damaged', /checksum verification failed/i],
    ['cut-short', /extract|archive|corrupt/i],
    ['not-a-program', /health check|corrupt|incompatible/i],
  ] as const) {
    test(`a ${release} download keeps the working server and debugger`, async () => {
      const before = await runningPair();
      assert.deepEqual({ server: before.server, debugger: before.debugger }, pairs.old);
      const mark = prompts.prompts.length;
      offer(release);
      const result = await reinstall();
      assert.equal(result.ok, false, 'a broken download must not be reported as installed');
      const told = prompts.since(mark).filter((prompt) => prompt.kind === 'error');
      assert.ok(
        told.some((prompt) => complaint.test(prompt.message)),
        `the user must be told what went wrong: ${JSON.stringify(told)}`,
      );
      assert.deepEqual(await runningPair(), before, 'the working pair must run again unchanged');
      await answers();

      // The next start reads this selection, so it must still name the working pair.
      const pointer = path.join(managedRoot, 'current');
      const selected = fs.readFileSync(pointer, 'utf8').trim();
      assert.equal(path.join(managedRoot, selected, SERVER), before.path);
      assertNothingLeft();
      observations.push({ refused: release, told: told.map((prompt) => prompt.message) });
    });
  }

  test('replaces both files together with another release and with the first one again', async () => {
    for (const release of ['new', 'old'] as const) {
      const before = await runningPair();
      offer(release);
      const result = await reinstall();
      assert.equal(result.ok, true, JSON.stringify(result));
      const after = await runningPair();
      assert.notEqual(after.path, before.path);
      assert.deepEqual({ server: after.server, debugger: after.debugger }, pairs[release]);
      await answers();
      observations.push({ replaced_with: release, before, after });
      requested.length = 0;
    }
  });

  test('repairs a damaged installed server', async () => {
    const { path: damaged } = await runningPair();
    // Replace the file instead of writing into it: the running server still uses the old one.
    fs.rmSync(damaged, { force: true });
    fs.writeFileSync(damaged, 'damaged', { mode: 0o755 });
    offer('old');
    const result = await reinstall();
    assert.equal(result.ok, true, JSON.stringify(result));
    const { path: repaired, ...running } = await runningPair();
    assert.notEqual(repaired, damaged);
    assert.deepEqual(running, pairs.old);
    await answers();
    assertNothingLeft();
    observations.push({ repaired });
  });

  test('a check for updates says the newest release is installed', async () => {
    const mark = prompts.prompts.length;
    await withTimeout(
      'check for updates',
      vscode.commands.executeCommand('perl-lsp.checkForUpdate'),
      60_000,
    );
    await eventually(
      'an answer that the newest release is installed',
      () =>
        prompts
          .since(mark)
          .some(({ kind, message }) => kind === 'information' && /up to date/i.test(message)),
      true,
    );
    observations.push({ update_check: prompts.since(mark) });
  });
});
