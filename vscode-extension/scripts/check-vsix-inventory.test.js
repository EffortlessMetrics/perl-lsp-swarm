const assert = require('node:assert/strict');
const { test } = require('node:test');
const crypto = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const JSZip = require('jszip');
const {
  baselineForPlatform,
  bundleTargetForPackagedFile,
  classifyInventoryViolations,
  compareInventory,
  currentSourceBundleFile,
  currentSourceBundleFiles,
  formatViolations,
  parseArgs,
  platformForPackagedFile,
  rollingDapStaged,
  summarizeInventory,
} = require('./check-vsix-inventory');

void test('rejects unknown, missing, and duplicate archive arguments', () => {
  assert.throws(() => parseArgs(['--wrong']), /Unknown argument/);
  assert.throws(() => parseArgs(['--vsix']), /requires a value/);
  assert.throws(() => parseArgs(['--vsix', 'one.vsix', '--vsix', 'two.vsix']), /duplicate --vsix/);
  assert.throws(
    () => parseArgs(['--update-baseline', '--update-baseline']),
    /duplicate --update-baseline/,
  );
});

void test('summarizes packaged file sizes', () => {
  assert.deepEqual(
    summarizeInventory([
      { file: 'a.txt', bytes: 2 },
      { file: 'b.js', bytes: 3 },
    ]),
    {
      schema_version: 1,
      total_files: 2,
      total_bytes: 5,
      files: { 'a.txt': 2, 'b.js': 3 },
    },
  );
});

void test('rejects package growth and inventory drift', () => {
  const violations = compareInventory(
    { total_files: 2, total_bytes: 8, files: { 'a.txt': 5, 'new.js': 3 } },
    { total_files: 2, total_bytes: 5, files: { 'a.txt': 2, 'old.js': 3 } },
  );
  assert.deepEqual(violations, [
    'total bytes grew from 5 to 8',
    'file a.txt grew from 2 to 5 bytes',
    'new packaged file: new.js',
    'baseline packaged file is missing: old.js',
  ]);
});

/**
 * A red packaging step must say *which* file exceeded *which* baseline, not
 * only that something failed. These assertions are the content contract the
 * #16570 origin investigation lacked.
 */
void test('an over-sized packaged file names the file, its baseline, and its actual size', () => {
  const violations = compareInventory(
    { total_files: 1, total_bytes: 27000, files: { 'readme.md': 27000 } },
    { total_files: 1, total_bytes: 26678, files: { 'readme.md': 26678 } },
  );

  const rendered = formatViolations(violations);
  assert.match(rendered, /readme\.md/);
  assert.match(rendered, /26678/);
  assert.match(rendered, /27000/);
  // Every violation keeps its own line, so one bad file cannot hide another.
  assert.equal(
    rendered.split('\n').filter((line) => line.trim().length > 0).length,
    violations.length,
  );
});

void test('a missing packaged file names the file rather than only that one is', () => {
  const violations = compareInventory(
    { total_files: 0, total_bytes: 0, files: {} },
    { total_files: 1, total_bytes: 10, files: { 'extension/package.json': 10 } },
  );

  assert.deepEqual(violations, ['baseline packaged file is missing: extension/package.json']);
  assert.match(formatViolations(violations), /extension\/package\.json/);
});

void test('an empty violation set renders no misleading bullet list', () => {
  assert.equal(formatViolations([]), '');
});

void test('classifies byte-only growth separately from structural package drift', () => {
  assert.equal(
    classifyInventoryViolations([
      'total bytes grew from 10 to 12',
      'file out/extension.js grew from 8 to 10 bytes',
    ]),
    'size_only',
  );
  assert.equal(classifyInventoryViolations(['new packaged file: unexpected.exe']), 'structural');
});

void test('near-miss size messages are never classified as size-only', () => {
  // size_only admits installed behavior through behavior_safe, so messages
  // that merely resemble the size pattern must stay structural.
  assert.equal(
    classifyInventoryViolations(['file out/extension.js grew from 8 to 10']),
    'structural',
  );
  assert.equal(
    classifyInventoryViolations(['file out/extension.js grew from 8 to 10 bytes; see receipt']),
    'structural',
  );
  assert.equal(classifyInventoryViolations(['total bytes grew from 10 to 12 ']), 'structural');
});

void test('classifies an unchanged inventory as pass', () => {
  assert.equal(classifyInventoryViolations([]), 'pass');
});

