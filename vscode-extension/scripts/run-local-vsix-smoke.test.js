const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { test, after } = require('node:test');
require('./run-workspace-capability-smoke.cases');
const {
  activationFailureLegEnv,
  bundleTargetForPlatform,
  candidateManifestConstructionRequested,
  constructCandidateArtifactManifest,
  composeActivationRecoveryReceipt,
  composeCheckSummary,
  composeCrashRecoveryReceipt,
  computeOverallStatus,
  concludeRun,
  crashRecoveryLegEnv,
  finalizeSmokeRun,
  hasCandidateIdentity,
  interpretBehavioralSmokeExit,
  inventoryTransitionArgs,
  interpretTestExplorerExit,
  validateTestExplorerReceipt,
  runPublishedSmoke,
  runTestExplorerJourneyStage,
  testExplorerSmokeEnv,
  interpretTransitionResult,
  publishCheckSummary,
  writeProjectionLine,
  shouldRunBehavioralSmoke,
  shouldRunCrashRecoveryJourney,
  stageServerForPackage,
  validateActivationRecoveryChildReceipts,
  validateChildSmokeReceipt,
  observeSmokeArtifact,
  validateVerifiedCandidateReceipt,
  observedVscodeVersion,
  validateCrashRecoveryChildReceipts,
  writeJsonAtomic,
} = require('./run-local-vsix-smoke');
const {
  INSTALLED_JOURNEYS,
  installedJourneyEnv,
  requestedInstalledJourneys,
  runInstalledJourneys,
} = require('./installed-journeys');

void test('preserves source-bound and ordinary child VS Code runtime identity', () => {
  assert.equal(
    observedVscodeVersion({ ok: true, source_receipt: { vscode_version: '1.125.0' } }, true),
    '1.125.0',
  );
  assert.equal(
    observedVscodeVersion(
      { ok: true, receipt: { environment: { vscode_version: '1.124.2' } } },
      false,
    ),
    '1.124.2',
  );
});

void test('verified packaged child receipt binds candidate and both observed artifacts', () => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-verified-child-'));
  const receiptFile = path.join(directory, 'verified_child_receipt.json');
  const sourceReceiptFile = path.join(directory, 'packaged_bundle_journey_receipt.json');
  fs.writeFileSync(
    sourceReceiptFile,
    JSON.stringify({
      repository_sha: 'a'.repeat(40),
      artifact_hashes: {
        vsix_sha256: 'b'.repeat(64),
        bundled_server_sha256: 'c'.repeat(64),
      },
      vscode_version: '1.125.0',
      outcome: 'not_proven',
      product_blockers: [],
      server_identity: {
        path: 'C:/extension/bin/win32-x64/perllsp.exe',
        source: 'packaged_vsix_bundle',
        startup_source: 'bundled',
      },
      startup: {
        lifecycle_state: 'running',
        binary_resolution_status: 'ok',
        server_start_status: 'ok',
        initialize_status: 'ok',
      },
      requests: {
        immediate: Object.fromEntries(
          ['completion', 'hover', 'definition', 'references', 'symbols'].map((key) => [
            key,
            { status: 'ok' },
          ]),
        ),
        after_edit: { status: 'ok', immediate_requery: { status: 'ok' } },
      },
      shutdown: 'stopped',
    }),
  );
  fs.writeFileSync(
    receiptFile,
    JSON.stringify({
      schema_version: 'verified_child_receipt.v1',
      receipt_schema_version: 'installed_acceptance.v1',
      candidate_id: 'candidate-1',
      frozen_product_sha: 'a'.repeat(40),
      artifact_set_id: 'set-1',
      status: 'not_proven',
      source_receipt_sha256: crypto
        .createHash('sha256')
        .update(fs.readFileSync(sourceReceiptFile))
        .digest('hex'),
      artifact_hashes: {
        vsix_sha256: 'b'.repeat(64),
        bundled_server_sha256: 'c'.repeat(64),
      },
    }),
  );
  const result = validateVerifiedCandidateReceipt({
    receiptFile,
    env: {
      PERL_LSP_CANDIDATE_ID: 'candidate-1',
      PERL_LSP_CURRENT_SOURCE_SHA: 'a'.repeat(40),
      PERL_LSP_ARTIFACT_SET_ID: 'set-1',
    },
    expectedVsixSha256: 'b'.repeat(64),
    expectedBundledServerSha256: 'c'.repeat(64),
    sourceReceiptFile,
    expectedPlatform: 'windows',
  });
  assert.equal(result.ok, true);
  assert.equal(String(result.source_receipt?.vscode_version), '1.125.0');
  fs.rmSync(directory, { recursive: true, force: true });
});

void test('verified packaged child receipt rejects stale source, identity, and artifact bindings', () => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-verified-child-negative-'));
  const receiptFile = path.join(directory, 'verified_child_receipt.json');
  const sourceReceiptFile = path.join(directory, 'packaged_bundle_journey_receipt.json');
  fs.writeFileSync(
    sourceReceiptFile,
    JSON.stringify({
      repository_sha: 'a'.repeat(40),
      artifact_hashes: {
        vsix_sha256: 'b'.repeat(64),
        bundled_server_sha256: 'c'.repeat(64),
      },
      vscode_version: '1.125.0',
      outcome: 'not_proven',
      product_blockers: [],
      server_identity: {
        path: 'C:/extension/bin/win32-x64/perllsp.exe',
        source: 'packaged_vsix_bundle',
        startup_source: 'bundled',
      },
      startup: {
        lifecycle_state: 'running',
        binary_resolution_status: 'ok',
        server_start_status: 'ok',
        initialize_status: 'ok',
      },
      requests: {
        immediate: Object.fromEntries(
          ['completion', 'hover', 'definition', 'references', 'symbols'].map((key) => [
            key,
            { status: 'ok' },
          ]),
        ),
        after_edit: { status: 'ok', immediate_requery: { status: 'ok' } },
      },
      shutdown: 'stopped',
    }),
  );
  const sourceDigest = crypto
    .createHash('sha256')
    .update(fs.readFileSync(sourceReceiptFile))
    .digest('hex');
  const base = {
    schema_version: 'verified_child_receipt.v1',
    receipt_schema_version: 'installed_acceptance.v1',
    candidate_id: 'candidate-1',
    frozen_product_sha: 'a'.repeat(40),
    artifact_set_id: 'set-1',
    status: 'not_proven',
    source_receipt_sha256: sourceDigest,
    artifact_hashes: {
      vsix_sha256: 'b'.repeat(64),
      bundled_server_sha256: 'c'.repeat(64),
    },
  };
  const validate = (override) => {
    fs.writeFileSync(receiptFile, JSON.stringify({ ...base, ...override }));
    return validateVerifiedCandidateReceipt({
      receiptFile,
      sourceReceiptFile,
      env: {
        PERL_LSP_CANDIDATE_ID: 'candidate-1',
        PERL_LSP_CURRENT_SOURCE_SHA: 'a'.repeat(40),
        PERL_LSP_ARTIFACT_SET_ID: 'set-1',
      },
      expectedVsixSha256: 'b'.repeat(64),
      expectedBundledServerSha256: 'c'.repeat(64),
      expectedPlatform: 'windows',
    });
  };
  assert.equal(validate({ source_receipt_sha256: 'd'.repeat(64) }).ok, false);
  assert.equal(validate({ candidate_id: 'candidate-other' }).ok, false);
  assert.equal(
    validate({ artifact_hashes: { ...base.artifact_hashes, vsix_sha256: 'd'.repeat(64) } }).ok,
    false,
  );
  const validSource = JSON.parse(fs.readFileSync(sourceReceiptFile, 'utf8'));
  const sourceMutation = (mutate) => {
    const source = structuredClone(validSource);
    mutate(source);
    fs.writeFileSync(sourceReceiptFile, JSON.stringify(source));
    const digest = crypto
      .createHash('sha256')
      .update(fs.readFileSync(sourceReceiptFile))
      .digest('hex');
    return validate({ source_receipt_sha256: digest });
  };
  assert.equal(sourceMutation((source) => (source.repository_sha = 'd'.repeat(40))).ok, false);
  assert.equal(sourceMutation((source) => delete source.repository_sha).ok, false);
  assert.equal(
    sourceMutation((source) => (source.artifact_hashes.vsix_sha256 = 'd'.repeat(64))).ok,
    false,
  );
  assert.equal(sourceMutation((source) => delete source.artifact_hashes.vsix_sha256).ok, false);
  assert.equal(
    sourceMutation((source) => (source.artifact_hashes.bundled_server_sha256 = 'd'.repeat(64))).ok,
    false,
  );
  assert.equal(
    sourceMutation((source) => delete source.artifact_hashes.bundled_server_sha256).ok,
    false,
  );
  assert.equal(sourceMutation((source) => delete source.artifact_hashes).ok, false);
  assert.equal(sourceMutation(() => {}).ok, true);
  assert.equal(validate({ status: undefined }).ok, false);
  assert.equal(validate({ status: 'unexpected' }).ok, false);
  assert.equal(validate({ status: [] }).ok, false);
  const failedSource = JSON.parse(fs.readFileSync(sourceReceiptFile, 'utf8'));
  failedSource.outcome = 'failed';
  failedSource.product_blockers = [{ label: 'provider', result: { status: 'error' } }];
  fs.writeFileSync(sourceReceiptFile, JSON.stringify(failedSource));
  const failedSourceDigest = crypto
    .createHash('sha256')
    .update(fs.readFileSync(sourceReceiptFile))
    .digest('hex');
  assert.equal(validate({ source_receipt_sha256: failedSourceDigest }).ok, false);
  failedSource.outcome = 'not_proven';
  failedSource.product_blockers = [];
  failedSource.requests.immediate = {};
  fs.writeFileSync(sourceReceiptFile, JSON.stringify(failedSource));
  const emptyProviderDigest = crypto
    .createHash('sha256')
    .update(fs.readFileSync(sourceReceiptFile))
    .digest('hex');
  assert.equal(validate({ source_receipt_sha256: emptyProviderDigest }).ok, false);
  fs.rmSync(directory, { recursive: true, force: true });
});

const packagedBreakpointFixture = {
  breakpoint_id: 0,
  thread_id: 1,
  line: 8,
  fixture_sha256: 'e318e64d0506a9bec5b3ea202258f06c93c02748f2d2931636665cf2030fb2d6',
};
const breakpointFile = 'packaged_dap_154889d3-2d2f-4324-8c6a-948bd1b95edf.pl';

void test('verified packaged child receipt hashes and parses one source snapshot', async (t) => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-verified-snapshot-'));
  t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
  const receiptFile = path.join(directory, 'verified_child_receipt.json');
  const sourceReceiptFile = path.join(directory, 'packaged_bundle_journey_receipt.json');
  /** @type {NodeJS.ProcessEnv} */
  const env = {
    PERL_LSP_CANDIDATE_ID: 'candidate-1',
    PERL_LSP_CURRENT_SOURCE_SHA: 'a'.repeat(40),
    PERL_LSP_ARTIFACT_SET_ID: 'set-1',
  };
  const artifactHashes = {
    vsix_sha256: 'b'.repeat(64),
    bundled_server_sha256: 'c'.repeat(64),
  };
  const healthySource = {
    repository_sha: env.PERL_LSP_CURRENT_SOURCE_SHA,
    artifact_hashes: artifactHashes,
    vscode_version: '1.125.0',
    outcome: 'not_proven',
    product_blockers: [],
    server_identity: {
      path: 'C:/extension/bin/win32-x64/perllsp.exe',
      source: 'packaged_vsix_bundle',
      startup_source: 'bundled',
    },
    startup: {
      lifecycle_state: 'running',
      binary_resolution_status: 'ok',
      server_start_status: 'ok',
      initialize_status: 'ok',
    },
    requests: {
      immediate: Object.fromEntries(
        ['completion', 'hover', 'definition', 'references', 'symbols'].map((key) => [
          key,
          { status: 'ok' },
        ]),
      ),
      after_edit: { status: 'ok', immediate_requery: { status: 'ok' } },
    },
    shutdown: 'stopped',
  };
  // Preserve non-canonical whitespace: the envelope binds raw bytes, not reserialized JSON.
  const healthyBytes = Buffer.from(`${JSON.stringify(healthySource, null, 2)}\n`);
  const failedBytes = Buffer.from(
    JSON.stringify({
      ...healthySource,
      outcome: 'failed',
      product_blockers: [{ label: 'provider', result: { status: 'error' } }],
    }),
  );
  const bindSource = (bytes) => {
    fs.writeFileSync(sourceReceiptFile, bytes);
    fs.writeFileSync(
      receiptFile,
      JSON.stringify({
        schema_version: 'verified_child_receipt.v1',
        receipt_schema_version: 'installed_acceptance.v1',
        candidate_id: env.PERL_LSP_CANDIDATE_ID,
        frozen_product_sha: env.PERL_LSP_CURRENT_SOURCE_SHA,
        artifact_set_id: env.PERL_LSP_ARTIFACT_SET_ID,
        status: 'not_proven',
        source_receipt_sha256: crypto.createHash('sha256').update(bytes).digest('hex'),
        artifact_hashes: artifactHashes,
      }),
    );
  };
  /** @param {{sha256: string, vsix_member: string}} [expectedDap] @param {string} [expectedPlatform] */
  const validate = (expectedDap, expectedPlatform = 'windows') =>
    validateVerifiedCandidateReceipt({
      receiptFile,
      sourceReceiptFile,
      env,
      expectedVsixSha256: artifactHashes.vsix_sha256,
      expectedBundledServerSha256: artifactHashes.bundled_server_sha256,
      expectedPlatform,
      expectedDap,
    });

  bindSource(healthyBytes);
  const stable = validate();
  assert.equal(stable.ok, true, JSON.stringify(stable));
  assert.deepEqual(stable.source_receipt, healthySource);

  fs.writeFileSync(sourceReceiptFile, Buffer.concat([healthyBytes, Buffer.from('\n')]));
  const mismatched = validate();
  assert.equal(mismatched.ok, false);
  assert.match(mismatched.violations?.join(' ') ?? '', /digest does not match/);

  bindSource(failedBytes);
  const failed = validate();
  assert.equal(failed.ok, false);
  assert.match(failed.violations?.join(' ') ?? '', /does not prove the bounded/);

  const expectedDap = {
    sha256: 'd'.repeat(64),
    vsix_member: 'extension/bin/win32-x64/perl-dap.exe',
  };
  const dapSource = {
    ...healthySource,
    artifact_hashes: { ...artifactHashes, dap_sha256: expectedDap.sha256 },
    dap_startup: {
      candidate_id: env.PERL_LSP_CANDIDATE_ID,
      frozen_product_sha: env.PERL_LSP_CURRENT_SOURCE_SHA,
      artifact_set_id: env.PERL_LSP_ARTIFACT_SET_ID,
      vsix_member: expectedDap.vsix_member,
      initialize_then_launch: true,
      correlated_disconnect: true,
      owned_process_cleanup: 'pass',
      exit: { code: 0 },
    },
  };
  bindSource(Buffer.from(JSON.stringify(dapSource)));
  assert.equal(validate(expectedDap).ok, true);
  const linuxDap = { ...expectedDap, vsix_member: 'extension/bin/linux-x64/perl-dap' };
  bindSource(
    Buffer.from(
      JSON.stringify({
        ...dapSource,
        server_identity: { ...dapSource.server_identity, path: '/extension/bin/linux-x64/perllsp' },
        dap_startup: { ...dapSource.dap_startup, vsix_member: linuxDap.vsix_member },
      }),
    ),
  );
  assert.equal(validate(linuxDap, 'linux').ok, true);
  env.PERL_LSP_PACKAGED_DAP_BREAKPOINT = '1';
  const workspace = 'C:\\fixture';
  const breakpoint = {
    ...packagedBreakpointFixture,
    source: path.win32.join(workspace, breakpointFile),
  };
  function bindBreakpoint(hit, workspacePath = workspace) {
    bindSource(
      Buffer.from(
        JSON.stringify({
          ...dapSource,
          workspaces: [{ path: workspacePath }],
          dap_startup: { ...dapSource.dap_startup, breakpoint: hit },
        }),
      ),
    );
  }
  bindBreakpoint(breakpoint);
  assert.equal(validate(expectedDap).ok, true);
  const unc = String.raw`\\server\share\fixture`;
  bindBreakpoint({ ...breakpoint, source: path.win32.join(unc, breakpointFile) }, unc);
  assert.equal(validate(expectedDap).ok, true);
  for (const ambiguous of [String.raw`\fixture`, '/fixture', String.raw`\\server`]) {
    await t.test(`rejects volume-ambiguous workspace ${ambiguous}`, () => {
      assert.equal(path.win32.isAbsolute(ambiguous), true);
      bindBreakpoint(
        { ...breakpoint, source: path.win32.join(ambiguous, breakpointFile) },
        ambiguous,
      );
      const result = validate(expectedDap);
      assert.equal(result.ok, false);
      assert.match(result.violations?.join(' ') ?? '', /breakpoint/);
    });
  }
  bindBreakpoint(breakpoint);
  await t.test('missing verified DAP', () => {
    assert.equal(validate().ok, false, 'a breakpoint witness requires the verified DAP');
  });
  for (const [label, hit] of Object.entries({
    missing: undefined,
    malformed: [],
    badId: { ...breakpoint, breakpoint_id: '0' },
    badThread: { ...breakpoint, thread_id: 0 },
    textThread: { ...breakpoint, thread_id: '1' },
    wrongLine: { ...breakpoint, line: 7 },
    wrongFile: { ...breakpoint, source: path.win32.join(workspace, 'other.pl') },
    wrongWorkspace: { ...breakpoint, source: path.win32.join('C:\\other', breakpointFile) },
    wrongDigest: { ...breakpoint, fixture_sha256: 'e'.repeat(64) },
  })) {
    await t.test(label, () => {
      bindBreakpoint(hit);
      const result = validate(expectedDap);
      assert.equal(result.ok, false);
      assert.match(result.violations?.join(' ') ?? '', /breakpoint/);
    });
  }
  const bindLinux = (workspaces, hitWorkspace) =>
    bindSource(
      Buffer.from(
        JSON.stringify({
          ...dapSource,
          server_identity: {
            ...dapSource.server_identity,
            path: '/extension/bin/linux-x64/perllsp',
          },
          workspaces: workspaces.map((folder) => ({ path: folder })),
          dap_startup: {
            ...dapSource.dap_startup,
            vsix_member: linuxDap.vsix_member,
            breakpoint: { ...breakpoint, source: path.posix.join(hitWorkspace, breakpointFile) },
          },
        }),
      ),
    );
  bindLinux(['/fixture'], '/fixture');
  assert.equal(validate(linuxDap, 'linux').ok, true);
  for (const [label, workspaces, hitWorkspace] of /** @type {[string, string[], string][]} */ ([
    ['relative', ['fixture'], 'fixture'],
    ['second', ['/fixture', '/other'], '/fixture'],
    ['no', [], '/fixture'],
  ])) {
    await t.test(`rejects a Linux breakpoint with a ${label} workspace`, () => {
      bindLinux(workspaces, hitWorkspace);
      const result = validate(linuxDap, 'linux');
      assert.equal(result.ok, false);
      assert.match(result.violations?.join(' ') ?? '', /breakpoint/);
    });
  }
  delete env.PERL_LSP_PACKAGED_DAP_BREAKPOINT;
  for (const [field, otherCandidateValue] of Object.entries({
    candidate_id: 'candidate-2',
    frozen_product_sha: 'e'.repeat(40),
    artifact_set_id: 'set-2',
  })) {
    for (const [caseName, value] of [
      ['missing', undefined],
      ['mismatched', otherCandidateValue],
    ]) {
      await t.test(`rejects ${caseName} embedded DAP ${field}`, () => {
        bindSource(
          Buffer.from(
            JSON.stringify({
              ...dapSource,
              dap_startup: { ...dapSource.dap_startup, [field]: value },
            }),
          ),
        );
        const result = validate(expectedDap);
        assert.equal(result.ok, false);
        assert.ok(
          result.violations?.includes(`packaged DAP ${field} does not bind this candidate`),
        );
      });
    }
  }
  bindSource(Buffer.from(JSON.stringify(dapSource)));
  assert.equal(validate({ ...expectedDap, sha256: 'e'.repeat(64) }).ok, false);
  assert.equal(
    validate({ ...expectedDap, vsix_member: 'extension/bin/linux-x64/perl-dap' }).ok,
    false,
  );
  const { dap_startup: cleanStartup } = dapSource;
  for (const [caseName, change] of Object.entries({
    'launch before initialize': { initialize_then_launch: false },
    'uncorrelated disconnect': { correlated_disconnect: false },
    'failed cleanup': { owned_process_cleanup: 'fail' },
    'nonzero exit': { exit: { code: 1 } },
    'missing exit': { exit: undefined },
    'signalled exit': { exit: { code: 0, signal: 'SIGKILL' } },
  })) {
    await t.test(`rejects DAP startup with ${caseName}`, () => {
      const dap_startup = { ...cleanStartup, ...change };
      bindSource(Buffer.from(JSON.stringify({ ...dapSource, dap_startup })));
      const rejected = validate(expectedDap);
      assert.equal(rejected.ok, false);
      assert.match(rejected.violations?.join(' ') ?? '', /installed DAP startup and cleanup/);
    });
  }
  bindSource(failedBytes);

  const readFile = fs.readFileSync;
  let sourceReads = 0;
  t.mock.method(fs, 'readFileSync', (file, ...args) => {
    const bytes = readFile(file, ...args);
    if (file === sourceReceiptFile && ++sourceReads === 1) {
      // Model a producer replacing a failed receipt after its first snapshot was read.
      fs.writeFileSync(sourceReceiptFile, healthyBytes);
    }
    return bytes;
  });
  const rewritten = validate();
  t.mock.restoreAll();
  assert.ok(sourceReads > 0, 'the source rewrite control must execute');
  assert.equal(rewritten.ok, false, 'behavior from replacement bytes must not be accepted');
  assert.match(rewritten.violations?.join(' ') ?? '', /does not prove the bounded/);
  assert.equal(sourceReads, 1, 'hashing and parsing must share a single source read');
});

