//! Exact-process document lifecycle proof.
//!
//! The tests use Cargo's exact candidate and observe current-generation parse
//! publication through semantic tokens, whose live path requires
//! `DocumentState::current_parsed()`. They also cover document symbols, pull
//! diagnostics, close ownership, stale-version rejection, and settled
//! close/reopen state reset. They do not hold an old parse in flight across a
//! close/reopen boundary; deterministic parse-worker barrier tests own that ABA
//! race. They also do not claim incremental parser reuse; #1374 remains the
//! performance and reuse owner. `cargo xtask e2e-validate` runs this public
//! process target; it is not part of the bounded `lsp_smoke` child set.
#![deny(clippy::map_err_ignore)] // Cohort C0 activation (#12598): census-clean on all targets; new findings move the crate to C1.

#[path = "support/real_process.rs"]
mod real_process;

use anyhow::{Context, Result, bail, ensure};
use perllsp::protocol::schema::{
    Direction, MessageKind, ProtocolSchemaValidator, ProtocolVersion, ValidationContext,
};
use real_process::RealProcessClient;
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, Instant};
use url::Url;

const URI: &str = "file:///document-lifecycle.pl";
const CLOSED_SEMANTIC_TOKENS_MESSAGE: &str = "Document not open: file:///document-lifecycle.pl. textDocument/semanticTokens/full requires the editor to send textDocument/didOpen before requesting tokens; resend after the document is open and synchronized.";

fn timeout() -> Duration {
    Duration::from_secs(10)
}

fn assert_success_response(response: &Value, id: &Value, method: &str) -> Result<Value> {
    ensure!(
        response.get("jsonrpc") == Some(&json!("2.0")),
        "{method} response omitted JSON-RPC 2.0: {response}"
    );
    ensure!(response.get("id") == Some(id), "{method} response ID mismatch: {response}");
    ensure!(response.get("error").is_none(), "{method} returned an error: {response}");
    response
        .get("result")
        .cloned()
        .with_context(|| format!("{method} response omitted result: {response}"))
}

fn request_success(
    client: &mut RealProcessClient,
    id: &str,
    method: &str,
    params: Value,
) -> Result<Value> {
    let id = json!(id);
    let response = client.request(id.clone(), method, params, timeout())?;
    assert_success_response(&response, &id, method)
}

fn initialize(client: &mut RealProcessClient) -> Result<()> {
    initialize_with_root(client, None)
}

fn initialize_with_root(client: &mut RealProcessClient, root_uri: Option<&str>) -> Result<()> {
    let result = request_success(
        client,
        "initialize",
        "initialize",
        json!({
            "processId": null,
            "clientInfo": {
                "name": "perl-lsp-document-lifecycle",
                "version": "1"
            },
            "rootUri": root_uri,
            "workspaceFolders": root_uri.map(|uri| json!([{ "uri": uri, "name": "fixture" }])),
            "capabilities": {
                "general": {
                    "positionEncodings": ["utf-16"]
                },
                "textDocument": {
                    "diagnostic": {
                        "dynamicRegistration": false,
                        "relatedDocumentSupport": true
                    }
                }
            }
        }),
    )?;
    ensure!(
        result.get("capabilities").is_some(),
        "initialize result omitted capabilities: {result}"
    );
    client.notify("initialized", json!({}))
}

fn file_uri(path: &Path) -> Result<String> {
    Url::from_file_path(path)
        .map(|url| url.to_string())
        .map_err(|()| anyhow::anyhow!("could not convert path to file URI: {}", path.display()))
}

fn finish(client: &mut RealProcessClient) -> Result<()> {
    let result = request_success(client, "shutdown", "shutdown", Value::Null)?;
    ensure!(result.is_null(), "shutdown must return null: {result}");
    client.notify("exit", Value::Null)?;
    let status = client.wait_for_exit(timeout())?;
    ensure!(
        status.success(),
        "candidate exited unsuccessfully: {status}; stderr={}",
        client.stderr_tail()
    );
    client.assert_transport_clean()
}

fn did_open(client: &mut RealProcessClient, version: i32, text: &str) -> Result<()> {
    did_open_uri(client, URI, version, text)
}

