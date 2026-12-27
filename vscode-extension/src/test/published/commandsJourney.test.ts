import * as assert from 'assert';
import * as fs from 'fs';
import * as path from 'path';
import * as vscode from 'vscode';
import {
  eventually,
  startInstalledExtension,
  writeInstalledJourneyReceipt,
} from './installedJourneySupport';
import {
  extensionApi,
  observeExtensionPrompts,
  type PromptObserver,
} from './installedPromptObserver';
import {
  installedExtension,
  projectReady,
  workspaceRoot,
  type ReadinessApi,
} from './everydayProject';
import {
  bundledBinaryPath,
  scanServerProcessIdentities,
  type ReceiptValue,
} from './journeySupport';

/**
 * `installed_contribution_reachability` (#17126): every command the installed extension lists in
 * the Command Palette runs and has the effect its title promises.
 */

/** Commands proven by another installed journey, because they replace the server. */
const PROVEN_ELSEWHERE: Readonly<Record<string, string>> = {
  'perl-lsp.reinstall': 'managedServerJourney',
  'perl-lsp.checkForUpdate': 'managedServerJourney',
};

/** Long enough for the slowest command here, which runs `prove`. */
const EFFECT_TIMEOUT_MS = 10_000;

const SCRIPT = [
  'use strict;',
  'use warnings;',
  "use lib 'commands_lib';",
  'use Not::Installed;',
  '',
  'my $width = 2;',
  'my $area = $width * 21;',
  'print $area;',
  '',
].join('\n');
const UNFORMATTED = 'use strict;\nuse warnings;\n\nif (1) {\nprint 1;\n}\n';
const FORMATTED = 'use strict;\nuse warnings;\n\nif (1) {\n    print 1;\n}\n';
/** Extract Method only offers a block it can move without changing what the program does. */
const EXTRACTABLE = [
  'use strict;',
  'use warnings;',
  'sub worker {',
  '    my $base = 10;',
  '    {',
  '        my $x = $base * 2;',
  '        $x + 1;',
  '    }',
  '}',
  'print worker(), "\\n";',
  '',
].join('\n');
/** The test names its log itself, because tasks do not inherit this process's environment. */
const testFile = (log: string): string =>
  [
    'use strict;',
    'use warnings;',
    'use Test::More;',
    `open my $log, '>>', ${JSON.stringify(log.replaceAll('\\', '/'))} or die $!;`,
    'print {$log} "ran\\n";',
    'close $log or die $!;',
    "subtest 'alpha' => sub {",
    "    ok(1, 'fine');",
    '};',
    'done_testing();',
    '',
  ].join('\n');

