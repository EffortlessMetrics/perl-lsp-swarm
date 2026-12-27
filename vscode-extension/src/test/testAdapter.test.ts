import * as childProcesses from 'child_process';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import * as vscode from 'vscode';
import type { ChildProcess, spawn } from 'child_process';
import { EventEmitter } from 'events';
import { PassThrough } from 'stream';
import {
  defaultPerlCandidates,
  describeFileFailure,
  parseSubtestResults,
  parseTapOutput,
  PerlTestAdapter,
  runBoundedProcess,
  resolveProveCommand,
  isNoTapSourceResolutionFailure,
} from '../testAdapter';

function fakeChildProcess(): ChildProcess {
  const child = new EventEmitter() as ChildProcess;
  Object.assign(child, {
    pid: 7418,
    exitCode: null,
    signalCode: null,
    stdin: new PassThrough(),
    stdout: new PassThrough(),
    stderr: new PassThrough(),
    kill: jest.fn(() => true),
  });
  return child;
}

describe('test adapter TAP parsing', () => {
  test('summarizes top-level TAP without counting indented subtests', () => {
    const output = [
      '# Subtest: nested',
      '    ok 1 - inner',
      '    1..1',
      'ok 1 - nested',
      '1..1',
    ].join('\n');

    expect(parseTapOutput(output)).toEqual({
      total: 1,
      passed: 1,
      failed: 0,
      skipped: 0,
      bailOut: null,
    });
  });

  test('preserves bailout text and plan count', () => {
    expect(parseTapOutput('Bail out! database unavailable\n1..3')).toEqual({
      total: 3,
      passed: 0,
      failed: 0,
      skipped: 0,
      bailOut: 'database unavailable',
    });
  });

  test('counts TODO failures as skipped, not failed', () => {
    const output = ['not ok 1 - future feature # TODO not implemented yet', '1..1'].join('\n');
    expect(parseTapOutput(output)).toEqual({
      total: 1,
      passed: 0,
      failed: 0,
      skipped: 1,
      bailOut: null,
    });
  });

  test('counts SKIP passes as skipped, not passed', () => {
    const output = ['ok 1 - platform-specific # SKIP only on linux', '1..1'].join('\n');
    expect(parseTapOutput(output)).toEqual({
      total: 1,
      passed: 0,
      failed: 0,
      skipped: 1,
      bailOut: null,
    });
  });

  test('maps successful and failed subtests with diagnostics', () => {
    const output = [
      '# Subtest: passes',
      '    ok 1 - assertion',
      '    1..1',
      'ok 1 - passes',
      '# Subtest: fails',
      '    not ok 1 - assertion',
      "    # Failed test 'assertion'",
      '    1..1',
      'not ok 2 - fails',
    ].join('\n');

    expect([...parseSubtestResults(output).entries()]).toEqual([
      ['passes', { ok: true, diagnostic: '', duration: 0 }],
      ['fails', { ok: false, diagnostic: "# Failed test 'assertion'", duration: 0 }],
    ]);
  });

  test('recognizes only a no-TAP source admission failure', () => {
    const stderr =
      "Cannot detect source of 'selected café_日本語.t'! at TAP::Parser::IteratorFactory.pm line 256.";
    expect(isNoTapSourceResolutionFailure('', stderr)).toBe(true);
    expect(isNoTapSourceResolutionFailure('1..1\nnot ok 1 - assertion\n', stderr)).toBe(false);
    expect(isNoTapSourceResolutionFailure('', 'Cannot detect source of selected.t')).toBe(false);
  });
});

