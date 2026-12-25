import * as assert from 'node:assert/strict';

interface Position {
  readonly line: number;
  readonly character: number;
}

interface Range {
  readonly start: Position;
  readonly end: Position;
}

export interface DefinitionExpectation {
  readonly uri: string;
  readonly declaration_range: Range;
  readonly selection_range: Range;
}

export interface DefinitionContext {
  readonly caller_uri: string;
  readonly owner_uri: string;
  readonly include_paths: readonly string[];
  readonly settings_sha256: string;
  readonly caller_sha256: string;
  readonly module_sha256: string;
}

export interface DefinitionProbe {
  readonly owner: string;
  readonly expected: DefinitionExpectation;
  readonly context: DefinitionContext;
  inspect(): DefinitionContext & { readonly caller_open: boolean };
  waitUntilReady(): PromiseLike<void>;
  request(): PromiseLike<unknown>;
}

type Phase = 'before_restart' | 'after_restart';

interface DefinitionObservation {
  readonly owner: string;
  readonly phase: Phase;
  readonly request_sequence: number;
  readonly readiness_generation: number;
  readonly expected: DefinitionExpectation;
  context?: DefinitionContext;
  observed?: unknown;
  response_generation?: number;
  /** Diagnosis only: the answer to a second request after a wrong first one. */
  later_observed?: unknown;
  status: 'not_proven' | 'pass' | 'failed';
  error?: string;
}

function object(value: unknown, label: string): Record<string, unknown> {
  assert.ok(value !== null && typeof value === 'object' && !Array.isArray(value), label);
  return value as Record<string, unknown>;
}

function position(value: unknown): Position {
  const point = object(value, 'definition position must be an object');
  assert.ok(Number.isSafeInteger(point.line) && (point.line as number) >= 0);
  assert.ok(Number.isSafeInteger(point.character) && (point.character as number) >= 0);
  return { line: point.line as number, character: point.character as number };
}

function range(value: unknown): Range {
  const span = object(value, 'definition range must be an object');
  const start = position(span.start);
  const end = position(span.end);
  assert.ok(
    end.line > start.line || (end.line === start.line && end.character > start.character),
    'definition range must be ordered and non-empty',
  );
  return { start, end };
}

function uri(value: unknown): string {
  const result =
    typeof value === 'string' ? value : object(value, 'definition URI is missing').toString();
  assert.ok(
    typeof result === 'string' && result.startsWith('file:'),
    'definition must target a file URI',
  );
  return result;
}

/** Location.range is the declaration span on this runtime. Links also carry the exact name span. */
export function requireExactDefinition(response: unknown, expected: DefinitionExpectation): void {
  assert.ok(Array.isArray(response), 'definition response must be an array');
  assert.equal(
    response.length,
    1,
    'definition must have exactly one target (no empty, extra or duplicate targets)',
  );
  const target = object(response[0], 'definition target must be an object');
  if ('targetUri' in target) {
    assert.ok(
      !('uri' in target) && !('range' in target),
      'definition cannot mix Location and LocationLink',
    );
    assert.equal(uri(target.targetUri), expected.uri, 'definition must belong to the caller root');
    assert.deepEqual(
      range(target.targetRange),
      expected.declaration_range,
      'definition declaration range changed',
    );
    assert.deepEqual(
      range(target.targetSelectionRange),
      expected.selection_range,
      'definition selection range changed',
    );
  } else {
    assert.equal(uri(target.uri), expected.uri, 'definition must belong to the caller root');
    assert.deepEqual(
      range(target.range),
      expected.declaration_range,
      'definition declaration range changed',
    );
  }
}

/** Four fresh provider calls around the existing restart; never a per-document parser replay claim. */
export class MultiRootDefinitionObservation {
  private readonly observations: DefinitionObservation[] = [];
  private beforeGeneration: number | undefined;
  private status: 'not_proven' | 'pass' | 'failed' = 'not_proven';

  public constructor(
    private readonly probes: readonly DefinitionProbe[],
    private readonly generation: () => number,
    private readonly pause: () => PromiseLike<void> = () =>
      new Promise((resolve) => setTimeout(resolve, 2_000)),
  ) {
    assert.deepEqual(
      probes.map((probe) => probe.owner),
      ['workspace-a', 'workspace-b'],
      'both root observers are required',
    );
    assert.notEqual(
      probes[0]!.expected.uri,
      probes[1]!.expected.uri,
      'roots must have distinct module targets',
    );
  }

  public receipt(): Record<string, unknown> {
    return {
      status: this.status,
      observations: this.observations,
      per_uri_parser_replay: 'not_proven',
      limitation:
        'Fresh provider commands are bound to readiness generations; readiness can be satisfied by a full index and does not prove per-URI parser replay.',
    };
  }

  private async laterAnswer(probe: DefinitionProbe): Promise<unknown> {
    try {
      await this.pause();
      return await probe.request();
    } catch (error: unknown) {
      return { error: error instanceof Error ? error.message : String(error) };
    }
  }

  public async collect(phase: Phase): Promise<void> {
    try {
      assert.notEqual(this.status, 'failed', 'a failed observer cannot be reused');
      assert.equal(
        this.observations.length,
        phase === 'before_restart' ? 0 : 2,
        'each root must be observed exactly once per phase',
      );
      const generation = this.generation();
      assert.ok(
        Number.isSafeInteger(generation) && generation > 0,
        'a live readiness generation is required',
      );
      if (phase === 'before_restart') {
        this.beforeGeneration = generation;
      } else {
        assert.equal(
          generation,
          this.beforeGeneration! + 1,
          'after-restart observations require exactly one replacement generation',
        );
      }
      for (const probe of this.probes) {
        const observation: DefinitionObservation = {
          owner: probe.owner,
          phase,
          request_sequence: this.observations.length + 1,
          readiness_generation: generation,
          expected: probe.expected,
          status: 'not_proven',
        };
        this.observations.push(observation);
        try {
          const { caller_open: callerOpen, ...context } = probe.inspect();
          observation.context = context;
          assert.equal(callerOpen, true, 'both callers must stay open across restart');
          assert.deepEqual(
            context,
            probe.context,
            'caller ownership, scoped configuration or fixture bytes changed',
          );
          await probe.waitUntilReady();
          assert.equal(
            this.generation(),
            generation,
            'readiness was superseded before the definition request',
          );
          // Invoke every time. A before-restart result is never carried into this phase.
          observation.observed = await probe.request();
          observation.response_generation = this.generation();
          assert.equal(
            observation.response_generation,
            generation,
            'definition response belongs to a superseded generation',
          );
          assert.deepEqual(
            probe.inspect(),
            { ...probe.context, caller_open: true },
            'caller or configuration changed during the definition request',
          );
          try {
            requireExactDefinition(observation.observed, probe.expected);
          } catch (error: unknown) {
            // Tells a late answer from a wrong one. The first answer stays the verdict.
            observation.later_observed = await this.laterAnswer(probe);
            throw error;
          }
          observation.status = 'pass';
        } catch (error: unknown) {
          observation.status = 'failed';
          const message = error instanceof Error ? error.message : String(error);
          observation.error = message;
          throw new Error(
            `${probe.owner} ${phase}: ${message}; observed=${JSON.stringify(observation.observed)}; later=${JSON.stringify(observation.later_observed)}`,
            { cause: error },
          );
        }
      }
      if (phase === 'after_restart') this.status = 'pass';
    } catch (error: unknown) {
      this.status = 'failed';
      throw error;
    }
  }
}
