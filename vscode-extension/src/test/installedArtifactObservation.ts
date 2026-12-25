import { strict as assert } from 'node:assert';
import * as crypto from 'node:crypto';
import * as fs from 'node:fs';
import * as path from 'node:path';

export interface ArtifactObservation {
  readonly path: string;
  readonly sha256: string;
  readonly size: number;
}

export class ArtifactObservationError extends Error {
  constructor(
    readonly code: string,
    message: string,
  ) {
    super(message);
    this.name = 'ArtifactObservationError';
  }
}

/** Snapshot actual bytes; this is neither source authentication nor process-image attestation. */
export function observeArtifact(file: string, containmentRoot?: string): ArtifactObservation {
  try {
    if (!path.isAbsolute(file)) {
      throw new ArtifactObservationError('invalid_path', 'artifact path must be absolute');
    }
    const stat = fs.lstatSync(file);
    if (stat.isSymbolicLink() || !stat.isFile()) {
      throw new ArtifactObservationError('nonregular', 'artifact must be a regular non-link file');
    }
    const canonical = fs.realpathSync(file);
    if (containmentRoot !== undefined) {
      const relative = path.relative(fs.realpathSync(containmentRoot), canonical);
      if (
        !relative ||
        path.isAbsolute(relative) ||
        relative === '..' ||
        relative.startsWith(`..${path.sep}`)
      ) {
        throw new ArtifactObservationError(
          'outside_root',
          'artifact escapes its canonical installed root',
        );
      }
    }
    const bytes = fs.readFileSync(canonical);
    return Object.freeze({
      path: canonical,
      sha256: crypto.createHash('sha256').update(bytes).digest('hex'),
      size: bytes.length,
    });
  } catch (error: unknown) {
    if (error instanceof ArtifactObservationError) throw error;
    throw new ArtifactObservationError(
      'unavailable',
      error instanceof Error ? error.message : String(error),
    );
  }
}

export function requireSameArtifact(before: ArtifactObservation, after: ArtifactObservation): void {
  if (before.path !== after.path || before.sha256 !== after.sha256 || before.size !== after.size) {
    throw new ArtifactObservationError(
      'changed_artifact',
      'artifact path or observed bytes changed',
    );
  }
}

export function requireSameBytes(input: ArtifactObservation, installed: ArtifactObservation): void {
  if (input.sha256 !== installed.sha256 || input.size !== installed.size) {
    throw new ArtifactObservationError(
      'byte_mismatch',
      'installed bytes differ from observed input',
    );
  }
}

/** Bind the captured archive to the caller's manifest. The installed journey checks server bytes. */
export function verifyCandidateVsix(
  env: NodeJS.ProcessEnv,
  platform: string,
  observedVsixSha256: string | undefined,
): { bundled_server_sha256: string } {
  const serialized = env.PERL_LSP_CANDIDATE_ARTIFACT_MANIFEST?.trim();
  assert.ok(serialized, 'candidate-bound packaged smoke requires an artifact manifest');
  const { parseUniqueJson } = require('../../scripts/check-vsix-prebuilt-payload') as {
    parseUniqueJson(input: string): Record<string, unknown>;
  };
  let manifest: Record<string, unknown>;
  try {
    manifest = parseUniqueJson(serialized);
  } catch {
    throw new Error('candidate artifact manifest must be valid JSON with unique keys');
  }
  assert.ok(
    manifest && typeof manifest === 'object' && !Array.isArray(manifest),
    'candidate artifact manifest must be an object',
  );
  for (const [field, value] of Object.entries(manifest)) {
    assert.ok(
      typeof value === 'string' && value.trim(),
      `candidate artifact manifest ${field} must be a nonempty string`,
    );
  }
  const expected = {
    candidate_id: env.PERL_LSP_CANDIDATE_ID,
    frozen_product_sha: env.PERL_LSP_CURRENT_SOURCE_SHA,
    artifact_set_id: env.PERL_LSP_ARTIFACT_SET_ID,
    platform,
    vsix_sha256: observedVsixSha256,
  };
  for (const [field, value] of Object.entries(expected)) {
    // Child receipts and the final join retain these exact strings.
    assert.ok(
      value && value === value.trim(),
      `candidate artifact manifest requires a canonical ${field}`,
    );
    assert.equal(manifest[field], value, `candidate artifact manifest ${field} mismatch`);
  }
  assert.match(expected.frozen_product_sha ?? '', /^[0-9a-f]{40}$/i, 'invalid manifest frozen SHA');
  assert.match(observedVsixSha256 ?? '', /^[0-9a-f]{64}$/i, 'manifest VSIX SHA-256 is invalid');
  const server = manifest.bundled_server_sha256;
  assert.ok(
    typeof server === 'string' && /^[0-9a-f]{64}$/i.test(server),
    'manifest bundled-server SHA-256 is invalid',
  );
  return { bundled_server_sha256: server };
}