fn did_open_uri(client: &mut RealProcessClient, uri: &str, version: i32, text: &str) -> Result<()> {
    client.notify(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": version,
                "text": text
            }
        }),
    )
}

fn did_change(client: &mut RealProcessClient, version: i32, text: &str) -> Result<()> {
    did_change_uri(client, URI, version, text)
}

fn did_change_uri(
    client: &mut RealProcessClient,
    uri: &str,
    version: i32,
    text: &str,
) -> Result<()> {
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": {
                "uri": uri,
                "version": version
            },
            "contentChanges": [
                { "text": text }
            ]
        }),
    )
}

fn did_close(client: &mut RealProcessClient) -> Result<()> {
    client.notify(
        "textDocument/didClose",
        json!({
            "textDocument": { "uri": URI }
        }),
    )
}

fn document_symbol_names(client: &mut RealProcessClient, id: &str) -> Result<Vec<String>> {
    let result = request_success(
        client,
        id,
        "textDocument/documentSymbol",
        json!({
            "textDocument": { "uri": URI }
        }),
    )?;
    let mut names = Vec::new();
    collect_symbol_names(&result, &mut names);
    Ok(names)
}

fn collect_symbol_names(value: &Value, names: &mut Vec<String>) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_symbol_names(item, names);
            }
        }
        Value::Object(object) => {
            if let Some(name) = object.get("name").and_then(Value::as_str) {
                names.push(name.to_string());
            }
            if let Some(children) = object.get("children") {
                collect_symbol_names(children, names);
            }
        }
        _ => {}
    }
}

/// Validate the exact client frame sent to the public process, after observing
/// the save's live effect. This is one method/direction row, not an all-frame
/// capture receipt or schema proof for the documentSymbol observation itself.
#[test]
fn did_save_exact_process_payloads_match_authoritative_schema() -> Result<()> {
    let mut client = RealProcessClient::spawn_exact()?;
    initialize(&mut client)?;
    did_open(&mut client, 1, "sub before_save { return 1; }\n")?;
    wait_for_current_parse_tokens(&mut client, "save-open")?;
    ensure!(document_symbol_names(&mut client, "save-before")? == ["before_save"]);

    let mut frames = Vec::new();
    for (index, params, expected_name) in [
        (0, json!({"textDocument": {"uri": URI}}), "before_save"),
        (
            1,
            json!({"textDocument": {"uri": URI}, "text": "sub after_save { return 2; }\n"}),
            "after_save",
        ),
    ] {
        let message =
            RealProcessClient::method_message_for_test(None, "textDocument/didSave", params)?;
        let wire = RealProcessClient::encode_message(&message);
        let captured = RealProcessClient::parse_stdout_frame_for_test(&wire)?
            .context("save frame must round-trip through strict Content-Length parsing")?;
        ensure!(captured == message, "serialized save frame changed payload");
        client.send_raw_bytes(&wire)?;

        let deadline = Instant::now() + timeout();
        let mut attempt = 0;
        loop {
            let names = document_symbol_names(&mut client, &format!("save-{index}-{attempt}"))?;
            if names == [expected_name] {
                break;
            }
            ensure!(Instant::now() < deadline, "save did not expose {expected_name}: {names:?}");
            attempt += 1;
            std::thread::sleep(Duration::from_millis(10));
        }
        client.assert_no_response_pending()?;
        frames.push(captured);
    }

    // Complete the observed production lifecycle even when the schema is
    // missing, so the regression distinguishes schema coverage from support.
    finish(&mut client)?;
    for frame in frames {
        let validated = ProtocolSchemaValidator::default().validate(
            &frame,
            ValidationContext { direction: Direction::ClientToServer, method: None },
        )?;
        ensure!(validated.method == "textDocument/didSave");
        ensure!(validated.direction == Direction::ClientToServer);
        ensure!(validated.kind == MessageKind::Notification);
        ensure!(validated.version == ProtocolVersion::Lsp317);
    }
    Ok(())
}

fn wait_for_current_parse_tokens(
    client: &mut RealProcessClient,
    id_prefix: &str,
) -> Result<Vec<u64>> {
    wait_for_current_parse_tokens_uri(client, URI, id_prefix)
}

