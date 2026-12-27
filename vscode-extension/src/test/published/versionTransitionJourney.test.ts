import * as assert from 'assert';
import * as fs from 'fs';
import * as path from 'path';
import * as vscode from 'vscode';
import {
  bundledBinaryPath,
  bundledServerVersion,
  scanServerProcessIdentities,
  sha256,
  withTimeout,
} from './journeySupport';

/**
 * One step of the installed upgrade and rollback proof (#5903).
 *
 * `scripts/run-version-transition-smoke.js` installs the public v0.17.0 VSIX, then the
 * candidate, then v0.17.0 again into one profile, and runs this file once in each fresh
 * VS Code. It uses only what a user of either version has, because the old extension has
 * none of the test-facing API that the other journeys read.
 */

const EXTENSION_ID = 'EffortlessMetrics.perl-lsp-rs';

function required(name: string): string {
  const value = process.env[name];
  assert.ok(value, `${name} is required`);
  return value;
}

async function eventually<T>(
  label: string,
  observe: () => PromiseLike<T> | T,
  accept: (observed: T) => boolean,
  timeoutMs = 60_000,
): Promise<T> {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const observed = await observe();
    if (accept(observed)) return observed;
    assert.ok(Date.now() < deadline, `${label}: last saw ${JSON.stringify(observed)}`);
    await new Promise((resolve) => setTimeout(resolve, 200));
  }
}

async function definitions(uri: vscode.Uri, position: vscode.Position): Promise<string[]> {
  const found = await withTimeout(
    'go to definition',
    vscode.commands.executeCommand<Array<vscode.Location | vscode.LocationLink>>(
      'vscode.executeDefinitionProvider',
      uri,
      position,
    ),
    15_000,
  );
  return (found ?? []).map((target) => {
    const [file, range] =
      'targetUri' in target
        ? [target.targetUri, target.targetSelectionRange ?? target.targetRange]
        : [target.uri, target.range];
    return `${path.basename(file.fsPath)}:${range.start.line}`;
  });
}

function tabLabels(): string[] {
  return vscode.window.tabGroups.all.flatMap((group) => group.tabs.map((tab) => tab.label));
}

suite('Installed version transition', function () {
  this.timeout(180_000);

  test('the installed version runs its own server with the user settings in place', async () => {
    const leg = required('PERL_LSP_VERSION_TRANSITION_LEG');
    const expectedVersion = required('PERL_LSP_VERSION_TRANSITION_EXPECTED');
    const expectedDigest = required('PERL_LSP_VERSION_TRANSITION_SERVER_SHA256');
    const extension = vscode.extensions.getExtension(EXTENSION_ID);
    assert.ok(extension, 'the extension is not installed');
    assert.equal(extension.packageJSON?.version, expectedVersion);

    const root = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
    assert.ok(root, 'the journey needs its workspace');
    const document = await vscode.workspace.openTextDocument(path.join(root, 'app.pl'));
    await vscode.window.showTextDocument(document);
    await withTimeout('extension activation', extension.activate(), 60_000);

    // Both versions live under this directory, so a server left from the other one is seen too.
    const installRoot = path.dirname(extension.extensionPath);
    const servers = await eventually(
      'exactly one server to run',
      () => scanServerProcessIdentities(installRoot),
      (found) => found.length === 1,
    );
    const server = bundledBinaryPath(extension.extensionPath);
    assert.equal(servers[0]?.path, server);
    assert.equal(sha256(server), expectedDigest, 'the server must be the one in this VSIX');
    const version = await bundledServerVersion(server);
    assert.equal(version.version, expectedVersion, JSON.stringify(version));

    // What the user chose before the first step is still what this version reads.
    const settings = vscode.workspace.getConfiguration('perl-lsp', document.uri);
    assert.deepEqual(settings.get('includePaths'), ['site/perl', 'lib']);
    assert.equal(settings.get('autoDownload'), false);

    const use = document.getText().indexOf('Greeting');
    await eventually(
      'go to definition in another file',
      () => definitions(document.uri, document.positionAt(use + 1)),
      (found) => JSON.stringify(found) === JSON.stringify(['Greeting.pm:0']),
    );

    // An edit must reach this server: a stale one would keep answering for the old text.
    const edit = new vscode.WorkspaceEdit();
    edit.insert(
      document.uri,
      new vscode.Position(document.lineCount, 0),
      '\nmy $added = 1;\n$added;\n',
    );
    assert.ok(await vscode.workspace.applyEdit(edit));
    const added = document.getText().lastIndexOf('$added');
    const declared = document.positionAt(document.getText().indexOf('$added')).line;
    await eventually(
      'go to definition after an edit',
      () => definitions(document.uri, document.positionAt(added + 1)),
      (found) => JSON.stringify(found) === JSON.stringify([`app.pl:${declared}`]),
    );
    await vscode.commands.executeCommand('workbench.action.files.revert');

    // A restart or a second server during the edit invalidates the startup observation.
    const finalServers = await scanServerProcessIdentities(installRoot);
    assert.deepStrictEqual(finalServers, servers, 'the same sole server must survive the edit');
    const finalDigest = sha256(server);
    assert.equal(finalDigest, expectedDigest, 'the installed server changed during the edit');

    fs.writeFileSync(
      path.join(required('PERL_LSP_VERSION_TRANSITION_DIR'), `${leg}.json`),
      `${JSON.stringify(
        {
          leg,
          extension_version: expectedVersion,
          server_sha256: finalDigest,
          server_version: version.version,
          server_pid: finalServers[0]?.pid,
          vscode_version: vscode.version,
          tabs: tabLabels(),
        },
        null,
        2,
      )}\n`,
    );
  });
});
