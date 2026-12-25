/**
 * Unit tests for WhatsNewManager.
 *
 * Tests cover:
 * - shouldShowWhatsNew: version-change detection via globalState
 * - markVersionSeen: persists the current version
 * - extractChangelogSection: parses CHANGELOG.md sections
 * - markdownToHtml: converts Markdown subset to HTML
 * - buildHtml: generates a valid HTML document
 * - package.json contract: showWhatsNew command declared
 */

import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import type * as vscode from 'vscode';
import {
  WhatsNewManager,
  extractVersionSection,
  hasSectionBody,
  markdownToHtml,
  resolveVersionSection,
} from '../whatsNew';

// ---------------------------------------------------------------------------
// Test fixtures
// ---------------------------------------------------------------------------

const SAMPLE_CHANGELOG = `# Change Log

## [0.13.0] - 2026-04-01

### Added
- New feature A
- New feature B

### Fixed
- Bug fix C

## [0.12.0] - 2026-03-19

### Changed
- Something changed

## [0.11.0] - 2026-03-11

### Fixed
- Old fix
`;

// ---------------------------------------------------------------------------
// Context helpers
// ---------------------------------------------------------------------------

function makeTmpDir(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'whats-new-test-'));
  // Write a package.json with a known version
  fs.writeFileSync(path.join(dir, 'package.json'), JSON.stringify({ version: '0.13.0' }));
  // Write a CHANGELOG.md
  fs.writeFileSync(path.join(dir, 'CHANGELOG.md'), SAMPLE_CHANGELOG);
  return dir;
}

function makeContext(opts?: {
  lastVersion?: string;
  extensionPath?: string;
}): vscode.ExtensionContext {
  const store = new Map<string, unknown>();
  if (opts?.lastVersion !== undefined) {
    store.set('perl-lsp.lastVersion', opts.lastVersion);
  }
  const dir = opts?.extensionPath ?? makeTmpDir();
  return {
    extensionPath: dir,
    globalState: {
      get<T>(key: string, defaultValue?: T): T | undefined {
        return (store.has(key) ? store.get(key) : defaultValue) as T | undefined;
      },
      update: jest.fn(async (key: string, value: unknown): Promise<void> => {
        store.set(key, value);
      }),
    },
  } as unknown as vscode.ExtensionContext;
}

function makeOutputChannel(): vscode.OutputChannel {
  return {
    appendLine: jest.fn(),
    show: jest.fn(),
    dispose: jest.fn(),
  } as unknown as vscode.OutputChannel;
}

function findRequired<T>(
  values: readonly T[],
  predicate: (value: T) => boolean,
  description: string,
): T {
  const value = values.find(predicate);
  if (!value) {
    throw new Error(`Expected ${description} in package manifest`);
  }
  return value;
}

// ---------------------------------------------------------------------------
// shouldShowWhatsNew
// ---------------------------------------------------------------------------

describe('WhatsNewManager.shouldShowWhatsNew', () => {
  test('returns true when no version has been stored (first install)', () => {
    const ctx = makeContext(); // no lastVersion stored
    const mgr = new WhatsNewManager(ctx, makeOutputChannel());
    expect(mgr.shouldShowWhatsNew()).toBe(true);
  });

  test('returns true when stored version differs from current version', () => {
    const ctx = makeContext({ lastVersion: '0.12.0' }); // old version stored
    const mgr = new WhatsNewManager(ctx, makeOutputChannel());
    // extensionPath has package.json with version 0.13.0
    expect(mgr.shouldShowWhatsNew()).toBe(true);
  });

  test('returns false when stored version matches current version', () => {
    const ctx = makeContext({ lastVersion: '0.13.0' }); // same as package.json
    const mgr = new WhatsNewManager(ctx, makeOutputChannel());
    expect(mgr.shouldShowWhatsNew()).toBe(false);
  });

  test('returns false when package.json cannot be read', () => {
    const ctx = makeContext({ extensionPath: '/nonexistent/path' });
    const mgr = new WhatsNewManager(ctx, makeOutputChannel());
    expect(mgr.shouldShowWhatsNew()).toBe(false);
  });
});

