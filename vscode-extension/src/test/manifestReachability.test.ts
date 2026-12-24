import * as fs from 'fs';
import * as path from 'path';
import { SUPPORTED_PERL_LANGUAGE_IDS } from '../languageIdentity';
import {
  checkManifestReachability,
  stripComments,
  type ReachabilityAllowance,
  type ReachabilityInput,
} from './manifestReachability';

const EXT_ROOT = path.resolve(__dirname, '..', '..');
const SRC_ROOT = path.join(EXT_ROOT, 'src');

/**
 * Reviewed contributions with no runtime owner today. Each entry needs a
 * reason and the issue that owns wiring or removing it; an entry that stops
 * matching a violation fails as stale.
 */
const REVIEWED_ALLOWLIST: readonly ReachabilityAllowance[] = [];

/** Files that describe settings (ownership/migration tables) rather than read them. */
const DESCRIPTIVE_SETTING_SOURCES = [
  'src/configurationOwnership.ts',
  'src/configurationManifestConformance.ts',
  'src/configurationMigrationRegistry.ts',
];

function runtimeSources(): Map<string, string> {
  const sources = new Map<string, string>();
  const walk = (dir: string) => {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        if (full !== path.join(SRC_ROOT, 'test')) walk(full);
      } else if (entry.name.endsWith('.ts') && !entry.name.endsWith('.d.ts')) {
        const rel = path.relative(EXT_ROOT, full).split(path.sep).join('/');
        sources.set(rel, fs.readFileSync(full, 'utf8'));
      }
    }
  };
  walk(SRC_ROOT);
  return [...sources.keys()].sort().reduce((sorted, key) => {
    sorted.set(key, sources.get(key) ?? '');
    return sorted;
  }, new Map<string, string>());
}

function realInput(): ReachabilityInput {
  return {
    manifest: JSON.parse(fs.readFileSync(path.join(EXT_ROOT, 'package.json'), 'utf8')) as unknown,
    sources: runtimeSources(),
    clientLanguageIds: SUPPORTED_PERL_LANGUAGE_IDS,
    descriptiveSettingSources: DESCRIPTIVE_SETTING_SOURCES,
    allowlist: REVIEWED_ALLOWLIST,
  };
}

describe('manifest contribution reachability (#7765)', () => {
  test('every load-bearing contribution in package.json has a runtime owner', () => {
    expect(checkManifestReachability(realInput())).toEqual([]);
  });

  test('allowlist entries carry a reason and an owning issue', () => {
    for (const entry of REVIEWED_ALLOWLIST) {
      expect(entry.reason.trim().length).toBeGreaterThan(0);
      expect(entry.issue).toBeGreaterThan(0);
    }
  });
});

// ---------------------------------------------------------------------------
// Recurrence controls: structurally different fixtures, not a denylist of the
// defects already found.
// ---------------------------------------------------------------------------

const OWNED_SOURCE = `
import * as vscode from 'vscode';
const RESTART = 'perl-lsp.restart';
export function activate() {
  vscode.commands.registerCommand(RESTART, () => undefined);
  vscode.commands.registerCommand(
    'perl-lsp.showOutput',
    () => undefined,
  );
  vscode.debug.registerDebugConfigurationProvider('perl', {});
  vscode.languages.registerHoverProvider([{ language: 'gherkin' }], {});
  vscode.workspace.getConfiguration('perl-lsp').get('serverPath');
  vscode.workspace.getConfiguration('perl-lsp').inspect?.<string>('channel');
}
`;

type Entry = Record<string, unknown>;
interface FixtureManifest {
  activationEvents: string[];
  contributes: {
    commands: Entry[];
    menus: { commandPalette: Entry[]; [menu: string]: Entry[] };
    keybindings: Entry[];
    configuration: Array<{ title: string; properties: Record<string, Entry> }>;
    languages: Entry[];
    debuggers: Entry[];
    walkthroughs: Array<{ id: string; steps: Entry[] }>;
  };
}