void test('uses only the current platform baseline entries', () => {
  const baseline = {
    total_files: 3,
    total_bytes: 20,
    files: {
      'README.md': 2,
      'bin/win32-x64/perllsp.exe': 10,
      'bin/linux-x64/perllsp': 8,
    },
  };
  const linuxBaseline = baselineForPlatform(baseline, 'linux', 'x64');

  assert.deepEqual(linuxBaseline, {
    schema_version: 1,
    total_files: 2,
    total_bytes: 10,
    files: { 'README.md': 2, 'bin/linux-x64/perllsp': 8 },
  });
  assert.deepEqual(
    compareInventory(
      {
        total_files: 3,
        total_bytes: 20,
        files: {
          'README.md': 2,
          'bin/linux-x64/perllsp': 8,
          'bin/win32-x64/perllsp.exe': 10,
        },
      },
      baseline,
      'linux',
      { arch: 'x64' },
    ),
    [],
  );
});

void test('still rejects growth for a platform-owned file', () => {
  const baseline = {
    total_files: 3,
    total_bytes: 20,
    files: {
      'README.md': 2,
      'bin/win32-x64/perllsp.exe': 10,
      'bin/linux-x64/perllsp': 8,
    },
  };

  assert.deepEqual(
    compareInventory(
      {
        total_files: 2,
        total_bytes: 13,
        files: {
          'README.md': 2,
          'bin/win32-x64/perllsp.exe': 11,
        },
      },
      baseline,
      'win32',
      { arch: 'x64' },
    ),
    ['total bytes grew from 12 to 13', 'file bin/win32-x64/perllsp.exe grew from 10 to 11 bytes'],
  );
});

void test('accepts a known foreign platform bundle without requiring it on this host', () => {
  const baseline = {
    total_files: 3,
    total_bytes: 20,
    files: {
      'README.md': 2,
      'bin/win32-x64/perllsp.exe': 10,
      'bin/linux-x64/perllsp': 8,
    },
  };

  assert.deepEqual(
    compareInventory(
      {
        total_files: 3,
        total_bytes: 20,
        files: {
          'README.md': 2,
          'bin/linux-x64/perllsp': 8,
          'bin/win32-x64/perllsp.exe': 10,
        },
      },
      baseline,
      'linux',
      { arch: 'x64' },
    ),
    [],
  );
});

void test('rejects an unexpected foreign platform bundle', () => {
  const baseline = {
    total_files: 1,
    total_bytes: 2,
    files: { 'README.md': 2 },
  };

  assert.deepEqual(
    compareInventory(
      {
        total_files: 2,
        total_bytes: 12,
        files: { 'README.md': 2, 'bin/darwin-arm64/perllsp': 10 },
      },
      baseline,
      'linux',
      { arch: 'x64' },
    ),
    ['unexpected foreign-platform packaged file: bin/darwin-arm64/perllsp'],
  );
});

void test('allows the explicitly staged current-source target when no baseline exists', () => {
  const baseline = {
    total_files: 1,
    total_bytes: 2,
    files: { 'README.md': 2 },
  };
  const currentSourceFile = currentSourceBundleFile('darwin', 'arm64');

  assert.deepEqual(
    compareInventory(
      {
        total_files: 2,
        total_bytes: 12,
        files: { 'README.md': 2, [currentSourceFile]: 10 },
      },
      baseline,
      'darwin',
      { allowedFiles: [currentSourceFile], arch: 'arm64' },
    ),
    [],
  );
});

void test('checks an explicitly staged current-source target already in the baseline', () => {
  const baseline = {
    total_files: 2,
    total_bytes: 12,
    files: { 'README.md': 2, 'bin/darwin-arm64/perllsp': 10 },
  };
  const currentSourceFile = currentSourceBundleFile('darwin', 'arm64');

  assert.deepEqual(
    compareInventory(
      {
        total_files: 2,
        total_bytes: 13,
        files: { 'README.md': 2, [currentSourceFile]: 11 },
      },
      baseline,
      'darwin',
      { allowedFiles: [currentSourceFile], arch: 'arm64' },
    ),
    [],
  );
});