fn wait_for_current_parse_tokens_uri(
    client: &mut RealProcessClient,
    uri: &str,
    id_prefix: &str,
) -> Result<Vec<u64>> {
    let deadline = Instant::now() + timeout();
    let mut attempt = 0u32;
    let mut last_result;

    loop {
        let id = format!("{id_prefix}-{attempt}");
        let result = request_success(
            client,
            &id,
            "textDocument/semanticTokens/full",
            json!({
                "textDocument": { "uri": uri }
            }),
        )?;
        let has_live_result = result.get("resultId").and_then(Value::as_str).is_some();
        let data = result.get("data").and_then(Value::as_array).cloned().unwrap_or_default();
        if has_live_result && !data.is_empty() {
            ensure!(data.len() % 5 == 0, "semantic-token data must use five-u32 tuples: {result}");
            return data
                .iter()
                .map(|value| {
                    value.as_u64().with_context(|| {
                        format!("semantic-token data item was not an integer: {result}")
                    })
                })
                .collect();
        }

        last_result = result;
        if Instant::now() >= deadline {
            bail!(
                "current-generation parsed snapshot was not published before timeout; last semantic-token result={last_result}"
            );
        }
        attempt = attempt.saturating_add(1);
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn diagnostic_items(client: &mut RealProcessClient, id: &str) -> Result<Vec<Value>> {
    let result = request_success(
        client,
        id,
        "textDocument/diagnostic",
        json!({
            "textDocument": { "uri": URI },
            "identifier": "perl-lsp",
            "previousResultId": null
        }),
    )?;
    ensure!(
        result.get("kind").and_then(Value::as_str) == Some("full"),
        "pull diagnostics must return a full report: {result}"
    );
    result
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .context("pull diagnostic report omitted items")
}

fn diagnostic_report_uri(
    client: &mut RealProcessClient,
    uri: &str,
    id: &str,
    previous_result_id: Option<&str>,
) -> Result<Value> {
    let mut params = json!({
        "textDocument": { "uri": uri },
        "identifier": "perl-lsp",
    });
    if let Some(previous_result_id) = previous_result_id {
        params["previousResultId"] = json!(previous_result_id);
    }
    request_success(client, id, "textDocument/diagnostic", params)
}

fn diagnostic_fingerprint(item: &Value) -> Result<String> {
    let code = item.get("code").cloned().unwrap_or(Value::Null);
    let range = item.get("range").cloned().unwrap_or(Value::Null);
    let source = item.get("source").cloned().unwrap_or(Value::Null);
    let message = item.get("message").cloned().unwrap_or(Value::Null);
    Ok(format!(
        "{}|{}|{}|{}",
        serde_json::to_string(&code)?,
        serde_json::to_string(&range)?,
        serde_json::to_string(&source)?,
        serde_json::to_string(&message)?
    ))
}

fn diagnostic_fingerprints(items: &[Value]) -> Result<Vec<String>> {
    let mut fingerprints = items.iter().map(diagnostic_fingerprint).collect::<Result<Vec<_>>>()?;
    fingerprints.sort();
    Ok(fingerprints)
}

fn is_parser_diagnostic(item: &Value) -> Result<bool> {
    if item.get("source").and_then(Value::as_str) != Some("perl-lsp") {
        return Ok(false);
    }

    let Some(code) = item.get("code") else {
        return Ok(false);
    };
    let number = match code {
        Value::Number(number) => {
            number.as_u64().context("parser diagnostic numeric code must be an unsigned integer")?
        }
        Value::String(code) => {
            let Some(digits) = code.strip_prefix("PL") else {
                return Ok(false);
            };
            if digits.len() != 3 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return Ok(false);
            }
            digits
                .parse::<u64>()
                .with_context(|| format!("invalid parser diagnostic code {code:?}"))?
        }
        Value::Null => return Ok(false),
        other => bail!("unsupported diagnostic code kind: {other}"),
    };
    Ok((1..=99).contains(&number))
}

fn parser_diagnostic_fingerprints(items: &[Value]) -> Result<Vec<String>> {
    let mut fingerprints = Vec::new();
    for item in items {
        if is_parser_diagnostic(item)? {
            fingerprints.push(diagnostic_fingerprint(item)?);
        }
    }
    fingerprints.sort();
    Ok(fingerprints)
}

#[test]
fn parser_diagnostic_classifier_rejects_policy_codes_and_wrong_sources() -> Result<()> {
    let parser = json!({
        "source": "perl-lsp",
        "code": "PL001",
        "message": "parser",
        "range": null
    });
    ensure!(is_parser_diagnostic(&parser)?);

    for non_parser in [
        json!({"source": "perl-lsp", "code": "PL100"}),
        json!({"source": "perl-lsp", "code": "PL000"}),
        json!({"source": "perl-lsp", "code": "PL01"}),
        json!({"source": "perl-lsp", "code": 100}),
        json!({"source": "perlcritic", "code": "PL001"}),
        json!({"code": "PL001"}),
    ] {
        ensure!(
            !is_parser_diagnostic(&non_parser)?,
            "non-parser diagnostic was accepted: {non_parser}"
        );
    }

    let malformed = json!({"source": "perl-lsp", "code": true});
    ensure!(
        is_parser_diagnostic(&malformed).is_err(),
        "malformed diagnostic code kind was silently accepted"
    );
    Ok(())
}

#[test]
fn qualified_output_call_keeps_clean_diagnostics_through_document_lifecycle() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let module_dir = workspace.path().join("lib/Acme");
    std::fs::create_dir_all(&module_dir)?;
    std::fs::write(
        module_dir.join("Counter.pm"),
        "package Acme::Counter;\nsub next_value { return $_[0] + 1; }\n1;\n",
    )?;
    let script = workspace.path().join("counter.pl");
    // `()` imports nothing. After a plain `use`, `not_a_call` could be an
    // exported sub, so PL109 would not be certain.
    let clean = "use strict;\nuse warnings;\nuse Acme::Counter ();\nmy $value = 41;\nprint Acme::Counter::next_value($value), \"\\n\";\n";
    std::fs::write(&script, clean)?;
    let uri = file_uri(&script)?;
    let root_uri = file_uri(workspace.path())?;
    let mut client = RealProcessClient::spawn_exact()?;
    initialize_with_root(&mut client, Some(&root_uri))?;
    did_open_uri(&mut client, &uri, 1, clean)?;

    for (version, text, expected_bareword) in [
        (1, clean.to_string(), false),
        (2, format!("{clean}my $bad = not_a_call;\n"), true),
        (3, clean.replace("41", "42"), false),
    ] {
        if version > 1 {
            did_change_uri(&mut client, &uri, version, &text)?;
        }
        wait_for_current_parse_tokens_uri(&mut client, &uri, &format!("output-v{version}"))?;
        let report =
            diagnostic_report_uri(&mut client, &uri, &format!("output-diag-v{version}"), None)?;
        let items = report.get("items").and_then(Value::as_array).context("missing diagnostics")?;
        let barewords: Vec<_> =
            items.iter().filter(|item| item.get("code") == Some(&json!("PL109"))).collect();
        ensure!(
            barewords.len() == usize::from(expected_bareword)
                && barewords.iter().all(|item| item
                    .get("message")
                    .and_then(Value::as_str)
                    .is_some_and(|message| message.contains("not_a_call"))),
            "qualified call must not be a bareword, while a genuine bareword stays diagnosed at v{version}: {report}"
        );
    }

    client.notify("textDocument/didClose", json!({"textDocument": {"uri": uri}}))?;
    did_open_uri(&mut client, &uri, 1, clean)?;
    wait_for_current_parse_tokens_uri(&mut client, &uri, "output-reopened")?;
    let report = diagnostic_report_uri(&mut client, &uri, "output-reopened-diag", None)?;
    ensure!(
        report.get("items").and_then(Value::as_array).is_some_and(|items| items
            .iter()
            .all(|item| item.get("code") != Some(&json!("PL109")))),
        "reopening a qualified output call must stay clean: {report}"
    );
    finish(&mut client)
}