function fixtureManifest(): FixtureManifest {
  return {
    activationEvents: ['onLanguage:perl', 'onDebugResolve:perl', 'onWalkthrough:start'],
    contributes: {
      commands: [{ command: 'perl-lsp.restart' }, { command: 'perl-lsp.showOutput' }],
      menus: { commandPalette: [{ command: 'perl-lsp.restart' }] },
      keybindings: [
        { command: 'perl-lsp.showOutput', key: 'f9' },
        { command: 'editor.action.formatDocument', key: 'f8' },
      ],
      // Array form with several groups, as the real manifest uses.
      configuration: [
        { title: 'Server', properties: { 'perl-lsp.serverPath': { type: 'string' } } },
        { title: 'Updates', properties: { 'perl-lsp.channel': { type: 'string' } } },
      ],
      languages: [{ id: 'perl' }, { id: 'gherkin' }],
      debuggers: [{ type: 'perl' }],
      walkthroughs: [
        {
          id: 'start',
          steps: [{ id: 'one', description: '[Restart](command:perl-lsp.restart)' }],
        },
      ],
    },
  };
}

function fixture(
  mutate: (manifest: FixtureManifest) => void = () => undefined,
  extraSource = '',
  allowlist: readonly ReachabilityAllowance[] = [],
): ReachabilityInput {
  const manifest = fixtureManifest();
  mutate(manifest);
  return {
    manifest,
    sources: new Map([
      ['src/extension.ts', OWNED_SOURCE + extraSource],
      [
        'src/configurationOwnership.ts',
        `const ROWS = [{ key: 'perl-lsp.orphanSetting', owner: 'server' }];`,
      ],
    ]),
    clientLanguageIds: ['perl'],
    descriptiveSettingSources: ['src/configurationOwnership.ts'],
    allowlist,
  };
}

function ids(input: ReachabilityInput): string[] {
  return checkManifestReachability(input).map((v) => `${v.kind}:${v.id}`);
}