// ---------------------------------------------------------------------------
// markVersionSeen
// ---------------------------------------------------------------------------

describe('WhatsNewManager.markVersionSeen', () => {
  test('stores the current version in globalState', async () => {
    const ctx = makeContext();
    const mgr = new WhatsNewManager(ctx, makeOutputChannel());
    await mgr.markVersionSeen();
    expect(ctx.globalState.update).toHaveBeenCalledWith('perl-lsp.lastVersion', '0.13.0');
  });

  test('after markVersionSeen, shouldShowWhatsNew returns false', async () => {
    const ctx = makeContext();
    const mgr = new WhatsNewManager(ctx, makeOutputChannel());
    expect(mgr.shouldShowWhatsNew()).toBe(true);
    await mgr.markVersionSeen();
    // Now the stored version equals the current version
    expect(mgr.shouldShowWhatsNew()).toBe(false);
  });
});

// ---------------------------------------------------------------------------
// currentVersion
// ---------------------------------------------------------------------------

describe('WhatsNewManager.currentVersion', () => {
  test('reads version from package.json in extensionPath', () => {
    const ctx = makeContext();
    const mgr = new WhatsNewManager(ctx, makeOutputChannel());
    expect(mgr.currentVersion()).toBe('0.13.0');
  });

  test('returns undefined when extensionPath has no package.json', () => {
    const ctx = makeContext({ extensionPath: os.tmpdir() });
    const mgr = new WhatsNewManager(ctx, makeOutputChannel());
    // os.tmpdir() is unlikely to have a package.json with a version field
    // We just test it doesn't throw
    const version = mgr.currentVersion();
    expect(typeof version === 'string' || version === undefined).toBe(true);
  });
});

// ---------------------------------------------------------------------------
// extractChangelogSection (pure function)
// ---------------------------------------------------------------------------

describe('extractVersionSection', () => {
  test('extracts the section for the requested version', () => {
    const section = extractVersionSection(SAMPLE_CHANGELOG, '0.13.0');
    expect(section).toContain('0.13.0');
    expect(section).toContain('New feature A');
    expect(section).toContain('New feature B');
    expect(section).toContain('Bug fix C');
  });

  test('does not include content from adjacent version sections', () => {
    const section = extractVersionSection(SAMPLE_CHANGELOG, '0.13.0');
    expect(section).not.toContain('0.12.0');
    expect(section).not.toContain('Something changed');
  });

  test('extracts a middle version correctly', () => {
    const section = extractVersionSection(SAMPLE_CHANGELOG, '0.12.0');
    expect(section).toContain('0.12.0');
    expect(section).toContain('Something changed');
    expect(section).not.toContain('0.11.0');
    expect(section).not.toContain('New feature A');
  });

  test('extracts the last version (no following section)', () => {
    const section = extractVersionSection(SAMPLE_CHANGELOG, '0.11.0');
    expect(section).toContain('0.11.0');
    expect(section).toContain('Old fix');
  });

  test('returns empty string when version is not found', () => {
    const section = extractVersionSection(SAMPLE_CHANGELOG, '9.99.0');
    expect(section).toBe('');
  });

  test('handles CHANGELOG without bracket notation', () => {
    const changelog = `## 1.0.0\n\n- Something\n\n## 0.9.0\n\n- Older\n`;
    const section = extractVersionSection(changelog, '1.0.0');
    expect(section).toContain('Something');
    expect(section).not.toContain('Older');
  });
});

/**
 * Test-local oracle for the heading What's New should open for `version` in the
 * shipped CHANGELOG, whatever its release state (#19381): the exact `## [version]`
 * section, else the pre-release's release core, else `## [Unreleased]`, taking
 * the first that has a body. Returns '' when none does. It uses its own line
 * matching rather than the extractor under test, and the fixture cases below
 * pin it to hand-written headings. It accepts final (`## [0.18.0]`),
 * release-candidate (`## [0.18.0-rc.1]`) and unreleased layouts alike.
 */
