import * as assert from 'assert';
import * as fs from 'fs';
import * as path from 'path';
import { createHash, randomUUID } from 'crypto';
import * as vscode from 'vscode';
import { runBoundedProcess } from '../../testAdapter';
import {
  buildVsixCandidatePayloadManifest,
  canonicalVsixPayloadJson,
  deriveVsixTargetProjection,
  type VsixCandidatePayloadManifest,
  type VsixProjectionInput,
} from '../../vsixPackageProjection';
import {
  assertProviderSucceeded,
  assertDailyDriverRenameEdits,
  debuggeeCreationTimeFromProbe,
  bundledBinaryPath,
  bundledDapPath,
  bundledServerVersion,
  buildPackagedDapFixture,
  pathsEquivalent,
  observePublishedDebuggee,
  platformLabel,
  providerPosition,
  providerResult,
  receiptsDir,
  requirePackagedBreakpointStop,
  observeActiveDocumentReadiness,
  waitForActiveDocumentGeneration,
  sha256,
  waitForStartupMetrics,
  scanBundledDapProcessIdentities,
  parseLinuxProcessStat,
  isLinuxProcessGoneError,
  withTimeout,
  type ReceiptValue,
} from './journeySupport';

interface VerifiedChildArtifact {
  owner_issue: '#4346';
  schema_version: 'verified_child_receipt.v1';
  receipt_schema_version: 'installed_acceptance.v1';
  candidate_id: string;
  frozen_product_sha: string;
  artifact_set_id: string;
  status: 'pass' | 'limited' | 'blocked' | 'not_proven';
  claim_boundary: string;
  limitation: string | null;
  source_receipt_sha256: string;
  artifact_hashes: ArtifactHashes;
}

interface CandidateArtifactManifest {
  candidate_id: string;
  frozen_product_sha: string;
  artifact_set_id: string;
  platform: string;
  vsix_sha256: string;
  bundled_server_sha256: string;
}

interface ArtifactHashes {
  vsix_sha256: string;
  bundled_server_sha256: string;
}

const SOURCE_CLAIM_BOUNDARY =
  'Packaged VSIX and bundled-server journey exercised by the VS Code extension host.';

const CLEAN_COEXISTENCE_MARKER = 'No conflicts detected among the facts this product can observe.';

async function coexistenceReportFromCommand(): Promise<string> {
  await vscode.commands.executeCommand('perl-lsp.showCoexistenceStatus');
  const editor = vscode.window.activeTextEditor;
  assert.ok(editor, 'coexistence status must open a report editor');
  const text = editor.document.getText();
  await vscode.commands.executeCommand('workbench.action.closeActiveEditor');
  return text;
}

async function observeCoexistenceCases(
  config: vscode.WorkspaceConfiguration,
  registeredConfigurationKeys: Set<string>,
): Promise<{ clean: ReceiptValue; detectedConflict: ReceiptValue }> {
  let clean: ReceiptValue = { status: 'not_proven', reason: 'coexistence command failed' };
  let detectedConflict: ReceiptValue = {
    status: 'not_proven',
    reason: 'perl-lsp.critic.engine is not registered on this artifact',
  };
  const priorEngine = config.inspect<string>('critic.engine')?.globalValue;
  try {
    const cleanReport = await coexistenceReportFromCommand();
    clean = {
      status: cleanReport.includes(CLEAN_COEXISTENCE_MARKER) ? 'ok' : 'wrong_answer',
      marker: CLEAN_COEXISTENCE_MARKER,
    };
    if (registeredConfigurationKeys.has('perl-lsp.critic.engine')) {
      await config.update('critic.engine', 'legacy', vscode.ConfigurationTarget.Global);
      const conflictReport = await coexistenceReportFromCommand();
      const conflictClass = 'legacy_first_party_critic_setting_active';
      const classPresent = conflictReport.includes(conflictClass);
      const scopePresent = conflictReport.includes('Scope: user');
      detectedConflict = {
        status: classPresent && scopePresent ? 'ok' : 'wrong_answer',
        expected_class: conflictClass,
        expected_scope: 'user',
        injection: 'user perl-lsp.critic.engine=legacy',
      };
      await config.update('critic.engine', undefined, vscode.ConfigurationTarget.Global);
      const afterClear = await coexistenceReportFromCommand();
      if (detectedConflict.status === 'ok' && afterClear.includes(conflictClass)) {
        detectedConflict = {
          status: 'wrong_answer',
          reason: 'legacy conflict persisted after clearing injected user engine',
        };
      }
    }
  } catch (error: unknown) {
    clean = {
      status: 'error',
      message: error instanceof Error ? error.message : String(error),
    };
    detectedConflict = {
      status: 'error',
      message: error instanceof Error ? error.message : String(error),
    };
  } finally {
    if (registeredConfigurationKeys.has('perl-lsp.critic.engine')) {
      if (priorEngine === undefined) {
        await config.update('critic.engine', undefined, vscode.ConfigurationTarget.Global);
      } else {
        await config.update('critic.engine', priorEngine, vscode.ConfigurationTarget.Global);
      }
    }
  }
  return { clean, detectedConflict };
}

function readinessDeferredProvider(label: string, reason: string): ReceiptValue {
  return {
    status: 'not_proven',
    label,
    reason,
  };
}

function fixturePosition(
  document: vscode.TextDocument,
  needle: string,
  offset = 0,
): vscode.Position {
  const index = document.getText().indexOf(needle);
  assert.notEqual(index, -1, `packaged fixture is missing ${needle}`);
  return document.positionAt(index + offset);
}

async function expectedCompletion(document: vscode.TextDocument): Promise<ReceiptValue> {
  const label = '$value';
  const started = performance.now();
  try {
    const answer = await withTimeout(
      `completion ${label} for ${document.uri.toString()}`,
      vscode.commands.executeCommand<vscode.CompletionList>(
        'vscode.executeCompletionItemProvider',
        document.uri,
        fixturePosition(document, 'print $value', 'print $va'.length),
      ),
      15_000,
    );
    // The negative control still starts and queries the installed server. Only
    // its returned answer is suppressed before the same acceptance check.
    const items =
      process.env.PERL_LSP_SUPPRESS_PACKAGED_COMPLETION === '1' ? [] : (answer?.items ?? []);
    const observedLabels = items.map((item) =>
      typeof item.label === 'string' ? item.label : item.label.label,
    );
    return {
      status: observedLabels.includes(label) ? 'ok' : 'wrong_answer',
      subject: document.uri.toString(),
      expected_label: label,
      item_count: items.length,
      sample_labels: observedLabels.slice(0, 10),
      negative_control:
        process.env.PERL_LSP_SUPPRESS_PACKAGED_COMPLETION === '1' ? 'completion_suppressed' : null,
      duration_ms: Math.round(performance.now() - started),
    };
  } catch (error: unknown) {
    return {
      status: 'error',
      subject: document.uri.toString(),
      expected_label: label,
      message: error instanceof Error ? error.message : String(error),
      duration_ms: Math.round(performance.now() - started),
    };
  }
}

async function expectedDefinition(document: vscode.TextDocument): Promise<ReceiptValue> {
  const expected = { uri: document.uri.toString(), line: 3, start: 3, end: 9 };
  const started = performance.now();
  try {
    const answer = await withTimeout(
      `definition $value for ${document.uri.toString()}`,
      vscode.commands.executeCommand<Array<vscode.Location | vscode.LocationLink>>(
        'vscode.executeDefinitionProvider',
        document.uri,
        fixturePosition(document, 'print $value', 'print $'.length),
      ),
      15_000,
    );
    const locations = (answer ?? []).map((location) => {
      const uri = location instanceof vscode.Location ? location.uri : location.targetUri;
      const range =
        location instanceof vscode.Location
          ? location.range
          : (location.targetSelectionRange ?? location.targetRange);
      return {
        uri: uri.toString(),
        line: range.start.line,
        start: range.start.character,
        end: range.end.character,
      };
    });
    return {
      status: locations.some(
        (location) =>
          location.uri === expected.uri &&
          location.line === expected.line &&
          location.start === expected.start &&
          location.end === expected.end,
      )
        ? 'ok'
        : 'wrong_answer',
      subject: document.uri.toString(),
      expected,
      locations,
      duration_ms: Math.round(performance.now() - started),
    };
  } catch (error: unknown) {
    return {
      status: 'error',
      subject: document.uri.toString(),
      expected,
      message: error instanceof Error ? error.message : String(error),
      duration_ms: Math.round(performance.now() - started),
    };
  }
}

async function expectedHover(document: vscode.TextDocument): Promise<ReceiptValue> {
  const expectedSymbol = '$value';
  const position = { line: 3, character: 3 };
  const source = document.getText();
  const sourceSha256 = createHash('sha256').update(source, 'utf8').digest('hex');
  const started = performance.now();
  try {
    assert.equal(source.split('\n')[3], 'my $value = 42;', 'hover fixture changed');
    const answer = await withTimeout(
      `hover ${expectedSymbol} for ${document.uri.toString()}`,
      vscode.commands.executeCommand<vscode.Hover[]>(
        'vscode.executeHoverProvider',
        document.uri,
        new vscode.Position(position.line, position.character),
      ),
      15_000,
    );
    const observed = (answer ?? []).map((hover) => {
      const contents = (hover.contents ?? []).map((content) =>
        typeof content === 'string'
          ? content
          : typeof content?.value === 'string'
            ? content.value
            : null,
      );
      const range = hover.range;
      const validRange =
        range === undefined ||
        ([range.start.line, range.start.character, range.end.line, range.end.character].every(
          (coordinate) => Number.isSafeInteger(coordinate) && coordinate >= 0,
        ) &&
          (range.start.line < position.line ||
            (range.start.line === position.line && range.start.character <= position.character)) &&
          (range.end.line > position.line ||
            (range.end.line === position.line && range.end.character > position.character)));
      return {
        text: contents.filter((content) => content !== null).join('\n'),
        valid_contents: contents.length > 0 && contents.every((content) => content !== null),
        valid_range: validRange,
        range: range
          ? {
              start: { line: range.start.line, character: range.start.character },
              end: { line: range.end.line, character: range.end.character },
            }
          : null,
      };
    });
    return {
      status:
        observed.length > 0 &&
        observed.every((hover) => hover.valid_contents && hover.valid_range) &&
        observed.some((hover) => /(?<![\p{L}\p{N}_:$])\$value(?![\p{L}\p{N}_:])/u.test(hover.text))
          ? 'ok'
          : 'wrong_answer',
      subject: document.uri.toString(),
      source_sha256: sourceSha256,
      expected_symbol: expectedSymbol,
      position,
      observed,
      duration_ms: Math.round(performance.now() - started),
    };
  } catch (error: unknown) {
    return {
      status: 'error',
      subject: document.uri.toString(),
      source_sha256: sourceSha256,
      expected_symbol: expectedSymbol,
      message: error instanceof Error ? error.message : String(error),
      duration_ms: Math.round(performance.now() - started),
    };
  }
}

async function expectedReferences(document: vscode.TextDocument): Promise<ReceiptValue> {
  const subject = document.uri.toString();
  const source = document.getText();
  const sourceSha256 = createHash('sha256').update(source, 'utf8').digest('hex');
  const expected = [
    { uri: subject, line: 3, start: 3, end_line: 3, end: 9 },
    { uri: subject, line: 4, start: 6, end_line: 4, end: 12 },
  ];
  const started = performance.now();
  try {
    const lines = source.split('\n');
    assert.equal(lines[3], 'my $value = 42;', 'reference declaration fixture changed');
    assert.equal(lines[4], 'print $value;', 'reference use fixture changed');
    // VS Code's executeReferenceProvider requests includeDeclaration=true.
    // Its public arguments are URI and Position; it returns Location[], not links.
    // This isolated lexical fixture has exactly one declaration and one use.
    const answer = await withTimeout(
      `references $value for ${subject}`,
      vscode.commands.executeCommand<vscode.Location[]>(
        'vscode.executeReferenceProvider',
        document.uri,
        new vscode.Position(3, 3),
      ),
      15_000,
    );
    const locations = (answer ?? []).map((location) => ({
      uri: location.uri.toString(),
      line: location.range.start.line,
      start: location.range.start.character,
      end_line: location.range.end.line,
      end: location.range.end.character,
    }));
    return {
      status:
        locations.length === expected.length &&
        expected.every((target) =>
          locations.some((location) => JSON.stringify(location) === JSON.stringify(target)),
        )
          ? 'ok'
          : 'wrong_answer',
      subject,
      source_sha256: sourceSha256,
      expected,
      locations,
      duration_ms: Math.round(performance.now() - started),
    };
  } catch (error: unknown) {
    return {
      status: 'error',
      subject,
      source_sha256: sourceSha256,
      expected,
      message: error instanceof Error ? error.message : String(error),
      duration_ms: Math.round(performance.now() - started),
    };
  }
}

