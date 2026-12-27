/**
 * The packaged extension must carry the license text of every third-party
 * package inside out/extension.js.
 *
 * The expected list is read from the source map of a real bundle, not from the
 * generator, so a generator that skips a package fails here.
 */

import { execFileSync } from 'child_process';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';

const EXT_ROOT = path.resolve(__dirname, '..', '..');
const NOTICES_FILE = 'THIRD_PARTY_NOTICES.txt';

interface PackageNotice {
  name: string;
  version: string;
  license: string;
  homepage: string | null;
  texts: string[];
}

const { collectPackageNotices } = require(
  path.join(EXT_ROOT, 'scripts', 'third-party-notices.js'),
) as { collectPackageNotices: (moduleIds: Iterable<string>) => PackageNotice[] };

/** Installed package directories that the source map says are in the bundle. */
function bundledPackageRoots(sourceMapPath: string): string[] {
  const { sources } = JSON.parse(fs.readFileSync(sourceMapPath, 'utf8')) as { sources: string[] };
  const roots = new Set<string>();
  for (const source of sources) {
    const file = path.resolve(path.dirname(sourceMapPath), source).replace(/\\/g, '/');
    const match = /^(.*\/node_modules\/(?:@[^/]+\/)?[^/]+)\//.exec(file);
    if (match?.[1]) roots.add(match[1]);
  }
  return [...roots];
}

describe('third-party notices of the bundled extension', () => {
  let directory: string;

  beforeEach(() => {
    directory = fs.mkdtempSync(path.join(os.tmpdir(), 'perl-lsp-notices-'));
  });

  afterEach(() => {
    fs.rmSync(directory, { recursive: true, force: true });
  });

  test('a real bundle carries the license text of every package in it', () => {
    const bundle = path.join(directory, 'extension.js');
    const script = `
      import { rolldown } from 'rolldown';
      import config from './rolldown.config.mjs';
      const { output, ...input } = config;
      const build = await rolldown(input);
      await build.write({ ...output, file: ${JSON.stringify(bundle)} });
    `;
    execFileSync(process.execPath, ['--input-type=module', '-e', script], {
      cwd: EXT_ROOT,
      stdio: 'pipe',
      timeout: 60_000,
    });

    const notices = fs.readFileSync(path.join(directory, NOTICES_FILE), 'utf8');
    const roots = bundledPackageRoots(`${bundle}.map`);
    // tar, yauzl and vscode-languageclient are the declared runtime dependencies.
    expect(roots.length).toBeGreaterThanOrEqual(3);
    for (const root of roots) {
      const manifest = JSON.parse(fs.readFileSync(path.join(root, 'package.json'), 'utf8')) as {
        name: string;
        version: string;
      };
      expect(notices).toContain(`\n${manifest.name} ${manifest.version}\n`);
      const licenseFile = fs.readdirSync(root).find((file) => /^licen[cs]e/i.test(file));
      if (!licenseFile) throw new Error(`${manifest.name} has no license file`);
      const text = fs.readFileSync(path.join(root, licenseFile), 'utf8').replace(/\r\n/g, '\n');
      expect(notices).toContain(text.trim());
    }
  }, 90_000);

  function writePackage(root: string, manifest: object, files: Record<string, string>): string {
    fs.mkdirSync(root, { recursive: true });
    fs.writeFileSync(path.join(root, 'package.json'), JSON.stringify(manifest));
    for (const [name, text] of Object.entries(files)) {
      fs.writeFileSync(path.join(root, name), text);
    }
    return path.join(root, 'index.js');
  }

  test('includes a dependency that its parent publishes already inlined', () => {
    const outer = path.join(directory, 'node_modules', 'outer');
    const entry = writePackage(
      outer,
      { name: 'outer', version: '1.0.0', license: 'MIT', dependencies: { '@s/inner': '^2.0.0' } },
      { LICENSE: 'outer text' },
    );
    writePackage(
      path.join(outer, 'node_modules', '@s', 'inner'),
      { name: '@s/inner', version: '2.0.0', license: 'BlueOak-1.0.0' },
      { 'LICENSE.md': 'inner text' },
    );

    const notices = collectPackageNotices([path.join(directory, 'src', 'own.ts'), entry]);

    expect(notices.map(({ name, texts }) => [name, texts])).toEqual([
      ['@s/inner', ['inner text']],
      ['outer', ['outer text']],
    ]);
  });

  test.each([
    ['no license text', { license: 'MIT' }, {}, 'ships no license text'],
    ['no declared license', {}, { LICENSE: 'text' }, 'declares no license'],
  ])('refuses to build with %s', (_label, fields, files, message) => {
    const entry = writePackage(
      path.join(directory, 'node_modules', 'bare'),
      { name: 'bare', version: '1.0.0', ...fields },
      files,
    );
    expect(() => collectPackageNotices([entry])).toThrow(message);
  });
});
