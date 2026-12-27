const crypto = require('crypto');
const fs = require('fs');
const path = require('path');

/**
 * Installed capability journeys (#17126): each entry runs one Mocha file from
 * `src/test/published/` in its own VS Code host against the exact VSIX the
 * smoke runner packaged. To add a journey, add its entry here and its test file.
 *
 * @typedef {{
 *   suite: string,
 *   env?: (baseEnv: NodeJS.ProcessEnv) => NodeJS.ProcessEnv,
 *   settings?: Record<string, unknown>,
 * }} InstalledJourney
 */

/** @type {Record<string, InstalledJourney>} */
const INSTALLED_JOURNEYS = {
  'result-states': { suite: 'resultStatesJourney' },
  'native-critic': { suite: 'nativeCriticJourney' },
  'doctor-optional-tools': { suite: 'doctorOptionalToolsJourney' },
  'startup-readiness': { suite: 'startupReadinessJourney' },
  'diagnostics-truth': { suite: 'diagnosticsTruthJourney' },
  'completion-after-edit': { suite: 'completionAfterEditJourney' },
  'definition-after-edit': { suite: 'definitionAfterEditJourney' },
  'rename-across-files': { suite: 'renameAcrossFilesJourney' },
  'test-outcomes': { suite: 'testOutcomesJourney' },
  commands: { suite: 'commandsJourney' },
  'managed-server': { suite: 'managedServerJourney' },
  'server-repair': { suite: 'serverRepairJourney' },
  'shutdown-cleanup': { suite: 'shutdownCleanupJourney' },
};

const SHA256 = /^[0-9a-f]{64}$/i;

/** Parse the comma-separated request; an unknown or repeated name is an error, never a skip. */
function requestedInstalledJourneys(
  value = process.env.PERL_LSP_INSTALLED_JOURNEYS,
  registry = INSTALLED_JOURNEYS,
) {
  if (!value?.trim()) return [];
  const names = value.split(',').map((name) => name.trim());
  for (const [index, name] of names.entries()) {
    if (!Object.hasOwn(registry, name)) {
      throw new Error(
        `PERL_LSP_INSTALLED_JOURNEYS names an unknown journey ${JSON.stringify(name)}; expected one of ${Object.keys(registry).join(', ')}`,
      );
    }
    if (names.indexOf(name) !== index) {
      throw new Error(`PERL_LSP_INSTALLED_JOURNEYS repeats ${name}`);
    }
  }
  return names;
}

/**
 * Build the child environment. Other journey selectors are removed so exactly
 * one suite runs, and server tuning is removed so the installed server keeps
 * the defaults users get (`PERL_LSP_E2E` turns project indexing off).
 *
 * @param {NodeJS.ProcessEnv} baseEnv
 * @param {string} name
 * @param {{ revision: string, serverSourceRevision: string, serverSha256: string, vsixPath: string, vsixSha256: string, sourceLabel: string, receiptFile: string, runId: string }} subject
 * @param {InstalledJourney} journey
 * @returns {NodeJS.ProcessEnv}
 */
function installedJourneyEnv(baseEnv, name, subject, journey) {
  const env = { ...baseEnv };
  for (const key of Object.keys(env)) {
    if (
      /^PERL_LSP_\w+_(?:SMOKE|JOURNEY|LEG|JOURNEYS)$/.test(key) ||
      /^PERL_LSP_FIRST_HOUR_/.test(key) ||
      key === 'PERL_LSP_E2E' ||
      key === 'PERL_LSP_EAGER_WORKSPACE_INDEXING' ||
      key === 'PERL_LSP_DIAGNOSTIC_MODE' ||
      key === 'PERL_LSP_DIAGNOSTIC_DEBOUNCE_MS'
    ) {
      delete env[key];
    }
  }
  return {
    ...env,
    ...journey.env?.(env),
    PERL_LSP_INSTALLED_JOURNEY: journey.suite,
    PERL_LSP_INSTALLED_JOURNEY_SETTINGS: JSON.stringify(journey.settings ?? {}),
    PERL_LSP_INSTALLED_JOURNEY_RECEIPT: subject.receiptFile,
    PERL_LSP_INSTALLED_JOURNEY_RUN_ID: subject.runId,
    PERL_LSP_CURRENT_SOURCE_SHA: subject.revision,
    PERL_LSP_SERVER_SOURCE_SHA: subject.serverSourceRevision,
    PERL_LSP_SERVER_ARTIFACT_SHA256: subject.serverSha256,
    PERL_LSP_PUBLISHED_EXTENSION_SOURCE: 'vsix',
    PERL_LSP_PUBLISHED_VSIX_PATH: subject.vsixPath,
    PERL_LSP_VSIX_SHA256: subject.vsixSha256,
    PERL_LSP_SMOKE_SOURCE_LABEL: `${subject.sourceLabel}-${name}`,
  };
}

