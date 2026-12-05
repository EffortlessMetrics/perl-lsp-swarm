'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { test } = require('node:test');
const { constructCandidateArtifactManifest } = require('./run-local-vsix-smoke.js');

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
  assert.match(source, /branches: \[master, codex\/6056-installed-identity\]/);
  const start = source.indexOf('- name: Run installed first-hour byte leaf under Xvfb');
  const end = source.indexOf('- name: Record exact-subject scheduling result', start);
  assert.ok(start > 0 && end > start);
  const step = source.slice(start, end);
  assert.match(step, /matrix\.vscode_version == 'stable'/);
  assert.match(step, /steps\.build\.outcome == 'success'/);
  assert.match(step, /PERL_LSP_FIRST_HOUR_SERVER_PATH:.*\/release\/perllsp/);
  assert.match(step, /PERL_LSP_DAP_PATH:.*\/release\/perl-dap/);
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

void test('current-source inventory binds the native protected base, PR merge-base or explicit manual base', () => {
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
    /^          PERL_LSP_PACKAGE_BASE_SHA: \$\{\{ github\.event_name == 'merge_group' && steps\.group_base\.outputs\.protected \|\| github\.event_name == 'workflow_dispatch' && inputs\.accepted_base_sha \|\| '' \}\}$/m,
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

void test('Windows first-hour byte leaf builds both release binaries at the group or PR head', () => {
  const source = readWorkflow('vscode-installed-first-hour-windows.yml');
  assert.match(source, /branches: \[master, codex\/6056-installed-identity\]/);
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
  const native = readWorkflow('native-pr-contracts.yml');
  assert.match(native, /uses: \.\/\.github\/workflows\/vscode-installed-first-hour-windows\.yml\s+with:\s+protected_main: \$\{\{ needs\.select\.outputs\.protected_main \}\}/);
  assert.ok(job.includes("PERL_LSP_PACKAGE_PR_BASE_SHA: ${{ inputs.protected_main || github.event.pull_request.base.sha }}"));
  assert.match(job, /runs-on: windows-latest/);
  assert.match(job, /ref: \$\{\{ github\.event\.merge_group\.head_sha \|\| github\.event\.pull_request\.head\.sha \}\}/);
  assert.match(
    job,
    /cargo build -p perllsp --bin perllsp -p perl-dap --bin perl-dap --release --locked/,
  );
  assert.match(job, /PERL_LSP_FIRST_HOUR_SERVER_PATH:.*\/release\/perllsp\.exe/);
  assert.match(job, /PERL_LSP_DAP_PATH:.*\/release\/perl-dap\.exe/);
  assert.match(
    job,
    /PERL_LSP_SERVER_SOURCE_SHA: \$\{\{ github\.event\.merge_group\.head_sha \|\| github\.event\.pull_request\.head\.sha \}\}/,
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

void test('every native editor host must publish its own same-attempt receipt', () => {
  const workflows = [
    ['vscode-managed-binary-smoke.yml', {
      'managed-binary-smoke': ['windows_latest', 'ubuntu_latest', 'macos_latest'],
      'perl5-alias-smoke': ['alias'],
    }],
    ['vscode-current-source-linux-smoke.yml', {
      'current-source-linux-smoke': ['1_125_0', 'stable'],
    }],
    ['sublime-real-host.yml', {
      'host-journey': ['ubuntu_latest', 'macos_latest', 'windows_latest'],
    }],
  ];
  for (const [workflow, jobs] of workflows) {
    const source = readWorkflow(workflow);
    const call = source.split('  workflow_call:\n')[1].split(/^  [a-z_]+:/m)[0];
    assert.ok(call.includes("github.event_name == 'merge_group'"));
    const members = Object.entries(jobs).flatMap(([job, cells]) => cells.map(cell => {
      const key = 'cell_' + cell;
      assert.ok(source.includes(`      ${key}: ${'${{ steps.editor_group.outputs.'}${key} }}`));
      return `jobs.${job}.outputs.${key}`;
    }));
    assert.ok(call.includes(`${members[0]} == format('{0}:{1}:{2}:{3}', github.event.merge_group.base_sha, github.sha, github.run_id, github.run_attempt)`));
    for (const member of members.slice(1)) {
      assert.ok(call.includes(`${member} == ${members[0]}`), member);
    }
    assert.ok(call.includes(`&& ${members[0]} || '' }}`));
    assert.equal(source.match(/id: editor_group\n        if: success\(\) && github.event_name == 'merge_group'/g)?.length, Object.keys(jobs).length);
  }
});