void test('allows only the exact current-source server and DAP target', () => {
  const baseline = {
    total_files: 1,
    total_bytes: 2,
    files: { 'README.md': 2 },
  };
  /** @type {[string, string]} */
  const allowed = /** @type {[string, string]} */ (currentSourceBundleFiles('linux', 'x64', true));

  assert.deepEqual(
    compareInventory(
      {
        total_files: 3,
        total_bytes: 12,
        files: { 'README.md': 2, [allowed[0]]: 4, [allowed[1]]: 6 },
      },
      baseline,
      'linux',
      { allowedFiles: allowed, arch: 'x64' },
    ),
    [],
  );
  assert.deepEqual(
    compareInventory(
      {
        total_files: 3,
        total_bytes: 12,
        files: { 'README.md': 2, [allowed[0]]: 4, [allowed[1]]: 6 },
      },
      baseline,
      'linux',
      { allowedFiles: [allowed[0]], arch: 'x64' },
    ),
    [
      'file count grew from 1 to 2',
      'total bytes grew from 2 to 8',
      'new packaged file: bin/linux-x64/perl-dap',
    ],
  );
  assert.deepEqual(
    compareInventory(
      {
        total_files: 3,
        total_bytes: 12,
        files: { 'README.md': 2, [allowed[0]]: 4, 'bin/linux-arm64/perl-dap': 6 },
      },
      baseline,
      'linux',
      { allowedFiles: allowed, arch: 'x64' },
    ),
    ['unexpected foreign-platform packaged file: bin/linux-arm64/perl-dap'],
  );
});

void test('does not exempt a DAP target when this run staged only the server', () => {
  const currentSourceServer = currentSourceBundleFiles('linux', 'x64', false);
  assert.deepEqual(currentSourceServer, ['bin/linux-x64/perllsp']);
});

void test('selects the exact platform and architecture baseline', () => {
  const baseline = {
    total_files: 3,
    total_bytes: 30,
    files: {
      'README.md': 2,
      'bin/linux-x64/perllsp': 10,
      'bin/linux-arm64/perllsp': 18,
    },
  };

  assert.deepEqual(
    compareInventory(
      {
        total_files: 2,
        total_bytes: 12,
        files: { 'README.md': 2, 'bin/linux-x64/perllsp': 10 },
      },
      baseline,
      'linux',
      { arch: 'x64' },
    ),
    [],
  );
});

void test('does not classify ordinary files as platform-owned', () => {
  assert.equal(platformForPackagedFile('assets/demo-project/main.pl'), null);
  assert.equal(platformForPackagedFile('bin/win32-x64/perllsp.exe'), 'win32');
  assert.equal(platformForPackagedFile('bin/linux-x64/perllsp'), 'linux');
  assert.equal(platformForPackagedFile('bin/darwin-arm64/perllsp'), 'darwin');
});

void test('classifies musl bundle members as alpine-owned', () => {
  assert.equal(platformForPackagedFile('bin/alpine-x64/perllsp'), 'alpine');
  assert.equal(platformForPackagedFile('bin/alpine-arm64/perllsp'), 'alpine');
  assert.equal(bundleTargetForPackagedFile('bin/alpine-x64/perllsp'), 'alpine-x64');
  assert.equal(bundleTargetForPackagedFile('bin/alpine-arm64/perl-dap'), 'alpine-arm64');
  assert.equal(bundleTargetForPackagedFile('assets/demo-project/main.pl'), null);
});

void test('scopes an alpine baseline member to the alpine target', () => {
  const baseline = {
    total_files: 3,
    total_bytes: 20,
    files: {
      'README.md': 2,
      'bin/alpine-x64/perllsp': 8,
      'bin/linux-x64/perllsp': 10,
    },
  };

  assert.deepEqual(baselineForPlatform(baseline, 'linux', 'x64'), {
    schema_version: 1,
    total_files: 2,
    total_bytes: 12,
    files: { 'README.md': 2, 'bin/linux-x64/perllsp': 10 },
  });
  assert.deepEqual(baselineForPlatform(baseline, 'alpine', 'x64'), {
    schema_version: 1,
    total_files: 2,
    total_bytes: 10,
    files: { 'README.md': 2, 'bin/alpine-x64/perllsp': 8 },
  });
});

void test('reports a musl payload inside a glibc package as foreign', () => {
  const baseline = {
    total_files: 2,
    total_bytes: 12,
    files: { 'README.md': 2, 'bin/linux-x64/perllsp': 10 },
  };

  assert.deepEqual(
    compareInventory(
      {
        total_files: 3,
        total_bytes: 20,
        files: {
          'README.md': 2,
          'bin/linux-x64/perllsp': 10,
          'bin/alpine-x64/perllsp': 8,
        },
      },
      baseline,
      'linux',
      { arch: 'x64' },
    ),
    ['unexpected foreign-platform packaged file: bin/alpine-x64/perllsp'],
  );
});

