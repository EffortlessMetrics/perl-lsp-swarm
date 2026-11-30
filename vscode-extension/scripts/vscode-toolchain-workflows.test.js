'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const vm = require('node:vm');
const { test } = require('node:test');
const localSmoke = require('./run-local-vsix-smoke.js');
const { constructCandidateArtifactManifest } = localSmoke;

const extensionRoot = path.resolve(__dirname, '..');
const repositoryRoot = path.resolve(extensionRoot, '..');
const extensionWorkflows = [
  'vscode-current-source-linux-smoke.yml',
  'vscode-installed-first-hour-windows.yml',
  'vscode-managed-binary-smoke.yml',
  'vscode-published-extension-smoke.yml',
  'vscode-prebuilt-payload-adapter.yml',
  'ux-regression-gate.yml',
  'publish-extension.yml',
];

function readWorkflow(name) {
  return fs.readFileSync(path.join(repositoryRoot, '.github', 'workflows', name), 'utf8');
}

function currentSourceStep(name) {
  const workflow = readWorkflow('vscode-current-source-linux-smoke.yml');
  const start = workflow.indexOf(`      - name: ${name}\n`);
  assert.notEqual(start, -1, `Missing workflow step: ${name}`);
  const end = workflow.indexOf('\n      - name:', start + 1);
  return workflow.slice(start, end === -1 ? workflow.length : end);
}

function manualNodeSource(name) {
  const step = currentSourceStep(name);
  const match = step.match(/          node - <<'JS'\n([\s\S]*?)\n          JS(?:\n|$)/);
  assert.ok(match, `${name} must execute its checked inline Node body`);
  return match[1].split('\n').map((line) => line.slice(10)).join('\n');
}

