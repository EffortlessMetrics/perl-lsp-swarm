//! Native request-boundary oracles for the packaged editor observers (#17126).
//!
//! These use owned, bounded workspace roots and the real JSON-RPC dispatcher.
//! They corroborate the fixture answers; they do not execute a VSIX or VS Code.

mod support;

use perl_parser_core::Parser;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use support::lsp_harness::{LspHarness, TempWorkspace};
use support::test_helpers::apply_text_edits;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const FORMAT_SOURCE: &str = "my $x=1;\nour @y;\nstate %z;\n";
const FORMAT_EXPECTED: &str = "my $x = 1;\nour @y;\nstate %z;\n";
const BROKEN_SOURCE: &str = "sub broken {\n";
const FIXED_SOURCE: &str = "sub broken {\n\n}";
const FRESHNESS_PREFIX: &str = "use strict;\nmy $packaged_action_after = 1;\n";

fn initialize(workspace: &TempWorkspace) -> Result<LspHarness, String> {
    assert!(
        std::env::var_os("LSP_TEST_FALLBACKS").is_none(),
        "request-boundary oracles require production dispatch without test-only fallbacks"
    );
    let mut harness = LspHarness::new_without_initialize();
    let initialized = harness.initialize_with_root_and_init_options(
        &workspace.root_uri,
        Some(json!({
            "textDocument": {
                "publishDiagnostics": { "versionSupport": true },
                "codeAction": { "codeActionLiteralSupport": {
                    "codeActionKind": { "valueSet": ["quickfix"] }
                } }
            }
        })),
        json!({ "perl": {
            "critic": { "enabled": false },
            "formatting": { "enabled": true, "engine": "native" }
        } }),
    )?;
    assert!(initialized.get("capabilities").is_some(), "initialization failed: {initialized}");
    Ok(harness)
}

fn diagnostic_code(diagnostic: &Value) -> Option<&str> {
    diagnostic.get("code").and_then(Value::as_str)
}

fn diagnostics_for_version(
    harness: &mut LspHarness,
    uri: &str,
    version: i32,
    accepts: impl Fn(&[Value]) -> bool,
) -> Result<Vec<Value>, String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!("missing accepted diagnostics for {uri} version {version}"));
        }
        let report = harness
            .wait_for_notification("textDocument/publishDiagnostics", remaining)
            .map_err(|error| format!("diagnostics for {uri} version {version}: {error}"))?;
        if report.get("uri").and_then(Value::as_str) != Some(uri)
            || report.get("version").and_then(Value::as_i64) != Some(i64::from(version))
        {
            continue;
        }
        let diagnostics = report
            .get("diagnostics")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("diagnostic report lacks an array: {report}"))?;
        if accepts(diagnostics) {
            return Ok(diagnostics.clone());
        }
    }
}

fn code_actions(
    harness: &mut LspHarness,
    uri: &str,
    source: &str,
    diagnostics: &[Value],
) -> Result<Vec<Value>, String> {
    let line = source.matches('\n').count();
    let character = source.rsplit('\n').next().map_or(0, |text| text.encode_utf16().count());
    let answer = harness.request(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": uri },
            "range": { "start": { "line": 0, "character": 0 },
                       "end": { "line": line, "character": character } },
            "context": { "diagnostics": diagnostics, "only": ["quickfix"], "triggerKind": 1 }
        }),
    )?;
    answer
        .as_array()
        .cloned()
        .ok_or_else(|| format!("code action result is not an array: {answer}"))
}

