//! Generation counter race prevention tests
//!
//! Verifies that rapid sequential `textDocument/didChange` notifications
//! do not corrupt document state. The generation counter in `DocumentState`
//! ensures stale parse results are discarded when a newer change arrives
//! while the server is still processing an earlier version.

use serde_json::json;
use std::time::Instant;

mod common;
use common::{initialize_lsp, send_notification, send_request, start_lsp_server};

// A read admitted during a burst can legitimately be cancelled as stale.
// Wait once for the final generation, without serializing the edits.
fn await_generation(
    server: &common::LspServer,
    uri: &str,
    expected: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = Instant::now() + common::adaptive_timeout();
    let mut last = None;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let Some(ready) = common::read_notification_for_uri(
            server,
            "perl-lsp/active-document-ready",
            uri,
            remaining,
        ) else {
            break;
        };
        last = ready.pointer("/params/generation").and_then(serde_json::Value::as_u64);
        if last == Some(expected) {
            return Ok(());
        }
    }
    Err(format!("expected {uri} ready at generation {expected}, last observed {last:?}").into())
}

/// Send rapid sequential didChange notifications and verify the server
/// resolves to the latest version without errors.
#[test]
fn test_rapid_did_change_resolves_to_latest() -> Result<(), Box<dyn std::error::Error>> {
    let server = start_lsp_server();
    initialize_lsp(&server);

    let uri = "file:///gen_counter.pl";

    // Open document with initial content
    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": "my $x = 1;\n"
                }
            }
        }),
    );

    // Send rapid sequential didChange notifications (versions 2-6)
    // Each replacement has a unique variable, visible in the hover result.
    // The generation counter should ensure only the final version persists.
    for version in 2..=6 {
        send_notification(
            &server,
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didChange",
                "params": {
                    "textDocument": {
                        "uri": uri,
                        "version": version
                    },
                    "contentChanges": [
                        { "text": format!("my $value_{version} = {version};\nprint $value_{version};\n") }
                    ]
                }
            }),
        );
    }

    await_generation(&server, uri, 6)?;
    // Hover on the use site, which has a different binding in every edit.
    let response = send_request(
        &server,
        json!({
            "jsonrpc": "2.0",
            "id": 100,
            "method": "textDocument/hover",
            "params": {
                "textDocument": { "uri": uri },
                "position": { "line": 1, "character": 7 }
            }
        }),
    );

    assert!(
        response.get("error").is_none(),
        "Hover after rapid changes should not produce an error: {response:?}"
    );

    let hover = common::test_utils::semantic::hover_content(&response)
        .ok_or_else(|| format!("expected a variable hover, got {response:?}"))?;
    assert!(
        hover.contains("Scalar Variable") && hover.contains("$value_6"),
        "expected the final binding, got {hover:?}"
    );

    Ok(())
}

/// Send sequential full-document edits to verify generation counter handles
/// successive replacements without state corruption.
#[test]
fn test_incremental_edits_no_state_corruption() -> Result<(), Box<dyn std::error::Error>> {
    let server = start_lsp_server();
    initialize_lsp(&server);

    let uri = "file:///gen_incremental.pl";

    // Open with multi-line content
    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": "sub hello {\n    print \"hello\";\n}\n"
                }
            }
        }),
    );

    // Full-document edit v2: change "hello" to "world" on line 1
    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": uri, "version": 2 },
                "contentChanges": [{
                    "text": "sub hello {\n    print \"world\";\n}\n"
                }]
            }
        }),
    );

    // Full-document edit v3: change sub name from "hello" to "greet"
    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": uri, "version": 3 },
                "contentChanges": [{
                    "text": "sub greet {\n    print \"world\";\n}\n"
                }]
            }
        }),
    );

    await_generation(&server, uri, 3)?;
    // Request document symbols to verify the server sees the renamed sub
    let response = send_request(
        &server,
        json!({
            "jsonrpc": "2.0",
            "id": 200,
            "method": "textDocument/documentSymbol",
            "params": {
                "textDocument": { "uri": uri }
            }
        }),
    );

    assert!(
        response.get("error").is_none(),
        "documentSymbol after full-document edits should not error: {response:?}"
    );

    let symbols = response["result"]
        .as_array()
        .ok_or_else(|| format!("expected a symbol list, got {response:?}"))?;
    assert_eq!(
        symbols.first().and_then(|symbol| symbol["name"].as_str()),
        Some("greet"),
        "expected the renamed subroutine in {symbols:?}"
    );
    assert!(
        !symbols.iter().any(|symbol| symbol["name"] == "hello"),
        "stale subroutine survived the rename: {symbols:?}"
    );

    Ok(())
}
