#!/usr/bin/env node

const fs = require('fs');
const crypto = require('crypto');
const os = require('os');
const path = require('path');
const { spawnSync } = require('child_process');
const assert = require('node:assert/strict');
const fixture = require('../src/test/fixtures/multiRootDefinitions.json');

const extensionRoot = path.resolve(__dirname, '..');
const npmCommand = process.platform === 'win32' ? 'npm.cmd' : 'npm';

function requireFirstHourRoute(env) {
  for (const selector of [
    'PERL_LSP_CONSTRUCT_CANDIDATE_MANIFEST',
    'PERL_LSP_PACKAGED_BUNDLE_SMOKE',
    'PERL_LSP_ACTIVATION_FAILURE_SMOKE',
    'PERL_LSP_CRASH_RECOVERY_SMOKE',
    'PERL_LSP_HEALTH_CHECK_FAILURE_SMOKE',
    'PERL_LSP_HEALTH_CHECK_RECOVERY_SMOKE',
    'PERL_LSP_TEST_EXPLORER_SMOKE',
    'PERL_LSP_UPDATE_CLOSURE_SMOKE',
  ]) {
    assert.notEqual(
      env[selector],
      '1',
      `workspace capability observation requires the first-hour suite; incompatible selector ${selector}`,
    );
  }
}

/** The definition verdict must describe the server's default indexing, not a harness tuning. */
function requireDefaultServerTuning(env) {
  for (const name of ['PERL_LSP_E2E', 'PERL_LSP_EAGER_WORKSPACE_INDEXING']) {
    assert.ok(!env[name], `two-root definitions require default server tuning; unset ${name}`);
  }
}

function writeMultiRootFixture(directory) {
  fs.mkdirSync(directory, { recursive: true });
  for (const root of fixture.roots) {
    const folder = path.join(directory, root.owner);
    const modulePath = path.join(folder, root.include_path, fixture.module_file);
    fs.mkdirSync(path.dirname(modulePath), { recursive: true });
    fs.mkdirSync(path.join(folder, '.vscode'), { recursive: true });
    fs.writeFileSync(path.join(folder, fixture.caller_file), fixture.caller_text);
    fs.writeFileSync(modulePath, root.module_text);
    fs.writeFileSync(
      path.join(folder, '.vscode', 'settings.json'),
      `${JSON.stringify({ 'perl-lsp.includePaths': [root.include_path] }, null, 2)}\n`,
    );
  }
  const descriptor = path.join(directory, 'multi-root.code-workspace');
  fs.writeFileSync(
    descriptor,
    `${JSON.stringify({ folders: fixture.roots.map((root) => ({ path: root.owner })) }, null, 2)}\n`,
  );
  return descriptor;
}

function requireMultiRootReceipt(receipt, runId) {
  assert.equal(receipt.outcome, 'completed', 'workspace observation did not complete');
  const observer = receipt.multi_root_definitions;
  assert.ok(observer, 'workspace observation is missing the two-root observer');
  assert.equal(observer.run_id, runId, 'two-root receipt belongs to a stale invocation');
  assert.equal(observer.status, 'pass', 'two-root definition observation did not pass');
  assert.deepEqual(
    observer.observations.map((row) => [row.owner, row.phase, row.request_sequence, row.status]),
    [
      ['workspace-a', 'before_restart', 1, 'pass'],
      ['workspace-b', 'before_restart', 2, 'pass'],
      ['workspace-a', 'after_restart', 3, 'pass'],
      ['workspace-b', 'after_restart', 4, 'pass'],
    ],
    'four distinct root/phase observations are required',
  );
  const firstGeneration = observer.observations[0].readiness_generation;
  assert.ok(Number.isSafeInteger(firstGeneration) && firstGeneration > 0);
  for (const row of observer.observations) {
    assert.equal(
      row.readiness_generation,
      firstGeneration + (row.phase === 'after_restart' ? 1 : 0),
    );
    assert.equal(row.response_generation, row.readiness_generation);
  }
}

function writePerlFixture(directory, name) {
  const fixturePath = path.join(directory, name);
  fs.writeFileSync(fixturePath, 'use strict;\nuse warnings;\nprint "ok\\n";\n');
}

