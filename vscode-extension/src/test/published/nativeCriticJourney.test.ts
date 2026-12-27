import * as assert from 'assert';
import * as fs from 'fs';
import * as path from 'path';
import * as vscode from 'vscode';
import {
  activateInstalledExtension,
  focusDocument,
  OptionalPerlTools,
  openWithPackagedServer,
  perlOutput,
  perlOutputAfter,
  replaceDocument,
  restartServer,
  waitUntil,
  workspaceRoot,
  writeCheckReceipt,
  type InstalledExtension,
} from './installedCheckSupport';
import { scanServerProcessIdentities, withTimeout, type ReceiptValue } from './journeySupport';

/**
 * `native_only_critic` (#17126): the installed critic gives the same findings in the editor's
 * diagnostics, in Run Critic and in quick fixes, and none of it changes when Perl::Critic is
 * installed. This is a bounded part of the full installed critic closeout in #6992.
 *
 * The retired-settings test needs #19817. The unopened-file test needs #19845, which is stacked on
 * #19213.
 */

const SOURCE = [
  'use strict;',
  'use warnings;',
  '',
  'my @list = (1, 2);',
  'if (defined @list) { print "yes\\n"; }',
  'my $code = eval "1";',
  'my $listing = `ls`;',
  'print $code, $listing;',
  '',
].join('\n');

/** Policy and one-based position of every critic finding in SOURCE. */
const EXPECTED = ['PL500@5:5', 'PL600@6:12', 'PL601@7:15'];
const FIXED = 'PL500';
const FIX_TITLE = "Replace with '@list'";

interface Violation {
  readonly policy: string;
  readonly line: number;
  readonly column: number;
  readonly severity: number;
  readonly description: string;
}

interface CriticResult {
  readonly status: string;
  readonly analyzerUsed: string;
  readonly violationCount: number;
  readonly violations: readonly Violation[];
}

interface CriticView {
  readonly diagnostics: string[];
  /** Every diagnostic from any source, so a finding under an unknown name still shows up. */
  readonly allDiagnostics: string[];
  readonly command: string[];
  readonly summary: string;
  readonly fixes: string[];
  readonly afterFix: { diagnostics: string[]; command: string[]; text: string };
}

function codeOf(diagnostic: vscode.Diagnostic): string {
  const code = diagnostic.code;
  return String(typeof code === 'object' ? code.value : code);
}

/** Findings as the editor shows them. Parser and scope diagnostics are not critic findings. */
function criticDiagnostics(uri: vscode.Uri): string[] {
  const policies = new Set(EXPECTED.map((finding) => finding.split('@')[0]));
  return vscode.languages
    .getDiagnostics(uri)
    .filter((entry) => policies.has(codeOf(entry)) || codeOf(entry).startsWith('native.'))
    .map((entry) => {
      const { line, character } = entry.range.start;
      return `${codeOf(entry)}@${line + 1}:${character + 1} ${entry.message}`;
    })
    .sort();
}

function allDiagnostics(uri: vscode.Uri): string[] {
  return vscode.languages
    .getDiagnostics(uri)
    .map((entry) => {
      const { line, character } = entry.range.start;
      return `${entry.source ?? ''} ${codeOf(entry)}@${line + 1}:${character + 1} ${entry.message}`;
    })
    .sort();
}

function commandFindings(result: CriticResult): string[] {
  return result.violations
    .map((entry) => `${entry.policy}@${entry.line}:${entry.column} ${entry.description}`)
    .sort();
}

/** The server command behind `Perl: Run Critic`, which itself only shows a summary. */
async function runCritic(uri: vscode.Uri): Promise<CriticResult> {
  const result = await withTimeout(
    'perl.runCritic',
    vscode.commands.executeCommand<CriticResult>('perl.runCritic', uri.toString()),
    30_000,
  );
  assert.equal(result.status, 'success', JSON.stringify(result));
  assert.equal(result.analyzerUsed, 'native', JSON.stringify(result));
  assert.equal(result.violationCount, result.violations.length);
  return result;
}

