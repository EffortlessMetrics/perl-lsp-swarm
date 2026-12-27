import type * as vscode from 'vscode';
import { describeTestCommandResult, selectTestCommandAtPosition } from '../runTestAtCursor';

describe('selectTestCommandAtPosition', () => {
  test('prefers runTest lenses over broader matching lenses', () => {
    const command = selectTestCommandAtPosition(
      [
        {
          range: {
            start: { line: 0, character: 0 },
            end: { line: 30, character: 0 },
          },
          command: {
            command: 'perl.runTestFile',
            arguments: ['/tmp/example.t'],
          },
        },
        {
          range: {
            start: { line: 8, character: 0 },
            end: { line: 12, character: 0 },
          },
          command: {
            command: 'perl.runTest',
            arguments: ['file:///tmp/example.t::test_addition'],
          },
        },
      ],
      { line: 10, character: 2 } as vscode.Position,
    );

    expect(command?.command).toBe('perl.runTest');
    expect(command?.arguments).toEqual(['file:///tmp/example.t::test_addition']);
  });

  test('returns a subtest command when that is the only matching runnable lens', () => {
    const command = selectTestCommandAtPosition(
      [
        {
          range: {
            start: { line: 3, character: 0 },
            end: { line: 18, character: 0 },
          },
          command: {
            command: 'perl.runSubtest',
            arguments: ['basic math'],
          },
        },
      ],
      { line: 5, character: 8 } as vscode.Position,
    );

    expect(command?.command).toBe('perl.runSubtest');
    expect(command?.arguments).toEqual(['basic math']);
  });

  test('falls back to a runTestFile lens when no narrower test lens exists', () => {
    const command = selectTestCommandAtPosition(
      [
        {
          range: {
            start: { line: 0, character: 0 },
            end: { line: 50, character: 0 },
          },
          command: {
            command: 'perl.runTestFile',
            arguments: ['/tmp/example.t'],
          },
        },
        {
          range: {
            start: { line: 1, character: 0 },
            end: { line: 3, character: 0 },
          },
          command: {
            command: 'perl.debugTest',
            arguments: ['file:///tmp/example.t::test_addition'],
          },
        },
      ],
      { line: 25, character: 0 } as vscode.Position,
    );

    expect(command?.command).toBe('perl.runTestFile');
  });

  test('returns undefined when no runnable lens contains the cursor', () => {
    const command = selectTestCommandAtPosition(
      [
        {
          range: {
            start: { line: 0, character: 0 },
            end: { line: 5, character: 0 },
          },
          command: {
            command: 'perl.debugTest',
            arguments: ['file:///tmp/example.t::test_addition'],
          },
        },
      ],
      { line: 9, character: 0 } as vscode.Position,
    );

    expect(command).toBeUndefined();
  });
});

describe('describeTestCommandResult', () => {
  const whole = { success: true, error: null, tap: { total: 2, failed: 0 } };
  const focused = (passed: boolean) => ({
    ...whole,
    requestedSubtest: 'alpha',
    subtestFocus: { found: true, passed },
  });

  test.each([
    [
      'a runner that never started',
      { success: false, error: "Cannot detect source of '--'! at x\n\tmore", tap: { total: 0 } },
      { ok: false, message: "The Perl test did not complete: Cannot detect source of '--'! at x" },
    ],
    [
      'a launch failure without TAP',
      { success: false, error: 'Failed to run prove: not found' },
      { ok: false, message: 'The Perl test did not complete: Failed to run prove: not found' },
    ],
    ['a passing subtest', focused(true), { ok: true, message: 'Subtest "alpha" passed.' }],
    [
      'a failing subtest',
      { ...focused(false), success: false },
      { ok: false, message: 'Subtest "alpha" failed.' },
    ],
    [
      'a passing subtest in a failing file',
      { ...focused(true), success: false, error: 'died' },
      { ok: false, message: 'Subtest "alpha" passed, but its test file failed: died' },
    ],
    [
      'a subtest that reported no result of its own',
      { ...whole, requestedSubtest: 'alpha', subtestFocus: { found: false } },
      { ok: true, message: 'The Perl test file passed.' },
    ],
    [
      'a file that skipped all its tests',
      { success: true, tap: { total: 0, skipAll: 'needs a database' } },
      { ok: true, message: 'The Perl test file was skipped: needs a database' },
    ],
    [
      'a file that ran nothing',
      { success: true, tap: { total: 0, skipAll: null } },
      { ok: true, message: 'The Perl test file ran no tests.' },
    ],
    [
      'failed assertions',
      {
        success: false,
        error: 'noise',
        tap: { total: 3 },
        failures: [{ description: 'adds up' }],
      },
      { ok: false, message: 'The Perl test file failed: adds up' },
    ],
    [
      'a passing file from perl.runTestFile',
      { status: 'success', results: [{ status: 'passed' }, { status: 'skipped' }] },
      { ok: true, message: 'The Perl test file finished without failures.' },
    ],
    [
      'a failing file from perl.runTestFile, whose status is still success',
      { status: 'success', results: [{ status: 'passed' }, { status: 'failed', message: 'bad' }] },
      { ok: false, message: 'The Perl test file failed: bad' },
    ],
    [
      'a rejected test ID',
      { status: 'error', message: 'Invalid test ID' },
      { ok: false, message: 'The Perl test did not complete: Invalid test ID' },
    ],
    ['an unknown reply', { other: true }, undefined],
    ['no reply', undefined, undefined],
  ])('describes %s', (_name, reply, expected) => {
    expect(describeTestCommandResult(reply)).toEqual(expected);
  });
});