void test('candidate construction binds hashes and rejects partial or supplied identity', () => {
  const env = {
    PERL_LSP_CONSTRUCT_CANDIDATE_MANIFEST: '1',
    PERL_LSP_CANDIDATE_ID: 'candidate-1',
    PERL_LSP_ARTIFACT_SET_ID: 'set-1',
    PERL_LSP_CURRENT_SOURCE_SHA: 'a'.repeat(40),
  };
  assert.equal(candidateManifestConstructionRequested(env), true);
  assert.deepEqual(
    JSON.parse(
      String(
        constructCandidateArtifactManifest(
          env,
          'a'.repeat(40),
          'windows',
          'b'.repeat(64),
          'c'.repeat(64),
        ),
      ),
    ),
    {
      candidate_id: 'candidate-1',
      frozen_product_sha: 'a'.repeat(40),
      artifact_set_id: 'set-1',
      platform: 'windows',
      vsix_sha256: 'b'.repeat(64),
      bundled_server_sha256: 'c'.repeat(64),
    },
  );
  assert.throws(
    () =>
      constructCandidateArtifactManifest(
        { ...env, PERL_LSP_ARTIFACT_SET_ID: undefined },
        'a'.repeat(40),
        'windows',
        'b'.repeat(64),
        'c'.repeat(64),
      ),
    /missing artifactSetId/,
  );
  assert.throws(
    () =>
      constructCandidateArtifactManifest(
        { ...env, PERL_LSP_CANDIDATE_ARTIFACT_MANIFEST: '{}' },
        'a'.repeat(40),
        'windows',
        'b'.repeat(64),
        'c'.repeat(64),
      ),
    /cannot be combined/,
  );
});

void test('inventory transition forwarding keeps PR and manual base modes explicit', () => {
  const vsix = 'candidate.vsix';
  assert.deepEqual(
    inventoryTransitionArgs(
      { PERL_LSP_PACKAGE_BASE_MODE: 'pull_request', PERL_LSP_PACKAGE_PR_BASE_SHA: 'b'.repeat(40) },
      vsix,
    ),
    [
      path.join(__dirname, 'check-vsix-inventory-transition.js'),
      '--vsix',
      vsix,
      '--merge-base-with',
      'b'.repeat(40),
    ],
  );
  assert.deepEqual(
    inventoryTransitionArgs({ PERL_LSP_PACKAGE_BASE_MODE: 'pull_request' }, vsix).slice(-2),
    ['--merge-base-with', ''],
  );
  assert.deepEqual(
    inventoryTransitionArgs(
      { PERL_LSP_PACKAGE_BASE_MODE: 'accepted', PERL_LSP_PACKAGE_BASE_SHA: 'a'.repeat(40) },
      vsix,
    ).slice(-2),
    ['--base', 'a'.repeat(40)],
  );
});

void test('builds an exclusive candidate-bound Test Explorer child environment', () => {
  const environment = testExplorerSmokeEnv(
    {
      PERL_LSP_CURRENT_SOURCE_SMOKE: '1',
      PERL_LSP_FIRST_HOUR_ONLY: '1',
      PERL_LSP_FIRST_HOUR_RECEIPT: '1',
      PERL_LSP_FIRST_HOUR_SERVER_PATH: 'old-server',
      PERL_LSP_PACKAGED_BUNDLE_SMOKE: '1',
      PERL_LSP_HEALTH_CHECK_FAILURE_SMOKE: '1',
      PERL_LSP_ACTIVATION_FAILURE_SMOKE: '1',
      PERL_LSP_CRASH_RECOVERY_SMOKE: '1',
      PERL_LSP_TEST_EXPLORER_JOURNEY: '1',
    },
    'a'.repeat(40),
    'candidate.vsix',
    'b'.repeat(64),
  );

  assert.equal(environment.PERL_LSP_TEST_EXPLORER_SMOKE, '1');
  assert.equal(environment.PERL_LSP_CURRENT_SOURCE_SHA, 'a'.repeat(40));
  assert.equal(environment.PERL_LSP_PUBLISHED_VSIX_PATH, 'candidate.vsix');
  assert.equal(environment.PERL_LSP_VSIX_SHA256, 'b'.repeat(64));
  assert.equal(environment.PERL_LSP_CURRENT_SOURCE_SMOKE, undefined);
  assert.equal(environment.PERL_LSP_FIRST_HOUR_ONLY, undefined);
  assert.equal(environment.PERL_LSP_FIRST_HOUR_RECEIPT, undefined);
  assert.equal(environment.PERL_LSP_FIRST_HOUR_SERVER_PATH, undefined);
  assert.equal(environment.PERL_LSP_PACKAGED_BUNDLE_SMOKE, undefined);
  assert.equal(environment.PERL_LSP_HEALTH_CHECK_FAILURE_SMOKE, undefined);
  assert.equal(environment.PERL_LSP_ACTIVATION_FAILURE_SMOKE, undefined);
  assert.equal(environment.PERL_LSP_CRASH_RECOVERY_SMOKE, undefined);
  assert.equal(environment.PERL_LSP_HEALTH_CHECK_RECOVERY_SMOKE, undefined);
  assert.equal(environment.PERL_LSP_ACTIVATION_FAILURE_LEG, undefined);
  assert.equal(environment.PERL_LSP_CRASH_RECOVERY_LEG, undefined);
  assert.equal(environment.PERL_LSP_TEST_EXPLORER_JOURNEY, undefined);
  assert.match(
    environment.PERL_LSP_TEST_EXPLORER_RECEIPT,
    /[/\\]test_explorer_journey_receipt\.json$/,
  );
  assert.equal(environment.PERL_LSP_SMOKE_SOURCE_LABEL.endsWith('-test-explorer'), true);
});

void test('does not turn missing or failed Test Explorer children into a pass', () => {
  const receiptsDir = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-test-explorer-exit-'));
  const previousReceiptsDir = process.env.PERL_LSP_SMOKE_RECEIPTS_DIR;
  process.env.PERL_LSP_SMOKE_RECEIPTS_DIR = receiptsDir;
  try {
    assert.deepEqual(
      interpretTestExplorerExit({
        phase: 'compile',
        result: { status: 2, error: undefined },
      }),
      { status: 'failed', exit_code: 2, reason: 'published_smoke_compile_failed' },
    );
    assert.deepEqual(
      interpretTestExplorerExit({
        phase: 'compile',
        result: { status: null, error: new Error('compiler unavailable') },
      }),
      { status: 'failed', exit_code: null, reason: 'published_smoke_compile_spawn_failed' },
    );
    assert.deepEqual(
      interpretTestExplorerExit({
        phase: 'child',
        result: { status: 1, error: undefined },
      }),
      { status: 'failed', exit_code: 1, reason: 'test_explorer_journey_failed' },
    );
    assert.deepEqual(
      interpretTestExplorerExit({
        phase: 'child',
        result: { status: null, error: undefined },
      }),
      { status: 'failed', exit_code: null, reason: 'test_explorer_journey_failed' },
    );
    assert.deepEqual(
      interpretTestExplorerExit({
        phase: 'child',
        result: { status: null, error: new Error('child unavailable') },
      }),
      { status: 'not_proven', exit_code: null, reason: 'child unavailable' },
    );
    assert.deepEqual(
      interpretTestExplorerExit(
        {
          phase: 'child',
          result: { status: 0, error: undefined },
        },
        { ok: true, receipt: { fixture: 'generated test.t', test_zero: 'generated test.t' } },
      ),
      {
        status: 'pass',
        exit_code: 0,
        reason: 'test_explorer_child_completed',
        fixture: 'generated test.t',
        test_zero: 'generated test.t',
      },
    );
  } finally {
    if (previousReceiptsDir === undefined) delete process.env.PERL_LSP_SMOKE_RECEIPTS_DIR;
    else process.env.PERL_LSP_SMOKE_RECEIPTS_DIR = previousReceiptsDir;
    fs.rmSync(receiptsDir, { recursive: true, force: true });
  }
});

void test(
  'classifies Test Explorer exits from the synthesized child identity, not ambient parent identity',
  { skip: process.platform !== 'win32' },
  () => {
    const receiptsDir = path.join(os.tmpdir(), 'perl-lsp-test-explorer-child-env-does-not-exist');
    const names = [
      'PERL_LSP_CANDIDATE_ID',
      'PERL_LSP_ARTIFACT_SET_ID',
      'PERL_LSP_CURRENT_SOURCE_SHA',
      'PERL_LSP_CANDIDATE_ARTIFACT_MANIFEST',
      'PERL_LSP_SMOKE_RECEIPTS_DIR',
    ];
    const previous = Object.fromEntries(names.map((name) => [name, process.env[name]]));
    try {
      process.env.PERL_LSP_CANDIDATE_ID = 'ambient-candidate';
      process.env.PERL_LSP_ARTIFACT_SET_ID = 'ambient-artifacts';
      process.env.PERL_LSP_CURRENT_SOURCE_SHA = 'a'.repeat(40);
      process.env.PERL_LSP_CANDIDATE_ARTIFACT_MANIFEST = '{}';
      process.env.PERL_LSP_SMOKE_RECEIPTS_DIR = receiptsDir;
      const result = runTestExplorerJourneyStage(
        {},
        'b'.repeat(40),
        'candidate.vsix',
        'c'.repeat(64),
        (_env) => ({ phase: 'child', result: { status: 2 } }),
      );
      assert.deepEqual(result, {
        status: 'failed',
        exit_code: 2,
        reason: 'test_explorer_journey_failed',
      });

      for (const name of names.slice(0, 4)) delete process.env[name];
      const completeChild = runTestExplorerJourneyStage(
        {
          PERL_LSP_CANDIDATE_ID: 'child-candidate',
          PERL_LSP_ARTIFACT_SET_ID: 'child-artifacts',
          PERL_LSP_CANDIDATE_ARTIFACT_MANIFEST: '{}',
        },
        'b'.repeat(40),
        'candidate.vsix',
        'c'.repeat(64),
        (_env) => ({ phase: 'child', result: { status: 2 } }),
      );
      assert.deepEqual(completeChild, {
        status: 'failed',
        exit_code: 2,
        reason: 'test_explorer_journey_failed',
      });
    } finally {
      for (const name of names) {
        if (previous[name] === undefined) delete process.env[name];
        else process.env[name] = previous[name];
      }
    }
  },
);

void test('classifies unavailable Test Explorer host resolution as not-proven', () => {
  const receiptsDir = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-test-explorer-host-'));
  const previousReceiptsDir = process.env.PERL_LSP_SMOKE_RECEIPTS_DIR;
  process.env.PERL_LSP_SMOKE_RECEIPTS_DIR = receiptsDir;
  try {
    fs.writeFileSync(
      path.join(receiptsDir, 'vscode_host_resolution_failure.json'),
      JSON.stringify({
        schema_version: 1,
        outcome: 'blocked',
        stage: 'vscode_host_resolution',
        requested_version: '1.125.0',
        disposition: 'unavailable',
      }),
    );
    assert.deepEqual(
      interpretTestExplorerExit(
        { phase: 'child', result: { status: 1, error: undefined } },
        { ok: false, violations: ['child did not complete'] },
      ),
      {
        status: 'not_proven',
        exit_code: 1,
        reason: 'vscode_host_resolution_unavailable',
        host_resolution: {
          schema_version: 1,
          outcome: 'blocked',
          stage: 'vscode_host_resolution',
          requested_version: '1.125.0',
          disposition: 'unavailable',
        },
      },
    );
  } finally {
    if (previousReceiptsDir === undefined) delete process.env.PERL_LSP_SMOKE_RECEIPTS_DIR;
    else process.env.PERL_LSP_SMOKE_RECEIPTS_DIR = previousReceiptsDir;
    fs.rmSync(receiptsDir, { recursive: true, force: true });
  }
});

void test('clears stale Test Explorer and host-resolution receipts before launch', () => {
  const receiptsDir = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-test-explorer-clear-'));
  const previousReceiptsDir = process.env.PERL_LSP_SMOKE_RECEIPTS_DIR;
  process.env.PERL_LSP_SMOKE_RECEIPTS_DIR = receiptsDir;
  const revision = 'a'.repeat(40);
  const vsixSha256 = 'b'.repeat(64);
  const environment = testExplorerSmokeEnv({}, revision, 'candidate.vsix', vsixSha256);
  const hostReceipt = path.join(receiptsDir, 'vscode_host_resolution_failure.json');
  assert.ok(environment.PERL_LSP_TEST_EXPLORER_RECEIPT);
  const explorerReceipt = environment.PERL_LSP_TEST_EXPLORER_RECEIPT;
  fs.mkdirSync(path.dirname(explorerReceipt), { recursive: true });
  fs.writeFileSync(explorerReceipt, 'stale explorer receipt');
  fs.writeFileSync(hostReceipt, 'stale host receipt');
  let launched = false;
  try {
    const result = runTestExplorerJourneyStage({}, revision, 'candidate.vsix', vsixSha256, () => {
      launched = true;
      assert.equal(fs.existsSync(explorerReceipt), false);
      assert.equal(fs.existsSync(hostReceipt), false);
      return {
        phase: 'child',
        result: {
          pid: 1,
          output: [],
          stdout: '',
          stderr: '',
          signal: null,
          status: 1,
        },
      };
    });
    assert.equal(launched, true);
    assert.deepEqual(result, {
      status: 'failed',
      exit_code: 1,
      reason: 'test_explorer_journey_failed',
    });
  } finally {
    if (previousReceiptsDir === undefined) delete process.env.PERL_LSP_SMOKE_RECEIPTS_DIR;
    else process.env.PERL_LSP_SMOKE_RECEIPTS_DIR = previousReceiptsDir;
    fs.rmSync(receiptsDir, { recursive: true, force: true });
  }
});

void test('requires a fresh candidate-bound Test Explorer completion receipt', () => {
  const receiptFile = path.join(os.tmpdir(), `perl-lsp-test-explorer-${process.pid}.json`);
  const valid = {
    schema_version: 'test_explorer_journey.v1',
    outcome: 'completed',
    source_revision: 'a'.repeat(40),
    server_source_revision: 'a'.repeat(40),
    server_artifact_sha256: 'd'.repeat(64),
    binary_resolution_source: 'bundled',
    binary_resolution_status: 'ok',
    binary_resolution_path: 'bin/linux-x64/perllsp',
    binary_resolution_sha256: 'd'.repeat(64),
    vsix_sha256: 'b'.repeat(64),
    fixture: 'fixture.t',
    test_zero: 'fixture.t',
  };
  try {
    assert.equal(
      validateTestExplorerReceipt({
        receiptFile,
        expectedRevision: valid.source_revision,
        expectedServerSourceSha: valid.server_source_revision,
        expectedServerArtifactSha256: valid.server_artifact_sha256,
        expectedVsixSha256: valid.vsix_sha256,
        readFile: () => JSON.stringify(valid),
        exists: () => true,
      }).ok,
      true,
    );
    assert.equal(
      validateTestExplorerReceipt({
        receiptFile,
        expectedRevision: 'c'.repeat(40),
        expectedServerSourceSha: valid.server_source_revision,
        expectedServerArtifactSha256: valid.server_artifact_sha256,
        expectedVsixSha256: valid.vsix_sha256,
        readFile: () => JSON.stringify(valid),
        exists: () => true,
      }).ok,
      false,
    );
    const invalidBinding = validateTestExplorerReceipt({
      receiptFile,
      expectedRevision: valid.source_revision,
      expectedServerSourceSha: valid.server_source_revision,
      expectedServerArtifactSha256: valid.server_artifact_sha256,
      expectedVsixSha256: valid.vsix_sha256,
      readFile: () =>
        JSON.stringify({
          ...valid,
          binary_resolution_source: 'managed',
          binary_resolution_status: 'missing',
          binary_resolution_sha256: 'e'.repeat(64),
        }),
      exists: () => true,
    });
    assert.equal(invalidBinding.ok, false);
    assert.ok(!invalidBinding.ok);
    assert.ok(invalidBinding.violations);
    const invalidBindingViolations = invalidBinding.violations.join('; ');
    assert.match(invalidBindingViolations, /bundled server as its source/);
    assert.match(invalidBindingViolations, /successful server resolution/);
    assert.match(invalidBindingViolations, /different digest/);
    assert.equal(
      validateTestExplorerReceipt({
        receiptFile,
        expectedRevision: valid.source_revision,
        expectedServerSourceSha: valid.server_source_revision,
        expectedServerArtifactSha256: valid.server_artifact_sha256,
        expectedVsixSha256: valid.vsix_sha256,
        readFile: () => JSON.stringify({ ...valid, test_zero: 'other-fixture.t' }),
        exists: () => true,
      }).ok,
      false,
    );
    assert.equal(
      validateTestExplorerReceipt({
        receiptFile,
        expectedRevision: valid.source_revision,
        expectedServerSourceSha: valid.server_source_revision,
        expectedServerArtifactSha256: valid.server_artifact_sha256,
        expectedVsixSha256: valid.vsix_sha256,
        readFile: () => JSON.stringify(valid),
        exists: () => false,
      }).ok,
      false,
    );
    assert.equal(
      validateTestExplorerReceipt({
        receiptFile,
        expectedRevision: valid.source_revision,
        expectedServerSourceSha: valid.server_source_revision,
        expectedServerArtifactSha256: valid.server_artifact_sha256,
        expectedVsixSha256: 'c'.repeat(64),
        readFile: () => JSON.stringify(valid),
        exists: () => true,
      }).ok,
      false,
    );
    assert.deepEqual(
      interpretTestExplorerExit(
        { phase: 'child', result: { status: 0, error: undefined } },
        { ok: false, violations: ['missing'] },
      ),
      {
        status: 'not_proven',
        exit_code: 0,
        reason: 'test_explorer_child_receipt_did_not_bind_this_run',
        violations: ['missing'],
      },
    );
  } finally {
    fs.rmSync(receiptFile, { force: true });
  }
});

void test('keeps a failed first-hour leg failed even when Test Explorer succeeds', () => {
  assert.equal(
    computeOverallStatus({
      package_creation: { status: 'pass' },
      package_inventory: { status: 'pass', behavior_safe: true },
      behavioral_smoke: { status: 'failed' },
      test_explorer_journey: { status: 'pass' },
    }),
    'failed',
  );
});

void test('stages and restores the current platform server for packaging', () => {
  const extensionRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-vsix-smoke-'));
  const sourcePath = path.join(extensionRoot, 'perllsp-source');
  fs.writeFileSync(sourcePath, 'current source server');

  try {
    const restore = stageServerForPackage(sourcePath, extensionRoot);
    const target = bundleTargetForPlatform();
    const destination = path.join(extensionRoot, 'bin', target.directory, target.binaryName);
    assert.equal(fs.readFileSync(destination, 'utf8'), 'current source server');
    restore();
    assert.equal(fs.existsSync(destination), false);
  } finally {
    fs.rmSync(extensionRoot, { recursive: true, force: true });
  }
});

void test('restores an existing packaged server after staging', () => {
  const extensionRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-vsix-smoke-'));
  const sourcePath = path.join(extensionRoot, 'perllsp-source');
  const target = bundleTargetForPlatform();
  const destination = path.join(extensionRoot, 'bin', target.directory, target.binaryName);
  fs.mkdirSync(path.dirname(destination), { recursive: true });
  fs.writeFileSync(sourcePath, 'current source server');
  fs.writeFileSync(destination, 'bundled server');
  fs.chmodSync(destination, 0o640);
  const originalMode = fs.statSync(destination).mode & 0o777;

  try {
    const restore = stageServerForPackage(sourcePath, extensionRoot);
    assert.equal(fs.readFileSync(destination, 'utf8'), 'current source server');
    restore();
    assert.equal(fs.readFileSync(destination, 'utf8'), 'bundled server');
    assert.equal(fs.statSync(destination).mode & 0o777, originalMode);
  } finally {
    fs.rmSync(extensionRoot, { recursive: true, force: true });
  }
});

