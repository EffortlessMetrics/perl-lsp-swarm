const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const { test } = require('node:test');
const {
  requireFirstHourRoute,
  requireMultiRootReceipt,
  writeMultiRootFixture,
  runSmoke,
} = require('./run-workspace-capability-smoke');

void test('authors distinct folder-scoped include paths and same-named module definitions', () => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'two-root-fixture-'));
  try {
    const descriptor = writeMultiRootFixture(directory);
    assert.deepEqual(JSON.parse(fs.readFileSync(descriptor, 'utf8')).folders, [
      { path: 'workspace-a' },
      { path: 'workspace-b' },
    ]);
    for (const [root, includePath, line] of [
      ['workspace-a', 'inc-a', 3],
      ['workspace-b', 'inc-b', 5],
    ]) {
      const folder = path.join(directory, String(root));
      assert.deepEqual(
        JSON.parse(fs.readFileSync(path.join(folder, '.vscode/settings.json'), 'utf8')),
        { 'perl-lsp.includePaths': [includePath] },
      );
      assert.match(fs.readFileSync(path.join(folder, 'smoke.pl'), 'utf8'), /Foo::Util::marker\(\)/);
      const moduleLines = fs
        .readFileSync(path.join(folder, String(includePath), 'Foo/Util.pm'), 'utf8')
        .split('\n');
      assert.equal(moduleLines[Number(line)], `sub marker { return '${root}'; }`);
    }
  } finally {
    fs.rmSync(directory, { recursive: true, force: true });
  }
});

void test('refuses every inherited selector that can replace the first-hour observer', () => {
  assert.doesNotThrow(() => requireFirstHourRoute({ PERL_LSP_CURRENT_SOURCE_SMOKE: '1' }));
  for (const selector of [
    'PERL_LSP_CONSTRUCT_CANDIDATE_MANIFEST',
    'PERL_LSP_PACKAGED_BUNDLE_SMOKE',
    'PERL_LSP_ACTIVATION_FAILURE_SMOKE',
    'PERL_LSP_CRASH_RECOVERY_SMOKE',
    'PERL_LSP_HEALTH_CHECK_FAILURE_SMOKE',
    'PERL_LSP_HEALTH_CHECK_RECOVERY_SMOKE',
    'PERL_LSP_TEST_EXPLORER_SMOKE',
    'PERL_LSP_UPDATE_CLOSURE_SMOKE',
  ])
    assert.throws(() => requireFirstHourRoute({ [selector]: '1' }), new RegExp(selector));
  const result = spawnSync(
    process.execPath,
    [path.join(__dirname, 'run-workspace-capability-smoke.js')],
    {
      env: { ...process.env, PERL_LSP_CONSTRUCT_CANDIDATE_MANIFEST: '1' },
      encoding: 'utf8',
    },
  );
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /incompatible selector PERL_LSP_CONSTRUCT_CANDIDATE_MANIFEST/);
});

function completeReceipt() {
  return {
    outcome: 'completed',
    multi_root_definitions: {
      run_id: 'this-run',
      status: 'pass',
      observations: ['before_restart', 'after_restart'].flatMap((phase, index) =>
        ['workspace-a', 'workspace-b'].map((owner, root) => ({
          owner,
          phase,
          request_sequence: index * 2 + root + 1,
          status: 'pass',
          readiness_generation: 4 + index,
          response_generation: 4 + index,
        })),
      ),
    },
  };
}

void test('requires this invocation and all four distinct completed generation-bound observations', () => {
  requireMultiRootReceipt(completeReceipt(), 'this-run');
  assert.throws(() => requireMultiRootReceipt({ outcome: 'completed' }, 'this-run'), /missing/);
  assert.throws(() => requireMultiRootReceipt(completeReceipt(), 'another-run'), /stale/);
  for (const mutation of [
    'missing',
    'duplicate',
    'extra',
    'failed',
    'stale-generation',
    'stale-response',
  ]) {
    const receipt = completeReceipt();
    const rows = receipt.multi_root_definitions.observations;
    const third = rows[2];
    const fourth = rows[3];
    assert.ok(third && fourth);
    if (mutation === 'missing') rows.pop();
    if (mutation === 'duplicate') rows[3] = third;
    if (mutation === 'extra') rows.push(fourth);
    if (mutation === 'failed') fourth.status = 'failed';
    if (mutation === 'stale-generation') fourth.readiness_generation = 4;
    if (mutation === 'stale-response') fourth.response_generation = 4;
    assert.throws(() => requireMultiRootReceipt(receipt, 'this-run'), mutation);
  }
});

void test('real wrapper refuses exit zero without a fresh observer receipt and forwards its explicit claim', () => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'two-root-wrapper-'));
  const platform =
    process.platform === 'win32'
      ? 'windows'
      : process.platform === 'darwin'
        ? 'macos'
        : process.platform;
  const receiptFile = path.join(
    directory,
    'workspace-multi-root',
    platform,
    'first_hour_vscode_receipt.json',
  );
  const run = (child, extraEnv = {}) =>
    runSmoke(
      'workspace-multi-root',
      'fixture.code-workspace',
      'trusted',
      'multi-root',
      2,
      'disabled',
      'server-hash',
      {
        env: { PERL_LSP_SMOKE_RECEIPTS_DIR: directory, ...extraEnv },
        run: child,
      },
    );
  try {
    fs.mkdirSync(path.dirname(receiptFile), { recursive: true });
    fs.writeFileSync(receiptFile, JSON.stringify(completeReceipt()));
    assert.throws(() => run(() => ({ status: 0 })), /ENOENT/);
    assert.equal(
      fs.existsSync(receiptFile),
      false,
      'the previous receipt must be cleared before the child',
    );
    run((command, args, options) => {
      assert.match(command, /^npm(?:\.cmd)?$/);
      assert.deepEqual(args, ['run', 'test:published:local']);
      assert.equal(options.env.PERL_LSP_EXPECTED_WORKSPACE_MODE, 'multi-root');
      assert.equal(options.env.PERL_LSP_EXPECTED_FOLDER_COUNT, '2');
      const receipt = completeReceipt();
      receipt.multi_root_definitions.run_id = options.env.PERL_LSP_MULTI_ROOT_DEFINITION_OBSERVER;
      assert.ok(receipt.multi_root_definitions.run_id);
      fs.writeFileSync(receiptFile, JSON.stringify(receipt));
      return { status: 0 };
    });
    for (const name of ['PERL_LSP_E2E', 'PERL_LSP_EAGER_WORKSPACE_INDEXING']) {
      assert.throws(
        () => run(() => assert.fail('the child must not start'), { [name]: '1' }),
        new RegExp(`unset ${name}`),
      );
    }
    assert.throws(() => run(() => ({ status: 9 })), /exit 9; two-root definitions not proven/);
    assert.throws(
      () =>
        run((_command, _args, options) => {
          const receipt = completeReceipt();
          receipt.multi_root_definitions.run_id =
            options.env.PERL_LSP_MULTI_ROOT_DEFINITION_OBSERVER;
          fs.writeFileSync(receiptFile, JSON.stringify(receipt));
          return { status: 9 };
        }),
      /exit 9; the editor receipt reports two-root definitions passed/,
      'a passing observation must not hide a failed child',
    );
  } finally {
    fs.rmSync(directory, { recursive: true, force: true });
  }
});