// Execute the actual workflow glue. Native builds, vsce, canonical validators
// and editor launches are explicit boundaries; no shell or host runs here.
async function executeManualNode(name, options = {}) {
  const root = '/owned/source';
  const work = `${root}/target/receipts/vscode-smoke/manual-v1-42-1`;
  const sourceSha = 'a'.repeat(40);
  const env = {
    GITHUB_WORKSPACE: root,
    PERL_LSP_SMOKE_SUBJECT_SHA: sourceSha,
    SOURCE_SMOKE_WORK: work,
    SOURCE_SMOKE_VERSION: '0.17.0',
    SOURCE_SMOKE_TARGET: 'x86_64-unknown-linux-gnu',
    SOURCE_SMOKE_EXTENSION_ID: 'EffortlessMetrics.perl-lsp-rs',
    SOURCE_SMOKE_CANDIDATE_ID: `current-source-${sourceSha}`,
    SOURCE_SMOKE_ARTIFACT_SET_ID: 'current-source-linux-stable-42-1',
    SOURCE_SMOKE_BASE_SHA: 'b'.repeat(40),
    SOURCE_SMOKE_PACKAGE_DIR: `${work}/perllsp-0.17.0-x86_64-unknown-linux-gnu`,
    SOURCE_SMOKE_VSIX: `${work}/candidate-linux-x64.vsix`,
    SOURCE_SMOKE_PAYLOAD: `${work}/prebuilt-v1`,
    SOURCE_SMOKE_PROJECTION: `${work}/vsix-projection-input.json`,
    SOURCE_SMOKE_VSCODE_VERSION: '1.148.0',
    SOURCE_SMOKE_VSCODE_CACHE: '/owned/editor-cache',
    PERL_LSP_RELEASE_TOPOLOGY: '/ambient/mapped-v2.json',
    PERL_LSP_FIRST_HOUR_SERVER_PATH: '/ambient/server',
    PERL_LSP_SMOKE_USER_DATA_DIR: '/ambient/profile',
    PERL_LSP_TEST_EXPLORER_SMOKE: '1',
  };
  const sha = (bytes) => crypto.createHash('sha256').update(bytes).digest('hex');
  const vsixBytes = Buffer.from('one retained VSIX');
  const vsixSha = sha(vsixBytes);
  const inventorySha = 'c'.repeat(64);
  const files = new Map([
    [`${work}/vsix.sha256`, Buffer.from(`${vsixSha}\n`)],
    [`${work}/semantic-inventory.sha256`, Buffer.from(`${inventorySha}\n`)],
    [`${work}/inventory-transition.exit-code`, Buffer.from(`${options.inventoryExit ?? 0}\n`)],
    [`${env.SOURCE_SMOKE_PAYLOAD}/vsix-candidate-payload.json`, Buffer.from('{}')],
    [env.SOURCE_SMOKE_PROJECTION, Buffer.from('{}')],
    [`${env.SOURCE_SMOKE_PAYLOAD}/bin/linux-x64/perllsp`, Buffer.from('server')],
    [`${env.SOURCE_SMOKE_PAYLOAD}/bin/linux-x64/perl-dap`, Buffer.from('dap')],
  ]);
  const packagingStep = name === 'Package one manual VSIX and measure its inventory';
  if (!packagingStep) files.set(env.SOURCE_SMOKE_VSIX, vsixBytes);
  else {
    files.delete(`${work}/vsix.sha256`);
    files.delete(`${work}/semantic-inventory.sha256`);
    files.delete(`${work}/inventory-transition.exit-code`);
  }
  const calls = { package: [], transition: [], checks: [], legs: [], restored: 0, measured: 0 };
  const report = {
    schema_version: 'vsix_inventory_transition.v1', receipt_kind: 'vsix_inventory_transition',
    candidate_sha: sourceSha, platform: 'linux', architecture: 'x64',
    state: options.policy === 'instrument' ? 'not_proven' : options.policy ? 'transition_required' : 'no_change',
    passed: !options.policy, package_policy_class: options.policy === 'instrument' ? 'not_proven' : options.policy || 'pass',
    behavior_safe: !['structural', 'instrument'].includes(options.policy),
    policy_violations: options.policy ? ['fixture policy failure'] : [], declaration_violations: [],
    measured_package: { archive_sha256: vsixSha },
  };
  const memoryFs = {
    existsSync: (file) => files.has(file),
    readFileSync(file, encoding) {
      assert.ok(files.has(file), `Missing fixture file: ${file}`);
      return encoding ? files.get(file).toString(encoding) : files.get(file);
    },
    writeFileSync(file, value, writeOptions) {
      if (writeOptions?.flag === 'wx') assert.equal(files.has(file), false, `Refused overwrite: ${file}`);
      files.set(file, Buffer.from(value));
    },
  };
  const local = {
    inventoryTransitionArgs: localSmoke.inventoryTransitionArgs,
    interpretTransitionResult: localSmoke.interpretTransitionResult,
    shouldRunBehavioralSmoke: localSmoke.shouldRunBehavioralSmoke,
    constructCandidateArtifactManifest,
    stageServerForPackage(server, extension, dap) {
      assert.equal(server, `${env.SOURCE_SMOKE_PACKAGE_DIR}/perllsp`);
      assert.equal(dap, `${env.SOURCE_SMOKE_PACKAGE_DIR}/perl-dap`);
      assert.equal(extension, `${root}/vscode-extension`);
      return () => { calls.restored += 1; };
    },
    runPublishedSmoke(legEnv) {
      calls.legs.push(legEnv);
      if (options.changeBetweenLegs) files.set(env.SOURCE_SMOKE_VSIX, Buffer.from('changed VSIX'));
      return { phase: 'run', result: { status: options.legFailure ? 1 : 0 } };
    },
  };
  const spawnSync = (command, args, spawnOptions) => {
    if (command === 'npm') {
      calls.package.push({ args, env: spawnOptions.env });
      files.set(env.SOURCE_SMOKE_VSIX, vsixBytes);
      return { status: options.packageFailure ? 1 : 0 };
    }
    if (args[0].endsWith('check-vsix-inventory-transition.js')) {
      calls.transition.push({ args, env: spawnOptions.env });
      return { status: options.policy === 'instrument' ? 2 : options.policy ? 1 : 0, stdout: JSON.stringify(report) };
    }
    calls.checks.push(args);
    return { status: options.memberFailure ? 1 : 0 };
  };
  const fakeProcess = { env, platform: 'linux', arch: 'x64', execPath: process.execPath, exitCode: 0, stdout: { write() {} } };
  const errors = [];
  const context = {
    process: fakeProcess, Buffer, console: { error: (error) => errors.push(String(error)) },
    require(name) {
      if (name === 'node:fs') return memoryFs;
      if (name === 'node:path') return path;
      if (name === 'node:crypto') return crypto;
      if (name === 'node:child_process') return { spawnSync };
      if (name.endsWith('/run-local-vsix-smoke.js')) return local;
      if (name.endsWith('/package-vsix.js')) return { validateProjectionManifest() {} };
      if (name.endsWith('/check-vsix-inventory-transition.js')) return {
        async collectArchiveInventory() {
          calls.measured += 1;
          return { archive_sha256: options.changedAfterPolicy ? 'd'.repeat(64) : vsixSha, inventory: { observed: true } };
        },
        canonicalJson: (value) => JSON.stringify(value), semanticInventorySha256: () => inventorySha,
      };
      throw new Error(`Unexpected workflow dependency: ${name}`);
    },
  };
  try {
    await vm.runInNewContext(manualNodeSource(name), context, { timeout: 1000 });
  } catch (error) {
    errors.push(String(error));
    fakeProcess.exitCode = 1;
  }
  return { env, work, files, calls, errors, exitCode: fakeProcess.exitCode, vsixSha };
}