void test('reports a glibc payload inside a musl package as foreign', () => {
  const baseline = {
    total_files: 2,
    total_bytes: 10,
    files: { 'README.md': 2, 'bin/alpine-x64/perllsp': 8 },
  };

  assert.deepEqual(
    compareInventory(
      {
        total_files: 3,
        total_bytes: 20,
        files: {
          'README.md': 2,
          'bin/alpine-x64/perllsp': 8,
          'bin/linux-x64/perllsp': 10,
        },
      },
      baseline,
      'alpine',
      { arch: 'x64' },
    ),
    ['unexpected foreign-platform packaged file: bin/linux-x64/perllsp'],
  );
});

void test('accepts an alpine package that carries only its own musl payload', () => {
  const baseline = {
    total_files: 2,
    total_bytes: 10,
    files: { 'README.md': 2, 'bin/alpine-x64/perllsp': 8 },
  };

  assert.deepEqual(
    compareInventory(
      {
        total_files: 2,
        total_bytes: 10,
        files: { 'README.md': 2, 'bin/alpine-x64/perllsp': 8 },
      },
      baseline,
      'alpine',
      { arch: 'x64' },
    ),
    [],
  );
  assert.deepEqual(
    compareInventory(
      {
        total_files: 2,
        total_bytes: 10,
        files: { 'README.md': 2, 'bin/alpine-arm64/perllsp': 8 },
      },
      baseline,
      'alpine',
      { arch: 'x64' },
    ),
    [
      'unexpected foreign-platform packaged file: bin/alpine-arm64/perllsp',
      'baseline packaged file is missing: bin/alpine-x64/perllsp',
    ],
  );
});

const extensionRoot = path.resolve(__dirname, '..');
const checker = path.join(__dirname, 'check-vsix-inventory.js');
const baseline = JSON.parse(
  fs.readFileSync(path.join(__dirname, 'vsix-inventory-baseline.json'), 'utf8'),
);
const packageVersion = JSON.parse(
  fs.readFileSync(path.join(extensionRoot, 'package.json'), 'utf8'),
).version;
const sourceSha = 'a'.repeat(40);
const topologySha = 'b'.repeat(64);

function sha256(value) {
  return crypto.createHash('sha256').update(value).digest('hex');
}

function semanticInventory(files) {
  const inventory = {
    schema_version: 1,
    total_files: Object.keys(files).length,
    total_bytes: Object.values(files).reduce((sum, bytes) => sum + bytes, 0),
    files: Object.fromEntries(Object.entries(files).sort()),
  };
  return { inventory, sha: sha256(Buffer.from(JSON.stringify(inventory))) };
}