// #17082: the same parser dispatch is used by native --check and document
// analysis. Keep a malformed-header edit in the exact-process proof so silence
// cannot be achieved by suppressing parser diagnostics.
#[test]
fn foreach_declaration_list_diagnostics_clear_after_header_repair() -> Result<()> {
    let clean = "use strict;\nuse warnings;\nfor (my @filename = @_) { print $_; }\n";
    let symbolic = "use strict;\nuse warnings;\nforeach (my $x ? 1 : 2) { print $_; }\n";
    let power = "use strict;\nuse warnings;\nfor (my $x ** 2) { print $_; }\n";
    let broken = "use strict;\nuse warnings;\nfor (my $i = 0 $i < 2; ++$i) { print $i; }\n";
    let mut client = RealProcessClient::spawn_exact()?;
    initialize(&mut client)?;
    did_open(&mut client, 1, clean)?;

    for (version, text, expect_parser_error) in [
        (1, clean, false),
        (2, broken, true),
        (3, symbolic, false),
        (4, power, false),
        (5, clean, false),
    ] {
        if version > 1 {
            did_change(&mut client, version, text)?;
        }
        wait_for_current_parse_tokens(&mut client, &format!("foreach-v{version}"))?;
        let items = diagnostic_items(&mut client, &format!("foreach-diag-v{version}"))?;
        let parser_errors = parser_diagnostic_fingerprints(&items)?;
        ensure!(
            parser_errors.is_empty() != expect_parser_error,
            "foreach declaration/header diagnostics wrong at v{version}: {items:?}"
        );
        if expect_parser_error {
            ensure!(
                items.iter().any(|item| item
                    .get("message")
                    .and_then(Value::as_str)
                    .is_some_and(|message| message.contains("Missing ';' after for-loop init"))),
                "malformed separator must retain its specific diagnostic: {items:?}"
            );
        }
    }
    finish(&mut client)
}

