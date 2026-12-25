import fixture from './fixtures/multiRootDefinitions.json';
import {
  MultiRootDefinitionObservation,
  requireExactDefinition,
  type DefinitionProbe,
} from './multiRootDefinitionObservation';

function harness() {
  let generation = 7;
  const probes = fixture.roots.map((root) => {
    const context = {
      caller_uri: `file:///fixture/${root.owner}/smoke.pl`,
      owner_uri: `file:///fixture/${root.owner}`,
      include_paths: [root.include_path],
      settings_sha256: `${root.owner}-settings`,
      caller_sha256: 'caller-bytes',
      module_sha256: `${root.owner}-module`,
    };
    return {
      owner: root.owner,
      context,
      expected: {
        uri: `file:///fixture/${root.owner}/${root.include_path}/Foo/Util.pm`,
        declaration_range: root.declaration_range,
        selection_range: root.selection_range,
      },
      inspect: jest.fn(() => ({ ...context, caller_open: true })),
      waitUntilReady: jest.fn(async () => {}),
      request: jest.fn<Promise<unknown>, []>(async () => [
        {
          uri: `file:///fixture/${root.owner}/${root.include_path}/Foo/Util.pm`,
          range: root.declaration_range,
        },
      ]),
    };
  });
  return {
    probes,
    observer: new MultiRootDefinitionObservation(
      probes,
      () => generation,
      async () => {},
    ),
    restart: (count = 1) => {
      generation += count;
    },
  };
}

