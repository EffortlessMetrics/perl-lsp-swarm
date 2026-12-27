import type * as vscode from 'vscode';

export type CursorTestCommand = {
  command: string;
  arguments?: unknown[];
};

type PositionLike = {
  line: number;
  character: number;
};

type RangeLike = {
  start: PositionLike;
  end: PositionLike;
};

type CodeLensLike = {
  range?: RangeLike;
  command?: CursorTestCommand;
};

const RUN_TEST_COMMANDS = new Set(['perl.runTest', 'perl.runSubtest', 'perl.runTestFile']);

function positionBeforeOrEqual(left: PositionLike, right: PositionLike): boolean {
  return left.line < right.line || (left.line === right.line && left.character <= right.character);
}

function positionAfterOrEqual(left: PositionLike, right: PositionLike): boolean {
  return left.line > right.line || (left.line === right.line && left.character >= right.character);
}

function rangeContains(range: RangeLike, position: PositionLike): boolean {
  return positionBeforeOrEqual(range.start, position) && positionAfterOrEqual(range.end, position);
}

function rangeSpan(range: RangeLike): number {
  const lineSpan = Math.max(0, range.end.line - range.start.line);
  const charSpan = Math.max(0, range.end.character - range.start.character);
  return lineSpan * 10_000 + charSpan;
}

/**
 * Pick the best test-related code lens that contains the cursor position.
 */
export function selectTestCommandAtPosition(
  lenses: CodeLensLike[],
  position: vscode.Position,
): CursorTestCommand | undefined {
  const cursor = { line: position.line, character: position.character };
  const matches = lenses
    .filter((lens): lens is CodeLensLike & { command: CursorTestCommand } => {
      return (
        !!lens.command &&
        !!lens.range &&
        RUN_TEST_COMMANDS.has(lens.command.command) &&
        rangeContains(lens.range, cursor)
      );
    })
    .sort((left, right) => {
      const leftPriority =
        left.command!.command === 'perl.runTest'
          ? 0
          : left.command!.command === 'perl.runSubtest'
            ? 1
            : 2;
      const rightPriority =
        right.command!.command === 'perl.runTest'
          ? 0
          : right.command!.command === 'perl.runSubtest'
            ? 1
            : 2;
      if (leftPriority !== rightPriority) {
        return leftPriority - rightPriority;
      }

      return rangeSpan(left.range!) - rangeSpan(right.range!);
    });

  return matches[0]?.command;
}

export type TestCommandSummary = { ok: boolean; message: string };

function record(value: unknown): Record<string, unknown> {
  return typeof value === 'object' && value !== null ? (value as Record<string, unknown>) : {};
}

function firstLine(value: unknown): string {
  return typeof value === 'string' ? (value.trim().split(/\r?\n/u)[0] ?? '') : '';
}

/**
 * Say what a server test command did, or that it could not run (#19856).
 *
 * `perl.runSubtest` reports `success`, `tap` and `subtestFocus` for the whole file.
 * `perl.runTest` and `perl.runTestFile` report a `status` and a list of `results`.
 * Any other reply gives `undefined`, because its meaning is not known here.
 */
export function describeTestCommandResult(result: unknown): TestCommandSummary | undefined {
  const reply = record(result);

  if (typeof reply.success === 'boolean') {
    const tap = record(reply.tap);
    const total = typeof tap.total === 'number' ? tap.total : 0;
    const reason = firstLine(reply.error);
    const detail = reason === '' ? '' : `: ${reason}`;
    if (!reply.success && total === 0) {
      return { ok: false, message: `The Perl test did not complete${detail}` };
    }

    if (reply.success && typeof tap.skipAll === 'string') {
      const why = firstLine(tap.skipAll);
      return {
        ok: true,
        message: `The Perl test file was skipped${why === '' ? '.' : `: ${why}`}`,
      };
    }

    if (reply.success && total === 0) {
      return { ok: true, message: 'The Perl test file ran no tests.' };
    }

    const focus = record(reply.subtestFocus);
    if (focus.found === true && typeof reply.requestedSubtest === 'string') {
      const name = `Subtest "${reply.requestedSubtest}"`;
      if (focus.passed !== true) {
        return { ok: false, message: `${name} failed.` };
      }
      return reply.success
        ? { ok: true, message: `${name} passed.` }
        : { ok: false, message: `${name} passed, but its test file failed${detail}` };
    }
    if (reply.success) {
      return { ok: true, message: 'The Perl test file passed.' };
    }
    // No counts: prove's own `ok` lines are part of the TAP totals.
    const failure = Array.isArray(reply.failures)
      ? firstLine(record(reply.failures[0]).description)
      : '';
    return {
      ok: false,
      message: `The Perl test file failed${failure === '' ? detail : `: ${failure}`}`,
    };
  }

  if (reply.status === 'error') {
    const reason = firstLine(reply.message);
    return {
      ok: false,
      message: `The Perl test did not complete${reason === '' ? '' : `: ${reason}`}`,
    };
  }
  if (reply.status === 'success' && Array.isArray(reply.results)) {
    const results = reply.results.map(record);
    const bad = results.filter(({ status }) => status === 'failed' || status === 'errored');
    if (results.length === 0) {
      return { ok: false, message: 'The Perl test reported no results.' };
    }
    if (bad.length === 0) {
      // Not "passed": a file that ran no assertions gives the same reply.
      return { ok: true, message: 'The Perl test file finished without failures.' };
    }
    const reason = firstLine(bad[0]?.message);
    return {
      ok: false,
      message: `The Perl test file failed${reason === '' ? '' : `: ${reason}`}`,
    };
  }
  return undefined;
}