#[test]
fn pull_diagnostics_identity_is_bound_to_exact_process_workspace_facts() -> Result<()> {
    let mut client = RealProcessClient::spawn_exact()?;
    let root_uri = file_uri(client.workspace_path())?;
    let fixture_dir = client.workspace_path().join("fixtures space#percent%25");
    std::fs::create_dir_all(&fixture_dir)?;
    let stable_path = fixture_dir.join("stable.pl");
    let changing_path = fixture_dir.join("changing.pl");
    let stable_uri = file_uri(&stable_path)?;
    let changing_uri = file_uri(&changing_path)?;
    let healthy = "package Stable;\nsub stable { return 1; }\n";
    std::fs::write(&stable_path, healthy)?;
    std::fs::write(&changing_path, healthy)?;
    initialize_with_root(&mut client, Some(&root_uri))?;

    did_open_uri(&mut client, &stable_uri, 1, healthy)?;
    did_open_uri(&mut client, &changing_uri, 1, healthy)?;

    let stable_first =
        diagnostic_report_uri(&mut client, &stable_uri, "diagnostics-stable-first", None)?;
    let changing_first =
        diagnostic_report_uri(&mut client, &changing_uri, "diagnostics-changing-first", None)?;
    ensure!(stable_first.get("kind").and_then(Value::as_str) == Some("full"));
    ensure!(changing_first.get("kind").and_then(Value::as_str) == Some("full"));
    let stable_id = stable_first
        .get("resultId")
        .and_then(Value::as_str)
        .context("stable diagnostic report omitted resultId")?
        .to_owned();
    let changing_id = changing_first
        .get("resultId")
        .and_then(Value::as_str)
        .context("changing diagnostic report omitted resultId")?
        .to_owned();
    ensure!(stable_id != changing_id, "different documents need distinct result IDs");

    let stable_unchanged = diagnostic_report_uri(
        &mut client,
        &stable_uri,
        "diagnostics-stable-unchanged",
        Some(&stable_id),
    )?;
    let changing_unchanged = diagnostic_report_uri(
        &mut client,
        &changing_uri,
        "diagnostics-changing-unchanged",
        Some(&changing_id),
    )?;
    ensure!(stable_unchanged.get("kind").and_then(Value::as_str) == Some("unchanged"));
    ensure!(changing_unchanged.get("kind").and_then(Value::as_str) == Some("unchanged"));
    ensure!(stable_unchanged.get("resultId").and_then(Value::as_str) == Some(stable_id.as_str()));
    ensure!(
        changing_unchanged.get("resultId").and_then(Value::as_str) == Some(changing_id.as_str())
    );

    let stable_with_changing_id = diagnostic_report_uri(
        &mut client,
        &stable_uri,
        "diagnostics-stable-swapped",
        Some(&changing_id),
    )?;
    let changing_with_stable_id = diagnostic_report_uri(
        &mut client,
        &changing_uri,
        "diagnostics-changing-swapped",
        Some(&stable_id),
    )?;
    ensure!(stable_with_changing_id.get("kind").and_then(Value::as_str) == Some("full"));
    ensure!(changing_with_stable_id.get("kind").and_then(Value::as_str) == Some("full"));
    ensure!(
        stable_with_changing_id.get("resultId").and_then(Value::as_str) == Some(stable_id.as_str())
    );
    ensure!(
        changing_with_stable_id.get("resultId").and_then(Value::as_str)
            == Some(changing_id.as_str())
    );

    did_change_uri(&mut client, &changing_uri, 2, "package Stable;\nsub broken {\n")?;
    let _ = wait_for_current_parse_tokens_uri(
        &mut client,
        &changing_uri,
        "diagnostic-facts-after-edit",
    )?;
    let stable_after_edit = diagnostic_report_uri(
        &mut client,
        &stable_uri,
        "diagnostics-stable-after-edit",
        Some(&stable_id),
    )?;
    let changing_after_edit = diagnostic_report_uri(
        &mut client,
        &changing_uri,
        "diagnostics-changing-after-edit",
        Some(&changing_id),
    )?;
    ensure!(stable_after_edit.get("kind").and_then(Value::as_str) == Some("full"));
    let stable_after_edit_id = stable_after_edit
        .get("resultId")
        .and_then(Value::as_str)
        .context("stable post-edit diagnostic report omitted resultId")?;
    ensure!(stable_after_edit_id != stable_id);
    let stable_items = stable_after_edit
        .get("items")
        .and_then(Value::as_array)
        .context("stable post-edit report omitted items")?;
    for item in stable_items {
        ensure!(!is_parser_diagnostic(item)?, "stable source gained a parser diagnostic: {item}");
    }

    ensure!(changing_after_edit.get("kind").and_then(Value::as_str) == Some("full"));
    let changing_after_edit_id = changing_after_edit
        .get("resultId")
        .and_then(Value::as_str)
        .context("changing post-edit diagnostic report omitted resultId")?;
    ensure!(changing_after_edit_id != changing_id);
    let changing_items = changing_after_edit
        .get("items")
        .and_then(Value::as_array)
        .context("edited source report omitted items")?;
    let mut has_parser_diagnostic = false;
    for item in changing_items {
        if is_parser_diagnostic(item)? {
            has_parser_diagnostic = true;
            break;
        }
    }
    ensure!(
        has_parser_diagnostic,
        "edited source must publish a parser diagnostic: {changing_after_edit}"
    );

    finish(&mut client)
}