void test('cleans failed staging after creating the platform directory', () => {
  const extensionRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-vsix-smoke-'));
  const missingSource = path.join(extensionRoot, 'missing-server');
  const target = bundleTargetForPlatform();
  const platformRoot = path.join(extensionRoot, 'bin', target.directory);

  try {
    assert.throws(() => stageServerForPackage(missingSource, extensionRoot), /ENOENT/);
    assert.equal(fs.existsSync(platformRoot), false);
    assert.equal(fs.existsSync(path.join(extensionRoot, 'bin')), false);
  } finally {
    fs.rmSync(extensionRoot, { recursive: true, force: true });
  }
});

void test('stages and restores an explicit DAP alongside the server', () => {
  const extensionRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-vsix-dap-stage-'));
  const serverPath = path.join(extensionRoot, 'server-source');
  const dapSource = path.join(extensionRoot, 'dap-source');
  fs.writeFileSync(serverPath, 'server');
  fs.writeFileSync(dapSource, 'dap');
  const target = bundleTargetForPlatform();
  const dapDestination = path.join(
    extensionRoot,
    'bin',
    target.directory,
    process.platform === 'win32' ? 'perl-dap.exe' : 'perl-dap',
  );
  try {
    const restore = stageServerForPackage(serverPath, extensionRoot, dapSource);
    assert.equal(fs.readFileSync(dapDestination, 'utf8'), 'dap');
    restore();
    assert.equal(fs.existsSync(dapDestination), false);
  } finally {
    fs.rmSync(extensionRoot, { recursive: true, force: true });
  }
});

void test('rolling staging binds the copied server and DAP to the current row manifest', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'rolling-dap-'));
  const extension = path.join(root, 'extension');
  const server = path.join(root, 'perllsp');
  const adapter = path.join(root, 'perl-dap');
  const env = {
    PERL_LSP_SERVER_SOURCE_SHA: 'a'.repeat(40),
    PERL_LSP_SMOKE_SOURCE_LABEL: 'rolling-installed-fixture',
    PERL_LSP_ROLLING_PRODUCT_MANIFEST: 'manifest.json',
  };
  const member = {
    role: 'perl-dap',
    name: 'perl-dap',
    sha256: crypto.createHash('sha256').update('built adapter').digest('hex'),
  };
  const serverMember = {
    role: 'perllsp',
    name: 'perllsp',
    sha256: crypto.createHash('sha256').update('server').digest('hex'),
  };
  const manifest = {
    schema: 'rolling_release_artifact_unit.v1',
    source_sha: env.PERL_LSP_SERVER_SOURCE_SHA,
    platform: process.platform === 'win32' ? 'windows' : process.platform,
    architecture: process.arch,
    row_id: 'fixture',
    members: [serverMember, member],
  };
  const writeManifest = (changes) =>
    fs.writeFileSync(path.join(root, 'manifest.json'), JSON.stringify({ ...manifest, ...changes }));
  const stage = () => stageServerForPackage(server, extension, adapter, env);
  try {
    fs.mkdirSync(extension);
    fs.writeFileSync(server, 'server');
    fs.writeFileSync(adapter, 'built adapter');
    writeManifest({});
    stage()();
    // Both rolling smoke steps must stage with the label the workflow gives them.
    /** @type {any} */
    const workflow = require('js-yaml').load(
      fs.readFileSync(
        path.join(
          __dirname,
          '../../.github/workflows/rolling-installed-public-beta-observation.yml',
        ),
        'utf8',
      ),
    );
    const { steps } = workflow.jobs['installed-row'];
    const configured = steps
      .map(({ run }) => /PERL_LSP_SMOKE_SOURCE_LABEL=(\S+)\\n' "\$ROW_ID"/.exec(run ?? '')?.[1])
      .find(Boolean);
    assert.ok(configured, 'the workflow must configure a row label');
    for (const id of ['linux_smoke', 'linux_first_hour']) {
      const { run } = steps.find((step) => step.id === id);
      const override = /PERL_LSP_SMOKE_SOURCE_LABEL="?([^"\s]+)/.exec(run)?.[1];
      const label = (override ?? configured).replace(/%s|\$ROW_ID/, 'linux-minimum');
      writeManifest({ row_id: 'linux-minimum' });
      stageServerForPackage(server, extension, adapter, {
        ...env,
        PERL_LSP_SMOKE_SOURCE_LABEL: label,
      })();
    }
    for (const changes of [
      { row_id: 'other' },
      { source_sha: 'b'.repeat(40) },
      { architecture: 'other' },
      { members: [member] },
      { members: [serverMember] },
      { members: [serverMember, member, member] },
      { members: [serverMember, { ...member, sha256: undefined }] },
    ]) {
      writeManifest(changes);
      assert.throws(stage, /Rolling (?:product )?manifest/);
    }
    writeManifest({});
    fs.writeFileSync(adapter, 'substituted adapter');
    assert.throws(stage, /Staged perl-dap(?:\.exe)? differs/);
    fs.writeFileSync(adapter, 'built adapter');
    fs.writeFileSync(server, 'substituted server');
    assert.throws(stage, /Staged perllsp(?:\.exe)? differs/);
    assert.equal(fs.existsSync(path.join(extension, 'bin')), false);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

void test('refuses a non-regular preexisting DAP destination and leaves staging intact', () => {
  const extensionRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-vsix-dap-stage-'));
  const serverPath = path.join(extensionRoot, 'server-source');
  const dapSource = path.join(extensionRoot, 'dap-source');
  const target = bundleTargetForPlatform();
  const dapDestination = path.join(
    extensionRoot,
    'bin',
    target.directory,
    process.platform === 'win32' ? 'perl-dap.exe' : 'perl-dap',
  );
  fs.writeFileSync(serverPath, 'server');
  fs.writeFileSync(dapSource, 'dap');
  fs.mkdirSync(dapDestination, { recursive: true });
  try {
    assert.throws(() => stageServerForPackage(serverPath, extensionRoot, dapSource), /non-regular/);
    assert.equal(fs.statSync(dapDestination).isDirectory(), true);
  } finally {
    fs.rmSync(extensionRoot, { recursive: true, force: true });
  }
});

void test('restores both preexisting packaged binaries after explicit staging', () => {
  const extensionRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-vsix-dap-stage-'));
  const serverPath = path.join(extensionRoot, 'server-source');
  const dapSource = path.join(extensionRoot, 'dap-source');
  const target = bundleTargetForPlatform();
  const dir = path.join(extensionRoot, 'bin', target.directory);
  const serverDestination = path.join(dir, target.binaryName);
  const dapDestination = path.join(dir, process.platform === 'win32' ? 'perl-dap.exe' : 'perl-dap');
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(serverPath, 'new-server');
  fs.writeFileSync(dapSource, 'new-dap');
  fs.writeFileSync(serverDestination, 'old-server');
  fs.writeFileSync(dapDestination, 'old-dap');
  try {
    const restore = stageServerForPackage(serverPath, extensionRoot, dapSource);
    assert.equal(fs.readFileSync(dapDestination, 'utf8'), 'new-dap');
    restore();
    assert.equal(fs.readFileSync(serverDestination, 'utf8'), 'old-server');
    assert.equal(fs.readFileSync(dapDestination, 'utf8'), 'old-dap');
  } finally {
    fs.rmSync(extensionRoot, { recursive: true, force: true });
  }
});

void test('attempts server restoration when DAP restoration fails first', () => {
  const extensionRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-vsix-dap-stage-'));
  const serverPath = path.join(extensionRoot, 'server-source');
  const dapSource = path.join(extensionRoot, 'dap-source');
  const target = bundleTargetForPlatform();
  const dir = path.join(extensionRoot, 'bin', target.directory);
  const serverDestination = path.join(dir, target.binaryName);
  const dapDestination = path.join(dir, process.platform === 'win32' ? 'perl-dap.exe' : 'perl-dap');
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(serverPath, 'new-server');
  fs.writeFileSync(dapSource, 'new-dap');
  fs.writeFileSync(serverDestination, 'old-server');
  fs.writeFileSync(dapDestination, 'old-dap');
  const originalWrite = fs.writeFileSync;
  try {
    const restore = stageServerForPackage(serverPath, extensionRoot, dapSource);
    fs.writeFileSync = (file, data, options) => {
      if (file === dapDestination && Buffer.isBuffer(data) && data.toString() === 'old-dap') {
        throw new Error('injected DAP restore failure');
      }
      return originalWrite(file, data, options);
    };
    assert.throws(() => restore(), /failed to restore staged VSIX binaries/);
    assert.equal(fs.readFileSync(serverDestination, 'utf8'), 'old-server');
    assert.equal(fs.readFileSync(dapDestination, 'utf8'), 'new-dap');
  } finally {
    fs.writeFileSync = originalWrite;
    fs.rmSync(extensionRoot, { recursive: true, force: true });
  }
});

void test('restores the server when the explicit DAP copy fails after server staging', () => {
  const extensionRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-vsix-dap-stage-'));
  const serverPath = path.join(extensionRoot, 'server-source');
  const dapSource = path.join(extensionRoot, 'missing', 'dap-source');
  const target = bundleTargetForPlatform();
  const serverDestination = path.join(extensionRoot, 'bin', target.directory, target.binaryName);
  fs.writeFileSync(serverPath, 'server');
  try {
    assert.throws(() => stageServerForPackage(serverPath, extensionRoot, dapSource), /ENOENT/);
    assert.equal(fs.existsSync(serverDestination), false);
  } finally {
    fs.rmSync(extensionRoot, { recursive: true, force: true });
  }
});

void test('runs behavioral smoke when a size-only policy result remains red', () => {
  assert.equal(
    shouldRunBehavioralSmoke({
      package_creation: { status: 'pass' },
      package_inventory: {
        status: 'failed',
        classification: 'size_only',
        behavior_safe: true,
      },
      behavioral_smoke: { status: 'not_run' },
    }),
    true,
  );
});

void test('runs behavioral smoke for an undeclared but structurally safe transition', () => {
  assert.equal(
    shouldRunBehavioralSmoke({
      package_creation: { status: 'pass' },
      package_inventory: {
        status: 'failed',
        classification: 'pass',
        behavior_safe: true,
        transition_state: 'undeclared_transition',
      },
      behavioral_smoke: { status: 'not_run' },
    }),
    true,
  );
});

void test('does not execute a structural or not-proven package', () => {
  for (const stage of [
    { status: 'failed', classification: 'structural', behavior_safe: false },
    { status: 'not_proven', classification: 'not_proven', behavior_safe: false },
  ]) {
    assert.equal(
      shouldRunBehavioralSmoke({
        package_creation: { status: 'pass' },
        package_inventory: stage,
        behavioral_smoke: { status: 'not_run' },
      }),
      false,
    );
  }
});

void test('keeps aggregate failure when behavior passes after size-only rejection', () => {
  assert.equal(
    computeOverallStatus({
      package_creation: { status: 'pass' },
      package_inventory: { status: 'failed', classification: 'size_only' },
      behavioral_smoke: { status: 'pass' },
    }),
    'failed',
  );
});

void test('keeps aggregate not-proven when the Test Explorer child is not run or fails', () => {
  const base = {
    package_creation: { status: 'pass' },
    package_inventory: { status: 'pass', behavior_safe: true },
    behavioral_smoke: { status: 'pass' },
    activation_failure_journey: { status: 'not_run' },
    crash_recovery_journey: { status: 'not_run' },
  };
  assert.equal(
    computeOverallStatus({
      ...base,
      test_explorer_journey: { status: 'not_proven', reason: 'child outcome missing' },
    }),
    'not_proven',
  );
  assert.equal(
    computeOverallStatus({
      ...base,
      test_explorer_journey: { status: 'failed', reason: 'child failed' },
    }),
    'failed',
  );
  assert.equal(
    computeOverallStatus({ ...base, test_explorer_journey: { status: 'not_run' } }),
    'pass',
  );
  assert.equal(
    computeOverallStatus({ ...base, test_explorer_journey: { status: 'pass' } }),
    'pass',
  );
});

void test('reports not-proven rather than pass when behavior did not run', () => {
  assert.equal(
    computeOverallStatus({
      package_creation: { status: 'pass' },
      package_inventory: { status: 'pass', classification: 'pass' },
      behavioral_smoke: { status: 'not_run', reason: 'instrument_failure' },
    }),
    'not_proven',
  );
});

function transitionReport(overrides = {}) {
  return {
    schema_version: 'vsix_inventory_transition.v1',
    receipt_kind: 'vsix_inventory_transition',
    candidate_sha: 'a'.repeat(40),
    base_sha: 'b'.repeat(40),
    platform: process.platform,
    architecture: process.arch,
    state: 'transition_required',
    passed: false,
    behavior_safe: true,
    package_policy_class: 'size_only',
    policy_violations: ['file out/extension.js grew from 8 to 10 bytes'],
    declaration_violations: [],
    ...overrides,
  };
}

void test('maps a proven transition to a passing inventory stage', () => {
  const stage = interpretTransitionResult(
    {
      status: 0,
      stdout: JSON.stringify(
        transitionReport({
          state: 'transition_candidate',
          passed: true,
          package_policy_class: 'pass',
          behavior_safe: true,
          policy_violations: [],
        }),
      ),
      stderr: '',
      error: null,
    },
    'a'.repeat(40),
  );
  assert.equal(stage.status, 'pass');
  assert.equal(stage.classification, 'pass');
  assert.equal(stage.behavior_safe, true);
  assert.equal(stage.exit_code, 0);
});

void test('a contradictory zero-exit non-pass classification is not proven', () => {
  // exit 0 with passed:true but a size_only classification satisfies no known
  // branch and must fall to the catch-all rather than being promoted.
  const stage = interpretTransitionResult(
    {
      status: 0,
      stdout: JSON.stringify(
        transitionReport({
          state: 'transition_candidate',
          passed: true,
          package_policy_class: 'size_only',
          behavior_safe: true,
          policy_violations: [],
        }),
      ),
      stderr: '',
      error: null,
    },
    'a'.repeat(40),
  );
  assert.equal(stage.status, 'not_proven');
  assert.equal(stage.behavior_safe, false);
});

void test('maps size-only transition policy red to a safe failed inventory stage', () => {
  const stage = interpretTransitionResult(
    { status: 1, stdout: JSON.stringify(transitionReport()), stderr: '', error: null },
    'a'.repeat(40),
  );
  assert.equal(stage.status, 'failed');
  assert.equal(stage.classification, 'size_only');
  assert.equal(stage.behavior_safe, true);
  assert.equal(stage.transition_state, 'transition_required');
});

void test('rejects a transition receipt for another candidate', () => {
  const stage = interpretTransitionResult(
    {
      status: 1,
      stdout: JSON.stringify(transitionReport({ candidate_sha: 'c'.repeat(40) })),
      stderr: '',
      error: null,
    },
    'a'.repeat(40),
  );
  assert.equal(stage.status, 'not_proven');
  assert.equal(stage.behavior_safe, false);
  assert.match(stage.reason, /candidate SHA/);
});

void test('preserves typed not-proven transition failures', () => {
  const stage = interpretTransitionResult(
    {
      status: 2,
      stdout: JSON.stringify(
        transitionReport({
          state: 'not_proven',
          passed: false,
          behavior_safe: false,
          package_policy_class: 'not_proven',
          reason: 'unable to resolve base',
          policy_violations: [],
        }),
      ),
      stderr: '',
      error: null,
    },
    'a'.repeat(40),
  );
  assert.equal(stage.status, 'not_proven');
  assert.equal(stage.classification, 'not_proven');
  assert.equal(stage.behavior_safe, false);
  assert.equal(stage.reason, 'unable to resolve base');
});

void test('writes a complete receipt through an atomic replacement', () => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-vsix-receipt-'));
  const destination = path.join(directory, 'receipt.json');
  try {
    writeJsonAtomic(destination, { schema_version: 'test.v1', result: 'pass' });
    assert.deepEqual(JSON.parse(fs.readFileSync(destination, 'utf8')), {
      schema_version: 'test.v1',
      result: 'pass',
    });
    assert.deepEqual(fs.readdirSync(directory), ['receipt.json']);
  } finally {
    fs.rmSync(directory, { recursive: true, force: true });
  }
});

function passingReceipt() {
  return {
    stages: {
      package_creation: { status: 'pass' },
      package_inventory: { status: 'pass', classification: 'pass', behavior_safe: true },
      behavioral_smoke: { status: 'pass' },
    },
    instrument_failure: null,
    cleanup_failure: null,
    overall: 'pass',
  };
}

void test('a VSIX deletion failure is persisted and changes the final exit code', () => {
  const receipt = passingReceipt();
  let persisted;

  const exitCode = finalizeSmokeRun(
    '/receipt.json',
    receipt,
    '/extension.vsix',
    () => {},
    () => {
      throw new Error('cannot delete VSIX');
    },
    (_destination, value) => {
      value.overall = computeOverallStatus(
        value.stages,
        value.instrument_failure,
        value.cleanup_failure,
      );
      persisted = structuredClone(value);
    },
  );

  assert.equal(exitCode, 2);
  assert.equal(persisted.overall, 'not_proven');
  assert.deepEqual(persisted.cleanup_failure, { vsix_deletion: 'cannot delete VSIX' });
});

void test('a staged-server restoration failure changes the receipt and exit code', () => {
  const receipt = passingReceipt();
  let persisted;

  const exitCode = finalizeSmokeRun(
    '/receipt.json',
    receipt,
    '/extension.vsix',
    () => {
      throw new Error('cannot restore server');
    },
    () => {},
    (_destination, value) => {
      value.overall = computeOverallStatus(
        value.stages,
        value.instrument_failure,
        value.cleanup_failure,
      );
      persisted = structuredClone(value);
    },
  );

  assert.equal(exitCode, 2);
  assert.equal(persisted.overall, 'not_proven');
  assert.deepEqual(persisted.cleanup_failure, {
    staged_server_restoration: 'cannot restore server',
  });
});

void test('independent cleanup failures are accumulated before receipt persistence', () => {
  const receipt = passingReceipt();
  let persisted;

  const exitCode = finalizeSmokeRun(
    '/receipt.json',
    receipt,
    '/extension.vsix',
    () => {
      throw new Error('restore failed');
    },
    () => {
      throw new Error('delete failed');
    },
    (_destination, value) => {
      value.overall = computeOverallStatus(
        value.stages,
        value.instrument_failure,
        value.cleanup_failure,
      );
      persisted = structuredClone(value);
    },
  );

  assert.equal(exitCode, 2);
  assert.deepEqual(persisted.cleanup_failure, {
    vsix_deletion: 'delete failed',
    staged_server_restoration: 'restore failed',
  });
});

void test('the orchestrator reads the child receipt where the child writes it', () => {
  // The extension-host child nests by source label and platform
  // (firstHourReceipt.test.ts receiptsDir). A flat lookup here silently turns
  // every hosted run not_proven — the 0490e2962 smoke failure.
  //
  // receiptsRoot() anchors the configured root to the host (path.resolve)
  // before nesting and before injecting it into the child environment, so a
  // POSIX-style rooted fixture and a relative fixture must anchor the same
  // way on the expectation side. Joining the raw configured string instead
  // diverges on Windows, where it stays drive-relative while the child env
  // receives the drive-absolute form.
  const { childReceiptPath } = require('./run-local-vsix-smoke');
  const priorRoot = process.env.PERL_LSP_SMOKE_RECEIPTS_DIR;
  const priorLabel = process.env.PERL_LSP_SMOKE_SOURCE_LABEL;
  process.env.PERL_LSP_SMOKE_SOURCE_LABEL = 'unique-test-label';
  try {
    const platformLeg =
      { win32: 'windows', darwin: 'macos', linux: 'linux' }[process.platform] ?? process.platform;
    for (const configuredRoot of ['/fixture/receipts-root', 'fixture/receipts-root']) {
      process.env.PERL_LSP_SMOKE_RECEIPTS_DIR = configuredRoot;
      assert.equal(
        childReceiptPath(),
        path.join(
          path.resolve(configuredRoot),
          'unique-test-label',
          platformLeg,
          'first_hour_vscode_receipt.json',
        ),
      );
    }
  } finally {
    if (priorRoot === undefined) delete process.env.PERL_LSP_SMOKE_RECEIPTS_DIR;
    else process.env.PERL_LSP_SMOKE_RECEIPTS_DIR = priorRoot;
    if (priorLabel === undefined) delete process.env.PERL_LSP_SMOKE_SOURCE_LABEL;
    else process.env.PERL_LSP_SMOKE_SOURCE_LABEL = priorLabel;
  }
});

const identityFixtureRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'current-leaf-identity-'));
after(() => fs.rmSync(identityFixtureRoot, { recursive: true, force: true }));
const isolatedExtensionsRoot = path.join(identityFixtureRoot, 'extensions');
const installedExtensionRoot = path.join(isolatedExtensionsRoot, 'extension');
fs.mkdirSync(installedExtensionRoot, { recursive: true });
const inputServerFile = path.join(identityFixtureRoot, 'server');
const installedServerFile = path.join(installedExtensionRoot, 'server');
const inputVsixFile = path.join(identityFixtureRoot, 'candidate.vsix');
fs.writeFileSync(inputServerFile, 'known-server');
fs.writeFileSync(installedServerFile, 'known-server');
fs.writeFileSync(inputVsixFile, 'known-vsix');
const observedInputServer = observeSmokeArtifact(inputServerFile);
const observedInputVsix = observeSmokeArtifact(inputVsixFile);
function installedIdentity() {
  const selected = observeSmokeArtifact(installedServerFile);
  return {
    schema_version: 'installed_lsp_vsix_bytes.v1',
    extension_root: installedExtensionRoot,
    extensions_root: isolatedExtensionsRoot,
    before_provider: selected,
    after_restart: selected,
    after_shutdown: selected,
    vsix_before: observedInputVsix,
    vsix_after: observedInputVsix,
  };
}
function selectedMetrics() {
  return {
    binary_resolution_status: 'ok',
    binary_resolution_source: 'bundled',
    binary_resolution_path: installedServerFile,
    server_start_status: 'ok',
    initialize_status: 'ok',
  };
}

const CHILD_SUBJECT = {
  expectedRevision: 'a'.repeat(40),
  expectedVsixSha256: observedInputVsix.sha256,
  expectedServerObservation: observedInputServer,
  expectedVsixObservation: observedInputVsix,
  expectedExtensionsRoot: isolatedExtensionsRoot,
  expectedServerSourceSha: 'a'.repeat(40),
  expectedVscodeVersion: 'stable',
  expectedSourceLabel: 'hosted-linux-current-source',
};

function childReceipt(overrides = {}, environmentOverrides = {}) {
  return {
    outcome: 'completed',
    failures: [],
    installed_byte_identity: installedIdentity(),
    startup: { language_client: selectedMetrics() },
    lifecycle: { restart: { language_client: selectedMetrics() } },
    environment: {
      source_revision: CHILD_SUBJECT.expectedRevision,
      server_source_revision: CHILD_SUBJECT.expectedServerSourceSha,
      vsix_sha256: CHILD_SUBJECT.expectedVsixSha256,
      requested_vscode_version: CHILD_SUBJECT.expectedVscodeVersion,
      // The launched runtime identity the extension host actually observed;
      // the requested selector alone never proves the host.
      vscode_version: '1.130.2',
      extension_id: 'EffortlessMetrics.perl-lsp-rs',
      ...environmentOverrides,
    },
    ...overrides,
  };
}

/**
 * @param {any} receipt
 * @param {{
 *   present?: boolean,
 *   accessibilityExpectation?: ReturnType<
 *     typeof import('./run-local-vsix-smoke').buildAccessibilityExpectation
 *   > | null,
 * }} [options]
 */
function validateChild(receipt, { present = true, accessibilityExpectation = null } = {}) {
  return validateChildSmokeReceipt({
    ...CHILD_SUBJECT,
    receiptFile: '/fixture/first_hour_vscode_receipt.json',
    exists: () => present,
    readFile: () => JSON.stringify(receipt),
    accessibilityExpectation,
  });
}

/**
 * A stand-in for the compiled inventory expectation. The real validator is
 * proven in the extension unit suite; here the plumbing (presence, digest
 * binding, VSIX binding, structural-error propagation) is what is challenged.
 */
function fakeAccessibilityExpectation(overrides = {}) {
  return {
    inventory: {
      schema_version: 'vscode_accessibility_inventory.v1',
      surfaces: [{ surface_id: 'workspace_status' }, { surface_id: 'pod_preview' }],
    },
    digest: 'a'.repeat(64),
    validate: (receipt, inventory) => {
      const ids = inventory.surfaces.map((surface) => surface.surface_id);
      const rowIds = (receipt.surfaces ?? []).map((row) => row.surface_id);
      return ids
        .filter((id) => !rowIds.includes(id))
        .map((id) => `receipt is missing a row for inventory surface: ${id}`);
    },
    ...overrides,
  };
}

function boundAccessibilitySection(overrides = {}) {
  return {
    schema_version: 'vscode_accessibility.v1',
    candidate: {
      vsix_version: '0.18.0',
      vsix_sha256: CHILD_SUBJECT.expectedVsixSha256,
      vscode_version: '1.130.2',
      // The child records its own process.platform, which is this host's.
      platform: process.platform,
      inventory_digest: 'a'.repeat(64),
    },
    surfaces: [
      {
        surface_id: 'workspace_status',
        keyboard: 'pass',
        semantic_labels: 'pass',
        screen_reader: 'not_proven',
        high_contrast: 'not_proven',
        zoom_reflow: 'not_proven',
      },
      {
        surface_id: 'pod_preview',
        keyboard: 'pass',
        semantic_labels: 'pass',
        screen_reader: 'not_proven',
        high_contrast: 'not_proven',
        zoom_reflow: 'not_proven',
      },
    ],
    limitations: ['bounded manual screen-reader run still owed'],
    verdict: 'bounded',
    ...overrides,
  };
}

void test('a child receipt bound to this run admits behavioral proof', () => {
  const result = validateChild(childReceipt());
  assert.equal(result.ok, true);
});

const snapshotVsixFile = path.join(identityFixtureRoot, 'snapshot', 'candidate.vsix');
fs.mkdirSync(path.dirname(snapshotVsixFile));
fs.copyFileSync(inputVsixFile, snapshotVsixFile);
const observedSnapshotVsix = observeSmokeArtifact(snapshotVsixFile);
// The published runner removes its owned snapshot before the parent reads the receipt.
fs.rmSync(snapshotVsixFile);
function snapshotChildReceipt() {
  const receipt = childReceipt();
  receipt.installed_byte_identity.vsix_before = observedSnapshotVsix;
  receipt.installed_byte_identity.vsix_after = observedSnapshotVsix;
  return receipt;
}

void test('a cleaned-up private VSIX snapshot binds the parent-owned package bytes', () => {
  assert.notEqual(observedSnapshotVsix.path, observedInputVsix.path);
  assert.equal(fs.existsSync(snapshotVsixFile), false);
  const result = validateChild(snapshotChildReceipt());
  assert.equal(result.ok, true, result.ok ? '' : result.violations.join('; '));
});

for (const name of ['different digest', 'different size', 'relative path', 'missing path']) {
  void test(`a private VSIX snapshot receipt rejects ${name}`, () => {
    const receipt = snapshotChildReceipt();
    const observation = { ...observedSnapshotVsix };
    if (name === 'different digest') observation.sha256 = 'd'.repeat(64);
    else if (name === 'different size') observation.size += 1;
    else if (name === 'relative path') observation.path = 'candidate.vsix';
    else Reflect.deleteProperty(observation, 'path');
    receipt.installed_byte_identity.vsix_before = observation;
    receipt.installed_byte_identity.vsix_after = observation;
    const result = validateChild(receipt);
    assert.equal(result.ok, false);
    assert.match(result.violations.join('; '), /installed byte identity/);
  });
}

void test('a private VSIX snapshot cannot change paths between receipt phases', () => {
  const receipt = snapshotChildReceipt();
  receipt.installed_byte_identity.vsix_after = observedInputVsix;
  const result = validateChild(receipt);
  assert.equal(result.ok, false);
  assert.match(result.violations.join('; '), /installed byte identity/);
});

for (const field of ['sha256', 'size']) {
  void test(`a private VSIX snapshot cannot change ${field} after the initial observation`, () => {
    const receipt = snapshotChildReceipt();
    receipt.installed_byte_identity.vsix_after =
      field === 'sha256'
        ? { ...observedSnapshotVsix, sha256: 'd'.repeat(64) }
        : { ...observedSnapshotVsix, size: observedSnapshotVsix.size + 1 };
    const result = validateChild(receipt);
    assert.equal(result.ok, false);
    assert.match(result.violations.join('; '), /installed byte identity/);
  });
}

for (const mutation of ['replacement', 'deletion']) {
  void test(`a private VSIX snapshot cannot hide parent package ${mutation}`, () => {
    try {
      if (mutation === 'replacement') fs.writeFileSync(inputVsixFile, 'different-vsix');
      else fs.rmSync(inputVsixFile);
      const result = validateChild(snapshotChildReceipt());
      assert.equal(result.ok, false);
      assert.match(result.violations.join('; '), /installed byte identity/);
    } finally {
      fs.writeFileSync(inputVsixFile, 'known-vsix');
    }
  });
}

void test('a missing child receipt is never behavioral proof', () => {
  const result = validateChild(childReceipt(), { present: false });
  assert.equal(result.ok, false);
  assert.match(result.violations.join('; '), /did not write a first-hour receipt/);
});

void test('a child receipt from another source revision is rejected', () => {
  const result = validateChild(childReceipt({}, { source_revision: 'c'.repeat(40) }));
  assert.equal(result.ok, false);
  assert.match(result.violations.join('; '), /source revision .* is not the smoke subject/);
});

void test('a child receipt describing a different VSIX is rejected', () => {
  const result = validateChild(childReceipt({}, { vsix_sha256: 'd'.repeat(64) }));
  assert.equal(result.ok, false);
  assert.match(result.violations.join('; '), /VSIX digest .* is not the package this run created/);
});

void test('a child receipt with no VSIX digest is rejected', () => {
  const result = validateChild(childReceipt({}, { vsix_sha256: null }));
  assert.equal(result.ok, false);
  assert.match(result.violations.join('; '), /VSIX digest/);
});

void test('a child receipt from another server build is rejected', () => {
  const result = validateChild(childReceipt({}, { server_source_revision: 'e'.repeat(40) }));
  assert.equal(result.ok, false);
  assert.match(result.violations.join('; '), /server source revision .* is not the staged server/);
});

void test('a child receipt from another matrix leg is rejected', () => {
  const result = validateChild(childReceipt({}, { requested_vscode_version: '1.125.0' }));
  assert.equal(result.ok, false);
  assert.match(result.violations.join('; '), /VS Code version .* is not this matrix leg/);
});

void test('a child receipt without the launched runtime version is rejected', () => {
  const result = validateChild(childReceipt({}, { vscode_version: undefined }));
  assert.equal(result.ok, false);
  assert.match(result.violations.join('; '), /launched VS Code runtime version/);
});

void test('a concrete leg rejects a different launched runtime version', () => {
  const concrete = {
    ...CHILD_SUBJECT,
    expectedVscodeVersion: '1.125.0',
    receiptFile: '/fixture/first_hour_vscode_receipt.json',
    exists: () => true,
  };
  const mismatched = validateChildSmokeReceipt({
    ...concrete,
    readFile: () =>
      JSON.stringify(
        childReceipt({}, { requested_vscode_version: '1.125.0', vscode_version: '1.126.0' }),
      ),
  });
  assert.equal(mismatched.ok, false);
  assert.match(mismatched.violations.join('; '), /launched VS Code .* requested the concrete/);

  const matched = validateChildSmokeReceipt({
    ...concrete,
    readFile: () =>
      JSON.stringify(
        childReceipt({}, { requested_vscode_version: '1.125.0', vscode_version: '1.125.0' }),
      ),
  });
  assert.equal(matched.ok, true);
});

void test('a non-terminal or failing child receipt is rejected', () => {
  const incomplete = validateChild(childReceipt({ outcome: 'aborted' }));
  assert.equal(incomplete.ok, false);
  assert.match(incomplete.violations.join('; '), /outcome .* not completed/);

  const failed = validateChild(childReceipt({ failures: ['activation timed out'] }));
  assert.equal(failed.ok, false);
  assert.match(failed.violations.join('; '), /reported failures/);
});

void test('a malformed child receipt is rejected rather than parsed optimistically', () => {
  const result = validateChildSmokeReceipt({
    ...CHILD_SUBJECT,
    receiptFile: '/fixture/first_hour_vscode_receipt.json',
    exists: () => true,
    readFile: () => 'not json',
  });
  assert.equal(result.ok, false);
  assert.match(result.violations.join('; '), /was not valid JSON/);
});

void test('a bound accessibility receipt admits behavioral proof', () => {
  const result = validateChild(childReceipt({ accessibility: boundAccessibilitySection() }), {
    accessibilityExpectation: fakeAccessibilityExpectation(),
  });
  assert.equal(result.ok, true);
});

void test('a completed receipt without the accessibility section is rejected', () => {
  const result = validateChild(childReceipt(), {
    accessibilityExpectation: fakeAccessibilityExpectation(),
  });
  assert.equal(result.ok, false);
  assert.match(result.violations.join('; '), /does not record the installed accessibility receipt/);
});

void test('an accessibility receipt naming another inventory contract is rejected', () => {
  const result = validateChild(
    childReceipt({
      accessibility: boundAccessibilitySection({
        candidate: {
          vsix_version: '0.18.0',
          vsix_sha256: CHILD_SUBJECT.expectedVsixSha256,
          vscode_version: '1.130.2',
          platform: 'linux',
          inventory_digest: 'c'.repeat(64),
        },
      }),
    }),
    { accessibilityExpectation: fakeAccessibilityExpectation() },
  );
  assert.equal(result.ok, false);
  assert.match(
    result.violations.join('; '),
    /accessibility receipt inventory digest does not bind this run/,
  );
});

void test('an accessibility receipt describing another VSIX is rejected', () => {
  const result = validateChild(
    childReceipt({
      accessibility: boundAccessibilitySection({
        candidate: {
          vsix_version: '0.18.0',
          vsix_sha256: 'd'.repeat(64),
          vscode_version: '1.130.2',
          platform: 'linux',
          inventory_digest: 'a'.repeat(64),
        },
      }),
    }),
    { accessibilityExpectation: fakeAccessibilityExpectation() },
  );
  assert.equal(result.ok, false);
  assert.match(
    result.violations.join('; '),
    /accessibility receipt VSIX digest is not this run's package/,
  );
});

void test('an accessibility receipt naming another VS Code host is rejected', () => {
  const result = validateChild(
    childReceipt({
      accessibility: boundAccessibilitySection({
        candidate: {
          ...boundAccessibilitySection().candidate,
          vscode_version: '1.125.0',
        },
      }),
    }),
    { accessibilityExpectation: fakeAccessibilityExpectation() },
  );
  assert.equal(result.ok, false);
  assert.match(
    result.violations.join('; '),
    /accessibility receipt candidate VS Code version is not this run's host/,
  );
});

void test('an accessibility receipt naming another platform is rejected', () => {
  const result = validateChild(
    childReceipt({
      accessibility: boundAccessibilitySection({
        candidate: {
          ...boundAccessibilitySection().candidate,
          platform: process.platform === 'linux' ? 'darwin' : 'linux',
        },
      }),
    }),
    { accessibilityExpectation: fakeAccessibilityExpectation() },
  );
  assert.equal(result.ok, false);
  assert.match(
    result.violations.join('; '),
    /accessibility receipt candidate platform is not this run's host/,
  );
});

void test('structural accessibility receipt errors are propagated as violations', () => {
  const result = validateChild(
    childReceipt({
      accessibility: boundAccessibilitySection({
        surfaces: [boundAccessibilitySection().surfaces[0]],
      }),
    }),
    { accessibilityExpectation: fakeAccessibilityExpectation() },
  );
  assert.equal(result.ok, false);
  assert.match(
    result.violations.join('; '),
    /accessibility receipt: receipt is missing a row for inventory surface: pod_preview/,
  );
});

void test('an accessibility receipt with the wrong schema is rejected', () => {
  const result = validateChild(
    childReceipt({
      accessibility: boundAccessibilitySection({ schema_version: 'vscode_accessibility.v2' }),
    }),
    { accessibilityExpectation: fakeAccessibilityExpectation() },
  );
  assert.equal(result.ok, false);
  assert.match(result.violations.join('; '), /accessibility receipt schema is not/);
});

void test('an unavailable host-resolution receipt is not a product smoke failure', () => {
  const hostFailure = {
    schema_version: 1,
    outcome: 'blocked',
    stage: 'vscode_host_resolution',
    requested_version: '1.125.0',
    platform: 'linux',
    arch: 'x64',
    disposition: 'unavailable',
    error: 'VS Code release 1.125.0 was not found',
  };
  const result = interpretBehavioralSmokeExit({
    status: 1,
    receiptsRoot: '/fixture',
    exists: (file) => file.endsWith('vscode_host_resolution_failure.json'),
    readFile: () => JSON.stringify(hostFailure),
  });
  assert.equal(result.status, 'not_proven');
  assert.equal(result.reason, 'vscode_host_resolution_unavailable');
  assert.equal(result.reason.includes('published_extension_smoke_failed'), false);
  assert.ok(result.host_resolution);
  assert.equal(result.host_resolution.requested_version, '1.125.0');
  assert.equal(result.host_resolution.requested_version, hostFailure.requested_version);
  assert.notEqual(result.host_resolution.requested_version, 'stable');
});

void test('a typed unsupported-platform child exit stays not_proven without a receipt', () => {
  const receiptRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-platform-unwritable-'));
  try {
    const result = interpretBehavioralSmokeExit({
      status: 2,
      candidateBound: true,
      platform: 'darwin',
      receiptsRoot: receiptRoot,
      exists: () => false,
    });
    assert.equal(result.status, 'not_proven');
    assert.equal(result.reason, 'candidate_bound_platform_unavailable');
  } finally {
    fs.rmSync(receiptRoot, { recursive: true, force: true });
  }
});

void test('a partial Windows candidate-bound exit 2 remains not proven', () => {
  const result = interpretBehavioralSmokeExit({
    status: 2,
    candidateBound: true,
    platform: 'win32',
    receiptsRoot: path.join(os.tmpdir(), 'perl-lsp-windows-candidate-exit-does-not-exist'),
  });
  assert.equal(result.status, 'not_proven');
  assert.equal(result.reason, 'candidate_bound_platform_unavailable');
});

void test('a standalone first-hour SHA does not make Windows exit 2 a candidate boundary', () => {
  const standalone = { PERL_LSP_CURRENT_SOURCE_SHA: 'a'.repeat(40) };
  assert.equal(hasCandidateIdentity(standalone), false);
  const result = interpretBehavioralSmokeExit({
    status: 2,
    candidateBound: hasCandidateIdentity(standalone),
    platform: 'win32',
    receiptsRoot: path.join(os.tmpdir(), 'perl-lsp-windows-first-hour-exit-does-not-exist'),
  });
  assert.equal(result.status, 'failed');
  assert.equal(result.reason, 'published_extension_smoke_failed');
  assert.equal(hasCandidateIdentity({ ...standalone, PERL_LSP_CANDIDATE_ID: 'partial' }), true);
});

void test('a complete Windows candidate-bound exit 2 remains a product failure', () => {
  const result = interpretBehavioralSmokeExit({
    status: 2,
    candidateBound: true,
    completeCandidateIdentity: true,
    platform: 'win32',
    receiptsRoot: path.join(os.tmpdir(), 'perl-lsp-windows-complete-candidate-exit-does-not-exist'),
  });
  assert.equal(result.status, 'failed');
  assert.equal(result.reason, 'published_extension_smoke_failed');
});

void test('the typed unsupported-platform exit is failure outside its bound platform case', () => {
  for (const input of [
    { candidateBound: false, platform: 'win32' },
    { candidateBound: true, platform: 'linux' },
  ]) {
    const result = interpretBehavioralSmokeExit({
      status: 2,
      ...input,
      receiptsRoot: '/fixture',
      exists: () => false,
    });
    assert.equal(result.status, 'failed');
    assert.equal(result.reason, 'published_extension_smoke_failed');
  }
});

void test('a spawn error is explicitly classified as not_proven', () => {
  const result = interpretBehavioralSmokeExit({
    status: null,
    spawnError: new Error('spawn failed'),
    receiptsRoot: '/fixture',
    exists: () => false,
  });
  assert.equal(result.status, 'not_proven');
  assert.equal(result.reason, 'spawn failed');
});

void test('a spawn error takes precedence over the typed platform exit', () => {
  const result = interpretBehavioralSmokeExit({
    status: 2,
    spawnError: new Error('spawn failed before exit'),
    candidateBound: true,
    platform: 'win32',
    receiptsRoot: '/fixture',
    exists: () => false,
  });
  assert.equal(result.status, 'not_proven');
  assert.equal(result.reason, 'spawn failed before exit');
  assert.equal(result.exit_code, null);
});

void test('a compiler exit 2 is kept separate from the typed child platform exit', () => {
  const calls = [];
  const result = runPublishedSmoke({}, (file, args) => {
    calls.push({ file, args });
    return { pid: 1, status: 2, signal: null, output: [], stdout: '', stderr: '' };
  });
  assert.equal(result.phase, 'compile');
  assert.equal(result.result.status, 2);
  assert.equal(calls.length, 1);
  assert.match(calls[0].args[0], /governed-tsc\.js$/);
});