async function fixture(
  directory,
  extraFiles = {},
  missingMembers = [],
  { platform = 'win32', arch = 'x64' } = {},
) {
  const target = `${platform}-${arch}`;
  const executableSuffix = platform === 'win32' ? '.exe' : '';
  const files = {
    ...baseline.files,
    [`bin/${target}/perllsp${executableSuffix}`]: 6,
    [`bin/${target}/perl-dap${executableSuffix}`]: 3,
    ...extraFiles,
  };
  for (const member of missingMembers) {
    const filename = member.endsWith(executableSuffix) ? member : `${member}${executableSuffix}`;
    delete files[`bin/${target}/${filename}`];
  }
  const archive = new JSZip();
  for (const [name, bytes] of Object.entries(files)) {
    archive.file(`extension/${name}`, Buffer.alloc(bytes));
  }
  archive.file('[Content_Types].xml', '<Types/>');
  archive.file('extension.vsixmanifest', '<PackageManifest/>');
  const vsixPath = path.join(directory, 'fixture.vsix');
  fs.writeFileSync(vsixPath, await archive.generateAsync({ type: 'nodebuffer' }));
  const projection = {
    releaseTopologySha256: topologySha,
    targets: [
      {
        target: 'x86_64-pc-windows-msvc',
        os: 'windows',
        architecture: 'x86_64',
        libc: null,
        archiveName: 'fixture.zip',
        requiredMembers: ['perllsp.exe', 'perl-dap.exe'],
      },
    ],
    includeUniversalManaged: false,
  };
  const projectionPath = path.join(directory, 'projection.json');
  fs.writeFileSync(projectionPath, JSON.stringify(projection));
  const inventory = semanticInventory(files);
  const manifest = {
    schema: 'vsix_candidate_payload.v1',
    extension: { id: 'EffortlessMetrics.perl-lsp-rs', version: packageVersion, sourceSha },
    candidate: { id: 'fixture', release: packageVersion, sourceSha },
    releaseTopologySha256: topologySha,
    package: {
      vscodeTargetId: 'win32-x64',
      rustTarget: 'x86_64-pc-windows-msvc',
      mode: 'target_specific',
      inventorySha256: inventory.sha,
    },
    server: {
      candidateId: 'fixture',
      target: 'x86_64-pc-windows-msvc',
      member: 'perllsp.exe',
      sha256: sha256(Buffer.alloc(6)),
      identityRef: 'fixture:server',
    },
    dap: {
      disposition: 'required_present',
      payload: {
        candidateId: 'fixture',
        target: 'x86_64-pc-windows-msvc',
        member: 'perl-dap.exe',
        sha256: sha256(Buffer.alloc(3)),
        identityRef: 'fixture:dap',
      },
    },
  };
  const manifestPath = path.join(directory, 'manifest.json');
  fs.writeFileSync(manifestPath, JSON.stringify(manifest));
  return { manifest, manifestPath, projectionPath, vsixPath, files };
}

/** @param {{ manifest?: boolean, currentSourceSmoke?: boolean, currentSourceDapStaged?: boolean }} [options] */
function runChecker(paths, options = {}) {
  const { currentSourceSmoke = false, currentSourceDapStaged, manifest = true } = options;
  /** @type {Record<string, string>} */
  const environment = {
    ...process.env,
    PERL_LSP_CANDIDATE_PAYLOAD_MANIFEST: paths.manifestPath,
    PERL_LSP_VSIX_PROJECTION_INPUT: paths.projectionPath,
    PERL_LSP_VSCODE_TARGET: 'win32-x64',
  };
  delete environment.PERL_LSP_CURRENT_SOURCE_DAP_STAGED;
  if (currentSourceSmoke) environment.PERL_LSP_CURRENT_SOURCE_SMOKE = '1';
  if (currentSourceDapStaged !== undefined) {
    environment.PERL_LSP_CURRENT_SOURCE_DAP_STAGED = currentSourceDapStaged ? '1' : '0';
  }
  if (!manifest) {
    delete environment.PERL_LSP_CANDIDATE_PAYLOAD_MANIFEST;
    delete environment.PERL_LSP_VSIX_PROJECTION_INPUT;
  }
  const result = spawnSync(process.execPath, [checker, '--vsix', paths.vsixPath], {
    cwd: extensionRoot,
    env: environment,
    encoding: 'utf8',
    windowsHide: true,
  });
  if (result.error) throw new Error(`checker failed to launch: ${result.error.message}`);
  return result;
}

void test('CLI exposes an unstaged current-source DAP instead of exempting stale state', async () => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-current-source-dap-'));
  try {
    const paths = await fixture(directory, {}, [], {
      platform: process.platform,
      arch: process.arch,
    });
    const unstaged = runChecker(paths, { currentSourceSmoke: true, manifest: false });
    assert.notEqual(unstaged.status, 0, `${unstaged.stdout}\n${unstaged.stderr}`);
    assert.match(`${unstaged.stdout}\n${unstaged.stderr}`, /perl-dap|packaged file/);
    const staged = runChecker(paths, {
      currentSourceSmoke: true,
      currentSourceDapStaged: true,
      manifest: false,
    });
    assert.equal(staged.status, 0, `${staged.stdout}\n${staged.stderr}`);
  } finally {
    fs.rmSync(directory, { recursive: true, force: true });
  }
});

void test('CLI admits validated manifest server and DAP members', async () => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-manifest-'));
  try {
    const paths = await fixture(directory);
    const result = runChecker(paths);
    assert.equal(result.status, 0, `${result.stdout}\n${result.stderr}`);
    assert.match(result.stdout, /"violations": \[\]/);
  } finally {
    fs.rmSync(directory, { recursive: true, force: true });
  }
});

