use crate::runtime::LspServer;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::io::Cursor;
use std::sync::Arc;

const MODULE_URI: &str = "file:///workspace/lib/Real/Nav.pm";
const MAIN_URI: &str = "file:///workspace/main.pl";

const MODULE: &str = r#"package Real::Nav;
use strict;
use warnings;
use Exporter 'import';

our @EXPORT_OK = qw(target);

sub target {
    return 1;
}

sub caller {
    target();
    return Real::Nav::target();
}

1;
"#;

const MAIN: &str = r#"use strict;
use warnings;
use lib 'lib';
use Real::Nav qw(target);

my $first = target();
my $second = Real::Nav::target();
"#;

const LIVE_REFS_URI: &str = "file:///workspace/lib/Live/Refs.pm";

const LIVE_REFS: &str = r#"package Live::Refs;
use strict;
use warnings;

sub target {
    return 1;
}

sub caller {
    target();
    Live::Refs::target();
}

1;
"#;

fn create_server() -> LspServer {
    let output =
        Arc::new(Mutex::new(Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>));
    LspServer::with_output(output)
}

fn open_document(
    server: &LspServer,
    uri: &str,
    text: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    server.test_handle_did_open(Some(json!({
        "textDocument": {
            "uri": uri,
            "text": text,
            "languageId": "perl",
            "version": 1
        }
    })))?;
    Ok(())
}

fn open_navigation_workspace(server: &LspServer) -> Result<(), Box<dyn std::error::Error>> {
    open_document(server, MODULE_URI, MODULE)?;
    open_document(server, MAIN_URI, MAIN)?;
    Ok(())
}

fn open_live_references_workspace(server: &LspServer) -> Result<(), Box<dyn std::error::Error>> {
    open_document(server, LIVE_REFS_URI, LIVE_REFS)?;
    Ok(())
}

fn explain_provider_decision(
    server: &LspServer,
    provider: &str,
) -> Result<Value, Box<dyn std::error::Error>> {
    let response = server
        .handle_execute_command(Some(json!({
            "command": "perl.explainProviderDecision",
            "arguments": [{
                "provider": provider
            }]
        })))?
        .ok_or("missing explain-provider-decision response")?;
    Ok(response)
}

fn position_of(text: &str, needle: &str) -> Result<(u32, u32), Box<dyn std::error::Error>> {
    for (line_idx, line) in text.lines().enumerate() {
        if let Some(character) = line.find(needle) {
            let line = u32::try_from(line_idx)?;
            let character = u32::try_from(character)?;
            return Ok((line, character));
        }
    }

    Err(format!("needle `{needle}` not found").into())
}

fn location_count(value: Option<&Value>) -> usize {
    match value {
        Some(Value::Array(items)) => items.len(),
        Some(Value::Object(obj)) if obj.contains_key("uri") || obj.contains_key("targetUri") => 1,
        _ => 0,
    }
}

fn runtime_proof_receipt<'a>(
    receipt: &'a Value,
    receipt_key: &str,
    expected_producer: &str,
) -> Result<&'a Value, Box<dyn std::error::Error>> {
    let value = receipt.get(receipt_key).ok_or_else(|| format!("missing {receipt_key}"))?;
    if value.is_null() {
        return Err(format!(
            "expected {expected_producer} receipt, got runtime receipt: {receipt}"
        )
        .into());
    }
    if receipt_key == "source_backed_receipt" {
        assert!(
            receipt.get("compiler_receipt").is_none(),
            "source-backed runtime receipt must not carry a nominal compiler_receipt key: {receipt}"
        );
    }
    Ok(value)
}

fn source_backed_runtime_receipt(receipt: &Value) -> Result<&Value, Box<dyn std::error::Error>> {
    runtime_proof_receipt(receipt, "source_backed_receipt", "semantic source-backed")
}

fn receipt_notes(receipt: &Value) -> Result<Vec<&str>, Box<dyn std::error::Error>> {
    let notes = receipt.get("notes").and_then(Value::as_array).ok_or("missing notes")?;
    Ok(notes.iter().filter_map(Value::as_str).collect())
}

fn trace_count(receipt: &Value) -> Result<usize, Box<dyn std::error::Error>> {
    let traces = receipt
        .get("fact_source_traces")
        .and_then(Value::as_array)
        .ok_or("missing fact_source_traces")?;
    Ok(traces.len())
}

