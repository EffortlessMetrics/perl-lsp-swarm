import * as assert from 'assert';
import { createHash } from 'crypto';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import {
  buildPackagedDapFixture,
  debuggeeCreationTimeFromProbe,
  observePublishedDebuggee,
  requirePackagedBreakpointStop,
} from './published/journeySupport';
import type { BoundedProcessResult } from '../testAdapter';

const success: BoundedProcessResult = {
  outcome: 'completed',
  stdout: '133700000000000000\r\n',
  stderr: '',
  exitCode: 0,
  signal: null,
  capturedOutputBytes: 20,
};

describe('installed debuggee probe interpretation', () => {
  it('preserves the exact creation identity without numeric rounding', () => {
    assert.equal(debuggeeCreationTimeFromProbe(4242, success), '133700000000000000');
  });

  it('recognizes absence only after a successful empty probe', () => {
    assert.equal(debuggeeCreationTimeFromProbe(4242, { ...success, stdout: '' }), null);
    for (const outcome of ['timed_out', 'termination_failed', 'spawn_error'] as const) {
      assert.throws(() => debuggeeCreationTimeFromProbe(4242, { ...success, outcome, stdout: '' }));
    }
    assert.throws(() =>
      debuggeeCreationTimeFromProbe(4242, { ...success, exitCode: 1, stdout: '' }),
    );
  });

  it('retains the PID and full bounded failure evidence', () => {
    const failure: BoundedProcessResult = {
      outcome: 'termination_failed',
      stdout: 'partial identity',
      stderr: 'probe stderr marker',
      exitCode: null,
      signal: 'SIGKILL',
      capturedOutputBytes: 37,
      diagnostic: 'tree cleanup exceeded its bound',
    };
    assert.throws(
      () => debuggeeCreationTimeFromProbe(4242, failure),
      (error: unknown) => {
        assert.ok(error instanceof Error);
        const prefix = 'owned debuggee scan failed: ';
        assert.ok(error.message.startsWith(prefix));
        assert.deepEqual(JSON.parse(error.message.slice(prefix.length)), { pid: 4242, ...failure });
        return true;
      },
    );
  });

  it('rejects malformed identity output and invalid PIDs', () => {
    assert.throws(() =>
      debuggeeCreationTimeFromProbe(4242, { ...success, stdout: 'not a timestamp' }),
    );
    assert.throws(() => debuggeeCreationTimeFromProbe(-1, success));
  });
});

it('targets the serialized deadline after both marker writes', () => {
  const { bytes, breakpointLine } = buildPackagedDapFixture();
  // run-local-vsix-smoke.js pins these same values when it validates the receipt.
  const parent = fs.readFileSync(
    path.join(process.cwd(), 'scripts', 'run-local-vsix-smoke.js'),
    'utf8',
  );
  const digest = createHash('sha256').update(bytes).digest('hex');
  assert.ok(parent.includes(`hit.fixture_sha256 !== '${digest}'`));
  assert.ok(parent.includes(`hit.line !== ${breakpointLine} `));
  const lines = bytes.toString('utf8').split('\n');
  assert.equal(lines[breakpointLine - 1], 'my $deadline = time + 120;');
  const beforeStop = lines.slice(0, breakpointLine - 1);
  assert.ok(
    beforeStop.includes(
      String.raw`print {$environment} "PERL_RL=$ENV{PERL_RL}\nPERLDB_OPTS=$ENV{PERLDB_OPTS}\n"; close $environment or die "environment close: $!";`,
    ),
  );
  assert.ok(beforeStop.includes('print {$pid} $$; close $pid or die "pid close: $!";'));
});