async function expectedDocumentSymbols(document: vscode.TextDocument): Promise<ReceiptValue> {
  const subject = document.uri.toString();
  const source = document.getText();
  const sourceSha256 = createHash('sha256').update(source, 'utf8').digest('hex');
  // The scalar's full span includes its sigil; its selection span names only
  // `value`. This fixture declares one root leaf and contains no containers.
  const expected = {
    uri: subject,
    name: '$value',
    kind: vscode.SymbolKind.Variable,
    range: { line: 3, start: 3, end_line: 3, end: 9 },
    selection_range: { line: 3, start: 4, end_line: 3, end: 9 },
    child_count: 0,
  };
  const started = performance.now();
  try {
    assert.equal(source.split('\n')[3], 'my $value = 42;', 'symbol declaration fixture changed');
    const answer = await withTimeout(
      `document symbols for ${subject}`,
      vscode.commands.executeCommand<vscode.DocumentSymbol[]>(
        'vscode.executeDocumentSymbolProvider',
        document.uri,
      ),
      15_000,
    );
    const coordinates = (range: vscode.Range | undefined) =>
      range
        ? {
            line: range.start?.line ?? null,
            start: range.start?.character ?? null,
            end_line: range.end?.line ?? null,
            end: range.end?.character ?? null,
          }
        : null;
    const observed = (Array.isArray(answer) ? answer : []).map((symbol) => {
      // VS Code's command returns merged SymbolInformation/DocumentSymbol
      // objects. Retain and check the supplied URI when that location exists.
      const location = (symbol as vscode.DocumentSymbol & Partial<vscode.SymbolInformation>)
        ?.location;
      return {
        uri: location?.uri?.toString() ?? subject,
        name: symbol?.name ?? null,
        kind: symbol?.kind ?? null,
        range: coordinates(symbol?.range),
        selection_range: coordinates(symbol?.selectionRange),
        child_count: Array.isArray(symbol?.children) ? symbol.children.length : null,
      };
    });
    return {
      status:
        observed.length === 1 && JSON.stringify(observed[0]) === JSON.stringify(expected)
          ? 'ok'
          : 'wrong_answer',
      subject,
      source_sha256: sourceSha256,
      expected,
      observed,
      duration_ms: Math.round(performance.now() - started),
    };
  } catch (error: unknown) {
    return {
      status: 'error',
      subject,
      source_sha256: sourceSha256,
      expected,
      message: error instanceof Error ? error.message : String(error),
      duration_ms: Math.round(performance.now() - started),
    };
  }
}

// These fixtures are ASCII with LF endings. Validate against captured bytes;
// TextDocument.offsetAt clamps invalid ranges and cannot serve as this check.
function textAfterFixtureEdits(
  source: string,
  edits: readonly vscode.TextEdit[],
): string | undefined {
  const lines = source.split('\n');
  const offset = (position: vscode.Position | undefined): number | undefined => {
    if (
      !position ||
      !Number.isSafeInteger(position.line) ||
      !Number.isSafeInteger(position.character) ||
      position.line < 0 ||
      position.character < 0
    )
      return undefined;
    const line = lines[position.line];
    if (line === undefined || position.character > line.length) return undefined;
    return (
      lines.slice(0, position.line).reduce((sum, item) => sum + item.length + 1, 0) +
      position.character
    );
  };
  const replacements: Array<{ start: number; end: number; text: string }> = [];
  for (const edit of edits) {
    const start = offset(edit?.range?.start);
    const end = offset(edit?.range?.end);
    if (
      start === undefined ||
      end === undefined ||
      end < start ||
      typeof edit?.newText !== 'string'
    )
      return undefined;
    replacements.push({ start, end, text: edit.newText });
  }
  replacements.sort((left, right) => left.start - right.start || left.end - right.end);
  for (let index = 1; index < replacements.length; index += 1) {
    const previous = replacements[index - 1];
    const current = replacements[index];
    if (
      !previous ||
      !current ||
      current.start < previous.end ||
      (current.start === previous.start && current.end === previous.end)
    )
      return undefined;
  }
  let result = source;
  for (const replacement of replacements.reverse()) {
    result = result.slice(0, replacement.start) + replacement.text + result.slice(replacement.end);
  }
  return result;
}

function formattingStartupConfiguration(workspacePath: string): ReceiptValue | undefined {
  const leg = process.env.PERL_LSP_PACKAGED_FORMATTING_LEG?.trim();
  if (!leg) return undefined;
  assert.ok(
    leg === 'default' || leg === 'disabled',
    'formatting startup configuration requires a default or disabled leg',
  );
  for (const name of [
    'PERL_LSP_CANDIDATE_ID',
    'PERL_LSP_ARTIFACT_SET_ID',
    'PERL_LSP_CURRENT_SOURCE_SHA',
    'PERL_LSP_CANDIDATE_ARTIFACT_MANIFEST',
    'PERL_LSP_SMOKE_USER_DATA_DIR',
    'PERL_LSP_SMOKE_EXTENSIONS_DIR',
  ])
    assert.ok(process.env[name]?.trim(), `formatting startup configuration requires ${name}`);
  const configPath = path.join(workspacePath, '.perl-lsp.toml');
  const present = fs.existsSync(configPath);
  assert.equal(
    present,
    leg === 'disabled',
    'formatting startup configuration file presence disagrees with the selected leg',
  );
  const bytes = present ? fs.readFileSync(configPath) : null;
  if (bytes)
    assert.equal(
      bytes.toString('utf8'),
      '[formatting]\nenabled = false\n',
      'formatting startup configuration must be the exact disabled TOML',
    );
  return {
    leg,
    path: configPath,
    present,
    sha256: bytes ? createHash('sha256').update(bytes).digest('hex') : null,
    checked_before_activation: true,
    workspace: workspacePath,
    user_data: process.env.PERL_LSP_SMOKE_USER_DATA_DIR,
    extensions: process.env.PERL_LSP_SMOKE_EXTENSIONS_DIR,
    candidate_id: process.env.PERL_LSP_CANDIDATE_ID,
    artifact_set_id: process.env.PERL_LSP_ARTIFACT_SET_ID,
    source_sha: process.env.PERL_LSP_CURRENT_SOURCE_SHA,
  };
}

async function expectedFormatting(
  document: vscode.TextDocument,
  startupConfiguration?: ReceiptValue,
): Promise<ReceiptValue> {
  const source = 'my $x=1;\nour @y;\nstate %z;\n';
  const disabled = startupConfiguration?.leg === 'disabled';
  const expected = disabled ? source : 'my $x = 1;\nour @y;\nstate %z;\n';
  const options = { tabSize: 4, insertSpaces: true };
  const started = performance.now();
  const evidence: ReceiptValue = {
    leg: disabled ? 'disabled' : 'default',
    ...(startupConfiguration ? { startup_configuration: startupConfiguration } : {}),
    subject: document.uri.toString(),
    source_sha256: createHash('sha256').update(source).digest('hex'),
    expected_sha256: createHash('sha256').update(expected).digest('hex'),
    options,
    oracle: disabled
      ? 'startup .perl-lsp.toml [formatting] enabled=false requires zero edits'
      : 'perl-lsp-perltidy/native_formatter_layout_tests::native_formatter_formats_simple_lexical_declarations',
  };
  try {
    assert.equal(document.getText(), source, 'formatting fixture changed before query');
    const beforeVersion = document.version;
    const edits = await withTimeout(
      'formatting golden fixture',
      vscode.commands.executeCommand<vscode.TextEdit[]>(
        'vscode.executeFormatDocumentProvider',
        document.uri,
        options,
      ),
      15_000,
    );
    evidence.edit_count = Array.isArray(edits) ? edits.length : null;
    if (disabled) {
      const unchanged = document.version === beforeVersion && document.getText() === source;
      return {
        ...evidence,
        status: Array.isArray(edits) && edits.length === 0 && unchanged ? 'ok' : 'wrong_answer',
        before_version: beforeVersion,
        after_version: document.version,
        unchanged_sha256: createHash('sha256').update(document.getText()).digest('hex'),
        duration_ms: Math.round(performance.now() - started),
      };
    }
    if (!Array.isArray(edits) || textAfterFixtureEdits(source, edits) !== expected) {
      return {
        ...evidence,
        status: 'wrong_answer',
        reason: 'formatting edits did not produce the complete expected bytes',
      };
    }
    const checkedEdit = new vscode.WorkspaceEdit();
    checkedEdit.set(document.uri, edits);
    if (
      !(await vscode.workspace.applyEdit(checkedEdit)) ||
      document.version <= beforeVersion ||
      document.getText() !== expected
    ) {
      return {
        ...evidence,
        status: 'wrong_answer',
        reason: 'formatting edit was rejected or applied incomplete bytes',
      };
    }
    const requery = await withTimeout(
      'formatting golden fixture after apply',
      vscode.commands.executeCommand<vscode.TextEdit[]>(
        'vscode.executeFormatDocumentProvider',
        document.uri,
        options,
      ),
      15_000,
    );
    return {
      ...evidence,
      status: Array.isArray(requery) && requery.length === 0 ? 'ok' : 'wrong_answer',
      before_version: beforeVersion,
      after_version: document.version,
      applied_sha256: createHash('sha256').update(document.getText()).digest('hex'),
      requery_edit_count: Array.isArray(requery) ? requery.length : null,
      duration_ms: Math.round(performance.now() - started),
    };
  } catch (error: unknown) {
    return {
      ...evidence,
      status: 'error',
      message: error instanceof Error ? error.message : String(error),
    };
  }
}

async function expectedWorkspaceSymbols(
  document: vscode.TextDocument,
  query: string,
): Promise<ReceiptValue> {
  const source = `sub ${query} { 1; }\n`;
  const expected = {
    name: query,
    kind: vscode.SymbolKind.Function,
    uri: document.uri.toString(),
    range: { line: 0, start: 0, end_line: 0, end: source.length - 1 },
  };
  const evidence: ReceiptValue = {
    subject: document.uri.toString(),
    query,
    expected,
    source_sha256: createHash('sha256').update(source).digest('hex'),
  };
  try {
    assert.equal(document.getText(), source, 'workspace symbol fixture changed');
    const answer = await withTimeout(
      'workspace symbol exact fixture query',
      vscode.commands.executeCommand<vscode.SymbolInformation[]>(
        'vscode.executeWorkspaceSymbolProvider',
        query,
      ),
      15_000,
    );
    const observed = (Array.isArray(answer) ? answer : []).map((symbol) => ({
      name: symbol?.name ?? null,
      kind: symbol?.kind ?? null,
      uri: symbol?.location?.uri?.toString() ?? null,
      range: symbol?.location?.range
        ? {
            line: symbol.location.range.start?.line ?? null,
            start: symbol.location.range.start?.character ?? null,
            end_line: symbol.location.range.end?.line ?? null,
            end: symbol.location.range.end?.character ?? null,
          }
        : null,
    }));
    return {
      ...evidence,
      observed,
      status:
        observed.length === 1 && JSON.stringify(observed[0]) === JSON.stringify(expected)
          ? 'ok'
          : 'wrong_answer',
    };
  } catch (error: unknown) {
    return {
      ...evidence,
      status: 'error',
      message: error instanceof Error ? error.message : String(error),
    };
  }
}

