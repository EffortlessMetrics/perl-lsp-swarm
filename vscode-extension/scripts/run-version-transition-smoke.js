#!/usr/bin/env node

/**
 * Installed upgrade and rollback proof (#5903).
 *
 *   node scripts/run-version-transition-smoke.js PRIOR.vsix CANDIDATE.vsix
 *
 * One VS Code profile and one project go through the steps a user takes: install the
 * released version, upgrade it, install the new version a second time, then go back.
 * Every step starts a fresh VS Code and runs `versionTransitionJourney.test.ts` in it.
 * Between the steps this script checks what only an outside observer can see: which
 * versions are on disk, that the user's settings files are untouched, and that no
 * server outlives its editor.
 *
 * Both packages must hold a server for this platform. Receipts go to
 * `PERL_LSP_SMOKE_RECEIPTS_DIR`, or to `target/receipts/vscode-smoke` by default.
 */

const crypto = require('crypto');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { spawnSync } = require('child_process');
const JSZip = require('jszip');
const { bundleTargetForPlatform, scanBundledServerProcesses } = require('./run-local-vsix-smoke');

const root = path.resolve(__dirname, '..');
const EXTENSION_ID = 'effortlessmetrics.perl-lsp-rs';

/** @param {string | Buffer} bytes */
function sha256(bytes) {
  return crypto.createHash('sha256').update(bytes).digest('hex');
}

/** Read the version and the packaged server's digest from a VSIX. */
async function readPackage(vsixPath) {
  const absolute = path.resolve(vsixPath);
  const zip = await JSZip.loadAsync(fs.readFileSync(absolute));
  const { directory, binaryName } = bundleTargetForPlatform();
  const manifest = zip.file('extension/package.json');
  const server = zip.file(`extension/bin/${directory}/${binaryName}`);
  if (!manifest) throw new Error(`${absolute} is not a VS Code extension package`);
  if (!server) throw new Error(`${absolute} has no server for ${directory}`);
  return {
    path: absolute,
    version: String(JSON.parse(await manifest.async('string')).version),
    serverSha256: sha256(await server.async('nodebuffer')),
  };
}

function transitionSteps(prior, candidate) {
  if (prior.version === candidate.version) {
    throw new Error(
      `both packages are version ${prior.version}; an upgrade needs two different versions`,
    );
  }
  return [
    { leg: 'before', subject: prior },
    { leg: 'upgraded', subject: candidate },
    { leg: 'reinstalled', subject: candidate },
    { leg: 'rolled-back', subject: prior },
  ];
}

/** Versions of this extension that VS Code will load from the profile. */
function installedVersions(extensionsDir) {
  const registry = path.join(extensionsDir, 'extensions.json');
  return JSON.parse(fs.readFileSync(registry, 'utf8'))
    .filter((entry) => String(entry.identifier?.id).toLowerCase() === EXTENSION_ID)
    .map((entry) => entry.version);
}

function writeProject(workspace, userDataDir) {
  const files = {
    [path.join(workspace, 'app.pl')]:
      'use strict;\nuse warnings;\nuse Greeting;\nprint Greeting::greet("world"), "\\n";\n',
    [path.join(workspace, 'lib', 'Greeting.pm')]:
      'package Greeting;\nuse strict;\nuse warnings;\nsub greet { return "hello $_[0]" }\n1;\n',
    // `autoPopulateNewFiles` exists in v0.17.0 only, so the newer version must leave it alone.
    [path.join(workspace, '.vscode', 'settings.json')]:
      '{\n  // chosen by the user\n  "perl-lsp.includePaths": ["site/perl", "lib"],\n  "perl-lsp.autoPopulateNewFiles": false\n}\n',
    [path.join(userDataDir, 'User', 'settings.json')]:
      '{\n  "perl-lsp.autoDownload": false,\n  "extensions.autoUpdate": "off"\n}\n',
  };
  for (const [file, text] of Object.entries(files)) {
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, text);
  }
  return files;
}

function changedFiles(files) {
  return Object.entries(files)
    .filter(([file, text]) => !fs.existsSync(file) || fs.readFileSync(file, 'utf8') !== text)
    .map(([file]) => `${file}: ${fs.existsSync(file) ? fs.readFileSync(file, 'utf8') : 'deleted'}`);
}

async function waitForNoServers(extensionsDir) {
  const deadline = Date.now() + 15_000;
  for (;;) {
    const running = scanBundledServerProcesses(extensionsDir);
    if (running.length === 0 || Date.now() > deadline) return running;
    await new Promise((resolve) => setTimeout(resolve, 250));
  }
}