#[test]
fn increasing_change_publishes_current_parse_and_stale_change_is_ignored() -> Result<()> {
    let mut client = RealProcessClient::spawn_exact()?;
    initialize(&mut client)?;

    did_open(&mut client, 1, "package Initial;\nsub initial_symbol { return 1; }\n")?;
    let initial_tokens = wait_for_current_parse_tokens(&mut client, "tokens-v1")?;
    ensure!(!initial_tokens.is_empty(), "version 1 current parse produced no semantic tokens");
    let initial_names = document_symbol_names(&mut client, "symbols-v1")?;
    ensure!(
        initial_names.iter().any(|name| name.contains("initial_symbol")),
        "version 1 symbol was not visible: {initial_names:?}"
    );

    did_change(
        &mut client,
        2,
        "package Current;\nsub current_symbol { return 2; }\nsub broken {\n",
    )?;
    let current_tokens = wait_for_current_parse_tokens(&mut client, "tokens-v2")?;
    let current_names = document_symbol_names(&mut client, "symbols-v2")?;
    ensure!(
        current_names.iter().any(|name| name.contains("current_symbol")),
        "version 2 symbol was not published: {current_names:?}"
    );
    ensure!(
        !current_names.iter().any(|name| name.contains("initial_symbol")),
        "version 1 symbol survived version 2 publication: {current_names:?}"
    );
    let current_diagnostics = diagnostic_items(&mut client, "diagnostics-v2")?;
    let current_parser_fingerprints = parser_diagnostic_fingerprints(&current_diagnostics)?;
    ensure!(
        !current_parser_fingerprints.is_empty(),
        "broken version 2 source must produce parser diagnostics: {current_diagnostics:?}"
    );
    let current_fingerprints = diagnostic_fingerprints(&current_diagnostics)?;

    did_change(&mut client, 1, "package Stale;\nsub stale_symbol { return 3; }\n")?;
    let after_stale_tokens = wait_for_current_parse_tokens(&mut client, "tokens-after-stale")?;
    ensure!(
        after_stale_tokens == current_tokens,
        "stale change altered current-generation semantic tokens"
    );
    let after_stale_names = document_symbol_names(&mut client, "symbols-after-stale")?;
    ensure!(
        after_stale_names.iter().any(|name| name.contains("current_symbol")),
        "stale change displaced the current symbol generation: {after_stale_names:?}"
    );
    ensure!(
        !after_stale_names.iter().any(|name| name.contains("stale_symbol")),
        "stale version 1 change became authoritative: {after_stale_names:?}"
    );
    let after_stale_diagnostics = diagnostic_items(&mut client, "diagnostics-after-stale")?;
    let after_stale_parser_fingerprints = parser_diagnostic_fingerprints(&after_stale_diagnostics)?;
    ensure!(
        after_stale_parser_fingerprints == current_parser_fingerprints,
        "stale change altered current-generation parser diagnostics: before={current_parser_fingerprints:?} after={after_stale_parser_fingerprints:?}"
    );
    let after_stale_fingerprints = diagnostic_fingerprints(&after_stale_diagnostics)?;
    ensure!(
        after_stale_fingerprints == current_fingerprints,
        "stale clean text changed current diagnostics: before={current_fingerprints:?} after={after_stale_fingerprints:?}"
    );

    finish(&mut client)
}