async function expectedCodeAction(document: vscode.TextDocument): Promise<ReceiptValue> {
  const source = 'sub broken {\n';
  const expected = source + '\n}';
  const evidence: ReceiptValue = {
    subject: document.uri.toString(),
    expected_code: 'PL002',
    source_sha256: createHash('sha256').update(source).digest('hex'),
    expected_sha256: createHash('sha256').update(expected).digest('hex'),
  };
  const entireDocument = () =>
    new vscode.Range(new vscode.Position(0, 0), document.positionAt(document.getText().length));
  const associatedParseError = (diagnostic: vscode.Diagnostic) =>
    diagnosticCode(diagnostic) === 'PL002' &&
    diagnostic.source === 'perl-lsp' &&
    diagnostic.message.includes('Unclosed') &&
    diagnostic.message.includes('`{`');
  try {
    // Publish the independent server-oracle fixture after readiness. Require a
    // fresh change event, so an initial cached empty report cannot pass.
    const seed = new vscode.WorkspaceEdit();
    seed.set(document.uri, [{ range: entireDocument(), newText: source }]);
    const seedVersion = document.version;
    const beforeAbort = new AbortController();
    const beforeWait = waitForDiagnostic(
      document.uri,
      (items) => items.some(associatedParseError),
      'code_action PL002 before apply',
      true,
      beforeAbort.signal,
    );
    void beforeWait.catch(() => undefined);
    let before: vscode.Diagnostic[];
    try {
      if (
        !(await vscode.workspace.applyEdit(seed)) ||
        document.version <= seedVersion ||
        document.getText() !== source
      ) {
        return {
          ...evidence,
          status: 'wrong_answer',
          reason: 'PL002 source edit was not applied exactly',
        };
      }
      before = await beforeWait;
    } finally {
      beforeAbort.abort();
    }
    const query = () =>
      withTimeout(
        'PL002 quickfix query',
        vscode.commands.executeCommand<Array<vscode.CodeAction | vscode.Command>>(
          'vscode.executeCodeActionProvider',
          document.uri,
          entireDocument(),
          vscode.CodeActionKind.QuickFix.value,
        ),
        15_000,
      );
    const answer = await query();
    const fixes = (Array.isArray(answer) ? answer : []).filter(
      (action): action is vscode.CodeAction =>
        action.title === 'Add closing brace' && 'edit' in action,
    );
    evidence.offered_fix_count = fixes.length;
    const fix = fixes[0];
    if (
      fixes.length !== 1 ||
      !fix ||
      fix.disabled ||
      fix.command ||
      fix.kind?.value !== 'quickfix' ||
      !fix.diagnostics?.some(
        (item) =>
          associatedParseError(item) &&
          before.some(
            (actual) =>
              associatedParseError(actual) &&
              JSON.stringify(actual.range) === JSON.stringify(item.range),
          ),
      )
    ) {
      return {
        ...evidence,
        status: 'wrong_answer',
        reason:
          'expected one enabled quickfix with a checked text projection associated with the observed PL002',
      };
    }
    const entries = fix.edit?.entries() ?? [];
    const entry = entries[0];
    const edits = entry?.[1];
    const eof = document.positionAt(source.length);
    const edit = edits?.[0];
    if (
      entries.length !== 1 ||
      !entry ||
      entry[0].toString() !== document.uri.toString() ||
      !edits ||
      edits.length !== 1 ||
      !edit ||
      edit.newText !== '\n}' ||
      edit.range.start.line !== eof.line ||
      edit.range.start.character !== eof.character ||
      edit.range.end.line !== eof.line ||
      edit.range.end.character !== eof.character ||
      textAfterFixtureEdits(source, edits) !== expected
    ) {
      return {
        ...evidence,
        status: 'wrong_answer',
        reason: 'PL002 fix must contain only the expected EOF insertion in the owned document',
      };
    }
    const beforeVersion = document.version;
    // Reconstruct from checked text edits; never apply opaque resource
    // operations or a provider-supplied command from the returned action.
    const checkedEdit = new vscode.WorkspaceEdit();
    checkedEdit.set(document.uri, edits);
    if (
      !(await vscode.workspace.applyEdit(checkedEdit)) ||
      document.version <= beforeVersion ||
      document.getText() !== expected
    ) {
      return {
        ...evidence,
        status: 'wrong_answer',
        reason: 'PL002 edit was rejected or applied incomplete bytes',
      };
    }
    const appliedVersion = document.version;
    const appliedSha256 = createHash('sha256').update(document.getText()).digest('hex');
    // The public diagnostics event carries no report version. Introduce a
    // distinct, named diagnostic after verifying the action's exact bytes so
    // a delayed pre-action report cannot satisfy the clearing observation.
    const freshnessPrefix = 'use strict;\nmy $packaged_action_after = 1;\n';
    const requerySource = freshnessPrefix + expected;
    const freshnessEdit = new vscode.WorkspaceEdit();
    freshnessEdit.insert(document.uri, new vscode.Position(0, 0), freshnessPrefix);
    const afterAbort = new AbortController();
    const afterWait = waitForDiagnostic(
      document.uri,
      (items) =>
        document.version > appliedVersion &&
        document.getText() === requerySource &&
        !items.some((item) => ['PL002', 'PL100'].includes(String(diagnosticCode(item)))) &&
        items.some(
          (item) =>
            diagnosticCode(item) === 'PL102' &&
            item.source === 'perl-lsp' &&
            item.message.includes('$packaged_action_after'),
        ),
      'code_action PL002 clearing with new PL102 after freshness edit',
      true,
      afterAbort.signal,
    );
    void afterWait.catch(() => undefined);
    let after: vscode.Diagnostic[];
    try {
      if (
        !(await vscode.workspace.applyEdit(freshnessEdit)) ||
        document.version <= appliedVersion ||
        document.getText() !== requerySource
      ) {
        return {
          ...evidence,
          status: 'wrong_answer',
          reason: 'PL002 freshness edit was not applied exactly',
        };
      }
      after = await afterWait;
    } finally {
      afterAbort.abort();
    }
    const requeryVersion = document.version;
    const requery = await query();
    const remaining = (Array.isArray(requery) ? requery : []).filter(
      (action) =>
        action.title === 'Add closing brace' ||
        ('diagnostics' in action &&
          action.diagnostics?.some((item) => diagnosticCode(item) === 'PL002')),
    );
    return {
      ...evidence,
      status:
        Array.isArray(requery) &&
        remaining.length === 0 &&
        document.version === requeryVersion &&
        document.getText() === requerySource
          ? 'ok'
          : 'wrong_answer',
      before_version: beforeVersion,
      applied_version: appliedVersion,
      after_version: document.version,
      applied_sha256: appliedSha256,
      requery_source_sha256: createHash('sha256').update(requerySource).digest('hex'),
      before_code_count: before.filter(associatedParseError).length,
      after_code_count: after.filter((item) => diagnosticCode(item) === 'PL002').length,
      fresh_diagnostic_code: 'PL102',
      fresh_diagnostic_symbol: '$packaged_action_after',
      fresh_diagnostic_count: after.filter(
        (item) =>
          diagnosticCode(item) === 'PL102' && item.message.includes('$packaged_action_after'),
      ).length,
      diagnostic_report_version: 'not_exposed_by_public_vscode_api',
      requery_fix_count: remaining.length,
    };
  } catch (error: unknown) {
    return {
      ...evidence,
      status: 'error',
      message: error instanceof Error ? error.message : String(error),
    };
  }
}

async function waitForDiagnostic(
  uri: vscode.Uri,
  predicate: (diagnostics: readonly vscode.Diagnostic[]) => boolean,
  label: string,
  requireChangeEvent = false,
  signal?: AbortSignal,
): Promise<vscode.Diagnostic[]> {
  const timeoutMs = 15_000;
  const current = vscode.languages.getDiagnostics(uri);
  if (!requireChangeEvent && predicate(current)) return current;
  return new Promise((resolve, reject) => {
    let timeout: NodeJS.Timeout;
    const dispose = () => {
      clearTimeout(timeout);
      subscription.dispose();
      signal?.removeEventListener('abort', abort);
    };
    const abort = () => {
      dispose();
      reject(new Error(`${label} for ${uri.toString()} was cancelled before the edit completed`));
    };
    const subscription = vscode.languages.onDidChangeDiagnostics((event) => {
      if (!event.uris.some((changed) => changed.toString() === uri.toString())) return;
      const diagnostics = vscode.languages.getDiagnostics(uri);
      if (!predicate(diagnostics)) return;
      dispose();
      resolve(diagnostics);
    });
    timeout = setTimeout(() => {
      dispose();
      reject(
        new Error(
          `${label} for ${uri.toString()} timed out after ${timeoutMs}ms; observed ${JSON.stringify(vscode.languages.getDiagnostics(uri).map((diagnostic) => ({ code: diagnosticCode(diagnostic), source: diagnostic.source ?? null, message: diagnostic.message, range: diagnostic.range })))}`,
        ),
      );
    }, timeoutMs);
    signal?.addEventListener('abort', abort, { once: true });
    if (signal?.aborted) abort();
  });
}

function diagnosticCode(diagnostic: vscode.Diagnostic): string | number | undefined {
  const code = diagnostic.code;
  return typeof code === 'object' && code !== null ? code.value : code;
}

function expectedStrictDiagnostic(diagnostic: vscode.Diagnostic): boolean {
  return (
    diagnosticCode(diagnostic) === 'PL100' &&
    diagnostic.source === 'perl-lsp' &&
    diagnostic.range.start.line === 0 &&
    diagnostic.range.start.character === 0 &&
    diagnostic.range.end.line === 0 &&
    diagnostic.range.end.character === 0 &&
    diagnostic.message.includes("Consider adding 'use strict;'")
  );
}

function requireCandidateArtifactManifest(
  observedVsixSha256: string | undefined,
  observedBundledServerSha256: string,
): CandidateArtifactManifest | undefined {
  const serialized = process.env.PERL_LSP_CANDIDATE_ARTIFACT_MANIFEST?.trim();
  const candidateId = process.env.PERL_LSP_CANDIDATE_ID?.trim();
  const frozenProductSha = process.env.PERL_LSP_CURRENT_SOURCE_SHA?.trim();
  const artifactSetId = process.env.PERL_LSP_ARTIFACT_SET_ID?.trim();
  const candidateBound = Boolean(serialized || candidateId || frozenProductSha || artifactSetId);
  if (!candidateBound) {
    return undefined;
  }
  assert.ok(serialized, 'candidate-bound packaged smoke requires an artifact manifest');
  let manifest: CandidateArtifactManifest;
  try {
    manifest = JSON.parse(serialized) as CandidateArtifactManifest;
  } catch (error: unknown) {
    throw new Error(
      `candidate artifact manifest must be valid JSON: ${error instanceof Error ? error.message : String(error)}`,
    );
  }
  for (const [field, value] of Object.entries(manifest)) {
    assert.equal(typeof value, 'string', `candidate artifact manifest ${field} must be a string`);
    assert.ok(value.trim(), `candidate artifact manifest ${field} is required`);
  }
  assert.equal(
    manifest.candidate_id,
    candidateId,
    'candidate artifact manifest candidate mismatch',
  );
  assert.equal(
    manifest.frozen_product_sha,
    frozenProductSha,
    'candidate artifact manifest frozen SHA mismatch',
  );
  assert.equal(
    manifest.artifact_set_id,
    artifactSetId,
    'candidate artifact manifest artifact-set mismatch',
  );
  assert.equal(
    manifest.platform,
    platformLabel(),
    'candidate artifact manifest platform mismatch; candidate-bound verification requires the host platform',
  );
  assert.match(manifest.vsix_sha256, /^[0-9a-f]{64}$/i, 'manifest VSIX SHA-256 is invalid');
  assert.match(
    manifest.bundled_server_sha256,
    /^[0-9a-f]{64}$/i,
    'manifest bundled-server SHA-256 is invalid',
  );
  assert.ok(observedVsixSha256, 'candidate-bound smoke could not observe a VSIX SHA-256');
  assert.equal(
    manifest.vsix_sha256,
    observedVsixSha256,
    'observed VSIX identity differs from manifest',
  );
  assert.equal(
    manifest.bundled_server_sha256,
    observedBundledServerSha256,
    'observed bundled-server identity differs from manifest',
  );
  return manifest;
}