fn assert_trace_only_definition_receipt(receipt: &serde_json::Map<String, Value>) {
    assert_eq!(receipt.get("reason").and_then(Value::as_str), Some("live_provider_result"));
    assert_eq!(receipt.get("fact_source").and_then(Value::as_str), Some("navigation_provider"));
    assert_eq!(
        receipt.get("source_backed_state").and_then(Value::as_str),
        Some("not_proven_by_provider_trace")
    );
    assert_eq!(receipt.get("fallback_state").and_then(Value::as_str), Some("live_provider"));
    assert_eq!(
        receipt.get("trace_only_no_live_behavior_change").and_then(Value::as_bool),
        Some(true)
    );
}

fn assert_trace_only_source_backed_references_receipt(receipt: &serde_json::Map<String, Value>) {
    assert_eq!(receipt.get("reason").and_then(Value::as_str), Some("live_provider_result"));
    assert_eq!(receipt.get("fact_source").and_then(Value::as_str), Some("semantic_fact"));
    assert_eq!(
        receipt.get("source_backed_state").and_then(Value::as_str),
        Some("semantic_source_backed_ast_index")
    );
    assert_eq!(receipt.get("fallback_state").and_then(Value::as_str), Some("live_provider"));
    assert_eq!(receipt.get("source_backed").and_then(Value::as_bool), Some(true));
    assert_eq!(receipt.get("confidence").and_then(Value::as_str), Some("high"));
    assert_eq!(
        receipt.get("trace_only_no_live_behavior_change").and_then(Value::as_bool),
        Some(true)
    );
}