#[test]
fn packaged_formatting_fixture_has_exact_applied_bytes_and_empty_requery() -> TestResult {
    // Declare the workspace before the harness so it also outlives error unwinds.
    let workspace = TempWorkspace::new()?;
    workspace.write("formatting.pl", FORMAT_SOURCE)?;
    let mut harness = initialize(&workspace)?;
    let uri = workspace.uri("formatting.pl");
    harness.open(&uri, FORMAT_SOURCE)?;
    let params = json!({ "textDocument": { "uri": uri },
                         "options": { "tabSize": 4, "insertSpaces": true } });
    let response = harness.request("textDocument/formatting", params.clone())?;
    let edits = response.as_array().ok_or("formatting result must be an array")?;
    assert!(!edits.is_empty(), "unformatted fixture must receive an edit");
    let applied = apply_text_edits(FORMAT_SOURCE, edits);
    assert_eq!(applied, FORMAT_EXPECTED, "formatting changed unexpected bytes");
    harness.change_full(&uri, 2, &applied)?;
    let requery = harness.request("textDocument/formatting", params)?;
    assert_eq!(requery, json!([]), "formatted source must be idempotent");
    Ok(())
}

#[test]
fn packaged_formatting_startup_toml_pair_uses_identical_unformatted_bytes() -> TestResult {
    assert!(std::env::var_os("LSP_TEST_FALLBACKS").is_none());
    // Each iteration owns a new workspace and a new server. Configuration is
    // on disk before initialize; no didChangeConfiguration or feature suppression.
    for disabled in [false, true] {
        let workspace = TempWorkspace::new()?;
        workspace.write("formatting.pl", FORMAT_SOURCE)?;
        if disabled {
            workspace.write(".perl-lsp.toml", "[formatting]\nenabled = false\n")?;
        }
        let mut harness = LspHarness::new_without_initialize();
        let initialized = harness.initialize_with_root_and_init_options(
            &workspace.root_uri,
            None,
            json!({ "perl": { "critic": { "enabled": false } } }),
        )?;
        assert_eq!(
            initialized["capabilities"]["documentFormattingProvider"],
            json!(true),
            "startup policy must preserve the advertised formatting provider"
        );
        let uri = workspace.uri("formatting.pl");
        harness.open(&uri, FORMAT_SOURCE)?;
        let response = harness.request(
            "textDocument/formatting",
            json!({ "textDocument": { "uri": uri },
                    "options": { "tabSize": 4, "insertSpaces": true } }),
        )?;
        let edits = response.as_array().ok_or("startup formatting result must be an array")?;
        if disabled {
            assert_eq!(response, json!([]), "startup-disabled formatting must return zero edits");
            assert_eq!(apply_text_edits(FORMAT_SOURCE, edits), FORMAT_SOURCE);
        } else {
            assert!(!edits.is_empty(), "default formatting must edit the unformatted fixture");
            assert_eq!(apply_text_edits(FORMAT_SOURCE, edits), FORMAT_EXPECTED);
        }
    }
    Ok(())
}

#[test]
fn packaged_workspace_symbol_has_exact_name_kind_uri_and_full_span() -> TestResult {
    let query = "packaged_workspace_probe_0123456789abcdef0123456789abcdef";
    let source = format!("sub {query} {{ 1; }}\n");
    let workspace = TempWorkspace::new()?;
    workspace.write("workspace_symbol.pl", &source)?;
    let mut harness = initialize(&workspace)?;
    let uri = workspace.uri("workspace_symbol.pl");
    harness.open(&uri, &source)?;
    harness.wait_for_symbol(query, Some(&uri), Duration::from_secs(3))?;
    let answer = harness.request("workspace/symbol", json!({ "query": query }))?;
    let symbols = answer.as_array().ok_or("workspace symbol result must be an array")?;
    assert_eq!(symbols.len(), 1, "unique fixture query must have one result: {answer}");
    let symbol = &symbols[0];
    assert_eq!(symbol["name"], query);
    assert_eq!(symbol["kind"], 12, "wire Function kind converts to VS Code kind 11");
    assert_eq!(symbol["location"]["uri"], uri);
    assert_eq!(
        symbol["location"]["range"],
        json!({ "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": source.len() - 1 } })
    );
    let absent = harness.request("workspace/symbol", json!({ "query": "zzzzzzzzzzzzzzzz" }))?;
    assert_eq!(absent, json!([]), "unrelated query must remain empty");
    Ok(())
}