void test('a child exit 2 is returned only after compilation succeeds', () => {
  const calls = [];
  const result = runPublishedSmoke({}, (file, args) => {
    calls.push({ file, args });
    return {
      pid: 1,
      status: calls.length === 1 ? 0 : 2,
      signal: null,
      output: [],
      stdout: '',
      stderr: '',
    };
  });
  assert.equal(result.phase, 'child');
  assert.equal(result.result.status, 2);
  assert.equal(calls.length, 2);
  assert.match(calls[1].args[0], /out[\\/]test[\\/]published[\\/]runPublishedSmoke\.js$/);
});

void test('network, cache, and runner host failures keep the host-resolution boundary', () => {
  for (const disposition of ['network', 'cache', 'runner']) {
    const result = interpretBehavioralSmokeExit({
      status: 1,
      receiptsRoot: '/fixture',
      exists: (file) => file.endsWith('vscode_host_resolution_failure.json'),
      readFile: () =>
        JSON.stringify({
          schema_version: 1,
          outcome: 'blocked',
          stage: 'vscode_host_resolution',
          requested_version: 'stable',
          disposition,
          error: `${disposition} failure`,
        }),
    });
    assert.equal(result.status, 'failed');
    assert.equal(result.reason, `vscode_host_resolution_${disposition}`);
    assert.ok(result.host_resolution);
    assert.equal(result.host_resolution.requested_version, 'stable');
  }
});

void test('a smoke failure without a host-resolution receipt remains a product failure', () => {
  const result = interpretBehavioralSmokeExit({
    status: 1,
    receiptsRoot: '/fixture',
    exists: () => false,
    readFile: () => {
      throw new Error('host receipt should not be read when absent');
    },
  });
  assert.equal(result.status, 'failed');
  assert.equal(result.reason, 'published_extension_smoke_failed');
  assert.equal('host_resolution' in result, false);
});

void test('1.125.0 and stable host-resolution receipts keep independent requested identity', () => {
  const readDisposition = (requested) =>
    interpretBehavioralSmokeExit({
      status: 1,
      receiptsRoot: '/fixture',
      exists: () => true,
      readFile: () =>
        JSON.stringify({
          schema_version: 1,
          outcome: 'blocked',
          stage: 'vscode_host_resolution',
          requested_version: requested,
          disposition: 'unavailable',
          error: `${requested} was not found`,
        }),
    });
  const minimum = readDisposition('1.125.0');
  const stable = readDisposition('stable');
  assert.ok(minimum.host_resolution);
  assert.ok(stable.host_resolution);
  assert.equal(minimum.host_resolution.requested_version, '1.125.0');
  assert.equal(stable.host_resolution.requested_version, 'stable');
  assert.notEqual(
    minimum.host_resolution.requested_version,
    stable.host_resolution.requested_version,
  );
});

void test('an unavailable host-resolution stage is not an overall product failure', () => {
  assert.equal(
    computeOverallStatus({
      package_creation: { status: 'pass' },
      package_inventory: { status: 'pass', classification: 'pass' },
      behavioral_smoke: {
        status: 'not_proven',
        reason: 'vscode_host_resolution_unavailable',
      },
    }),
    'not_proven',
  );
});

void test('a malformed host-resolution receipt stays a host boundary, not a product failure', () => {
  const result = interpretBehavioralSmokeExit({
    status: 1,
    receiptsRoot: '/fixture',
    exists: () => true,
    readFile: () => 'not json',
  });
  assert.equal(result.status, 'not_proven');
  assert.equal(result.reason, 'vscode_host_resolution_receipt_invalid');
  assert.equal(result.reason.includes('published_extension_smoke_failed'), false);
});

void test('a child receipt without environment identity is rejected', () => {
  const result = validateChildSmokeReceipt({
    ...CHILD_SUBJECT,
    receiptFile: '/fixture/first_hour_vscode_receipt.json',
    exists: () => true,
    readFile: () => JSON.stringify({ outcome: 'completed', failures: [] }),
  });
  assert.equal(result.ok, false);
  assert.match(result.violations.join('; '), /missing its environment identity/);
});

void test('activation-failure journey stage is required for an overall pass', () => {
  const passingBase = {
    package_creation: { status: 'pass' },
    package_inventory: { status: 'pass', classification: 'pass', behavior_safe: true },
    behavioral_smoke: { status: 'pass' },
  };
  assert.equal(
    computeOverallStatus({ ...passingBase, activation_failure_journey: { status: 'pass' } }),
    'pass',
  );
  assert.equal(
    computeOverallStatus({
      ...passingBase,
      activation_failure_journey: { status: 'not_run', reason: 'not_started' },
    }),
    'pass',
    'a not_run journey (upstream package block) inherits the upstream verdict',
  );
  assert.equal(
    computeOverallStatus({
      ...passingBase,
      activation_failure_journey: { status: 'not_proven', reason: 'child receipts missing' },
    }),
    'not_proven',
  );
  assert.equal(
    computeOverallStatus({
      ...passingBase,
      activation_failure_journey: { status: 'failed', reason: 'leg failed' },
    }),
    'failed',
  );
});

void test('activation-failure leg env arms only the failure leg with the fault', () => {
  const context = {
    vsixPath: '/tmp/perl-lsp-rs-0.17.0.vsix',
    vsixSha256: 'a'.repeat(64),
    revision: 'r'.repeat(40),
    serverSourceRevision: 'r'.repeat(40),
    workspacePath: '/tmp/workspace',
    userDataDir: '/tmp/profile/user-data',
    extensionsDir: '/tmp/profile/extensions',
  };
  const failureEnv = activationFailureLegEnv(
    {
      PERL_LSP_CURRENT_SOURCE_SMOKE: '1',
      PERL_LSP_PACKAGED_BUNDLE_SMOKE: '1',
      PERL_LSP_FIRST_HOUR_SERVER_PATH: '/ambient/server',
      PERL_LSP_CURRENT_SOURCE_SHA: 'c'.repeat(40),
      PERL_LSP_CANDIDATE_ID: 'ambient-candidate',
      PERL_LSP_ARTIFACT_SET_ID: 'ambient-artifacts',
      PERL_LSP_CANDIDATE_ARTIFACT_MANIFEST: '{}',
      PERL_LSP_CONSTRUCT_CANDIDATE_MANIFEST: '1',
      PERL_LSP_EXTENSION_TEST_FAIL_ACTIVATION_PHASE: 'stale-from-outer-env',
    },
    'failure',
    true,
    context,
  );
  assert.equal(failureEnv.PERL_LSP_ACTIVATION_FAILURE_SMOKE, '1');
  assert.equal(failureEnv.PERL_LSP_ACTIVATION_FAILURE_LEG, 'failure');
  assert.equal(failureEnv.PERL_LSP_EXTENSION_TEST_FAIL_ACTIVATION_PHASE, 'debugger');
  assert.equal(failureEnv.PERL_LSP_PUBLISHED_EXTENSION_SOURCE, 'vsix');
  assert.equal(failureEnv.PERL_LSP_PUBLISHED_VSIX_PATH, context.vsixPath);
  assert.equal(failureEnv.PERL_LSP_SMOKE_USER_DATA_DIR, context.userDataDir);
  assert.equal(failureEnv.PERL_LSP_SMOKE_EXTENSIONS_DIR, context.extensionsDir);
  assert.equal(failureEnv.PERL_LSP_CURRENT_SOURCE_SMOKE, undefined);
  assert.equal(failureEnv.PERL_LSP_PACKAGED_BUNDLE_SMOKE, undefined);
  assert.equal(failureEnv.PERL_LSP_FIRST_HOUR_SERVER_PATH, undefined);
  assert.equal(
    failureEnv.PERL_LSP_CURRENT_SOURCE_SHA,
    undefined,
    'candidate-bound mode is Linux-only and must not leak into the journey legs',
  );
  for (const key of [
    'PERL_LSP_CANDIDATE_ID',
    'PERL_LSP_ARTIFACT_SET_ID',
    'PERL_LSP_CANDIDATE_ARTIFACT_MANIFEST',
    'PERL_LSP_CONSTRUCT_CANDIDATE_MANIFEST',
  ])
    assert.equal(failureEnv[key], undefined);

  // Base env deliberately carries the fault variable: the retry leg must
  // REMOVE it, so deleting the else-branch cleanup would fail this assertion.
  const retryEnv = activationFailureLegEnv(
    { PERL_LSP_EXTENSION_TEST_FAIL_ACTIVATION_PHASE: 'leaked-from-outer-env' },
    'retry',
    false,
    context,
  );
  assert.equal(retryEnv.PERL_LSP_ACTIVATION_FAILURE_LEG, 'retry');
  assert.equal(retryEnv.PERL_LSP_EXTENSION_TEST_FAIL_ACTIVATION_PHASE, undefined);
});

function recoveryChild(leg, overrides = {}) {
  return {
    schema_version: 'vscode_activation_recovery_leg.v1',
    leg,
    verdict: 'pass',
    candidate: {
      vsix_sha256: 'v'.repeat(64),
      bundled_server: { sha256: 's'.repeat(64) },
      extension_version: '0.17.0',
    },
    observations: {},
    ...overrides,
  };
}