describe('manifest reachability recurrence controls (#7765)', () => {
  test('the owned fixture is clean', () => {
    expect(checkManifestReachability(fixture())).toEqual([]);
  });

  test('adding an unowned command fails', () => {
    expect(
      ids(fixture((m) => m.contributes.commands.push({ command: 'perl-lsp.newUnowned' }))),
    ).toEqual(['command:perl-lsp.newUnowned']);
  });

  test('a commented-out registration does not count as an owner', () => {
    const input = fixture(
      (m) => m.contributes.commands.push({ command: 'perl-lsp.ghost' }),
      `// vscode.commands.registerCommand('perl-lsp.ghost', () => undefined);\n/* registerCommand('perl-lsp.ghost') */`,
    );
    expect(ids(input)).toEqual(['command:perl-lsp.ghost']);
  });

  test('a menu, keybinding or walkthrough targeting a removed command fails', () => {
    const input = fixture((m) => {
      m.contributes.menus['editor/context'] = [{ command: 'perl-lsp.removedMenu' }];
      m.contributes.keybindings.push({ command: 'perl-lsp.removedKey', key: 'f7' });
      m.contributes.walkthroughs[0]?.steps.push({
        id: 'two',
        description: 'Run [it](command:perl-lsp.removedLink)',
        completionEvents: ['onCommand:perl-lsp.removedEvent'],
      });
    });
    expect(ids(input)).toEqual([
      'commandReference:perl-lsp.removedMenu',
      'commandReference:perl-lsp.removedKey',
      'commandReference:perl-lsp.removedLink',
      'commandReference:perl-lsp.removedEvent',
    ]);
  });

  test('a menu alternate command must be registered and contributed', () => {
    const withAlt = (m: FixtureManifest) => {
      m.contributes.menus['editor/context'] = [
        { command: 'perl-lsp.restart', alt: 'perl-lsp.secondary' },
      ];
    };
    expect(ids(fixture(withAlt))).toEqual(['commandReference:perl-lsp.secondary']);
    const registered = `vscode.commands.registerCommand('perl-lsp.secondary', () => undefined);`;
    expect(checkManifestReachability(fixture(withAlt, registered)).map((v) => v.reason)).toEqual([
      'menus.editor/context.alt targets a command that is not contributed',
    ]);
    expect(
      ids(
        fixture((m) => {
          withAlt(m);
          m.contributes.commands.push({ command: 'perl-lsp.secondary' });
        }, registered),
      ),
    ).toEqual([]);
    expect(
      ids(
        fixture((m) => {
          m.contributes.menus['editor/context'] = [
            { command: 'perl-lsp.restart', alt: 'vscode.other' },
          ];
        }),
      ),
    ).toEqual([]);
  });

  test('a menu entry for a registered but uncontributed command fails', () => {
    const input = fixture(
      (m) => m.contributes.menus.commandPalette.push({ command: 'perl-lsp.internal' }),
      `vscode.commands.registerCommand('perl-lsp.internal', () => undefined);`,
    );
    expect(ids(input)).toEqual(['commandReference:perl-lsp.internal']);
  });

  test('runtime code invoking an unregistered perl-lsp command fails', () => {
    const input = fixture(undefined, `vscode.commands.executeCommand('perl-lsp.vanished');`);
    expect(ids(input)).toEqual(['commandReference:perl-lsp.vanished']);
  });

  test('a setting only named in a descriptive table has no reader', () => {
    const input = fixture((m) => {
      m.contributes.configuration[1]!.properties['perl-lsp.orphanSetting'] = { type: 'boolean' };
    });
    expect(ids(input)).toEqual(['setting:perl-lsp.orphanSetting']);
  });

  test('classifying or watching a setting is not reading it', () => {
    const input = fixture(
      (m) => {
        m.contributes.configuration[1]!.properties['perl-lsp.inertFlag'] = { type: 'boolean' };
      },
      `const RESTART_SETTINGS = ['perl-lsp.inertFlag', 'inertFlag'];
      event.affectsConfiguration('perl-lsp.inertFlag');
      vscode.commands.executeCommand('workbench.action.openSettings', 'perl-lsp.inertFlag');`,
    );
    expect(ids(input)).toEqual(['setting:perl-lsp.inertFlag']);
  });

  test('a reader through a key const, a generic get, or a mapping row owns the setting', () => {
    const input = fixture(
      (m) => {
        const props = m.contributes.configuration[1]!.properties;
        props['perl-lsp.viaConst'] = { type: 'string' };
        props['perl-lsp.viaGeneric'] = { type: 'string' };
        props['perl-lsp.viaRow'] = { type: 'string' };
      },
      `const VIA_CONST_KEY = 'viaConst';
      config.get<string[]>(VIA_CONST_KEY, []);
      config.get<Record<string, Array<string>>>('viaGeneric');
      const SPECS = [{ key: 'viaRow', property: 'row' }];`,
    );
    expect(ids(input)).toEqual([]);
  });

  test('a near-miss setting name is not a reader', () => {
    const input = fixture((m) => {
      m.contributes.configuration[1]!.properties['perl-lsp.server'] = { type: 'string' };
    }, `config.get('serverPathOverride');`);
    expect(ids(input)).toEqual(['setting:perl-lsp.server']);
  });

  test('activation for a language no selector attaches to fails', () => {
    expect(ids(fixture((m) => m.activationEvents.push('onLanguage:perl6')))).toEqual([
      'activationEvent:onLanguage:perl6',
    ]);
  });

  test('generic executeCommand and runtime command: targets are checked', () => {
    const input = fixture(
      undefined,
      `vscode.commands.executeCommand<string>('perl-lsp.genericGone');
      const GONE = 'perl-lsp.constGone';
      vscode.commands.executeCommand(GONE);
      const lens = { title: 'Run', command: 'perl-lsp.lensGone' };`,
    );
    expect(ids(input)).toEqual([
      'commandReference:perl-lsp.genericGone',
      'commandReference:perl-lsp.constGone',
      'commandReference:perl-lsp.lensGone',
    ]);
  });

  test('a text-editor command registration owns its command', () => {
    const input = fixture(
      (m) => m.contributes.commands.push({ command: 'perl-lsp.editorOnly' }),
      `vscode.commands.registerTextEditorCommand('perl-lsp.editorOnly', () => undefined);`,
    );
    expect(ids(input)).toEqual([]);
  });

  test('each activation event kind needs its own owner', () => {
    const events = [
      'onCommand:perl-lsp.unregistered',
      'onView:perlOutline',
      'onDebug',
      'onDebugInitialConfigurations',
    ];
    const bare = (m: FixtureManifest) => {
      m.contributes.debuggers = [];
      m.activationEvents = ['onLanguage:perl', ...events];
    };
    const noProvider = OWNED_SOURCE.replace(
      "vscode.debug.registerDebugConfigurationProvider('perl', {});",
      '',
    );
    const input: ReachabilityInput = {
      ...fixture(bare),
      sources: new Map([['src/extension.ts', noProvider]]),
    };
    expect(ids(input)).toEqual(events.map((event) => `activationEvent:${event}`));
    expect(
      ids(
        fixture((m) => {
          m.activationEvents.push(
            'onCommand:perl-lsp.restart',
            'onDebug',
            'onDebugInitialConfigurations',
          );
          (m.contributes as Record<string, unknown>).views = {
            explorer: [{ id: 'perlOutline' }],
          };
          m.activationEvents.push('onView:perlOutline');
        }),
      ),
    ).toEqual([]);
  });

  test('a debugger owned only by an adapter factory passes', () => {
    const input = fixture(
      (m) => m.contributes.debuggers.push({ type: 'perl-attach' }),
      `vscode.debug.registerDebugAdapterDescriptorFactory('perl-attach', {});`,
    );
    expect(ids(input)).toEqual([]);
  });

  test('a contributed language without a selector fails', () => {
    expect(ids(fixture((m) => m.contributes.languages.push({ id: 'pod' })))).toEqual([
      'language:pod',
    ]);
  });

  test('a debugger type with no provider, or resolve activation for it, fails', () => {
    const input = fixture((m) => {
      m.contributes.debuggers.push({ type: 'perl-remote' });
      m.activationEvents.push('onDebugResolve:perl-remote');
    });
    expect(ids(input)).toEqual([
      'debugger:perl-remote',
      'activationEvent:onDebugResolve:perl-remote',
    ]);
  });

  test('an unclassified activation event kind is reported, not assumed owned', () => {
    expect(ids(fixture((m) => m.activationEvents.push('*')))).toEqual(['activationEvent:*']);
    expect(ids(fixture((m) => m.activationEvents.push('onWalkthrough:missing')))).toEqual([
      'activationEvent:onWalkthrough:missing',
    ]);
  });

  test('a registration through an unresolvable identifier is reported', () => {
    const input = fixture(
      undefined,
      `vscode.commands.registerCommand(dynamicId, () => undefined);`,
    );
    expect(ids(input)).toEqual(['command:src/extension.ts: registerCommand(dynamicId)']);
  });

  test('a reviewed allowance suppresses exactly its violation, and goes stale once owned', () => {
    const allowance: ReachabilityAllowance = {
      kind: 'command',
      id: 'perl-lsp.planned',
      reason: 'fixture',
      issue: 1,
    };
    expect(
      ids(
        fixture((m) => m.contributes.commands.push({ command: 'perl-lsp.planned' }), '', [
          allowance,
        ]),
      ),
    ).toEqual([]);
    expect(ids(fixture(undefined, '', [allowance]))).toEqual(['command:perl-lsp.planned']);
    // An allowance only covers its own kind.
    expect(
      ids(
        fixture((m) => m.contributes.commands.push({ command: 'perl-lsp.planned' }), '', [
          { ...allowance, kind: 'setting' },
        ]),
      ),
    ).toEqual(['command:perl-lsp.planned', 'setting:perl-lsp.planned']);
  });
});

describe('stripComments', () => {
  test('keeps string contents that look like comments', () => {
    const text = `const url = 'https://example.test'; // gone\nconst x = "/* kept */";`;
    const stripped = stripComments(text);
    expect(stripped).toContain(`'https://example.test'`);
    expect(stripped).toContain(`"/* kept */"`);
    expect(stripped).not.toContain('gone');
  });
});