#[test]
fn packaged_pl002_action_applies_exactly_and_requeries_current_diagnostics() -> TestResult {
    let seed = "use strict;\nuse warnings;\n";
    let workspace = TempWorkspace::new()?;
    workspace.write("code_action.pl", seed)?;
    let mut harness = initialize(&workspace)?;
    let uri = workspace.uri("code_action.pl");
    harness.open(&uri, seed)?;
    harness.change_full(&uri, 2, BROKEN_SOURCE)?;
    let before = diagnostics_for_version(&mut harness, &uri, 2, |items| {
        items.iter().any(|item| diagnostic_code(item) == Some("PL002"))
    })?;
    let parse_error = before
        .iter()
        .find(|item| diagnostic_code(item) == Some("PL002"))
        .ok_or("PL002 diagnostic disappeared")?;
    assert_eq!(parse_error["source"], "perl-lsp");
    let message = parse_error["message"].as_str().ok_or("PL002 message missing")?;
    assert!(message.contains("Unclosed") && message.contains("`{`"), "{message}");
    let actions = code_actions(&mut harness, &uri, BROKEN_SOURCE, &before)?;
    let fixes: Vec<&Value> =
        actions.iter().filter(|action| action["title"] == "Add closing brace").collect();
    assert_eq!(fixes.len(), 1, "expected one closing-brace action: {actions:?}");
    let fix = fixes[0];
    assert_eq!(fix["kind"], "quickfix");
    assert!(fix.get("command").is_none() && fix.get("disabled").is_none());
    let associated = fix["diagnostics"].as_array().ok_or("action diagnostics missing")?;
    assert!(associated.iter().any(|item| {
        diagnostic_code(item) == Some("PL002")
            && item["source"] == "perl-lsp"
            && item["range"] == parse_error["range"]
    }));
    let wire_edit = fix.get("edit").and_then(Value::as_object).ok_or("workspace edit missing")?;
    assert!(
        !wire_edit.contains_key("documentChanges") && !wire_edit.contains_key("changeAnnotations"),
        "this known quickfix must have only unannotated changes: {wire_edit:?}"
    );
    let changes =
        wire_edit.get("changes").and_then(Value::as_object).ok_or("text changes missing")?;
    assert_eq!(changes.len(), 1, "action must only edit its owned fixture");
    let edits = changes.get(&uri).and_then(Value::as_array).ok_or("fixture edit missing")?;
    assert_eq!(
        edits,
        &vec![json!({ "range": { "start": { "line": 1, "character": 0 },
                                  "end": { "line": 1, "character": 0 } },
                      "newText": "\n}" })]
    );
    let applied = apply_text_edits(BROKEN_SOURCE, edits);
    assert_eq!(applied, FIXED_SOURCE);
    let mut parser = Parser::new(&applied);
    assert!(parser.parse().is_ok() && parser.errors().is_empty(), "fixed text must parse cleanly");
    harness.change_full(&uri, 3, &applied)?;
    let requery_source = format!("{FRESHNESS_PREFIX}{applied}");
    harness.change_full(&uri, 4, &requery_source)?;
    let after = diagnostics_for_version(&mut harness, &uri, 4, |items| {
        !items.iter().any(|item| matches!(diagnostic_code(item), Some("PL002" | "PL100")))
            && items.iter().any(|item| {
                diagnostic_code(item) == Some("PL102")
                    && item["source"] == "perl-lsp"
                    && item["message"]
                        .as_str()
                        .is_some_and(|message| message.contains("$packaged_action_after"))
            })
    })?;
    let remaining = code_actions(&mut harness, &uri, &requery_source, &after)?;
    assert!(
        remaining.iter().all(|action| {
            action["title"] != "Add closing brace"
                && action["diagnostics"].as_array().is_none_or(|items| {
                    items.iter().all(|item| diagnostic_code(item) != Some("PL002"))
                })
        }),
        "stale PL002 action survived the edit: {remaining:?}"
    );
    Ok(())
}