describe('installed editor breakpoint trace', () => {
  const program = path.resolve('fixture', 'program.pl');
  const line = 8;
  const set = {
    type: 'request',
    command: 'setBreakpoints',
    seq: 10,
    arguments: { source: { path: program }, breakpoints: [{ line }] },
  };
  const pending = {
    type: 'response',
    command: 'setBreakpoints',
    request_seq: 10,
    success: true,
    body: { breakpoints: [{ id: 7, verified: false }] },
  };
  const verified = {
    type: 'event',
    event: 'breakpoint',
    body: { reason: 'changed', breakpoint: { id: 7, verified: true } },
  };
  const stop = {
    type: 'event',
    event: 'stopped',
    body: { reason: 'breakpoint', threadId: 1, hitBreakpointIds: [7] },
  };
  const incoming = (message: object) => ({ direction: 'in', message });
  const outgoing = (message: object) => ({ direction: 'out', message });
  const trace = [incoming(set), outgoing(pending), outgoing(verified), outgoing(stop)];

  it('joins a pending editor request, verification and the first hit', () => {
    assert.deepEqual(requirePackagedBreakpointStop(trace, program, line), {
      breakpoint_id: 7,
      thread_id: 1,
    });
    const installed = { ...pending, body: { breakpoints: [{ id: 7, verified: true }] } };
    assert.deepEqual(
      requirePackagedBreakpointStop(
        [incoming(set), outgoing(installed), outgoing(stop)],
        program,
        line,
      ),
      { breakpoint_id: 7, thread_id: 1 },
    );
  });

  it('captures the creation identity of a debuggee that wrote its marker before a wrong stop', async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-dap-stop-'));
    try {
      const marker = path.join(root, 'debuggee.pid');
      const observations: number[] = [];
      const observe = async (pid: number) => {
        observations.push(pid);
        return { pid, creationIdentity: 'boot-id:42' };
      };
      assert.equal(await observePublishedDebuggee(marker, observe), undefined);
      fs.writeFileSync(marker, 'completed-without-stop');
      assert.equal(await observePublishedDebuggee(marker, observe), undefined);
      assert.deepEqual(observations, []);
      fs.writeFileSync(marker, '237');
      const identity = await observePublishedDebuggee(marker, observe);
      const entryStop = outgoing({ ...stop, body: { ...stop.body, reason: 'entry' } });
      assert.throws(
        () => requirePackagedBreakpointStop([entryStop, ...trace], program, line),
        /first DAP stop/,
      );
      assert.deepEqual(identity, { pid: 237, creationIdentity: 'boot-id:42' });
      assert.deepEqual(observations, [237]);
      assert.equal(await observePublishedDebuggee(marker, async () => null), undefined);
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });

  it('invalidates a removed fixture ID until a fresh request binds it again', () => {
    const beforeStop = trace.slice(0, -1);
    const removed = (id: number) =>
      outgoing({
        type: 'event',
        event: 'breakpoint',
        body: { reason: 'removed', breakpoint: { id } },
      });
    const stale = [...beforeStop, removed(7), outgoing(verified), outgoing(stop)];
    assert.throws(() => requirePackagedBreakpointStop(stale, program, line), /not verified/);
    assert.deepEqual(
      requirePackagedBreakpointStop([...beforeStop, removed(42), outgoing(stop)], program, line),
      { breakpoint_id: 7, thread_id: 1 },
    );
    assert.deepEqual(
      requirePackagedBreakpointStop([...beforeStop, removed(7), ...trace], program, line),
      { breakpoint_id: 7, thread_id: 1 },
    );
  });

  it('takes verification from the fresh correlated response before applying later changes', () => {
    const removed = outgoing({
      type: 'event',
      event: 'breakpoint',
      body: { reason: 'removed', breakpoint: { id: 7 } },
    });
    const prefix = [
      ...trace.slice(0, -1),
      removed,
      incoming({ ...set, seq: 11 }),
      outgoing(verified),
    ];
    const response = { ...pending, request_seq: 11 };
    const run = (...messages: object[]) =>
      requirePackagedBreakpointStop(
        [...prefix, ...messages.map(outgoing), outgoing(stop)],
        program,
        line,
      );
    assert.throws(() => run(response), /not verified/);
    assert.throws(() => run(pending), /not verified/);
    assert.throws(() => run({ ...response, body: { breakpoints: [{ id: 7 }] } }), /not verified/);
    const expected = { breakpoint_id: 7, thread_id: 1 };
    assert.deepEqual(run(response, verified), expected);
    assert.deepEqual(
      run({ ...response, body: { breakpoints: [{ id: 7, verified: true }] } }),
      expected,
    );
  });

  it('rejects an entry stop even when the correct breakpoint stop follows', () => {
    const entryStop = outgoing({ ...stop, body: { ...stop.body, reason: 'entry' } });
    assert.throws(
      () => requirePackagedBreakpointStop([entryStop, ...trace], program, line),
      /first DAP stop/,
    );
  });

  it('rejects a missing stop, unverified breakpoint, or a stop attributed to another ID', () => {
    assert.throws(
      () => requirePackagedBreakpointStop(trace.slice(0, -1), program, line),
      /no stopped event/,
    );
    assert.throws(
      () =>
        requirePackagedBreakpointStop(
          [incoming(set), outgoing(pending), outgoing(stop)],
          program,
          line,
        ),
      /not verified/,
    );
    const lost = outgoing({
      ...verified,
      body: { reason: 'changed', breakpoint: { id: 7, verified: false } },
    });
    assert.throws(
      () =>
        requirePackagedBreakpointStop([...trace.slice(0, -1), lost, outgoing(stop)], program, line),
      /not verified/,
    );
    const wrongHit = outgoing({ ...stop, body: { ...stop.body, hitBreakpointIds: [42] } });
    assert.throws(
      () => requirePackagedBreakpointStop([...trace.slice(0, -1), wrongHit], program, line),
      /wrong breakpoint hit identity/,
    );
  });

  it('rejects the wrong source, line, request sequence, and a superseding remove', () => {
    const otherSource = path.resolve('other', path.basename(program));
    assert.throws(() => requirePackagedBreakpointStop(trace, otherSource, line), /not verified/);
    assert.throws(() => requirePackagedBreakpointStop(trace, program, line + 1), /not verified/);
    const wrongResponse = outgoing({ ...pending, request_seq: 11 });
    assert.throws(
      () =>
        requirePackagedBreakpointStop(
          [incoming(set), wrongResponse, ...trace.slice(2)],
          program,
          line,
        ),
      /not verified/,
    );
    const remove = incoming({ ...set, seq: 11, arguments: { ...set.arguments, breakpoints: [] } });
    assert.throws(
      () =>
        requirePackagedBreakpointStop(
          [...trace.slice(0, -1), remove, outgoing(stop)],
          program,
          line,
        ),
      /not verified/,
    );
  });
});