function observePackagedVersionExpectation(
  extension: vscode.Extension<unknown>,
  bundledServerPath: string,
  bundledServerSha256: string,
  artifactManifest: CandidateArtifactManifest | undefined,
): {
  extensionId: string | null;
  extensionVersion: string | null;
  serverVersion: string | null;
  receipt: ReceiptValue;
} {
  const payloadPath = process.env.PERL_LSP_CANDIDATE_PAYLOAD_MANIFEST?.trim();
  const projectionPath = process.env.PERL_LSP_VSIX_PROJECTION_INPUT?.trim();
  const topologyPath = process.env.PERL_LSP_RELEASE_TOPOLOGY?.trim();
  const embeddedPath = path.join(extension.extensionPath, 'vsix-candidate-payload.json');
  const hasEmbeddedPayload = fs.existsSync(embeddedPath);
  if (
    !payloadPath &&
    !projectionPath &&
    !topologyPath &&
    !hasEmbeddedPayload &&
    !artifactManifest
  ) {
    const version =
      typeof extension.packageJSON?.version === 'string' ? extension.packageJSON.version : null;
    return {
      extensionId: extension.id,
      extensionVersion: version,
      serverVersion: version,
      receipt: { status: 'ok', source: 'extension_package_same_version_smoke', version },
    };
  }

  const observation: ReceiptValue = {
    status: 'error',
    source: 'candidate_payload_manifest',
    payload_path: payloadPath ?? null,
    projection_input_path: projectionPath ?? null,
    embedded_payload_path: hasEmbeddedPayload ? embeddedPath : null,
  };
  try {
    // These are the existing prebuilt producer inputs. The projection builder
    // owns payload validation; an extension version never supplies an RC identity.
    assert.ok(payloadPath, 'candidate-bound version checks require the producer payload manifest');
    assert.ok(projectionPath, 'candidate payload version checks require its producer projection');
    assert.ok(artifactManifest, 'candidate payload version checks require the artifact envelope');
    const payloadBytes = fs.readFileSync(payloadPath);
    const supplied = JSON.parse(payloadBytes.toString('utf8')) as VsixCandidatePayloadManifest;
    const projectionBytes = fs.readFileSync(projectionPath);
    const projectionInput = JSON.parse(projectionBytes.toString('utf8')) as VsixProjectionInput;
    const projection = deriveVsixTargetProjection(projectionInput).find(
      (row) => row.vscodeTargetId === supplied.package?.vscodeTargetId,
    );
    assert.ok(projection, 'candidate payload target is absent from its producer projection');
    assert.equal(
      supplied.releaseTopologySha256,
      projectionInput.releaseTopologySha256,
      'candidate payload and projection have different topology identities',
    );
    const payload = buildVsixCandidatePayloadManifest({
      schema: supplied.schema,
      ...(supplied.preRelease === undefined ? {} : { preRelease: supplied.preRelease }),
      extension: supplied.extension,
      candidate: supplied.candidate,
      releaseTopologySha256: supplied.releaseTopologySha256,
      projection,
      packageInventorySha256: supplied.package.inventorySha256,
      server: supplied.server ?? undefined,
      dap: supplied.dap?.payload ?? undefined,
    });
    const canonicalPayload = canonicalVsixPayloadJson(payload);
    assert.equal(
      canonicalVsixPayloadJson(supplied),
      canonicalPayload,
      'candidate payload is not the canonical producer projection',
    );
    if (topologyPath) {
      const topologyBytes = fs.readFileSync(topologyPath);
      assert.equal(
        createHash('sha256').update(topologyBytes).digest('hex'),
        payload.releaseTopologySha256,
        'supplied release topology differs from the payload topology identity',
      );
      // Packaging admits the topology. Bind its selected mapping here without
      // allocating a version or treating the projection as publication authority.
      const topology = JSON.parse(topologyBytes.toString('utf8'));
      assert.equal(topology.schema, 4, 'mapped version checks require topology v4');
      assert.equal(payload.schema, 'vsix_candidate_payload.v2');
      assert.deepStrictEqual(
        {
          extension: payload.extension,
          candidate: payload.candidate,
          preRelease: payload.preRelease,
        },
        {
          extension: {
            id: `${topology.vsix.publisher}.${topology.vsix.name}`,
            version: topology.vsix.version,
            sourceSha: topology.prepared_swarm_sha,
          },
          candidate: {
            id: topology.vsix.candidate_id,
            release: topology.release,
            sourceSha: topology.prepared_swarm_sha,
          },
          preRelease: topology.vsix.pre_release,
        },
        'candidate payload differs from the supplied release mapping',
      );
    }
    if (hasEmbeddedPayload) {
      const embeddedBytes = fs.readFileSync(embeddedPath);
      assert.equal(
        canonicalVsixPayloadJson(JSON.parse(embeddedBytes.toString('utf8'))),
        canonicalPayload,
        'installed payload differs from the producer identity',
      );
      observation.embedded_payload_sha256 = createHash('sha256')
        .update(embeddedBytes)
        .digest('hex');
    }
    assert.equal(payload.candidate.id, artifactManifest.candidate_id, 'payload candidate mismatch');
    assert.equal(
      payload.extension.sourceSha,
      artifactManifest.frozen_product_sha,
      'payload extension source mismatch',
    );
    assert.equal(
      payload.candidate.sourceSha,
      artifactManifest.frozen_product_sha,
      'payload candidate source mismatch',
    );
    assert.equal(
      payload.package.mode,
      'target_specific',
      'a universal managed payload does not prove this bundled-server journey',
    );
    assert.ok(payload.server, 'bundled-server identity requires a native payload');
    assert.equal(payload.server.sha256, bundledServerSha256, 'payload bundled-server SHA mismatch');
    assert.equal(
      path.relative(extension.extensionPath, bundledServerPath).replaceAll('\\', '/'),
      `bin/${payload.package.vscodeTargetId}/${payload.server.member}`,
      'observed bundled-server path differs from the producer member',
    );
    return {
      extensionId: payload.extension.id,
      extensionVersion: payload.extension.version,
      serverVersion: payload.candidate.release,
      receipt: {
        ...observation,
        status: 'ok',
        payload_sha256: createHash('sha256').update(payloadBytes).digest('hex'),
        projection_input_sha256: createHash('sha256').update(projectionBytes).digest('hex'),
        schema: payload.schema,
        extension: payload.extension,
        candidate: payload.candidate,
        release_topology_sha256: payload.releaseTopologySha256,
      },
    };
  } catch (error: unknown) {
    return {
      extensionId: null,
      extensionVersion: null,
      serverVersion: null,
      receipt: {
        ...observation,
        message: error instanceof Error ? error.message : String(error),
      },
    };
  }
}

function writeVerifiedChildArtifact(receipt: ReceiptValue, sourceReceiptPath: string): void {
  const outputPath = process.env.PERL_LSP_VERIFIED_OUTPUT;
  if (!outputPath) {
    return;
  }

  const candidateId = process.env.PERL_LSP_CANDIDATE_ID;
  const frozenProductSha = process.env.PERL_LSP_CURRENT_SOURCE_SHA;
  const artifactSetId = process.env.PERL_LSP_ARTIFACT_SET_ID;
  assert.ok(candidateId, 'PERL_LSP_CANDIDATE_ID is required for a verified artifact');
  assert.ok(frozenProductSha, 'PERL_LSP_CURRENT_SOURCE_SHA is required for a verified artifact');
  assert.match(frozenProductSha, /^[0-9a-f]{40}$/i, 'frozen product SHA must be 40 hex characters');
  assert.ok(artifactSetId, 'PERL_LSP_ARTIFACT_SET_ID is required for a verified artifact');

  const knownLimitations = Array.isArray(receipt.known_limitations)
    ? receipt.known_limitations.filter((value): value is string => typeof value === 'string')
    : [];
  const outcome = receipt.outcome;
  const artifactHashes = receipt.artifact_hashes;
  assert.ok(
    artifactHashes && typeof artifactHashes === 'object',
    'packaged artifact hashes are required',
  );
  const vsixSha256 = (artifactHashes as Record<string, unknown>).vsix_sha256;
  const bundledServerSha256 = (artifactHashes as Record<string, unknown>).bundled_server_sha256;
  assert.match(vsixSha256 as string, /^[0-9a-f]{64}$/i, 'observed VSIX SHA-256 is required');
  assert.match(
    bundledServerSha256 as string,
    /^[0-9a-f]{64}$/i,
    'observed bundled-server SHA-256 is required',
  );
  const mandatoryEvidenceIsMissing = knownLimitations.some(
    (limitation) =>
      limitation === 'DAP preview is not exercised by this slice.' ||
      limitation ===
        'The public VS Code API does not expose server index generation or semantic exactness.',
  );
  const status: VerifiedChildArtifact['status'] =
    outcome === 'failed'
      ? 'blocked'
      : outcome !== 'completed' || mandatoryEvidenceIsMissing
        ? 'not_proven'
        : knownLimitations.length > 0
          ? 'limited'
          : 'pass';
  const artifact: VerifiedChildArtifact = {
    owner_issue: '#4346',
    schema_version: 'verified_child_receipt.v1',
    receipt_schema_version: 'installed_acceptance.v1',
    candidate_id: candidateId,
    frozen_product_sha: frozenProductSha,
    artifact_set_id: artifactSetId,
    status,
    claim_boundary: SOURCE_CLAIM_BOUNDARY,
    limitation:
      knownLimitations.length > 0
        ? knownLimitations.join(' ')
        : status === 'blocked'
          ? 'The packaged journey reported one or more product blockers.'
          : null,
    source_receipt_sha256: sha256(sourceReceiptPath),
    artifact_hashes: {
      vsix_sha256: vsixSha256 as string,
      bundled_server_sha256: bundledServerSha256 as string,
    },
  };
  fs.mkdirSync(path.dirname(outputPath), { recursive: true });
  fs.writeFileSync(outputPath, JSON.stringify(artifact, null, 2));
}

function recordPackagedDapEvidence(
  extensionPath: string,
  dapPath: string,
  session: vscode.DebugSession,
  exit: { code?: number; signal?: string },
  debuggee: OwnedDebuggee,
  breakpoint?: ReceiptValue,
): void {
  const receiptPath = path.join(receiptsDir(), 'packaged_bundle_journey_receipt.json');
  if (!fs.existsSync(receiptPath)) {
    throw new Error('packaged DAP evidence requires the bundled journey receipt');
  }
  const receipt = JSON.parse(fs.readFileSync(receiptPath, 'utf8')) as ReceiptValue;
  assert.match(process.env.PERL_LSP_CURRENT_SOURCE_SHA ?? '', /^[0-9a-f]{40}$/);
  assert.ok(process.env.PERL_LSP_CANDIDATE_ID);
  assert.ok(process.env.PERL_LSP_ARTIFACT_SET_ID);
  const hashes =
    receipt.artifact_hashes && typeof receipt.artifact_hashes === 'object'
      ? (receipt.artifact_hashes as Record<string, unknown>)
      : {};
  hashes.dap_sha256 = sha256(dapPath);
  hashes.vsix_sha256 ||= process.env.PERL_LSP_VSIX_SHA256 ?? null;
  assert.match(String(hashes.vsix_sha256 ?? ''), /^[0-9a-f]{64}$/);
  receipt.artifact_hashes = hashes;
  if (Array.isArray(receipt.known_limitations)) {
    const limitations = receipt.known_limitations.filter(
      (limitation) => limitation !== 'DAP preview is not exercised by this slice.',
    );
    limitations.push(
      breakpoint
        ? 'DAP startup, one fixture breakpoint and ordinary Stop are exercised; stepping, variables and evaluation remain not proven.'
        : 'DAP startup and ordinary Stop are exercised; breakpoint, stepping, variables and evaluation semantics remain not proven.',
    );
    receipt.known_limitations = limitations;
  }
  receipt.dap_startup = {
    extension_path: extensionPath,
    adapter_path: dapPath,
    vsix_member: process.env.PERL_LSP_DAP_VSIX_MEMBER ?? null,
    session_id: session.id,
    initialize_then_launch: true,
    correlated_disconnect: true,
    ...(breakpoint ? { breakpoint } : {}),
    exit,
    debuggee,
    owned_process_cleanup: 'pass',
    candidate_id: process.env.PERL_LSP_CANDIDATE_ID ?? null,
    frozen_product_sha: process.env.PERL_LSP_CURRENT_SOURCE_SHA ?? null,
    artifact_set_id: process.env.PERL_LSP_ARTIFACT_SET_ID ?? null,
  };
  fs.writeFileSync(receiptPath, JSON.stringify(receipt, null, 2));
  writeVerifiedChildArtifact(receipt, receiptPath);
}

interface OwnedDebuggee {
  pid: number;
  creationTimeFileTime?: string;
  creationIdentity?: string;
}