#[test]
fn navigation_provider_decision_replays_definition_and_references_traces()
-> Result<(), Box<dyn std::error::Error>> {
    let server = create_server();
    open_navigation_workspace(&server)?;

    let (definition_line, definition_character) = position_of(MAIN, "target()")?;
    let definition_params = json!({
        "textDocument": {"uri": MAIN_URI},
        "position": {"line": definition_line, "character": definition_character}
    });
    let definition_result = server.test_handle_definition(Some(definition_params))?;
    let definition_explanation = explain_provider_decision(&server, "goto_definition")?;
    let definition_receipt = definition_explanation
        .get("request_receipt")
        .and_then(Value::as_object)
        .ok_or("missing persisted goto-definition request receipt")?;

    assert_eq!(
        definition_receipt.get("provider_action").and_then(Value::as_str),
        Some("textDocument/definition")
    );
    assert_eq!(
        definition_receipt.get("result_count").and_then(Value::as_u64),
        Some(u64::try_from(location_count(definition_result.as_ref()))?)
    );
    assert_trace_only_definition_receipt(definition_receipt);
    assert_eq!(
        definition_receipt.get("claim_boundary").and_then(Value::as_str),
        Some("records existing navigation response only; no broader live navigation cutover")
    );
    let semantic_shadow_receipt = definition_receipt
        .get("semantic_shadow_receipt")
        .and_then(Value::as_object)
        .ok_or("missing persisted definition semantic shadow receipt")?;
    assert_eq!(
        semantic_shadow_receipt.get("query").and_then(Value::as_str),
        Some("find_definition")
    );
    assert_eq!(
        semantic_shadow_receipt
            .get("input")
            .and_then(|input| input.get("symbol"))
            .and_then(Value::as_str),
        Some("target")
    );
    assert!(
        semantic_shadow_receipt
            .get("new_result")
            .and_then(|result| result.get("match_count"))
            .and_then(Value::as_u64)
            .is_some_and(|count| count > 0),
        "definition semantic shadow receipt must contain semantic candidates"
    );
    let fact_source_traces = semantic_shadow_receipt
        .get("fact_source_traces")
        .and_then(Value::as_array)
        .ok_or("definition semantic shadow receipt must preserve fact-source traces")?;
    assert!(!fact_source_traces.is_empty());
    assert!(
        fact_source_traces.iter().all(|trace| {
            trace.get("surface").and_then(Value::as_str) == Some("Definition")
                && trace.get("anchor_id").and_then(Value::as_u64).is_some()
        }),
        "definition fact-source traces must identify definition anchors"
    );
    let trace_anchor_ids: Vec<u64> = fact_source_traces
        .iter()
        .filter_map(|trace| trace.get("anchor_id").and_then(Value::as_u64))
        .collect();
    let candidate_identities = semantic_shadow_receipt
        .get("new_result")
        .and_then(|result| result.get("identities"))
        .and_then(Value::as_array)
        .ok_or("definition semantic shadow receipt must preserve candidate identities")?;
    assert!(
        !trace_anchor_ids.is_empty(),
        "definition fact-source traces must carry resolvable target anchors"
    );
    // The semantic candidate identity must live in the same space as the legacy
    // identity. While the two paths used disjoint namespaces, no definition
    // comparison could ever report agreement and every agreeing request was
    // recorded as a false mismatch (#7556).
    let legacy_identities = semantic_shadow_receipt
        .get("old_result")
        .and_then(|result| result.get("identities"))
        .and_then(Value::as_array)
        .ok_or("definition semantic shadow receipt must preserve legacy identities")?;
    assert!(
        !legacy_identities.is_empty(),
        "the legacy path must resolve this fixture's declaration"
    );
    assert!(
        candidate_identities.iter().all(|identity| {
            identity.as_str().is_some_and(|identity| identity.starts_with("file:///"))
        }),
        "definition candidate identities must be source-backed locations: {candidate_identities:?}"
    );
    assert_eq!(
        candidate_identities, legacy_identities,
        "both paths resolve the same declaration here, so their identities must be comparable \
         and equal"
    );
    assert_eq!(
        semantic_shadow_receipt.get("verdict").and_then(Value::as_str),
        Some("same"),
        "an agreeing definition comparison must record `same`, not a false mismatch"
    );

    let (references_line, references_character) = position_of(MAIN, "target()")?;
    let references_params = json!({
        "textDocument": {"uri": MAIN_URI},
        "position": {"line": references_line, "character": references_character},
        "context": {"includeDeclaration": false}
    });
    let references_result = server.test_handle_references(Some(references_params))?;
    let references_explanation = explain_provider_decision(&server, "references")?;
    let references_receipt = references_explanation
        .get("request_receipt")
        .and_then(Value::as_object)
        .ok_or("missing persisted references request receipt")?;

    assert_eq!(
        references_receipt.get("provider_action").and_then(Value::as_str),
        Some("textDocument/references")
    );
    assert_eq!(references_receipt.get("include_declaration").and_then(Value::as_bool), Some(false));
    assert_eq!(
        references_receipt.get("result_count").and_then(Value::as_u64),
        Some(u64::try_from(location_count(references_result.as_ref()))?)
    );
    assert_trace_only_source_backed_references_receipt(references_receipt);
    // The test server creates a real IndexCoordinator that indexes opened documents, so the
    // LIVE_REFS fixture (a bare `target()` call-site in a known package) is resolved by
    // live_source_backed_reference_locations — reaching the SemanticSourceBacked tier.
    // source_backed and confidence are therefore tier-accurate values, not fixed sentinel values.
    // Assert here (not in the shared helper) because these values are tier-dependent.
    assert_eq!(
        references_receipt.get("source_backed").and_then(Value::as_bool),
        Some(true),
        "references receipt must be source_backed when the SemanticSourceBacked tier answers"
    );
    assert_eq!(
        references_receipt.get("confidence").and_then(Value::as_str),
        Some("high"),
        "references receipt confidence must be \"high\" when source_backed"
    );
    assert_eq!(
        references_receipt.get("claim_boundary").and_then(Value::as_str),
        Some("records existing references response only; no broader live references cutover")
    );

    Ok(())
}

fn explained_message(
    server: &LspServer,
    provider: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    Ok(explain_provider_decision(server, provider)?
        .get("user_message")
        .and_then(Value::as_str)
        .ok_or("missing user_message")?
        .to_string())
}

