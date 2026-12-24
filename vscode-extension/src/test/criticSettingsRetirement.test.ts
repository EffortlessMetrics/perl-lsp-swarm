/**
 * Retired external Perl::Critic settings (#9072).
 *
 * Two kinds of proof live here. The manifest half checks that no first-party Settings
 * entry or walkthrough step offers an external critic runtime: the engine enum admits
 * only `native`, every `perl-lsp.perlcritic.*` key is deprecated, no setting names a
 * critic executable, and no critic copy tells a user to put a binary on PATH or select a
 * legacy engine. The migration half checks effective state rather than wording: an old
 * profile path or theme a user still carries resolves to an inert registry row, yields
 * no canonical value, is announced once, and is never written back.
 */

import * as fs from 'fs';
import * as path from 'path';
import * as vscode from 'vscode';

import { LegacyMigrationSurface } from '../configurationMigrationHost';
import { V018_CONFIGURATION_MIGRATIONS } from '../configurationMigrationRegistry';
import {
  readLegacyConfiguration,
  unwiredCanonicalValues,
  type LegacyConfigurationSites,
} from '../configurationMigrationLive';

jest.mock('vscode');

type SettingDefinition = Record<string, unknown>;

interface Manifest {
  contributes?: {
    configuration?:
      | { properties?: Record<string, SettingDefinition> }[]
      | {
          properties?: Record<string, SettingDefinition>;
        };
    walkthroughs?: { steps?: { id?: string; title?: string; description?: string }[] }[];
  };
}

const manifest = JSON.parse(
  fs.readFileSync(path.resolve(__dirname, '../../package.json'), 'utf8'),
) as Manifest;

function contributedSettings(): Record<string, SettingDefinition> {
  const configuration = manifest.contributes?.configuration;
  const sections = Array.isArray(configuration) ? configuration : [configuration ?? {}];
  return Object.assign({}, ...sections.map((section) => section.properties ?? {})) as Record<
    string,
    SettingDefinition
  >;
}

const TEXT_FIELDS = [
  'description',
  'markdownDescription',
  'deprecationMessage',
  'markdownDeprecationMessage',
  'enumDescriptions',
  'markdownEnumDescriptions',
] as const;

function settingText(definition: SettingDefinition): string {
  return TEXT_FIELDS.map((field) => definition[field])
    .flat()
    .filter((value): value is string => typeof value === 'string')
    .join('\n');
}

/**
 * Copy that offers, rather than denies, an external critic runtime. Each pattern was
 * live in a shipped description before #9072 removed it.
 */