void test('activation recovery child receipts must bind this run exactly', () => {
  const files = new Map([
    ['/receipts/failure.json', JSON.stringify(recoveryChild('failure'))],
    ['/receipts/retry.json', JSON.stringify(recoveryChild('retry'))],
  ]);
  const bound = validateActivationRecoveryChildReceipts({
    failureReceiptFile: '/receipts/failure.json',
    retryReceiptFile: '/receipts/retry.json',
    expectedVsixSha256: 'v'.repeat(64),
    expectedBundledServerSha256: 's'.repeat(64),
    expectedExtensionVersion: '0.17.0',
    exists: (file) => files.has(file),
    readFile: (file) => files.get(file) ?? '',
  });
  assert.equal(bound.ok, true);

  const wrongVsix = validateActivationRecoveryChildReceipts({
    failureReceiptFile: '/receipts/failure.json',
    retryReceiptFile: '/receipts/retry.json',
    expectedVsixSha256: 'w'.repeat(64),
    expectedBundledServerSha256: 's'.repeat(64),
    expectedExtensionVersion: '0.17.0',
    exists: (file) => files.has(file),
    readFile: (file) => files.get(file) ?? '',
  });
  assert.equal(wrongVsix.ok, false);
  assert.match(wrongVsix.violations.join('; '), /VSIX digest .* is not this run's package/);

  const rejectionBranches = (overrides, pattern) => {
    const files = new Map([
      ['/receipts/failure.json', JSON.stringify(recoveryChild('failure', overrides.failure || {}))],
      ['/receipts/retry.json', JSON.stringify(recoveryChild('retry', overrides.retry || {}))],
    ]);
    const result = validateActivationRecoveryChildReceipts({
      failureReceiptFile: '/receipts/failure.json',
      retryReceiptFile: '/receipts/retry.json',
      expectedVsixSha256: 'v'.repeat(64),
      expectedBundledServerSha256: 's'.repeat(64),
      expectedExtensionVersion: '0.17.0',
      exists: (file) => files.has(file),
      readFile: (file) => files.get(file) ?? '',
    });
    assert.equal(result.ok, false);
    assert.match(result.violations.join('; '), pattern);
  };
  rejectionBranches({ failure: { schema_version: 'other.v1' } }, /schema is/);
  rejectionBranches({ failure: { leg: 'retry' } }, /records leg/);
  rejectionBranches({ failure: { verdict: 'failed' } }, /verdict is/);
  rejectionBranches({ failure: { candidate: { vsix_sha256: 'x'.repeat(64) } } }, /VSIX digest/);
  rejectionBranches(
    { failure: { candidate: { bundled_server: { sha256: 'x'.repeat(64) } } } },
    /bundled-server digest/,
  );
  rejectionBranches(
    { failure: { candidate: { extension_version: '9.9.9' } } },
    /extension version/,
  );

  const missing = validateActivationRecoveryChildReceipts({
    failureReceiptFile: '/receipts/missing.json',
    retryReceiptFile: '/receipts/retry.json',
    expectedVsixSha256: 'v'.repeat(64),
    expectedBundledServerSha256: 's'.repeat(64),
    expectedExtensionVersion: '0.17.0',
    exists: () => false,
    readFile: () => '',
  });
  assert.equal(missing.ok, false);
  assert.match(missing.violations.join('; '), /failure leg did not write its journey receipt/);
});

void test('the joined activation recovery receipt is fail-closed', () => {
  const baseInput = {
    vsixSha256: 'v'.repeat(64),
    extensionVersion: '0.17.0',
    bundledServerSha256: 's'.repeat(64),
    serverSourceRevision: 'r'.repeat(40),
    repositorySha: 'r'.repeat(40),
    vscodeVersion: 'stable',
    workspaceFixtureSha256: 'f'.repeat(64),
    violations: [],
    legExitCodes: { failure: 0, retry: 0 },
  };
  const failureChild = recoveryChild('failure', {
    observations: {
      bundled_server_processes_after_failure: [],
      bundled_server_processes_after_demand_window: [],
      crash_budget_evidence: ['no bundled-server process at any scan'],
    },
  });
  const retryChild = recoveryChild('retry', {
    observations: {
      bundled_server_processes_running: ['<installed>/bin/win32-x64/perllsp.exe'],
      bundled_server_processes_after_second_demand: ['<installed>/bin/win32-x64/perllsp.exe'],
      bundled_server_processes_after_stop: [],
      stop_seam: 'stopped',
    },
  });

  const passReceipt = composeActivationRecoveryReceipt({
    ...baseInput,
    failure: failureChild,
    retry: retryChild,
    postHostExitProcesses: [],
  });
  assert.equal(passReceipt.schema_version, 'vscode_activation_recovery.v1');
  assert.equal(passReceipt.verdict, 'pass');
  assert.equal(passReceipt.failure.cleanup, 'pass');
  assert.equal(passReceipt.failure.process_remaining, false);
  assert.equal(passReceipt.failure.crash_budget_consumed, false);
  assert.equal(passReceipt.retry.activation, 'pass');
  assert.equal(passReceipt.retry.duplicate_resources, 0);
  assert.equal(passReceipt.deactivation, 'pass');

  const survivor = composeActivationRecoveryReceipt({
    ...baseInput,
    failure: failureChild,
    retry: retryChild,
    postHostExitProcesses: ['<installed>/bin/win32-x64/perllsp.exe'],
  });
  assert.equal(survivor.verdict, 'failed');
  assert.equal(survivor.deactivation, 'failed');

  const unbound = composeActivationRecoveryReceipt({
    ...baseInput,
    violations: ['the retry leg did not write its journey receipt'],
    failure: failureChild,
    retry: null,
    postHostExitProcesses: [],
  });
  assert.equal(unbound.verdict, 'not_proven');
  assert.equal(unbound.retry.activation, 'not_proven');
  assert.equal(unbound.deactivation, 'not_proven');

  const duplicates = composeActivationRecoveryReceipt({
    ...baseInput,
    failure: failureChild,
    retry: recoveryChild('retry', {
      observations: {
        bundled_server_processes_running: ['a', 'b'],
        bundled_server_processes_after_second_demand: ['a', 'b'],
        bundled_server_processes_after_stop: [],
      },
    }),
    postHostExitProcesses: [],
  });
  // Two observed processes at both windows is ONE duplicate (max, not sum).
  assert.equal(duplicates.retry.duplicate_resources, 1);

  const absentStopObservation = composeActivationRecoveryReceipt({
    ...baseInput,
    failure: failureChild,
    // Every observation present except the post-stop scan: missing evidence
    // must degrade the deactivation row and verdict to not_proven.
    retry: recoveryChild('retry', {
      observations: {
        bundled_server_processes_running: ['<installed>/bin/perllsp.exe'],
        bundled_server_processes_after_second_demand: ['<installed>/bin/perllsp.exe'],
      },
    }),
    legExitCodes: { failure: 0, retry: 0 },
    postHostExitProcesses: [],
  });
  assert.equal(absentStopObservation.deactivation, 'not_proven');
  assert.equal(absentStopObservation.verdict, 'not_proven');

  const unobservedDuplicates = composeActivationRecoveryReceipt({
    ...baseInput,
    failure: failureChild,
    retry: recoveryChild('retry', {
      observations: { bundled_server_processes_after_stop: [] },
    }),
    postHostExitProcesses: [],
  });
  assert.equal(unobservedDuplicates.retry.duplicate_resources, 'not_proven');
});

void test('a nonzero leg exit code cannot stand behind a passing joined verdict', () => {
  const baseInput = {
    vsixSha256: 'v'.repeat(64),
    extensionVersion: '0.17.0',
    bundledServerSha256: 's'.repeat(64),
    serverSourceRevision: 'r'.repeat(40),
    repositorySha: 'r'.repeat(40),
    vscodeVersion: 'stable',
    workspaceFixtureSha256: 'f'.repeat(64),
    violations: [],
  };
  const failureChild = recoveryChild('failure', {
    observations: {
      bundled_server_processes_after_failure: [],
      bundled_server_processes_after_demand_window: [],
    },
  });
  const retryChild = recoveryChild('retry', {
    observations: {
      bundled_server_processes_running: ['<installed>/bin/perllsp.exe'],
      bundled_server_processes_after_second_demand: ['<installed>/bin/perllsp.exe'],
      bundled_server_processes_after_stop: [],
    },
  });

  const teardownFailure = composeActivationRecoveryReceipt({
    ...baseInput,
    failure: failureChild,
    retry: retryChild,
    legExitCodes: { failure: 0, retry: 1 },
    postHostExitProcesses: [],
  });
  assert.equal(teardownFailure.verdict, 'not_proven');
  assert.equal(teardownFailure.failure.cleanup, 'pass');
  assert.equal(teardownFailure.retry.activation, 'not_proven');

  const observedProductFailure = composeActivationRecoveryReceipt({
    ...baseInput,
    failure: recoveryChild('failure', { verdict: 'failed' }),
    retry: retryChild,
    legExitCodes: { failure: 0, retry: 0 },
    postHostExitProcesses: [],
  });
  assert.equal(observedProductFailure.verdict, 'failed');
  assert.equal(observedProductFailure.failure.cleanup, 'failed');
});

function crashChild(leg, overrides = {}) {
  return {
    schema_version: 'vscode_crash_recovery_leg.v1',
    leg,
    verdict: 'pass',
    candidate: {
      vsix_sha256: 'v'.repeat(64),
      bundled_server: { sha256: 's'.repeat(64) },
      extension_version: '0.17.0',
    },
    fault: {
      method: 'harness-external process termination (unexpected; not the user restart command)',
    },
    observations: {},
    ...overrides,
  };
}

function passingTransientChild(overrides = {}) {
  return crashChild('transient', {
    observations: {
      failed_generation: 1,
      replacement_generation: 2,
      replay: {
        'crash_transient_a.pl': 'ready_in_replacement_generation',
        'crash_transient_b.pl': 'ready_in_replacement_generation',
      },
      provider_after_recovery: {
        provider: { status: 'ok' },
        readiness_generation_at_request: 2,
      },
      recovery_samples: { max_simultaneous_server_processes: 1 },
      quiet_window: { failed_pid_resurrected: false },
      watchdog: { status: 'pass' },
    },
    ...overrides,
  });
}

function passingBreakerChild(overrides = {}) {
  return crashChild('breaker', {
    fault: {
      method: 'harness-external repeated process termination per the accepted crash budget',
    },
    observations: {
      automatic_budget: 3,
      exhausted: true,
      episodes: [
        { episode_index: 1, replacement_pid: 201 },
        { episode_index: 2, replacement_pid: 202, max_simultaneous_server_processes: 1 },
        { episode_index: 3, replacement_pid: 203, max_simultaneous_server_processes: 1 },
        {
          episode_index: 4,
          background_server_processes: [],
          generation_sequence_during_exhaustion: [4],
        },
      ],
      explicit_retry: {
        binary_resolution_source_after: 'bundled',
        readiness: 'ready_in_retry_generation',
        provider: { status: 'ok' },
      },
      action_required_dialog: { observable: false },
    },
    ...overrides,
  });
}

function crashComposeBase(overrides = {}) {
  return {
    vsixSha256: 'v'.repeat(64),
    extensionVersion: '0.17.0',
    bundledServerSha256: 's'.repeat(64),
    serverSourceRevision: 'r'.repeat(40),
    repositorySha: 'c'.repeat(40),
    vscodeVersion: 'stable',
    transient: passingTransientChild(),
    breaker: passingBreakerChild(),
    violations: [],
    legExitCodes: { transient: 0, breaker: 0 },
    postHostExitProcesses: [],
    ...overrides,
  };
}

void test('a fully passing crash-recovery journey composes a pass verdict with bound rows', () => {
  const joined = composeCrashRecoveryReceipt(crashComposeBase());
  assert.equal(joined.schema_version, 'vscode_crash_recovery.v1');
  assert.equal(joined.receipt_kind, 'vscode_crash_recovery');
  assert.equal(joined.verdict, 'pass');
  assert.equal(joined.transient_crash.failed_generation, 1);
  assert.equal(joined.transient_crash.replacement_generation, 2);
  assert.equal(joined.transient_crash.replay, 'pass');
  assert.equal(joined.transient_crash.provider_after_recovery, 'pass');
  assert.equal(joined.circuit_breaker.attempts, 3);
  assert.equal(joined.circuit_breaker.exhausted, true);
  assert.equal(joined.circuit_breaker.background_restart_after_exhaustion, false);
  assert.equal(joined.circuit_breaker.explicit_retry, 'pass');
  assert.equal(joined.watchdog, 'pass');
  assert.equal(joined.cleanup, 'pass');
  assert.equal(joined.negative_controls.user_restart_not_used_for_failure_injection, true);
  assert.equal(joined.negative_controls.replacement_servers_never_overlapped, true);
  assert.equal(joined.negative_controls.budget_exhaustion_spawned_no_background_server, true);
  assert.equal(joined.negative_controls.explicit_retry_did_not_substitute_binary_source, true);
  assert.equal(joined.negative_controls.failed_process_not_resurrected, true);
});

void test('an unexplained not_proven watchdog row degrades the overall verdict', () => {
  // A capability-absence reason is typed pending (#15019); an unexplained
  // not_proven remains an instrument gap and degrades the journey.
  const transient = passingTransientChild({
    observations: {
      ...passingTransientChild().observations,
      watchdog: {
        status: 'not_proven',
        reason: 'suspend failed: unexpected instrument error',
      },
    },
  });
  const joined = composeCrashRecoveryReceipt(crashComposeBase({ transient }));
  assert.equal(joined.watchdog, 'not_proven');
  assert.equal(joined.transient_crash.replay, 'pass');
  assert.equal(joined.transient_crash.provider_after_recovery, 'pass');
  assert.equal(joined.circuit_breaker.explicit_retry, 'pass');
  assert.equal(joined.cleanup, 'pass');
  assert.equal(joined.verdict, 'not_proven');
});

void test('an unexercised watchdog leg is typed pending and verdict-neutral', () => {
  // #15019: on hosts whose transient leg emits no watchdog observation at
  // all (capability absent), the row is a deliberate `pending` - visible in
  // the receipt, but it must not degrade the journey to not_proven.
  const transient = passingTransientChild({
    observations: {
      ...passingTransientChild().observations,
      watchdog: {
        status: 'pending',
        reason:
          'host platform cannot safely suspend the installed server process; deterministic watchdog mechanism proof is owned by #7846',
      },
    },
  });
  const joined = composeCrashRecoveryReceipt(crashComposeBase({ transient }));
  assert.equal(joined.watchdog, 'pending');
  assert.equal(joined.transient_crash.replay, 'pass');
  assert.equal(joined.circuit_breaker.explicit_retry, 'pass');
  assert.equal(joined.cleanup, 'pass');
  assert.equal(joined.verdict, 'pass');
});

void test('a breaker that never exhausts fails the circuit-breaker rows', () => {
  const breaker = passingBreakerChild({
    observations: {
      ...passingBreakerChild().observations,
      exhausted: false,
      episodes: [
        { episode_index: 1, replacement_pid: 201 },
        { episode_index: 2, replacement_pid: 202 },
      ],
    },
  });
  const joined = composeCrashRecoveryReceipt(crashComposeBase({ breaker }));
  assert.equal(joined.verdict, 'failed');
  assert.equal(joined.circuit_breaker.attempts, 2);
});

void test('a background respawn after exhaustion fails the journey', () => {
  const breaker = passingBreakerChild({
    observations: {
      ...passingBreakerChild().observations,
      episodes: [
        { episode_index: 1, replacement_pid: 201 },
        { episode_index: 2, replacement_pid: 202 },
        { episode_index: 3, replacement_pid: 203 },
        { episode_index: 4, background_server_processes: [404] },
      ],
    },
  });
  const joined = composeCrashRecoveryReceipt(crashComposeBase({ breaker }));
  assert.equal(joined.verdict, 'failed');
  assert.equal(joined.circuit_breaker.background_restart_after_exhaustion, true);
});

void test('an explicit retry through a substituted binary source fails', () => {
  const breaker = passingBreakerChild({
    observations: {
      ...passingBreakerChild().observations,
      explicit_retry: {
        binary_resolution_source_after: 'path',
        readiness: 'ready_in_retry_generation',
        provider: { status: 'ok' },
      },
    },
  });
  const joined = composeCrashRecoveryReceipt(crashComposeBase({ breaker }));
  assert.equal(joined.circuit_breaker.explicit_retry, 'failed');
  assert.equal(joined.verdict, 'failed');
  assert.equal(joined.negative_controls.explicit_retry_did_not_substitute_binary_source, false);
});

void test('a replay row with an omitted document fails while provider evidence stands', () => {
  const transient = passingTransientChild({
    observations: {
      ...passingTransientChild().observations,
      replay: {
        'crash_transient_a.pl': 'ready_in_replacement_generation',
        'crash_transient_b.pl': 'Active document was not ready after 60000ms.',
      },
    },
  });
  const joined = composeCrashRecoveryReceipt(crashComposeBase({ transient }));
  assert.equal(joined.transient_crash.replay, 'failed');
  assert.equal(joined.transient_crash.provider_after_recovery, 'pass');
  assert.equal(joined.verdict, 'failed');
});

void test('unbound crash children leave rows not_proven, never failed', () => {
  const joined = composeCrashRecoveryReceipt(
    crashComposeBase({
      transient: null,
      breaker: null,
      violations: ['the transient leg did not write its journey receipt'],
      legExitCodes: { transient: 0, breaker: null },
    }),
  );
  assert.equal(joined.transient_crash.replay, 'not_proven');
  assert.equal(joined.circuit_breaker.attempts, null);
  assert.equal(joined.circuit_breaker.exhausted, null);
  assert.equal(joined.watchdog, 'not_proven');
  assert.equal(joined.cleanup, 'not_proven');
  assert.equal(joined.verdict, 'not_proven');
  assert.deepEqual(joined.instrument_violations, [
    'the transient leg did not write its journey receipt',
  ]);
});

void test('a leg exit failure degrades passing rows to not_proven', () => {
  const joined = composeCrashRecoveryReceipt(
    crashComposeBase({ legExitCodes: { transient: 1, breaker: 0 } }),
  );
  assert.equal(joined.transient_crash.replay, 'not_proven');
  assert.equal(joined.transient_crash.provider_after_recovery, 'not_proven');
  assert.equal(joined.watchdog, 'pass');
  assert.equal(joined.verdict, 'not_proven');
});

void test('a surviving bundled server after the crash journey hosts fails cleanup', () => {
  const joined = composeCrashRecoveryReceipt(
    crashComposeBase({ postHostExitProcesses: ['/extensions/bin/linux-x64/perllsp'] }),
  );
  assert.equal(joined.cleanup, 'failed');
  assert.equal(joined.verdict, 'failed');
});

void test('an observed child failure fails the crash-recovery receipt', () => {
  const transient = passingTransientChild({ verdict: 'failed' });
  const joined = composeCrashRecoveryReceipt(crashComposeBase({ transient }));
  assert.equal(joined.verdict, 'failed');
});

void test('crash recovery child receipts must bind this run exactly', () => {
  const files = new Map([
    ['/receipts/transient.json', JSON.stringify(passingTransientChild())],
    ['/receipts/breaker.json', JSON.stringify(passingBreakerChild())],
  ]);
  const read = (file) => files.get(file) ?? '';
  const exists = (file) => files.has(file);
  const bound = validateCrashRecoveryChildReceipts({
    transientReceiptFile: '/receipts/transient.json',
    breakerReceiptFile: '/receipts/breaker.json',
    expectedVsixSha256: 'v'.repeat(64),
    expectedBundledServerSha256: 's'.repeat(64),
    expectedExtensionVersion: '0.17.0',
    exists,
    readFile: read,
  });
  assert.equal(bound.ok, true);

  const wrongVsix = validateCrashRecoveryChildReceipts({
    transientReceiptFile: '/receipts/transient.json',
    breakerReceiptFile: '/receipts/breaker.json',
    expectedVsixSha256: 'w'.repeat(64),
    expectedBundledServerSha256: 's'.repeat(64),
    expectedExtensionVersion: '0.17.0',
    exists,
    readFile: read,
  });
  assert.equal(wrongVsix.ok, false);
  assert.match(wrongVsix.violations.join('; '), /VSIX digest .* is not this run's package/);

  const missing = validateCrashRecoveryChildReceipts({
    transientReceiptFile: '/receipts/missing.json',
    breakerReceiptFile: '/receipts/breaker.json',
    expectedVsixSha256: 'v'.repeat(64),
    expectedBundledServerSha256: 's'.repeat(64),
    expectedExtensionVersion: '0.17.0',
    exists,
    readFile: read,
  });
  assert.equal(missing.ok, false);
  assert.match(missing.violations.join('; '), /transient leg did not write its journey receipt/);
});

void test('a crash leg receipt that used the user restart command does not bind', () => {
  const transient = passingTransientChild({
    fault: { method: 'command:perl-lsp.restart executed by the harness' },
  });
  const files = new Map([
    ['/receipts/transient.json', JSON.stringify(transient)],
    ['/receipts/breaker.json', JSON.stringify(passingBreakerChild())],
  ]);
  const result = validateCrashRecoveryChildReceipts({
    transientReceiptFile: '/receipts/transient.json',
    breakerReceiptFile: '/receipts/breaker.json',
    expectedVsixSha256: 'v'.repeat(64),
    expectedBundledServerSha256: 's'.repeat(64),
    expectedExtensionVersion: '0.17.0',
    exists: (file) => files.has(file),
    readFile: (file) => files.get(file) ?? '',
  });
  assert.equal(result.ok, false);
  assert.match(
    result.violations.join('; '),
    /harness-external process termination as the failure injection/,
  );
});

void test('crash recovery journey requires a behavior-safe package', () => {
  assert.equal(
    shouldRunCrashRecoveryJourney({
      package_creation: { status: 'pass' },
      package_inventory: { status: 'pass', classification: 'pass', behavior_safe: true },
    }),
    true,
  );
  assert.equal(
    shouldRunCrashRecoveryJourney({
      package_creation: { status: 'pass' },
      package_inventory: { status: 'failed', classification: 'structural', behavior_safe: false },
    }),
    false,
  );
  assert.equal(
    shouldRunCrashRecoveryJourney({
      package_creation: { status: 'failed' },
      package_inventory: {
        status: 'not_proven',
        classification: 'not_proven',
        behavior_safe: false,
      },
    }),
    false,
  );
});

void test('overall status treats the crash journey like the activation journey', () => {
  const stages = passingReceipt().stages;
  assert.equal(
    computeOverallStatus({ ...stages, crash_recovery_journey: { status: 'pass' } }),
    'pass',
  );
  assert.equal(
    computeOverallStatus({ ...stages, crash_recovery_journey: { status: 'not_run' } }),
    'pass',
  );
  assert.equal(
    computeOverallStatus({ ...stages, crash_recovery_journey: { status: 'not_proven' } }),
    'not_proven',
  );
  assert.equal(
    computeOverallStatus({ ...stages, crash_recovery_journey: { status: 'failed' } }),
    'failed',
  );
});

void test('crash-recovery leg env arms one leg and strips foreign selectors', () => {
  const context = {
    vsixPath: '/tmp/perl-lsp-rs-0.17.0.vsix',
    vsixSha256: 'a'.repeat(64),
    revision: 'r'.repeat(40),
    serverSourceRevision: 'r'.repeat(40),
    workspacePath: '/tmp/workspace',
    userDataDir: '/tmp/profile/user-data',
    extensionsDir: '/tmp/profile/extensions',
  };
  const transientEnv = crashRecoveryLegEnv(
    {
      PERL_LSP_CURRENT_SOURCE_SMOKE: '1',
      PERL_LSP_PACKAGED_BUNDLE_SMOKE: '1',
      PERL_LSP_FIRST_HOUR_SERVER_PATH: '/ambient/server',
      PERL_LSP_CURRENT_SOURCE_SHA: 'c'.repeat(40),
      PERL_LSP_CANDIDATE_ID: 'ambient-candidate',
      PERL_LSP_ARTIFACT_SET_ID: 'ambient-artifacts',
      PERL_LSP_CANDIDATE_ARTIFACT_MANIFEST: '{}',
      PERL_LSP_CONSTRUCT_CANDIDATE_MANIFEST: '1',
      PERL_LSP_ACTIVATION_FAILURE_SMOKE: '1',
      PERL_LSP_ACTIVATION_FAILURE_LEG: 'failure',
      PERL_LSP_EXTENSION_TEST_FAIL_ACTIVATION_PHASE: 'stale-from-outer-env',
    },
    'transient',
    context,
  );
  assert.equal(transientEnv.PERL_LSP_CRASH_RECOVERY_SMOKE, '1');
  assert.equal(transientEnv.PERL_LSP_CRASH_RECOVERY_LEG, 'transient');
  assert.equal(transientEnv.PERL_LSP_PUBLISHED_EXTENSION_SOURCE, 'vsix');
  assert.equal(transientEnv.PERL_LSP_PUBLISHED_VSIX_PATH, context.vsixPath);
  assert.equal(transientEnv.PERL_LSP_VSIX_SHA256, context.vsixSha256);
  assert.equal(transientEnv.PERL_LSP_SERVER_SOURCE_SHA, context.serverSourceRevision);
  // Foreign selectors must not leak: the crash journey selects its own suite
  // and resolves the bundled candidate itself.
  assert.equal('PERL_LSP_CURRENT_SOURCE_SMOKE' in transientEnv, false);
  assert.equal('PERL_LSP_PACKAGED_BUNDLE_SMOKE' in transientEnv, false);
  assert.equal('PERL_LSP_FIRST_HOUR_SERVER_PATH' in transientEnv, false);
  assert.equal('PERL_LSP_CURRENT_SOURCE_SHA' in transientEnv, false);
  for (const key of [
    'PERL_LSP_CANDIDATE_ID',
    'PERL_LSP_ARTIFACT_SET_ID',
    'PERL_LSP_CANDIDATE_ARTIFACT_MANIFEST',
    'PERL_LSP_CONSTRUCT_CANDIDATE_MANIFEST',
  ])
    assert.equal(transientEnv[key], undefined);
  assert.equal('PERL_LSP_ACTIVATION_FAILURE_SMOKE' in transientEnv, false);
  assert.equal('PERL_LSP_ACTIVATION_FAILURE_LEG' in transientEnv, false);
  assert.equal('PERL_LSP_EXTENSION_TEST_FAIL_ACTIVATION_PHASE' in transientEnv, false);

  const breakerEnv = crashRecoveryLegEnv({}, 'breaker', context);
  assert.equal(breakerEnv.PERL_LSP_CRASH_RECOVERY_LEG, 'breaker');
  assert.equal(breakerEnv.PERL_LSP_CRASH_RECOVERY_SMOKE, '1');
});

void test('parsed-but-unbound crash children cannot fail the joined receipt', () => {
  // A receipt that failed digest binding is not this candidate's evidence:
  // even observations that look like product failures must leave the rows
  // not_proven instead of turning an unbound observation into a failed row.
  const transient = passingTransientChild({
    observations: {
      ...passingTransientChild().observations,
      replay: { 'crash_transient_a.pl': 'Active document was not ready after 60000ms.' },
      watchdog: { status: 'failed' },
    },
    verdict: 'failed',
  });
  const breaker = passingBreakerChild({
    observations: {
      ...passingBreakerChild().observations,
      exhausted: false,
      explicit_retry: {
        binary_resolution_source_after: 'path',
        readiness: 'timeout',
        provider: { status: 'error' },
      },
    },
    verdict: 'failed',
  });
  const joined = composeCrashRecoveryReceipt(
    crashComposeBase({
      transient,
      breaker,
      violations: ["the transient leg receipt VSIX digest is not this run's package"],
    }),
  );
  assert.equal(joined.transient_crash.replay, 'not_proven');
  assert.equal(joined.transient_crash.provider_after_recovery, 'not_proven');
  assert.equal(joined.circuit_breaker.exhausted, null);
  assert.equal(joined.circuit_breaker.explicit_retry, 'not_proven');
  assert.equal(joined.watchdog, 'not_proven');
  assert.equal(joined.cleanup, 'not_proven');
  assert.equal(joined.verdict, 'not_proven');
  assert.equal(joined.negative_controls.user_restart_not_used_for_failure_injection, null);
  assert.equal(joined.negative_controls.budget_exhaustion_spawned_no_background_server, null);
});

// ---------------------------------------------------------------------------
// Check-surface stage projection (#6883)
//
// The receipt has carried separate typed stage results since #7041, but that
// evidence only existed inside the uploaded artifact: the check itself showed
// one aggregate colour, so a blocking package-inventory transition still read
// as though the behavioural smoke had failed. These tests pin the wording a
// reviewer actually sees, and pin that producing it can never move a verdict.
// The cases follow #6883's own negative controls.
// ---------------------------------------------------------------------------

/**
 * A complete orchestration receipt, so the projection is proven against the
 * same shape the run actually persists.
 *
 * @returns {import('./run-local-vsix-smoke').SmokeReceipt}
 */
function checkReceipt(overrides = {}) {
  const { stages: stageOverrides = {}, ...rest } = overrides;
  return {
    schema_version: 'vscode_current_source_smoke.v1',
    receipt_kind: 'vscode_current_source_smoke',
    repository_sha: 'abc123',
    platform: 'linux',
    architecture: 'x64',
    vscode_version: 'stable',
    observed_vscode_version: null,
    source_label: 'hosted-linux-current-source',
    server: { source_sha: 'abc123', path: '/tmp/perllsp', sha256: 'deadbeef' },
    vsix: { path: '/tmp/perl-lsp-rs-0.17.0.vsix', sha256: 'cafebabe' },
    stages: {
      package_creation: { status: 'pass', exit_code: 0 },
      package_inventory: { status: 'pass', classification: 'pass', behavior_safe: true },
      behavioral_smoke: { status: 'pass', exit_code: 0 },
      activation_failure_journey: { status: 'pass' },
      crash_recovery_journey: { status: 'pass' },
      ...stageOverrides,
    },
    instrument_failure: null,
    cleanup_failure: null,
    overall: 'pass',
    ...rest,
  };
}

// Negative control 1: a size-only inventory rejection with a passing installed
// smoke. This is the exact shape that produced the original misreading.
void test('a size-only inventory rejection reports the passing behavioral smoke', () => {
  const summary = composeCheckSummary(
    checkReceipt({
      overall: 'failed',
      stages: {
        package_inventory: {
          status: 'failed',
          classification: 'size_only',
          behavior_safe: true,
          transition_state: 'undeclared_transition',
          violations: ['total bytes grew from 1550736 to 1551627'],
        },
      },
    }),
  );

  assert.equal(summary.headline, 'package inventory failed; behavioral smoke passed');
  assert.match(summary.markdown, /\| behavioral smoke \| `pass` \|/);
  assert.match(summary.markdown, /total bytes grew from 1550736 to 1551627/);
  // The decisive negative: nothing may assert that behaviour failed.
  assert.doesNotMatch(summary.headline, /behavioral smoke failed/);
  assert.equal(
    summary.annotations.some((line) => /::error/.test(line) && /behavioral smoke/.test(line)),
    false,
  );
  assert.equal(
    summary.annotations.some((line) => line.startsWith('::error title=package inventory failed')),
    true,
  );
});

// Negative control 2: package creation fails, so behaviour is not_run — which
// is a different fact from a behavioural failure and must read that way.
void test('a failed package creation reports behavioral smoke as not run, with its reason', () => {
  const summary = composeCheckSummary(
    checkReceipt({
      overall: 'failed',
      stages: {
        package_creation: { status: 'failed', exit_code: 1, reason: 'vsce_package_failed' },
        package_inventory: {
          status: 'not_proven',
          classification: 'not_proven',
          behavior_safe: false,
          reason: 'package_creation_failed',
        },
        behavioral_smoke: { status: 'not_run', reason: 'package_creation_not_passed' },
        activation_failure_journey: { status: 'not_run', reason: 'package_creation_not_passed' },
        crash_recovery_journey: { status: 'not_run', reason: 'package_creation_not_passed' },
      },
    }),
  );

  assert.equal(
    summary.headline,
    'package creation failed and package inventory not proven; ' +
      'behavioral smoke not run: package_creation_not_passed',
  );
  assert.doesNotMatch(summary.headline, /behavioral smoke failed/);
  assert.match(summary.markdown, /Remaining proof:/);
  assert.match(summary.markdown, /- behavioral smoke \(not_run\): package_creation_not_passed/);
});

// Negative control 3: structural rejection declines execution with its reason.
void test('a structural package rejection names the declined behavioral execution', () => {
  const summary = composeCheckSummary(
    checkReceipt({
      overall: 'failed',
      stages: {
        package_inventory: {
          status: 'failed',
          classification: 'structural',
          behavior_safe: false,
          violations: ['file out/extension.js is missing from the package'],
        },
        behavioral_smoke: { status: 'not_run', reason: 'inventory_structural' },
      },
    }),
  );

  assert.equal(
    summary.headline,
    'package inventory failed; behavioral smoke not run: inventory_structural',
  );
  assert.match(summary.markdown, /structural; file out\/extension.js is missing/);
});

// Negative control 4: with the package clean, a behavioural defect is the
// proposition on the headline and is not attributed to packaging.
void test('a behavioral failure under a clean package is attributed to behavior', () => {
  const summary = composeCheckSummary(
    checkReceipt({
      overall: 'failed',
      stages: {
        behavioral_smoke: {
          status: 'failed',
          exit_code: 1,
          reason: 'published_extension_smoke_failed',
        },
      },
    }),
  );

  assert.equal(
    summary.headline,
    'package creation and package inventory passed; behavioral smoke failed',
  );
  assert.equal(
    summary.annotations.some((line) => line.startsWith('::error title=behavioral smoke failed')),
    true,
  );
  assert.equal(
    summary.annotations.some((line) => /::error/.test(line) && /package /.test(line)),
    false,
  );
});

void test('an all-green run states that every stage passed and owes no proof', () => {
  const summary = composeCheckSummary(checkReceipt());

  assert.equal(
    summary.headline,
    'package creation and package inventory passed; behavioral smoke passed',
  );
  assert.doesNotMatch(summary.markdown, /Remaining proof:/);
  assert.equal(summary.annotations.filter((line) => !line.startsWith('::notice')).length, 0);
});

// Negative control 5/7: instrument and cleanup failure stay visible as their
// own propositions rather than colouring a product stage.
void test('instrument and cleanup failures appear as their own propositions', () => {
  const summary = composeCheckSummary(
    checkReceipt({
      overall: 'not_proven',
      instrument_failure: 'receipt persistence failed',
      cleanup_failure: { vsix_deletion: 'EBUSY', staged_server_restoration: 'EACCES' },
    }),
  );

  assert.equal(
    summary.headline,
    'package creation and package inventory passed; behavioral smoke passed; ' +
      'smoke instrument failed: receipt persistence failed; ' +
      'cleanup failed: staged_server_restoration, vsix_deletion',
  );
  assert.match(summary.markdown, /Aggregate: `not_proven`/);
});

void test('a not_proven stage annotates as a warning rather than an error', () => {
  const summary = composeCheckSummary(
    checkReceipt({
      overall: 'not_proven',
      stages: {
        package_inventory: {
          status: 'not_proven',
          classification: 'not_proven',
          behavior_safe: false,
          reason: 'transition report could not be parsed',
        },
        behavioral_smoke: { status: 'not_run', reason: 'inventory_not_proven' },
      },
    }),
  );

  assert.equal(
    summary.annotations.some((line) =>
      line.startsWith('::warning title=package inventory not proven'),
    ),
    true,
  );
  assert.equal(
    summary.annotations.some((line) => line.startsWith('::error')),
    false,
  );
});

void test('every stage present in the receipt reaches the summary table', () => {
  const summary = composeCheckSummary(checkReceipt());

  for (const label of [
    'package creation',
    'package inventory',
    'behavioral smoke',
    'activation-failure journey',
    'crash-recovery journey',
  ]) {
    assert.match(summary.markdown, new RegExp(`\\| ${label} \\| \``));
  }
});

void test('stage detail reaches annotations and table cells without forging structure', () => {
  const summary = composeCheckSummary(
    checkReceipt({
      overall: 'failed',
      stages: {
        package_inventory: {
          status: 'failed',
          classification: 'size_only',
          behavior_safe: true,
          reason: 'grew 50% ,: over\nbaseline',
          violations: ['a | b'],
        },
      },
    }),
  );

  const inventoryAnnotation = summary.annotations.find((line) =>
    line.startsWith('::error title=package inventory failed'),
  );
  assert.ok(inventoryAnnotation, 'the failing inventory stage must carry an error annotation');
  // Line breaks are already normalized out of receipt text as it enters the
  // projection, so the annotation carries one line. The '%' escape still
  // applies; ':' and ',' are literal in message position and are only escaped
  // inside a property value.
  assert.match(inventoryAnnotation, /grew 50%25 ,: over baseline/);
  for (const annotation of summary.annotations) {
    assert.doesNotMatch(annotation, /[\r\n]/);
  }
  assert.match(summary.markdown, /a \\\| b/);
});

// Presentation must never be able to change a verdict.
void test('publishing emits annotations and the summary without mutating the receipt', () => {
  const receipt = checkReceipt({ overall: 'failed' });
  const before = JSON.stringify(receipt);
  const annotations = [];
  const appended = [];

  const summary = publishCheckSummary(receipt, {
    summaryPath: '/tmp/step-summary',
    appendSummary: (target, text) => appended.push([target, text]),
    writeAnnotation: (line) => annotations.push(line),
  });

  assert.equal(JSON.stringify(receipt), before);
  assert.deepEqual(annotations, summary.annotations);
  assert.equal(appended.length, 1);
  assert.equal(appended[0][0], '/tmp/step-summary');
  assert.equal(appended[0][1], summary.markdown);
});

void test('a summary write failure is reported without changing the verdict', () => {
  const receipt = checkReceipt();
  const diagnostics = [];
  const annotations = [];

  const summary = publishCheckSummary(receipt, {
    summaryPath: '/tmp/step-summary',
    appendSummary: () => {
      throw new Error('EROFS: read-only file system');
    },
    writeAnnotation: (line) => annotations.push(line),
    writeDiagnostic: (line) => diagnostics.push(line),
  });

  assert.equal(summary.headline.length > 0, true);
  assert.equal(annotations.length > 0, true);
  assert.match(diagnostics[0], /Unable to append the smoke stage summary: EROFS/);
  assert.equal(receipt.overall, 'pass');
  assert.equal(receipt.instrument_failure, null);
});

void test('annotations are still emitted when no job summary destination exists', () => {
  const annotations = [];
  let appendCalls = 0;

  publishCheckSummary(checkReceipt(), {
    summaryPath: '',
    appendSummary: () => {
      appendCalls += 1;
    },
    writeAnnotation: (line) => annotations.push(line),
  });

  assert.equal(appendCalls, 0);
  assert.equal(annotations.length > 0, true);
});

// The projection is emitted on the terminal path and reports the aggregate the
// receipt already decided; it never gets a vote on the exit code.
void test('concluding a run publishes once and returns the receipt-derived exit code', () => {
  for (const [overall, expected] of [
    ['pass', 0],
    ['failed', 1],
    ['not_proven', 2],
    ['unrecognized_future_state', 2],
  ]) {
    const receipt = checkReceipt({ overall });
    const published = [];

    const code = concludeRun(receipt, undefined, (publishedReceipt) => {
      published.push(publishedReceipt);
    });

    assert.equal(code, expected);
    assert.deepEqual(published, [receipt]);
  }
});

void test('concluding a run reports an explicitly finalized exit code unchanged', () => {
  const receipt = checkReceipt({ overall: 'failed' });
  const published = [];

  // finalizeSmokeRun computes the code after cleanup; concludeRun reports it.
  const code = concludeRun(receipt, 1, (publishedReceipt) => {
    published.push(publishedReceipt);
  });

  assert.equal(code, 1);
  assert.equal(published.length, 1);
});

// The projection runs last, after the aggregate is decided. A defect in it must
// cost readability only — never the exit code, and never the persisted receipt.
void test('a throwing projection cannot change the exit code the run decided', () => {
  for (const [overall, expected] of [
    ['pass', 0],
    ['failed', 1],
    ['not_proven', 2],
  ]) {
    const receipt = checkReceipt({ overall });

    const code = concludeRun(receipt, undefined, () => {
      throw new Error('projection defect');
    });

    assert.equal(code, expected);
    assert.equal(receipt.overall, overall);
  }
});

void test('a package stage missing from the receipt reads as absent, never as passing', () => {
  const receipt = checkReceipt({ overall: 'not_proven' });
  // Deliberately malformed: the stage the receipt promises is simply not there.
  const { package_inventory: omitted, ...remainingStages } = receipt.stages;
  void omitted;
  receipt.stages = /** @type {typeof receipt.stages} */ (remainingStages);

  const summary = composeCheckSummary(receipt);

  assert.equal(
    summary.headline,
    'package inventory absent from the receipt; behavioral smoke passed',
  );
  assert.doesNotMatch(summary.headline, /package inventory passed/);
  assert.doesNotMatch(summary.markdown, /\| package inventory \|/);
});

void test('multi-line stage detail cannot reshape the summary table', () => {
  const summary = composeCheckSummary(
    checkReceipt({
      overall: 'failed',
      stages: {
        behavioral_smoke: {
          status: 'failed',
          reason: 'host failed\n| forged | row |\nafter restart',
        },
      },
    }),
  );

  const tableRows = summary.markdown
    .split('\n')
    .filter((line) => line.startsWith('|') && !line.startsWith('| ---'));
  // One header row plus exactly the five stage rows.
  assert.equal(tableRows.length, 6);
  assert.match(summary.markdown, /host failed \\\| forged \\\| row \\\| after restart/);
});

// Receipt text is not authored by this projection: it carries subprocess
// stderr, file paths, and error messages. Every surface that quotes it must
// stay structurally intact, not just the table cell.

void test('an instrument failure cannot forge a heading or a table in the summary', () => {
  const summary = composeCheckSummary(
    checkReceipt({
      overall: 'not_proven',
      instrument_failure:
        'boom\n\n### FORGED HEADING\n\n| stage | result | detail |\n| --- | --- | --- |\n| behavioral smoke | `pass` | FORGED ROW |',
    }),
  );

  // The payload survives as inert text — evidence is not discarded — but it
  // cannot open a heading or a table, because it no longer starts a line.
  const lines = summary.markdown.split('\n');
  assert.equal(lines.filter((line) => line.startsWith('#')).length, 1);
  // Exactly one table: its header, its separator, and the five stage rows.
  assert.equal(lines.filter((line) => line.startsWith('|')).length, 7);
  assert.match(summary.headline, /smoke instrument failed: boom ### FORGED HEADING/);
  assert.match(summary.headline, /FORGED ROW/);
  assert.equal(summary.headline.includes('\n'), false);
});

void test('a remaining-proof reason cannot forge structure in the summary', () => {
  const summary = composeCheckSummary(
    checkReceipt({
      overall: 'not_proven',
      stages: {
        behavioral_smoke: {
          status: 'not_run',
          reason: 'declined\n\n### FORGED FROM REMAINING PROOF\n',
        },
      },
    }),
  );

  assert.doesNotMatch(summary.markdown, /\n### FORGED FROM REMAINING PROOF/);
  assert.equal(summary.markdown.split('\n').filter((line) => line.startsWith('#')).length, 1);
  assert.match(
    summary.markdown,
    /- behavioral smoke \(not_run\): declined ### FORGED FROM REMAINING PROOF/,
  );
});

void test('an empty cleanup_failure object does not assert a cleanup failure', () => {
  const summary = composeCheckSummary(checkReceipt({ cleanup_failure: {} }));

  assert.equal(
    summary.headline,
    'package creation and package inventory passed; behavioral smoke passed',
  );
  assert.doesNotMatch(summary.headline, /cleanup failed/);
});

void test('a failing annotation write does not cost the job summary', () => {
  const diagnostics = [];
  const appended = [];
  let attempts = 0;

  const summary = publishCheckSummary(checkReceipt(), {
    summaryPath: '/tmp/step-summary',
    appendSummary: (target, text) => appended.push([target, text]),
    writeAnnotation: () => {
      attempts += 1;
      throw new Error('EPIPE: broken pipe');
    },
    writeDiagnostic: (line) => diagnostics.push(line),
  });

  // Every annotation was attempted, and the independent summary channel still ran.
  assert.equal(attempts, summary.annotations.length);
  assert.equal(appended.length, 1);
  assert.equal(appended[0][1], summary.markdown);
  assert.match(diagnostics[0], /Unable to emit a smoke stage annotation: EPIPE/);
});

// A packaged journey can decide the aggregate on its own (#13816 review). The
// headline must name it, or a run whose only defect is a recovery journey reads
// entirely green on a red check — the misreading this projection removes.

void test('a failed recovery journey appears in the headline that decided the run', () => {
  const receipt = checkReceipt({
    overall: 'failed',
    stages: {
      crash_recovery_journey: {
        status: 'failed',
        reason: 'provider did not recover after respawn',
      },
    },
  });
  const summary = composeCheckSummary(receipt);

  // Guard the premise: this stage alone decides the aggregate.
  assert.equal(computeOverallStatus(receipt.stages), 'failed');
  assert.equal(
    summary.headline,
    'package creation and package inventory passed; behavioral smoke passed; ' +
      'crash-recovery journey failed: provider did not recover after respawn',
  );
});

void test('a not-proven activation journey appears in the headline', () => {
  const receipt = checkReceipt({
    overall: 'not_proven',
    stages: {
      activation_failure_journey: {
        status: 'not_proven',
        reason: 'retry leg receipt was not bound to this VSIX',
      },
    },
  });
  const summary = composeCheckSummary(receipt);

  assert.equal(computeOverallStatus(receipt.stages), 'not_proven');
  assert.equal(
    summary.headline,
    'package creation and package inventory passed; behavioral smoke passed; ' +
      'activation-failure journey not proven: retry leg receipt was not bound to this VSIX',
  );
});

void test('a journey that was declined stays out of the headline', () => {
  // `not_run` is already explained by the package phrase that declined it, so
  // repeating it would bury the proposition that actually decided the run.
  const summary = composeCheckSummary(
    checkReceipt({
      overall: 'failed',
      stages: {
        package_inventory: {
          status: 'failed',
          classification: 'structural',
          behavior_safe: false,
        },
        behavioral_smoke: { status: 'not_run', reason: 'inventory_structural' },
        activation_failure_journey: { status: 'not_run', reason: 'inventory_structural' },
        crash_recovery_journey: { status: 'not_run', reason: 'inventory_structural' },
      },
    }),
  );

  assert.equal(
    summary.headline,
    'package inventory failed; behavioral smoke not run: inventory_structural',
  );
  assert.doesNotMatch(summary.headline, /journey/);
});

// The failsafe must itself be safe: if the projection throws and stderr is
// gone too, the exit code the receipt decided still has to survive (#13816
// review).
for (const [overall, expected] of [
  ['pass', 0],
  ['failed', 1],
  ['not_proven', 2],
]) {
  void test(`throwing projection preserves finalized ${expected} with descriptor 2 closed`, () => {
    const { spawnSync } = require('node:child_process');
    const modulePath = require.resolve('./run-local-vsix-smoke');
    const receipt = checkReceipt({ overall });
    const script = `const fs=require('node:fs');const m=require(${JSON.stringify(modulePath)});const receipt=${JSON.stringify(receipt)};const before=JSON.stringify(receipt);fs.closeSync(2);const code=m.concludeRun(receipt,undefined,()=>{throw new Error('projection defect')});if(JSON.stringify(receipt)!==before)process.exit(99);process.exit(code);`;
    const result = spawnSync(process.execPath, ['-e', script], { encoding: 'utf8' });
    if (result.status !== expected || result.signal || result.error) {
      throw new Error(
        `closed stderr changed finalized ${expected}: status=${result.status} signal=${result.signal} error=${result.error}`,
      );
    }
  });
}

// Reporting a channel failure must not take down the channels that still work
// (#13816 review).
void test('a closed diagnostic channel does not cost the job summary', () => {
  const appended = [];

  const summary = publishCheckSummary(checkReceipt(), {
    summaryPath: '/tmp/step-summary',
    appendSummary: (target, text) => appended.push([target, text]),
    writeAnnotation: () => {
      throw new Error('EPIPE: stdout closed');
    },
    writeDiagnostic: () => {
      throw new Error('EPIPE: stderr closed');
    },
  });

  // Both reporting channels are gone; the independent summary still lands.
  assert.equal(appended.length, 1);
  assert.equal(appended[0][1], summary.markdown);
});

void test('a closed diagnostic channel does not mask a summary write failure', () => {
  const receipt = checkReceipt();

  // Every output channel is unusable: publishing still returns its composition
  // rather than throwing, and the receipt is untouched.
  const summary = publishCheckSummary(receipt, {
    summaryPath: '/tmp/step-summary',
    appendSummary: () => {
      throw new Error('EROFS: read-only file system');
    },
    writeAnnotation: () => {
      throw new Error('EPIPE: stdout closed');
    },
    writeDiagnostic: () => {
      throw new Error('EPIPE: stderr closed');
    },
  });

  assert.equal(summary.headline.length > 0, true);
  assert.equal(receipt.overall, 'pass');
  assert.equal(receipt.instrument_failure, null);
});

for (const [key, label] of [
  ['activation_failure_journey', 'activation-failure journey'],
  ['crash_recovery_journey', 'crash-recovery journey'],
]) {
  void test(`absent required recovery stage ${key} stays visible without changing verdict`, () => {
    if (typeof key !== 'string' || typeof label !== 'string') {
      throw new Error('recovery-stage fixture requires a key and label');
    }
    const receipt = checkReceipt({ overall: 'pass' });
    const remaining = { ...receipt.stages };
    delete remaining[key];
    receipt.stages = remaining;
    const before = JSON.stringify(receipt);
    const summary = composeCheckSummary(receipt);
    if (!summary.headline.includes(`${label} absent from the receipt`)) {
      throw new Error('missing required journey must be named in the headline');
    }
    if (
      !summary.markdown.includes(
        `| ${label} | ` + '`absent`' + ' | stage absent from the receipt |',
      )
    ) {
      throw new Error('missing required journey must retain an explicit absent table row');
    }
    if (concludeRun(receipt, undefined, () => {}) !== 0 || JSON.stringify(receipt) !== before) {
      throw new Error('presentation must preserve the original receipt and aggregate exit code');
    }
  });
}

void test('projection descriptor output completes partial writes and rejects zero progress', () => {
  const chunks = [];
  writeProjectionLine(1, 'évidence', (_fd, bytes, offset, length) => {
    const count = Math.min(2, length);
    chunks.push(bytes.subarray(offset, offset + count));
    return count;
  });
  if (Buffer.concat(chunks).toString() !== 'évidence\n')
    throw new Error('partial UTF-8 output lost bytes');
  let refused = false;
  try {
    writeProjectionLine(1, 'text', () => 0);
  } catch {
    refused = true;
  }
  if (!refused) throw new Error('zero-progress writer was accepted');
});

for (const source of [
  'hosted-linux-current-source',
  'local-current-source-sample-2',
  'rolling-installed-stable',
]) {
  void test(`smoke summary names its source ${source}`, () => {
    const summary = composeCheckSummary(checkReceipt({ source_label: source }));
    if (
      !summary.markdown.includes(`Source: ${source}`) ||
      !summary.annotations.some((line) => line.includes(source))
    ) {
      throw new Error('smoke source context disappeared');
    }
  });
}

void test('spawned terminal projection drains pipe output and isolates closed channels', () => {
  const { spawnSync } = require('node:child_process');
  const temporary = fs.mkdtempSync(path.join(os.tmpdir(), 'smoke-projection-'));
  try {
    const summaryPath = path.join(temporary, 'summary.md');
    const receipt = checkReceipt({
      source_label: 'rolling-installed-pipe',
      stages: {
        behavioral_smoke: { status: 'failed', reason: 'x'.repeat(1024 * 1024) + 'TAIL' },
      },
      overall: 'failed',
    });
    const input = path.join(temporary, 'receipt.json');
    fs.writeFileSync(input, JSON.stringify(receipt));
    const modulePath = require.resolve('./run-local-vsix-smoke');
    const script = `const fs=require('node:fs');const m=require(${JSON.stringify(modulePath)});const r=JSON.parse(fs.readFileSync(${JSON.stringify(input)},'utf8'));process.exit(m.concludeRun(r));`;
    const result = spawnSync(process.execPath, ['-e', script], {
      encoding: 'utf8',
      maxBuffer: 8 * 1024 * 1024,
      env: { ...process.env, GITHUB_STEP_SUMMARY: summaryPath },
    });
    const expected = composeCheckSummary(receipt).annotations.join('\n') + '\n';
    if (result.status !== 1 || result.stdout !== expected)
      throw new Error('terminal pipe output incomplete or exit changed');
    const closed = spawnSync(
      process.execPath,
      ['-e', script.replace('process.exit(', 'fs.closeSync(1);fs.closeSync(2);process.exit(')],
      {
        encoding: 'utf8',
        maxBuffer: 8 * 1024 * 1024,
        env: { ...process.env, GITHUB_STEP_SUMMARY: summaryPath },
      },
    );
    if (
      closed.status !== 1 ||
      fs.readFileSync(summaryPath, 'utf8') !== composeCheckSummary(receipt).markdown.repeat(2)
    ) {
      throw new Error(
        `closed output channels changed exit or suppressed file summary: status=${closed.status} signal=${closed.signal} error=${closed.error} summaryBytes=${fs.statSync(summaryPath).size}`,
      );
    }
  } finally {
    fs.rmSync(temporary, { recursive: true, force: true });
  }
});

void test('smoke source labels cannot forge summary rows or workflow commands', () => {
  const summary = composeCheckSummary(
    checkReceipt({ source_label: 'sample|row\n::error::forged%' }),
  );
  if (!summary.markdown.includes('Source: sample\\|row ::error::forged%'))
    throw new Error('source label reshaped markdown');
  const notice = summary.annotations.find((line) => line.startsWith('::notice'));
  if (!notice || notice.includes('\n') || !notice.includes('%0A::error::forged%25'))
    throw new Error('source label forged a workflow command');
});

void test('main binds staged DAP for the editor and forwards the manifest to Test Explorer', async (t) => {
  const vm = require('node:vm');
  const source = fs.readFileSync(path.join(__dirname, 'run-local-vsix-smoke.js'), 'utf8');
  const revision = 'a'.repeat(40);
  const environment = {
    PERL_LSP_FIRST_HOUR_SERVER_PATH: '/fixture/perllsp',
    PERL_LSP_SERVER_SOURCE_SHA: revision,
    PERL_LSP_CURRENT_SOURCE_SHA: revision,
    PERL_LSP_CANDIDATE_ID: 'local-candidate',
    PERL_LSP_ARTIFACT_SET_ID: 'local-artifacts',
    PERL_LSP_CONSTRUCT_CANDIDATE_MANIFEST: '1',
    PERL_LSP_TEST_EXPLORER_JOURNEY: '1',
    PERL_LSP_CURRENT_SOURCE_DAP_STAGED: '0',
    PERL_LSP_DAP_PATH: '/fixture/perl-dap.exe',
    PERL_LSP_DAP_SHA256: 'f'.repeat(64),
  };
  const JSZip = require('jszip');
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'dap-before-launch-'));
  t.after(() => fs.rmSync(tmp, { recursive: true, force: true }));
  const scriptDir = path.join(tmp, 'scripts');
  const dapDigest = crypto.createHash('sha256').update('built debugger').digest('hex');
  const member = 'extension/bin/win32-x64/perl-dap.exe';
  async function exercise(archiveMember, bytes, launchDigest = '') {
    const zip = new JSZip();
    zip.file(archiveMember, bytes);
    const archive = await zip.generateAsync({ type: 'nodebuffer' });
    const archiveDigest = crypto.createHash('sha256').update(archive).digest('hex');
    fs.writeFileSync(path.join(tmp, 'fixture-1.0.0.vsix'), archive);
    const childEnvironments = [];
    const behavioralEnvironments = [];
    const verifierArgs = [];
    const validatorInputs = [];
    const packageEnvironments = [];
    const diagnostics = [];
    const sandbox = {
      __dirname: scriptDir,
      module: { exports: {} },
      process: {
        env: environment,
        platform: 'win32',
        arch: 'x64',
        execPath: process.execPath,
        stderr: {
          write(message) {
            diagnostics.push(message);
          },
        },
      },
      require(name) {
        if (name === 'child_process') {
          return {
            spawnSync(executable, args, options) {
              verifierArgs.push(args);
              assert.equal(args[0], path.join(scriptDir, 'check-vsix-prebuilt-payload.js'));
              const checker = path.join(__dirname, 'check-vsix-prebuilt-payload.js');
              const { spawnSync } = require('node:child_process');
              return spawnSync(executable, [checker, ...args.slice(1)], options);
            },
          };
        }
        if (name === 'fs')
          return {
            existsSync: () => true,
            lstatSync: () => ({ isFile: () => true, isSymbolicLink: () => false }),
            realpathSync: (file) => file,
            mkdirSync() {},
            mkdtempSync: (prefix) => prefix + 'owned-fixture',
            readFileSync: () => JSON.stringify({ name: 'fixture', version: '1.0.0' }),
            rmSync() {},
          };
        return require(name);
      },
      hashFile(file) {
        if (path.resolve(file) === path.resolve('/fixture/perllsp')) return 'b'.repeat(64);
        if (file === '/fixture/perl-dap.exe') return dapDigest;
        return crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
      },
      capture: (env) => childEnvironments.push(env),
      captureValidation: (input) => validatorInputs.push(input),
      captureBehavioral: (env) => behavioralEnvironments.push(env),
      capturePackageEnv: (env) => packageEnvironments.push(env),
    };
    // Execute the actual main and manifest constructor. Only package/process IO
    // and unrelated journey legs are replaced; the handoff itself is untouched.
    const result = vm.runInNewContext(
      source +
        `
      gitRevision = () => '${revision}';
      ensureCleanWorkingTree = () => {};
      writeJsonAtomic = () => {};
      stageServerForPackage = () => () => {};
      runNpm = (_args, env) => { capturePackageEnv(env); return { status: 0 }; };
      sha256File = hashFile;
      observeSmokeArtifact = (file) => ({
        path: file,
        sha256: (file.endsWith('.vsix') && '${launchDigest}') || sha256File(file),
        size: 10,
      });
      runInventoryTransition = () => ({ status: 'pass', behavior_safe: true });
      runPublishedSmoke = (env) => { captureBehavioral(env); return { phase: 'child', result: { status: 0 } }; };
      validateVerifiedCandidateReceipt = (input) => { captureValidation(input); return { ok: true }; };
      runTestExplorerJourneyStage = (env, revision, vsixPath, digest) => {
        capture(testExplorerSmokeEnv(env, revision, vsixPath, digest));
        return { status: 'pass' };
      };
      shouldRunActivationFailureJourney = () => false;
      shouldRunCrashRecoveryJourney = () => false;
      main();
    `,
      sandbox,
      { filename: 'run-local-vsix-smoke-main-fixture.js' },
    );
    return {
      result,
      archiveDigest,
      childEnvironments,
      behavioralEnvironments,
      verifierArgs,
      validatorInputs,
      packageEnvironments,
      diagnostics,
    };
  }
  /** @type {[string, string, RegExp, string?][]} */
  const refusals = [
    ['extension/bin/win32-arm64/perl-dap.exe', 'built debugger', /archive payload is missing/],
    [member, 'different debugger', /archive payload SHA mismatch/],
    [member, 'built debugger', /VSIX bytes changed between packaging/, 'c'.repeat(64)],
  ];
  for (const [archiveMember, bytes, failure, launchDigest] of refusals) {
    const failed = await exercise(archiveMember, bytes, launchDigest);
    assert.equal(failed.behavioralEnvironments.length, 0);
    assert.equal(failed.childEnvironments.length, 0);
    assert.equal(failed.result, 2);
    assert.match(failed.diagnostics.join(' '), failure);
  }
  const {
    diagnostics,
    result,
    archiveDigest,
    childEnvironments,
    behavioralEnvironments,
    verifierArgs,
    validatorInputs,
    packageEnvironments,
  } = await exercise(member, 'built debugger');
  assert.equal(result, 0, diagnostics.join(' '));
  assert.equal(childEnvironments.length, 1, 'main must invoke the Test Explorer stage');
  assert.equal(packageEnvironments.length, 1, 'main must package once');
  assert.equal(packageEnvironments[0].PERL_LSP_CURRENT_SOURCE_DAP_STAGED, '1');
  assert.equal(verifierArgs.length, 1);
  assert.deepEqual(Array.from(verifierArgs[0].slice(3)), [
    '--vsix-sha256',
    archiveDigest,
    '--member',
    'bin/win32-x64/perl-dap.exe',
    '--sha256',
    dapDigest,
  ]);
  assert.equal(validatorInputs.length, 1);
  assert.deepEqual(
    { ...validatorInputs[0].expectedDap },
    { sha256: dapDigest, vsix_member: member },
  );
  assert.equal(behavioralEnvironments.length, 1);
  assert.equal(behavioralEnvironments[0].PERL_LSP_DAP_SHA256, dapDigest);
  assert.equal(
    behavioralEnvironments[0].PERL_LSP_DAP_VSIX_MEMBER,
    'extension/bin/win32-x64/perl-dap.exe',
  );
  const child = childEnvironments[0];
  assert.ok(
    child.PERL_LSP_CANDIDATE_ARTIFACT_MANIFEST,
    'main must forward the constructed manifest',
  );
  assert.deepEqual(JSON.parse(child.PERL_LSP_CANDIDATE_ARTIFACT_MANIFEST), {
    candidate_id: 'local-candidate',
    artifact_set_id: 'local-artifacts',
    frozen_product_sha: revision,
    platform: 'windows',
    vsix_sha256: archiveDigest,
    bundled_server_sha256: 'b'.repeat(64),
  });
  assert.equal(child.PERL_LSP_TEST_EXPLORER_SMOKE, '1');
  assert.equal(child.PERL_LSP_TEST_EXPLORER_JOURNEY, undefined);
  assert.equal(child.PERL_LSP_CURRENT_SOURCE_SMOKE, undefined);
  assert.equal(environment.PERL_LSP_CANDIDATE_ARTIFACT_MANIFEST, undefined);
});

void test('main records manifest failures before packaging and exits not proven', () => {
  const vm = require('node:vm');
  const source = fs.readFileSync(path.join(__dirname, 'run-local-vsix-smoke.js'), 'utf8');
  const revision = 'a'.repeat(40);
  const cases = [
    {
      label: 'missing',
      read: () => {
        throw new Error('ENOENT: package.json missing');
      },
      reason: /ENOENT/,
    },
    { label: 'malformed', read: () => '{', reason: /JSON/ },
    { label: 'missing name', read: () => '{"version":"1.0.0"}', reason: /name and version/ },
    {
      label: 'empty version',
      read: () => '{"name":"fixture","version":"  "}',
      reason: /name and version/,
    },
  ];
  for (const scenario of cases) {
    const persisted = [];
    const sandbox = {
      __dirname,
      module: { exports: {} },
      process: {
        env: {
          PERL_LSP_FIRST_HOUR_SERVER_PATH: '/fixture/perllsp',
          PERL_LSP_SERVER_SOURCE_SHA: revision,
        },
        platform: 'linux',
        arch: 'x64',
        stderr: { write() {} },
      },
      require(name) {
        if (name === 'fs') {
          return {
            existsSync: () => true,
            readFileSync: scenario.read,
          };
        }
        return require(name);
      },
      captureReceipt: (destination, receipt) =>
        persisted.push({ destination, receipt: JSON.parse(JSON.stringify(receipt)) }),
    };
    const code = vm.runInNewContext(
      source +
        `
        gitRevision = () => '${revision}';
        ensureCleanWorkingTree = () => {};
        sha256File = () => 'b'.repeat(64);
        persistReceipt = (_destination, receipt) => {
          receipt.overall = computeOverallStatus(receipt.stages, receipt.instrument_failure);
          captureReceipt(_destination, receipt);
        };
        publishCheckSummary = () => {};
        runNpm = () => { throw new Error('packaging must not run'); };
        main();
      `,
      sandbox,
      { filename: 'run-local-vsix-smoke-manifest-fixture.js' },
    );
    assert.equal(code, 2, scenario.label);
    assert.equal(persisted.length, 2, scenario.label);
    assert.match(persisted.at(-1).destination, /current-source-orchestration-.*\.json$/);
    const receipt = persisted.at(-1).receipt;
    assert.match(receipt.instrument_failure, scenario.reason, scenario.label);
    assert.equal(receipt.overall, 'not_proven', scenario.label);
    assert.equal(receipt.stages.package_creation.status, 'not_proven', scenario.label);
    assert.equal(receipt.stages.package_inventory.status, 'not_proven', scenario.label);
    assert.equal(receipt.stages.behavioral_smoke.status, 'not_run', scenario.label);
  }
});

void test('old receipts still parse but cannot satisfy current observed identity', () => {
  const old = childReceipt();
  Reflect.deleteProperty(old, 'installed_byte_identity');
  assert.doesNotThrow(() => JSON.parse(JSON.stringify(old)));
  const result = validateChild(old);
  assert.equal(result.ok, false);
  assert.match(result.violations.join('; '), /missing current installed byte observations/);
});

void test('forged observations cannot conceal actual same-length installed bytes', () => {
  const receipt = childReceipt();
  fs.writeFileSync(installedServerFile, 'wrong-server');
  try {
    const result = validateChild(receipt);
    assert.equal(result.ok, false);
    assert.match(result.violations.join('; '), /actual file bytes/);
  } finally {
    fs.writeFileSync(installedServerFile, 'known-server');
  }
});

void test('wrong selected VSIX bytes refuse independent parent acceptance', () => {
  const receipt = childReceipt();
  fs.writeFileSync(inputVsixFile, 'wrong-vsix');
  try {
    const result = validateChild(receipt);
    assert.equal(result.ok, false);
    assert.match(result.violations.join('; '), /actual file bytes/);
  } finally {
    fs.writeFileSync(inputVsixFile, 'known-vsix');
  }
});

void test('missing observation and restart path substitution refuse', () => {
  const missing = childReceipt();
  Reflect.deleteProperty(missing.installed_byte_identity, 'after_restart');
  assert.equal(validateChild(missing).ok, false);
  const changed = childReceipt();
  changed.lifecycle.restart.language_client.binary_resolution_path = inputServerFile;
  assert.equal(validateChild(changed).ok, false);
});

void test('same-prefix installed profile and unavailable selected file refuse', () => {
  const outside = childReceipt();
  outside.installed_byte_identity.extension_root = identityFixtureRoot;
  assert.equal(validateChild(outside).ok, false);
  const absent = childReceipt();
  absent.installed_byte_identity.before_provider.path = path.join(installedExtensionRoot, 'absent');
  assert.equal(validateChild(absent).ok, false);
});

const installedSubject = {
  revision: 'a'.repeat(40),
  serverSourceRevision: 'a'.repeat(40),
  serverSha256: 'b'.repeat(64),
  vsixPath: 'candidate.vsix',
  vsixSha256: 'c'.repeat(64),
  sourceLabel: 'local',
};
const installedRegistry = { first: { suite: 'firstJourney' }, second: { suite: 'secondJourney' } };

function installedReceipt(env, overrides = {}) {
  return {
    schema_version: 'installed_journey.v1',
    journey: env.PERL_LSP_INSTALLED_JOURNEY,
    run_id: env.PERL_LSP_INSTALLED_JOURNEY_RUN_ID,
    outcome: 'completed',
    source_revision: env.PERL_LSP_CURRENT_SOURCE_SHA,
    server_source_revision: env.PERL_LSP_SERVER_SOURCE_SHA,
    vsix_sha256: env.PERL_LSP_VSIX_SHA256,
    installed_server_sha256: env.PERL_LSP_SERVER_ARTIFACT_SHA256,
    binary_resolution_source: 'bundled',
    binary_resolution_status: 'ok',
    observations: [{ phase: 'opened' }],
    ...overrides,
  };
}

function runInstalledForTest(run, names = ['first']) {
  const receiptsDir = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-installed-journeys-'));
  try {
    return runInstalledJourneys({
      names,
      baseEnv: {},
      subject: installedSubject,
      receiptsDir,
      run,
      interpretFailure: (result) => ({ status: 'failed', exit_code: result.status, reason: 'x' }),
      registry: installedRegistry,
    });
  } finally {
    fs.rmSync(receiptsDir, { recursive: true, force: true });
  }
}

void test('installed journey requests reject unknown and repeated names', () => {
  assert.deepEqual(requestedInstalledJourneys('', installedRegistry), []);
  assert.deepEqual(requestedInstalledJourneys('second, first', installedRegistry), [
    'second',
    'first',
  ]);
  for (const value of ['missing', 'first,', 'toString']) {
    assert.throws(() => requestedInstalledJourneys(value, installedRegistry), /unknown journey/);
  }
  assert.throws(() => requestedInstalledJourneys('first,first', installedRegistry), /repeats/);
});

void test('every registered installed journey names an existing test file', () => {
  for (const { suite } of Object.values(INSTALLED_JOURNEYS)) {
    assert.ok(
      fs.existsSync(path.join(__dirname, '..', 'src/test/published', `${suite}.test.ts`)),
      suite,
    );
  }
});

void test('installed journeys run alone with the indexing defaults users get', () => {
  const env = installedJourneyEnv(
    {
      PATH: '/bin',
      PERL_LSP_E2E: '1',
      PERL_LSP_EAGER_WORKSPACE_INDEXING: '0',
      PERL_LSP_DIAGNOSTIC_MODE: 'normal',
      PERL_LSP_PACKAGED_BUNDLE_SMOKE: '1',
      PERL_LSP_CURRENT_SOURCE_SMOKE: '1',
      PERL_LSP_TEST_EXPLORER_JOURNEY: '1',
      PERL_LSP_INSTALLED_JOURNEYS: 'first',
      PERL_LSP_CRASH_RECOVERY_LEG: 'breaker',
      PERL_LSP_FIRST_HOUR_SERVER_PATH: 'server',
      PERL_LSP_VSCODE_VERSION: '1.125.0',
    },
    'first',
    { ...installedSubject, receiptFile: 'receipt.json', runId: 'run' },
    {
      suite: 'firstJourney',
      env: (base) => ({ PATH: `/shim:${base.PATH}` }),
      settings: { 'perl-lsp.critic.enabled': true },
    },
  );
  assert.deepEqual(env, {
    PATH: '/shim:/bin',
    PERL_LSP_VSCODE_VERSION: '1.125.0',
    PERL_LSP_INSTALLED_JOURNEY: 'firstJourney',
    PERL_LSP_INSTALLED_JOURNEY_SETTINGS: '{"perl-lsp.critic.enabled":true}',
    PERL_LSP_INSTALLED_JOURNEY_RECEIPT: 'receipt.json',
    PERL_LSP_INSTALLED_JOURNEY_RUN_ID: 'run',
    PERL_LSP_CURRENT_SOURCE_SHA: 'a'.repeat(40),
    PERL_LSP_SERVER_SOURCE_SHA: 'a'.repeat(40),
    PERL_LSP_SERVER_ARTIFACT_SHA256: 'b'.repeat(64),
    PERL_LSP_PUBLISHED_EXTENSION_SOURCE: 'vsix',
    PERL_LSP_PUBLISHED_VSIX_PATH: 'candidate.vsix',
    PERL_LSP_VSIX_SHA256: 'c'.repeat(64),
    PERL_LSP_SMOKE_SOURCE_LABEL: 'local-first',
  });
});

void test('installed journeys pass only with a receipt bound to this run', () => {
  const write = (overrides) => (env) => {
    fs.mkdirSync(path.dirname(env.PERL_LSP_INSTALLED_JOURNEY_RECEIPT), { recursive: true });
    fs.writeFileSync(
      env.PERL_LSP_INSTALLED_JOURNEY_RECEIPT,
      JSON.stringify(installedReceipt(env, overrides)),
    );
    return { phase: 'child', result: { status: 0 } };
  };
  assert.equal(runInstalledForTest(write({})).status, 'pass');
  for (const overrides of [
    { run_id: 'earlier-run' },
    { journey: 'secondJourney' },
    { outcome: 'failed' },
    { source_revision: 'f'.repeat(40) },
    { server_source_revision: 'f'.repeat(40) },
    { vsix_sha256: 'f'.repeat(64) },
    { installed_server_sha256: 'f'.repeat(64) },
    { binary_resolution_source: 'path' },
    { binary_resolution_status: 'error' },
    { schema_version: 'other' },
    { observations: [] },
  ]) {
    assert.equal(
      runInstalledForTest(write(overrides)).status,
      'not_proven',
      JSON.stringify(overrides),
    );
  }
  assert.equal(
    runInstalledForTest(() => ({ phase: 'child', result: { status: 0 } })).status,
    'not_proven',
  );
});

void test('a failed installed journey fails the run without hiding later journeys', () => {
  /** @type {(string | undefined)[]} */
  const ran = [];
  const result = runInstalledForTest(
    (env) => {
      ran.push(env.PERL_LSP_INSTALLED_JOURNEY);
      if (env.PERL_LSP_INSTALLED_JOURNEY === 'firstJourney') {
        return { phase: 'child', result: { status: 1 } };
      }
      fs.mkdirSync(path.dirname(env.PERL_LSP_INSTALLED_JOURNEY_RECEIPT ?? ''), { recursive: true });
      fs.writeFileSync(
        env.PERL_LSP_INSTALLED_JOURNEY_RECEIPT ?? '',
        JSON.stringify(installedReceipt(env)),
      );
      return { phase: 'child', result: { status: 0 } };
    },
    ['first', 'second'],
  );
  assert.deepEqual(ran, ['firstJourney', 'secondJourney']);
  assert.equal(result.status, 'failed');
  assert.equal(result.reason, 'first failed: x');
  assert.equal(result.journeys.second?.status, 'pass');
  const base = {
    package_creation: { status: 'pass' },
    package_inventory: { status: 'pass' },
    behavioral_smoke: { status: 'pass' },
  };
  assert.equal(computeOverallStatus({ ...base, installed_journeys: result }), 'failed');
  assert.equal(
    computeOverallStatus({ ...base, installed_journeys: { status: 'not_proven' } }),
    'not_proven',
  );
  assert.equal(computeOverallStatus({ ...base, installed_journeys: { status: 'pass' } }), 'pass');
});