#[test]
fn malformed_mixed_did_change_preserves_predecessor_and_recovers() -> Result<()> {
    let mut client = RealProcessClient::spawn_exact()?;
    initialize(&mut client)?;

    did_open(
        &mut client,
        1,
        "package Admission;
sub predecessor_symbol { return 1; }
",
    )?;
    let _predecessor_tokens = wait_for_current_parse_tokens(&mut client, "tokens-admission-v1")?;
    let predecessor_names = document_symbol_names(&mut client, "symbols-admission-v1")?;
    ensure!(
        predecessor_names.iter().any(|name| name.contains("predecessor_symbol")),
        "predecessor symbol was not visible: {predecessor_names:?}"
    );

    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": URI, "version": 2 },
            "contentChanges": [
                { "text": "package Admission;\nsub rejected_symbol { return 2; }\n" },
                { "text": 7 }
            ]
        }),
    )?;
    // The v0.18 full-document envelope fails closed on a violating batch:
    // last-good text is not mutated, but predecessor facts stop being current
    // answers, and the observed client version is recorded so the recovery
    // replacement must advance the version timeline.
    let after_malformed_tokens = request_success(
        &mut client,
        "tokens-admission-malformed",
        "textDocument/semanticTokens/full",
        json!({
            "textDocument": { "uri": URI }
        }),
    )?;
    ensure!(
        after_malformed_tokens.get("resultId").is_none(),
        "desynchronized semantic tokens must not carry a live resultId: {after_malformed_tokens}"
    );
    ensure!(
        after_malformed_tokens.get("data").and_then(Value::as_array).is_some_and(Vec::is_empty),
        "desynchronized semantic tokens must fail closed with empty data: {after_malformed_tokens}"
    );
    let after_malformed_names = document_symbol_names(&mut client, "symbols-admission-malformed")?;
    ensure!(
        after_malformed_names.is_empty(),
        "desynchronized document symbols must fail closed: {after_malformed_names:?}"
    );

    did_change(&mut client, 3, "package Admission;\nsub recovery_symbol { return 3; }\n")?;
    let _recovery_tokens = wait_for_current_parse_tokens(&mut client, "tokens-admission-recovery")?;
    let recovery_names = document_symbol_names(&mut client, "symbols-admission-recovery")?;
    ensure!(
        recovery_names.iter().any(|name| name.contains("recovery_symbol")),
        "advanced-version recovery symbol was not published: {recovery_names:?}"
    );
    ensure!(
        !recovery_names.iter().any(|name| name.contains("predecessor_symbol")),
        "predecessor symbol survived valid recovery: {recovery_names:?}"
    );
    ensure!(
        !recovery_names.iter().any(|name| name.contains("rejected_symbol")),
        "rejected symbol survived valid recovery: {recovery_names:?}"
    );

    finish(&mut client)
}