void test('manual Linux diagnostic preserves PR routing and uses genuine release inputs', () => {
  const source = readWorkflow('vscode-current-source-linux-smoke.yml');
  assert.match(source, /name: \$\{\{ github\.event_name == 'workflow_dispatch' && 'Manual Linux candidate pair \(stable\)' \|\| format\('Current-source Linux smoke \(\{0\}\)', matrix\.vscode_version\) \}\}/);
  assert.match(source, /fromJSON\(github\.event_name == 'workflow_dispatch' && '\["stable"\]' \|\| '\["1\.125\.0", "stable"\]'\)/);
  assert.match(currentSourceStep('Run exact current-source smoke under Xvfb'), /if: github\.event_name != 'workflow_dispatch'/);
  const prepare = currentSourceStep('Prepare manual release build identity');
  assert.match(prepare, /if: github\.event_name == 'workflow_dispatch'/);
  assert.match(prepare, /generate_release_topology\.py[\s\S]*--schema-version 1/);
  assert.match(prepare, /release_build_identity\.py prepare/);
  assert.doesNotMatch(prepare, /--github-env/);
  const build = currentSourceStep('Build current Rust server');
  assert.match(build, /release_build_identity\.py build/);
  assert.match(build, /CARGO_TARGET_DIR="\$GITHUB_WORKSPACE\/target"/);
  assert.match(build, /cargo build -p perllsp --bin perllsp -p perl-dap --bin perl-dap --release --locked/);
  assert.match(currentSourceStep('Prepare manual release-shaped archive'), /release_package_evidence\.py/);
  const payload = currentSourceStep('Prepare canonical manual v1 payload');
  assert.match(payload, /prepare_vsix_prebuilt_payload\.py/);
  assert.match(payload, /--inventory-sha256 "\$\(cat "\$SOURCE_SMOKE_WORK\/semantic-inventory.sha256"\)"/);
  assert.doesNotMatch(source, /continue-on-error: true|--update-baseline|git push/);
});