void test('CLI rejects forged manifest identity and inventory claims', async () => {
  /** @type {Record<string, RegExp>} */
  const expectedErrors = {
    schema: /canonical projection output/,
    member: /member disagrees with the topology projection/,
    target: /canonical projection output/,
    inventory: /inventory SHA does not match/,
  };
  for (const [mutation, expectedError] of Object.entries(expectedErrors)) {
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-manifest-'));
    try {
      const paths = await fixture(directory);
      const manifest = JSON.parse(fs.readFileSync(paths.manifestPath, 'utf8'));
      if (mutation === 'schema') manifest.schema = 'forged.v1';
      if (mutation === 'member') manifest.server.member = 'forged.exe';
      if (mutation === 'target') manifest.package.vscodeTargetId = 'linux-x64';
      if (mutation === 'inventory') manifest.package.inventorySha256 = 'c'.repeat(64);
      fs.writeFileSync(paths.manifestPath, JSON.stringify(manifest));
      const result = runChecker(paths);
      assert.notEqual(result.status, 0, `${mutation} unexpectedly passed`);
      assert.match(`${result.stdout}\n${result.stderr}`, expectedError);
    } finally {
      fs.rmSync(directory, { recursive: true, force: true });
    }
  }
});

void test('CLI rejects foreign native and unrelated additions despite matching manifest digest', async () => {
  for (const extra of ['bin/linux-x64/perllsp', 'unexpected/extra.txt']) {
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-manifest-'));
    try {
      const paths = await fixture(directory, { [extra]: 4 });
      const manifest = JSON.parse(fs.readFileSync(paths.manifestPath, 'utf8'));
      manifest.package.inventorySha256 = semanticInventory(paths.files).sha;
      fs.writeFileSync(paths.manifestPath, JSON.stringify(manifest));
      const result = runChecker(paths, { currentSourceSmoke: true });
      assert.notEqual(result.status, 0, `${extra} unexpectedly passed`);
      assert.match(result.stdout, /unexpected|foreign|new packaged file/);
    } finally {
      fs.rmSync(directory, { recursive: true, force: true });
    }
  }
});

void test('CLI rejects a manifest whose required native member is absent', async () => {
  for (const member of ['perllsp.exe', 'perl-dap.exe']) {
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-manifest-'));
    try {
      const paths = await fixture(directory, {}, [member]);
      const result = runChecker(paths);
      assert.notEqual(result.status, 0, `${member} unexpectedly passed`);
      assert.match(
        `${result.stdout}\n${result.stderr}`,
        /member is missing from the produced VSIX/,
      );
    } finally {
      fs.rmSync(directory, { recursive: true, force: true });
    }
  }
});

const rollingAdapterTargets = /** @type {const} */ ([
  ['win32', 'bin/win32-x64/perl-dap.exe'],
  ['linux', 'bin/linux-x64/perl-dap'],
]);

for (const [platform, adapter] of rollingAdapterTargets) {
  void test(`rolling inventory requires the staged adapter on ${platform}`, () => {
    const env = {
      PERL_LSP_SMOKE_SOURCE_LABEL: 'rolling-installed-fixture',
      PERL_LSP_CURRENT_SOURCE_SMOKE: '1',
      PERL_LSP_CURRENT_SOURCE_DAP_STAGED: '1',
    };
    const files = currentSourceBundleFiles(platform, 'x64', true);
    const extension = { file: 'out/extension.js', bytes: 20 };
    const baseline = summarizeInventory([extension]);
    const serverOnly = [extension, { file: files[0], bytes: 14 }];
    function check(entries, environment) {
      return compareInventory(summarizeInventory(entries), baseline, platform, {
        arch: 'x64',
        allowedFiles: files,
        requireRollingDap: rollingDapStaged(environment),
      });
    }
    assert.deepEqual(check([...serverOnly, { file: adapter, bytes: 7000 }], env), []);
    const missing = check(serverOnly, env);
    assert.deepEqual(missing, [
      `staged rolling adapter is missing from the produced VSIX: ${adapter}`,
    ]);
    assert.equal(classifyInventoryViolations(missing), 'structural');
    assert.deepEqual(check(serverOnly, { ...env, PERL_LSP_SMOKE_SOURCE_LABEL: 'local' }), []);
    assert.deepEqual(check(serverOnly, { ...env, PERL_LSP_CURRENT_SOURCE_DAP_STAGED: '0' }), []);
  });
}