#[test]
fn close_after_settled_parse_removes_authority_and_reopen_starts_fresh() -> Result<()> {
    let mut client = RealProcessClient::spawn_exact()?;
    initialize(&mut client)?;

    did_open(&mut client, 7, "package BeforeClose;\nsub before_close { return 1; }\n")?;
    let _clean_tokens = wait_for_current_parse_tokens(&mut client, "tokens-clean")?;

    did_change(
        &mut client,
        8,
        "package BeforeClose;\nsub before_close { return 1; }\nsub broken {\n",
    )?;
    let _before_close_tokens = wait_for_current_parse_tokens(&mut client, "tokens-before-close")?;
    let before_close = document_symbol_names(&mut client, "symbols-before-close")?;
    ensure!(
        before_close.iter().any(|name| name.contains("before_close")),
        "pre-close symbol was not visible: {before_close:?}"
    );
    let before_close_diagnostics = diagnostic_items(&mut client, "diagnostics-before-close")?;
    let before_close_parser_fingerprints =
        parser_diagnostic_fingerprints(&before_close_diagnostics)?;
    ensure!(
        !before_close_parser_fingerprints.is_empty(),
        "broken pre-close source must produce parser diagnostics: {before_close_diagnostics:?}"
    );

    // Version 8 has deliberately settled before close. This exact-process
    // slice proves ownership removal and fresh reopen state, not the separate
    // worker-level ABA case where an old parse is held in flight across reopen.
    did_close(&mut client)?;
    let closed_id = json!("tokens-after-close");
    let closed = client.request(
        closed_id.clone(),
        "textDocument/semanticTokens/full",
        json!({
            "textDocument": { "uri": URI }
        }),
        timeout(),
    )?;
    ensure!(
        closed.get("jsonrpc") == Some(&json!("2.0")),
        "closed-document response omitted JSON-RPC 2.0: {closed}"
    );
    ensure!(closed.get("id") == Some(&closed_id), "closed-document ID mismatch: {closed}");
    ensure!(
        closed.pointer("/error/code") == Some(&json!(-32600)),
        "closed semantic-token request must return InvalidRequest: {closed}"
    );
    ensure!(
        closed.pointer("/error/message").and_then(Value::as_str)
            == Some(CLOSED_SEMANTIC_TOKENS_MESSAGE),
        "closed semantic-token error message drifted: {closed}"
    );

    did_open(&mut client, 1, "package Reopened;\nsub reopened_symbol { return 4; }\n")?;
    let _reopened_tokens = wait_for_current_parse_tokens(&mut client, "tokens-reopened")?;
    let reopened = document_symbol_names(&mut client, "symbols-reopened")?;
    ensure!(
        reopened.iter().any(|name| name.contains("reopened_symbol")),
        "reopened document did not publish fresh symbols: {reopened:?}"
    );
    ensure!(
        !reopened.iter().any(|name| name.contains("before_close")),
        "reopened document inherited a symbol from the closed generation: {reopened:?}"
    );
    let reopened_diagnostics = diagnostic_items(&mut client, "diagnostics-reopened")?;
    let reopened_fingerprints = diagnostic_fingerprints(&reopened_diagnostics)?;
    for stale_fingerprint in &before_close_parser_fingerprints {
        ensure!(
            !reopened_fingerprints.contains(stale_fingerprint),
            "reopened document retained a closed-generation parser diagnostic: {stale_fingerprint}"
        );
    }
    finish(&mut client)
}