/** @returns {Promise<{ leg: string, problems: string[], [key: string]: unknown }>} */
async function runStep({ leg, subject }, profile, files) {
  /** @type {NodeJS.ProcessEnv} */
  const env = {
    ...process.env,
    PERL_LSP_PUBLISHED_EXTENSION_SOURCE: 'vsix',
    PERL_LSP_PUBLISHED_VSIX_PATH: subject.path,
    PERL_LSP_SMOKE_RECEIPTS_DIR: profile.receipts,
    PERL_LSP_SMOKE_SOURCE_LABEL: `version-transition-${leg}`,
    PERL_LSP_SMOKE_USER_DATA_DIR: profile.userDataDir,
    PERL_LSP_SMOKE_EXTENSIONS_DIR: profile.extensionsDir,
    PERL_LSP_SMOKE_WORKSPACE: profile.workspace,
    PERL_LSP_VERSION_TRANSITION_SMOKE: '1',
    PERL_LSP_VERSION_TRANSITION_LEG: leg,
    PERL_LSP_VERSION_TRANSITION_EXPECTED: subject.version,
    PERL_LSP_VERSION_TRANSITION_SERVER_SHA256: subject.serverSha256,
    PERL_LSP_VERSION_TRANSITION_DIR: profile.receipts,
  };
  // The runner replaces the user's settings when this is set.
  delete env.PERL_LSP_FIRST_HOUR_SERVER_PATH;

  const receipt = path.join(profile.receipts, `${leg}.json`);
  fs.rmSync(receipt, { force: true });
  const host = spawnSync(
    process.execPath,
    [path.join(root, 'out/test/published/runPublishedSmoke.js')],
    { cwd: root, env, stdio: 'inherit', windowsHide: true },
  );

  const problems = [];
  if (host.error || host.status !== 0) {
    problems.push(`VS Code step failed: ${host.error?.message ?? `exit ${host.status}`}`);
  }
  if (!fs.existsSync(receipt)) problems.push('the step did not report what it saw');
  const versions = fs.existsSync(path.join(profile.extensionsDir, 'extensions.json'))
    ? installedVersions(profile.extensionsDir)
    : [];
  if (versions.length !== 1 || versions[0] !== subject.version) {
    problems.push(`expected only ${subject.version} installed, found ${JSON.stringify(versions)}`);
  }
  const running = await waitForNoServers(profile.extensionsDir);
  if (running.length > 0)
    problems.push(`still running after VS Code closed: ${running.join(', ')}`);
  const changed = changedFiles(files);
  if (changed.length > 0) problems.push(`user files changed: ${changed.join('\n')}`);
  return {
    leg,
    version: subject.version,
    server_sha256: subject.serverSha256,
    observed: fs.existsSync(receipt) ? JSON.parse(fs.readFileSync(receipt, 'utf8')) : null,
    problems,
  };
}

async function main(args = process.argv.slice(2)) {
  const [priorPath, candidatePath] = args;
  if (!priorPath || !candidatePath || args.length !== 2) {
    throw new Error('usage: run-version-transition-smoke.js PRIOR.vsix CANDIDATE.vsix');
  }
  const prior = await readPackage(priorPath);
  const candidate = await readPackage(candidatePath);
  const steps = transitionSteps(prior, candidate);

  const compile = spawnSync(
    process.execPath,
    [path.join(__dirname, 'governed-tsc.js'), '-p', './tsconfig.published-smoke.json'],
    { cwd: root, stdio: 'inherit', windowsHide: true },
  );
  if (compile.error || compile.status !== 0) throw new Error('the journey did not compile');

  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-version-transition-'));
  const receipts = path.join(
    path.resolve(process.env.PERL_LSP_SMOKE_RECEIPTS_DIR || '../target/receipts/vscode-smoke'),
    'version-transition',
  );
  const profile = {
    receipts,
    workspace: path.join(scratch, 'project'),
    userDataDir: path.join(scratch, 'user'),
    extensionsDir: path.join(scratch, 'extensions'),
  };
  fs.mkdirSync(receipts, { recursive: true });
  const results = [];
  try {
    const files = writeProject(profile.workspace, profile.userDataDir);
    for (const step of steps) {
      const result = await runStep(step, profile, files);
      results.push(result);
      process.stdout.write(
        `[version-transition] ${result.problems.length === 0 ? 'PASS' : 'FAIL'} ${step.leg} (${step.subject.version})\n` +
          result.problems.map((problem) => `  ${problem}\n`).join(''),
      );
      // Later steps would only repeat a failure on a profile already in doubt.
      if (result.problems.length > 0) break;
    }
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true });
  }
  const passed =
    results.length === steps.length && results.every((result) => result.problems.length === 0);
  fs.writeFileSync(
    path.join(receipts, 'result.json'),
    `${JSON.stringify(
      {
        schema_version: 'vscode_version_transition.v1',
        platform: `${process.platform}-${process.arch}`,
        prior_version: prior.version,
        candidate_version: candidate.version,
        passed,
        steps: results,
      },
      null,
      2,
    )}\n`,
  );
  return passed ? 0 : 1;
}

if (require.main === module) {
  main().then(
    (code) => {
      process.exitCode = code;
    },
    (error) => {
      process.stderr.write(`${error instanceof Error ? error.message : String(error)}\n`);
      process.exitCode = 1;
    },
  );
}

module.exports = { changedFiles, installedVersions, readPackage, transitionSteps, writeProject };