suite('Installed commands', function () {
  this.timeout(180_000);

  const root = workspaceRoot();
  const file = (name: string): string => path.join(root, name);
  const log = file('commands.log');
  const replies = new Map<string, string | vscode.Uri>();
  const proven = new Set<string>();
  const observations: ReceiptValue[] = [];
  const extension = installedExtension();
  const contributed = (extension.packageJSON.contributes.commands as { command: string }[]).map(
    ({ command }) => command,
  );
  let prompts: PromptObserver;
  let identity: ReceiptValue;
  let failed = false;

  /** Open `name` as last saved, with `selected` selected (or the cursor on its first character). */
  async function show(name: string, selected?: string, cursorOnly = false) {
    const document = await vscode.workspace.openTextDocument(file(name));
    const editor = await vscode.window.showTextDocument(document, { preview: false });
    if (selected !== undefined) {
      const index = document.getText().indexOf(selected);
      assert.notEqual(index, -1, `${name} must contain ${selected}`);
      const start = document.positionAt(index);
      const end = cursorOnly ? start : document.positionAt(index + selected.length);
      editor.selection = new vscode.Selection(start, end);
    }
    return document;
  }

  /** Run a command and wait for its effect. Some commands only settle once a prompt is closed. */
  async function run(command: string, effect: () => boolean | PromiseLike<boolean>): Promise<void> {
    assert.ok(contributed.includes(command), `${command} is not a listed command`);
    let failure: unknown;
    vscode.commands.executeCommand(command).then(undefined, (error: unknown) => {
      failure = error ?? new Error('rejected');
    });
    await eventually(
      `${command} to have its effect; it showed ${JSON.stringify(prompts.prompts.slice(-3))}`,
      async () => {
        if (failure !== undefined) throw failure;
        return effect();
      },
      true,
      EFFECT_TIMEOUT_MS,
    );
    proven.add(command);
    observations.push({ command });
    await vscode.commands.executeCommand('workbench.action.closeQuickOpen');
    await vscode.commands.executeCommand('notifications.clearAll');
  }

  /** The effect of a command that tells the user `pattern` after this call; a question is not one. */
  function shows(pattern: RegExp): () => boolean {
    const mark = prompts.prompts.length;
    return () =>
      prompts
        .since(mark)
        .some(
          ({ kind, message }) =>
            (kind === 'information' || kind === 'warning') && pattern.test(message),
        );
  }

  /** The effect of a command that brings up output with `pattern`, which must not be there yet. */
  function outputShows(pattern: RegExp): () => boolean {
    const shown = (): boolean =>
      vscode.window.visibleTextEditors.some(
        ({ document }) => document.uri.scheme === 'output' && pattern.test(document.getText()),
      );
    assert.equal(shown(), false, `${pattern} is already visible, so it would prove nothing`);
    return shown;
  }

  function tabOpen(label: RegExp): () => boolean {
    return () =>
      vscode.window.tabGroups.all.some((group) => group.tabs.some((tab) => label.test(tab.label)));
  }

  async function revert(document: vscode.TextDocument): Promise<void> {
    await vscode.window.showTextDocument(document);
    await vscode.commands.executeCommand('workbench.action.files.revert');
  }

  suiteSetup(async () => {
    for (const [name, text] of Object.entries({
      'commands.pl': SCRIPT,
      'commands_ok.pl': UNFORMATTED,
      'commands_extract.pl': EXTRACTABLE,
      't/commands_one.t': testFile(log),
      'commands_lib/Commands/Pod.pm':
        'package Commands::Pod;\nuse strict;\nuse warnings;\n\nsub hello { return 1; }\n\n1;\n\n=head1 NAME\n\nCommands::Pod\n\n=cut\n',
    })) {
      fs.mkdirSync(path.dirname(file(name)), { recursive: true });
      fs.writeFileSync(file(name), text);
    }
    prompts = observeExtensionPrompts(extension, (prompt) => replies.get(prompt.message));
    const document = await vscode.workspace.openTextDocument(file('commands.pl'));
    const started = await startInstalledExtension(document);
    identity = started.identity;
    await projectReady(started.api as ReadinessApi);
  });

  setup(async () => {
    replies.clear();
    fs.rmSync(log, { force: true });
    await show('commands.pl');
  });

  teardown(function () {
    failed ||= this.currentTest?.state !== 'passed';
  });

  suiteTeardown(async () => {
    prompts?.dispose();
    await vscode.commands.executeCommand('workbench.action.closeAllEditors');
    for (const name of [
      'commands.pl',
      'commands_ok.pl',
      'commands_extract.pl',
      't/commands_one.t',
      't/commands_made.t',
      'commands_lib',
      'commands.log',
      '.vscode',
      'lib/CommandsMade.pm',
    ]) {
      fs.rmSync(file(name), { recursive: true, force: true });
    }
    if (!failed) writeInstalledJourneyReceipt(identity, observations);
  });

  test('server commands', async () => {
    const binDirectory = path.dirname(bundledBinaryPath(extension.extensionPath));
    const before = await scanServerProcessIdentities(binDirectory);
    assert.equal(before.length, 1);
    await run('perl-lsp.restart', async () => {
      const now = await scanServerProcessIdentities(binDirectory);
      return now.length === 1 && now[0]?.pid !== before[0]?.pid;
    });
    const version = String(extension.packageJSON.version).replaceAll('.', '\\.');
    await run('perl-lsp.showVersion', shows(new RegExp(`Version: perllsp ${version}`)));
    await run('perl-lsp.showWorkspaceStatus', shows(/Server state: running/));
    // VS Code can ignore the first request to show a log channel in the first
    // seconds of a window, so ask again as a user would.
    const outputShown = outputShows(/language server/i);
    await run('perl-lsp.showOutput', async () => {
      if (outputShown()) return true;
      await vscode.commands.executeCommand('perl-lsp.showOutput');
      return outputShown();
    });

    const health = await vscode.commands.executeCommand<{ ok: boolean }>('perl-lsp.runHealthCheck');
    assert.equal(health.ok, true, JSON.stringify(health));
    proven.add('perl-lsp.runHealthCheck');

    // The menu must also run what is picked from it.
    replies.set('Perl Language Server Actions', '$(info) Show Version');
    await run('perl-lsp.showStatusMenu', shows(/Version: perllsp/));
  });

  test('editing commands', async () => {
    const formatted = await show('commands_ok.pl');
    await run('perl-lsp.formatDocument', () => formatted.getText() === FORMATTED);
    await revert(formatted);
    await run('perl-lsp.checkSyntax', shows(/^Syntax OK: commands_ok\.pl$/));

    const extracted = await show('commands.pl', '$width * 21');
    await run('perl-lsp.extractVariable', () =>
      /my (\$\w+) = \$width \* 21;\nmy \$area = \1;\n/.test(extracted.getText()),
    );
    await revert(extracted);
    const block = '{\n        my $x = $base * 2;\n        $x + 1;\n    }';
    const method = await show('commands_extract.pl', block);
    await run('perl-lsp.extractMethod', () => {
      const [, name, body] =
        /^sub (\w+) \{\n    my \(\$base\) = @_;\n([^}]*)\}/m.exec(method.getText()) ?? [];
      return (
        name !== undefined &&
        body?.includes('my $x = $base * 2;') === true &&
        method.getText().includes(`${name}($base);`)
      );
    });
    await revert(method);
    await show('commands.pl', '$width * 21');
    replies.set('Perl Refactoring Options', '$(symbol-variable) Extract Variable');
    await run('perl-lsp.showRefactoringOptions', () => extracted.getText() !== SCRIPT);
    await revert(extracted);
  });

  // One test each, so a command that does nothing cannot hide the ones after it.
  for (const command of [
    'perl-lsp.runTests',
    'perl-lsp.runCurrentTest',
    'perl-lsp.runTestAtCursor',
    'perl-lsp.runAllTests',
  ]) {
    test(`test command ${command}`, async () => {
      fs.rmSync(log, { force: true });
      await show('t/commands_one.t', "ok(1, 'fine')", true);
      await run(command, () => fs.existsSync(log));
    });
  }

  test('file commands', async () => {
    replies.set('Search Perl modules...', 'commands_lib::Commands::Pod');
    await run(
      'perl-lsp.openModule',
      () => vscode.window.activeTextEditor?.document.uri.fsPath.endsWith('Pod.pm') === true,
    );
    await run('perl-lsp.previewPod', tabOpen(/^POD: Pod\.pm$/));
    replies.set('Create Module', vscode.Uri.file(file('lib/CommandsMade.pm')));
    await run('perl-lsp.createModule', () => {
      const made = file('lib/CommandsMade.pm');
      return fs.existsSync(made) && /^package CommandsMade;/.test(fs.readFileSync(made, 'utf8'));
    });
    replies.set('Create Test', vscode.Uri.file(file('t/commands_made.t')));
    await run('perl-lsp.createTest', () => {
      const made = file('t/commands_made.t');
      return fs.existsSync(made) && /use Test::More/.test(fs.readFileSync(made, 'utf8'));
    });
    replies.set('Choose a debug configuration template', '$(play) Launch Script');
    await run('perl-lsp.createDebugConfig', () => {
      const made = file('.vscode/launch.json');
      return fs.existsSync(made) && /"type":\s*"perl"/.test(fs.readFileSync(made, 'utf8'));
    });
  });

  test('explanation commands', async () => {
    await show('commands.pl', 'Not::Installed', true);
    await run('perl-lsp.explainMissingModuleLookup', shows(/Not::Installed was not found/));
    await run('perl-lsp.explainDiagnostic', shows(/Diagnostics/));
    replies.set('Choose a provider decision to explain', 'Diagnostics');
    await run('perl-lsp.explainProviderDecision', shows(/Diagnostics/));
    await vscode.env.clipboard.writeText('');
    await run('perl-lsp.copyProviderDecisionReceipt', async () => {
      const copied = await vscode.env.clipboard.readText();
      return copied !== '' && typeof JSON.parse(copied) === 'object';
    });
    await show('commands.pl', '$width', true);
    await run('perl-lsp.previewSafeDelete', shows(/Safe delete preview.*No edits were applied/s));
    replies.set('New package or symbol name for the no-edit rename preview', 'Commands::Renamed');
    await show('commands_lib/Commands/Pod.pm', 'Commands::Pod', true);
    const kept = fs.readFileSync(file('commands_lib/Commands/Pod.pm'), 'utf8');
    await run('perl-lsp.previewPackageRename', shows(/rename/i));
    assert.equal(
      vscode.window.activeTextEditor?.document.getText(),
      kept,
      'a rename preview must not edit',
    );
    await show('commands.pl');
    await run('perl-lsp.showParserAst', outputShows(/^AST for: commands\.pl/));
    await run('perl-lsp.showIncPaths', outputShows(/^Perl @INC of the `perl` found on PATH:/));
    await run('perl-lsp.showWorkspaceTrustReport', outputShows(/Perl LSP Trust Report\s+Schema: /));
    await run('perl-lsp.showCoexistenceStatus', tabOpen(/Perl LSP coexistence status/));
    // The report is an unsaved file, which would otherwise ask to be saved when it closes.
    await vscode.commands.executeCommand('workbench.action.revertAndCloseActiveEditor');
  });

  test('Critic, help and support commands', async () => {
    await show('commands_ok.pl');
    await run('perl-lsp.runPerlCritic', shows(/Critic .*commands_ok\.pl/));
    replies.set('Choose a Critic severity level', '5');
    const severity = (): number | undefined =>
      vscode.workspace.getConfiguration('perl-lsp').get<number>('critic.severity');
    assert.notEqual(severity(), 5);
    await run('perl-lsp.setPerlCriticSeverity', () => severity() === 5);
    await run('perl-lsp.showWhatsNew', tabOpen(/^What's New in Perl LSP/));
    await run('perl-lsp.openConfigurationGuide', tabOpen(/^Settings$/));

    replies.set(
      'Report a perl-lsp issue. Review the support packet before you share it.',
      'Copy Support Packet',
    );
    await vscode.env.clipboard.writeText('');
    await run('perl-lsp.reportIssue', async () =>
      (await vscode.env.clipboard.readText()).includes(String(extension.packageJSON.version)),
    );

    // Opening the demo project would replace this window, so stop at the request to open it.
    const { commands } = extensionApi(extension);
    const execute = commands.executeCommand;
    let demo: vscode.Uri | undefined;
    commands.executeCommand = (async (command: string, ...rest: unknown[]) => {
      if (command !== 'vscode.openFolder') return execute(command, ...rest);
      demo = rest[0] as vscode.Uri;
      return undefined;
    }) as typeof commands.executeCommand;
    try {
      await run(
        'perl-lsp.openDemoProject',
        () => demo !== undefined && fs.existsSync(path.join(demo.fsPath, 'main.pl')),
      );
    } finally {
      commands.executeCommand = execute;
    }
  });

  test('no listed command is left unproven', () => {
    const unproven = contributed.filter(
      (command) => !proven.has(command) && !Object.hasOwn(PROVEN_ELSEWHERE, command),
    );
    assert.deepEqual(unproven, []);
  });
});