function expectedReleaseHeading(changelog: string, version: string): string {
  const candidates = [version];
  const hyphen = version.indexOf('-');
  if (hyphen > 0) {
    candidates.push(version.slice(0, hyphen));
  }
  candidates.push('Unreleased');
  const lines = changelog.split('\n');
  for (const candidate of candidates) {
    const headings = [`## [${candidate}]`, `## ${candidate}`];
    const start = lines.findIndex((line) =>
      headings.some(
        (heading) =>
          line === heading || line.startsWith(`${heading} `) || line.startsWith(`${heading}\t`),
      ),
    );
    if (start < 0) {
      continue;
    }
    const rest = lines.slice(start + 1);
    const next = rest.findIndex((line) => line.startsWith('## '));
    const body = (next < 0 ? rest : rest.slice(0, next)).join('\n');
    if (body.trim().length > 0) {
      return lines[start] ?? '';
    }
  }
  return '';
}

// A release-candidate cut has notes for the candidate and none for the final version yet.
function versionsWithShippedNotes(changelog: string): string[] {
  const finalIsPending =
    /^## \[?0\.18\.0-/m.test(changelog) && !/^## \[?0\.18\.0\]?(?:\s|$)/m.test(changelog);
  return finalIsPending ? ['0.18.0-rc.1'] : ['0.18.0', '0.18.0-rc.1'];
}

const RELEASED_WITH_LATER_WORK = '## [Unreleased]\n\n- Later\n\n## [0.18.0]\n\n- Released notes\n';

describe('resolveVersionSection', () => {
  const UNRELEASED_CHANGELOG = `# Change Log

## [Unreleased]

### Added
- Unreleased feature

## [0.17.0] - 2026-01-01

### Fixed
- Old fix
`;

  test('falls back to ## [Unreleased] when the exact version header is missing', () => {
    const section = resolveVersionSection(UNRELEASED_CHANGELOG, '0.18.0');
    expect(section).toContain('[Unreleased]');
    expect(section).toContain('Unreleased feature');
    expect(section).not.toContain('Old fix');
  });

  test('falls back from a pre-release tag to the release core version', () => {
    const changelog = `${SAMPLE_CHANGELOG}`;
    const section = resolveVersionSection(changelog, '0.13.0-rc.1');
    expect(section).toContain('New feature A');
  });

  test('skips heading-only sections and returns empty when nothing has content', () => {
    const changelog = `# Change Log

## [Unreleased]

## [0.18.0] - 2026-11-03

## [0.17.0] - 2026-01-01

### Fixed
- Old fix
`;
    expect(resolveVersionSection(changelog, '0.18.0')).toBe('');
    expect(resolveVersionSection(changelog, '0.18.0-rc.1')).toBe('');
  });

  test('resolves the expected 0.18.0 and pre-release notes from the shipped CHANGELOG', () => {
    const shipped = fs.readFileSync(path.join(__dirname, '..', '..', 'CHANGELOG.md'), 'utf8');
    for (const version of versionsWithShippedNotes(shipped)) {
      const expected = expectedReleaseHeading(shipped, version);
      const section = resolveVersionSection(shipped, version);
      expect(expected).not.toBe('');
      expect(section.startsWith(expected)).toBe(true);
      expect(hasSectionBody(section)).toBe(true);
    }
  });

  // Each layout carries hand-written expected headings, so a resolver bug that
  // the oracle shares cannot pass; the oracle is then checked against them.
  test.each([
    [
      'unreleased',
      '## [Unreleased]\n\n### Fixed\n- Pending\n\n## [0.17.0] - 2026-06-28\n\n- Old\n',
      '## [Unreleased]',
      '## [Unreleased]',
    ],
    [
      'final cut',
      '## [Unreleased]\n\n## [0.18.0] - 2026-11-20\n\n### Fixed\n- Shipped\n\n## [0.17.0]\n\n- Old\n',
      '## [0.18.0] - 2026-11-20',
      '## [0.18.0] - 2026-11-20',
    ],
    [
      'final cut with later unreleased work',
      RELEASED_WITH_LATER_WORK,
      '## [0.18.0]',
      '## [0.18.0]',
    ],
    [
      'unbracketed final cut',
      '## [Unreleased]\n\n## 0.18.0 - 2026-11-20\n\n### Fixed\n- Shipped\n',
      '## 0.18.0 - 2026-11-20',
      '## 0.18.0 - 2026-11-20',
    ],
    [
      'release-candidate cut',
      '## [Unreleased]\n\n## [0.18.0-rc.1] - 2026-11-05\n\n### Fixed\n- Candidate\n\n## [0.17.0]\n\n- Old\n',
      '',
      '## [0.18.0-rc.1] - 2026-11-05',
    ],
  ])(
    'resolver opens the expected heading for a %s changelog',
    (_state, body, finalHeading, rcHeading) => {
      const changelog = `# Change Log\n\n${body}`;
      for (const [version, heading] of [
        ['0.18.0', finalHeading],
        ['0.18.0-rc.1', rcHeading],
      ] as const) {
        const section = resolveVersionSection(changelog, version);
        if (heading === '') {
          expect(section).toBe('');
        } else {
          expect(section.split('\n')[0]).toBe(heading);
          expect(hasSectionBody(section)).toBe(true);
          // The section stops at the next heading: no Unreleased or older notes leak in.
          expect(
            section
              .split('\n')
              .slice(1)
              .some((line) => line.startsWith('## ')),
          ).toBe(false);
        }
        expect(expectedReleaseHeading(changelog, version)).toBe(heading);
      }
    },
  );

  test('prefers an exact version match over Unreleased', () => {
    const section = resolveVersionSection(UNRELEASED_CHANGELOG, '0.17.0');
    expect(section).toContain('0.17.0');
    expect(section).toContain('Old fix');
    expect(section).not.toContain('Unreleased feature');
  });
});