/// One question asked during and after indexing, and one that has an answer,
/// must not read the same (#17126, #14446).
#[test]
fn definition_explanation_separates_indexing_empty_exact_and_failed()
-> Result<(), Box<dyn std::error::Error>> {
    let server = create_server();
    open_navigation_workspace(&server)?;
    let missing_uri = "file:///workspace/missing.pl";
    open_document(&server, missing_uri, "use strict;\nprint missing_helper(1);\n")?;
    let missing = json!({
        "textDocument": {"uri": missing_uri},
        "position": {"line": 1, "character": 8}
    });
    let (line, character) = position_of(MAIN, "target()")?;
    let present = json!({
        "textDocument": {"uri": MAIN_URI},
        "position": {"line": line, "character": character}
    });

    let set_indexing = |value| {
        server.indexing_in_progress.store(value, std::sync::atomic::Ordering::Release);
    };
    set_indexing(true);
    let during = server.test_handle_definition(Some(missing.clone()))?;
    set_indexing(false);
    assert_eq!(location_count(during.as_ref()), 0);
    let not_ready = explained_message(&server, "goto_definition")?;
    assert!(not_ready.contains("workspace index is not complete"), "{not_ready}");
    assert!(not_ready.contains("freshness: unknown"), "{not_ready}");

    let after = server.test_handle_definition(Some(missing.clone()))?;
    assert_eq!(location_count(after.as_ref()), 0);
    let empty = explained_message(&server, "goto_definition")?;
    assert!(empty.starts_with("Goto definition found no result.\n"), "{empty}");
    assert!(empty.contains("freshness: fresh"), "{empty}");

    let found = server.test_handle_definition(Some(present))?;
    assert_eq!(location_count(found.as_ref()), 1);
    let answered = explained_message(&server, "goto_definition")?;
    assert!(answered.starts_with("Goto definition answered with 1 result.\n"), "{answered}");

    let mut outdated = missing;
    outdated["textDocument"]["version"] = json!(0);
    assert!(server.test_handle_definition(Some(outdated)).is_err());
    let failed = explained_message(&server, "goto_definition")?;
    assert!(failed.starts_with("Goto definition failed"), "{failed}");

    for message in [&not_ready, &empty, &answered, &failed] {
        assert!(!message.contains("high"), "no state here proved high confidence: {message}");
    }
    Ok(())
}

#[test]
fn rename_explanation_reports_an_invalid_new_name() -> Result<(), Box<dyn std::error::Error>> {
    let server = create_server();
    open_navigation_workspace(&server)?;
    let (line, character) = position_of(MAIN, "$first")?;
    let rename = |new_name: &str| {
        server.test_handle_rename(Some(json!({
            "textDocument": {"uri": MAIN_URI},
            "position": {"line": line, "character": character + 1},
            "newName": new_name
        })))
    };
    rename("renamed")?;
    let renamed = explained_message(&server, "rename")?;
    assert!(renamed.starts_with("Rename answered with "), "{renamed}");

    assert!(rename("1 bad").is_err());
    let refused = explained_message(&server, "rename")?;
    assert!(refused.contains("The new name is not valid."), "{refused}");
    assert!(refused.contains("Invalid identifier: 1 bad"), "{refused}");
    Ok(())
}

/// A rename that was refused or found nothing must explain itself, not repeat
/// the edits of the rename before it.
#[test]
fn rename_explanation_never_repeats_the_previous_rename() -> Result<(), Box<dyn std::error::Error>>
{
    let server = create_server();
    let uri = "file:///workspace/refusals.pl";
    let text = "use strict;\nuse Real::Nav;\n# a comment\nmy $value = 1;\nprint $value;\nprint missing_helper(1);\n";
    open_document(&server, uri, text)?;
    let params = |needle: &str| -> Result<Value, Box<dyn std::error::Error>> {
        let (line, character) = position_of(text, needle)?;
        Ok(json!({
            "textDocument": {"uri": uri},
            "position": {"line": line, "character": character + 1},
            "newName": "renamed"
        }))
    };
    let rename_value = || -> Result<(), Box<dyn std::error::Error>> {
        server.test_handle_rename(Some(params("$value")?))?;
        let renamed = explained_message(&server, "rename")?;
        assert!(renamed.starts_with("Rename answered with 2 edits."), "{renamed}");
        Ok(())
    };

    for (needle, expected) in [
        ("Real::Nav", "This symbol cannot be renamed."),
        ("comment", "inside a comment, string, or generated name"),
        ("= 1", "No symbol that can be renamed was found here."),
    ] {
        rename_value()?;
        assert_eq!(server.handle_prepare_rename(Some(params(needle)?))?, Some(Value::Null));
        let refused = explained_message(&server, "rename")?;
        assert!(refused.starts_with("Rename made no edits.\n"), "{needle}: {refused}");
        assert!(refused.contains(expected), "{needle}: {refused}");
    }

    rename_value()?;
    assert_eq!(server.test_handle_rename(Some(params("missing_helper")?))?, Some(Value::Null));
    let nothing = explained_message(&server, "rename")?;
    assert!(nothing.starts_with("Rename made no edits.\n"), "{nothing}");

    rename_value()?;
    assert!(server.test_handle_rename(Some(json!({"textDocument": {"uri": uri}}))).is_err());
    let failed = explained_message(&server, "rename")?;
    assert!(failed.starts_with("Rename failed"), "{failed}");
    Ok(())
}