/** @param {{ env?: NodeJS.ProcessEnv, run?: (command: string, args: string[], options: any) => { status: number | null } }} [options] */
function runSmoke(
  label,
  workspace,
  expectedTrust,
  expectedMode,
  expectedFolderCount,
  trustMode,
  serverArtifactSha256,
  options = {},
) {
  const environment = options.env ?? process.env;
  requireFirstHourRoute(environment);
  const runId = expectedMode === 'multi-root' ? crypto.randomUUID() : '';
  if (runId) requireDefaultServerTuning(environment);
  const receiptsRoot = path.resolve(
    environment.PERL_LSP_SMOKE_RECEIPTS_DIR ||
      path.join(extensionRoot, '..', 'target', 'receipts', 'vscode-smoke'),
  );
  const platform =
    process.platform === 'win32'
      ? 'windows'
      : process.platform === 'darwin'
        ? 'macos'
        : process.platform;
  const receiptPath = path.join(receiptsRoot, label, platform, 'first_hour_vscode_receipt.json');
  fs.rmSync(receiptPath, { force: true });
  const result = (options.run ?? spawnSync)(npmCommand, ['run', 'test:published:local'], {
    cwd: extensionRoot,
    env: {
      ...environment,
      PERL_LSP_SMOKE_WORKSPACE: workspace,
      PERL_LSP_SMOKE_SOURCE_LABEL: label,
      PERL_LSP_SERVER_ARTIFACT_SHA256: serverArtifactSha256,
      PERL_LSP_SMOKE_WORKSPACE_TRUST: trustMode,
      PERL_LSP_EXPECTED_WORKSPACE_TRUST: expectedTrust,
      PERL_LSP_EXPECTED_WORKSPACE_MODE: expectedMode,
      PERL_LSP_EXPECTED_FOLDER_COUNT: String(expectedFolderCount),
      PERL_LSP_MULTI_ROOT_DEFINITION_OBSERVER: runId,
      PERL_LSP_SMOKE_RECEIPTS_DIR: receiptsRoot,
    },
    stdio: 'inherit',
    shell: process.platform === 'win32',
    windowsHide: true,
  });
  // The child also exits non-zero for package-only failures, so report the
  // definition verdict separately. It never turns a failed child into a pass.
  let observation = '';
  if (runId) {
    try {
      requireMultiRootReceipt(JSON.parse(fs.readFileSync(receiptPath, 'utf8')), runId);
      observation = '; the editor receipt reports two-root definitions passed';
      process.stdout.write(`${label}: exact definitions passed in both roots across restart\n`);
    } catch (error) {
      if (result.status === 0) throw error;
      observation = `; two-root definitions not proven: ${error instanceof Error ? error.message : String(error)}`;
    }
  }
  if (result.status !== 0) {
    throw new Error(
      `${label} workspace capability smoke failed with exit ${result.status}${observation}`,
    );
  }
}

/** @param {string[]} [args] */
function main(args = process.argv.slice(2)) {
  const multiRootOnly = args.length === 1 && args[0] === '--multi-root-only';
  assert.ok(args.length === 0 || multiRootOnly, `unknown arguments: ${args.join(' ')}`);
  requireFirstHourRoute(process.env);
  const serverPath = process.env.PERL_LSP_FIRST_HOUR_SERVER_PATH;
  const serverSha = process.env.PERL_LSP_SERVER_SOURCE_SHA;
  if (!serverPath || !fs.existsSync(serverPath) || !serverSha) {
    throw new Error(
      'PERL_LSP_FIRST_HOUR_SERVER_PATH and PERL_LSP_SERVER_SOURCE_SHA must identify the matching server build.',
    );
  }
  const serverArtifactSha256 = crypto
    .createHash('sha256')
    .update(fs.readFileSync(serverPath))
    .digest('hex');
  const fixtureRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-workspace-capabilities-'));
  try {
    const descriptorPath = writeMultiRootFixture(path.join(fixtureRoot, 'multi-root'));

    runSmoke(
      'workspace-multi-root',
      descriptorPath,
      'trusted',
      'multi-root',
      2,
      'disabled',
      serverArtifactSha256,
    );

    if (multiRootOnly) return;

    const untrustedRoot = path.join(fixtureRoot, 'untrusted');
    fs.mkdirSync(untrustedRoot, { recursive: true });
    writePerlFixture(untrustedRoot, 'smoke.pl');
    runSmoke(
      'workspace-untrusted',
      untrustedRoot,
      'untrusted',
      'single-root',
      1,
      'untrusted',
      serverArtifactSha256,
    );
  } finally {
    fs.rmSync(fixtureRoot, { recursive: true, force: true });
  }
}

if (require.main === module) main();

module.exports = {
  requireFirstHourRoute,
  requireMultiRootReceipt,
  writeMultiRootFixture,
  runSmoke,
};
