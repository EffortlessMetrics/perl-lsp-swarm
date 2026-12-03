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
  const inventory = path.join(repositoryRoot, '.ci/editor-clients/group-paths/vscode-current-source-linux-smoke.paths');
  assert.ok(fs.readFileSync(inventory, 'utf8').split(/\r?\n/).includes('crates/perl-dap/**'));
});

void test('Linux first-hour byte leaf uses one standalone stable leg and retains its receipts', () => {
  const source = readWorkflow('vscode-current-source-linux-smoke.yml');
  assert.match(source, /^  workflow_call: \{\}$/m);
  assert.match(source, /^  workflow_dispatch:/m);
  assert.doesNotMatch(source, /^  pull_request:/m);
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

void test(
  'Linux smoke consumes the native event pair and records the tested subject',
  {
    skip: process.platform !== 'linux',
  },
  (t) => {
    const { execFileSync, spawnSync } = require('node:child_process');
    const { load } = require('js-yaml');
    const { inventoryTransitionArgs } = require('./run-local-vsix-smoke');
    const dir = fs.mkdtempSync(path.join(require('node:os').tmpdir(), 'linux-smoke-subject-'));
    t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
    const workflow = /** @type {any} */ (
      load(readWorkflow('vscode-current-source-linux-smoke.yml'))
    );
    const job = workflow.jobs['current-source-linux-smoke'];
    const steps = job.steps;
    const bind = steps.find((step) => step.id === 'subject');
    const verify = steps.find((step) => step.name === 'Verify merge group checkout');
    const checkout = steps.find((step) => step.name === 'Checkout');
    const scheduling = steps.find((step) => step.name === 'Record exact-subject scheduling result');
    assert.ok(
      steps.indexOf(bind) < steps.indexOf(checkout) &&
        steps.indexOf(checkout) < steps.indexOf(verify),
    );
    assert.ok(steps.indexOf(verify) < steps.findIndex((step) => step.id === 'build'));
    assert.equal(checkout.with.ref, '${{ env.PERL_LSP_SMOKE_SUBJECT_SHA }}');
    assert.equal(verify.if, "github.event_name == 'merge_group'");
    assert.equal(job.env.PERL_LSP_SMOKE_CONCURRENCY_GROUP, workflow.concurrency.group);
    assert.match(workflow.concurrency.group, /group-\{0\}', github\.event\.merge_group\.head_sha/);

    // Fixture Git must be independent of the invoking checkout, including inside a hook.
    const cleanEnv = Object.fromEntries(
      Object.entries(process.env).filter(([k]) => !k.startsWith('GIT_')),
    );
    const options = { cwd: dir, env: cleanEnv, encoding: /** @type {const} */ ('utf8') };
    const git = (...args) => execFileSync('git', args, options).trim();
    git('init', '-q', '-b', 'main');
    git('config', 'user.name', 'fixture');
    git('config', 'user.email', 'fixture@invalid');
    const commit = (message) => {
      git('commit', '-q', '--allow-empty', '-m', message);
      return git('rev-parse', 'HEAD');
    };
    const older = commit('older');
    git('update-ref', 'refs/remotes/origin/main', older);
    const base = commit('queue base');
    const group = commit('synthetic group');
    git('checkout', '-q', '-b', 'pr', older);
    const pr = commit('ordinary PR head');
    git('checkout', '-q', '--detach', group);
    const queueRef = `refs/heads/gh-readonly-queue/main/pr-42-${base}`;
    const payload = {
      pull_request: { number: 42, head: { sha: pr }, base: { sha: base } },
      merge_group: { head_sha: group, base_sha: base },
      inputs: { accepted_base_sha: older },
    };
    const envFile = path.join(dir, 'env');
    const outputFile = path.join(dir, 'outputs');
    const eventFile = path.join(dir, 'event.json');
    const readAssignments = (file) =>
      Object.fromEntries(
        fs
          .readFileSync(file, 'utf8')
          .trim()
          .split('\n')
          .map((line) => line.split('=')),
      );
    function select(eventName, event, githubSha, ref) {
      fs.writeFileSync(eventFile, JSON.stringify(event));
      fs.writeFileSync(envFile, '');
      fs.writeFileSync(outputFile, '');
      return spawnSync('python3', ['-c', bind.run], {
        ...options,
        env: {
          ...cleanEnv,
          GITHUB_EVENT_NAME: eventName,
          GITHUB_EVENT_PATH: eventFile,
          GITHUB_SHA: githubSha,
          GITHUB_REF: ref,
          GITHUB_ENV: envFile,
          GITHUB_OUTPUT: outputFile,
        },
      });
    }
    const resolveOutput = (expression, outputs) => {
      const match = /^\$\{\{ steps\.subject\.outputs\.(\w+) \}\}$/.exec(expression);
      assert.ok(match?.[1], `expected subject step output in ${expression}`);
      return outputs[match[1]] ?? '';
    };
    const verifyCheckout = (subject, outputs) =>
      spawnSync('bash', ['-e', '-c', verify.run], {
        ...options,
        env: {
          ...cleanEnv,
          PERL_LSP_SMOKE_SUBJECT_SHA: subject,
          GROUP_BASE_SHA: resolveOutput(verify.env.GROUP_BASE_SHA, outputs),
        },
      });

    for (const [event, ref, kind, head, eventBase, resolvedBase, operand] of [
      ['merge_group', queueRef, 'merge_group', group, base, base, '--base'],
      [
        'pull_request',
        'refs/pull/42/merge',
        'pull_request_head',
        pr,
        base,
        older,
        '--merge-base-with',
      ],
      [
        'workflow_dispatch',
        'refs/heads/diagnostic',
        'manual_dispatch_ref',
        base,
        older,
        older,
        '--base',
      ],
    ]) {
      const bound = select(event, payload, event === 'workflow_dispatch' ? base : group, ref);
      assert.equal(bound.status, 0, bound.stderr);
      const subject = readAssignments(envFile).PERL_LSP_SMOKE_SUBJECT_SHA;
      assert.equal(subject, head);
      const outputs = readAssignments(outputFile);
      git('checkout', '-q', '--detach', head);
      if (event === 'merge_group') assert.equal(verifyCheckout(subject, outputs).status, 0);
      const smokes = steps.filter(
        (step) => step.run === 'xvfb-run -a npm run test:published:local',
      );
      assert.equal(smokes.length, 2);
      for (const smoke of smokes) {
        const env = Object.fromEntries(
          Object.entries(smoke.env)
            .filter(([name]) => name.startsWith('PERL_LSP_PACKAGE_'))
            .map(([name, expression]) => [name, resolveOutput(expression, outputs)]),
        );
        const args = inventoryTransitionArgs(env, path.join(dir, 'absent.vsix'));
        assert.deepEqual(args.slice(-2), [operand, eventBase]);
        // The real CLI resolves the comparison before opening the intentionally absent archive.
        const receiptPath = path.join(dir, 'transition.json');
        const transition = spawnSync(process.execPath, [...args, '--receipt', receiptPath], {
          ...options,
          env: { ...cleanEnv, ...env, GIT_DIR: path.join(dir, '.git'), GIT_WORK_TREE: dir },
        });
        assert.equal(transition.status, 2, transition.stderr);
        const receipt = JSON.parse(fs.readFileSync(receiptPath, 'utf8'));
        assert.equal(receipt.candidate_sha, head);
        assert.equal(receipt.base_sha, resolvedBase);
        assert.match(receipt.reason, /absent\.vsix/);
      }
      execFileSync('bash', ['-e', '-c', scheduling.run], {
        ...options,
        env: {
          ...cleanEnv,
          PERL_LSP_SMOKE_TRIGGER: event,
          PERL_LSP_SMOKE_SUBJECT_SHA: subject,
          PERL_LSP_SMOKE_BASE_SHA: resolveOutput(scheduling.env.PERL_LSP_SMOKE_BASE_SHA, outputs),
          PERL_LSP_SMOKE_JOB_STATUS: 'success',
          PERL_LSP_SMOKE_REPOSITORY: 'test/repo',
          PERL_LSP_SMOKE_REF: ref,
          PERL_LSP_SMOKE_PR_NUMBER: event === 'pull_request' ? '42' : '',
          PERL_LSP_SMOKE_CONCURRENCY_GROUP: 'fixture',
          PERL_LSP_SMOKE_RUN_ID: '1',
          PERL_LSP_VSCODE_VERSION: 'stable',
        },
      });
      const receipt = JSON.parse(
        fs.readFileSync(
          path.join(dir, `target/receipts/vscode-smoke/scheduling-stable-${head}-1.json`),
          'utf8',
        ),
      );
      assert.deepEqual(receipt.subject, {
        kind,
        head_sha: head,
        ref,
        pull_request: event === 'pull_request' ? 42 : null,
        ...(event === 'merge_group' ? { base_sha: base } : {}),
      });
    }

    for (const invalid of [
      { base_sha: base },
      { head_sha: group },
      { head_sha: pr, base_sha: base },
      { head_sha: group, base_sha: older },
      { head_sha: 'main', base_sha: base },
    ]) {
      const rejected = select('merge_group', { ...payload, merge_group: invalid }, group, queueRef);
      assert.notEqual(rejected.status, 0);
      assert.equal(fs.readFileSync(envFile, 'utf8'), '');
      assert.equal(fs.readFileSync(outputFile, 'utf8'), '');
    }
    git('checkout', '-q', '--detach', group);
    assert.notEqual(verifyCheckout(group, { base_sha: 'f'.repeat(40) }).status, 0);
    assert.notEqual(verifyCheckout(group, { base_sha: pr }).status, 0);
    assert.notEqual(verifyCheckout(group, { base_sha: group }).status, 0);
    // This stale checkout still contains the declared base. Only the head check rejects it.
    git('checkout', '-q', '--detach', base);
    assert.notEqual(verifyCheckout(group, { base_sha: base }).status, 0);
  },
);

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

void test('Windows first-hour byte leaf builds and archives both proofs at the selected head', () => {
  const source = readWorkflow('vscode-installed-first-hour-windows.yml');
  assert.match(source, /^  workflow_call: \{\}$/m);
  assert.doesNotMatch(source, /^  pull_request:/m);
  const paths = fs.readFileSync(
    path.join(repositoryRoot, '.ci/editor-clients/group-paths/vscode-installed-first-hour-windows.paths'),
    'utf8',
  ).trimEnd().split(/\r?\n/);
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
    assert.ok(paths.includes(trigger), `missing Windows leaf group path ${trigger}`);
  }
  assert.doesNotMatch(source, /workflow_dispatch:/);
  assert.match(job, /runs-on: windows-latest/);
  assert.match(job, /ref: \$\{\{ steps\.subject\.outputs\.head \}\}/);
  assert.match(
    job,
    /cargo build -p perllsp --bin perllsp -p perl-dap --bin perl-dap --release --locked/,
  );
  assert.match(job, /PERL_LSP_FIRST_HOUR_SERVER_PATH:.*\/release\/perllsp\.exe/);
  assert.match(job, /PERL_LSP_DAP_PATH:.*\/release\/perl-dap\.exe/);
  assert.match(job, /PERL_LSP_SERVER_SOURCE_SHA: \$\{\{ steps\.subject\.outputs\.head \}\}/);
  assert.match(job, /PERL_LSP_PACKAGE_BASE_MODE: pull_request/);
  assert.match(job, /PERL_LSP_PACKAGE_PR_BASE_SHA: \$\{\{ steps\.subject\.outputs\.base \}\}/);
  assert.match(
    job,
    /name: vscode-installed-first-hour-windows-\$\{\{ steps\.subject\.outputs\.head \}\}/,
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
