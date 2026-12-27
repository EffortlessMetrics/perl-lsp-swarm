'use strict';

/**
 * Generates the license notices for the packages inside out/extension.js.
 *
 * Rolldown inlines every runtime dependency and .vscodeignore drops
 * node_modules/, so without this file the VSIX ships third-party code with
 * none of its license texts. The list comes from the modules Rolldown actually
 * put in the bundle, so a dependency change cannot leave it out of date.
 */

const fs = require('node:fs');
const path = require('node:path');

const NOTICES_FILE = 'THIRD_PARTY_NOTICES.txt';
const LICENSE_FILE_PATTERN = /^(?:licen[cs]e|copying|notice|third-?party-?notices?)(?:[.-].*)?$/i;
const SEPARATOR = '='.repeat(78);

/**
 * @typedef {{
 *   name: string,
 *   version: string,
 *   license: string,
 *   homepage: string | null,
 *   texts: string[],
 * }} PackageNotice
 */

/**
 * Directory of the package that owns a bundled module, or null for our own source.
 * @param {string} moduleId
 * @returns {string | null}
 */
function packageRootForModule(moduleId) {
  // Rolldown marks modules it makes up itself with a NUL prefix.
  if (moduleId.startsWith('\0')) return null;
  const normalized = (moduleId.split('?')[0] ?? '').replaceAll('\\', '/');
  const marker = '/node_modules/';
  const start = normalized.lastIndexOf(marker);
  if (start < 0) return null;
  const nameStart = start + marker.length;
  const segments = normalized.slice(nameStart).split('/');
  const name = segments.slice(0, segments[0]?.startsWith('@') ? 2 : 1).join('/');
  return normalized.slice(0, nameStart) + name;
}

/**
 * Find an installed dependency the way Node does, from the package outwards.
 * @param {string} name
 * @param {string} fromRoot
 * @returns {string | null}
 */
function resolveDependencyRoot(name, fromRoot) {
  let directory = path.resolve(fromRoot);
  for (;;) {
    const candidate = path.join(directory, 'node_modules', name);
    if (fs.existsSync(path.join(candidate, 'package.json'))) return candidate;
    const parent = path.dirname(directory);
    if (parent === directory) return null;
    directory = parent;
  }
}

/**
 * @param {string} root
 * @returns {PackageNotice}
 */
function readPackageNotice(root) {
  const manifest = JSON.parse(fs.readFileSync(path.join(root, 'package.json'), 'utf8'));
  const label = `${manifest.name}@${manifest.version}`;
  if (typeof manifest.license !== 'string' || manifest.license.trim() === '') {
    throw new Error(`Bundled package ${label} declares no license`);
  }
  const texts = fs
    .readdirSync(root)
    .filter((file) => LICENSE_FILE_PATTERN.test(file))
    .sort()
    .map((file) => fs.readFileSync(path.join(root, file), 'utf8').replaceAll('\r\n', '\n').trim())
    .filter((text) => text !== '');
  if (texts.length === 0) {
    throw new Error(`Bundled package ${label} ships no license text`);
  }
  return {
    name: manifest.name,
    version: manifest.version,
    license: manifest.license,
    homepage: typeof manifest.homepage === 'string' ? manifest.homepage : null,
    texts,
  };
}

/**
 * Notices for the bundled packages and everything they depend on. Dependencies
 * are followed because a package can publish them already inlined in its own
 * files, as tar 7 does with minipass, chownr and yallist. Those never show up
 * as separate modules.
 * @param {Iterable<string>} moduleIds
 * @returns {PackageNotice[]}
 */
function collectPackageNotices(moduleIds) {
  /** @type {string[]} */
  const pending = [];
  for (const moduleId of moduleIds) {
    const root = packageRootForModule(moduleId);
    if (root !== null) pending.push(path.resolve(root));
  }
  /** @type {Set<string>} */
  const visited = new Set();
  /** @type {Map<string, PackageNotice>} */
  const notices = new Map();
  for (let root = pending.pop(); root !== undefined; root = pending.pop()) {
    if (visited.has(root)) continue;
    visited.add(root);
    const notice = readPackageNotice(root);
    notices.set(`${notice.name}@${notice.version}`, notice);
    const manifest = JSON.parse(fs.readFileSync(path.join(root, 'package.json'), 'utf8'));
    for (const name of Object.keys(manifest.dependencies ?? {})) {
      const dependency = resolveDependencyRoot(name, root);
      if (dependency === null) {
        throw new Error(`Dependency ${name} of bundled package ${notice.name} is not installed`);
      }
      pending.push(dependency);
    }
  }
  return [...notices.entries()].sort(([a], [b]) => (a < b ? -1 : 1)).map(([, notice]) => notice);
}

/**
 * @param {PackageNotice[]} notices
 * @returns {string}
 */
function renderNotices(notices) {
  const sections = notices.map((notice) =>
    [
      SEPARATOR,
      `${notice.name} ${notice.version}`,
      `License: ${notice.license}`,
      ...(notice.homepage ? [notice.homepage] : []),
      SEPARATOR,
      '',
      notice.texts.join('\n\n'),
      '',
    ].join('\n'),
  );
  return [
    'Third-party notices for the Perl LSP extension for VS Code',
    '',
    'out/extension.js includes code from the packages below, under these licenses.',
    '',
    ...sections,
  ].join('\n');
}

/** Rolldown plugin that writes the notices next to the bundle. */
function thirdPartyNoticesPlugin() {
  return {
    name: 'third-party-notices',
    /**
     * @this {{ emitFile: (file: { type: 'asset', fileName: string, source: string }) => string }}
     * @param {unknown} _options
     * @param {Record<string, { type: string, moduleIds?: string[] }>} bundle
     */
    generateBundle(_options, bundle) {
      const moduleIds = Object.values(bundle).flatMap((output) => output.moduleIds ?? []);
      this.emitFile({
        type: 'asset',
        fileName: NOTICES_FILE,
        source: renderNotices(collectPackageNotices(moduleIds)),
      });
    },
  };
}

module.exports = {
  NOTICES_FILE,
  collectPackageNotices,
  packageRootForModule,
  renderNotices,
  thirdPartyNoticesPlugin,
};