void test('manual Linux host resolves a concrete official version before native work', () => {
  const source = readWorkflow('vscode-current-source-linux-smoke.yml');
  const host = currentSourceStep('Resolve official manual editor host');
  assert.match(host, /https:\/\/update\.code\.visualstudio\.com\/api\/update\/linux-x64\/stable\/latest/);
  assert.match(host, /downloadAndUnzipVSCode\(/);
  assert.match(host, /version: metadata\.name/);
  assert.match(host, /product\.commit !== metadata\.version/);
  assert.ok(source.indexOf('- name: Resolve official manual editor host') < source.indexOf('- name: Build current Rust server'));
});

void test('manual packaging retains one measured VSIX and the real accepted-base decision', async () => {
  const result = await executeManualNode('Package one manual VSIX and measure its inventory');
  assert.equal(result.exitCode, 0, result.errors.join('\n'));
  assert.equal(result.calls.package.length, 1);
  assert.equal(result.calls.measured, 1);
  assert.equal(result.calls.restored, 1);
  assert.equal(result.calls.package[0].args.at(-1), result.env.SOURCE_SMOKE_VSIX);
  assert.ok(result.calls.transition[0].args.includes(result.env.SOURCE_SMOKE_BASE_SHA));
  assert.equal(result.files.get(`${result.work}/vsix.sha256`).toString().trim(), result.vsixSha);
  assert.equal(result.files.get(`${result.work}/inventory-transition.exit-code`).toString().trim(), '0');
  assert.equal(result.calls.package[0].env.PERL_LSP_RELEASE_TOPOLOGY, undefined);
});

void test('manual behavior-safe inventory failure remains terminally nonzero after both legs', async () => {
  const packed = await executeManualNode('Package one manual VSIX and measure its inventory', { policy: 'size_only' });
  assert.equal(packed.exitCode, 0, packed.errors.join('\n'));
  assert.equal(packed.files.get(`${packed.work}/inventory-transition.exit-code`).toString().trim(), '1');
  const installed = await executeManualNode('Run manual candidate formatting pair under Xvfb', { inventoryExit: 1 });
  assert.equal(installed.calls.legs.length, 2, installed.errors.join('\n'));
  assert.equal(installed.exitCode, 1);
});

for (const policy of ['structural', 'instrument']) {
  void test(`manual ${policy} inventory result blocks artifact consumption`, async () => {
    const result = await executeManualNode('Package one manual VSIX and measure its inventory', { policy });
    assert.notEqual(result.exitCode, 0);
    assert.equal(result.calls.measured, 0);
    assert.equal(result.calls.restored, 1);
    assert.equal(result.files.has(`${result.work}/inventory-transition.exit-code`), false);
  });
}

void test('manual inventory rejects a VSIX changed after the policy observation', async () => {
  const result = await executeManualNode('Package one manual VSIX and measure its inventory', { changedAfterPolicy: true });
  assert.notEqual(result.exitCode, 0);
  assert.equal(result.calls.restored, 1);
  assert.equal(result.files.has(`${result.work}/vsix.sha256`), false);
});

void test('manual pair supplies v1 sidecars and one VSIX to two fresh existing runner legs', async () => {
  const result = await executeManualNode('Run manual candidate formatting pair under Xvfb');
  assert.equal(result.exitCode, 0, result.errors.join('\n'));
  assert.equal(result.calls.checks.length, 3);
  assert.deepEqual(result.calls.legs.map((env) => env.PERL_LSP_PACKAGED_FORMATTING_LEG), ['default', 'disabled']);
  for (const env of result.calls.legs) {
    assert.equal(env.PERL_LSP_PUBLISHED_VSIX_PATH, result.env.SOURCE_SMOKE_VSIX);
    assert.equal(env.PERL_LSP_CURRENT_SOURCE_SHA, result.env.PERL_LSP_SMOKE_SUBJECT_SHA);
    assert.equal(env.PERL_LSP_CANDIDATE_PAYLOAD_MANIFEST, `${result.env.SOURCE_SMOKE_PAYLOAD}/vsix-candidate-payload.json`);
    assert.equal(env.PERL_LSP_VSIX_PROJECTION_INPUT, result.env.SOURCE_SMOKE_PROJECTION);
    assert.equal(env.PERL_LSP_PACKAGED_DAP_BREAKPOINT, '1');
    assert.equal(env.PERL_LSP_VSCODE_VERSION, '1.148.0');
    for (const forbidden of ['PERL_LSP_RELEASE_TOPOLOGY', 'PERL_LSP_FIRST_HOUR_SERVER_PATH', 'PERL_LSP_SMOKE_USER_DATA_DIR', 'PERL_LSP_TEST_EXPLORER_SMOKE']) {
      assert.equal(env[forbidden], undefined, forbidden);
    }
    const envelope = JSON.parse(env.PERL_LSP_CANDIDATE_ARTIFACT_MANIFEST);
    assert.equal(envelope.frozen_product_sha, result.env.PERL_LSP_SMOKE_SUBJECT_SHA);
    assert.equal(envelope.vsix_sha256, result.vsixSha);
  }
});

void test('manual member failure prevents either installed leg', async () => {
  const result = await executeManualNode('Run manual candidate formatting pair under Xvfb', { memberFailure: true });
  assert.notEqual(result.exitCode, 0);
  assert.equal(result.calls.checks.length, 1, 'The actual member checker must be reached before rejection');
  assert.equal(result.calls.legs.length, 0);
});

void test('manual pair refuses a VSIX changed between legs', async () => {
  const result = await executeManualNode('Run manual candidate formatting pair under Xvfb', { changeBetweenLegs: true });
  assert.notEqual(result.exitCode, 0);
  assert.equal(result.calls.legs.length, 1);
});

void test('extension workflows use the repository-owned setup action', () => {
  for (const name of extensionWorkflows) {
    const source = readWorkflow(name);
    assert.match(source, /uses: \.\/\.github\/actions\/setup-vscode-toolchain/);
    assert.doesNotMatch(source, /actions\/setup-node@/);
    assert.doesNotMatch(source, /npm install --global npm@/);
    assert.doesNotMatch(source, /npm install -g (?:@vscode\/vsce|ovsx)/);
    assert.doesNotMatch(source, /npx ovsx/);
  }
});

void test('the setup action verifies the authority before npm ci', () => {
  const source = fs.readFileSync(
    path.join(repositoryRoot, '.github', 'actions', 'setup-vscode-toolchain', 'action.yml'),
    'utf8',
  );
  const verifyIndex = source.indexOf('run: npm run doctor');
  const installIndex = source.indexOf('run: npm ci');
  assert.notEqual(verifyIndex, -1);
  assert.notEqual(installIndex, -1);
  assert.ok(verifyIndex < installIndex);
  assert.match(source, /node-version: ['"]26\.5\.0['"]/);
  assert.match(source, /npm install --global npm@11\.18\.0/);
  const installStepStart = source.lastIndexOf('- name:', installIndex);
  const installStepEnd = source.indexOf('\n    - name:', installIndex + 1);
  const installStep = source.slice(
    installStepStart,
    installStepEnd === -1 ? source.length : installStepEnd,
  );
  assert.match(installStep, /\n      if: inputs\.install-dependencies == ['"]true['"]/);
  const doctorIndex = source.indexOf('run: npm run doctor');
  assert.notEqual(doctorIndex, -1);
  const doctorStepStart = source.lastIndexOf('- name:', doctorIndex);
  const doctorStepEnd = source.indexOf('\n    - name:', doctorIndex + 1);
  const doctorStep = source.slice(
    doctorStepStart,
    doctorStepEnd === -1 ? source.length : doctorStepEnd,
  );
  assert.doesNotMatch(doctorStep, /\n      if:/);
  const inputs = source.slice(0, source.indexOf('\nruns:'));
  assert.match(inputs, /install-dependencies:[\s\S]*default: ['"]true['"]/);
});

void test('the prebuilt payload adapter installs locked dependencies for mapped packaging tests', () => {
  const source = readWorkflow('vscode-prebuilt-payload-adapter.yml');
  assert.match(source, /uses: \.\/\.github\/actions\/setup-vscode-toolchain/);
  assert.match(source, /install-dependencies: ['"]true['"]/);
  assert.doesNotMatch(source, /actions\/setup-node@/);
  assert.match(source, /python3 -m unittest scripts\.test_prepare_vsix_prebuilt_payload -v/);
  assert.match(source, /node --test scripts\/check-vsix-prebuilt-payload\.test\.js/);
});

void test('current-source smoke does not reinstall dependencies after setup', () => {
  const source = readWorkflow('vscode-current-source-linux-smoke.yml');
  assert.doesNotMatch(source, /name: Install extension dependencies/);
  assert.doesNotMatch(source, /\bnpm\s+(?:ci|install)\b/);
});

void test('current-source Linux smoke runs when the DAP crate changes', () => {
  const source = readWorkflow('vscode-current-source-linux-smoke.yml');
  assert.match(source, /^      - 'crates\/perl-dap\/\*\*'$/m);
});

void test('Linux first-hour byte leaf uses one standalone stable leg and retains its receipts', () => {
  const source = readWorkflow('vscode-current-source-linux-smoke.yml');
  assert.match(source, /branches: \[main, master, codex\/6056-installed-identity\]/);
  const start = source.indexOf('- name: Run installed first-hour byte leaf under Xvfb');
  const end = source.indexOf('- name: Record exact-subject scheduling result', start);
  assert.ok(start > 0 && end > start);
  const step = source.slice(start, end);
  assert.match(step, /matrix\.vscode_version == 'stable'/);
  assert.match(step, /steps\.build\.outcome == 'success'/);
  assert.match(step, /PERL_LSP_FIRST_HOUR_SERVER_PATH: \$\{\{ steps\.build\.outputs\.server_path \}\}/);
  assert.match(step, /PERL_LSP_DAP_PATH: \$\{\{ steps\.build\.outputs\.dap_path \}\}/);
  const build = currentSourceStep('Build current Rust server');
  assert.match(build, /server_path=\$CARGO_TARGET_DIR\/release\/perllsp/);
  assert.match(build, /dap_path=\$CARGO_TARGET_DIR\/release\/perl-dap/);
  assert.match(step, /PERL_LSP_SERVER_SOURCE_SHA: \$\{\{ env\.PERL_LSP_SMOKE_SUBJECT_SHA \}\}/);
  assert.match(
    step,
    /PERL_LSP_SMOKE_RECEIPTS_DIR:.*\/target\/receipts\/vscode-smoke\/installed-first-hour-stable/,
  );
  assert.match(step, /run: xvfb-run -a npm run test:published:local/);
  assert.doesNotMatch(
    step,
    /PERL_LSP_(?:CANDIDATE_ID|ARTIFACT_SET_ID|CANDIDATE_ARTIFACT_MANIFEST|CONSTRUCT_CANDIDATE_MANIFEST|TEST_EXPLORER_JOURNEY):/,
  );
  assert.match(source, /path: target\/receipts\/vscode-smoke\/\*\*/);
});

void test('installed current-source smoke keeps E2E tuning but enables normal diagnostics', () => {
  const source = readWorkflow('vscode-current-source-linux-smoke.yml');
  const smokeIndex = source.indexOf('- name: Run exact current-source smoke under Xvfb');
  assert.notEqual(smokeIndex, -1);
  const nextStepIndex = source.slice(smokeIndex + 1).search(/\r?\n\s+- name:/);
  const smokeStep = source.slice(
    smokeIndex,
    nextStepIndex === -1 ? source.length : smokeIndex + 1 + nextStepIndex,
  );
  assert.match(smokeStep, /^          PERL_LSP_E2E: '1'\r?$/m);
  assert.match(smokeStep, /^          PERL_LSP_DIAGNOSTIC_MODE: normal\r?$/m);
  assert.match(smokeStep, /run: xvfb-run -a npm run test:published:local/);
});

void test('current-source Linux smoke enables the candidate-bound Test Explorer leg', () => {
  const source = readWorkflow('vscode-current-source-linux-smoke.yml');
  const smokeIndex = source.indexOf('- name: Run exact current-source smoke under Xvfb');
  assert.notEqual(smokeIndex, -1);
  const nextStepIndex = source.slice(smokeIndex + 1).search(/\r?\n\s+- name:/);
  const smokeStep = source.slice(
    smokeIndex,
    nextStepIndex === -1 ? source.length : smokeIndex + 1 + nextStepIndex,
  );
  assert.match(smokeStep, /PERL_LSP_TEST_EXPLORER_JOURNEY: '1'/);
  assert.match(smokeStep, /PERL_LSP_CONSTRUCT_CANDIDATE_MANIFEST: '1'/);
  assert.match(
    smokeStep,
    /PERL_LSP_CURRENT_SOURCE_SHA: \$\{\{ env\.PERL_LSP_SMOKE_SUBJECT_SHA \}\}/,
  );
  assert.match(
    smokeStep,
    /PERL_LSP_CANDIDATE_ID: current-source-\$\{\{ env\.PERL_LSP_SMOKE_SUBJECT_SHA \}\}/,
  );
  assert.match(
    smokeStep,
    /PERL_LSP_ARTIFACT_SET_ID: current-source-linux-\$\{\{ matrix\.vscode_version \}\}-\$\{\{ github\.run_id \}\}-\$\{\{ github\.run_attempt \}\}/,
  );
  const subjectSha = 'a'.repeat(40);
  const workflowValue = (name) => {
    const match = smokeStep.match(new RegExp(`^\\s+${name}: (.+)$`, 'm'));
    const value = match?.[1];
    assert.ok(value, `${name} must be present in the smoke environment`);
    return value.trim().replace(/^['"]|['"]$/g, '');
  };
  const resolveWorkflowValue = (value, runAttempt) =>
    value
      .replaceAll('${{ env.PERL_LSP_SMOKE_SUBJECT_SHA }}', subjectSha)
      .replaceAll('${{ matrix.vscode_version }}', '1.125.0')
      .replaceAll('${{ github.run_id }}', '123')
      .replaceAll('${{ github.run_attempt }}', runAttempt);
  const manifestForAttempt = (runAttempt) => {
    const smokeEnv = Object.fromEntries(
      [
        'PERL_LSP_CONSTRUCT_CANDIDATE_MANIFEST',
        'PERL_LSP_CANDIDATE_ID',
        'PERL_LSP_ARTIFACT_SET_ID',
        'PERL_LSP_CURRENT_SOURCE_SHA',
      ].map((name) => [name, resolveWorkflowValue(workflowValue(name), runAttempt)]),
    );
    return JSON.parse(
      String(
        constructCandidateArtifactManifest(
          smokeEnv,
          subjectSha,
          'linux',
          'b'.repeat(64),
          'c'.repeat(64),
        ),
      ),
    );
  };
  const manifest = manifestForAttempt('1');
  const rerunManifest = manifestForAttempt('2');
  assert.equal(manifest.candidate_id, `current-source-${subjectSha}`);
  assert.equal(manifest.frozen_product_sha, subjectSha);
  assert.equal(manifest.artifact_set_id, 'current-source-linux-1.125.0-123-1');
  assert.equal(rerunManifest.artifact_set_id, 'current-source-linux-1.125.0-123-2');
  assert.notEqual(manifest.artifact_set_id, rerunManifest.artifact_set_id);
  const missingSourceEnv = Object.fromEntries(
    [
      'PERL_LSP_CONSTRUCT_CANDIDATE_MANIFEST',
      'PERL_LSP_CANDIDATE_ID',
      'PERL_LSP_ARTIFACT_SET_ID',
      'PERL_LSP_CURRENT_SOURCE_SHA',
    ].map((name) => [name, resolveWorkflowValue(workflowValue(name), '1')]),
  );
  delete missingSourceEnv.PERL_LSP_CURRENT_SOURCE_SHA;
  assert.throws(
    () =>
      constructCandidateArtifactManifest(
        missingSourceEnv,
        subjectSha,
        'linux',
        'b'.repeat(64),
        'c'.repeat(64),
      ),
    /missing frozenProductSha/,
  );
  assert.match(smokeStep, /run: xvfb-run -a npm run test:published:local/);
  assert.match(
    smokeStep,
    /^[ \t]*PERL_LSP_FIRST_HOUR_SERVER_PATH:[ \t]*\$\{\{ runner\.temp \}\}\/perl-lsp-current-source-target\/release\/perllsp[ \t]*\r?$/m,
  );
  assert.match(
    smokeStep,
    /^[ \t]*PERL_LSP_SERVER_SOURCE_SHA:[ \t]*\$\{\{ env\.PERL_LSP_SMOKE_SUBJECT_SHA \}\}[ \t]*\r?$/m,
  );
  assert.match(source, /same staged VSIX\/server/);
});

void test('current-source inventory uses PR merge-base while manual runs keep accepted base', () => {
  const source = readWorkflow('vscode-current-source-linux-smoke.yml');
  assert.match(
    source,
    /^          PERL_LSP_PACKAGE_BASE_MODE: \$\{\{ github\.event_name == 'pull_request' && 'pull_request' \|\| 'accepted' \}\}$/m,
  );
  assert.match(
    source,
    /^          PERL_LSP_PACKAGE_PR_BASE_SHA: \$\{\{ github\.event_name == 'pull_request' && github\.event\.pull_request\.base\.sha \|\| '' \}\}$/m,
  );
  assert.match(
    source,
    /^          PERL_LSP_PACKAGE_BASE_SHA: \$\{\{ github\.event_name == 'workflow_dispatch' && inputs\.accepted_base_sha \|\| '' \}\}$/m,
  );
  assert.doesNotMatch(
    source,
    /PERL_LSP_PACKAGE_BASE_SHA: \$\{\{ github\.event_name == 'pull_request' && github\.event\.pull_request\.base\.sha/,
  );
});

void test('publisher workflow invokes both CLIs offline through npm exec', () => {
  const source = readWorkflow('publish-extension.yml');
  assert.match(source, /npm exec --offline --no -- @vscode\/vsce publish/);
  assert.match(source, /npm exec --offline --no -- ovsx publish/);
  assert.doesNotMatch(source, /^\s+run: (?:vsce|ovsx) publish/m);
  assert.doesNotMatch(source, /^\s+run: ovsx --version/m);
});

void test('managed Windows smoke packages and runs the current Test Explorer VSIX', () => {
  const source = readWorkflow('vscode-managed-binary-smoke.yml');
  const packageIndex = source.indexOf(
    '- name: Package current extension for Windows published smoke',
  );
  const explorerIndex = source.indexOf(
    '- name: Run current extension Test Explorer smoke (Windows)',
  );
  assert.notEqual(packageIndex, -1);
  assert.notEqual(explorerIndex, -1);
  assert.ok(packageIndex < explorerIndex);
  const nextStepIndex = (index) => {
    const offset = source.slice(index + 1).search(/\r?\n\s+- name:/);
    return offset === -1 ? -1 : index + 1 + offset;
  };
  const packageNextStepIndex = nextStepIndex(packageIndex);
  const explorerNextStepIndex = nextStepIndex(explorerIndex);
  const packageStep = source.slice(
    packageIndex,
    packageNextStepIndex === -1 ? source.length : packageNextStepIndex,
  );
  const explorerStep = source.slice(
    explorerIndex,
    explorerNextStepIndex === -1 ? source.length : explorerNextStepIndex,
  );
  assert.match(packageStep, /if: runner\.os == 'Windows'/);
  assert.match(packageStep, /run: npm run package/);
  assert.match(explorerStep, /if: runner\.os == 'Windows'/);
  assert.match(explorerStep, /GITHUB_TOKEN: \$\{\{ github\.token \}\}/);
  assert.match(explorerStep, /PERL_LSP_PUBLISHED_EXTENSION_SOURCE: vsix/);
  assert.match(explorerStep, /PERL_LSP_TEST_EXPLORER_SMOKE: '1'/);
  assert.match(explorerStep, /\$vsix\.Count -ne 1/);
  assert.match(explorerStep, /\$env:PERL_LSP_PUBLISHED_VSIX_PATH = \$vsix\[0\]\.FullName/);
  assert.match(explorerStep, /npm run test:published/);
  const vsixSelection = explorerStep.indexOf('$vsix = @(');
  const vsixAssignment = explorerStep.indexOf('$env:PERL_LSP_PUBLISHED_VSIX_PATH =');
  const publishedTest = explorerStep.indexOf('npm run test:published');
  assert.notEqual(vsixSelection, -1, 'the published VSIX must be enumerated');
  assert.notEqual(vsixAssignment, -1, 'the selected VSIX path must be assigned');
  assert.notEqual(publishedTest, -1, 'the published Test Explorer command must be present');
  assert.ok(
    vsixSelection < vsixAssignment,
    'the published VSIX must be selected before binding its path',
  );
  assert.ok(
    vsixAssignment < publishedTest,
    'the selected VSIX path must be bound before the published test',
  );
});

void test('Windows first-hour byte leaf builds both release binaries at the exact PR head', () => {
  const source = readWorkflow('vscode-installed-first-hour-windows.yml');
  assert.match(source, /branches: \[main, master, codex\/6056-installed-identity\]/);
  const job = source.slice(source.indexOf('  installed-first-hour-windows:'));
  for (const trigger of [
    'vscode-extension/**',
    'crates/perl-lsp*/**',
    'crates/perllsp/**',
    'crates/perl-dap/**',
    'Cargo.toml',
    'Cargo.lock',
    '.github/workflows/vscode-installed-first-hour-windows.yml',
  ]) {
    assert.ok(source.includes(`      - '${trigger}'`), `missing Windows leaf trigger ${trigger}`);
  }
  assert.doesNotMatch(source, /workflow_dispatch:/);
  assert.match(job, /runs-on: windows-latest/);
  assert.match(job, /ref: \$\{\{ github\.event\.pull_request\.head\.sha \}\}/);
  assert.match(
    job,
    /cargo build -p perllsp --bin perllsp -p perl-dap --bin perl-dap --release --locked/,
  );
  assert.match(job, /PERL_LSP_FIRST_HOUR_SERVER_PATH:.*\/release\/perllsp\.exe/);
  assert.match(job, /PERL_LSP_DAP_PATH:.*\/release\/perl-dap\.exe/);
  assert.match(
    job,
    /PERL_LSP_SERVER_SOURCE_SHA: \$\{\{ github\.event\.pull_request\.head\.sha \}\}/,
  );
  assert.match(
    job,
    /PERL_LSP_SMOKE_RECEIPTS_DIR:.*\/target\/receipts\/vscode-smoke\/installed-first-hour-windows/,
  );
  assert.match(job, /run: npm run test:published:local/);
  assert.doesNotMatch(
    job,
    /PERL_LSP_(?:CANDIDATE_ID|ARTIFACT_SET_ID|CANDIDATE_ARTIFACT_MANIFEST|CONSTRUCT_CANDIDATE_MANIFEST|TEST_EXPLORER_JOURNEY):/,
  );
  assert.match(job, /if-no-files-found: warn/);
});

void test('managed-binary smoke proves TypeScript authority before compilation on every OS', () => {
  const source = readWorkflow('vscode-managed-binary-smoke.yml');
  const setupIndex = source.indexOf('- name: Setup VS Code toolchain');
  const shimTestIndex = source.indexOf('- name: Test TypeScript authority shim parsing');
  const authorityIndex = source.indexOf('- name: Verify TypeScript 7 compiler authority');
  const compileIndex = source.indexOf('- name: Compile extension');
  const integrationIndex = source.indexOf('- name: Run extension-host smoke');

  for (const [label, index] of [
    ['toolchain setup', setupIndex],
    ['shim parser tests', shimTestIndex],
    ['TypeScript authority', authorityIndex],
    ['compile', compileIndex],
    ['integration smoke', integrationIndex],
  ]) {
    assert.notEqual(index, -1, `${label} step is missing`);
  }

  assert.ok(setupIndex < shimTestIndex, 'shim tests require the installed repository toolchain');
  assert.ok(
    shimTestIndex < authorityIndex,
    'shim parser tests must precede the real authority probe',
  );
  assert.ok(setupIndex < authorityIndex, 'authority must run after repository toolchain setup');
  assert.ok(authorityIndex < compileIndex, 'authority must run before compilation');
  assert.ok(authorityIndex < integrationIndex, 'authority must run before integration smoke');
  assert.match(
    source,
    /os:\s*\[windows-latest,\s*ubuntu-latest,\s*macos-latest\]/,
    'the shared authority step must cover Windows, Ubuntu, and macOS',
  );
  assert.equal(
    (
      source.match(
        /run: node --test scripts\/check-typescript-authority-windows-shim\.test\.js/g,
      ) ?? []
    ).length,
    1,
    'the shared matrix job should run the shim parser fixtures exactly once',
  );
  assert.equal(
    (source.match(/run: npm run typecheck:authority/g) ?? []).length,
    1,
    'the shared matrix job should invoke authority exactly once',
  );
  assert.doesNotMatch(
    source,
    /run: npm run typecheck:all/,
    'the hosted OS matrix should prove executable identity without tripling all-config proof',
  );
});