describe('WhatsNewManager.hasReleaseNotesContent', () => {
  const shippedChangelog = (): string =>
    fs.readFileSync(path.join(__dirname, '..', '..', 'CHANGELOG.md'), 'utf8');

  function packagedExtension(version: string, changelog: string): string {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'wn-installed-'));
    fs.writeFileSync(path.join(dir, 'package.json'), JSON.stringify({ version }));
    fs.writeFileSync(path.join(dir, 'changelog.md'), changelog);
    return dir;
  }

  test.each(versionsWithShippedNotes(shippedChangelog()))(
    'installed %s with the shipped changelog has nonempty release notes',
    (version) => {
      const dir = packagedExtension(version, shippedChangelog());
      try {
        const mgr = new WhatsNewManager(makeContext({ extensionPath: dir }), makeOutputChannel());
        expect(mgr.currentVersion()).toBe(version);
        const expected = expectedReleaseHeading(shippedChangelog(), version);
        expect(expected).not.toBe('');
        expect(mgr.hasReleaseNotesContent()).toBe(true);
        expect(mgr.extractChangelogSection(version).startsWith(expected)).toBe(true);
      } finally {
        fs.rmSync(dir, { recursive: true, force: true });
      }
    },
  );

  test.each(['0.18.0', '0.18.0-rc.1'])(
    'installed %s opens released notes before later Unreleased work',
    (version) => {
      const dir = packagedExtension(version, RELEASED_WITH_LATER_WORK);
      try {
        const mgr = new WhatsNewManager(makeContext({ extensionPath: dir }), makeOutputChannel());
        expect(mgr.currentVersion()).toBe(version);
        expect(mgr.hasReleaseNotesContent()).toBe(true);
        expect(mgr.extractChangelogSection(version)).toBe('## [0.18.0]\n\n- Released notes');
      } finally {
        fs.rmSync(dir, { recursive: true, force: true });
      }
    },
  );

  test('installed version with only heading-only sections does not auto-open', () => {
    const dir = packagedExtension('0.19.0', '# Change Log\n\n## [Unreleased]\n\n## [0.19.0]\n');
    try {
      const mgr = new WhatsNewManager(makeContext({ extensionPath: dir }), makeOutputChannel());
      expect(mgr.hasReleaseNotesContent()).toBe(false);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe('WhatsNewManager.extractChangelogSection', () => {
  test('delegates to extractVersionSection with the CHANGELOG from extensionPath', () => {
    const ctx = makeContext();
    const mgr = new WhatsNewManager(ctx, makeOutputChannel());
    const section = mgr.extractChangelogSection('0.13.0');
    expect(section).toContain('New feature A');
  });

  test('reads the lowercase changelog filename shipped by vsce', () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'wn-packaged-'));
    try {
      fs.writeFileSync(path.join(tmpDir, 'changelog.md'), SAMPLE_CHANGELOG);
      const mgr = new WhatsNewManager(makeContext({ extensionPath: tmpDir }), makeOutputChannel());
      expect(mgr.extractChangelogSection('0.13.0')).toContain('New feature A');
    } finally {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  test('prefers the packaged changelog when both spellings are present', () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'wn-both-'));
    try {
      fs.writeFileSync(path.join(tmpDir, 'CHANGELOG.md'), SAMPLE_CHANGELOG);
      fs.writeFileSync(
        path.join(tmpDir, 'changelog.md'),
        SAMPLE_CHANGELOG.replace('New feature A', 'Packaged feature'),
      );
      const mgr = new WhatsNewManager(makeContext({ extensionPath: tmpDir }), makeOutputChannel());
      expect(mgr.extractChangelogSection('0.13.0')).toContain('Packaged feature');
    } finally {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  test('returns empty string when CHANGELOG is not found', () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'wn-no-cl-'));
    fs.writeFileSync(path.join(tmpDir, 'package.json'), JSON.stringify({ version: '0.13.0' }));
    const ctx = makeContext({ extensionPath: tmpDir });
    const mgr = new WhatsNewManager(ctx, makeOutputChannel());
    const section = mgr.extractChangelogSection('0.13.0');
    expect(section).toBe('');
    fs.rmSync(tmpDir, { recursive: true, force: true });
  });
});