const EXTERNAL_RUNTIME_OFFERS: readonly RegExp[] = [
  /perlcritic`?\s+binary\s+must/i,
  /\bon\s+`?PATH`?/i,
  /for\s+the\s+external\s+binary/i,
  /engine`?\s*=\s*[`"\\]*legacy/i,
  /for\s+an\s+external\s+`?\.perlcriticrc/i,
  /legacy\s+external\s+engine/i,
  /used\s+only\s+by\s+the\s+opt-in\s+legacy\s+engine/i,
  /perlcritic`?\s+(?:is|are)\s+(?:an?\s+)?optional/i,
  /cpanm\s+Perl::Critic/i,
];

function offers(text: string): string[] {
  return EXTERNAL_RUNTIME_OFFERS.filter((pattern) => pattern.test(text)).map(String);
}

describe('retired external critic settings: manifest (#9072)', () => {
  const settings = contributedSettings();
  const criticKeys = Object.keys(settings).filter((key) => /critic/i.test(key));

  test('the inventory under test is the real one', () => {
    expect(criticKeys).toEqual(
      expect.arrayContaining([
        'perl-lsp.critic.enabled',
        'perl-lsp.critic.engine',
        'perl-lsp.perlcritic.enabled',
        'perl-lsp.perlcritic.profile',
      ]),
    );
  });

  test('the critic engine can only be set to native', () => {
    expect(settings['perl-lsp.critic.engine']?.enum).toEqual(['native']);
    expect(settings['perl-lsp.critic.engine']?.default).toBe('native');
  });

  test('every perl-lsp.perlcritic.* setting is deprecated', () => {
    const legacy = criticKeys.filter((key) => key.startsWith('perl-lsp.perlcritic.'));
    expect(legacy.length).toBeGreaterThan(0);
    for (const key of legacy) {
      expect([key, typeof settings[key]?.deprecationMessage]).toEqual([key, 'string']);
      expect([key, typeof settings[key]?.markdownDeprecationMessage]).toEqual([key, 'string']);
    }
  });

  test('no contributed setting names a critic executable or command', () => {
    expect(criticKeys.filter((key) => /(path|command|executable|binary|bin)$/i.test(key))).toEqual(
      [],
    );
  });

  test('no critic setting offers an external runtime', () => {
    const found = criticKeys
      .map((key) => [key, offers(settingText(settings[key] ?? {}))] as const)
      .filter(([, matches]) => matches.length > 0);
    expect(found).toEqual([]);
  });

  test('no walkthrough step offers an external critic runtime', () => {
    const steps = (manifest.contributes?.walkthroughs ?? []).flatMap((walk) => walk.steps ?? []);
    expect(steps.length).toBeGreaterThan(0);
    const found = steps
      .map((step) => [step.id, offers(`${step.title ?? ''}\n${step.description ?? ''}`)] as const)
      .filter(([, matches]) => matches.length > 0);
    expect(found).toEqual([]);
  });

  test('the offer patterns match the copy they were written against', () => {
    // Without this, a typo in a pattern would make the two scans above vacuous.
    for (const historical of [
      'this setting only takes effect when `[critic].engine = "legacy"` is set in `.perl-lsp.toml`, in which case the `perlcritic` binary must be on `PATH`.',
      'Deprecated: use perl-lsp.critic.enabled (with perl-lsp.critic.engine = "legacy" for the external binary).',
      'or the legacy [critic] settings in .perl-lsp.toml for an external .perlcriticrc.',
      'Applies to the native critic; the legacy external engine uses the same scale.',
      'native by default with the external `perlcritic` binary used only by the opt-in legacy engine',
      'Native formatting and critic are built in; perltidy and perlcritic are optional external-compatibility tools.',
    ]) {
      expect([historical, offers(historical).length > 0]).toEqual([historical, true]);
    }
    expect(offers('this setting does not enable external Perl::Critic execution.')).toEqual([]);
  });
});

const PROFILE_KEY = 'perl-lsp.perlcritic.profile';
const THEME_KEY = 'perl-lsp.perlcritic.theme';

describe('retired external critic settings: migration (#9072)', () => {
  function read(byKey: Record<string, LegacyConfigurationSites>) {
    return readLegacyConfiguration(
      V018_CONFIGURATION_MIGRATIONS,
      '0.18.0',
      (key) => byKey[key] ?? {},
    );
  }

  test.each([
    ['user', { user: { value: '/home/me/.perlcriticrc' } }],
    ['workspace', { workspace: { value: '.perlcriticrc' } }],
    [
      'workspace-folder',
      { workspaceFolders: [{ folderId: 'folder:0', value: 'x/.perlcriticrc' }] },
    ],
  ] as const)(
    'an old profile path in %s settings is inert and confers nothing',
    (target, sites) => {
      const occurrences = read({ [PROFILE_KEY]: sites });

      expect(occurrences).toHaveLength(1);
      const [occurrence] = occurrences;
      expect(occurrence?.target).toBe(target);
      expect(occurrence?.runtime).toEqual(
        expect.objectContaining({
          migration_id: 'v017_perlcritic_profile_ignored',
          status: 'inert',
          canonical_key_or_authority: null,
          canonical_value_present: false,
          disk_write_allowed: false,
          notice_required: true,
          reason_code: 'legacy_perlcritic_profile_path_ignored',
        }),
      );
      expect(unwiredCanonicalValues(occurrences)).toEqual([]);
    },
  );

  test('an old theme label is inert and confers nothing', () => {
    const occurrences = read({ [THEME_KEY]: { user: { value: 'calm' } } });

    expect(occurrences.map((occurrence) => occurrence.runtime)).toEqual([
      expect.objectContaining({
        migration_id: 'v017_perlcritic_theme_removed',
        status: 'inert',
        canonical_value_present: false,
        reason_code: 'legacy_perlcritic_theme_no_effect',
      }),
    ]);
  });

  test('unset old settings say nothing', () => {
    expect(read({})).toEqual([]);
  });

  describe('live notice', () => {
    const workspaceMock = vscode.workspace as unknown as {
      getConfiguration: jest.Mock;
      workspaceFolders: unknown;
    };
    const updates: unknown[][] = [];

    beforeEach(() => {
      updates.length = 0;
      workspaceMock.workspaceFolders = undefined;
      workspaceMock.getConfiguration.mockImplementation(() => ({
        get: jest.fn((_key: string, fallback?: unknown) => fallback),
        has: jest.fn(() => false),
        inspect: jest.fn((key: string) =>
          key === PROFILE_KEY
            ? { globalValue: '/home/me/.perlcriticrc' }
            : key === THEME_KEY
              ? { workspaceValue: 'calm' }
              : undefined,
        ),
        update: jest.fn((...args: unknown[]) => updates.push(args)),
      }));
    });

    test('is shown once per configuration state and never rewrites settings', () => {
      const warnings: string[] = [];
      const errors: string[] = [];
      const surface = new LegacyMigrationSurface(
        { warn: (line) => warnings.push(line), error: (line) => errors.push(line) },
        '0.18.0',
      );

      surface.refresh();
      surface.refresh();

      expect(warnings).toEqual([
        '[configuration-migration] `perl-lsp.perlcritic.profile` in user settings is inert: it has no replacement setting. [legacy_perlcritic_profile_path_ignored]',
        '[configuration-migration] `perl-lsp.perlcritic.theme` in workspace settings is inert: it has no replacement setting. [legacy_perlcritic_theme_no_effect]',
      ]);
      expect(errors).toEqual([]);
      expect(updates).toEqual([]);
      // The published state carries no path.
      expect(JSON.stringify(surface.snapshot())).not.toContain('perlcriticrc');
    });
  });
});