async function observeDebuggee(pid: number): Promise<OwnedDebuggee | null> {
  assert.ok(Number.isSafeInteger(pid) && pid > 0, 'invalid owned debuggee PID');
  const windows = process.platform === 'win32';
  if (!windows && process.platform !== 'linux') return null;
  if (!windows) {
    const bootId = fs.readFileSync('/proc/sys/kernel/random/boot_id', 'utf8').trim();
    try {
      const identity = parseLinuxProcessStat(
        fs.readFileSync(`/proc/${pid}/stat`, 'utf8'),
        pid,
        bootId,
      ).creationIdentity;
      if (!identity) throw new Error('Linux debuggee identity is missing');
      return { pid, creationIdentity: identity };
    } catch (error: unknown) {
      if (isLinuxProcessGoneError(error)) return null;
      throw error;
    }
  }
  const result = await runBoundedProcess(
    'powershell.exe',
    [
      '-NoProfile',
      '-NonInteractive',
      '-Command',
      `try { $observed = Get-Process -Id ${pid} -ErrorAction Stop; $observed.StartTime.ToFileTimeUtc().ToString(); exit 0 } catch { if ($_.FullyQualifiedErrorId -eq 'NoProcessFoundForGivenId,Microsoft.PowerShell.Commands.GetProcessCommand') { exit 0 }; Write-Error $_; exit 1 }`,
    ],
    {
      shell: false,
      windowsHide: true,
      timeoutMs: 5000,
      maxOutputBytes: 4096,
      terminationGraceMs: 1000,
      terminationWatchdogMs: 5000,
    },
  );
  const creationTimeFileTime = debuggeeCreationTimeFromProbe(pid, result);
  if (creationTimeFileTime === null) return null;
  return { pid, creationTimeFileTime };
}

async function waitForDebuggee(pidFile: string): Promise<OwnedDebuggee> {
  const deadline = Date.now() + 30_000;
  while (Date.now() < deadline) {
    const observed = await observePublishedDebuggee(pidFile, observeDebuggee);
    if (observed) return observed;
    await new Promise<void>((resolve) => setTimeout(resolve, 100));
  }
  throw new Error('debuggee did not publish a live process identity');
}

async function waitForDebuggeeExit(debuggee: OwnedDebuggee): Promise<void> {
  const deadline = Date.now() + 30_000;
  while (Date.now() < deadline) {
    const observed = await observeDebuggee(debuggee.pid);
    if (
      !observed ||
      (debuggee.creationIdentity
        ? observed.creationIdentity !== debuggee.creationIdentity
        : observed.creationTimeFileTime !== debuggee.creationTimeFileTime)
    )
      return;
    await new Promise<void>((resolve) => setTimeout(resolve, 100));
  }
  throw new Error(`owned debuggee survived Stop: ${debuggee.pid}`);
}

async function waitForNewPackagedDap(
  directory: string,
  baseline: Set<string>,
  expectedPath: string,
): Promise<{
  pid: number;
  path: string;
  creationTimeFileTime?: string;
  creationIdentity?: string;
}> {
  const deadline = Date.now() + 30_000;
  while (Date.now() < deadline) {
    const processes = await scanBundledDapProcessIdentities(directory);
    const matches = processes.filter((entry) => {
      const key = `${entry.pid}:${entry.creationIdentity ?? entry.creationTimeFileTime ?? ''}:${entry.path.toLowerCase()}`;
      return !baseline.has(key) && pathsEquivalent(entry.path, expectedPath);
    });
    if (matches.length > 1) {
      throw new Error(
        `multiple new packaged DAP processes were observed: ${JSON.stringify(matches)}`,
      );
    }
    const match = matches[0];
    if (match) return match;
    await new Promise<void>((resolve) => setTimeout(resolve, 250));
  }
  throw new Error('packaged DAP process was not observed within 30 seconds');
}