/** Bind the child's receipt to this run, this package and this server. */
function validateInstalledJourneyReceipt(receiptFile, subject, journey) {
  let receipt;
  try {
    receipt = JSON.parse(fs.readFileSync(receiptFile, 'utf8'));
  } catch (error) {
    return [
      `journey receipt is missing or unreadable: ${error instanceof Error ? error.message : String(error)}`,
    ];
  }
  const expected = {
    schema_version: 'installed_journey.v1',
    journey: journey.suite,
    run_id: subject.runId,
    outcome: 'completed',
    source_revision: subject.revision,
    server_source_revision: subject.serverSourceRevision,
    vsix_sha256: subject.vsixSha256,
    installed_server_sha256: subject.serverSha256,
    binary_resolution_source: 'bundled',
    binary_resolution_status: 'ok',
  };
  const violations = Object.entries(expected)
    .filter(([key, value]) => receipt?.[key] !== value)
    .map(
      ([key, value]) =>
        `journey receipt ${key} is ${JSON.stringify(receipt?.[key])}, expected ${JSON.stringify(value)}`,
    );
  if (!SHA256.test(subject.vsixSha256) || !SHA256.test(subject.serverSha256)) {
    violations.push('this run has no valid package or server digest to bind');
  }
  if (!Array.isArray(receipt?.observations) || receipt.observations.length === 0) {
    violations.push('journey receipt records no observations');
  }
  return violations;
}

/**
 * Run every requested journey, continuing past a failure so one defect does
 * not hide another journey's result.
 *
 * @param {{
 *   names: string[],
 *   baseEnv: NodeJS.ProcessEnv,
 *   subject: { revision: string, serverSourceRevision: string, serverSha256: string, vsixPath: string, vsixSha256: string, sourceLabel: string },
 *   receiptsDir: string,
 *   beforeEach?: () => void,
 *   run: (env: NodeJS.ProcessEnv) => { phase: string, result: { status: number | null, error?: Error } },
 *   interpretFailure: (result: { status: number | null, error?: Error }, env: NodeJS.ProcessEnv) => { status: string, exit_code?: number | null, reason?: string },
 *   registry?: Record<string, InstalledJourney>,
 * }} options
 */
function runInstalledJourneys({
  names,
  baseEnv,
  subject,
  receiptsDir,
  beforeEach = () => {},
  run,
  interpretFailure,
  registry = INSTALLED_JOURNEYS,
}) {
  /** @type {Record<string, { status: string, exit_code?: number | null, reason?: string, violations?: string[] }>} */
  const journeys = {};
  for (const name of names) {
    const journey = registry[name];
    if (!journey) throw new Error(`unknown installed journey ${name}`);
    const receiptFile = path.join(receiptsDir, `${name}.json`);
    const bound = { ...subject, receiptFile, runId: crypto.randomUUID() };
    fs.rmSync(receiptFile, { force: true });
    beforeEach();
    const env = installedJourneyEnv(baseEnv, name, bound, journey);
    const { phase, result } = run(env);
    if (phase === 'compile') {
      journeys[name] = {
        status: 'failed',
        exit_code: result.status ?? null,
        reason: 'published_smoke_compile_failed',
      };
    } else if (result.error || result.status !== 0) {
      journeys[name] = interpretFailure(result, env);
    } else {
      const violations = validateInstalledJourneyReceipt(receiptFile, bound, journey);
      journeys[name] =
        violations.length === 0
          ? { status: 'pass', exit_code: 0 }
          : {
              status: 'not_proven',
              exit_code: 0,
              reason: 'journey_receipt_did_not_bind_this_run',
              violations,
            };
    }
  }
  const unsettled = Object.entries(journeys).filter(([, row]) => row.status !== 'pass');
  const status = unsettled.some(([, row]) => row.status === 'failed')
    ? 'failed'
    : names.length === 0 || unsettled.length > 0
      ? 'not_proven'
      : 'pass';
  return {
    status,
    reason:
      status === 'pass'
        ? 'installed_journeys_completed'
        : unsettled.map(([name, row]) => `${name} ${row.status}: ${row.reason}`).join('; ') ||
          'no journey was requested',
    journeys,
  };
}

module.exports = {
  INSTALLED_JOURNEYS,
  installedJourneyEnv,
  requestedInstalledJourneys,
  runInstalledJourneys,
  validateInstalledJourneyReceipt,
};