/// Searching for a symbol before its file is indexed is not "nothing found".
#[test]
fn workspace_symbols_explanation_separates_indexing_from_empty()
-> Result<(), Box<dyn std::error::Error>> {
    let server = create_server();
    open_navigation_workspace(&server)?;
    let search = |query: &str| -> Result<String, Box<dyn std::error::Error>> {
        server.test_handle_workspace_symbols(Some(json!({"query": query})))?;
        explained_message(&server, "workspace_symbols")
    };

    server.indexing_in_progress.store(true, std::sync::atomic::Ordering::Release);
    let not_ready = search("zz_not_indexed_yet")?;
    server.indexing_in_progress.store(false, std::sync::atomic::Ordering::Release);
    assert!(not_ready.contains("workspace index is not complete"), "{not_ready}");
    assert!(not_ready.contains("freshness: unknown"), "{not_ready}");

    let empty = search("zz_not_indexed_yet")?;
    assert!(empty.starts_with("Workspace symbols found no result.\n"), "{empty}");
    assert!(empty.contains("freshness: fresh"), "{empty}");
    assert!(!empty.contains("open document fallback"), "{empty}");
    Ok(())
}

/// One proven token does not prove every token in the file.
#[test]
fn semantic_tokens_explanation_does_not_claim_proof_for_every_token()
-> Result<(), Box<dyn std::error::Error>> {
    let server = create_server();
    open_navigation_workspace(&server)?;
    server.test_handle_semantic_tokens(Some(json!({"textDocument": {"uri": MODULE_URI}})))?;
    let message = explained_message(&server, "semantic_tokens")?;
    assert!(
        message.contains("Only part of the answer is backed by current source facts."),
        "{message}"
    );
    assert!(message.contains("Confidence: not established."), "{message}");
    Ok(())
}

#[test]
fn definition_provider_does_not_persist_shadow_receipt_for_fqn_prefix()
-> Result<(), Box<dyn std::error::Error>> {
    let server = create_server();
    open_navigation_workspace(&server)?;

    let (line, character) = position_of(MAIN, "Real::Nav::target()")?;
    let params = json!({
        "textDocument": {"uri": MAIN_URI},
        "position": {"line": line, "character": character}
    });
    let result = server.test_handle_definition(Some(params))?;
    assert_eq!(location_count(result.as_ref()), 0);

    let explanation = explain_provider_decision(&server, "goto_definition")?;
    let receipt = explanation
        .get("request_receipt")
        .and_then(Value::as_object)
        .ok_or("missing persisted goto-definition request receipt")?;
    assert!(
        receipt.get("semantic_shadow_receipt").is_none(),
        "FQN package-prefix refusal must not persist candidates for the final component"
    );
    Ok(())
}