describe('two-root installed definition observation', () => {
  test('fixture positions name marker in the caller and independently distinct exact declarations', () => {
    expect(fixture.caller_text.split('\n')[fixture.caller_position.line]?.slice(11, 17)).toBe(
      'marker',
    );
    expect(fixture.caller_position.character).toBeGreaterThanOrEqual(11);
    expect(fixture.caller_position.character).toBeLessThan(17);
    expect(fixture.roots.map((root) => root.declaration_range.start.line)).toEqual([3, 5]);
    for (const root of fixture.roots) {
      const lines = root.module_text.split('\n');
      const declaration = lines[root.declaration_range.start.line]!;
      expect(declaration).toBe(`sub marker { return '${root.owner}'; }`);
      expect(root.declaration_range.end).toEqual({
        line: root.declaration_range.start.line,
        character: declaration.length,
      });
      expect(
        declaration.slice(root.selection_range.start.character, root.selection_range.end.character),
      ).toBe('marker');
      expect(root.selection_range.start.line).toBe(root.declaration_range.start.line);
      expect(root.selection_range.end.line).toBe(root.declaration_range.end.line);
    }
  });

  test('requires fresh A/B provider calls before and after exactly one replacement generation', async () => {
    const h = harness();
    await h.observer.collect('before_restart');
    expect(h.observer.receipt().status).toBe('not_proven');
    h.restart();
    await h.observer.collect('after_restart');
    expect(h.observer.receipt()).toMatchObject({
      status: 'pass',
      per_uri_parser_replay: 'not_proven',
      observations: [
        {
          owner: 'workspace-a',
          phase: 'before_restart',
          request_sequence: 1,
          readiness_generation: 7,
          response_generation: 7,
        },
        {
          owner: 'workspace-b',
          phase: 'before_restart',
          request_sequence: 2,
          readiness_generation: 7,
          response_generation: 7,
        },
        {
          owner: 'workspace-a',
          phase: 'after_restart',
          request_sequence: 3,
          readiness_generation: 8,
          response_generation: 8,
        },
        {
          owner: 'workspace-b',
          phase: 'after_restart',
          request_sequence: 4,
          readiness_generation: 8,
          response_generation: 8,
        },
      ],
    });
    for (const probe of h.probes) {
      expect(probe.request).toHaveBeenCalledTimes(2);
      expect(probe.waitUntilReady).toHaveBeenCalledTimes(2);
      expect(probe.inspect).toHaveBeenCalledTimes(4);
    }
  });

  test('accepts LocationLink only with exact declaration and selection ranges', () => {
    const expected = harness().probes[0]!.expected;
    const link = {
      targetUri: { toString: () => expected.uri },
      targetRange: expected.declaration_range,
      targetSelectionRange: expected.selection_range,
    };
    expect(() => requireExactDefinition([link], expected)).not.toThrow();
    expect(() =>
      requireExactDefinition(
        [{ ...link, targetSelectionRange: expected.declaration_range }],
        expected,
      ),
    ).toThrow('selection range');
    expect(() =>
      requireExactDefinition([{ ...link, targetRange: expected.selection_range }], expected),
    ).toThrow('declaration range');
    expect(() =>
      requireExactDefinition([{ ...link, targetSelectionRange: undefined }], expected),
    ).toThrow();
  });

  test.each([
    'empty',
    'extra',
    'duplicate',
    'wrong-root',
    'wrong-line',
    'wrong-character',
    'malformed',
    'missing',
  ])('rejects %s target and preserves the attempted response', async (mutation) => {
    const h = harness();
    const expected = h.probes[1]!.expected;
    const target = { uri: expected.uri, range: expected.declaration_range };
    const wrongRange = structuredClone(expected.declaration_range);
    if (mutation === 'wrong-line') {
      wrongRange.start.line += 1;
      wrongRange.end.line += 1;
    }
    if (mutation === 'wrong-character') wrongRange.end.character -= 1;
    const response =
      mutation === 'empty'
        ? []
        : mutation === 'extra'
          ? [target, { ...target, uri: `${expected.uri}.extra` }]
          : mutation === 'duplicate'
            ? [target, target]
            : mutation === 'wrong-root'
              ? [{ ...target, uri: h.probes[0]!.expected.uri }]
              : mutation === 'wrong-line' || mutation === 'wrong-character'
                ? [{ ...target, range: wrongRange }]
                : mutation === 'malformed'
                  ? [{ ...target, range: { start: { line: -1, character: 0 } } }]
                  : undefined;
    h.probes[1]!.request.mockResolvedValue(response);
    await expect(h.observer.collect('before_restart')).rejects.toThrow();
    expect(h.observer.receipt()).toMatchObject({
      status: 'failed',
      observations: [
        { owner: 'workspace-a', status: 'pass' },
        { owner: 'workspace-b', status: 'failed', observed: response },
      ],
    });
  });

  test('a correct later answer is recorded for diagnosis but never becomes the verdict', async () => {
    const h = harness();
    h.probes[0]!.request.mockResolvedValueOnce([]);
    await expect(h.observer.collect('before_restart')).rejects.toThrow(
      /^workspace-a before_restart: [\s\S]*observed=\[\]; later=\[\{/,
    );
    expect(h.observer.receipt()).toMatchObject({
      status: 'failed',
      observations: [
        { status: 'failed', observed: [], later_observed: [{ uri: h.probes[0]!.expected.uri }] },
      ],
    });
    await expect(h.observer.collect('before_restart')).rejects.toThrow('cannot be reused');
  });

  test('rejects a changed target after restart instead of reusing the first response', async () => {
    const h = harness();
    await h.observer.collect('before_restart');
    h.restart();
    h.probes[1]!.request.mockResolvedValue([
      { uri: h.probes[0]!.expected.uri, range: h.probes[0]!.expected.declaration_range },
    ]);
    await expect(h.observer.collect('after_restart')).rejects.toThrow('caller root');
    // One per phase, plus the diagnostic request after the wrong answer.
    expect(h.probes[1]!.request).toHaveBeenCalledTimes(3);
    expect(h.observer.receipt().status).toBe('failed');
  });

  test.each([0, 2])(
    'rejects stale or multiple replacement generations (advance %i)',
    async (advance) => {
      const h = harness();
      await h.observer.collect('before_restart');
      h.restart(advance);
      await expect(h.observer.collect('after_restart')).rejects.toThrow(
        'exactly one replacement generation',
      );
      expect(h.probes[0]!.request).toHaveBeenCalledTimes(1);
    },
  );

  test.each(['wait', 'response'])('rejects a generation superseded during %s', async (phase) => {
    const h = harness();
    if (phase === 'wait')
      h.probes[0]!.waitUntilReady.mockImplementation(async () => {
        h.restart();
      });
    else
      h.probes[0]!.request.mockImplementation(async () => {
        h.restart();
        return [{ uri: h.probes[0]!.expected.uri, range: h.probes[0]!.expected.declaration_range }];
      });
    await expect(h.observer.collect('before_restart')).rejects.toThrow('superseded');
  });

  test.each(['closed', 'wrong-owner', 'wrong-settings', 'changed-bytes'])(
    'rejects %s caller context after restart',
    async (mutation) => {
      const h = harness();
      await h.observer.collect('before_restart');
      h.restart();
      h.probes[1]!.inspect.mockReturnValue({
        ...h.probes[1]!.context,
        caller_open: mutation !== 'closed',
        ...(mutation === 'wrong-owner' ? { owner_uri: h.probes[0]!.context.owner_uri } : {}),
        ...(mutation === 'wrong-settings' ? { include_paths: ['inc-a'] } : {}),
        ...(mutation === 'changed-bytes' ? { module_sha256: 'changed' } : {}),
      });
      await expect(h.observer.collect('after_restart')).rejects.toThrow();
      expect(h.probes[1]!.request).toHaveBeenCalledTimes(1);
    },
  );

  test('rejects missing root observers and duplicate/reordered phase observations', async () => {
    const h = harness();
    expect(() => new MultiRootDefinitionObservation(h.probes.slice(0, 1), () => 7)).toThrow(
      'both root observers',
    );
    expect(
      () =>
        new MultiRootDefinitionObservation(
          [h.probes[0]!, h.probes[0]!] as DefinitionProbe[],
          () => 7,
        ),
    ).toThrow('both root observers');
    await expect(harness().observer.collect('after_restart')).rejects.toThrow('exactly once');
    await h.observer.collect('before_restart');
    await expect(h.observer.collect('before_restart')).rejects.toThrow('exactly once');
  });
});