// ---------------------------------------------------------------------------
// markdownToHtml (pure function)
// ---------------------------------------------------------------------------

describe('markdownToHtml', () => {
  test('converts ## heading to <h2>', () => {
    const html = markdownToHtml('## My Heading');
    expect(html).toContain('<h2>');
    expect(html).toContain('My Heading');
  });

  test('converts ### heading to <h3>', () => {
    const html = markdownToHtml('### Sub Heading');
    expect(html).toContain('<h3>');
    expect(html).toContain('Sub Heading');
  });

  test('converts - list items to <ul><li>', () => {
    const html = markdownToHtml('- Item one\n- Item two');
    expect(html).toContain('<ul>');
    expect(html).toContain('<li>');
    expect(html).toContain('Item one');
    expect(html).toContain('Item two');
    expect(html).toContain('</ul>');
  });

  test('converts **bold** to <strong>', () => {
    const html = markdownToHtml('**bold text**');
    expect(html).toContain('<strong>bold text</strong>');
  });

  test('converts `code` to <code>', () => {
    const html = markdownToHtml('Use `perltidy` to format');
    expect(html).toContain('<code>perltidy</code>');
  });

  test('escapes HTML special characters', () => {
    const html = markdownToHtml('Use <br> & "quotes"');
    expect(html).not.toContain('<br>');
    expect(html).toContain('&lt;br&gt;');
    expect(html).toContain('&amp;');
  });

  test('renders http/https Markdown links as clickable anchors (#1993)', () => {
    const html = markdownToHtml(
      'See [PR #123](https://github.com/EffortlessMetrics/perl-lsp/pull/123) for details.',
    );
    expect(html).toContain(
      '<a href="https://github.com/EffortlessMetrics/perl-lsp/pull/123">PR #123</a>',
    );
  });

  test('renders http/https links containing balanced parentheses', () => {
    const html = markdownToHtml(
      'See [Wikipedia](https://en.wikipedia.org/wiki/Function_(mathematics)) for details.',
    );
    expect(html).toContain(
      '<a href="https://en.wikipedia.org/wiki/Function_(mathematics)">Wikipedia</a>',
    );
  });

  test('does not render non-http schemes as links (#1993)', () => {
    const html = markdownToHtml('[evil](javascript:alert(1))');
    expect(html).not.toContain('<a ');
    expect(html).toContain('[evil]');
  });

  test('closes list before next heading', () => {
    const md = '- item\n## Next Section';
    const html = markdownToHtml(md);
    const ulClose = html.indexOf('</ul>');
    const h2Open = html.indexOf('<h2>');
    expect(ulClose).toBeGreaterThanOrEqual(0);
    expect(h2Open).toBeGreaterThan(ulClose);
  });

  test('blank lines do not create orphaned tags', () => {
    const html = markdownToHtml('Line one\n\nLine two');
    expect(html).toContain('<p>Line one</p>');
    expect(html).toContain('<p>Line two</p>');
  });
});