suite('Installed native critic', function () {
  this.timeout(240_000);
  const checks = this.tests;

  const observations: ReceiptValue = {};
  const tools = new OptionalPerlTools();
  let installed: InstalledExtension;
  let document: vscode.TextDocument;
  let absent: CriticView | undefined;
  const unopened = path.join(workspaceRoot(), 'native_critic_unopened.pl');
  const opened = path.join(workspaceRoot(), 'native_critic.pl');
  const profile = path.join(workspaceRoot(), 'retired_critic_profile.ini');

  async function waitForFindings(count: number): Promise<void> {
    let previous = '';
    await waitUntil(`${count} critic diagnostics`, 20_000, async () => {
      const findings = criticDiagnostics(document.uri);
      const current = findings.join('; ');
      const settled = current === previous && findings.length === count;
      previous = current;
      if (!settled) await new Promise((resolve) => setTimeout(resolve, 250));
      return settled;
    }).catch((error: unknown) => {
      throw new Error(`${String(error)}; last diagnostics: ${previous || '(none)'}`);
    });
  }

  /** Read every critic surface, apply one fix without saving, and read them again. */
  async function observe(): Promise<CriticView> {
    if (document.getText() !== SOURCE) assert.ok(await replaceDocument(document, SOURCE));
    await document.save();
    await vscode.window.showTextDocument(document, { preview: false });
    await waitForFindings(EXPECTED.length);

    const start = (await perlOutput()).length;
    await focusDocument(document);
    await withTimeout(
      'Run Critic',
      vscode.commands.executeCommand('perl-lsp.runPerlCritic'),
      30_000,
    );
    const written = await perlOutputAfter(start, /\[critic\] native_critic\.pl: [^\n]+/);
    const summary = /\[critic\] native_critic\.pl: [^\n]+/.exec(written)?.[0].trim() ?? '';

    const diagnostics = criticDiagnostics(document.uri);
    const everything = allDiagnostics(document.uri);
    const command = commandFindings(await runCritic(document.uri));
    const target = vscode.languages
      .getDiagnostics(document.uri)
      .find((entry) => codeOf(entry) === FIXED);
    assert.ok(target, `${FIXED} must be available to fix`);
    const actions = await vscode.commands.executeCommand<vscode.CodeAction[]>(
      'vscode.executeCodeActionProvider',
      document.uri,
      target.range,
      vscode.CodeActionKind.QuickFix.value,
    );
    const fixes = actions
      .filter((action) => action.edit)
      .map((action) => action.title)
      .sort();
    const fix = actions.find((action) => action.title === FIX_TITLE);
    assert.ok(fix?.edit, `no "${FIX_TITLE}" quick fix: ${JSON.stringify(fixes)}`);
    assert.ok(await vscode.workspace.applyEdit(fix.edit));
    assert.ok(document.isDirty, 'the fix must still be unsaved, so a stale file cannot answer');
    await waitForFindings(EXPECTED.length - 1);

    return {
      diagnostics,
      allDiagnostics: everything,
      command,
      summary,
      fixes,
      afterFix: {
        diagnostics: criticDiagnostics(document.uri),
        command: commandFindings(await runCritic(document.uri)),
        text: document.getText(),
      },
    };
  }

  suiteSetup(async () => {
    fs.writeFileSync(opened, SOURCE);
    fs.writeFileSync(unopened, SOURCE);
    tools.makeAbsent();
    installed = await activateInstalledExtension();
    document = await openWithPackagedServer(installed, opened);
    await installed.api.waitForActiveDocumentReady(document.uri.toString(), 60_000);
  });

  suiteTeardown(async () => {
    try {
      if (installed) {
        writeCheckReceipt(
          'native_only_critic',
          installed,
          checks.every((check) => check.state === 'passed') ? 'completed' : 'failed',
          observations,
        );
      }
    } finally {
      tools.dispose();
      const config = vscode.workspace.getConfiguration('perl-lsp');
      await config.update('perlcritic.profile', undefined, vscode.ConfigurationTarget.Global);
      await vscode.commands.executeCommand('workbench.action.files.revert');
      await vscode.commands.executeCommand('workbench.action.closeAllEditors');
      for (const file of [opened, unopened, profile]) fs.rmSync(file, { force: true });
    }
  });

  test('diagnostics, Run Critic and a quick fix agree without Perl::Critic', async () => {
    const critic = vscode.workspace.getConfiguration('perl-lsp').inspect<boolean>('critic.enabled');
    assert.equal(critic?.defaultValue, true, 'the native critic must be on for a new user');
    const view = await observe();
    absent = view;
    observations.absent = view;
    assert.deepEqual(
      view.diagnostics.map((finding) => finding.split(' ')[0]),
      EXPECTED,
    );
    assert.deepEqual(view.command, view.diagnostics, 'Run Critic must match the diagnostics');
    assert.match(view.summary, /status=success violations=3 analyzer=native/);
    assert.match(view.afterFix.text, /if \(@list\)/);
    assert.deepEqual(
      view.afterFix.diagnostics,
      view.diagnostics.filter((finding) => !finding.startsWith(FIXED)),
      'the fix must clear its own finding and add none',
    );
    assert.deepEqual(
      view.afterFix.command,
      view.afterFix.diagnostics,
      'Run Critic must read the unsaved text',
    );
  });

  test('an installed Perl::Critic changes nothing and is never run', async () => {
    assert.ok(absent, 'needs the result without Perl::Critic');
    tools.makePresent();
    await restartServer(installed, document);
    const [server] = await scanServerProcessIdentities(path.dirname(installed.serverPath));
    assert.ok(server, 'the packaged server must be running');
    const reachable = tools.visibleTo(server.pid);
    assert.notEqual(reachable, false, 'the restarted server must be able to find perlcritic');
    tools.clearCalls();

    const view = await observe();
    const calls = tools.calls();
    observations.present = { view, calls, server_can_find_perlcritic: reachable };
    assert.deepEqual(view, absent);
    assert.deepEqual(calls, [], 'the critic must not run or load Perl::Critic');
  });

  test('Run Critic gives an unopened file the same findings', async () => {
    assert.ok(absent, 'needs the result for the open file');
    const findings = commandFindings(await runCritic(vscode.Uri.file(unopened)));
    observations.unopened = findings;
    assert.deepEqual(findings, absent.command);
  });

  test('the retired Perl::Critic profile setting is reported as ignored and left alone', async () => {
    assert.ok(absent, 'needs the result without the setting');
    const config = (): vscode.WorkspaceConfiguration =>
      vscode.workspace.getConfiguration('perl-lsp');
    // A server that still read this profile would drop findings. Its name is not one that Perl::Critic
    // finds by itself, so only the setting can lead to it.
    fs.writeFileSync(
      profile,
      [
        'severity = 5',
        `exclude = ${EXPECTED.map((finding) => finding.split('@')[0]).join(' ')} ProhibitStringyEval ProhibitBacktickOperators`,
        '[-BuiltinFunctions::ProhibitStringyEval]',
        '[-InputOutput::ProhibitBacktickOperators]',
        '',
      ].join('\n'),
    );
    const start = (await perlOutput()).length;
    await config().update('perlcritic.profile', profile, vscode.ConfigurationTarget.Global);
    const notice = await perlOutputAfter(start, /perlcritic\.profile/);
    observations.retired_profile = notice;
    assert.match(notice, /ignored|inert|no effect/i);
    assert.equal(config().inspect('perlcritic.profile')?.globalValue, profile);
    await restartServer(installed, document);
    assert.deepEqual(await observe(), absent, 'the retired setting must not change results');
  });
});