#[test]
fn navigation_runtime_quality_definition_receipt_compares_live_and_source_backed_paths()
-> Result<(), Box<dyn std::error::Error>> {
    let server = create_server();
    open_navigation_workspace(&server)?;
    let (line, character) = position_of(MAIN, "target()")?;
    let params = json!({
        "textDocument": {"uri": MAIN_URI},
        "position": {"line": line, "character": character}
    });

    let live_result = server.test_handle_definition(Some(params.clone()))?;
    let explanation = explain_provider_decision(&server, "goto_definition")?;
    let request_receipt = explanation
        .get("request_receipt")
        .and_then(Value::as_object)
        .ok_or("missing persisted goto-definition request receipt")?;
    let runtime_receipt = server
        .test_definition_runtime_quality_receipt(Some(params))?
        .ok_or("missing definition runtime receipt")?;
    let source_backed = source_backed_runtime_receipt(&runtime_receipt)?;
    let notes = receipt_notes(source_backed)?;

    assert_eq!(runtime_receipt.get("provider").and_then(Value::as_str), Some("definition"));
    assert_eq!(
        runtime_receipt.get("no_live_behavior_change").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        runtime_receipt.get("live_cutover").and_then(Value::as_str),
        Some("partial_exact_imported")
    );
    assert_eq!(
        runtime_receipt.get("live_provider_count").and_then(Value::as_u64),
        Some(u64::try_from(location_count(live_result.as_ref()))?)
    );
    assert_eq!(runtime_receipt.get("live_provider_result"), live_result.as_ref());
    let first_live_location = live_result
        .as_ref()
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .ok_or("expected live definition location")?;
    assert_eq!(
        first_live_location.get("uri").and_then(Value::as_str),
        Some(MODULE_URI),
        "bare imported target should navigate to exporter source"
    );
    assert_eq!(request_receipt.get("provider").and_then(Value::as_str), Some("goto_definition"));
    assert_eq!(
        request_receipt.get("provider_action").and_then(Value::as_str),
        Some("textDocument/definition")
    );
    assert_eq!(request_receipt.get("decision").and_then(Value::as_str), Some("acted"));
    assert_eq!(request_receipt.get("uri").and_then(Value::as_str), Some(MAIN_URI));
    assert_eq!(request_receipt.get("line").and_then(Value::as_u64), Some(u64::from(line)));
    assert_eq!(
        request_receipt.get("character").and_then(Value::as_u64),
        Some(u64::from(character))
    );
    assert_eq!(
        request_receipt.get("result_count").and_then(Value::as_u64),
        Some(u64::try_from(location_count(live_result.as_ref()))?)
    );
    assert_trace_only_definition_receipt(request_receipt);
    assert_eq!(
        request_receipt.get("claim_boundary").and_then(Value::as_str),
        Some("records existing navigation response only; no broader live navigation cutover")
    );
    assert_eq!(source_backed.get("query").and_then(Value::as_str), Some("find_definition"));
    assert!(
        source_backed
            .get("new_result")
            .and_then(|r| r.get("match_count"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
    );
    assert!(
        trace_count(source_backed)? > 0,
        "semantic source-backed definition receipt must carry fact-source traces"
    );
    assert!(
        notes.iter().any(|note| note.contains("definition runtime proof"))
            && notes.iter().any(|note| note.contains("source_backed_candidates="))
            && notes.iter().any(|note| note.contains("source_backed_result_count="))
            && notes.iter().any(|note| note.contains("live_import_export_candidates=1"))
            && notes.iter().any(|note| note.contains("partial live exact/imported cutover"))
            && notes.iter().all(|note| !note.contains("compiler_fact_candidates="))
            && notes.iter().all(|note| !note.contains("compiler_result_count=")),
        "definition receipt notes must record source-backed runtime proof without compiler producer keys: {notes:?}"
    );

    Ok(())
}

#[test]
fn navigation_runtime_quality_references_receipt_compares_live_and_source_backed_paths()
-> Result<(), Box<dyn std::error::Error>> {
    let server = create_server();
    open_live_references_workspace(&server)?;
    let (line, character) = position_of(LIVE_REFS, "target();")?;
    let params = json!({
        "textDocument": {"uri": LIVE_REFS_URI},
        "position": {"line": line, "character": character},
        "context": {"includeDeclaration": false}
    });

    let live_result = server.test_handle_references(Some(params.clone()))?;
    let explanation = explain_provider_decision(&server, "references")?;
    let request_receipt = explanation
        .get("request_receipt")
        .and_then(Value::as_object)
        .ok_or("missing persisted references request receipt")?;
    let runtime_receipt = server
        .test_references_runtime_quality_receipt(Some(params))?
        .ok_or("missing references runtime receipt")?;
    let source_backed = source_backed_runtime_receipt(&runtime_receipt)?;
    let notes = receipt_notes(source_backed)?;

    assert_eq!(runtime_receipt.get("provider").and_then(Value::as_str), Some("references"));
    assert_eq!(
        runtime_receipt.get("no_live_behavior_change").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        runtime_receipt.get("live_cutover").and_then(Value::as_str),
        Some("partial_exact_imported")
    );
    assert_eq!(
        runtime_receipt.get("live_provider_count").and_then(Value::as_u64),
        Some(u64::try_from(location_count(live_result.as_ref()))?)
    );
    assert_eq!(runtime_receipt.get("live_provider_result"), live_result.as_ref());
    assert_eq!(request_receipt.get("provider").and_then(Value::as_str), Some("references"));
    assert_eq!(
        request_receipt.get("provider_action").and_then(Value::as_str),
        Some("textDocument/references")
    );
    assert_eq!(request_receipt.get("decision").and_then(Value::as_str), Some("acted"));
    assert_eq!(request_receipt.get("include_declaration").and_then(Value::as_bool), Some(false));
    assert_eq!(
        request_receipt.get("result_count").and_then(Value::as_u64),
        Some(u64::try_from(location_count(live_result.as_ref()))?)
    );
    assert_trace_only_source_backed_references_receipt(request_receipt);
    assert_eq!(
        request_receipt.get("claim_boundary").and_then(Value::as_str),
        Some("records existing references response only; no broader live references cutover")
    );
    assert_eq!(source_backed.get("query").and_then(Value::as_str), Some("find_references"));
    assert!(
        source_backed
            .get("new_result")
            .and_then(|r| r.get("match_count"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
    );
    assert!(
        trace_count(source_backed)? > 0,
        "semantic source-backed references receipt must carry fact-source traces"
    );
    assert!(
        notes.iter().any(|note| note.contains("references runtime proof"))
            && notes.iter().any(|note| note.contains("source_backed_candidates="))
            && notes
                .iter()
                .any(|note| note.contains("partial live exact/imported references cutover"))
            && notes.iter().all(|note| !note.contains("compiler_fact_candidates=")),
        "references receipt notes must record source-backed runtime proof without compiler producer keys: {notes:?}"
    );

    Ok(())
}

// ── includeDeclaration=true tests (#2673) ──

/// Prove that the source-backed tier is used — not the workspace-index
/// fallback — when `includeDeclaration=true` (the VS Code editor default).
///
/// Before #2673 the source-backed path bailed early with `return None` when
/// `include_declaration==true`, causing every such request to fall through to
/// the lower-fidelity workspace-index tier.
#[test]
fn references_source_backed_tier_used_when_include_declaration_true()
-> Result<(), Box<dyn std::error::Error>> {
    let server = create_server();
    open_live_references_workspace(&server)?;
    let (line, character) = position_of(LIVE_REFS, "target();")?;

    // `includeDeclaration: true` is the VS Code default.
    let params = json!({
        "textDocument": {"uri": LIVE_REFS_URI},
        "position": {"line": line, "character": character},
        "context": {"includeDeclaration": true}
    });

    let live_result = server.test_handle_references(Some(params.clone()))?;
    let runtime_receipt = server
        .test_references_runtime_quality_receipt(Some(params))?
        .ok_or("missing references runtime receipt")?;
    let source_backed = source_backed_runtime_receipt(&runtime_receipt)?;
    let notes = receipt_notes(source_backed)?;

    // The live source-backed tier must have served this request.
    assert_eq!(
        runtime_receipt.get("no_live_behavior_change").and_then(Value::as_bool),
        Some(false),
        "includeDeclaration=true must not fall through to legacy path"
    );
    assert_eq!(
        runtime_receipt.get("live_cutover").and_then(Value::as_str),
        Some("partial_exact_imported"),
        "live_cutover must be set — source-backed tier is active"
    );
    assert_eq!(
        source_backed.get("query").and_then(Value::as_str),
        Some("find_references"),
        "includeDeclaration=true source-backed receipt must name the semantic find_references producer"
    );
    assert!(
        location_count(live_result.as_ref()) >= 1,
        "expected at least one location from source-backed tier with includeDeclaration=true"
    );
    assert!(
        trace_count(source_backed)? > 0,
        "semantic source-backed receipt must carry fact-source traces"
    );
    assert!(
        notes.iter().any(|note| note.contains("references runtime proof"))
            && notes.iter().any(|note| note.contains("includeDeclaration=true")),
        "receipt notes must record includeDeclaration=true cutover: {notes:?}"
    );

    Ok(())
}

/// Prove that the result with `includeDeclaration=true` contains strictly more
/// locations than the same request with `includeDeclaration=false`.
///
/// Specifically the declaration site must be present in the `true` result and
/// must not inflate the `false` result.
#[test]
fn references_include_declaration_true_adds_declaration_to_source_backed_result()
-> Result<(), Box<dyn std::error::Error>> {
    let server = create_server();
    open_live_references_workspace(&server)?;
    let (line, character) = position_of(LIVE_REFS, "target();")?;

    let base_params = json!({
        "textDocument": {"uri": LIVE_REFS_URI},
        "position": {"line": line, "character": character}
    });

    let refs_without_decl = server.test_handle_references(Some(json!({
        "textDocument": {"uri": LIVE_REFS_URI},
        "position": {"line": line, "character": character},
        "context": {"includeDeclaration": false}
    })))?;

    let refs_with_decl = server.test_handle_references(Some(json!({
        "textDocument": {"uri": LIVE_REFS_URI},
        "position": {"line": line, "character": character},
        "context": {"includeDeclaration": true}
    })))?;

    let _ = base_params; // used to share the position

    let count_without = location_count(refs_without_decl.as_ref());
    let count_with = location_count(refs_with_decl.as_ref());

    assert!(
        count_with > count_without,
        "includeDeclaration=true ({count_with} locs) must return more locations than false ({count_without} locs)"
    );

    // The `false` result must not contain the definition line (line 4 in
    // LIVE_REFS — `sub target {`).  The `true` result must contain it.
    let decl_line: u64 = {
        let (idx, _) = LIVE_REFS
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains("sub target"))
            .ok_or("sub target not found in LIVE_REFS")?;
        u64::try_from(idx)?
    };

    let contains_decl = |result: &Option<Value>| {
        result
            .as_ref()
            .and_then(Value::as_array)
            .map(|locs| {
                locs.iter().any(|loc| {
                    loc.pointer("/range/start/line").and_then(Value::as_u64) == Some(decl_line)
                })
            })
            .unwrap_or(false)
    };

    assert!(
        contains_decl(&refs_with_decl),
        "includeDeclaration=true result must contain the definition line ({decl_line})"
    );
    assert!(
        !contains_decl(&refs_without_decl),
        "includeDeclaration=false result must NOT contain the definition line ({decl_line})"
    );

    Ok(())
}

#[test]
fn definition_runtime_quality_receipt_missing_params_rejects_nominal_compiler_key()
-> Result<(), Box<dyn std::error::Error>> {
    let server = create_server();
    let runtime_receipt = server
        .test_definition_runtime_quality_receipt(None)?
        .ok_or("missing definition runtime receipt")?;

    assert!(
        runtime_receipt.get("compiler_receipt").is_none(),
        "unavailable definition proof must not emit a nominal compiler_receipt key: {runtime_receipt}"
    );
    assert!(
        runtime_receipt.get("source_backed_receipt").is_some_and(Value::is_null),
        "unavailable definition proof must still name the source-backed receipt key: {runtime_receipt}"
    );
    Ok(())
}

#[test]
fn references_runtime_quality_receipt_missing_params_rejects_nominal_compiler_key()
-> Result<(), Box<dyn std::error::Error>> {
    let server = create_server();
    let runtime_receipt = server
        .test_references_runtime_quality_receipt(None)?
        .ok_or("missing references runtime receipt")?;

    assert!(
        runtime_receipt.get("compiler_receipt").is_none(),
        "unavailable references proof must not emit a nominal compiler_receipt key: {runtime_receipt}"
    );
    assert!(
        runtime_receipt.get("source_backed_receipt").is_some_and(Value::is_null),
        "unavailable references proof must still name the source-backed receipt key: {runtime_receipt}"
    );
    Ok(())
}

/// Completion items without compiler facts are not partly proven.
#[test]
fn completion_explanation_claims_no_proof_when_none_was_recorded()
-> Result<(), Box<dyn std::error::Error>> {
    let server = create_server();
    let uri = "file:///workspace/complete.pl";
    open_document(&server, uri, "use strict;\npri\n")?;
    server.test_handle_completion(Some(json!({
        "textDocument": {"uri": uri},
        "position": {"line": 1, "character": 3}
    })))?;
    let explanation = explain_provider_decision(&server, "completion")?;
    assert_eq!(explanation["request_receipt"]["compiler_fact_item_count"], 0, "{explanation}");
    let message = explained_message(&server, "completion")?;
    assert!(message.starts_with("Completion answered with "), "{message}");
    assert!(message.contains("No proof was recorded that this answer is exact."), "{message}");
    assert!(message.contains("Confidence: not established."), "{message}");
    Ok(())
}