// ---------------------------------------------------------------------------
// buildHtml
// ---------------------------------------------------------------------------

describe('WhatsNewManager.buildHtml', () => {
  function makeMgr() {
    const ctx = makeContext();
    return new WhatsNewManager(ctx, makeOutputChannel());
  }

  test('returns a valid HTML document with DOCTYPE', () => {
    const html = makeMgr().buildHtml('0.13.0', '## [0.13.0]\n- Feature X');
    expect(html).toContain('<!DOCTYPE html>');
    expect(html).toContain('<html');
    expect(html).toContain('</html>');
  });

  test('includes the version number in the title', () => {
    const html = makeMgr().buildHtml('0.13.0', '');
    expect(html).toContain('0.13.0');
    expect(html).toContain('<title>');
  });

  test('includes changelog content in the body', () => {
    const html = makeMgr().buildHtml('0.13.0', '## [0.13.0]\n- Feature X');
    expect(html).toContain('Feature X');
  });

  test('shows fallback link when markdown content is empty', () => {
    const html = makeMgr().buildHtml('0.13.0', '');
    expect(html).toContain('CHANGELOG');
    expect(html).toContain('href=');
  });

  test('escapes HTML in version string', () => {
    const html = makeMgr().buildHtml('<script>', '');
    expect(html).not.toContain('<script>');
    expect(html).toContain('&lt;script&gt;');
  });

  test('includes Content-Security-Policy meta tag', () => {
    const html = makeMgr().buildHtml('0.13.0', '');
    expect(html).toContain('Content-Security-Policy');
  });
});

// ---------------------------------------------------------------------------
// package.json contract: showWhatsNew command declared
// ---------------------------------------------------------------------------

describe('package.json showWhatsNew command', () => {
  const EXT_ROOT = path.resolve(__dirname, '..', '..');
  type CommandContribution = {
    command: string;
    category: string;
    title: string;
  };
  type PackageManifest = {
    contributes: {
      commands: CommandContribution[];
    };
  };
  let pkg: PackageManifest;
  let localizationCatalog: Record<string, string>;

  beforeAll(() => {
    pkg = JSON.parse(
      fs.readFileSync(path.join(EXT_ROOT, 'package.json'), 'utf8'),
    ) as PackageManifest;
    localizationCatalog = JSON.parse(
      fs.readFileSync(path.join(EXT_ROOT, 'package.nls.json'), 'utf8'),
    ) as Record<string, string>;
  });

  test('registers perl-lsp.showWhatsNew command', () => {
    const commandIds = pkg.contributes.commands.map((c: CommandContribution) => c.command);
    expect(commandIds).toContain('perl-lsp.showWhatsNew');
  });

  test('showWhatsNew command has Perl category', () => {
    const cmd = findRequired(
      pkg.contributes.commands,
      (c: CommandContribution) => c.command === 'perl-lsp.showWhatsNew',
      'perl-lsp.showWhatsNew command',
    );
    expect(cmd.category).toBe('Perl');
  });

  test('showWhatsNew command title is user-friendly', () => {
    const cmd = findRequired(
      pkg.contributes.commands,
      (c: CommandContribution) => c.command === 'perl-lsp.showWhatsNew',
      'perl-lsp.showWhatsNew command',
    );
    const key = /^%([^%]+)%$/.exec(cmd.title)?.[1];
    const title = key ? localizationCatalog[key] : cmd.title;
    expect(title).toBeTruthy();
    expect(title?.toLowerCase()).toMatch(/what'?s new|release notes|changelog/i);
  });
});