suite('Packaged VSIX bundled-server journey', function () {
  this.timeout(240_000);

  test('records bundled identity, provider use, edit re-query, and safe mutation outcomes', async function () {
    const workspaceFolder = vscode.workspace.workspaceFolders?.[0];
    assert.ok(workspaceFolder, 'packaged journey requires a workspace folder');
    const workspacePath = workspaceFolder.uri.fsPath;
    const extension = vscode.extensions.getExtension('EffortlessMetrics.perl-lsp-rs');
    assert.ok(extension, 'packaged journey requires the installed extension');

    const bundledServerPath = bundledBinaryPath(extension.extensionPath);
    const workspaceFile = path.join(workspacePath, `packaged_daily_driver_${randomUUID()}.pl`);
    const fixtureText = [
      'use strict;',
      'use warnings;',
      '',
      'my $value = 42;',
      'print $value;',
      '',
    ].join('\n');
    let fixtureDocument: vscode.TextDocument | undefined;
    const diagnosticFile = path.join(workspacePath, `packaged_diagnostic_${randomUUID()}.pl`);
    let diagnosticDocument: vscode.TextDocument | undefined;
    const formattingFile = path.join(workspacePath, `packaged_formatting_${randomUUID()}.pl`);
    const workspaceSymbolName = `packaged_workspace_probe_${randomUUID().replaceAll('-', '')}`;
    const workspaceSymbolFile = path.join(
      workspacePath,
      `packaged_workspace_symbol_${randomUUID()}.pl`,
    );
    const codeActionFile = path.join(workspacePath, `packaged_code_action_${randomUUID()}.pl`);
    const semanticDocuments: vscode.TextDocument[] = [];

    const config = vscode.workspace.getConfiguration('perl-lsp');
    const configurationContributions = extension.packageJSON?.contributes?.configuration;
    const registeredConfigurationKeys = new Set(
      (Array.isArray(configurationContributions)
        ? configurationContributions
        : configurationContributions
          ? [configurationContributions]
          : []
      ).flatMap((section: { properties?: Record<string, unknown> }) =>
        Object.keys(section.properties ?? {}),
      ),
    );
    const inspectedSettings = ['autoDownload', 'serverPath', 'critic.enabled']
      .filter((key) => registeredConfigurationKeys.has(`perl-lsp.${key}`))
      .map((key) => ({
        key,
        value: config.inspect<unknown>(key)?.globalValue,
      }));
    const criticSettingRegistered = registeredConfigurationKeys.has('perl-lsp.critic.enabled');
    let primaryFailure: unknown;
    let activationStop: (() => Promise<void>) | undefined;
    let activationStopped = false;

    try {
      const formattingStartup = formattingStartupConfiguration(workspacePath);
      fs.writeFileSync(workspaceFile, fixtureText, { flag: 'wx' });
      fs.writeFileSync(diagnosticFile, "use warnings;\nprint 'probe';\n", { flag: 'wx' });
      fs.writeFileSync(formattingFile, 'my $x=1;\nour @y;\nstate %z;\n', { flag: 'wx' });
      fs.writeFileSync(workspaceSymbolFile, `sub ${workspaceSymbolName} { 1; }\n`, { flag: 'wx' });
      fs.writeFileSync(codeActionFile, 'use strict;\nuse warnings;\n', { flag: 'wx' });
      if (registeredConfigurationKeys.has('perl-lsp.autoDownload')) {
        await config.update('autoDownload', false, vscode.ConfigurationTarget.Global);
      }
      if (registeredConfigurationKeys.has('perl-lsp.serverPath')) {
        await config.update('serverPath', '', vscode.ConfigurationTarget.Global);
      }
      if (criticSettingRegistered) {
        await config.update('critic.enabled', false, vscode.ConfigurationTarget.Global);
      }

      const activationStarted = performance.now();
      const activation = (await withTimeout(
        'packaged extension activation',
        extension.activate(),
        90_000,
      )) as
        | {
            getLanguageClientStartupMetrics?: () => ReceiptValue;
            getActiveDocumentReadiness?: () => {
              generation: number;
              indexState: string;
              indexReason?: string;
              fullyReady: boolean;
            };
            waitForActiveDocumentReady?: (uri: string, timeoutMs?: number) => Promise<void>;
            stop?: () => Promise<void>;
          }
        | undefined;
      activationStop = activation?.stop?.bind(activation);
      const activationCompleted = performance.now();
      const bundledVersion = await bundledServerVersion(bundledServerPath);
      const readinessBefore = activation?.getActiveDocumentReadiness?.() ?? null;
      const document = await vscode.workspace.openTextDocument(workspaceFile);
      fixtureDocument = document;
      await vscode.window.showTextDocument(document);
      const position = providerPosition(document);

      const generationWait = await waitForActiveDocumentGeneration(
        activation?.getActiveDocumentReadiness,
        typeof readinessBefore?.generation === 'number' ? readinessBefore.generation : undefined,
        30_000,
      );
      const readiness =
        generationWait?.status === 'not_proven'
          ? generationWait
          : await observeActiveDocumentReadiness(
              activation?.waitForActiveDocumentReady,
              document.uri.toString(),
              30_000,
            );
      const readinessWait: ReceiptValue = {
        scope: 'active_document',
        uri: document.uri.toString(),
        ...readiness,
      };
      const readinessReady = readiness.status === 'ready';
      const readinessAfter = activation?.getActiveDocumentReadiness?.() ?? null;
      const readinessReason =
        readinessWait.status === 'ready'
          ? 'active-document readiness resolved before provider requests'
          : `provider requests were withheld: ${String(readinessWait.reason ?? 'readiness unavailable')}`;
      const coexistence = readinessReady
        ? await observeCoexistenceCases(config, registeredConfigurationKeys)
        : {
            clean: { status: 'not_proven', reason: readinessReason },
            detectedConflict: { status: 'not_proven', reason: readinessReason },
          };
      const readyProviders = readinessReady
        ? {
            completion: await expectedCompletion(document),
            hover: await expectedHover(document),
            definition: await expectedDefinition(document),
            references: await expectedReferences(document),
            symbols: await expectedDocumentSymbols(document),
          }
        : {
            completion: readinessDeferredProvider('bundled completion', readinessReason),
            hover: readinessDeferredProvider('bundled hover', readinessReason),
            definition: readinessDeferredProvider('bundled definition', readinessReason),
            references: readinessDeferredProvider('bundled references', readinessReason),
            symbols: readinessDeferredProvider('bundled symbols', readinessReason),
          };

      const editStarted = performance.now();
      const edit = new vscode.WorkspaceEdit();
      edit.insert(document.uri, new vscode.Position(document.lineCount, 0), '# packaged edit\n');
      const editApplied = await vscode.workspace.applyEdit(edit);
      const editedText = document.getText();
      const afterEdit = {
        status: editApplied && editedText.includes('# packaged edit') ? 'ok' : 'error',
        duration_ms: Math.round(performance.now() - editStarted),
        immediate_requery: readinessReady
          ? await providerResult(
              'bundled completion after edit',
              'vscode.executeCompletionItemProvider',
              document.uri,
              position,
            )
          : readinessDeferredProvider('bundled completion after edit', readinessReason),
      };

      const renameStarted = performance.now();
      let rename: ReceiptValue;
      try {
        if (!readinessReady) {
          rename = readinessDeferredProvider('bundled rename/refusal', readinessReason);
        } else {
          const result = (await withTimeout(
            'bundled rename/refusal',
            vscode.commands.executeCommand(
              'vscode.executeDocumentRenameProvider',
              document.uri,
              position,
              'renamed_value',
            ),
            15_000,
          )) as vscode.WorkspaceEdit | undefined;
          const entries = result?.entries() ?? [];
          const safe =
            entries.length === 1 &&
            entries.every(([uri]) => uri.toString() === document.uri.toString());
          rename = {
            status: result ? (safe ? 'offered_not_applied' : 'unsafe_refusal') : 'safe_refusal',
            edit_count: entries.length,
            duration_ms: Math.round(performance.now() - renameStarted),
          };
          if (result && safe) {
            const fixtureEntry = entries[0];
            assert.ok(fixtureEntry, 'rename omitted fixture edits');
            const textEdits = fixtureEntry[1];
            const beforeRename = document.getText();
            assertDailyDriverRenameEdits(beforeRename, textEdits);
            // Apply only the independently checked text edits to this owned fixture.
            // WorkspaceEdit.entries() cannot attest to opaque resource operations.
            const checkedEdit = new vscode.WorkspaceEdit();
            checkedEdit.set(document.uri, textEdits);
            assert.ok(
              await vscode.workspace.applyEdit(checkedEdit),
              'rename text edits were rejected',
            );
            const expected = beforeRename
              .replace('my $value = 42;', 'my $renamed_value = 42;')
              .replace('print $value;', 'print $renamed_value;');
            assert.equal(document.getText(), expected, 'applied rename changed unexpected text');
            const requery = await providerResult(
              'bundled hover after rename',
              'vscode.executeHoverProvider',
              document.uri,
              providerPosition(document, '$renamed_value'),
            );
            assertProviderSucceeded('hover after rename', requery);
            rename = {
              status: 'applied_text_edits_verified',
              edit_count: textEdits.length,
              duration_ms: Math.round(performance.now() - renameStarted),
              immediate_requery: requery,
            };
          }
        }
      } catch (error: unknown) {
        rename = {
          status: 'error',
          duration_ms: Math.round(performance.now() - renameStarted),
          message: error instanceof Error ? error.message : String(error),
        };
      }

      let diagnosticAnswer: ReceiptValue = {
        status: 'not_proven',
        reason: readinessReason,
      };
      if (readinessReady) {
        diagnosticDocument = await vscode.workspace.openTextDocument(diagnosticFile);
        await vscode.window.showTextDocument(diagnosticDocument);
        const diagnosticUri = diagnosticDocument.uri;
        const diagnosticReadiness = await observeActiveDocumentReadiness(
          activation?.waitForActiveDocumentReady,
          diagnosticUri.toString(),
          30_000,
        );
        assert.equal(
          diagnosticReadiness.status,
          'ready',
          `diagnostic document was not ready: ${JSON.stringify(diagnosticReadiness)}`,
        );
        // A pull-diagnostic client may have observed this document before its
        // first parse completed. A real edit after readiness requests a fresh
        // report for the current document version. The wait subscribes before
        // the probe edit and requires a change event, so a cached pre-probe
        // report cannot stand in for the republished probed version.
        const diagnosticVersionAtOpen = diagnosticDocument.version;
        const probeEdit = new vscode.WorkspaceEdit();
        probeEdit.insert(
          diagnosticUri,
          new vscode.Position(diagnosticDocument.lineCount, 0),
          '# probe\n',
        );
        const probeWaitAbort = new AbortController();
        const strictBeforeWait = waitForDiagnostic(
          diagnosticUri,
          (items) => items.some(expectedStrictDiagnostic),
          'diagnostic PL100 with expected code, source, range, and message',
          true,
          probeWaitAbort.signal,
        );
        // Keep a rejection handler attached if the probe edit fails before this wait is awaited.
        void strictBeforeWait.catch(() => undefined);
        let strictBefore: vscode.Diagnostic[];
        try {
          assert.ok(
            await vscode.workspace.applyEdit(probeEdit),
            'diagnostic probe edit was rejected',
          );
          assert.ok(
            diagnosticDocument.version > diagnosticVersionAtOpen,
            'diagnostic probe edit did not advance the document version',
          );
          strictBefore = await strictBeforeWait;
        } finally {
          probeWaitAbort.abort();
        }
        const diagnosticVersionBefore = diagnosticDocument.version;
        const diagnosticWaitAbort = new AbortController();
        const strictClear = waitForDiagnostic(
          diagnosticUri,
          (items) =>
            !items.some((item) => diagnosticCode(item) === 'PL100') &&
            items.some(
              (item) =>
                diagnosticCode(item) === 'PL102' &&
                item.source === 'perl-lsp' &&
                item.message.includes('$fresh_unused'),
            ),
          'diagnostic PL100 clearing and new PL102 for $fresh_unused after edit',
          true,
          diagnosticWaitAbort.signal,
        );
        // Keep a rejection handler attached if the edit fails before this wait is awaited.
        void strictClear.catch(() => undefined);
        let strictAfter: vscode.Diagnostic[];
        try {
          const strictEdit = new vscode.WorkspaceEdit();
          strictEdit.insert(
            diagnosticUri,
            new vscode.Position(0, 0),
            'use strict;\nmy $fresh_unused = 1;\n',
          );
          assert.ok(
            await vscode.workspace.applyEdit(strictEdit),
            `diagnostic edit rejected for ${diagnosticUri}`,
          );
          assert.ok(
            diagnosticDocument.version > diagnosticVersionBefore,
            `diagnostic version did not advance for ${diagnosticUri}`,
          );
          strictAfter = await strictClear;
        } finally {
          diagnosticWaitAbort.abort();
        }
        diagnosticAnswer = {
          status: 'ok',
          subject: diagnosticUri.toString(),
          before_version: diagnosticVersionBefore,
          after_version: diagnosticDocument.version,
          expected_code: 'PL100',
          before: strictBefore.filter(expectedStrictDiagnostic).map((item) => ({
            code: diagnosticCode(item),
            source: item.source,
            message: item.message,
            range: item.range,
          })),
          after_code_count: strictAfter.filter((item) => diagnosticCode(item) === 'PL100').length,
          after_fresh_code_count: strictAfter.filter(
            (item) => diagnosticCode(item) === 'PL102' && item.message.includes('$fresh_unused'),
          ).length,
        };
      }

      const observeSemanticFixture = async (
        file: string,
        label: string,
        observe: (owned: vscode.TextDocument) => Promise<ReceiptValue>,
      ): Promise<ReceiptValue> => {
        if (!readinessReady) return readinessDeferredProvider(label, readinessReason);
        const owned = await vscode.workspace.openTextDocument(file);
        semanticDocuments.push(owned);
        await vscode.window.showTextDocument(owned);
        const ready = await observeActiveDocumentReadiness(
          activation?.waitForActiveDocumentReady,
          owned.uri.toString(),
          30_000,
        );
        if (ready.status !== 'ready')
          return { status: 'not_proven', label, subject: owned.uri.toString(), readiness: ready };
        return await observe(owned);
      };
      const formatting = await observeSemanticFixture(formattingFile, 'formatting', (owned) =>
        expectedFormatting(owned, formattingStartup),
      );
      const workspaceSymbols = await observeSemanticFixture(
        workspaceSymbolFile,
        'workspace_symbols',
        (owned) => expectedWorkspaceSymbols(owned, workspaceSymbolName),
      );
      const codeAction = await observeSemanticFixture(
        codeActionFile,
        'code_action',
        expectedCodeAction,
      );

      const diagnostics = vscode.languages.getDiagnostics(document.uri);
      const metrics = activation?.getLanguageClientStartupMetrics
        ? await waitForStartupMetrics(activation.getLanguageClientStartupMetrics, 30_000)
        : {};
      const finalReadiness = activation?.getActiveDocumentReadiness?.() ?? null;
      const artifactHashes = {
        vsix_sha256: process.env.PERL_LSP_VSIX_SHA256 ?? null,
        bundled_server_sha256: sha256(bundledServerPath),
      };
      const artifactManifest = requireCandidateArtifactManifest(
        artifactHashes.vsix_sha256 ?? undefined,
        artifactHashes.bundled_server_sha256,
      );
      const versionExpectation = observePackagedVersionExpectation(
        extension,
        bundledServerPath,
        artifactHashes.bundled_server_sha256,
        artifactManifest,
      );
      const expectedVersion = versionExpectation.serverVersion;
      const extensionIdentityMatches =
        versionExpectation.extensionId !== null &&
        versionExpectation.extensionVersion !== null &&
        extension.id === versionExpectation.extensionId &&
        extension.packageJSON?.version === versionExpectation.extensionVersion;
      const receipt: ReceiptValue = {
        schema_version: 1,
        outcome: 'completed',
        repository_sha: process.env.PERL_LSP_CURRENT_SOURCE_SHA ?? null,
        artifact_hashes: artifactHashes,
        version_expectation: versionExpectation.receipt,
        server_identity: {
          path: bundledServerPath,
          source: 'packaged_vsix_bundle',
          version: bundledVersion.version ?? null,
          expected_version: expectedVersion,
          version_stdout: bundledVersion.stdout,
          version_stderr: bundledVersion.stderr,
          version_output_truncated: bundledVersion.output_truncated,
          version_probe_termination_confirmed: bundledVersion.termination_confirmed,
          version_match:
            bundledVersion.status === 'ok' && expectedVersion !== null
              ? bundledVersion.version === expectedVersion
              : false,
          activated_version: metrics.server_version ?? null,
          activated_version_match:
            expectedVersion !== null && metrics.server_version === expectedVersion,
          activated_path: metrics.binary_resolution_path ?? null,
          activated_path_match: pathsEquivalent(metrics.binary_resolution_path, bundledServerPath),
          startup_source: metrics.binary_resolution_source ?? null,
        },
        claim_boundary: SOURCE_CLAIM_BOUNDARY,
        startup: metrics,
        vsix_identity: {
          extension_id: extension.id,
          version: extension.packageJSON?.version ?? null,
          expected_extension_id: versionExpectation.extensionId,
          expected_version: versionExpectation.extensionVersion,
          identity_match: extensionIdentityMatches,
          path: extension.extensionPath,
        },
        vscode_version: vscode.version,
        workspaces: [
          { path: workspacePath, mode: 'single-root', trust: vscode.workspace.isTrusted },
        ],
        requests: {
          immediate: readyProviders,
          immediate_phase: readinessReady ? 'after_active_document_readiness' : 'not_proven',
          after_edit: afterEdit,
          formatting,
          workspace_symbols: workspaceSymbols,
          code_action: codeAction,
          rename,
          diagnostic_answer: diagnosticAnswer,
        },
        index_generation: 'not_observable_from_public_extension_api',
        readiness_wait: readinessWait,
        readiness_before: readinessBefore ?? 'not_observable_from_public_extension_api',
        readiness_after: readinessAfter ?? 'not_observable_from_public_extension_api',
        index_readiness: finalReadiness ?? 'not_observable_from_public_extension_api',
        answering_tier: 'bundled_server_provider',
        fallback_or_refusal_reason:
          rename.status === 'safe_refusal' ? 'rename provider returned no edit' : null,
        latency: { activation_ms: Math.round(activationCompleted - activationStarted) },
        false_exact: 'not_scored',
        stale_exact: 'not_scored',
        unsafe_edits: rename.status === 'unsafe_refusal' ? 1 : 0,
        unexplained_empty: 'not_scored',
        known_limitations: [
          'DAP preview is not exercised by this slice.',
          ...(versionExpectation.receipt.source === 'extension_package_same_version_smoke'
            ? [
                'No candidate payload mapping was supplied; version checks cover same-version smoke and do not prove an RC release identity.',
              ]
            : []),
          'The public VS Code API does not expose server index generation or semantic exactness.',
          'Hover and references cover the named scalar and its two occurrences in this fixture only; cross-file references and post-edit/restart freshness are not proven.',
          'Document symbols cover one scalar leaf with its name, kind, source ranges and empty children; nested and package outlines are not proven.',
          'Workspace symbols cover one unique source subroutine and its full range; workspace-wide completeness and answering tier are not proven.',
          formattingStartup?.leg === 'disabled'
            ? 'Formatting covers exactly zero edits on the unchanged unformatted fixture with disabled project TOML checked before activation; the paired default launch remains separate evidence.'
            : 'Formatting covers the complete native-layout golden fixture, application and idempotent requery; engine identity and general formatting coverage require the exact server artifact.',
          'The retained PL002 action covers a single unclosed block, checked text projection and EOF insertion, a separate named-diagnostic freshness edit and requery. Public diagnostics events expose no report version, and WorkspaceEdit.entries exposes no resource operations; the original action as a whole and general code actions are not proven.',
          ...(readinessReady
            ? []
            : [
                'Active-document readiness did not resolve before provider requests; provider claims are not proven.',
              ]),
          'Rename proof applies independently checked text edits only to the two-occurrence fixture; resource operations, cross-file rename, and compiler semantic exactness are not proven.',
          ...(criticSettingRegistered
            ? []
            : [
                'The published artifact does not register perl-lsp.critic.enabled; the journey leaves its published default unchanged.',
              ]),
        ],
        product_blockers: [],
        diagnostics: { count: diagnostics.length, known_answer: diagnosticAnswer },
        coexistence: {
          clean_case: coexistence.clean,
          detected_conflict_case: coexistence.detectedConflict,
        },
        shutdown: 'pending',
      };

      if (activationStop) {
        try {
          await withTimeout('packaged extension shutdown', activationStop(), 30_000);
          activationStopped = true;
          receipt.shutdown = 'stopped';
        } catch (error: unknown) {
          receipt.shutdown = 'timeout';
          receipt.shutdown_error = error instanceof Error ? error.message : String(error);
        }
      } else {
        receipt.shutdown = 'not_observable';
      }

      const providerResults = [
        ['completion', readyProviders.completion],
        ['hover', readyProviders.hover],
        ['definition', readyProviders.definition],
        ['references', readyProviders.references],
        ['symbols', readyProviders.symbols],
        ['completion after edit', afterEdit.immediate_requery],
        ['formatting', formatting],
        ['workspace_symbols', workspaceSymbols],
        ['code_action', codeAction],
        ['rename', rename],
      ] as const;
      const providerFailures = providerResults.filter(
        ([label, result]) =>
          result.status === 'error' ||
          ((label === 'completion' ||
            label === 'hover' ||
            label === 'definition' ||
            label === 'references' ||
            label === 'symbols' ||
            label === 'formatting' ||
            label === 'workspace_symbols' ||
            label === 'code_action') &&
            result.status !== 'ok') ||
          (label === 'rename' &&
            (result.status === 'unsafe_refusal' ||
              (readinessReady && result.status !== 'applied_text_edits_verified'))),
      );
      const lifecycleExpectations: Array<[string, string]> = [
        ['binary_resolution_source', 'bundled'],
        ['binary_resolution_status', 'ok'],
        ['server_start_status', 'ok'],
        ['initialize_status', 'ok'],
      ];
      const lifecycleFailures = lifecycleExpectations
        .filter(([field, expected]) => metrics[field] !== expected)
        .map(([field, expected]) => ({
          label: `lifecycle.${field}`,
          result: {
            expected,
            actual: metrics[field] ?? null,
            metrics,
          },
        }));
      const candidatePayloadBlocker =
        versionExpectation.receipt.status === 'error'
          ? { label: 'candidate_payload_identity', result: versionExpectation.receipt }
          : null;
      const extensionIdentityBlocker =
        candidatePayloadBlocker || extensionIdentityMatches
          ? null
          : {
              label: 'extension_identity',
              result: {
                expected: {
                  id: versionExpectation.extensionId,
                  version: versionExpectation.extensionVersion,
                },
                actual: { id: extension.id, version: extension.packageJSON?.version ?? null },
              },
            };
      const bundledVersionBlocker = candidatePayloadBlocker
        ? null
        : bundledVersion.status === 'error'
          ? {
              label: 'bundled_server_version',
              result: {
                expected: expectedVersion,
                actual: null,
                message: bundledVersion.message,
                stdout: bundledVersion.stdout,
                stderr: bundledVersion.stderr,
                output_truncated: bundledVersion.output_truncated,
                termination_confirmed: bundledVersion.termination_confirmed,
              },
            }
          : expectedVersion === null || bundledVersion.version !== expectedVersion
            ? {
                label: 'bundled_server_version',
                result: {
                  expected: expectedVersion,
                  actual: bundledVersion.version,
                  stdout: bundledVersion.stdout,
                  stderr: bundledVersion.stderr,
                  output_truncated: bundledVersion.output_truncated,
                  termination_confirmed: bundledVersion.termination_confirmed,
                },
              }
            : null;
      const activatedPath = metrics.binary_resolution_path;
      const activatedPathBlocker = pathsEquivalent(activatedPath, bundledServerPath)
        ? null
        : {
            label: 'activated_server_path',
            result: {
              expected: bundledServerPath,
              actual: activatedPath ?? null,
              source: metrics.binary_resolution_source ?? null,
              message: 'initialized server path did not resolve to the packaged bundled binary',
            },
          };
      const activatedVersion = metrics.server_version;
      const activatedVersionBlocker = candidatePayloadBlocker
        ? null
        : expectedVersion === null || !activatedVersion
          ? {
              label: 'activated_server_version',
              result: {
                expected: expectedVersion,
                actual: activatedVersion ?? null,
                message: 'initialized server did not report a comparable semantic version',
              },
            }
          : activatedVersion !== expectedVersion
            ? {
                label: 'activated_server_version',
                result: {
                  expected: expectedVersion,
                  actual: activatedVersion,
                  message:
                    'initialized server version disagrees with the expected release identity',
                },
              }
            : null;
      const coexistenceBlockers = readinessReady
        ? [
            ...(coexistence.clean.status !== 'ok'
              ? [{ label: 'coexistence.clean_case', result: coexistence.clean }]
              : []),
            ...(coexistence.detectedConflict.status !== 'ok'
              ? [
                  {
                    label: 'coexistence.detected_conflict_case',
                    result: coexistence.detectedConflict,
                  },
                ]
              : []),
          ]
        : [];
      const productBlockers = [
        ...(candidatePayloadBlocker ? [candidatePayloadBlocker] : []),
        ...(extensionIdentityBlocker ? [extensionIdentityBlocker] : []),
        ...(bundledVersionBlocker ? [bundledVersionBlocker] : []),
        ...(activatedPathBlocker ? [activatedPathBlocker] : []),
        ...(activatedVersionBlocker ? [activatedVersionBlocker] : []),
        ...lifecycleFailures,
        ...providerFailures.map(([label, result]) => ({ label, result })),
        ...coexistenceBlockers,
      ];
      receipt.outcome = productBlockers.length > 0 ? 'failed' : 'not_proven';
      receipt.product_blockers = productBlockers;

      const sourceReceiptPath = path.join(receiptsDir(), 'packaged_bundle_journey_receipt.json');
      fs.writeFileSync(sourceReceiptPath, JSON.stringify(receipt, null, 2));
      writeVerifiedChildArtifact(receipt, sourceReceiptPath);

      assert.equal(productBlockers.length, 0, JSON.stringify(productBlockers));
      assert.equal(metrics.binary_resolution_source, 'bundled', JSON.stringify(metrics));
      assert.equal(metrics.binary_resolution_status, 'ok', JSON.stringify(metrics));
      assert.equal(metrics.server_start_status, 'ok', JSON.stringify(metrics));
      assert.equal(metrics.initialize_status, 'ok', JSON.stringify(metrics));
      assert.equal(afterEdit.status, 'ok', JSON.stringify(afterEdit));
      for (const [label, result] of providerResults) {
        assertProviderSucceeded(label, result);
      }
      assert.equal(
        readyProviders.completion.status,
        'ok',
        `completion $value for ${document.uri}: ${JSON.stringify(readyProviders.completion)}`,
      );
      assert.equal(
        readyProviders.definition.status,
        'ok',
        `definition $value for ${document.uri}: ${JSON.stringify(readyProviders.definition)}`,
      );
      assert.notEqual(rename.status, 'unsafe_refusal', JSON.stringify(rename));
      if (readinessReady) {
        assert.equal(rename.status, 'applied_text_edits_verified', JSON.stringify(rename));
      }
    } catch (error: unknown) {
      primaryFailure = error;
      throw error;
    } finally {
      const cleanupErrors: unknown[] = [];
      if (activationStop && !activationStopped) {
        try {
          await withTimeout('packaged extension shutdown after failure', activationStop(), 30_000);
        } catch (error: unknown) {
          cleanupErrors.push(error);
        }
      }
      for (const ownedDocument of [...semanticDocuments, diagnosticDocument, fixtureDocument]) {
        if (ownedDocument && !ownedDocument.isClosed) {
          try {
            await vscode.window.showTextDocument(ownedDocument);
            await vscode.commands.executeCommand('workbench.action.revertAndCloseActiveEditor');
          } catch (error: unknown) {
            cleanupErrors.push(error);
          }
        }
      }
      if (fs.existsSync(workspaceFile)) {
        try {
          assert.equal(fs.readFileSync(workspaceFile, 'utf8'), fixtureText);
        } catch (error: unknown) {
          cleanupErrors.push(error);
        }
      }
      for (const ownedFile of [
        workspaceFile,
        diagnosticFile,
        formattingFile,
        workspaceSymbolFile,
        codeActionFile,
      ]) {
        if (!fs.existsSync(ownedFile)) continue;
        try {
          const cleanup = new vscode.WorkspaceEdit();
          cleanup.deleteFile(vscode.Uri.file(ownedFile));
          assert.ok(
            await vscode.workspace.applyEdit(cleanup),
            `fixture deletion was rejected: ${ownedFile}`,
          );
          assert.ok(!fs.existsSync(ownedFile), `owned fixture remains after cleanup: ${ownedFile}`);
        } catch (error: unknown) {
          cleanupErrors.push(error);
        }
      }
      const settingsResults = await Promise.allSettled(
        inspectedSettings.map(({ key, value }) =>
          config.update(key, value, vscode.ConfigurationTarget.Global),
        ),
      );
      for (const result of settingsResults) {
        if (result.status === 'rejected') cleanupErrors.push(result.reason);
      }
      if (cleanupErrors.length > 0) {
        throw new AggregateError(
          primaryFailure === undefined ? cleanupErrors : [primaryFailure, ...cleanupErrors],
          'packaged journey cleanup failed',
        );
      }
    }
  });

  test('starts and cleanly stops the packaged DAP on the host platform', async function () {
    const requireBreakpoint = process.env.PERL_LSP_PACKAGED_DAP_BREAKPOINT === '1';
    if (process.platform !== 'win32' && process.platform !== 'linux') {
      assert.equal(requireBreakpoint, false, 'packaged breakpoint proof requires Linux or Windows');
      this.skip();
      return;
    }
    const workspaceFolder = vscode.workspace.workspaceFolders?.[0];
    assert.ok(workspaceFolder, 'packaged DAP journey requires a workspace folder');
    const extension = vscode.extensions.getExtension('EffortlessMetrics.perl-lsp-rs');
    assert.ok(extension, 'packaged DAP journey requires the installed extension');
    if (!extension.isActive) {
      await withTimeout('packaged DAP extension activation', extension.activate(), 90_000);
    }
    const extensionPath = extension.extensionPath;
    const dapPath = bundledDapPath(extensionPath);
    assert.ok(fs.existsSync(dapPath), `packaged DAP is missing: ${dapPath}`);
    const expectedDapSha256 = sha256(dapPath);
    const builtDapSha256 = process.env.PERL_LSP_DAP_SHA256?.trim();
    const verifiedMember = process.env.PERL_LSP_DAP_VSIX_MEMBER;
    if (requireBreakpoint) {
      assert.ok(verifiedMember, 'packaged breakpoint proof requires a verified VSIX member');
    }
    if (verifiedMember !== undefined) {
      assert.ok(builtDapSha256, 'verified VSIX member requires the built adapter SHA-256');
      const installedMember = path.relative(extensionPath, dapPath).split(path.sep).join('/');
      assert.equal(
        verifiedMember,
        `extension/${installedMember}`,
        'installed DAP differs from verified VSIX member',
      );
    }
    if (process.platform === 'linux') {
      assert.ok(builtDapSha256, 'Linux packaged DAP proof requires the built adapter SHA-256');
    }
    if (builtDapSha256) {
      assert.match(builtDapSha256, /^[0-9a-f]{64}$/i, 'built DAP SHA-256 is invalid');
      assert.equal(expectedDapSha256, builtDapSha256, 'installed DAP differs from built DAP input');
    }
    const dapDirectory = path.dirname(dapPath);
    const beforeProcesses = await scanBundledDapProcessIdentities(dapDirectory);
    const beforeKeys = new Set(
      beforeProcesses.map(
        (entry) =>
          `${entry.pid}:${entry.creationIdentity ?? entry.creationTimeFileTime ?? ''}:${entry.path.toLowerCase()}`,
      ),
    );
    const workspacePath = workspaceFolder.uri.fsPath;
    const runId = randomUUID();
    const program = path.join(workspacePath, `packaged_dap_${runId}.pl`);
    const pidFile = path.join(workspacePath, `packaged_dap_${runId}.pid`);
    const releaseFile = path.join(workspacePath, `packaged_dap_${runId}.release`);
    const environmentFile = path.join(workspacePath, `packaged_dap_${runId}.env`);
    let debuggee: OwnedDebuggee | undefined;
    let breakpointEvidence: ReceiptValue | undefined;
    let sourceBreakpoint: vscode.SourceBreakpoint | undefined;
    const subscriptions: vscode.Disposable[] = [];

    let startedSession: vscode.DebugSession | undefined;
    const responseOrder: string[] = [];
    const requestCommands = new Map<number, string>();
    const successfulStopResponses = new Set<string>();
    let stopRequested = false;
    const protocolTrace: Array<{ direction: string; [key: string]: unknown }> = [];
    let adapterError: string | undefined;
    let unexpectedException: string | undefined;
    let adapterExit: { code?: number; signal?: string } | undefined;
    let primaryFailure: unknown;
    let primaryFailed = false;
    let cleanupFailure: AggregateError | undefined;
    let terminated = false;
    let resolveStarted: ((session: vscode.DebugSession) => void) | undefined;
    let resolveTerminated: (() => void) | undefined;
    let resolveResponses: (() => void) | undefined;
    let resolveExit: ((exit: { code?: number; signal?: string }) => void) | undefined;
    const started = new Promise<vscode.DebugSession>((resolve) => {
      resolveStarted = resolve;
    });
    const termination = new Promise<void>((resolve) => {
      resolveTerminated = resolve;
    });
    const responses = new Promise<void>((resolve) => {
      resolveResponses = resolve;
    });
    const exitEvent = new Promise<{ code?: number; signal?: string }>((resolve) => {
      resolveExit = resolve;
    });
    let resolveFirstStop: (() => void) | undefined;
    const firstStop = new Promise<void>((resolve) => {
      resolveFirstStop = resolve;
    });
    try {
      const { bytes, breakpointLine } = buildPackagedDapFixture();
      fs.writeFileSync(program, bytes, { flag: 'wx' });
      const fixtureSha256 = requireBreakpoint ? sha256(program) : undefined;
      if (requireBreakpoint) {
        sourceBreakpoint = new vscode.SourceBreakpoint(
          new vscode.Location(vscode.Uri.file(program), new vscode.Position(breakpointLine - 1, 0)),
        );
        vscode.debug.addBreakpoints([sourceBreakpoint]);
      }
      subscriptions.push(
        vscode.debug.onDidStartDebugSession((session) => {
          if (
            session.type === 'perl' &&
            session.configuration.program === program &&
            session.configuration.request === 'launch'
          ) {
            startedSession = session;
            resolveStarted?.(session);
          }
        }),
      );
      subscriptions.push(
        vscode.debug.onDidTerminateDebugSession((session) => {
          if (session === startedSession) {
            terminated = true;
            resolveTerminated?.();
          }
        }),
      );
      subscriptions.push(
        vscode.debug.registerDebugAdapterTrackerFactory('perl', {
          createDebugAdapterTracker: (session) => {
            if (
              session.configuration.program !== program ||
              session.configuration.request !== 'launch'
            ) {
              return undefined;
            }
            startedSession = session;
            return {
              onDidSendMessage: (message: unknown) => {
                protocolTrace.push({ direction: 'out', message });
                if (!message || typeof message !== 'object') return;
                const record = message as {
                  type?: unknown;
                  event?: unknown;
                  command?: unknown;
                  success?: unknown;
                  request_seq?: unknown;
                  body?: unknown;
                };
                const body =
                  record.body && typeof record.body === 'object'
                    ? (record.body as { reason?: unknown })
                    : undefined;
                if (record.type === 'event' && record.event === 'stopped') {
                  resolveFirstStop?.();
                  if (body?.reason === 'exception') {
                    unexpectedException = 'DAP stopped event reported reason=exception';
                  }
                }
                if (
                  record.type === 'response' &&
                  record.command === 'exceptionInfo' &&
                  record.success === true
                ) {
                  unexpectedException = 'DAP exceptionInfo response was successful';
                }
                if (record.type !== 'response' || record.success !== true) return;
                if (
                  record.command === 'initialize' ||
                  record.command === 'launch' ||
                  record.command === 'terminate' ||
                  record.command === 'disconnect'
                ) {
                  if (
                    typeof record.request_seq !== 'number' ||
                    requestCommands.get(record.request_seq) !== record.command
                  ) {
                    adapterError = 'DAP response did not match its live request';
                    resolveResponses?.();
                    return;
                  }
                  if (record.command === 'initialize' || record.command === 'launch') {
                    responseOrder.push(record.command);
                    if (responseOrder.length >= 2) resolveResponses?.();
                  } else if (stopRequested) {
                    successfulStopResponses.add(record.command);
                  }
                }
              },
              onError: (error: Error) => {
                protocolTrace.push({ direction: 'error', message: error.message });
                // VS Code 1.125's extension-host transport reports the
                // expected stream close as a generic "read error".  It is
                // harmless only after this session's disconnect response has
                // been correlated; every earlier or different error remains
                // a failure.  The adapter exit is checked below before this
                // marker can affect the journey verdict.
                if (error.message === 'read error' && successfulStopResponses.has('disconnect')) {
                  return;
                }
                adapterError = error.message;
              },
              onExit: (code: number | undefined, signal: string | undefined) => {
                adapterExit = {
                  ...(code === undefined ? {} : { code }),
                  ...(signal === undefined ? {} : { signal }),
                };
                protocolTrace.push({ direction: 'exit', ...adapterExit });
                resolveExit?.(adapterExit);
              },
              onWillReceiveMessage: (message: unknown) => {
                protocolTrace.push({ direction: 'in', message });
                if (message && typeof message === 'object') {
                  const request = message as { type?: unknown; seq?: unknown; command?: unknown };
                  if (
                    request.type === 'request' &&
                    typeof request.seq === 'number' &&
                    typeof request.command === 'string'
                  ) {
                    requestCommands.set(request.seq, request.command);
                  }
                }
              },
            };
          },
        }),
      );
      const startResult = await withTimeout(
        'packaged DAP startDebugging',
        vscode.debug.startDebugging(workspaceFolder, {
          type: 'perl',
          request: 'launch',
          name: 'Packaged DAP startup',
          program,
          args: [pidFile, releaseFile, environmentFile],
          env:
            process.platform === 'win32'
              ? { PERL_RL: 'Perl', perldb_opts: 'CommandSet=580 ReadLine=1' }
              : { PERL_RL: 'Perl', PERLDB_OPTS: 'CommandSet=580 ReadLine=0' },
          cwd: workspacePath,
          stopOnEntry: false,
        }),
        60_000,
      );
      assert.equal(startResult, true, 'VS Code did not start the packaged DAP session');
      const session = await withTimeout('packaged DAP session start', started, 60_000);
      const matchingProcess = await waitForNewPackagedDap(dapDirectory, beforeKeys, dapPath);
      assert.ok(
        matchingProcess.creationIdentity ?? matchingProcess.creationTimeFileTime,
        'packaged DAP process identity is required',
      );
      assert.equal(
        sha256(matchingProcess.path),
        expectedDapSha256,
        'running DAP hash differs from package',
      );
      await withTimeout('packaged DAP initialize/launch', responses, 30_000);
      assert.deepEqual(responseOrder.slice(0, 2), ['initialize', 'launch']);
      assert.equal(
        unexpectedException,
        undefined,
        unexpectedException ?? 'packaged DAP reported no unexpected exception',
      );
      if (requireBreakpoint) {
        await withTimeout('packaged DAP first source breakpoint stop', firstStop, 30_000);
        // The fixture writes its PID before the expected stop. Preserve the
        // live creation identity before an untrusted stop/frame can fail.
        // An entry stop before the marker must still fail as an entry stop.
        try {
          debuggee = await observePublishedDebuggee(pidFile, observeDebuggee);
        } catch (error) {
          protocolTrace.push({ direction: 'instrument', message: String(error) });
        }
        const hit = requirePackagedBreakpointStop(protocolTrace, program, breakpointLine);
        debuggee ??= await waitForDebuggee(pidFile);
        const stack: { stackFrames?: Array<{ source?: { path?: string }; line?: number }> } =
          await withTimeout(
            'packaged DAP stopped thread stack',
            session.customRequest('stackTrace', { threadId: hit.thread_id, levels: 1 }),
            30_000,
          );
        const frame = stack.stackFrames?.[0];
        assert.ok(
          pathsEquivalent(frame?.source?.path, program),
          'breakpoint top frame has the wrong source',
        );
        assert.equal(frame?.line, breakpointLine, 'breakpoint top frame has the wrong line');
        assert.equal(
          sha256(program),
          fixtureSha256,
          'breakpoint fixture bytes changed during launch',
        );
        breakpointEvidence = {
          ...hit,
          source: program,
          line: breakpointLine,
          fixture_sha256: fixtureSha256,
        };
      }
      debuggee ??= await waitForDebuggee(pidFile);
      const childEnvironment = fs.readFileSync(environmentFile, 'utf8');
      assert.match(childEnvironment, /^PERL_RL=Perl$/m);
      if (process.platform === 'win32') {
        assert.match(childEnvironment, /^PERLDB_OPTS=CommandSet=580 ReadLine=1 ReadLine=0$/m);
      } else {
        assert.match(childEnvironment, /^PERLDB_OPTS=CommandSet=580 ReadLine=0$/m);
      }
      stopRequested = true;
      await withTimeout('packaged DAP stopDebugging', vscode.debug.stopDebugging(session), 30_000);
      await withTimeout('packaged DAP termination event', termination, 30_000);
      assert.equal(adapterError, undefined, adapterError ?? 'packaged DAP adapter error');
      const observedExit = await withTimeout('packaged DAP adapter exit', exitEvent, 30_000);
      adapterExit = observedExit;
      assert.equal(
        unexpectedException,
        undefined,
        unexpectedException ?? 'packaged DAP reported no unexpected exception',
      );
      assert.equal(adapterError, undefined, adapterError ?? 'packaged DAP adapter error');
      assert.ok(
        successfulStopResponses.has('disconnect'),
        'ordinary Stop did not complete a correlated disconnect',
      );
      const adapterExitCode = observedExit.code;
      assert.equal(
        adapterExitCode,
        0,
        `packaged DAP exit was not clean: ${JSON.stringify(adapterExit)}`,
      );
      assert.equal(
        adapterExit.signal,
        undefined,
        `packaged DAP was signaled: ${JSON.stringify(adapterExit)}`,
      );
      assert.equal(terminated, true);
      await waitForDebuggeeExit(debuggee);
      assert.equal(
        fs.readFileSync(pidFile, 'utf8').trim(),
        String(debuggee.pid),
        'debuggee completed through its safety deadline instead of Stop',
      );
      const terminalEvents = protocolTrace.filter((entry) => {
        const message = entry.message as { type?: string; event?: string } | undefined;
        return (
          entry.direction === 'out' && message?.type === 'event' && message.event === 'terminated'
        );
      });
      assert.equal(terminalEvents.length, 1, 'expected one terminal event');
      const remainingProcesses = await scanBundledDapProcessIdentities(dapDirectory);
      assert.equal(
        remainingProcesses.filter(
          (process) =>
            !beforeKeys.has(
              `${process.pid}:${process.creationIdentity ?? process.creationTimeFileTime ?? ''}:${process.path.toLowerCase()}`,
            ),
        ).length,
        0,
        `packaged DAP process leaked: ${JSON.stringify(remainingProcesses)}`,
      );
    } catch (error) {
      protocolTrace.push({ direction: 'failure', message: String(error) });
      primaryFailed = true;
      primaryFailure = error;
    } finally {
      const cleanupErrors: unknown[] = [];
      // A failed/late control can have written the unique marker before the
      // normal acquisition point. Probe before releasing the fixture or
      // requesting Stop. Never replace an identity we already captured.
      if (requireBreakpoint && !debuggee && startedSession) {
        try {
          debuggee = await observePublishedDebuggee(pidFile, observeDebuggee);
        } catch (error) {
          cleanupErrors.push(error);
        }
      }
      if (fs.existsSync(program)) {
        try {
          fs.writeFileSync(releaseFile, 'release', { flag: 'wx' });
        } catch (error) {
          cleanupErrors.push(error);
        }
      }
      if (startedSession && !terminated) {
        await withTimeout(
          'packaged DAP failure cleanup',
          vscode.debug.stopDebugging(startedSession),
          30_000,
        ).catch((error: unknown) => cleanupErrors.push(error));
        await withTimeout('packaged DAP failure termination', termination, 30_000).catch(
          (error: unknown) => cleanupErrors.push(error),
        );
      }
      if (debuggee)
        await waitForDebuggeeExit(debuggee).catch((error: unknown) => cleanupErrors.push(error));
      for (const subscription of subscriptions) {
        try {
          subscription.dispose();
        } catch (error) {
          cleanupErrors.push(error);
        }
      }
      if (sourceBreakpoint) {
        try {
          vscode.debug.removeBreakpoints([sourceBreakpoint]);
        } catch (error) {
          cleanupErrors.push(error);
        }
      }
      for (const file of [program, pidFile, releaseFile, environmentFile]) {
        try {
          fs.rmSync(file, { force: true });
        } catch (error) {
          cleanupErrors.push(error);
        }
      }
      protocolTrace.push({ direction: 'cleanup', errors: cleanupErrors.map(String) });
      try {
        fs.mkdirSync(receiptsDir(), { recursive: true });
        fs.writeFileSync(
          path.join(receiptsDir(), 'packaged_dap_protocol_trace.json'),
          JSON.stringify(protocolTrace, null, 2),
        );
      } catch (error) {
        cleanupErrors.push(error);
      }
      if (cleanupErrors.length) {
        cleanupFailure = new AggregateError(cleanupErrors, 'packaged DAP cleanup failed');
      }
    }
    if (primaryFailed) {
      if (cleanupFailure) {
        throw new AggregateError(
          [primaryFailure, ...cleanupFailure.errors],
          'packaged DAP journey and cleanup failed',
        );
      }
      throw primaryFailure;
    }
    if (cleanupFailure) throw cleanupFailure;
    assert.ok(startedSession && adapterExit && debuggee);
    recordPackagedDapEvidence(
      extensionPath,
      dapPath,
      startedSession,
      adapterExit,
      debuggee,
      breakpointEvidence,
    );
  });
});