describe('bounded prove process execution', () => {
  test.each([
    ['ASCII and metacharacters', 'selected space & [1] {a,b}.t', false],
    ['Unicode and metacharacters', 'selected café_日本語 [1] {a,b}.t', false],
    ['ASCII file removed after discovery', 'selected-removed [1] {a,b}.t', true],
  ])(
    'runs the registered Test Explorer profile with the selected file on stdin (%s)',
    async (label, fixtureName, removeBeforeRun) => {
      if (process.platform !== 'win32') {
        return;
      }

      const root = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-profile-'));
      const fixture = path.join(root, fixtureName);
      const marker = path.join(root, 'selected-marker.txt');
      const uri = vscode.Uri.file(fixture);
      fs.writeFileSync(
        fixture,
        [
          'use strict;',
          'open my $marker, ">", $ENV{PERL_LSP_SELECTED_MARKER} or die $!;',
          'print {$marker} "$0\\n";',
          'close $marker or die $!;',
          'print "1..1\\n";',
          'print "ok 1 - selected profile\\n";',
          '',
        ].join('\n'),
        'utf8',
      );

      const adapter = new PerlTestAdapter();
      const controller = (vscode.tests.createTestController as jest.Mock).mock.results.at(-1)
        ?.value as {
        createRunProfile: jest.Mock;
        createTestRun: jest.Mock;
      };
      const profile = controller.createRunProfile.mock.calls[0]?.[2] as (
        request: unknown,
        token: unknown,
      ) => Promise<void>;
      const child = { id: `${uri}::selected`, label: 'selected', uri };
      const fileItem = {
        id: uri.toString(),
        label: path.basename(fixture),
        uri,
        children: {
          size: 1,
          forEach: (callback: (item: typeof child) => void) => callback(child),
        },
      };
      const previousMarker = process.env.PERL_LSP_SELECTED_MARKER;
      process.env.PERL_LSP_SELECTED_MARKER = marker;
      try {
        if (removeBeforeRun) {
          fs.rmSync(fixture);
        }
        await profile(
          { include: [fileItem] },
          {
            isCancellationRequested: false,
            onCancellationRequested: () => ({ dispose: jest.fn() }),
          },
        );
        const run = controller.createTestRun.mock.results[0]?.value;
        if (fs.existsSync(marker)) {
          expect(fs.readFileSync(marker, 'utf8').trim()).toBe(path.normalize(fixture));
          expect(run.passed).toHaveBeenCalledWith(fileItem, expect.any(Number));
          expect(run.errored).not.toHaveBeenCalled();
          expect(run.failed).not.toHaveBeenCalled();
        } else {
          expect(label).toMatch(/Unicode|removed/);
          expect(run.passed).not.toHaveBeenCalled();
          expect(run.failed).not.toHaveBeenCalled();
          expect(run.errored).toHaveBeenCalledWith(
            fileItem,
            expect.objectContaining({
              message: expect.stringContaining(path.normalize(fixture)),
            }),
            expect.any(Number),
          );
          expect(run.errored.mock.calls[0][1].message).toContain(
            removeBeforeRun
              ? `The Perl test harness could not open the selected file ${path.normalize(fixture)}`
              : 'selected path contains non-ASCII characters',
          );
          expect(run.errored.mock.calls[0][1].message).toContain('Cannot detect source of');
        }
      } finally {
        if (previousMarker === undefined) delete process.env.PERL_LSP_SELECTED_MARKER;
        else process.env.PERL_LSP_SELECTED_MARKER = previousMarker;
        adapter.dispose();
        fs.rmSync(root, { recursive: true, force: true });
      }
    },
    30_000,
  );

  test('shows what a failed run printed and marks the line of the failed check', async () => {
    if (process.platform === 'win32') {
      return; // The stand-in for prove is a shell script.
    }

    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-output-'));
    const uri = vscode.Uri.file(path.join(root, 'cart.t'));
    fs.writeFileSync(
      path.join(root, 'prove'),
      [
        '#!/bin/sh',
        'echo "not ok 1 - total"',
        'echo "1..1"',
        `echo "#   Failed test 'total'" >&2`,
        `echo "#   at ${uri.fsPath} line 4." >&2`,
        'exit 1',
      ].join('\n'),
      { mode: 0o755 },
    );
    // `prove` is looked for beside the `perl` that is found first.
    const childProcess = require('child_process') as { execFileSync: () => string };
    const original = childProcess.execFileSync;
    childProcess.execFileSync = () => path.join(root, 'perl');
    const adapter = new PerlTestAdapter();
    const controller = (vscode.tests.createTestController as jest.Mock).mock.results.at(-1)
      ?.value as { createRunProfile: jest.Mock; createTestRun: jest.Mock };
    const profile = controller.createRunProfile.mock.calls[0]?.[2] as (
      request: unknown,
      token: unknown,
    ) => Promise<void>;
    const child = { id: `${uri}::total`, label: 'total', uri };
    const fileItem = {
      id: uri.toString(),
      label: 'cart.t',
      uri,
      children: { size: 1, forEach: (callback: (item: typeof child) => void) => callback(child) },
    };
    try {
      await profile(
        { include: [fileItem] },
        { isCancellationRequested: false, onCancellationRequested: () => ({ dispose: jest.fn() }) },
      );

      const run = controller.createTestRun.mock.results[0]?.value;
      expect(run.appendOutput).toHaveBeenCalledWith(
        expect.stringMatching(/not ok 1 - total\r\n[^]*Failed test 'total'\r\n/),
        undefined,
        fileItem,
      );
      expect(run.failed).toHaveBeenCalledTimes(1);
      expect(run.failed.mock.calls[0][1].location.range).toEqual(new vscode.Position(3, 0));
    } finally {
      childProcess.execFileSync = original;
      adapter.dispose();
      fs.rmSync(root, { recursive: true, force: true });
    }
  });

  test('marks the selected file and subtest errored when the registered profile cannot resolve Perl', async () => {
    if (process.platform !== 'win32') {
      return;
    }

    const childProcess = require('child_process') as {
      execFileSync: (...args: unknown[]) => Buffer | string;
    };
    const original = childProcess.execFileSync;
    childProcess.execFileSync = () => {
      throw new Error('Perl unavailable for registered profile');
    };
    const fixture = path.join(os.tmpdir(), 'perl-lsp-missing-perl.t');
    const uri = vscode.Uri.file(fixture);
    const adapter = new PerlTestAdapter();
    const controller = (vscode.tests.createTestController as jest.Mock).mock.results.at(-1)
      ?.value as {
      createRunProfile: jest.Mock;
      createTestRun: jest.Mock;
    };
    const profile = controller.createRunProfile.mock.calls[0]?.[2] as (
      request: unknown,
      token: unknown,
    ) => Promise<void>;
    const child = { id: `${uri}::missing`, label: 'missing', uri };
    const fileItem = {
      id: uri.toString(),
      label: path.basename(fixture),
      uri,
      children: {
        size: 1,
        forEach: (callback: (item: typeof child) => void) => callback(child),
      },
    };
    try {
      await profile(
        { include: [fileItem] },
        { isCancellationRequested: false, onCancellationRequested: () => ({ dispose: jest.fn() }) },
      );
      const run = controller.createTestRun.mock.results[0]?.value;
      expect(run.errored).toHaveBeenCalledTimes(2);
      expect(run.errored.mock.calls.map((call: unknown[]) => call[0])).toEqual([fileItem, child]);
      expect(run.passed).not.toHaveBeenCalled();
      expect(run.failed).not.toHaveBeenCalled();
      expect(run.errored.mock.calls[0][1].message).toContain('matching Perl/prove installation');
    } finally {
      childProcess.execFileSync = original;
      adapter.dispose();
    }
  });

  test('runs a selected test through the registered resolver when its path contains spaces', async () => {
    if (process.platform !== 'win32') {
      return;
    }

    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-prove-'));
    const fixtureDirectory = path.join(root, "space & % ! ^ ( ) ' [1] {a,b}");
    const fixture = path.join(fixtureDirectory, 'selected.t');
    const conflictingPathDirectory = path.join(root, 'conflicting-path');
    const conflictingPathMarker = path.join(root, 'path-prove-was-run.txt');
    const conflictingPathProve = path.join(conflictingPathDirectory, 'prove.bat');
    fs.mkdirSync(fixtureDirectory, { recursive: true });
    fs.mkdirSync(conflictingPathDirectory, { recursive: true });
    fs.writeFileSync(
      fixture,
      'use strict;\nprint "1..1\\n";\nprint "ok 1 - selected resolver path\\n";\n',
      'utf8',
    );
    fs.writeFileSync(
      conflictingPathProve,
      `@echo off\r\necho path prove was selected > "${conflictingPathMarker}"\r\nexit /b 99\r\n`,
      'utf8',
    );

    try {
      const resolved = resolveProveCommand(['-v', '--nocolor', '-']);
      if (resolved.error !== undefined) {
        // No matching Windows Perl/prove installation on this machine's PATH.
        // The resolver's selection contract is pinned platform-independently by
        // the sandboxed walk tests; this test additionally runs real `prove`,
        // which requires an actual installation.
        return;
      }
      expect(resolved.command.toLowerCase()).not.toMatch(/prove\.bat$/);
      expect(resolved.args[0]).toBe('-x');
      expect(resolved.args[1]?.toLowerCase()).toMatch(/prove\.bat$/);
      expect(resolved.args).toContain('-');
      const result = await runBoundedProcess(resolved.command, resolved.args, {
        cwd: root,
        shell: resolved.shell,
        timeoutMs: 5_000,
        maxOutputBytes: 32_768,
        terminationGraceMs: 100,
        stdin: `${fixture}\n`,
        env: {
          ...process.env,
          PATH: `${conflictingPathDirectory};${process.env.PATH ?? ''}`,
        },
      });

      expect(result).toMatchObject({ outcome: 'completed', exitCode: 0 });
      expect(result.stdout).toContain('selected resolver path');
      expect(fs.existsSync(conflictingPathMarker)).toBe(false);
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  }, 30_000);

  test('fails closed with an actionable error when Windows Perl resolution fails', () => {
    if (process.platform !== 'win32') {
      return;
    }

    const childProcess = require('child_process') as {
      execFileSync: (...args: unknown[]) => Buffer | string;
    };
    const original = childProcess.execFileSync;
    childProcess.execFileSync = () => {
      throw new Error('Perl unavailable for test');
    };
    try {
      const resolved = resolveProveCommand(['-v', '--nocolor', '-']);
      expect(resolved).toMatchObject({ command: '', args: [], shell: false });
      expect(resolved.error).toContain('matching Perl/prove installation');
    } finally {
      childProcess.execFileSync = original;
    }
  });

  test('fails closed when Perl resolves but its adjacent prove shim is missing', () => {
    if (process.platform !== 'win32') {
      return;
    }

    const childProcess = require('child_process') as {
      execFileSync: (...args: unknown[]) => Buffer | string;
    };
    const original = childProcess.execFileSync;
    childProcess.execFileSync = () => process.execPath;
    try {
      const resolved = resolveProveCommand(['-v', '--nocolor', '-']);
      expect(resolved.command).toBe('');
      expect(resolved.args).toEqual([]);
      expect(resolved.error).toContain('matching Perl/prove installation');
    } finally {
      childProcess.execFileSync = original;
    }
  });

  test('returns normal output without truncation', async () => {
    const result = await runBoundedProcess(process.execPath, ['-e', 'process.stdout.write("ok")'], {
      shell: false,
      timeoutMs: 5_000,
      maxOutputBytes: 32,
      terminationGraceMs: 25,
    });

    expect(result).toMatchObject({
      outcome: 'completed',
      stdout: 'ok',
      stderr: '',
      exitCode: 0,
    });
  }, 30_000);

  test('spawns metacharacter test paths as literal argv without a command interpreter (#7418)', async () => {
    const literalPath = 'C:\\repo\\t\\literal&second-command %PATH% !x! ^ (a) [1] {a,b}.t';
    const child = fakeChildProcess();
    const spawnProcess = jest.fn(() => child);
    // A caller that bypasses the `shell?: false` type must still not reach a shell.
    const smuggled = { shell: true } as unknown as { shell?: false };
    const pending = runBoundedProcess('perl.exe', ['-x', 'prove.bat', '-v', literalPath], {
      ...smuggled,
      timeoutMs: 5_000,
      maxOutputBytes: 32,
      terminationGraceMs: 25,
      spawnProcess: spawnProcess as unknown as typeof spawn,
    });
    child.emit('exit', 0, null);
    child.emit('close', 0, null);
    await expect(pending).resolves.toMatchObject({ outcome: 'completed' });

    expect(spawnProcess).toHaveBeenCalledTimes(1);
    const [command, args, options] = spawnProcess.mock.calls[0] as unknown as [
      string,
      string[],
      { shell?: unknown },
    ];
    expect(command).toBe('perl.exe');
    expect(args).toEqual(['-x', 'prove.bat', '-v', literalPath]);
    expect(options.shell).toBe(false);
  });

  test('reports a closed stdin stream separately from caller cancellation', async () => {
    const result = await runBoundedProcess(
      process.execPath,
      ['-e', 'process.stdin.on("data", () => process.exit(0))'],
      {
        shell: false,
        stdin: 'x'.repeat(16 * 1024 * 1024),
        timeoutMs: 5_000,
        maxOutputBytes: 32,
        terminationGraceMs: 25,
        ...(process.platform === 'win32'
          ? {
              killProcessTree: async (pid: number | undefined) => {
                if (pid !== undefined) {
                  try {
                    process.kill(pid);
                  } catch {
                    // The child may have exited before the injected cleanup ran.
                  }
                }
                return { ok: true as const };
              },
            }
          : {}),
      },
    );

    expect(result.outcome).toBe('input_error');
    expect(result.diagnostic).toContain('process input');
  }, 30_000);

  test('keeps caller cancellation when stdin closes during termination', async () => {
    const controller = new AbortController();
    controller.abort();
    const result = await runBoundedProcess(process.execPath, ['-e', 'setTimeout(() => {}, 5000)'], {
      shell: false,
      signal: controller.signal,
      stdin: 'x'.repeat(16 * 1024 * 1024),
      timeoutMs: 5_000,
      maxOutputBytes: 32,
      terminationGraceMs: 25,
    });

    expect(result.outcome).toBe('cancelled');
    expect(result.diagnostic).toContain('cancelled');
  }, 30_000);

  test('terminates a process that exceeds the wall-clock deadline', async () => {
    const result = await runBoundedProcess(process.execPath, ['-e', 'setTimeout(() => {}, 5000)'], {
      shell: false,
      timeoutMs: 100,
      maxOutputBytes: 32,
      terminationGraceMs: 25,
    });

    expect(result.outcome).toBe('timed_out');
    expect(result.diagnostic).toContain('deadline');
  }, 30_000);

  test('terminates a process that exceeds the combined output ceiling', async () => {
    const result = await runBoundedProcess(
      process.execPath,
      ['-e', 'process.stdout.write("x".repeat(4096)); setTimeout(() => {}, 5000)'],
      {
        shell: false,
        timeoutMs: 5_000,
        maxOutputBytes: 128,
        terminationGraceMs: 25,
      },
    );

    expect(result.outcome).toBe('output_limit');
    expect(result.capturedOutputBytes).toBe(128);
    expect(result.stdout.length).toBeLessThanOrEqual(128);
    expect(result.diagnostic).toContain('capture limit');
  }, 30_000);

  test('enforces the combined stdout/stderr byte ceiling across both streams', async () => {
    const result = await runBoundedProcess(
      process.execPath,
      [
        '-e',
        'setInterval(() => { process.stdout.write("a".repeat(80)); process.stderr.write("b".repeat(80)); }, 1)',
      ],
      {
        shell: false,
        timeoutMs: 5_000,
        maxOutputBytes: 100,
        terminationGraceMs: 25,
        terminationWatchdogMs: 1_000,
        ...(process.platform === 'win32'
          ? {
              killProcessTree: async (pid: number | undefined) => {
                if (pid !== undefined) {
                  try {
                    process.kill(pid);
                  } catch {
                    // The child may have exited before the injected cleanup ran.
                  }
                }
                return { ok: true as const };
              },
            }
          : {}),
      },
    );

    expect(result.outcome).toBe('output_limit');
    expect(result.capturedOutputBytes).toBe(100);
    expect(result.stdout.length + result.stderr.length).toBeLessThanOrEqual(100);
    expect(result.stdout.includes('b')).toBe(false);
    expect(result.stderr.includes('a')).toBe(false);
  }, 30_000);

  test('keeps stdout and stderr separate while streaming', async () => {
    const result = await runBoundedProcess(
      process.execPath,
      ['-e', 'process.stdout.write("out"); process.stderr.write("err");'],
      {
        shell: false,
        timeoutMs: 5_000,
        maxOutputBytes: 64,
        terminationGraceMs: 25,
      },
    );

    expect(result).toMatchObject({
      outcome: 'completed',
      stdout: 'out',
      stderr: 'err',
    });
  }, 30_000);

  test('preserves UTF-8 characters split across stdout and stderr chunks', async () => {
    const result = await runBoundedProcess(
      process.execPath,
      [
        '-e',
        [
          'process.stdout.write(Buffer.from([0xc3]))',
          'process.stderr.write(Buffer.from([0xf0, 0x9f]))',
          'setTimeout(() => {',
          'process.stdout.write(Buffer.from([0xa9]))',
          'process.stderr.write(Buffer.from([0x98, 0x80]))',
          '}, 10)',
        ].join(';'),
      ],
      {
        shell: false,
        timeoutMs: 5_000,
        maxOutputBytes: 64,
        terminationGraceMs: 25,
      },
    );

    expect(result).toMatchObject({
      outcome: 'completed',
      stdout: 'é',
      stderr: '😀',
      capturedOutputBytes: 6,
    });
  }, 30_000);

  test('does not emit a replacement character when the byte ceiling cuts UTF-8', async () => {
    const result = await runBoundedProcess(
      process.execPath,
      ['-e', 'process.stdout.write(Buffer.from([0xc3, 0xa9])); setTimeout(() => {}, 5000)'],
      {
        shell: false,
        timeoutMs: 5_000,
        maxOutputBytes: 1,
        terminationGraceMs: 25,
      },
    );

    expect(result).toMatchObject({
      outcome: 'output_limit',
      stdout: '',
      capturedOutputBytes: 1,
    });
    expect(result.stdout).not.toContain('\ufffd');
  }, 30_000);

  test('flushes the unaffected stream when the other stream hits the byte ceiling', async () => {
    const result = await runBoundedProcess(
      process.execPath,
      [
        '-e',
        [
          'process.stderr.write(Buffer.from([0xc3]))',
          'process.stdout.write("x")',
          'setTimeout(() => process.stderr.write(Buffer.from([0xa9])), 10)',
          'setTimeout(() => {}, 5000)',
        ].join(';'),
      ],
      {
        shell: false,
        timeoutMs: 5_000,
        maxOutputBytes: 1,
        terminationGraceMs: 25,
      },
    );

    expect(result.outcome).toBe('output_limit');
    expect(result.stderr).toBe('\ufffd');
    expect(result.capturedOutputBytes).toBe(1);
  }, 30_000);

  test('waits for close after escalating past an ignored SIGTERM', async () => {
    if (process.platform === 'win32') {
      return;
    }

    const started = Date.now();
    const result = await runBoundedProcess(
      process.execPath,
      ['-e', 'process.on("SIGTERM", () => {}); setTimeout(() => {}, 5000);'],
      {
        shell: false,
        timeoutMs: 100,
        maxOutputBytes: 32,
        terminationGraceMs: 50,
        terminationWatchdogMs: 2_000,
      },
    );

    expect(result.outcome).toBe('timed_out');
    expect(Date.now() - started).toBeGreaterThanOrEqual(140);
    expect(result.diagnostic).toContain('deadline');
  }, 30_000);

  test('surfaces termination_failed when forced kill never yields close', async () => {
    const child = fakeChildProcess();
    try {
      const result = await runBoundedProcess(process.execPath, [], {
        shell: false,
        timeoutMs: 50,
        maxOutputBytes: 32,
        terminationGraceMs: 25,
        terminationWatchdogMs: 150,
        spawnProcess: (() => child) as never,
        killProcess: () => false,
        ...(process.platform === 'win32'
          ? { killProcessTree: async () => ({ ok: true as const }) }
          : {}),
      });

      expect(result.outcome).toBe('termination_failed');
      expect(result.diagnostic).toContain('forced termination');
    } finally {
      child.removeAllListeners();
    }
  }, 30_000);

  test('resolves only after a delayed SIGKILL close is observed', async () => {
    if (process.platform === 'win32') {
      return;
    }

    let killCount = 0;
    const started = Date.now();
    const result = await runBoundedProcess(
      process.execPath,
      ['-e', 'process.on("SIGTERM", () => {}); setTimeout(() => {}, 5000);'],
      {
        shell: false,
        timeoutMs: 50,
        maxOutputBytes: 32,
        terminationGraceMs: 25,
        terminationWatchdogMs: 2_000,
        killProcess: (proc, signal) => {
          killCount += 1;
          if (signal === 'SIGKILL') {
            setTimeout(() => {
              try {
                proc.kill('SIGKILL');
              } catch {
                // Child may have exited while the delayed kill was queued.
              }
            }, 150);
            return true;
          }
          return false;
        },
      },
    );

    expect(result.outcome).toBe('timed_out');
    expect(killCount).toBeGreaterThanOrEqual(2);
    expect(Date.now() - started).toBeGreaterThanOrEqual(200);
  }, 30_000);

  test('terminates a process when the caller aborts', async () => {
    const controller = new AbortController();
    const resultPromise = runBoundedProcess(
      process.execPath,
      ['-e', 'setTimeout(() => {}, 5000)'],
      {
        shell: false,
        signal: controller.signal,
        timeoutMs: 5_000,
        maxOutputBytes: 32,
        terminationGraceMs: 25,
      },
    );
    controller.abort();

    const result = await resultPromise;
    expect(result.outcome).toBe('cancelled');
    expect(result.diagnostic).toContain('cancelled');
  }, 30_000);

  /** Whether `pid` still runs. A zombie has ended and only waits to be collected. */
  function isRunning(pid: number): boolean {
    try {
      process.kill(pid, 0);
    } catch {
      return false;
    }
    try {
      return !/^State:\s+Z/m.test(fs.readFileSync(`/proc/${pid}/status`, 'utf8'));
    } catch {
      return process.platform !== 'linux';
    }
  }

  // The parent stands in for prove. Its child holds none of our pipes, so `close` alone
  // cannot show that the child ended. An unrelated process must survive the cleanup.
  test.each([
    ['cancelled', 'ends on SIGTERM', ''],
    ['cancelled', 'ignores SIGTERM', 'process.on("SIGTERM", () => {});'],
    ['timed_out', 'ends on SIGTERM', ''],
  ])(
    '%s: ends a started child that %s (#19857)',
    async (outcome, _name, childSetup) => {
      if (process.platform === 'win32') {
        return;
      }

      const root = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-process-group-'));
      const pidFile = path.join(root, 'child.pid');
      const child = `${childSetup} const fs = require("fs"); fs.writeFileSync(${JSON.stringify(
        `${pidFile}.tmp`,
      )}, String(process.pid)); fs.renameSync(${JSON.stringify(`${pidFile}.tmp`)}, ${JSON.stringify(
        pidFile,
      )}); setTimeout(() => {}, 30000);`;
      const parent = `require("child_process").spawn(process.execPath, ["-e", ${JSON.stringify(
        child,
      )}], { stdio: "ignore" }); setTimeout(() => {}, 30000);`;
      const unrelated = childProcesses.spawn(
        process.execPath,
        ['-e', 'setTimeout(() => {}, 30000)'],
        {
          stdio: 'ignore',
        },
      );
      const controller = new AbortController();
      let childPid: number | undefined;
      try {
        const resultPromise = runBoundedProcess(process.execPath, ['-e', parent], {
          shell: false,
          signal: controller.signal,
          timeoutMs: outcome === 'timed_out' ? 3_000 : 20_000,
          maxOutputBytes: 1_024,
          terminationGraceMs: 300,
        });
        const deadline = Date.now() + 15_000;
        while (!fs.existsSync(pidFile) && Date.now() < deadline) {
          await new Promise((resolve) => setTimeout(resolve, 25));
        }
        childPid = Number(fs.readFileSync(pidFile, 'utf8'));
        expect(isRunning(childPid)).toBe(true);
        if (outcome === 'cancelled') {
          controller.abort();
        }

        expect((await resultPromise).outcome).toBe(outcome);
        const ended = Date.now() + 2_000;
        while (isRunning(childPid) && Date.now() < ended) {
          await new Promise((resolve) => setTimeout(resolve, 25));
        }
        expect(isRunning(childPid)).toBe(false);
        expect(isRunning(unrelated.pid!)).toBe(true);
      } finally {
        controller.abort();
        unrelated.kill('SIGKILL');
        if (childPid !== undefined && isRunning(childPid)) {
          process.kill(childPid, 'SIGKILL');
        }
        fs.rmSync(root, { recursive: true, force: true });
      }
    },
    30_000,
  );

  test('disposing the adapter ends the running test', async () => {
    if (process.platform === 'win32') {
      return;
    }

    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-dispose-'));
    const pidFile = path.join(root, 'test.pid');
    const fixture = path.join(root, 'slow.t');
    fs.writeFileSync(
      fixture,
      `open my $f, '>', '${pidFile}.tmp' or die $!; print {$f} $$; close $f or die $!;\n` +
        `rename '${pidFile}.tmp', '${pidFile}' or die $!; sleep 30;\n`,
      'utf8',
    );
    const uri = vscode.Uri.file(fixture);
    const adapter = new PerlTestAdapter();
    const controller = (vscode.tests.createTestController as jest.Mock).mock.results.at(-1)
      ?.value as { createRunProfile: jest.Mock };
    const profile = controller.createRunProfile.mock.calls[0]?.[2] as (
      request: unknown,
      token: unknown,
    ) => Promise<void>;
    const child = { id: `${uri}::slow`, label: 'slow', uri };
    const fileItem = {
      id: uri.toString(),
      label: 'slow.t',
      uri,
      children: { size: 1, forEach: (callback: (item: typeof child) => void) => callback(child) },
    };
    let testPid: number | undefined;
    try {
      const run = profile(
        { include: [fileItem] },
        { isCancellationRequested: false, onCancellationRequested: () => ({ dispose: jest.fn() }) },
      );
      const deadline = Date.now() + 15_000;
      while (!fs.existsSync(pidFile) && Date.now() < deadline) {
        await new Promise((resolve) => setTimeout(resolve, 25));
      }
      testPid = Number(fs.readFileSync(pidFile, 'utf8'));
      expect(isRunning(testPid)).toBe(true);

      adapter.dispose();
      await run;
      expect(isRunning(testPid)).toBe(false);
    } finally {
      if (testPid !== undefined && isRunning(testPid)) {
        process.kill(testPid, 'SIGKILL');
      }
      fs.rmSync(root, { recursive: true, force: true });
    }
  }, 30_000);

  test('never signals a process group it did not start', async () => {
    if (process.platform === 'win32') {
      return;
    }

    const child = fakeChildProcess();
    const controller = new AbortController();
    const kill = jest.spyOn(process, 'kill').mockReturnValue(true);
    try {
      const resultPromise = runBoundedProcess(process.execPath, [], {
        shell: false,
        signal: controller.signal,
        timeoutMs: 5_000,
        maxOutputBytes: 32,
        terminationGraceMs: 25,
        spawnProcess: (() => child) as never,
      });
      controller.abort();
      child.emit('close', null, 'SIGTERM');

      expect((await resultPromise).outcome).toBe('cancelled');
      expect(child.kill).toHaveBeenCalledWith('SIGTERM');
      expect(kill).not.toHaveBeenCalled();
    } finally {
      kill.mockRestore();
      child.removeAllListeners();
    }
  });

  test('reports Windows tree-cleanup failure and does not retry after close', async () => {
    if (process.platform !== 'win32') {
      return;
    }

    const controller = new AbortController();
    let cleanupCalls = 0;
    const resultPromise = runBoundedProcess(process.execPath, ['-e', 'setTimeout(() => {}, 50)'], {
      shell: false,
      signal: controller.signal,
      timeoutMs: 5_000,
      maxOutputBytes: 32,
      terminationGraceMs: 25,
      killProcessTree: async () => {
        cleanupCalls += 1;
        await new Promise((resolve) => setTimeout(resolve, 200));
        return { ok: false, diagnostic: 'injected tree cleanup failure' };
      },
    });
    controller.abort();

    const result = await resultPromise;
    expect(result.outcome).toBe('termination_failed');
    expect(result.diagnostic).toContain('injected tree cleanup failure');
    expect(cleanupCalls).toBe(1);
  }, 30_000);

  test('does not start tree cleanup after exit but before close', async () => {
    if (process.platform !== 'win32') {
      return;
    }

    const child = fakeChildProcess();
    let cleanupCalls = 0;
    const controller = new AbortController();
    try {
      const resultPromise = runBoundedProcess(process.execPath, [], {
        shell: false,
        signal: controller.signal,
        timeoutMs: 5_000,
        maxOutputBytes: 32,
        terminationGraceMs: 25,
        spawnProcess: (() => child) as never,
        killProcessTree: async () => {
          cleanupCalls += 1;
          return { ok: true as const };
        },
      });
      child.emit('exit', 0, null);
      controller.abort();
      expect(cleanupCalls).toBe(0);
      child.emit('close', 0, null);
      const result = await resultPromise;
      expect(result.outcome).toBe('termination_failed');
      expect(result.diagnostic).toContain('already exited');
    } finally {
      child.removeAllListeners();
    }
  });

  test('preserves cleanup failure when close precedes cleanup completion', async () => {
    if (process.platform !== 'win32') {
      return;
    }

    const child = fakeChildProcess();
    let resolveCleanup: ((result: { ok: false; diagnostic: string }) => void) | undefined;
    const controller = new AbortController();
    try {
      const resultPromise = runBoundedProcess(process.execPath, [], {
        shell: false,
        signal: controller.signal,
        timeoutMs: 5_000,
        maxOutputBytes: 32,
        terminationGraceMs: 25,
        spawnProcess: (() => child) as never,
        killProcessTree: async () =>
          new Promise((resolve) => {
            resolveCleanup = resolve;
          }),
      });
      controller.abort();
      child.emit('close', 0, null);
      resolveCleanup?.({ ok: false, diagnostic: 'injected cleanup failure after close' });
      const result = await resultPromise;
      expect(result.outcome).toBe('termination_failed');
      expect(result.diagnostic).toContain('after close');
    } finally {
      child.removeAllListeners();
    }
  });

  test('terminates a direct Windows parent and its started child', async () => {
    if (process.platform !== 'win32') {
      return;
    }

    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-process-tree-'));
    const parentMarker = path.join(root, 'parent-started.txt');
    const childMarker = path.join(root, 'child-state.txt');
    const script = path.join(root, 'parent.js');
    fs.writeFileSync(
      script,
      `require('fs').writeFileSync(${JSON.stringify(parentMarker)}, 'started');\n` +
        `require('child_process').spawn(process.execPath, ['-e', ${JSON.stringify(
          `require('fs').writeFileSync(${JSON.stringify(childMarker)}, 'started'); setTimeout(() => require('fs').writeFileSync(${JSON.stringify(childMarker)}, 'survived'), 3000); setTimeout(() => {}, 15000);`,
        )}], { detached: true, windowsHide: true, stdio: 'ignore' });\n` +
        'setTimeout(() => {}, 15000);\n',
      'utf8',
    );
    const controller = new AbortController();
    let resultPromise: Promise<Awaited<ReturnType<typeof runBoundedProcess>>> | undefined;
    try {
      resultPromise = runBoundedProcess(process.execPath, [script], {
        shell: false,
        signal: controller.signal,
        timeoutMs: 10_000,
        maxOutputBytes: 32,
        terminationGraceMs: 25,
      });

      const startupDeadline = Date.now() + 5_000;
      while (Date.now() < startupDeadline) {
        if (fs.existsSync(parentMarker) && fs.existsSync(childMarker)) {
          break;
        }
        await new Promise((resolve) => setTimeout(resolve, 25));
      }
      expect(fs.existsSync(parentMarker)).toBe(true);
      expect(fs.existsSync(childMarker)).toBe(true);
      controller.abort();
      const result = await resultPromise;
      expect(result.outcome).toBe('cancelled');
      expect(fs.readFileSync(parentMarker, 'utf8')).toBe('started');
      expect(fs.readFileSync(childMarker, 'utf8')).toBe('started');
      await new Promise((resolve) => setTimeout(resolve, 3_500));
      expect(fs.readFileSync(childMarker, 'utf8')).toBe('started');
    } finally {
      controller.abort();
      if (resultPromise !== undefined) {
        await resultPromise;
      }
      fs.rmSync(root, { recursive: true, force: true });
    }
  }, 30_000);
});

describe('prove command resolution walks PATH candidates (#17333)', () => {
  const EXTRA_ARGS = ['-v', '--nocolor', '-'];

  /** A temp directory standing in for one Perl installation. */
  function fakeInstallation(files: string[]): string {
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-install-'));
    for (const file of files) {
      fs.writeFileSync(path.join(directory, file), '', 'utf8');
    }
    return directory;
  }

  test('resolves a matching installation later on PATH after an unusable first Perl', () => {
    const cygwinDir = fakeInstallation(['perl.exe']);
    const strawberryDir = fakeInstallation(['perl.exe', 'prove.bat']);
    const strawberryPerl = path.join(strawberryDir, 'perl.exe');

    const resolved = resolveProveCommand(EXTRA_ARGS, {
      isWindows: true,
      perlCandidates: () => [path.join(cygwinDir, 'perl.exe'), strawberryPerl],
      // cygwin Perl prints the bare string `perl`; the matching install
      // reports its own absolute interpreter path.
      probePerlExecutablePath: (candidate) =>
        candidate === strawberryPerl ? strawberryPerl : 'perl',
      fileExists: (candidatePath) => fs.existsSync(candidatePath),
    });

    expect(resolved.error).toBeUndefined();
    expect(resolved.command).toBe(strawberryPerl);
    expect(resolved.args[0]).toBe('-x');
    expect(resolved.args[1]).toBe(path.join(strawberryDir, 'prove.bat'));
    expect(resolved.args.slice(2)).toEqual(EXTRA_ARGS);
    expect(resolved.shell).toBe(false);
    fs.rmSync(cygwinDir, { recursive: true, force: true });
    fs.rmSync(strawberryDir, { recursive: true, force: true });
  });

  test('default probe treats a non-absolute $^X as unusable instead of resolving prove against the cwd', () => {
    // Drives the DEFAULT probePerlExecutable (not an injected one) so the
    // non-absolute-$^X rejection itself is pinned: a cygwin/perl printing the
    // bare `perl` must never yield `.\prove.bat` as the resolved command.
    const cygwinDir = fakeInstallation(['perl.exe', 'prove.bat']);
    const childProcess = require('child_process') as {
      execFileSync: (...args: unknown[]) => Buffer | string;
    };
    const original = childProcess.execFileSync;
    childProcess.execFileSync = () => 'perl';
    try {
      const resolved = resolveProveCommand(EXTRA_ARGS, {
        isWindows: true,
        perlCandidates: () => [path.join(cygwinDir, 'perl.exe')],
        fileExists: () => true,
      });

      expect(resolved).toMatchObject({ command: '', args: [], shell: false });
      expect(resolved.error).toContain('matching Perl/prove installation');
      expect(JSON.stringify(resolved)).not.toContain('prove.bat');
    } finally {
      childProcess.execFileSync = original;
      fs.rmSync(cygwinDir, { recursive: true, force: true });
    }
  });

  test('fails closed when no candidate yields an adjacent prove shim', () => {
    const perlOnlyDir = fakeInstallation(['perl.exe']);

    const resolved = resolveProveCommand(EXTRA_ARGS, {
      isWindows: true,
      perlCandidates: () => [path.join(perlOnlyDir, 'perl.exe')],
      probePerlExecutablePath: (candidate) => candidate,
      fileExists: (candidatePath) => fs.existsSync(candidatePath),
    });

    expect(resolved.command).toBe('');
    expect(resolved.args).toEqual([]);
    expect(resolved.error).toContain('matching Perl/prove installation');
    fs.rmSync(perlOnlyDir, { recursive: true, force: true });
  });

  test('stops probing once a matching installation is found', () => {
    const goodDir = fakeInstallation(['perl.exe', 'prove.bat']);
    const laterDir = fakeInstallation(['perl.exe', 'prove.bat']);
    const probe = jest.fn((candidate: string) => candidate);

    const resolved = resolveProveCommand(EXTRA_ARGS, {
      isWindows: true,
      perlCandidates: () => [path.join(goodDir, 'perl.exe'), path.join(laterDir, 'perl.exe')],
      probePerlExecutablePath: probe,
      fileExists: (candidatePath) => fs.existsSync(candidatePath),
    });

    expect(resolved.command).toBe(path.join(goodDir, 'perl.exe'));
    expect(probe).toHaveBeenCalledTimes(1);
    fs.rmSync(goodDir, { recursive: true, force: true });
    fs.rmSync(laterDir, { recursive: true, force: true });
  });

  test('skips candidates that report no interpreter path and keeps walking', () => {
    const brokenDir = fakeInstallation(['perl.exe']);
    const goodDir = fakeInstallation(['perl.exe', 'prove.bat']);
    const goodPerl = path.join(goodDir, 'perl.exe');

    const resolved = resolveProveCommand(EXTRA_ARGS, {
      isWindows: true,
      perlCandidates: () => [path.join(brokenDir, 'perl.exe'), goodPerl],
      probePerlExecutablePath: (candidate) => (candidate === goodPerl ? goodPerl : null),
      fileExists: (candidatePath) => fs.existsSync(candidatePath),
    });

    expect(resolved.command).toBe(goodPerl);
    expect(resolved.args[0]).toBe('-x');
    fs.rmSync(brokenDir, { recursive: true, force: true });
    fs.rmSync(goodDir, { recursive: true, force: true });
  });

  test('default probe keeps walking after a candidate fails to execute', () => {
    const goodDir = fakeInstallation(['perl.exe', 'prove.bat']);
    const goodPerl = path.join(goodDir, 'perl.exe');
    const childProcess = require('child_process') as {
      execFileSync: (...args: unknown[]) => Buffer | string;
    };
    const original = childProcess.execFileSync;
    // The first probe fails like a missing/hung Perl would — the default probe
    // catches and reports null, and the walk must continue; the second probe
    // returns an absolute interpreter path whose temp directory carries
    // prove.bat.
    childProcess.execFileSync = (file: unknown) => {
      if (String(file).includes('broken')) {
        throw new Error('ENOENT');
      }
      return goodPerl;
    };
    try {
      const resolved = resolveProveCommand(EXTRA_ARGS, {
        isWindows: true,
        perlCandidates: () => ['broken-perl', goodPerl],
        fileExists: (candidatePath) => fs.existsSync(candidatePath),
      });

      expect(resolved.command).toBe(goodPerl);
      expect(resolved.args[0]).toBe('-x');
      expect(resolved.args[1]).toBe(path.join(goodDir, 'prove.bat'));
    } finally {
      childProcess.execFileSync = original;
      fs.rmSync(goodDir, { recursive: true, force: true });
    }
  });

  test('on POSIX resolves the adjacent prove shim without the -x stdin form', () => {
    const binDir = fakeInstallation(['perl', 'prove']);
    const perlPath = path.join(binDir, 'perl');

    const resolved = resolveProveCommand(EXTRA_ARGS, {
      isWindows: false,
      perlCandidates: () => [perlPath],
      probePerlExecutablePath: (candidate) => candidate,
      fileExists: (candidatePath) => fs.existsSync(candidatePath),
    });

    expect(resolved).toEqual({
      command: path.join(binDir, 'prove'),
      args: EXTRA_ARGS,
      shell: false,
    });
    fs.rmSync(binDir, { recursive: true, force: true });
  });

  test('on POSIX falls back to the PATH prove when no Perl reports an adjacent shim', () => {
    const binDir = fakeInstallation(['perl']);

    const resolved = resolveProveCommand(EXTRA_ARGS, {
      isWindows: false,
      perlCandidates: () => [path.join(binDir, 'perl')],
      probePerlExecutablePath: () => null,
      fileExists: (candidatePath) => fs.existsSync(candidatePath),
    });

    expect(resolved).toEqual({ command: 'prove', args: EXTRA_ARGS, shell: false });
    fs.rmSync(binDir, { recursive: true, force: true });
  });

  test('defaultPerlCandidates enumerates the bare perl first, then every PATH entry', () => {
    const first = path.resolve('path-one');
    const second = path.resolve('path-two');
    const previousPath = process.env.PATH;
    process.env.PATH = [first, '', second].join(path.delimiter);
    try {
      expect(defaultPerlCandidates(process.platform === 'win32')).toEqual([
        'perl',
        path.join(first, process.platform === 'win32' ? 'perl.exe' : 'perl'),
        path.join(second, process.platform === 'win32' ? 'perl.exe' : 'perl'),
      ]);
    } finally {
      process.env.PATH = previousPath;
    }
  });
});

describe('file-level failure explanation', () => {
  test('uses the singular noun for a single-test file', () => {
    expect(describeFileFailure(1, { total: 1, failed: 1, bailOut: null })).toBe(
      '1 of 1 test failed',
    );
  });

  test('uses the plural noun for a multi-test file', () => {
    expect(describeFileFailure(1, { total: 4, failed: 2, bailOut: null })).toBe(
      '2 of 4 tests failed',
    );
  });

  test('names the bail out alongside the failing assertions', () => {
    expect(describeFileFailure(1, { total: 3, failed: 1, bailOut: 'db offline' })).toBe(
      '1 of 3 tests failed (Bail out! db offline)',
    );
  });

  test('reports a bail out that failed no assertion as a bail out', () => {
    // "0 of 2 tests failed" contradicts the failed run the user is looking at.
    expect(describeFileFailure(1, { total: 2, failed: 0, bailOut: 'db offline' })).toBe(
      'Test run bailed out: db offline',
    );
  });

  test('reports a bare bail out as a bail out', () => {
    // parseTapOutput yields bailOut: '' for `Bail out!` with no reason; a
    // truthiness test would misreport that as an unexplained process failure.
    expect(describeFileFailure(1, { total: 0, failed: 0, bailOut: '' })).toBe(
      'Test run bailed out',
    );
  });

  test('reports a non-zero exit with no failing assertion as a process failure', () => {
    expect(describeFileFailure(9, { total: 3, failed: 0, bailOut: null })).toBe(
      'No assertion failed, but the test process exited with 9.',
    );
  });

  test('reports a run that produced no TAP results at all', () => {
    expect(describeFileFailure(2, { total: 0, failed: 0, bailOut: null })).toBe(
      'No test results were reported; the test process exited with 2.',
    );
  });

  test('names a signal termination instead of a missing exit code', () => {
    expect(describeFileFailure(null, { total: 0, failed: 0, bailOut: null })).toBe(
      'No test results were reported; the test process was terminated by a signal.',
    );
  });
});
