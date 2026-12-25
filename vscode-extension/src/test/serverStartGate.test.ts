import type * as vscode from 'vscode';
import type { LifecycleState } from '../languageClientLifecycle';
import { ServerStartGate } from '../serverStartGate';

describe('ServerStartGate (#19883)', () => {
  let current: { state: LifecycleState; generation: number };
  let gate: ServerStartGate;

  function move(state: LifecycleState, generation = current.generation): void {
    current = { state, generation };
    gate.onStateChange();
  }

  function token(): { value: vscode.CancellationToken; cancel(): void } {
    const listeners = new Set<() => void>();
    const value = {
      isCancellationRequested: false,
      onCancellationRequested: (listener: () => void) => {
        listeners.add(listener);
        return { dispose: () => listeners.delete(listener) };
      },
    };
    return {
      value: value as unknown as vscode.CancellationToken,
      cancel: () => {
        value.isCancellationRequested = true;
        listeners.forEach((listener) => listener());
      },
    };
  }

  /** What a request has been told so far; undefined while it still waits. */
  async function answerSoFar(request: Promise<boolean>): Promise<boolean | undefined> {
    return Promise.race([
      request,
      new Promise<undefined>((resolve) => setTimeout(() => resolve(undefined), 0)),
    ]);
  }

  beforeEach(() => {
    current = { state: 'resolving', generation: 2 };
    gate = new ServerStartGate(() => current);
  });

  test('waits through every starting step, then answers once running', async () => {
    const request = gate.ready(token().value);
    expect(await answerSoFar(request)).toBeUndefined();
    move('starting');
    expect(await answerSoFar(request)).toBeUndefined();
    move('running');
    expect(await request).toBe(true);
  });

  test.each([
    ['running', true],
    ['stopped', false],
    ['stopping', false],
    ['failed', false],
  ] as const)('a %s server answers at once', async (state, expected) => {
    move(state);
    expect(await answerSoFar(gate.ready(token().value))).toBe(expected);
  });

  test('a start that fails releases the request', async () => {
    const request = gate.ready(token().value);
    move('failed');
    expect(await request).toBe(false);
  });

  test('a replaced server does not answer for the one that was asked', async () => {
    const request = gate.ready(token().value);
    move('starting', 3);
    expect(await answerSoFar(request)).toBe(false);
    move('running', 3);
    expect(await request).toBe(false);
  });

  test('a cancelled request stops waiting', async () => {
    const cancelled = token();
    const request = gate.ready(cancelled.value);
    cancelled.cancel();
    expect(await answerSoFar(request)).toBe(false);
  });

  test('a start that never settles releases the request after a minute', async () => {
    jest.useFakeTimers();
    try {
      const answered = jest.fn();
      const request = gate.ready(token().value).then(answered);
      await jest.advanceTimersByTimeAsync(59_000);
      expect(answered).not.toHaveBeenCalled();
      await jest.advanceTimersByTimeAsync(1_000);
      await request;
      expect(answered).toHaveBeenCalledWith(false);
    } finally {
      jest.useRealTimers();
    }
  });
});
