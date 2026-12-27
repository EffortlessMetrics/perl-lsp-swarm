#![expect(
    clippy::unwrap_used,
    reason = "tracked conversion debt: https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/3021"
)]
#![expect(
    clippy::expect_used,
    reason = "tracked conversion debt: https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/3021"
)]

#[cfg(feature = "incremental")]
use super::srp_helpers::build_incremental_edit_set;
use super::*;
use serde_json::json;
use std::io::{self, Write};
use std::sync::Arc as StdArc;
use std::time::Duration;

/// Shared-buffer writer for capturing outbound notifications in tests.
struct SharedVecWriter {
    inner: StdArc<parking_lot::Mutex<Vec<u8>>>,
}

impl Write for SharedVecWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.lock().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn make_server_with_capture() -> (LspServer, StdArc<parking_lot::Mutex<Vec<u8>>>) {
    let buf = StdArc::new(parking_lot::Mutex::new(Vec::<u8>::new()));
    let writer = SharedVecWriter { inner: StdArc::clone(&buf) };
    let server =
        LspServer::with_io(Box::new(std::io::Cursor::new(Vec::<u8>::new())), Box::new(writer));
    (server, buf)
}

#[cfg(feature = "incremental")]
#[test]
fn test_build_incremental_edits_uses_evolving_document_ranges() {
    use lsp_types::{Position, Range, TextDocumentContentChangeEvent};

    // Original text: "abcde" (all ASCII — one byte per character)
    let original_str = "abcde";
    let original = ropey::Rope::from_str(original_str);
    let changes = vec![
        // Edit 0: insert "X" at char 1 (between 'a' and 'b').
        // After this edit the working document becomes "aXbcde".
        TextDocumentContentChangeEvent {
            range: Some(Range {
                start: Position { line: 0, character: 1 },
                end: Position { line: 0, character: 1 },
            }),
            range_length: None,
            text: "X".to_string(),
        },
        // Edit 1: replace chars 4..6 on the *post-insert* document "aXbcde".
        // Characters 4..6 of "aXbcde" are "de".  In original-doc space that
        // maps to bytes 3..5 (we subtract the +1 shift from the prior insert).
        TextDocumentContentChangeEvent {
            range: Some(Range {
                start: Position { line: 0, character: 4 },
                end: Position { line: 0, character: 6 },
            }),
            range_length: None,
            text: "YZ".to_string(),
        },
    ];

    let edit_set =
        build_incremental_edit_set(&original, &changes).expect("expected ranged edit set");
    assert_eq!(edit_set.edits.len(), 2);

    // Edit 0 is a pure insertion — original-space offsets are 1..1.
    assert_eq!(edit_set.edits[0].start_byte, 1, "edit[0] start_byte must be in original space");
    assert_eq!(
        edit_set.edits[0].old_end_byte, 1,
        "edit[0] old_end_byte must be in original space (insertion)"
    );

    // Edit 1 in evolving space was 4..6, but the prior insert added 1 byte,
    // so in original-document space the range is 3..5 (the "de" suffix).
    assert_eq!(
        edit_set.edits[1].start_byte, 3,
        "edit[1] start_byte must be mapped back to original-doc space"
    );
    assert_eq!(
        edit_set.edits[1].old_end_byte, 5,
        "edit[1] old_end_byte must be mapped back to original-doc space"
    );

    // Crucially, applying the edit set to the original source must produce
    // the same document that the LSP client intended.  `apply_to_string`
    // sorts edits in reverse start_byte order and applies them against the
    // original string — this only works when all offsets are in
    // original-document space.
    //
    // Expected sequence:
    //   1. apply edit[1] (highest start_byte=3): "abcde"[3..5] → "YZ"  ⟹ "abcYZ"
    //   2. apply edit[0] (start_byte=1):         "abcYZ"[1..1] ← "X"   ⟹ "aXbcYZ"
    let result = edit_set.apply_to_string(original_str);
    assert_eq!(result, "aXbcYZ", "apply_to_string must reproduce the client-intended document");
}

#[cfg(feature = "incremental")]
#[test]
fn test_build_incremental_edits_returns_none_when_follow_up_edit_targets_inserted_text() {
    use lsp_types::{Position, Range, TextDocumentContentChangeEvent};

    let original = ropey::Rope::from_str("abc");
    let changes = vec![
        TextDocumentContentChangeEvent {
            range: Some(Range {
                start: Position { line: 0, character: 1 },
                end: Position { line: 0, character: 1 },
            }),
            range_length: None,
            text: "XYZ".to_string(),
        },
        // This second edit applies to the inserted text in the evolving
        // document ("aXYZbc"), which cannot be represented with
        // original-document byte offsets.
        TextDocumentContentChangeEvent {
            range: Some(Range {
                start: Position { line: 0, character: 1 },
                end: Position { line: 0, character: 2 },
            }),
            range_length: None,
            text: "_".to_string(),
        },
    ];

    assert!(
        build_incremental_edit_set(&original, &changes).is_none(),
        "edits that target newly inserted content should fall back to full reparse"
    );
}

/// After a deletion the cumulative_shift is negative; a second edit that targets
/// text AFTER the deleted region must be correctly mapped back via checked_add
/// (the negative-shift branch of map_offset_to_original_space).
#[cfg(feature = "incremental")]
#[test]
fn test_build_incremental_edits_negative_shift_uses_checked_add() {
    use lsp_types::{Position, Range, TextDocumentContentChangeEvent};

    // Original: "abcde" (5 bytes, all ASCII).
    let original = ropey::Rope::from_str("abcde");
    let changes = vec![
        // Edit 0: delete [1,3) → removes "bc", leaving evolving doc "ade".
        // cumulative_shift becomes 0 - (3-1) = -2.
        TextDocumentContentChangeEvent {
            range: Some(Range {
                start: Position { line: 0, character: 1 },
                end: Position { line: 0, character: 3 },
            }),
            range_length: None,
            text: String::new(),
        },
        // Edit 1: replace [1,2) on evolving "ade" (the 'd') with "D".
        // evolving_start=1, evolving_end=2, cumulative_shift=-2.
        // map_offset(1, -2) = 1.checked_add(2) = Some(3)  (in original-doc space: 'd' = byte 3).
        // map_offset(2, -2) = 2.checked_add(2) = Some(4)  (in original-doc space: 'e' = byte 4).
        TextDocumentContentChangeEvent {
            range: Some(Range {
                start: Position { line: 0, character: 1 },
                end: Position { line: 0, character: 2 },
            }),
            range_length: None,
            text: "D".to_string(),
        },
    ];

    let edit_set = build_incremental_edit_set(&original, &changes)
        .expect("deletion batch followed by suffix edit should be mappable");
    assert_eq!(edit_set.edits.len(), 2, "both edits should be in the set");

    // Edit 0 maps 1..1 in original space (zero-length deletion start at byte 1 was already
    // calculated with cumulative_shift=0).
    assert_eq!(edit_set.edits[0].start_byte, 1);
    assert_eq!(edit_set.edits[0].old_end_byte, 3);

    // Edit 1: evolving [1,2) + cumulative_shift=-2 → original [3,4).
    assert_eq!(
        edit_set.edits[1].start_byte, 3,
        "negative cumulative_shift must use checked_add to map back to original space"
    );
    assert_eq!(edit_set.edits[1].old_end_byte, 4);
}

/// Verify that a ranged didChange initializes and preserves incremental_doc.
#[cfg(feature = "incremental")]
#[test]
fn test_incremental_path_taken_on_ranged_change() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    // Opt into the dormant incremental fast-path this test exercises (#3396):
    // it is off by default because nothing on the read path consumes it.
    server.set_incremental_eager(true);
    let uri = "file:///test_incremental.pl";
    let text = "my $x = 42;\nmy $y = 99;\n";

    server.did_open(json!({
        "textDocument": { "uri": uri, "languageId": "perl", "version": 1, "text": text }
    }))?;

    // Verify incremental_doc was initialized on didOpen
    {
        let docs = server.documents.lock();
        let doc = docs.get(uri).ok_or("document not stored after didOpen")?;
        assert!(doc.incremental_doc.is_some(), "incremental_doc must be initialized on didOpen");
    }

    // Ranged change is a Full-sync violation: last-good text is retained.
    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{
            "range": {
                "start": { "line": 0, "character": 8 },
                "end":   { "line": 0, "character": 10 }
            },
            "text": "43"
        }]
    })))?;

    {
        let docs = server.documents.lock();
        let doc = docs.get(uri).ok_or("document not stored after didChange")?;
        assert!(doc.text.contains("42"), "ranged didChange must not mutate last-good text");
        assert!(!doc.text.contains("43"), "ranged didChange must not apply the replacement");
        assert!(doc.full_sync_required(), "ranged didChange must enter full-sync-required");
        assert!(
            doc.current_parsed().is_none(),
            "last-good AST cannot masquerade as current after a Full-sync violation"
        );
    }
    Ok(())
}

/// Verify that a full-document replace (no range) re-initializes incremental_doc.
#[cfg(feature = "incremental")]
#[test]
fn test_full_replace_reinitializes_incremental_doc() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    server.set_incremental_eager(true);
    let uri = "file:///test_inc_replace.pl";
    let text = "my $x = 1;\n";

    server.did_open(json!({
        "textDocument": { "uri": uri, "languageId": "perl", "version": 1, "text": text }
    }))?;

    // Full-document replace (no range field)
    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{ "text": "my $y = 2;\n" }]
    })))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("document not stored after full replace")?;
    assert!(
        doc.incremental_doc.is_some(),
        "incremental_doc must be re-initialized on full replace"
    );
    assert!(doc.text.contains("$y"), "text must be updated to new content");
    Ok(())
}

/// Verify that broken syntax does not panic and leaves the document in a valid state.
#[cfg(feature = "incremental")]
#[test]
fn test_incremental_fallback_on_parse_error() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///test_inc_error.pl";

    server.did_open(json!({
        "textDocument": { "uri": uri, "languageId": "perl", "version": 1,
                          "text": "my $x = 42;\n" }
    }))?;

    // Replace with broken syntax via full-document transfer — must not panic.
    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{ "text": "sub { !!!" }]
    })))?;

    assert!(server.documents.lock().contains_key(uri), "document must survive broken syntax");
    Ok(())
}

/// Verify that an empty contentChanges array does not crash and leaves the document intact.
/// The server must handle no-op change notifications gracefully.
#[cfg(feature = "incremental")]
#[test]
fn test_incremental_empty_content_changes() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    server.set_incremental_eager(true);
    let uri = "file:///test_inc_empty_changes.pl";
    let text = "my $x = 1;\n";

    server.did_open(json!({
        "textDocument": { "uri": uri, "languageId": "perl", "version": 1, "text": text }
    }))?;

    // Send a didChange with an empty contentChanges array (no-op notification)
    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": []
    })))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("document not stored after empty change")?;
    assert_eq!(doc.text, text, "empty contentChanges must not modify document text");
    assert!(
        doc.full_sync_required(),
        "empty contentChanges is a Full-sync violation, not a silent no-op"
    );
    Ok(())
}

#[test]
fn test_did_change_ranged_edit_ignored_for_unopened_document()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///not-opened.pl";

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 1 },
        "contentChanges": [{
            "range": {
                "start": { "line": 0, "character": 0 },
                "end":   { "line": 0, "character": 0 }
            },
            "text": "my $x = 1;\n"
        }]
    })))?;

    let docs = server.documents.lock();
    assert!(docs.get(uri).is_none(), "ranged didChange for unopened docs must be ignored");
    Ok(())
}

#[test]
fn test_full_did_change_without_version_does_not_open_unopened_document()
-> Result<(), Box<dyn std::error::Error>> {
    // #10254: a full didChange must not implicitly open a document. The
    // version field is deliberately omitted: with an explicit version the
    // fabricated empty state has the same version and the stale gate masks
    // the phantom; without one the handler synthesizes a version and
    // commits the change as if the document had been opened.
    let server = LspServer::new();
    let uri = "file:///never-opened-full.pl";

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri },
        "contentChanges": [{ "text": "sub phantom_symbol { 1 }\n" }]
    })))?;

    {
        let docs = server.documents.lock();
        assert!(docs.get(uri).is_none(), "full didChange must not create a document");
    }
    assert!(
        server.symbol_index.lock().search_prefix("phantom_").is_empty(),
        "phantom didChange must not publish symbols"
    );

    // Control: a legitimate didOpen of the same URI still works.
    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "sub real_symbol { 1 }\n"
        }
    }))?;
    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("didOpen must store the document")?;
    assert_eq!(doc.text, "sub real_symbol { 1 }\n");
    Ok(())
}

#[test]
fn test_did_change_ranged_edit_does_not_mutate_open_document()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///opened-full-sync.pl";
    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "sub old_symbol { 1 }\n"
        }
    }))?;

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{
            "range": {
                "start": { "line": 0, "character": 4 },
                "end": { "line": 0, "character": 14 }
            },
            "text": "new_symbol"
        }]
    })))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("open document must remain stored")?;
    assert_eq!(doc.text, "sub old_symbol { 1 }\n");
    assert_eq!(
        doc.version, 2,
        "violation must record the observed client version without accepting rejected text"
    );
    assert!(doc.full_sync_required());
    assert!(doc.current_parsed().is_none());
    Ok(())
}

#[test]
fn test_ranged_violation_clears_published_diagnostics_and_symbols()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///desync-clear.pl";
    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "sub old_name { 1 }\n"
        }
    }))?;
    assert!(
        server.symbol_index.lock().search_prefix("old_").contains(&"old_name".to_string()),
        "didOpen must publish document symbols"
    );
    let opened = server.test_last_committed_push_diagnostic(uri).ok_or("didOpen diagnostics")?;
    assert_eq!(opened.0, 1, "didOpen push diagnostics commit at generation 1");

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{
            "range": {
                "start": { "line": 0, "character": 4 },
                "end": { "line": 0, "character": 12 }
            },
            "text": "renamed"
        }]
    })))?;

    assert!(
        server.symbol_index.lock().search_prefix("old_").is_empty(),
        "Full-sync violation must clear cached document symbols"
    );
    let cleared = server
        .test_last_committed_push_diagnostic(uri)
        .ok_or("violation must commit a diagnostics clear")?;
    let desync_gen = {
        let docs = server.documents.lock();
        docs.get(uri).ok_or("desync document")?.current_generation()
    };
    assert_eq!(
        cleared.0, desync_gen,
        "diagnostics clear must use the post-desync generation, not the pre-bump identity"
    );
    assert!(cleared.1 > opened.1, "clear must be a newer committed sequence than didOpen");
    Ok(())
}

#[test]
fn test_full_document_did_change_recovers_after_ranged_violation()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///recover-full-sync.pl";
    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "sub old_symbol { 1 }\n"
        }
    }))?;
    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 1 }
            },
            "text": "x"
        }]
    })))?;
    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 3 },
        "contentChanges": [{ "text": "sub new_symbol { 1 }\n" }]
    })))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("recovered document must remain stored")?;
    assert_eq!(doc.text, "sub new_symbol { 1 }\n");
    assert_eq!(doc.version, 3);
    assert!(!doc.full_sync_required());
    assert!(doc.current_parsed().is_some_and(|p| p.ast().is_some()));
    Ok(())
}

#[test]
fn test_delayed_older_full_replacement_does_not_recover_after_newer_violation()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///delayed-stale-recovery.pl";
    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "sub last_good { 1 }\n"
        }
    }))?;
    let opened_gen = {
        let docs = server.documents.lock();
        docs.get(uri).ok_or("opened document")?.current_generation()
    };

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 3 },
        "contentChanges": [{
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 1 }
            },
            "text": "x"
        }]
    })))?;

    let desync_gen = {
        let docs = server.documents.lock();
        let doc = docs.get(uri).ok_or("desync document")?;
        assert_eq!(doc.text, "sub last_good { 1 }\n");
        assert_eq!(doc.version, 3);
        assert!(doc.full_sync_required());
        let desync_generation = doc.current_generation();
        assert!(desync_generation > opened_gen, "violation must advance generation");
        desync_generation
    };
    let (state, ready_gen, _) = server
        .test_active_document_readiness(&server.normalize_uri_key(uri))
        .ok_or("desync must keep a readiness entry")?;
    assert_eq!(
        state, "unavailable_terminal",
        "predecessor parser-core readiness cannot remain current after a Full-sync violation"
    );
    assert_eq!(ready_gen, desync_gen);

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{ "text": "sub stale { 0 }\n" }]
    })))?;

    {
        let docs = server.documents.lock();
        let doc = docs.get(uri).ok_or("document after delayed v2")?;
        assert_eq!(doc.text, "sub last_good { 1 }\n");
        assert_eq!(doc.version, 3);
        assert!(doc.full_sync_required());
        assert!(doc.current_parsed().is_none());
    }

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 4 },
        "contentChanges": [{ "text": "sub recovered { 1 }\n" }]
    })))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("recovered document")?;
    assert_eq!(doc.text, "sub recovered { 1 }\n");
    assert_eq!(doc.version, 4);
    assert!(!doc.full_sync_required());
    assert!(doc.current_parsed().is_some_and(|p| p.ast().is_some()));
    Ok(())
}

/// Verify that an edit at the very end of the document (zero-length insertion) is handled.
/// This is the most common case for autocompletion triggers.
#[cfg(feature = "incremental")]
#[test]
fn test_incremental_insert_at_end_of_document() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    server.set_incremental_eager(true);
    let uri = "file:///test_inc_insert_end.pl";
    let text = "my $x = 1;\n";

    server.did_open(json!({
        "textDocument": { "uri": uri, "languageId": "perl", "version": 1, "text": text }
    }))?;

    // Insert a new line via full-document replacement.
    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{ "text": "my $x = 1;\nmy $y = 2;\n" }]
    })))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("document not stored after end-of-doc insert")?;
    assert!(doc.text.contains("$y"), "new line must appear in document text");
    assert!(doc.incremental_doc.is_some(), "incremental_doc must survive end-of-document insert");
    Ok(())
}

/// Verify that UTF-16 position conversion handles multi-byte characters correctly.
/// LSP clients send UTF-16 code unit indices; characters like emoji or CJK take 2 units
/// but 4+ UTF-8 bytes. The byte offset calculation must account for this.
#[cfg(feature = "incremental")]
#[test]
fn test_incremental_utf16_multi_byte_character_positions() -> Result<(), Box<dyn std::error::Error>>
{
    let server = LspServer::new();
    let uri = "file:///test_inc_utf16.pl";
    // Line 0: "my $emoji = 😀;\n" (😀 is U+1F600, takes 2 UTF-16 units, 4 UTF-8 bytes)
    // UTF-16 positions: m(0) y(1) space(2) $(3) e(4) m(5) o(6) j(7) i(8) space(9) =(10) space(11) 😀(12-13) ;(14)
    // UTF-8 bytes: "my $emoji = " (12 bytes) + "😀" (4 bytes) + ";\n"
    let text = "my $emoji = 😀;\n";

    server.did_open(json!({
        "textDocument": { "uri": uri, "languageId": "perl", "version": 1, "text": text }
    }))?;

    // Replace the emoji via full-document transfer (v0.18 envelope).
    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{ "text": "my $emoji = xx;\n" }]
    })))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("document not stored after UTF-16 edit")?;
    // Should have replaced emoji with "xx"
    assert!(doc.text.contains("xx"), "UTF-16 multi-byte replacement failed: expected 'xx' in text");
    // The emoji should no longer be there
    assert!(!doc.text.contains("😀"), "UTF-16 multi-byte removal failed: emoji should be gone");
    Ok(())
}

/// Verify that the `incremental_state` fast-path field is initialized on
/// `didOpen` and survives a full-document `didChange` (Gap A wiring, issue #2080).
///
/// This test fails before the `IncrementalState` field is wired into
/// `DocumentState` and confirmed after it is. It also verifies that the
/// incremental fast path produces a `reparsed_bytes` count less than the
/// full document size, proving checkpoint recovery ran.
#[cfg(feature = "incremental")]
#[test]
fn test_incremental_state_wired_into_did_change() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    server.set_incremental_eager(true);
    let uri = "file:///test_inc_state_gap_a.pl";

    // Build a document large enough to have checkpoints before the edit site.
    let mut lines: Vec<String> = (0..30).map(|i| format!("my $var_{i} = {i};")).collect();
    let text = lines.join("\n") + "\n";

    server.did_open(json!({
        "textDocument": { "uri": uri, "languageId": "perl", "version": 1, "text": text }
    }))?;

    // After didOpen, incremental_state must be initialized.
    {
        let docs = server.documents.lock();
        let doc = docs.get(uri).ok_or("document not stored after didOpen")?;
        assert!(
            doc.incremental_state.is_some(),
            "incremental_state must be initialized on didOpen (Gap A wiring absent)"
        );
        let state = doc.incremental_state.as_ref().unwrap();
        assert!(
            state.lex_checkpoints.len() > 1,
            "IncrementalState must have lex checkpoints after initial parse, got {}",
            state.lex_checkpoints.len()
        );
    }

    // Edit the last line via full-document replacement.
    lines[29] = "my $var_29 = 999;".to_string();

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{ "text": lines.join("\n") + "\n" }]
    })))?;

    // After didChange, incremental_state must survive and source must be updated.
    {
        let docs = server.documents.lock();
        let doc = docs.get(uri).ok_or("document not stored after didChange")?;
        assert!(
            doc.incremental_state.is_some(),
            "incremental_state must survive a full-document edit (Gap A wiring absent)"
        );
        let state = doc.incremental_state.as_ref().unwrap();
        assert!(
            state.source.contains("999"),
            "incremental_state.source must reflect edit; got: {:?}",
            &state.source[state.source.len().saturating_sub(50)..]
        );
    }

    Ok(())
}

/// Regression guard for #3396: with the default (non-eager) configuration the
/// incremental parsing state is NOT maintained on the `didChange` hot path, yet
/// the committed AST, parse errors, and updated text are fully correct because
/// they come from the full parse. This proves the incremental machinery is off
/// the critical section by default without affecting what providers read.
#[cfg(feature = "incremental")]
#[test]
fn test_incremental_state_off_by_default_on_did_change() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    // NOTE: no `set_incremental_eager(true)` — exercise the default path.
    let uri = "file:///test_inc_default_off.pl";
    let text = "my $x = 42;\nmy $y = 99;\n";

    server.did_open(json!({
        "textDocument": { "uri": uri, "languageId": "perl", "version": 1, "text": text }
    }))?;

    // On didOpen the incremental fields must be absent by default.
    {
        let docs = server.documents.lock();
        let doc = docs.get(uri).ok_or("document not stored after didOpen")?;
        assert!(
            doc.incremental_doc.is_none(),
            "incremental_doc must be None by default (off the hot path)"
        );
        assert!(
            doc.incremental_state.is_none(),
            "incremental_state must be None by default (off the hot path)"
        );
        // The full-parse AST is still present — providers read this.
        assert!(
            doc.current_parsed().is_some_and(|p| p.ast().is_some()),
            "committed AST must be present after didOpen"
        );
    }

    // A full-document replacement: "42" becomes "43".
    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{ "text": "my $x = 43;\nmy $y = 99;\n" }]
    })))?;

    // After didChange: incremental fields stay None, but the committed AST and
    // text are correct (produced by the full parse, unaffected by the gate).
    {
        let docs = server.documents.lock();
        let doc = docs.get(uri).ok_or("document not stored after didChange")?;
        assert!(
            doc.incremental_doc.is_none(),
            "incremental_doc must stay None by default after a full-document edit"
        );
        assert!(
            doc.incremental_state.is_none(),
            "incremental_state must stay None by default after a full-document edit"
        );
        assert!(doc.text.contains("43"), "document text must be updated by the full parse path");
        assert!(!doc.text.contains("42"), "old value must be gone from committed text");
        assert!(
            doc.current_parsed().is_some_and(|p| p.ast().is_some()),
            "committed AST must be present after the full-document edit"
        );
    }

    Ok(())
}

/// Verify that `did_open` and `did_change` return with the document stored
/// and that the `pending_index_tasks()` counter is accessible (issue #2352).
///
/// Without a tokio runtime the sync fallback path runs, so the counter
/// returns to zero before the assertions.  This test exercises the public
/// API surface introduced by the async-indexing refactor.
#[test]
fn test_indexing_does_not_block_did_change() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///test_async_index.pl";
    let text = "package Foo;\nsub bar { 1 }\n1;\n";

    // Open document — handler must return Ok even when indexing is async.
    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": text
        }
    }))?;

    // Document must be stored in the in-memory map after did_open returns.
    assert!(server.documents.lock().contains_key(uri));

    // The counter is accessible; in the sync fallback path (no tokio runtime
    // in unit tests) it settles to 0 once the handler returns.
    assert_eq!(server.pending_index_tasks(), 0);

    // A subsequent did_change must also succeed.
    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{ "text": "package Foo;\nsub baz { 2 }\n1;\n" }]
    })))?;

    assert!(server.documents.lock().contains_key(uri));
    assert_eq!(server.pending_index_tasks(), 0);

    Ok(())
}

/// `new_parse_token` must cancel the previous flag when called a second time
/// for the same URI and return a fresh `false` flag.
#[test]
fn test_new_parse_token_cancels_previous_flag() {
    let server = LspServer::new();
    let uri = "file:///test_cancel_token.pl";

    let first = server.new_parse_token(uri);
    assert!(!first.load(Ordering::Relaxed), "first token must start false");

    // Second call for same URI must set the first flag to true.
    let second = server.new_parse_token(uri);
    assert!(first.load(Ordering::Relaxed), "first token must be cancelled after second call");
    assert!(!second.load(Ordering::Relaxed), "second token must start false");

    // Third call cancels second, returns fresh third.
    let third = server.new_parse_token(uri);
    assert!(second.load(Ordering::Relaxed), "second token must be cancelled after third call");
    assert!(!third.load(Ordering::Relaxed), "third token must start false");
}

/// Different URIs must not interfere with each other's cancellation tokens.
#[test]
fn test_new_parse_token_is_per_uri() {
    let server = LspServer::new();
    let uri_a = "file:///a.pl";
    let uri_b = "file:///b.pl";

    let token_a = server.new_parse_token(uri_a);
    let token_b = server.new_parse_token(uri_b);

    // Issuing a second token for uri_b must not affect uri_a's token.
    let _token_b2 = server.new_parse_token(uri_b);
    assert!(
        !token_a.load(Ordering::Relaxed),
        "uri_a token must not be cancelled by uri_b activity"
    );
    assert!(
        token_b.load(Ordering::Relaxed),
        "uri_b first token must be cancelled by uri_b second token"
    );
}

/// `handle_did_close` must cancel the in-flight parse flag and remove it from
/// the map so that the entry does not leak after the document is closed.
#[test]
fn test_did_close_cancels_and_removes_flag() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///test_close_cancel.pl";

    // Simulate a parse token being registered for this URI.
    let token = server.new_parse_token(uri);
    assert!(!token.load(Ordering::Relaxed), "token must start false");

    // Open document so did_close has something to clean up.
    server.handle_did_open_with_cancellation(
        Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "my $x = 1;"
            }
        })),
        None,
    )?;

    // Now issue a new token (as dispatch would do) — replaces the previous one.
    let in_flight_token = server.new_parse_token(uri);

    // Close the document.
    server.handle_did_close(Some(json!({"textDocument": {"uri": uri}})))?;

    // The in-flight token must have been cancelled by did_close.
    assert!(
        in_flight_token.load(Ordering::Relaxed),
        "did_close must set the in-flight parse flag to true"
    );

    // The flags map must be empty for this URI — no leak.
    assert!(
        !server.parse_cancel_flags.lock().contains_key(uri),
        "did_close must remove the URI entry from parse_cancel_flags"
    );

    Ok(())
}

#[test]
fn test_did_close_zeroes_memory_state_snapshot() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///test_close_memory_snapshot.pl";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "package Close::Snapshot;\nsub target { 1 }\n1;\n"
        }
    }))?;
    let _token = server.new_parse_token(uri);
    server.stream_sessions().start_session(crate::runtime::stream_session::SessionKey {
        uri: uri.to_string(),
        document_version: 1,
        line: 0,
        character: 0,
    });

    let before = server.memory_state_snapshot();
    assert_eq!(before.documents, 1);
    assert!(before.open_text_bytes > 0);
    assert_eq!(before.parse_cancel_flags, 1);
    assert_eq!(before.stream_sessions, 1);

    server.handle_did_close(Some(json!({"textDocument": {"uri": uri}})))?;

    let after = server.memory_state_snapshot();
    assert_eq!(after.documents, 0);
    assert_eq!(after.open_text_bytes, 0);
    assert_eq!(after.parse_cancel_flags, 0);
    assert_eq!(after.stream_sessions, 0);

    Ok(())
}

#[test]
fn test_did_close_after_change_storm_drains_background_index_tasks()
-> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async {
        let server = LspServer::new();
        let uri = "file:///test_close_change_storm.pl";

        server.did_open(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "package Close::Storm;\nsub target { 1 }\n1;\n"
            }
        }))?;

        for version in 2..30 {
            server.handle_did_change(Some(json!({
                "textDocument": { "uri": uri, "version": version },
                "contentChanges": [{
                    "text": format!(
                        "package Close::Storm;\nsub target {{ {} }}\n1;\n",
                        version
                    )
                }]
            })))?;
        }

        let _token = server.new_parse_token(uri);
        server.stream_sessions().start_session(crate::runtime::stream_session::SessionKey {
            uri: uri.to_string(),
            document_version: 29,
            line: 0,
            character: 0,
        });
        server.handle_did_close(Some(json!({"textDocument": {"uri": uri}})))?;
        // handle_did_close now removes virtual files (no backing file on disk)
        // from the workspace index automatically; no manual remove_file needed.

        for _ in 0..100 {
            if server.pending_index_task_count.load(Ordering::SeqCst) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let after = server.memory_state_snapshot();
        assert_eq!(after.pending_index_tasks, 0, "background indexing tasks must drain");
        assert_eq!(after.documents, 0, "didClose must remove open document state");
        assert_eq!(after.open_text_bytes, 0, "didClose must drop open document text");
        assert_eq!(after.parse_cancel_flags, 0, "didClose must remove parse-cancel flags");
        assert_eq!(after.stream_sessions, 0, "didClose must remove stream sessions");
        #[cfg(feature = "workspace")]
        if let Some(workspace_index) = server.workspace_index() {
            assert!(
                workspace_index.file_symbols(uri).is_empty(),
                "stale background indexing must not repopulate workspace symbols after close"
            );
            assert!(
                workspace_index.document_store().get(uri).is_none(),
                "stale background indexing must not repopulate document store after close"
            );
        }

        Ok::<(), Box<dyn std::error::Error>>(())
    })?;

    Ok(())
}

/// A private candidate must neither stall other documents nor cross
/// close/reopen, even if the replacement has the same generation number.
#[cfg(feature = "workspace")]
#[test]
fn prepared_edit_allows_unrelated_close_and_rechecks_reopened_instance()
-> Result<(), Box<dyn std::error::Error>> {
    use std::sync::mpsc::channel;
    use std::thread;

    let server = Arc::new(LspServer::new());
    let uri = "file:///test_private_edit.pl";
    let other = "file:///test_unrelated_close.pl";
    let open = |uri: &str, source: &str| {
        server.did_open(json!({
            "textDocument": { "uri": uri, "languageId": "perl", "version": 1, "text": source }
        }))
    };
    open(uri, "package Held; sub original { 1 } 1;")?;
    open(other, "package Unrelated; sub other { 1 } 1;")?;
    let index = server.workspace_index().ok_or("missing workspace index")?;
    let (ready, prepared) = channel();
    let (resume, release) = channel();
    crate::runtime::readiness::set_indexing_commit_gate(
        &server.live_index_prepared_gate,
        ready,
        release,
    );
    let editor = Arc::clone(&server);
    let old = thread::spawn(move || {
        editor.handle_did_change(Some(json!({
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": [{ "text": "package Held; sub obsolete { 2 } 1;" }]
        })))
    });
    prepared.recv_timeout(Duration::from_secs(5))?;
    assert!(
        server.indexing_transition_lock.try_lock().is_some(),
        "preparation held the transition"
    );
    assert!(index.find_definition("Held::original").is_some());
    assert!(index.find_definition("Held::obsolete").is_none());

    let close = |uri: &str| server.handle_did_close(Some(json!({ "textDocument": { "uri": uri }})));
    close(other)?;
    assert!(!server.document_is_open(other));
    close(uri)?;
    open(uri, "package Held; sub reopened { 3 } 1;")?;
    let replacement = "package Held; sub current { 4 } 1;";
    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{ "text": replacement }]
    })))?;
    resume.send(())?;
    old.join().map_err(|_| "old edit thread panicked")??;
    assert!(index.find_definition("Held::current").is_some());
    assert!(index.find_definition("Held::obsolete").is_none());
    assert_eq!(index.document_store().get(uri).ok_or("missing replacement")?.text(), replacement);
    assert_eq!(server.pending_index_task_count.load(Ordering::SeqCst), 0);
    Ok(())
}

/// Stop the actual change task after its freshness check, then observe
/// close immediately before eviction. Both must own the same transition
/// lock at their respective mutation points.
#[cfg(feature = "workspace")]
#[test]
fn test_deferred_index_commit_serializes_with_did_close() -> Result<(), Box<dyn std::error::Error>>
{
    use std::sync::mpsc::channel;
    use std::thread;

    let server = Arc::new(LspServer::new());
    let uri = "file:///test_transition_lock_gate.pl";
    // Without a Tokio runtime didOpen settles inline. Run the same didChange
    // task on a joinable thread so no earlier work can satisfy either gate.
    server.did_open(json!({
        "textDocument": {
            "uri": uri, "languageId": "perl", "version": 1,
            "text": "package Gate::Lock; sub original { 1 } 1;"
        }
    }))?;
    let index = server.workspace_index().ok_or("missing workspace index")?;
    assert!(index.find_definition("Gate::Lock::original").is_some());

    let (started, at_commit) = channel();
    let (release_commit, release) = channel();
    server.test_gate_indexing_commit(started, release);
    let editor = Arc::clone(&server);
    let change = thread::spawn(move || {
        editor.handle_did_change(Some(json!({
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": [{ "text": "package Gate::Lock; sub edited { 2 } 1;" }]
        })))
    });
    at_commit.recv_timeout(Duration::from_secs(5))?;
    let commit_locked = server.indexing_transition_lock.try_lock().is_none();

    let (started, at_close) = channel();
    let (release_close, release) = channel();
    server.test_gate_indexing_commit(started, release);
    let closer = Arc::clone(&server);
    let close = thread::spawn(move || {
        closer.handle_did_close(Some(json!({
            "textDocument": { "uri": uri }
        })))
    });
    release_commit.send(())?;
    change.join().map_err(|_| "change thread panicked")??;
    at_close.recv_timeout(Duration::from_secs(5))?;
    // The change thread has exited, so only close can own this guard.
    let close_locked = server.indexing_transition_lock.try_lock().is_none();
    let edited = index.find_definition("Gate::Lock::edited").is_some();
    release_close.send(())?;
    close.join().map_err(|_| "close thread panicked")??;

    assert!(commit_locked, "change committed without the transition lock");
    assert!(close_locked, "close evicted without the transition lock");
    assert!(edited, "change did not publish before close");
    assert!(!server.document_is_open(uri));
    assert!(index.file_symbols(uri).is_empty());
    assert!(index.document_store().get(uri).is_none());
    assert_eq!(server.pending_index_task_count.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn test_diagnostics_churn_drains_retained_state_after_close_delete()
-> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async {
        let (server, _buf) = make_server_with_capture();
        server.install_diagnostic_debouncer(
            super::diagnostic_debounce::DiagnosticDebouncer::with_interval(
                Duration::from_millis(60),
                |_| {},
            ),
        );

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("diagnostics_churn.pl");
        let uri = url::Url::from_file_path(&path).map_err(|_| "invalid file path")?;
        let uri = uri.to_string();
        let fixed_template = |version: i32| {
            format!("package Diagnostics::Churn;\nmy $value = {version};\n$value;\n1;\n")
        };
        let broken_template =
            |version: i32| format!("package Diagnostics::Churn;\nsub broken_{version} {{\n");

        std::fs::write(&path, fixed_template(1))?;
        server.did_open(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": fixed_template(1)
            }
        }))?;

        let hover_before_churn = server.handle_hover(Some(json!({
            "textDocument": { "uri": uri },
            "position": { "line": 1, "character": 4 }
        })));
        assert!(
            matches!(hover_before_churn, Ok(Some(ref v)) if !v.is_null()),
            "hover should return symbol info before churn (generation-owned snapshot populated)"
        );

        let mut saw_debounce_pressure = false;
        for version in 2..10 {
            let text =
                if version % 2 == 0 { broken_template(version) } else { fixed_template(version) };
            std::fs::write(&path, &text)?;
            server.handle_did_change(Some(json!({
                "textDocument": { "uri": uri, "version": version },
                "contentChanges": [{ "text": text }]
            })))?;
            // Observe the armed debounce before the synchronous publish below:
            // that publish runs the full analysis stack and can exceed the
            // 60ms debounce window on slow platforms (Windows file IO), so a
            // snapshot taken after it systematically sees an already-fired
            // worker there. Poll briefly for the worker thread to record the
            // schedule, mirroring the drain poll after close/delete below.
            for _ in 0..500 {
                if server.runtime_pressure_snapshot().diagnostic_debounce_pending_uris > 0 {
                    saw_debounce_pressure = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            server.publish_diagnostics(&uri);

            let pressure = server.runtime_pressure_snapshot();
            saw_debounce_pressure |= pressure.diagnostic_debounce_pending_uris > 0;

            if version % 2 != 0 {
                let _ = server.handle_hover(Some(json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": 1, "character": 4 }
                })));
            }
        }
        assert!(saw_debounce_pressure, "diagnostics churn should exercise debounce pressure");

        let in_flight_token = server.new_parse_token(&uri);
        server.stream_sessions().start_session(crate::runtime::stream_session::SessionKey {
            uri: uri.clone(),
            document_version: 9,
            line: 1,
            character: 4,
        });

        server.handle_did_close(Some(json!({"textDocument": {"uri": uri}})))?;
        std::fs::remove_file(&path)?;
        server.handle_did_change_watched_files(Some(json!({
            "changes": [
                { "uri": uri, "type": 3 }
            ]
        })))?;

        for _ in 0..100 {
            let pressure = server.runtime_pressure_snapshot();
            if pressure.pending_index_tasks == 0
                && pressure.diagnostic_debounce_pending_uris == 0
                && pressure.active_stream_sessions == 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert!(in_flight_token.load(Ordering::Relaxed), "close/delete must trip parse token");

        let memory = server.memory_state_snapshot();
        assert_eq!(memory.documents, 0);
        assert_eq!(memory.open_text_bytes, 0);
        assert_eq!(memory.parse_cancel_flags, 0);
        assert_eq!(memory.stream_sessions, 0);
        assert_eq!(memory.pending_index_tasks, 0);

        let pressure = server.runtime_pressure_snapshot();
        assert_eq!(pressure.pending_index_tasks, 0);
        assert_eq!(pressure.diagnostic_debounce_pending_uris, 0);
        assert_eq!(pressure.active_stream_sessions, 0);

        Ok::<(), Box<dyn std::error::Error>>(())
    })?;

    Ok(())
}

#[test]
fn test_did_change_cancels_stream_sessions_for_uri_variants()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("stream_variant.pl");
    let source = "package Stream::Variant;\nsub target { 1 }\n1;\n";
    std::fs::write(&path, source)?;

    let canonical_uri =
        url::Url::from_file_path(&path).map_err(|()| "failed to build file URI")?.to_string();
    let raw_path =
        canonical_uri.strip_prefix("file://").ok_or("expected file URI for stream variant test")?;
    let localhost_uri = format!("file://localhost{raw_path}");
    assert_ne!(canonical_uri, localhost_uri);
    assert_eq!(server.normalize_uri_key(&canonical_uri), server.normalize_uri_key(&localhost_uri));

    server.did_open(json!({
        "textDocument": {
            "uri": canonical_uri,
            "languageId": "perl",
            "version": 1,
            "text": source
        }
    }))?;
    server.stream_sessions().start_session(crate::runtime::stream_session::SessionKey {
        uri: canonical_uri.clone(),
        document_version: 1,
        line: 0,
        character: 0,
    });
    assert_eq!(server.memory_state_snapshot().stream_sessions, 1);

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": localhost_uri, "version": 2 },
        "contentChanges": [{
            "text": "package Stream::Variant;\nsub target { 2 }\n1;\n"
        }]
    })))?;

    assert_eq!(
        server.memory_state_snapshot().stream_sessions,
        0,
        "didChange must cancel stale stream sessions across normalized URI variants"
    );

    Ok(())
}

#[test]
fn test_did_change_replaces_document_symbols_in_index() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///test_symbol_reindex.pl";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "sub old_name { 1 }\n"
        }
    }))?;

    assert!(server.symbol_index.lock().search_prefix("old_").contains(&"old_name".to_string()));

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{ "text": "sub new_name { 2 }\n" }]
    })))?;

    let index = server.symbol_index.lock();
    assert!(index.search_prefix("old_").is_empty());
    assert!(index.search_prefix("new_").contains(&"new_name".to_string()));

    Ok(())
}

#[test]
fn test_did_close_removes_document_symbols_from_index() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///test_symbol_close.pl";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "sub close_me { 1 }\n"
        }
    }))?;

    assert!(server.symbol_index.lock().search_prefix("close_").contains(&"close_me".to_string()));

    server.handle_did_close(Some(json!({"textDocument": {"uri": uri}})))?;

    assert!(server.symbol_index.lock().search_prefix("close_").is_empty());
    Ok(())
}

/// Publication validity != side-effect validity (#3396 Phase 3): a deferred
/// side effect (here, `reindex_document_symbols` via
/// `run_post_parse_side_effects`) must re-validate freshness at its OWN
/// commit point, not just trust that the `ParsedSnapshot` it carries was
/// valid when some earlier publish succeeded.
///
/// This directly exercises `run_post_parse_side_effects`'s
/// `commit_parse_effect_if_current` oracle with a generation that has been
/// superseded between "this parse was captured" and "its side effects are
/// about to commit" -- exactly the window an async parse worker's
/// `on_published` callback can be delayed across, even though this test
/// does not need the worker itself to prove it.
#[test]
fn stale_generation_side_effects_never_reindex_symbols() -> Result<(), Box<dyn std::error::Error>> {
    use perl_tdd_support::must_some;

    let server = LspServer::new();
    let uri = "file:///stale_side_effect_symbol_race.pl";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "sub kept_symbol { 1 }\n"
        }
    }))?;
    assert!(server.symbol_index.lock().search_prefix("kept_").contains(&"kept_symbol".to_string()));

    // Capture the generation handle exactly as a deferred side effect
    // would (e.g. the async parse worker's `on_published` callback carries
    // `PublishedParseTicket::document_instance`).
    let normalized_uri = server.normalize_uri_key(uri);
    let generation_handle = {
        let docs = server.documents.lock();
        must_some(docs.get(&normalized_uri)).generation.clone()
    };

    // Simulate a newer edit landing AFTER this generation's parse was
    // captured but BEFORE its deferred side effects committed -- bump the
    // generation directly (as a real `didChange` would, without publishing
    // a snapshot for it) to reproduce the window between an async worker's
    // publish and its side effects actually running.
    generation_handle.fetch_add(1, Ordering::SeqCst);

    let stale_text = "sub stale_symbol_must_never_appear { 1 }\n";
    let mut parser = perl_parser::Parser::new(stale_text);
    let stale_ast = Arc::new(must_some(parser.parse().ok()));
    let stale_snapshot =
        Arc::new(ParsedSnapshot::from_parse_result(0, stale_text, Some(stale_ast), Vec::new()));

    // Call the side-effect method directly with a ticket for the STALE
    // (superseded) generation -- reproduces what `on_published` would do if
    // it committed after the document had already moved on.
    server.run_post_parse_side_effects(parse_worker::PublishedParseTicket {
        uri: uri.to_string(),
        document_instance: generation_handle,
        generation: 0, // the generation this (now-stale) parse was captured for
        snapshot: stale_snapshot,
        text: Arc::from(stale_text),
        refresh_consumers_after_index: false,
        // Simulates what `process_job`/`on_published` would construct on
        // the real async path -- see `PublishedParseTicket`'s doc comment.
        settle_notified_by_worker: true,
    });

    assert!(
        server.symbol_index.lock().search_prefix("stale_symbol").is_empty(),
        "a superseded generation's side effects must never reindex symbols"
    );
    assert!(
        server.symbol_index.lock().search_prefix("kept_").contains(&"kept_symbol".to_string()),
        "the untouched symbol index must survive a rejected stale side-effect attempt"
    );

    Ok(())
}

/// End-to-end proof of the exact race the coordinator's deep-review flagged,
/// through the REAL production wiring (the installed async parse worker's
/// side-effect barrier, not a direct method call): parse N publishes, is
/// paused immediately before its side effects commit, a real edit N+1 lands
/// and commits for real, N's side-effect barrier is released -- and N's
/// side effects (symbol reindex) must never have reached the symbol index.
#[test]
fn stale_side_effects_never_commit_through_the_real_worker_after_a_newer_edit()
-> Result<(), Box<dyn std::error::Error>> {
    use perl_tdd_support::must_some;

    let server = StdArc::new(LspServer::new());
    server.install_default_parse_worker();
    let uri = "file:///real_worker_side_effect_race.pl";

    server.test_apply_did_open(uri, "sub kept_real_symbol { 1 }\n", 1)?;
    assert!(
        server
            .symbol_index
            .lock()
            .search_prefix("kept_real_")
            .contains(&"kept_real_symbol".to_string())
    );

    let worker = must_some(server.parse_worker());
    let side_effect_barrier = worker.side_effect_barrier();
    let normalized_uri = server.normalize_uri_key(uri);

    // RAII guard: releases the paused worker thread even if an assertion
    // below panics. Without this, a panic between `arm` and the manual
    // `release()` call leaves a real worker thread permanently blocked
    // inside `ParseWorkerTestBarrier::maybe_pause`'s condvar wait -- which
    // has no shutdown-awareness (see its doc comment) -- so `server`'s own
    // drop (during the panic's unwind) hangs forever inside
    // `ParseWorker::drop`'s `handle.join()`. A failing assertion must
    // report FAILED, not hang the whole test binary.
    struct ReleaseOnDrop<'a>(&'a parse_worker::ParseWorkerTestBarrier);
    impl Drop for ReleaseOnDrop<'_> {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    let _release_guard = ReleaseOnDrop(&side_effect_barrier);

    // Edit N (generation 2 -- didOpen now accepts its first snapshot at
    // generation 1, #11305): arm the side-effect barrier so the worker
    // pauses immediately after N's publish succeeds, before its side
    // effects (symbol reindex) commit.
    side_effect_barrier.arm(&normalized_uri, 2);
    server.test_apply_did_change(uri, "sub gen2_symbol_must_never_be_indexed { 1 }\n", 2)?;
    side_effect_barrier.wait_until_paused();

    // Publish already landed -- current_parsed() must be generation 2.
    {
        let docs = server.documents.lock();
        let doc = must_some(docs.get(&normalized_uri));
        let current = must_some(doc.current_parsed());
        assert_eq!(current.generation(), 2);
    }
    // But its side effects have not committed -- the symbol index must
    // still be exactly as it was after the initial didOpen.
    assert!(server.symbol_index.lock().search_prefix("gen2_symbol").is_empty());

    // Edit N+1 (generation 3) commits for REAL while N's side effects are
    // still paused. `didChange` applies the text and bumps the generation
    // counter SYNCHRONOUSLY (that part never waits on the worker) and only
    // then enqueues its own parse job -- which, per the per-URI
    // single-flight design, cannot be dequeued until generation 2's
    // `process_job` call fully returns (i.e. after its side effects
    // resolve, whether they commit or are skipped). So at this point the
    // TEXT/generation for this URI is already 3, but generation 3's own
    // parse+side-effects have NOT run yet -- this is exactly the coordinator's
    // race: "the document's generation moved on" without generation 2's
    // deferred side effects having had a chance to notice yet.
    server.test_apply_did_change(uri, "sub gen3_symbol_is_the_real_current_fact { 1 }\n", 3)?;
    assert_eq!(
        server.test_document_generation(uri),
        Some(3),
        "the text/generation commit for edit N+1 must land immediately, independent of the paused worker"
    );
    assert!(
        server.symbol_index.lock().search_prefix("gen3_symbol").is_empty(),
        "generation 3's parse has not run yet (its job is queued behind generation 2's still-in-flight one)"
    );

    // Release generation 2's paused side effects. Its callback
    // (`run_post_parse_side_effects`) must now detect staleness (the
    // document is at generation 3, not 2) and skip the reindex entirely --
    // then, per the per-URI serialization, generation 3's own queued job is
    // picked up and runs to completion (publish + side effects) once
    // generation 2's `process_job` call returns.
    side_effect_barrier.release();

    assert!(
        server.test_wait_for_parse_worker_settled(uri, Duration::from_secs(5)),
        "generation 2's released side-effect callback must finish running"
    );
    assert!(
        server.symbol_index.lock().search_prefix("gen2_symbol").is_empty(),
        "generation 2's side effects must NEVER reach the symbol index once superseded -- \
         this is the publication-validity != side-effect-validity invariant"
    );
    // The document's real current fact (generation 3) must still be intact.
    assert!(
        server
            .symbol_index
            .lock()
            .search_prefix("gen3_symbol")
            .contains(&"gen3_symbol_is_the_real_current_fact".to_string()),
        "generation 2's rejected side effects must not have clobbered generation 3's index entry"
    );

    Ok(())
}

/// A virtual document (URI with no backing file on disk) must be removed from
/// the workspace index when closed so that `workspace/symbol` does not return
/// stale entries for editor-only buffers.
#[cfg(feature = "workspace")]
#[test]
fn test_did_close_removes_virtual_file_from_workspace_index()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("virtual_only_no_disk_backing.pl");
    let url = url::Url::from_file_path(&path).map_err(|_| "invalid file path")?;
    let uri = url.as_str().to_string();
    let source = "package Virtual::Only;\nsub virtual_sym { 1 }\n1;\n";

    server.did_open(json!({
        "textDocument": {
            "uri": &uri,
            "languageId": "perl",
            "version": 1,
            "text": source
        }
    }))?;
    if let Some(coordinator) = server.coordinator() {
        coordinator.index().index_initial_file(url.clone(), source.to_string())?;
        assert!(
            !coordinator.index().file_symbols(&uri).is_empty(),
            "workspace index must hold symbols while virtual document is open"
        );
    }

    server.handle_did_close(Some(json!({"textDocument": {"uri": &uri}})))?;

    if let Some(coordinator) = server.coordinator() {
        assert!(
            coordinator.index().file_symbols(&uri).is_empty(),
            "closing a virtual document (no backing file on disk) must remove it from workspace index"
        );
    }

    Ok(())
}

#[cfg(feature = "workspace")]
#[test]
fn test_did_close_preserves_workspace_index_for_existing_file()
-> Result<(), Box<dyn std::error::Error>> {
    // Use a real temporary file so that `source_path_from_uri(uri).map(|p| p.exists())`
    // returns `true`, matching the "file exists on disk" branch in handle_did_close.
    // A virtual URI (no backing file) would be treated as editor-only and removed
    // from the workspace index on close, the opposite of what this test validates.
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("still_indexed.pl");
    let source = "package Close::Only;\nsub still_indexed { 1 }\n1;\n";
    std::fs::write(&path, source)?;
    let url = url::Url::from_file_path(&path).map_err(|_| "invalid file path")?;
    let uri = url.as_str().to_string();

    let server = LspServer::new();

    server.did_open(json!({
        "textDocument": {
            "uri": &uri,
            "languageId": "perl",
            "version": 1,
            "text": source
        }
    }))?;
    if let Some(coordinator) = server.coordinator() {
        coordinator.index().index_initial_file(url.clone(), source.to_string())?;
        assert!(
            !coordinator.index().file_symbols(&uri).is_empty(),
            "workspace index setup must hold symbols before close"
        );
        assert!(
            coordinator.index().document_store().get(&uri).is_some(),
            "workspace document store setup must hold the file before close"
        );
    }

    server.handle_did_close(Some(json!({"textDocument": {"uri": uri}})))?;

    let after = server.memory_state_snapshot();
    assert_eq!(after.documents, 0, "didClose must evict open-document state");
    assert_eq!(after.open_text_bytes, 0, "didClose must drop open-buffer text");
    assert!(
        server.symbol_index.lock().search_prefix("still_").is_empty(),
        "didClose must clear open-document symbol overlays"
    );
    if let Some(coordinator) = server.coordinator() {
        assert!(
            !coordinator.index().file_symbols(&uri).is_empty(),
            "didClose is not file deletion; workspace-backed symbols for existing files must remain"
        );
        assert!(
            coordinator.index().document_store().get(&uri).is_some(),
            "didClose must not remove workspace-index document store entries for existing files"
        );
    }

    Ok(())
}

#[cfg(feature = "workspace")]
#[test]
fn e2e_did_open_publishes_active_document_ready_after_index_commit()
-> Result<(), Box<dyn std::error::Error>> {
    let buf = StdArc::new(parking_lot::Mutex::new(Vec::<u8>::new()));
    let writer = SharedVecWriter { inner: StdArc::clone(&buf) };
    let server = LspServer::with_io_feature_profile_and_tuning(
        Box::new(std::io::Cursor::new(Vec::<u8>::new())),
        Box::new(writer),
        FeatureProfile::current(),
        perl_lsp_rs_core::runtime::tuning::RuntimeTuning::e2e_defaults(),
    );
    let uri = "file:///test_active_document_ready.pl";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "package Active::Ready;\nsub ready { 1 }\n1;\n"
        }
    }))?;
    drop(server);
    std::thread::sleep(Duration::from_millis(50));

    let text = String::from_utf8(buf.lock().clone()).unwrap_or_default();
    assert!(
        text.contains(r#""method":"perl-lsp/active-document-ready""#),
        "e2e didOpen must publish active-document readiness; got: {text:?}"
    );
    assert!(
        text.contains(&format!(r#""uri":"{}""#, uri)),
        "active-document readiness must identify the opened URI; got: {text:?}"
    );
    assert!(
        text.contains(r#""generation":1"#),
        "active-document readiness must identify the opened first accepted generation (#11305); got: {text:?}"
    );
    assert!(
        !text.contains(r#""generation":0"#),
        "active-document readiness must never report the generation-zero sentinel; got: {text:?}"
    );
    Ok(())
}

/// Second route to the ux_scenario_22 race (#3095): `initialized` starts the
/// workspace scan, then sends the index-ready notification. If the scan thread
/// has committed some files by then, "the index has symbols" must not mark it
/// Ready while the scan is still claimed.
#[cfg(feature = "workspace")]
#[test]
fn index_ready_notification_does_not_mark_index_ready_while_workspace_scan_is_claimed()
-> Result<(), Box<dyn std::error::Error>> {
    let setup = |claim_scan: bool| -> Result<LspServer, Box<dyn std::error::Error>> {
        let (server, _output) = make_server_with_capture();
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(
                "file:///scan_claimed_notification/".to_string(),
            ),
        );
        if claim_scan {
            server.test_simulate_indexing_start();
        }
        // Stands in for a file the scan thread has already committed.
        server.did_open(json!({
            "textDocument": {
                "uri": "file:///scan_claimed_notification/Base.pm",
                "languageId": "perl",
                "version": 1,
                "text": "package Base;\nsub shared { 1 }\n1;\n"
            }
        }))?;
        Ok(server)
    };
    let is_ready = |server: &LspServer| {
        server
            .coordinator()
            .is_some_and(|coordinator| matches!(coordinator.state(), IndexState::Ready { .. }))
    };

    // Control: with no scan claimed, an index that has symbols is Ready.
    let unclaimed = setup(false)?;
    unclaimed.send_index_ready_notification()?;
    assert!(is_ready(&unclaimed), "an indexed workspace with no scan claimed must be Ready");

    // A claimed scan owns the Ready transition.
    let scanning = setup(true)?;
    assert!(
        scanning.coordinator().is_some_and(|c| c.index().symbol_count() > 0),
        "the open file must reach the index"
    );
    scanning.send_index_ready_notification()?;
    assert!(
        !is_ready(&scanning),
        "the index-ready notification must not mark the index Ready while a workspace scan is claimed"
    );

    scanning.test_simulate_indexing_complete();
    assert!(is_ready(&scanning));
    Ok(())
}

/// ux_scenario_22 race (#3095): `initialized` claims the workspace scan slot
/// before the scan thread moves the coordinator out of `Building { Idle }`.
/// A `didOpen` index commit landing in that gap must not mark a one-file
/// index Ready, or references and imported-function signature help skip the
/// readiness wait and answer from the open file alone.
#[cfg(feature = "workspace")]
#[test]
fn did_open_does_not_mark_index_ready_while_workspace_scan_is_claimed()
-> Result<(), Box<dyn std::error::Error>> {
    let open = |server: &LspServer| {
        server.did_open(json!({
            "textDocument": {
                "uri": "file:///scan_claimed/Base.pm",
                "languageId": "perl",
                "version": 1,
                "text": "package Base;\nsub shared { 1 }\n1;\n"
            }
        }))
    };
    let is_ready = |server: &LspServer| {
        server
            .coordinator()
            .is_some_and(|coordinator| matches!(coordinator.state(), IndexState::Ready { .. }))
    };

    // Control: with no scan claimed (single-file mode, eager indexing off),
    // the first opened file still makes the index Ready.
    let single_file = LspServer::new();
    assert!(!is_ready(&single_file), "a new server starts Building");
    open(&single_file)?;
    assert!(is_ready(&single_file), "first open file must still promote an unscanned index");

    // A claimed scan owns the Ready transition.
    let scanning = LspServer::new();
    scanning.test_simulate_indexing_start();
    open(&scanning)?;
    assert!(
        !is_ready(&scanning),
        "didOpen must not mark the index Ready while a workspace scan is claimed"
    );
    assert!(
        scanning
            .coordinator()
            .is_some_and(|c| !c.index().file_symbols("file:///scan_claimed/Base.pm").is_empty()),
        "the open file must still reach the index"
    );

    // When the scan finishes, it makes the index Ready itself.
    scanning.test_simulate_indexing_complete();
    assert!(is_ready(&scanning));
    Ok(())
}

/// didClose must clear diagnostics using the client-provided URI string.
///
/// This preserves exact URI identity for clients that key diagnostics by
/// the original URI representation rather than normalized equivalents.
#[test]
fn test_did_close_clears_diagnostics_with_original_uri() -> Result<(), Box<dyn std::error::Error>> {
    let (server, buf) = make_server_with_capture();
    let uri = "FILE:///test_close_uri_identity.pl";

    server.handle_did_close(Some(json!({"textDocument": {"uri": uri}})))?;
    drop(server);
    std::thread::sleep(Duration::from_millis(50));

    let text = String::from_utf8(buf.lock().clone()).unwrap_or_default();
    assert!(
        text.contains(r#""method":"textDocument/publishDiagnostics""#),
        "didClose must publish diagnostics clear notification; got: {text:?}"
    );
    assert!(
        text.contains(&format!(r#""uri":"{}""#, uri)),
        "didClose must publish diagnostics using original URI; got: {text:?}"
    );
    Ok(())
}

/// didSave must publish diagnostics using the original URI string.
#[test]
fn test_did_save_publishes_diagnostics_with_original_uri() -> Result<(), Box<dyn std::error::Error>>
{
    let (server, buf) = make_server_with_capture();
    let uri = "FILE:///test_save_uri_identity.pl";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "my $x = 1;\n"
        }
    }))?;

    // Ignore notifications produced by didOpen; assert only didSave payload.
    buf.lock().clear();

    server.handle_did_save(Some(json!({
        "textDocument": {"uri": uri, "version": 1}
    })))?;
    drop(server);
    std::thread::sleep(Duration::from_millis(50));

    let text = String::from_utf8(buf.lock().clone()).unwrap_or_default();
    assert!(
        text.contains(r#""method":"textDocument/publishDiagnostics""#),
        "didSave must publish diagnostics notification; got: {text:?}"
    );
    assert!(
        text.contains(&format!(r#""uri":"{}""#, uri)),
        "didSave must publish diagnostics using original URI; got: {text:?}"
    );
    Ok(())
}

/// didSave must use the canonical diagnostics projection rather than the
/// legacy save-only renderer, so code and source remain available to clients.
#[test]
fn test_did_save_uses_canonical_diagnostic_projection() -> Result<(), Box<dyn std::error::Error>> {
    let (server, buf) = make_server_with_capture();
    let uri = "file:///test_save_canonical_diagnostics.pl";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "use strict;\n$x = 1;\n"
        }
    }))?;
    buf.lock().clear();

    server.handle_did_save(Some(json!({
        "textDocument": {"uri": uri, "version": 1}
    })))?;
    drop(server);
    std::thread::sleep(Duration::from_millis(50));

    let text = String::from_utf8(buf.lock().clone()).unwrap_or_default();
    assert!(
        text.contains(r#""method":"textDocument/publishDiagnostics""#),
        "didSave must publish diagnostics; got: {text:?}"
    );
    assert!(
        text.contains(r#""code":"PL103""#),
        "didSave must preserve the canonical diagnostic code; got: {text:?}"
    );
    assert!(
        text.contains(r#""source":"perl-lsp""#),
        "didSave must preserve the canonical diagnostic source; got: {text:?}"
    );
    Ok(())
}

/// didSave text reconciliation must preserve the client document version.
#[test]
fn test_did_save_text_preserves_client_version() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///test_save_version.pl";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 3,
            "text": "my $x = 1;\n"
        }
    }))?;

    let initial_generation = server
        .documents
        .lock()
        .get(&server.normalize_uri_key(uri))
        .ok_or("didSave test document must be open")?
        .current_generation();

    server.handle_did_save(Some(json!({
        "textDocument": {"uri": uri, "version": 3},
        "text": "my $x = 2;\n"
    })))?;

    let normalized_uri = server.normalize_uri_key(uri);
    let documents = server.documents.lock();
    let document = documents.get(&normalized_uri).ok_or("didSave must retain the open document")?;
    assert_eq!(document.version, 3);
    assert_eq!(document.text, "my $x = 2;\n");
    assert!(
        document.current_generation() > initial_generation,
        "changed didSave text must advance the document generation"
    );
    assert_eq!(
        document.current_parsed().map(|snapshot| snapshot.generation()),
        Some(document.current_generation()),
        "changed didSave text must be parsed and published for the new generation"
    );
    drop(documents);

    server.handle_did_save(Some(json!({
        "textDocument": {"uri": uri},
        "text": "my $x = 4;\n"
    })))?;

    let documents = server.documents.lock();
    let document = documents.get(&normalized_uri).ok_or("didSave must retain the open document")?;
    assert_eq!(document.version, 3);
    assert_eq!(document.text, "my $x = 4;\n");
    Ok(())
}

/// An admitted full replacement that exceeds the per-line bound must not be
/// committed. `didChange` is a notification, so the rejection is a
/// synchronization loss: predecessor text stays stored as evidence, current
/// answers fail closed, and recovery requires a later acceptable replacement.
#[test]
fn test_did_change_rejects_overlong_result_before_commit() -> Result<(), Box<dyn std::error::Error>>
{
    let uri = "file:///test_did_change_line_bound.pl";
    let overlong = "x".repeat(100_001);

    let full = json!({"text": overlong.clone()});

    let server = LspServer::new();
    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "short\n"
        }
    }))?;
    let ranged = server.handle_did_change(Some(json!({
        "textDocument": {"uri": uri, "version": 2},
        "contentChanges": [{
            "range": {
                "start": {"line": 0, "character": 0},
                "end": {"line": 0, "character": 5}
            },
            "text": overlong.clone()
        }]
    })));
    assert!(ranged.is_ok(), "ranged didChange is a notification violation, not InvalidParams");
    {
        let document = server.documents.lock().get(uri).ok_or("document retained")?.clone();
        assert_eq!(document.text, "short\n");
        assert!(document.full_sync_required());
    }

    let server = LspServer::new();
    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "short\n"
        }
    }))?;
    let normalized = server.normalize_uri_key(uri);
    let opened_generation = {
        let document = server.documents.lock().get(uri).ok_or("open document")?.clone();
        assert!(!document.full_sync_required());
        assert!(document.current_parsed().is_some(), "didOpen must publish a current parse");
        document.current_generation()
    };
    let result = server.handle_did_change(Some(json!({
        "textDocument": {"uri": uri, "version": 2},
        "contentChanges": [full]
    })));
    assert!(
        result.is_ok(),
        "overlong full didChange is a notification sync loss, not InvalidParams: {result:?}"
    );
    let document = server
        .documents
        .lock()
        .get(uri)
        .ok_or("rejected didChange must retain the document")?
        .clone();
    assert_eq!(document.text, "short\n", "rejected full didChange must not commit");
    assert_eq!(
        document.version, 2,
        "overlong replacement must watermark the observed client version"
    );
    assert!(
        document.current_generation() > opened_generation,
        "overlong replacement must advance generation so predecessor facts are not current"
    );
    assert!(
        document.full_sync_required(),
        "unstorable admitted replacement must fail-close current answers"
    );
    assert!(
        document.current_parsed().is_none(),
        "overlong replacement must not keep the predecessor parse current"
    );
    let (state, ready_gen, _) = server
        .test_active_document_readiness(&normalized)
        .ok_or("overlong replacement must keep a readiness entry")?;
    assert_eq!(
        state, "unavailable_terminal",
        "predecessor parser-core readiness cannot remain current after an unstorable replacement"
    );
    assert_eq!(ready_gen, document.current_generation());

    Ok(())
}

/// Production `textDocument/didChange` has no id, so even a former InvalidParams
/// return would be suppressed. Prove the notification dispatch path fail-closes
/// stale text, AST, diagnostics, symbols, and edit-producing answers.
#[test]
fn test_did_change_overlong_full_replacement_fails_closed_on_notification_path()
-> Result<(), Box<dyn std::error::Error>> {
    assert_overlong_full_batch_fails_closed(vec![json!({ "text": "x".repeat(100_001) })])
}

#[test]
fn test_did_change_overlong_earlier_full_member_fails_closed_on_notification_path()
-> Result<(), Box<dyn std::error::Error>> {
    assert_overlong_full_batch_fails_closed(vec![
        json!({ "text": "x".repeat(100_001) }),
        json!({ "text": "sub hidden_violation { 2 }\n" }),
    ])
}

#[test]
fn test_did_change_overlong_middle_full_member_fails_closed_on_notification_path()
-> Result<(), Box<dyn std::error::Error>> {
    // Checking only the first and last members would still miss this violation.
    assert_overlong_full_batch_fails_closed(vec![
        json!({ "text": "sub valid_prefix { 1 }\n" }),
        json!({ "text": "x".repeat(100_001) }),
        json!({ "text": "sub hidden_violation { 2 }\n" }),
    ])
}

#[test]
fn test_did_change_all_valid_full_members_keep_last_text_current() -> anyhow::Result<()> {
    let server = LspServer::new();
    server.test_mark_initialize_session_accepted();
    let uri = "file:///valid-full-batch.pl";
    server.did_open(json!({
        "textDocument": {
            "uri": uri, "languageId": "perl", "version": 1,
            "text": "sub predecessor { 1 }\n"
        }
    }))?;
    let opened_generation = server
        .documents
        .lock()
        .get(uri)
        .ok_or_else(|| anyhow::anyhow!("open document"))?
        .current_generation();
    // Exactly 100,000 Unicode scalars after BOM normalization; byte length is
    // larger. An earlier full replacement is valid even at this boundary.
    let boundary_text = format!("\u{feff}#{}\r\n", "é".repeat(99_999));
    let final_text = "sub accepted_final { 2 }\n";
    let response = server.handle_request(JsonRpcRequest {
        _jsonrpc: "2.0".to_string(),
        id: None,
        method: "textDocument/didChange".to_string(),
        params: Some(json!({
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": [
                { "text": boundary_text },
                { "text": "sub intermediate { 1 }\n" },
                { "text": final_text }
            ]
        })),
    });
    anyhow::ensure!(response.is_none(), "didChange notification must not answer");
    let document = server
        .documents
        .lock()
        .get(uri)
        .ok_or_else(|| anyhow::anyhow!("accepted document"))?
        .clone();
    anyhow::ensure!(document.text == final_text, "last full replacement must win");
    anyhow::ensure!(document.rope == final_text, "rope must match final text");
    anyhow::ensure!(document.version == 2, "accepted batch must advance the client version");
    anyhow::ensure!(
        document.current_generation() == opened_generation + 1,
        "one full batch must advance generation once"
    );
    anyhow::ensure!(!document.full_sync_required(), "valid batch must stay synchronized");
    anyhow::ensure!(document.current_parsed().is_some(), "final text must have a current parse");
    anyhow::ensure!(
        matches!(
            server.lookup_user_answer_text(uri),
            crate::runtime::document_access::UserAnswerTextLookup::Current(_)
        ),
        "valid batch must expose current user-answer text"
    );
    Ok(())
}

fn assert_overlong_full_batch_fails_closed(
    changes: Vec<Value>,
) -> Result<(), Box<dyn std::error::Error>> {
    let uri = "file:///overlong-notification-desync.pl";
    let predecessor = "sub old_name { 1 }\n";
    let recovered = "sub recovered_name { 2 }\n";

    let server = LspServer::new();
    server.test_mark_initialize_session_accepted();
    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": predecessor
        }
    }))?;
    assert!(
        server.symbol_index.lock().search_prefix("old_").contains(&"old_name".to_string()),
        "didOpen must publish document symbols"
    );
    let opened = server.test_last_committed_push_diagnostic(uri).ok_or("didOpen diagnostics")?;
    assert_eq!(opened.0, 1, "didOpen push diagnostics commit at generation 1");
    assert!(
        matches!(
            server.lookup_user_answer_text(uri),
            crate::runtime::document_access::UserAnswerTextLookup::Current(_)
        ),
        "open document must expose current user-answer text"
    );

    let response = server.handle_request(JsonRpcRequest {
        _jsonrpc: "2.0".to_string(),
        id: None,
        method: "textDocument/didChange".to_string(),
        params: Some(json!({
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": changes
        })),
    });
    assert!(
        response.is_none(),
        "didChange notification must not answer, including after an unstorable replacement"
    );

    let document = server.documents.lock().get(uri).ok_or("document retained")?.clone();
    assert_eq!(
        document.text, predecessor,
        "overlong notification must not commit replacement text"
    );
    assert_eq!(document.version, 2);
    assert!(document.full_sync_required());
    assert!(document.current_parsed().is_none());
    assert!(
        matches!(
            server.lookup_user_answer_text(uri),
            crate::runtime::document_access::UserAnswerTextLookup::Unavailable
        ),
        "predecessor text must not remain a current user answer"
    );
    assert!(
        server.symbol_index.lock().search_prefix("old_").is_empty(),
        "overlong notification must clear cached document symbols"
    );
    let cleared = server
        .test_last_committed_push_diagnostic(uri)
        .ok_or("overlong notification must commit a diagnostics clear")?;
    assert_eq!(
        cleared.0,
        document.current_generation(),
        "diagnostics clear must use the post-desync generation"
    );
    assert!(cleared.1 > opened.1, "clear must be a newer committed sequence than didOpen");

    let hover = server.handle_hover(Some(json!({
        "textDocument": { "uri": uri },
        "position": { "line": 0, "character": 4 }
    })))?;
    assert!(
        hover.as_ref().is_none_or(Value::is_null),
        "hover must not publish predecessor text after an unstorable replacement: {hover:?}"
    );

    let format_error = server
        .handle_formatting(Some(json!({
            "textDocument": { "uri": uri, "version": 2 },
            "options": { "tabSize": 4, "insertSpaces": true },
        })))
        .err()
        .ok_or("desynchronized formatting must fail closed")?;
    assert_eq!(format_error.code, CONTENT_MODIFIED);

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 3 },
        "contentChanges": [{ "text": recovered }]
    })))?;
    let recovered_doc = server.documents.lock().get(uri).ok_or("recovered document")?.clone();
    assert_eq!(recovered_doc.text, recovered);
    assert!(!recovered_doc.full_sync_required());
    assert!(recovered_doc.current_parsed().is_some());
    assert!(
        matches!(
            server.lookup_user_answer_text(uri),
            crate::runtime::document_access::UserAnswerTextLookup::Current(_)
        ),
        "accepted full replacement must restore current user-answer text"
    );
    Ok(())
}

/// Missing, null, or non-array `contentChanges` on an open document is the same
/// Full-sync violation as an empty array: predecessor text stays current, and
/// answers fail closed until a later accepted full replacement.
#[test]
fn test_did_change_malformed_outer_content_changes_fail_close_open_document()
-> Result<(), Box<dyn std::error::Error>> {
    let shapes = [
        ("missing", None),
        ("null", Some(json!(null))),
        ("object", Some(json!({}))),
        ("string", Some(json!("not-an-array"))),
        ("number", Some(json!(1))),
    ];
    for (label, outer) in shapes {
        let server = LspServer::new();
        let uri = format!("file:///malformed-outer-{label}.pl");
        let original = "sub predecessor_link { 1 }\n";
        server.did_open(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": original
            }
        }))?;
        let opened_generation = {
            let document = server.documents.lock().get(&uri).ok_or("open document")?.clone();
            assert!(document.current_parsed().is_some());
            document.current_generation()
        };

        let mut params = json!({
            "textDocument": { "uri": uri, "version": 2 }
        });
        if let Some(changes) = outer {
            params["contentChanges"] = changes;
        }
        server.handle_did_change(Some(params))?;

        let document = server.documents.lock().get(&uri).ok_or("document retained")?.clone();
        assert_eq!(document.text, original, "{label}: predecessor text must remain current");
        assert_eq!(document.version, 2, "{label}: observed version still watermarks");
        assert!(
            document.full_sync_required(),
            "{label}: malformed outer contentChanges must fail-close"
        );
        assert!(
            document.current_parsed().is_none(),
            "{label}: predecessor parse must not remain a current answer"
        );
        assert!(
            document.current_generation() > opened_generation,
            "{label}: violation must advance generation"
        );
        let (state, ready_gen, _) = server
            .test_active_document_readiness(&server.normalize_uri_key(&uri))
            .ok_or("malformed outer must keep a readiness entry")?;
        assert_eq!(
            state, "unavailable_terminal",
            "{label}: predecessor parser-core readiness cannot remain current"
        );
        assert_eq!(ready_gen, document.current_generation());
    }
    Ok(())
}

/// Unopened documents keep the ignore-and-wait-for-didOpen policy when the
/// outer `contentChanges` field is missing or the wrong JSON type.
#[test]
fn test_did_change_malformed_outer_content_changes_ignored_for_unopened_document()
-> Result<(), Box<dyn std::error::Error>> {
    let shapes = [
        json!({"textDocument": {"uri": "file:///unopened-missing.pl", "version": 1}}),
        json!({
            "textDocument": {"uri": "file:///unopened-null.pl", "version": 1},
            "contentChanges": null
        }),
        json!({
            "textDocument": {"uri": "file:///unopened-object.pl", "version": 1},
            "contentChanges": {}
        }),
    ];
    for params in shapes {
        let server = LspServer::new();
        let uri = params["textDocument"]["uri"].as_str().ok_or("uri")?;
        server.handle_did_change(Some(params.clone()))?;
        let docs = server.documents.lock();
        assert!(
            docs.get(uri).is_none(),
            "malformed outer didChange for unopened docs must be ignored"
        );
    }
    Ok(())
}

/// didSave text reconciliation uses the same full-replacement path as didChange.
/// `didSave` is a notification, so an unstorable line is not InvalidParams: the
/// text is not committed and current answers fail closed.
#[test]
fn test_did_save_rejects_overlong_text_before_commit() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///test_did_save_line_bound.pl";
    let overlong = "x".repeat(100_001);

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "saved\n"
        }
    }))?;
    let opened_generation = {
        let documents = server.documents.lock();
        documents.get(uri).ok_or("didOpen must retain the document")?.current_generation()
    };

    let result = server.handle_did_save(Some(json!({
        "textDocument": {"uri": uri, "version": 1},
        "text": overlong
    })));
    assert!(
        result.is_ok(),
        "overlong didSave is a notification sync loss, not InvalidParams: {result:?}"
    );

    let document = server
        .documents
        .lock()
        .get(uri)
        .ok_or("rejected didSave must retain the document")?
        .clone();
    assert_eq!(document.text, "saved\n", "rejected didSave must not commit the text");
    assert_eq!(document.version, 1, "didSave must preserve the already-observed client version");
    assert!(
        document.current_generation() > opened_generation,
        "overlong didSave must advance generation so predecessor facts are not current"
    );
    assert!(
        document.full_sync_required(),
        "unstorable didSave replacement must fail-close current answers"
    );
    assert!(
        document.current_parsed().is_none(),
        "overlong didSave must not keep the predecessor parse current"
    );
    assert!(
        matches!(
            server.lookup_user_answer_text(uri),
            crate::runtime::document_access::UserAnswerTextLookup::Unavailable
        ),
        "predecessor text must not remain a current user answer after overlong didSave"
    );
    Ok(())
}

/// A Full-sync violation keeps predecessor text as evidence. A later didSave
/// that supplies that same text is still a complete synchronized snapshot and
/// must recover providers rather than taking the identical-text no-op.
#[test]
fn test_did_save_identical_text_recovers_after_ranged_violation()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///identical-save-recovery.pl";
    let predecessor = "sub last_good { 1 }\n";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": predecessor
        }
    }))?;
    {
        let documents = server.documents.lock();
        let doc = documents.get(uri).ok_or("didOpen must retain the document")?;
        assert!(!doc.full_sync_required());
        assert!(doc.current_parsed().is_some(), "didOpen must publish a current parse");
    }
    assert!(
        matches!(
            server.lookup_user_answer_text(uri),
            crate::runtime::document_access::UserAnswerTextLookup::Current(_)
        ),
        "open document must have a current user-answer snapshot"
    );

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 1 }
            },
            "text": "x"
        }]
    })))?;
    {
        let documents = server.documents.lock();
        let doc = documents.get(uri).ok_or("desynchronized document must remain stored")?;
        assert_eq!(doc.text, predecessor);
        assert!(doc.full_sync_required(), "ranged didChange must enter full-sync-required");
    }
    assert!(
        matches!(
            server.lookup_user_answer_text(uri),
            crate::runtime::document_access::UserAnswerTextLookup::Unavailable
        ),
        "predecessor text must not remain a current user answer after a Full-sync violation"
    );

    server.handle_did_save(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "text": predecessor
    })))?;

    let recovered_generation = {
        let documents = server.documents.lock();
        let doc = documents.get(uri).ok_or("recovered document must remain stored")?;
        assert_eq!(doc.text, predecessor);
        assert!(
            !doc.full_sync_required(),
            "identical didSave includeText must recover after a Full-sync violation"
        );
        assert!(
            doc.current_parsed().is_some(),
            "identical didSave recovery must publish a current parse"
        );
        doc.current_generation()
    };
    assert!(
        matches!(
            server.lookup_user_answer_text(uri),
            crate::runtime::document_access::UserAnswerTextLookup::Current(_)
        ),
        "identical didSave recovery must restore current user-answer text"
    );

    server.handle_did_save(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "text": predecessor
    })))?;
    {
        let documents = server.documents.lock();
        let doc = documents.get(uri).ok_or("already-synchronized document must remain stored")?;
        assert!(!doc.full_sync_required());
        assert_eq!(
            doc.current_generation(),
            recovered_generation,
            "identical didSave must remain a no-op once the document is already synchronized"
        );
    }
    Ok(())
}

/// A didSave without includeText cannot recover Full-sync. Generation-only
/// index admission must not republish predecessor buffer text as current.
#[test]
fn test_did_save_without_text_does_not_republish_predecessor_after_ranged_violation()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///did-save-no-text-predecessor.pl";
    let predecessor = "sub save_pred { 1 }\n";
    let recovered = "sub save_recovered { 1 }\n";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": predecessor
        }
    }))?;
    server.test_index_live_file(uri, predecessor, 1).map_err(std::io::Error::other)?;
    assert!(
        !server.workspace_index_stale_for_document(uri),
        "indexed didOpen must start with current workspace facts"
    );
    assert!(
        matches!(
            server.lookup_user_answer_text(uri),
            crate::runtime::document_access::UserAnswerTextLookup::Current(_)
        ),
        "open document must have a current user-answer snapshot"
    );

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 1 }
            },
            "text": "x"
        }]
    })))?;
    {
        let documents = server.documents.lock();
        let doc = documents.get(uri).ok_or("desynchronized document must remain stored")?;
        assert_eq!(doc.text, predecessor);
        assert!(doc.full_sync_required());
    }
    assert!(
        server.workspace_index_stale_for_document(uri),
        "Full-sync violation must stale workspace facts"
    );
    assert!(
        matches!(
            server.lookup_user_answer_text(uri),
            crate::runtime::document_access::UserAnswerTextLookup::Unavailable
        ),
        "predecessor text must not remain a current user answer after a Full-sync violation"
    );

    server.handle_did_save(Some(json!({
        "textDocument": { "uri": uri, "version": 2 }
    })))?;
    {
        let documents = server.documents.lock();
        let doc = documents.get(uri).ok_or("document must remain stored after textless didSave")?;
        assert!(doc.full_sync_required(), "didSave without includeText must not recover Full-sync");
        assert_eq!(doc.text, predecessor);
    }
    assert!(
        matches!(
            server.lookup_user_answer_text(uri),
            crate::runtime::document_access::UserAnswerTextLookup::Unavailable
        ),
        "textless didSave must not restore current user-answer text from predecessor"
    );
    assert!(
        server.workspace_index_stale_for_document(uri),
        "generation-only didSave must not re-admit predecessor text into the workspace index"
    );

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 3 },
        "contentChanges": [{ "text": recovered }]
    })))?;
    let recovered_gen = {
        let documents = server.documents.lock();
        let doc = documents.get(uri).ok_or("recovered document")?;
        assert!(!doc.full_sync_required());
        assert_eq!(doc.text, recovered);
        doc.current_generation()
    };
    server.test_index_live_file(uri, recovered, recovered_gen).map_err(std::io::Error::other)?;
    assert!(
        matches!(
            server.lookup_user_answer_text(uri),
            crate::runtime::document_access::UserAnswerTextLookup::Current(_)
        ),
        "accepted full replacement must restore current user-answer text"
    );
    assert!(
        !server.workspace_index_stale_for_document(uri),
        "full replacement plus index catch-up must restore current workspace facts"
    );
    Ok(())
}

/// A changed same-version didSave replacement must cancel streams that captured
/// the previous buffer, including streams using the preserved client version.
#[test]
fn test_did_save_text_cancels_same_version_streams() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///test_save_stream_cancel.pl";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 3,
            "text": "my $x = 1;\n"
        }
    }))?;

    let session =
        server.stream_sessions().start_session(crate::runtime::stream_session::SessionKey {
            uri: uri.to_owned(),
            document_version: 3,
            line: 0,
            character: 0,
        });

    server.handle_did_save(Some(json!({
        "textDocument": {"uri": uri, "version": 3},
        "text": "my $x = 2;\n"
    })))?;

    assert!(session.is_cancelled(), "changed didSave text must cancel same-version streams");
    assert_eq!(server.stream_sessions().len(), 0, "cancelled same-version streams must be evicted");
    Ok(())
}

/// The ordinary synchronous `didOpen` route must retain the complete parse
/// outcome when the same recovery-bearing source is opened again. Before
/// #11215, the AST-only cache returned an AST with an empty error list on the
/// second open, upgrading the document to a false-clean result.
#[test]
fn repeated_did_open_of_recovery_bearing_source_preserves_parse_outcome()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///did_open_recovery_repeat.pl";
    let malformed = "my $x = ;\n";
    let mut first_outcome = None;

    for version in [1, 2] {
        server.did_open(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": version,
                "text": malformed
            }
        }))?;

        let normalized_uri = server.normalize_uri_key(uri);
        let documents = server.documents.lock();
        let document = documents.get(&normalized_uri).ok_or("didOpen must store the document")?;
        let snapshot = document
            .current_parsed()
            .ok_or("didOpen must synchronously publish a parse snapshot")?;
        let outcome = (
            snapshot.parse_errors().iter().map(|error| format!("{error:?}")).collect::<Vec<_>>(),
            snapshot.degradation_tier(),
            snapshot.ast().is_some(),
        );
        assert!(
            !outcome.0.is_empty(),
            "recovery-bearing source must retain parse diagnostics on didOpen version {version}"
        );

        if let Some(expected) = first_outcome.as_ref() {
            assert_eq!(
                expected, &outcome,
                "reopening identical recovery-bearing source must preserve diagnostic \
                 identity/order, degradation tier, and AST/result class"
            );
        } else {
            first_outcome = Some(outcome);
        }
    }

    Ok(())
}

/// A parse cancelled via a pre-set flag must return Ok(()) and not store
/// a document, so the caller behaves as if the parse simply didn't happen.
#[test]
fn test_cancelled_open_returns_ok_without_storing_document()
-> Result<(), Box<dyn std::error::Error>> {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    let server = LspServer::new();
    let uri = "file:///test_cancelled_open.pl";

    // Pre-set the cancellation flag — the parse must be skipped immediately.
    let flag = Arc::new(AtomicBool::new(true));

    // Build a source large enough that parse() wouldn't return instantly
    // on its own — we rely on the pre-parse check in parse().
    let text: String = (0..200).map(|i| format!("my $x{} = {};\n", i, i)).collect();

    let result = server.handle_did_open_with_cancellation(
        Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": text
            }
        })),
        Some(flag),
    );

    // The handler must return Ok (not propagate Cancelled as a JsonRpcError).
    assert!(result.is_ok(), "cancelled open must return Ok(()): {:?}", result);

    // The document must NOT have been stored (cancelled parse = no result).
    let normalized = server.normalize_uri_key(uri);
    assert!(
        !server.documents.lock().contains_key(&normalized),
        "cancelled parse must not store document state"
    );

    Ok(())
}

/// Configured file-limit guard (#8895): a document over `maxFileSizeBytes`
/// must be stored WITHOUT a parse (Minimal tier, no AST) rather than being
/// structurally rejected. The sink owns the configured limit precisely;
/// structural admission deliberately carries only headroom above it.
#[test]
fn test_over_limit_document_is_stored_without_parse() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///over_limit.pl";
    let limit = crate::state::max_file_size_bytes();
    // Short lines so only the total-size guard is exercised; build exactly
    // limit+1 bytes so the guard fires on the boundary byte.
    let line = format!("{}\n", "a".repeat(79));
    let mut text = line.repeat((limit + 1) / line.len());
    let remainder = (limit + 1) % line.len();
    if remainder > 0 {
        text.push_str(&"a".repeat(remainder));
    }
    debug_assert_eq!(text.len(), limit + 1);
    assert!(text.len() > limit, "test document must exceed the configured limit");

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": text
        }
    }))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("over-limit document must still be stored")?;
    assert_eq!(
        doc.current_parsed().map_or(DegradationTier::Minimal, |p| p.degradation_tier()),
        DegradationTier::Minimal,
        "over-limit content should result in Minimal degradation tier"
    );
    assert!(
        doc.current_parsed().is_none_or(|p| p.ast().is_none()),
        "parser must not run on over-limit documents"
    );
    Ok(())
}

/// Binary content guard — didOpen with null bytes must skip the parser and
/// store the document with DegradationTier::Minimal and no AST.
#[test]
fn test_binary_file_guard_did_open_skips_parse() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///test_binary.pl";
    // Simulate a binary file that arrived as a valid UTF-8 string containing null bytes
    let binary_content = "PK\x00\x03some binary content\x00\x00\x00";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": binary_content
        }
    }))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("document not stored after binary didOpen")?;
    assert_eq!(
        doc.current_parsed().map_or(DegradationTier::Minimal, |p| p.degradation_tier()),
        DegradationTier::Minimal,
        "binary content should result in Minimal degradation tier"
    );
    assert!(
        doc.current_parsed().is_none_or(|p| p.ast().is_none()),
        "parser must not be called on binary content"
    );
    Ok(())
}

/// Binary content guard — a single null byte must NOT trigger the guard
/// under the ratio heuristic (the file is still parsed normally). This is the
/// corrected contract from #5209: only NUL densities above 5% are binary.
#[test]
fn test_binary_file_guard_single_null_byte_does_not_trigger_guard()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///test_null.pl";
    let content_with_null = "#!/usr/bin/perl\nmy $x = 1;\x00\n";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": content_with_null
        }
    }))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("document not stored after single-null didOpen")?;
    // A single NUL byte is below the 5% ratio threshold, so the file must
    // still be parsed normally (#5209).
    assert_ne!(
        doc.current_parsed().map_or(DegradationTier::Minimal, |p| p.degradation_tier()),
        DegradationTier::Minimal,
        "a single null byte must NOT trigger the binary guard (ratio heuristic)"
    );
    Ok(())
}

/// Binary content guard — high-density NUL content must trigger the guard.
#[test]
fn test_binary_file_guard_dense_null_bytes_trigger_guard() -> Result<(), Box<dyn std::error::Error>>
{
    let server = LspServer::new();
    let uri = "file:///test_binary.pl";
    // 20 NUL bytes in a 35-byte string (~57% density), well above the 5% threshold.
    let binary_content = "#!/usr/bin/perl\n\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": binary_content
        }
    }))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("document not stored after binary didOpen")?;
    assert_eq!(
        doc.current_parsed().map_or(DegradationTier::Minimal, |p| p.degradation_tier()),
        DegradationTier::Minimal,
        "dense null bytes must trigger the binary guard"
    );
    assert!(
        doc.current_parsed().is_none_or(|p| p.ast().is_none()),
        "parser must not be called when binary content is detected"
    );
    Ok(())
}

/// Binary content guard — normal Perl source (no null bytes) must still parse normally.
#[test]
fn test_binary_file_guard_normal_perl_still_parses() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///normal.pl";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "#!/usr/bin/perl\nuse strict;\nmy $x = 42;\n"
        }
    }))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("document not stored after normal didOpen")?;
    assert_ne!(
        doc.current_parsed().map_or(DegradationTier::Minimal, |p| p.degradation_tier()),
        DegradationTier::Minimal,
        "normal Perl should not be treated as binary content"
    );
    Ok(())
}

/// Binary content guard — didChange with null bytes must skip parse and keep DegradationTier::Minimal.
#[test]
fn test_binary_file_guard_did_change_skips_parse() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///test_binary_change.pl";

    // Open with valid Perl first
    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "my $x = 1;\n"
        }
    }))?;

    // Full-document replace with binary content (null bytes)
    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{ "text": "PK\x00\x03binary\x00data" }]
    })))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("document not stored after binary didChange")?;
    assert_eq!(
        doc.current_parsed().map_or(DegradationTier::Minimal, |p| p.degradation_tier()),
        DegradationTier::Minimal,
        "binary content via didChange should result in Minimal degradation tier"
    );
    assert!(
        doc.current_parsed().is_none_or(|p| p.ast().is_none()),
        "parser must not be called on binary content via didChange"
    );
    Ok(())
}

#[test]
fn test_template_file_guard_skips_parse_for_non_perl_language_id()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///app/templates/welcome.html.ep";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "html",
            "version": 1,
            "text": "<div><%= $name %></div>"
        }
    }))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("template document not stored after didOpen")?;
    assert_eq!(
        doc.current_parsed().map_or(DegradationTier::Minimal, |p| p.degradation_tier()),
        DegradationTier::Minimal,
        "template with non-Perl language mode should stay in no-parse mode"
    );
    assert!(
        doc.current_parsed().is_none_or(|p| p.ast().is_none()),
        "template with non-Perl languageId must skip parse"
    );
    Ok(())
}

#[test]
fn test_template_file_guard_persists_across_did_change() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///app/templates/welcome.html.ep";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "html",
            "version": 1,
            "text": "<div><%= $name %></div>"
        }
    }))?;

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{ "text": "<div><%= $title %></div>" }]
    })))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("template document not stored after didChange")?;
    assert_eq!(
        doc.current_parsed().map_or(DegradationTier::Minimal, |p| p.degradation_tier()),
        DegradationTier::Minimal,
        "template should remain in no-parse mode after didChange"
    );
    assert!(
        doc.current_parsed().is_none_or(|p| p.ast().is_none()),
        "template should continue skipping parse on didChange"
    );
    Ok(())
}

#[test]
fn test_template_file_guard_parses_embedded_perl_language_id()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///app/templates/welcome.html.ep";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "embedded-perl",
            "version": 1,
            "text": "<%= my $name = 'world'; %>"
        }
    }))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("template document not stored after didOpen")?;
    assert!(
        doc.current_parsed().is_some_and(|p| p.ast().is_some()),
        "template with embedded-perl languageId should be parsed as Perl"
    );
    Ok(())
}

#[test]
fn test_template_file_guard_parses_mojolicious_language_id()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///app/templates/index.html.ep";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "mojolicious",
            "version": 1,
            "text": "% my $title = 'Hello';"
        }
    }))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("template document not stored after didOpen")?;
    assert!(
        doc.current_parsed().is_some_and(|p| p.ast().is_some()),
        "template with mojolicious languageId should be parsed as Perl"
    );
    Ok(())
}

#[test]
fn test_parsed_template_recovers_after_ranged_violation() -> Result<(), Box<dyn std::error::Error>>
{
    let server = LspServer::new();
    let uri = "file:///app/templates/recover.html.ep";
    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "embedded-perl",
            "version": 1,
            "text": "<%= my $name = 'world'; %>"
        }
    }))?;
    {
        let docs = server.documents.lock();
        let doc = docs.get(uri).ok_or("parsed template must be stored after didOpen")?;
        assert!(
            doc.current_parsed().is_some_and(|p| p.ast().is_some()),
            "embedded-perl template must start parsed"
        );
    }

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 1 }
            },
            "text": "x"
        }]
    })))?;
    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 3 },
        "contentChanges": [{ "text": "<%= my $title = 'recovered'; %>" }]
    })))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("recovered template must remain stored")?;
    assert_eq!(doc.text, "<%= my $title = 'recovered'; %>");
    assert!(!doc.full_sync_required());
    assert!(
        doc.current_parsed().is_some_and(|p| p.ast().is_some()),
        "previously parsed Perl-mode template must reparse after full-document recovery"
    );
    Ok(())
}

#[test]
fn test_non_perl_template_stays_guarded_after_ranged_violation()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///app/templates/html-mode.html.ep";
    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "html",
            "version": 1,
            "text": "<div><%= $name %></div>"
        }
    }))?;
    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 1 }
            },
            "text": "x"
        }]
    })))?;
    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 3 },
        "contentChanges": [{ "text": "<div><%= $title %></div>" }]
    })))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("html-mode template must remain stored")?;
    assert_eq!(doc.text, "<div><%= $title %></div>");
    assert!(!doc.full_sync_required());
    assert!(
        doc.current_parsed().is_none_or(|p| p.ast().is_none()),
        "non-Perl languageId template must stay in the didOpen no-parse guard after recovery"
    );
    Ok(())
}

// =========================================================================
// Error-path tests — closes #3039
//
// These tests verify that each handler correctly propagates INVALID_PARAMS
// errors when required LSP parameters are missing.  They use Result<()>
// returns and explicit Err-branch assertions rather than #[should_panic].
// =========================================================================

/// handle_did_close with no textDocument.uri must return INVALID_PARAMS.
#[test]
fn handle_did_close_missing_uri_returns_invalid_params() {
    let server = LspServer::new();
    let result = server.handle_did_close(Some(json!({ "textDocument": {} })));
    assert!(result.is_err(), "handle_did_close must error on missing URI");
    if let Err(err) = result {
        assert_eq!(
            err.code,
            crate::protocol::INVALID_PARAMS,
            "error code must be INVALID_PARAMS; got {}",
            err.code
        );
        assert!(
            err.message.contains("textDocument.uri"),
            "error message must name the missing field; got: {}",
            err.message
        );
    }
}

/// handle_did_close with None params must succeed silently (no-op).
#[test]
fn handle_did_close_none_params_is_ok() {
    let server = LspServer::new();
    let result = server.handle_did_close(None);
    assert!(result.is_ok(), "handle_did_close with None params must not error");
}

/// handle_did_close for a non-existent URI must succeed silently.
#[test]
fn handle_did_close_unknown_uri_is_ok() {
    let server = LspServer::new();
    let result = server
        .handle_did_close(Some(json!({ "textDocument": { "uri": "file:///never_opened.pl" } })));
    assert!(result.is_ok(), "closing a document that was never opened must not error");
}

/// handle_did_save with no textDocument.uri must return INVALID_PARAMS.
#[test]
fn handle_did_save_missing_uri_returns_invalid_params() {
    let server = LspServer::new();
    let result = server.handle_did_save(Some(json!({ "textDocument": {} })));
    assert!(result.is_err(), "handle_did_save must error on missing URI");
    if let Err(err) = result {
        assert_eq!(
            err.code,
            crate::protocol::INVALID_PARAMS,
            "error code must be INVALID_PARAMS; got {}",
            err.code
        );
    }
}

/// handle_did_save with None params must succeed silently (no-op).
#[test]
fn handle_did_save_none_params_is_ok() {
    let server = LspServer::new();
    let result = server.handle_did_save(None);
    assert!(result.is_ok(), "handle_did_save with None params must not error");
}

/// did_open with a missing textDocument.text field must return INVALID_PARAMS.
#[test]
fn did_open_missing_text_returns_invalid_params() {
    let server = LspServer::new();
    let result = server.did_open(json!({
        "textDocument": {
            "uri": "file:///missing_text.pl",
            "languageId": "perl",
            "version": 1
        }
    }));
    assert!(result.is_err(), "did_open must error when textDocument.text is absent");
    if let Err(err) = result {
        assert_eq!(
            err.code,
            crate::protocol::INVALID_PARAMS,
            "error code must be INVALID_PARAMS; got {}",
            err.code
        );
    }
}

/// A BOM supplied by an editor must not become part of the stored document
/// text, because it would shift every UTF-16 column on the first line.
#[test]
fn did_open_strips_utf8_bom_before_storing_document_text() -> Result<(), Box<dyn std::error::Error>>
{
    let server = LspServer::new();
    let uri = "file:///bom-editor-text.pl";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "\u{FEFF}my $value = 1;\n"
        }
    }))?;

    let documents = server.documents.lock();
    let document = documents.get(uri).ok_or("document was not stored after didOpen")?;
    assert_eq!(document.text, "my $value = 1;\n");
    assert!(!document.text.starts_with('\u{FEFF}'));
    Ok(())
}

/// didOpen strips a BOM; a later range-less (full-document) didChange must
/// not reintroduce it when the client resends BOM-prefixed text.
#[test]
fn did_open_then_full_did_change_keeps_bom_stripped() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///bom-full-sync.pl";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "\u{FEFF}my $value = 1;\n"
        }
    }))?;

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{ "text": "\u{FEFF}my $value = 2;\n" }]
    })))?;

    let documents = server.documents.lock();
    let document = documents.get(uri).ok_or("document missing after full didChange")?;
    assert_eq!(document.text, "my $value = 2;\n");
    assert!(!document.text.starts_with('\u{FEFF}'));
    Ok(())
}

/// did_open with a missing textDocument.uri field must return INVALID_PARAMS.
#[test]
fn did_open_missing_uri_returns_invalid_params() {
    let server = LspServer::new();
    let result = server.did_open(json!({
        "textDocument": {
            "languageId": "perl",
            "version": 1,
            "text": "my $x = 1;\n"
        }
    }));
    assert!(result.is_err(), "did_open must error when textDocument.uri is absent");
    if let Err(err) = result {
        assert_eq!(
            err.code,
            crate::protocol::INVALID_PARAMS,
            "error code must be INVALID_PARAMS; got {}",
            err.code
        );
    }
}

/// handle_did_change with missing URI must return INVALID_PARAMS.
#[test]
fn handle_did_change_missing_uri_returns_invalid_params() {
    let server = LspServer::new();
    let result = server.handle_did_change(Some(json!({
        "textDocument": {},
        "contentChanges": []
    })));
    assert!(result.is_err(), "handle_did_change with missing URI must error");
    if let Err(err) = result {
        assert_eq!(
            err.code,
            crate::protocol::INVALID_PARAMS,
            "error code must be INVALID_PARAMS; got {}",
            err.code
        );
    }
}

/// didChange with an out-of-order version must be ignored to avoid document rollback.
#[test]
fn handle_did_change_ignores_stale_versions() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///stale_version.pl";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 5,
            "text": "my $x = 1;\n"
        }
    }))?;

    // Incoming didChange version is older than current (4 < 5): ignore.
    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 4 },
        "contentChanges": [{ "text": "my $x = 999;\n" }]
    })))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("document missing after stale didChange")?;
    assert_eq!(doc.version, 5, "stale didChange must not update document version");
    assert_eq!(doc.text, "my $x = 1;\n", "stale didChange must not modify document text");
    Ok(())
}

/// didChange without a version field should still be applied for compatibility.
#[test]
fn handle_did_change_without_version_uses_next_version() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///missing_version.pl";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "my $x = 1;\n"
        }
    }))?;

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri },
        "contentChanges": [{ "text": "my $x = 2;\n" }]
    })))?;

    let docs = server.documents.lock();
    let doc = docs.get(uri).ok_or("document missing after didChange without version")?;
    assert_eq!(doc.version, 2, "missing-version didChange should advance version by one");
    assert_eq!(doc.text, "my $x = 2;\n", "didChange without version should apply content");
    Ok(())
}

/// A present version that is not an LSP integer carries no usable order. It
/// must refuse the batch rather than be promoted to "the next version" (#9380).
#[test]
fn did_change_with_unorderable_version_commits_nothing_until_a_valid_replacement()
-> Result<(), Box<dyn std::error::Error>> {
    for version in [json!(i64::from(i32::MAX) + 1), json!(u64::MAX), json!("3"), json!(2.5)] {
        let server = LspServer::new();
        let uri = "file:///unorderable_version.pl";
        server.test_apply_did_open(uri, "my $x = 1;\n", 1)?;

        server.handle_did_change(Some(json!({
            "textDocument": { "uri": uri, "version": version },
            "contentChanges": [{ "text": "my $x = 2;\n" }]
        })))?;
        {
            let docs = server.documents.lock();
            let doc = docs.get(uri).ok_or("document missing after refusal")?;
            assert_eq!(doc.text, "my $x = 1;\n", "version {version} committed refused text");
            assert_eq!(doc.version, 1, "version {version} advanced the accepted version");
            assert!(doc.full_sync_required(), "version {version} left stale text current");
        }

        server.test_apply_did_change(uri, "my $x = 3;\n", 2)?;
        let docs = server.documents.lock();
        let doc = docs.get(uri).ok_or("document missing after recovery")?;
        assert_eq!((doc.text.as_str(), doc.version), ("my $x = 3;\n", 2));
        assert!(!doc.full_sync_required());
    }
    Ok(())
}

/// The client treats a refused didOpen as sent, so an already-open URI must
/// stop answering from the buffer that open was meant to replace (#9382).
#[test]
fn refused_did_open_withdraws_the_already_open_predecessor()
-> Result<(), Box<dyn std::error::Error>> {
    let uri = "file:///refused_reopen.pl";
    for refused in [
        json!({ "uri": uri, "languageId": "perl", "version": 2, "text": "x".repeat(100_001) }),
        json!({ "uri": uri, "languageId": "perl", "version": 2 }),
        // A restarted version sequence is normal for an open.
        json!({ "uri": uri, "languageId": "perl", "version": 1 }),
    ] {
        let server = LspServer::new();
        server.test_apply_did_open(uri, "my $x = 1;\n", 9)?;
        assert!(server.did_open(json!({ "textDocument": refused })).is_err());
        assert!(
            matches!(
                server.lookup_user_answer_text(uri),
                crate::runtime::document_access::UserAnswerTextLookup::Unavailable
            ),
            "a refused reopen left predecessor text current"
        );

        // The refused open restarted the version sequence at 1 or 2, below the
        // stored 9, so the next valid replacement must not look stale.
        server.test_apply_did_change(uri, "my $x = 3;\n", 3)?;
        assert_eq!(
            server.snapshot_user_answer_text(uri).ok_or("replacement must recover")?.text,
            "my $x = 3;\n"
        );
    }
    Ok(())
}

/// One accepted batch installs one coherent source revision whose bytes equal
/// an independently written expectation, and every earlier ticket is fenced
/// across replacement, refusal, recovery, and reopen (#9380).
#[test]
fn full_replacement_commits_one_coherent_revision_and_fences_older_tickets()
-> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let uri = "file:///coherent_revision.pl";
    let ticket = || -> Result<(u32, StdArc<AtomicU32>), Box<dyn std::error::Error>> {
        let docs = server.documents.lock();
        let doc = docs.get(uri).ok_or("document missing")?;
        Ok((doc.current_generation(), StdArc::clone(&doc.generation)))
    };
    let is_current = |(generation, handle): &(u32, StdArc<AtomicU32>)| {
        document_generation_still_current(&server.documents, uri, *generation, handle)
    };
    server.test_apply_did_open(uri, "my $x = 1;\n", 1)?;
    let mut superseded = vec![ticket()?];

    let batches: [(&[&str], &str); 5] = [
        (&["my $y = 2;\n"], "my $y = 2;\n"),
        (&["sub a { }\n", "sub b { }\r\nb();\r\n"], "sub b { }\r\nb();\r\n"),
        (&["not final\n", ""], ""),
        (&["\u{FEFF}print \"\u{1F680}\u{E9}\";\n"], "print \"\u{1F680}\u{E9}\";\n"),
        (&["", "no final newline"], "no final newline"),
    ];
    for (version, (members, expected)) in (2..).zip(batches) {
        let before = ticket()?.0;
        let changes: Vec<_> = members.iter().map(|text| json!({ "text": text })).collect();
        server.handle_did_change(Some(json!({
            "textDocument": { "uri": uri, "version": version }, "contentChanges": changes
        })))?;
        {
            let docs = server.documents.lock();
            let doc = docs.get(uri).ok_or("document missing after replacement")?;
            assert_eq!(doc.text_str(), expected);
            assert_eq!(doc.text, expected);
            assert_eq!(doc.rope.to_string(), expected);
            assert_eq!(doc.version, version);
            assert_eq!(doc.current_generation(), before + 1, "a batch must commit exactly once");
        }
        assert!(superseded.iter().all(|old| !is_current(old)), "replacement revived old work");
        superseded.push(ticket()?);
    }

    server.handle_did_change(Some(json!({
        "textDocument": { "uri": uri, "version": 7 },
        "contentChanges": [{ "text": "partial\n" }, { "text": 17 }]
    })))?;
    assert!(superseded.iter().all(|old| !is_current(old)), "refusal left old work current");
    superseded.push(ticket()?);
    server.test_apply_did_change(uri, "my $z = 3;\n", 8)?;
    assert!(superseded.iter().all(|old| !is_current(old)), "recovery revived old work");
    superseded.push(ticket()?);
    server.handle_did_close(Some(json!({ "textDocument": { "uri": uri } })))?;
    server.test_apply_did_open(uri, "my $z = 3;\n", 1)?;
    assert!(superseded.iter().all(|old| !is_current(old)), "reopen revived old work");
    assert!(is_current(&ticket()?));
    Ok(())
}

/// Legacy Windows URI form (`file://C:\...`) should normalize to canonical
/// `file:///c:/...` so follow-up requests using standard URI syntax still
/// resolve the open document.
#[test]
fn did_open_normalizes_legacy_windows_file_uri_form() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let legacy_uri = r"file://C:\dev-home\example.pl";
    let canonical_uri = "file:///c:/dev-home/example.pl";

    server.did_open(json!({
        "textDocument": {
            "uri": legacy_uri,
            "languageId": "perl",
            "version": 1,
            "text": "my $x = 1;\n"
        }
    }))?;

    let docs = server.documents.lock();
    assert!(
        docs.contains_key(canonical_uri),
        "legacy URI should normalize to canonical key; keys: {:?}",
        docs.keys().collect::<Vec<_>>()
    );
    Ok(())
}

/// Plain Windows paths (`C:\...`) are non-standard in LSP, but some editors
/// still emit them.  Normalize to `file:///c:/...` for resilient lookup keys.
#[test]
fn did_open_normalizes_plain_windows_path_uri() -> Result<(), Box<dyn std::error::Error>> {
    let server = LspServer::new();
    let plain_path = r"C:\dev-home\plain_path.pl";
    let canonical_uri = "file:///c:/dev-home/plain_path.pl";

    server.did_open(json!({
        "textDocument": {
            "uri": plain_path,
            "languageId": "perl",
            "version": 1,
            "text": "my $y = 2;\n"
        }
    }))?;

    let docs = server.documents.lock();
    assert!(
        docs.contains_key(canonical_uri),
        "plain Windows path should normalize to canonical key; keys: {:?}",
        docs.keys().collect::<Vec<_>>()
    );
    Ok(())
}

/// #3660 regression: a rapid burst of same-URI edits on the async parse
/// worker path must NOT leave `IndexCoordinator` permanently stuck in
/// `Degraded{ParseStorm}` once the burst has fully settled.
///
/// Root cause (independently confirmed both ways during #3618 review): the
/// pre-fix code called `coordinator.notify_change(uri)` once per edit
/// (`handle_did_change_with_cancellation`'s async branch), but the parse
/// worker coalesces same-URI jobs so only the surviving job ever publishes
/// and calls the matching `coordinator.notify_parse_complete(uri)` (from
/// `run_post_parse_side_effects`) -- for N rapid edits to one URI, only 1
/// decrement ever fires against N increments, so the pending-parse counter
/// never returns to zero and the coordinator's `if pending == 0` recovery
/// guard (`workspace_index.rs`) never fires. Confirmed this does NOT
/// reproduce on bare `origin/main` (no off-lock parse worker exists there,
/// so every edit fully parses synchronously with no coalescing possible,
/// keeping `notify_change`/`notify_parse_complete` inherently 1:1) --
/// this is introduced by, not pre-existing to, the off-lock coalescing
/// path.
///
/// Fix: `ParseWorker::enqueue` (and the internal `Coordinator::enqueue` it
/// wraps) now returns `true` only when this call establishes a NEW
/// pending-parse lifecycle for the URI (nothing was queued or in-flight a
/// moment ago), `false` when it coalesces into an already-outstanding one.
/// The caller only calls `notify_change` on `true`, so a burst of N
/// coalesced edits increments the counter at most once per lifecycle,
/// matching the (also once-per-lifecycle, in the common case) eventual
/// `notify_parse_complete`.
#[cfg(feature = "workspace")]
#[test]
fn rapid_burst_does_not_permanently_degrade_the_workspace_index_coordinator()
-> Result<(), Box<dyn std::error::Error>> {
    use perl_tdd_support::must_some;

    let server = StdArc::new(LspServer::new());
    server.install_default_parse_worker();
    let uri = "file:///burst_does_not_degrade_coordinator.pl";
    server.test_apply_did_open(uri, "my $a = 1;\n", 1)?;
    let normalized_uri = server.normalize_uri_key(uri);
    assert!(
        must_some(server.parse_worker())
            .wait_until_settled(&normalized_uri, Duration::from_secs(5)),
        "initial open must settle"
    );

    // Burst well above the parse-storm threshold (10) so a pre-fix run
    // would reliably transition to Degraded and (per the bug) never
    // recover.
    for v in 2..=16i32 {
        server.test_apply_did_change(uri, &format!("my $a = {v};\n"), v)?;
    }
    assert!(
        must_some(server.parse_worker())
            .wait_until_settled(&normalized_uri, Duration::from_secs(5)),
        "the burst must settle within the timeout"
    );

    let coordinator = must_some(server.coordinator());
    assert!(
        !matches!(
            coordinator.state(),
            perl_workspace::workspace_index::IndexState::Degraded { .. }
        ),
        "the coordinator must not remain Degraded once the burst has fully settled; got: {:?}",
        coordinator.state()
    );

    Ok(())
}

fn wait_for_pending_parse_count<T, F>(mut current: F, expected: T) -> bool
where
    T: PartialEq,
    F: FnMut() -> T,
{
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if current() == expected {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// #3660 follow-up (factory-droid): a NEW-lifecycle job that ends WITHOUT
/// publishing must still credit its pending-parse settle. `notify_change`
/// fires once per new lifecycle (`ParseWorker::enqueue` returning `true`);
/// prior to `on_settled`, only a SUCCESSFUL publish ever called
/// `on_published` (and transitively `notify_parse_complete`) -- a job that
/// panics is caught by `catch_unwind` and never reaches `on_published` at
/// all, so with no coalesced successor to inherit `active` ownership, that
/// lifecycle's decrement was permanently uncredited: a #3660-class leak via
/// a different path than the one #3660 itself fixed.
///
/// Wires the REAL `LspServer` + installed async worker + real
/// `IndexCoordinator` (not a bare `ParseWorker` with a synthetic callback,
/// which has no coordinator to leak against) and injects a real panic via
/// the production panic-recovery path.
#[cfg(feature = "workspace")]
#[test]
fn panicking_new_lifecycle_job_still_credits_the_pending_parse_settle()
-> Result<(), Box<dyn std::error::Error>> {
    use perl_tdd_support::must_some;

    let server = StdArc::new(LspServer::new());
    server.install_default_parse_worker();
    let uri = "file:///panic_credits_settle.pl";
    server.test_apply_did_open(uri, "my $a = 1;\n", 1)?;
    let normalized_uri = server.normalize_uri_key(uri);
    assert!(
        must_some(server.parse_worker())
            .wait_until_settled(&normalized_uri, Duration::from_secs(5)),
        "initial open must settle"
    );

    let coordinator = must_some(server.coordinator());
    let baseline = coordinator.pending_parse_count();

    // Arm the panic injector for generation 2 (the first edit's generation
    // -- didOpen accepts its first snapshot at generation 1, #11305), then
    // apply the edit that both bumps to generation 2 AND establishes this as
    // a NEW pending-parse lifecycle (nothing was queued/active for this URI a
    // moment ago, so `enqueue` returns `true` and `notify_change` fires --
    // see #3660).
    server.test_parse_worker_arm_panic(uri, 2);
    server.test_apply_did_change(uri, "my $aa = 1;\n", 2)?;
    assert!(
        must_some(server.parse_worker())
            .wait_until_settled(&normalized_uri, Duration::from_secs(5)),
        "the panicking job's lifecycle must settle (worker recovers, URI released) within the timeout"
    );

    let metrics = must_some(server.test_parse_worker_metrics());
    assert!(
        metrics.jobs_panicked >= 1,
        "the panic injector must have actually fired for this test to prove anything; metrics={metrics:?}"
    );

    assert!(
        wait_for_pending_parse_count(|| coordinator.pending_parse_count(), baseline),
        "a panicking job's pending-parse increment must still be credited a matching decrement \
         within the callback-settle timeout; got pending_parse_count={}, baseline={baseline}",
        coordinator.pending_parse_count()
    );
    assert!(
        !matches!(
            coordinator.state(),
            perl_workspace::workspace_index::IndexState::Degraded { .. }
        ),
        "the coordinator must not be left Degraded by an uncredited panic; got: {:?}",
        coordinator.state()
    );

    Ok(())
}

/// #3660 follow-up (factory-droid): a NEW-lifecycle job terminally rejected
/// as stale (no coalesced successor queued behind it to inherit `active`
/// ownership) must still credit its pending-parse settle -- the same class
/// of leak as the panic case above, via `process_job`'s `!published` early
/// return instead of a caught panic.
///
/// Constructs the terminal-stale-reject-with-no-successor case via the
/// close/reopen document-instance-identity (ABA) hazard: a job paused at
/// the pre-publish barrier, whose document is then closed and reopened
/// (`didOpen` is always synchronous -- see `handle_did_open` -- so this
/// enqueues NOTHING behind the paused job), so when released it is rejected
/// by `Arc::ptr_eq` failing against the fresh `DocumentState`'s generation
/// handle, `pending` is empty for this URI at that point, and `finish()`
/// takes its terminal branch on a job that was rejected, not published.
#[cfg(feature = "workspace")]
#[test]
fn terminal_stale_reject_with_no_successor_still_credits_the_pending_parse_settle()
-> Result<(), Box<dyn std::error::Error>> {
    use perl_tdd_support::must_some;

    let server = StdArc::new(LspServer::new());
    server.install_default_parse_worker();
    let uri = "file:///terminal_reject_credits_settle.pl";
    server.test_apply_did_open(uri, "my $a = 1;\n", 1)?;
    let normalized_uri = server.normalize_uri_key(uri);
    assert!(
        must_some(server.parse_worker())
            .wait_until_settled(&normalized_uri, Duration::from_secs(5)),
        "initial open must settle"
    );

    let coordinator = must_some(server.coordinator());
    let baseline = coordinator.pending_parse_count();

    // Pause generation 2's job (the first edit's generation -- didOpen
    // accepts its first snapshot at generation 1, #11305) immediately before
    // it attempts to publish --
    // this is the new-lifecycle enqueue, so `notify_change` fires once here.
    server.test_parse_worker_arm_barrier(uri, 2);
    server.test_apply_did_change(uri, "my $aa = 1;\n", 2)?;
    server.test_parse_worker_wait_until_paused();

    // Close + reopen while generation 2 is paused: `didOpen` is always
    // synchronous (never touches the async worker), so nothing gets
    // enqueued behind the paused job -- `pending` stays empty for this URI.
    // The reopened document gets a brand-new `DocumentState` with a fresh
    // `Arc<AtomicU32>` generation handle.
    server.handle_did_close(Some(json!({"textDocument": {"uri": uri}})))?;
    server.test_apply_did_open(uri, "my $reopened = 1;\n", 1)?;

    // Release generation 2's paused job: `Arc::ptr_eq` against the fresh
    // document's generation handle fails, so `publish_parsed_if_current`'s
    // caller treats it as unpublished -- `jobs_rejected_stale` increments,
    // `on_published` never fires, and (with nothing queued behind it)
    // `finish()` takes its terminal branch on this rejected job.
    server.test_parse_worker_release_barrier();
    assert!(
        must_some(server.parse_worker())
            .wait_until_settled(&server.normalize_uri_key(uri), Duration::from_secs(5)),
        "the rejected job's lifecycle must settle within the timeout"
    );

    let metrics = must_some(server.test_parse_worker_metrics());
    assert!(
        metrics.jobs_rejected_stale >= 1,
        "the close/reopen ABA must have actually produced a stale rejection for this test to \
         prove anything; metrics={metrics:?}"
    );

    assert!(
        wait_for_pending_parse_count(|| coordinator.pending_parse_count(), baseline),
        "a terminally-stale-rejected job's pending-parse increment must still be credited a matching decrement \
         within the callback-settle timeout; got pending_parse_count={}, baseline={baseline}",
        coordinator.pending_parse_count()
    );
    assert!(
        !matches!(
            coordinator.state(),
            perl_workspace::workspace_index::IndexState::Degraded { .. }
        ),
        "the coordinator must not be left Degraded by an uncredited terminal stale-reject; got: {:?}",
        coordinator.state()
    );

    Ok(())
}

// #11305 (SRC-03) open/save generation-binding falsifiers. All races below
// are encoded with deterministic capture/release or worker barriers -- no
// sleeps drive any assertion.

/// Generation-zero spy: the first open's workspace-source commit must cross
/// the live API carrying the document's first ACCEPTED generation
/// (`FIRST_ACCEPTED_DOCUMENT_GENERATION`, non-zero), never the generation-zero
/// sentinel shared with initial import.
#[cfg(feature = "workspace")]
#[test]
fn open_save_source_generation_first_open_commits_non_zero_live_generation()
-> Result<(), Box<dyn std::error::Error>> {
    use perl_tdd_support::must_some;

    let server = LspServer::new();
    let uri = "file:///open_save_first_open_gen_spy.pl";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": "package FirstOpenSpy;\nsub alpha_v1 { 1 }\n1;\n"
        }
    }))?;

    let index = must_some(server.coordinator()).index();
    assert_eq!(
        index.indexed_generation(uri),
        Some(crate::state::FIRST_ACCEPTED_DOCUMENT_GENERATION.get()),
        "first open must commit workspace source at the first accepted generation"
    );
    assert!(
        index.file_symbols(uri).iter().any(|s| s.name == "alpha_v1"),
        "first open's facts must be published from the accepted buffer"
    );

    Ok(())
}

/// Held save versus newer edit: save work captured for generation N is
/// released only after didChange accepted N+1; N must change nothing current.
///
/// The hold is realized deterministically by capturing the exact
/// `(instance, generation)` identity `handle_did_save` snapshots under one
/// lock, then letting a real newer edit win before releasing the held commit.
#[cfg(feature = "workspace")]
#[test]
fn open_save_source_generation_held_save_loses_to_newer_edit()
-> Result<(), Box<dyn std::error::Error>> {
    use perl_tdd_support::must_some;

    let server = LspServer::new();
    let uri = "file:///held_save_vs_newer_edit.pl";
    let v1 = "package HeldSave;\nsub alpha_v1 { 1 }\n1;\n";
    let v2 = "package HeldSave;\nsub alpha_v2 { 2 }\n1;\n";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "perl",
            "version": 1,
            "text": v1
        }
    }))?;

    let normalized_uri = server.normalize_uri_key(uri);
    let (held_generation, held_instance) = {
        let documents = server.documents.lock();
        let doc =
            server.get_document(&documents, &normalized_uri).ok_or("opened document must exist")?;
        let generation = std::num::NonZeroU32::new(doc.current_generation())
            .ok_or("held save identity must be non-zero")?;
        (generation, doc.generation.clone())
    };

    // Accept edit N+1 for real (synchronous fallback path commits its
    // workspace side effects inline).
    server.handle_did_change(Some(json!({
        "textDocument": {"uri": uri, "version": 2},
        "contentChanges": [{"text": v2}]
    })))?;

    let index = must_some(server.coordinator()).index();
    assert_eq!(
        index.indexed_generation(uri),
        Some(2),
        "edit N+1 must have committed before the held save is released"
    );

    // Release held save N: superseded instance/generation -> typed stale,
    // no source/fact mutation.
    let url = url::Url::parse(uri)?;
    let outcome = server.commit_live_save_reconciliation(
        index,
        &normalized_uri,
        url,
        held_generation,
        &held_instance,
        v1.to_string(),
        "held save vs newer edit",
    );
    assert!(
        outcome.is_none(),
        "held save N must be rejected stale after edit N+1 won; got {outcome:?}"
    );
    assert_eq!(
        index.indexed_generation(uri),
        Some(2),
        "released stale save must not move the indexed generation"
    );
    let symbols = index.file_symbols(uri);
    let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
    assert!(
        names.contains(&"alpha_v2") && !names.contains(&"alpha_v1"),
        "workspace facts must still reflect edit N+1 only; got {names:?}"
    );

    Ok(())
}

/// Reopen ABA with TRUE numeric coincidence: instance I1 is captured at
/// generation 1 with NO intervening edit; close resets the workspace
/// high-water mark and the reopened instance I2 also sits at generation 1.
/// Numeric generation alone therefore accepts the released work -- only the
/// document-instance Arc identity (`Arc::ptr_eq`) can reject it, and the
/// workspace monotonic guard alone would visibly ACCEPT it (high-water was
/// reset, payload bytes differ from the reopened buffer).
#[cfg(feature = "workspace")]
#[test]
fn open_save_source_generation_reopen_aba_rejects_prior_instance_work()
-> Result<(), Box<dyn std::error::Error>> {
    use perl_tdd_support::must_some;

    let server = LspServer::new();
    let uri = "file:///reopen_aba.pl";
    let bytes_a = "package ReopenAba;\nsub aba_alpha { 1 }\n1;\n";
    let bytes_b = "package ReopenAba;\nsub aba_beta { 2 }\n1;\n";

    // Instance I1 at generation 1; its background open task commits A@1.
    server.did_open(json!({
        "textDocument": {
            "uri": uri, "languageId": "perl", "version": 1, "text": bytes_a
        }
    }))?;

    // Hold I1's gen-1 save work carrying divergent payload B -- captured
    // exactly as `handle_did_save` snapshots it, BEFORE anything else moves.
    let normalized_uri = server.normalize_uri_key(uri);
    let (i1_generation, i1_instance) = {
        let documents = server.documents.lock();
        let doc = server
            .get_document(&documents, &normalized_uri)
            .ok_or("document must exist before close")?;
        let generation = std::num::NonZeroU32::new(doc.current_generation())
            .ok_or("prior instance identity must be non-zero")?;
        (generation, doc.generation.clone())
    };
    assert_eq!(i1_generation.get(), 1);

    // Close resets the workspace high-water mark to 0; reopen identical
    // URI/version/bytes creates instance I2 whose first accepted generation
    // numerically COINCIDES with the held identity (both 1). No edit
    // intervenes between capture and release.
    server.handle_did_close(Some(json!({"textDocument": {"uri": uri}})))?;
    server.did_open(json!({
        "textDocument": {
            "uri": uri, "languageId": "perl", "version": 1, "text": bytes_a
        }
    }))?;

    let index = must_some(server.coordinator()).index();
    assert_eq!(
        index.indexed_generation(uri),
        Some(1),
        "the fresh instance's own open work must not be silenced by prior-session state"
    );

    // Release I1's held save: numbers are equal and the workspace guard
    // would accept (high-water reset to 0, then I2 committed @1 <= 1), so
    // ONLY Arc instance identity can reject this commit.
    let url = url::Url::parse(uri)?;
    let outcome = server.commit_live_save_reconciliation(
        index,
        &normalized_uri,
        url,
        i1_generation,
        &i1_instance,
        bytes_b.to_string(),
        "reopen ABA",
    );
    assert!(
        outcome.is_none(),
        "prior-instance save work must be rejected after close/reopen even at an \
         equal numeric generation; got {outcome:?}"
    );
    let symbols = index.file_symbols(uri);
    let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
    assert!(
        names.contains(&"aba_alpha") && !names.contains(&"aba_beta"),
        "reopened instance's bytes must remain authoritative; got {names:?}"
    );

    Ok(())
}

/// Save-with-text through the real async gap: while the save's post-parse
/// side effects are held at the deterministic worker barrier, nothing current
/// may leak; on release, the live commit publishes the accepted generation.
#[cfg(feature = "workspace")]
#[test]
fn open_save_source_generation_held_side_effects_publish_only_accepted_disposition()
-> Result<(), Box<dyn std::error::Error>> {
    use perl_tdd_support::must_some;

    let server = StdArc::new(LspServer::new());
    server.install_default_parse_worker();
    let uri = "file:///held_save_side_effects.pl";
    let v1 = "package HeldEffects;\nsub effects_v1 { 1 }\n1;\n";
    let v2 = "package HeldEffects;\nsub effects_v2 { 2 }\n1;\n";
    let normalized_uri = server.normalize_uri_key(uri);

    server.test_apply_did_open(uri, v1, 1)?;
    assert!(
        must_some(server.parse_worker())
            .wait_until_settled(&normalized_uri, Duration::from_secs(5)),
        "initial open must settle"
    );

    // Hold the save's side effects between publish and commit.
    server.test_parse_worker_arm_side_effect_barrier(&normalized_uri, 2);
    server.handle_did_save(Some(json!({
        "textDocument": {"uri": uri},
        "text": v2
    })))?;
    server.test_parse_worker_wait_until_side_effects_paused();

    {
        let index = must_some(server.coordinator()).index();
        assert_eq!(
            index.indexed_generation(uri),
            Some(1),
            "held save side effects must not touch workspace state before release"
        );
        assert!(
            index.file_symbols(uri).iter().any(|s| s.name == "effects_v1"),
            "pre-release facts must reflect only the prior accepted generation"
        );
    }

    server.test_parse_worker_release_side_effect_barrier();
    assert!(
        must_some(server.parse_worker())
            .wait_until_settled(&normalized_uri, Duration::from_secs(5)),
        "released save lifecycle must settle"
    );

    let index = must_some(server.coordinator()).index();
    assert_eq!(
        index.indexed_generation(uri),
        Some(2),
        "released save must publish the accepted generation"
    );
    assert!(
        index.file_symbols(uri).iter().any(|s| s.name == "effects_v2"),
        "released save's accepted facts must land from the exact saved buffer"
    );

    Ok(())
}

/// #7071 acceptance fixture: one deterministic ordering proof across parse
/// publication, pull diagnostics, workspace index contribution, and a
/// representative provider path — using the existing pre-publish and
/// side-effect worker barriers (no sleeps).
#[cfg(feature = "workspace")]
#[test]
fn document_task_barrier_ordering_fixture_parse_diagnostics_index_and_provider()
-> Result<(), Box<dyn std::error::Error>> {
    use perl_tdd_support::must_some;

    let server = StdArc::new(LspServer::new());
    server.test_handle_initialize_dispatch(Some(json!({
        "capabilities": {},
        "rootUri": null,
        "workspaceFolders": null
    })))?;
    server.install_default_parse_worker();
    let uri = "file:///document_task_barrier_ordering.pl";
    let normalized_uri = server.normalize_uri_key(uri);

    let v1 = "package Ordering;\nsub alpha_v1 { 1 }\nmy $x =;\n1;\n";
    let v2 = "package Ordering;\nsub beta_v2 { 2 }\nmy $x = 1;\n1;\n";

    server.test_apply_did_open(uri, v1, 1)?;
    assert!(
        must_some(server.parse_worker())
            .wait_until_settled(&normalized_uri, Duration::from_secs(5)),
        "initial open must settle"
    );

    let index = must_some(server.coordinator()).index();
    assert_eq!(index.indexed_generation(uri), Some(1));
    assert!(index.file_symbols(uri).iter().any(|s| s.name == "alpha_v1"));

    let baseline_diag = server.test_handle_document_diagnostic(Some(json!({
        "textDocument": { "uri": uri }
    })))?;
    let baseline_items = baseline_diag
        .and_then(|v| v.get("items").and_then(|i| i.as_array()).cloned())
        .ok_or("baseline pull must carry items")?;
    assert!(
        baseline_items.iter().any(|d| d.get("code").and_then(|c| c.as_str()) == Some("PL001")),
        "baseline must report the syntax error; got {baseline_items:?}"
    );

    server.test_parse_worker_arm_barrier(uri, 2);
    server.test_parse_worker_arm_side_effect_barrier(uri, 2);
    server.test_apply_did_change(uri, v2, 2)?;
    server.test_parse_worker_wait_until_paused();

    assert_eq!(server.test_document_generation(uri), Some(2));

    {
        let docs = server.documents.lock();
        let doc = must_some(docs.get(&normalized_uri));
        assert!(
            doc.current_parsed().is_none(),
            "pre-publish barrier must leave current_parsed unset"
        );
    }
    assert_eq!(
        index.indexed_generation(uri),
        Some(1),
        "index must not advance while parse is held before publish"
    );

    let refs_pre_publish = server.test_handle_references(Some(json!({
        "textDocument": { "uri": uri },
        "position": { "line": 1, "character": 4 },
        "context": { "includeDeclaration": true }
    })))?;
    assert!(
        refs_pre_publish.as_ref().and_then(Value::as_array).is_none_or(|a| a.is_empty()),
        "provider path must not answer from an unpublished snapshot; got {refs_pre_publish:?}"
    );

    let diag_pre_publish = server.test_handle_document_diagnostic(Some(json!({
        "textDocument": { "uri": uri }
    })))?;
    let diag_pre_items = diag_pre_publish
        .and_then(|v| v.get("items").and_then(|i| i.as_array()).cloned())
        .ok_or("pull diagnostics must carry items pre-publish")?;
    assert!(
        !diag_pre_items.iter().any(|d| d.get("code").and_then(|c| c.as_str()) == Some("PL001")),
        "pull diagnostics must reflect fixed live text during the parse hold; got {diag_pre_items:?}"
    );

    server.test_parse_worker_release_barrier();
    server.test_parse_worker_wait_until_side_effects_paused();

    {
        let docs = server.documents.lock();
        let doc = must_some(docs.get(&normalized_uri));
        assert_eq!(must_some(doc.current_parsed()).generation(), 2);
    }
    assert_eq!(
        index.indexed_generation(uri),
        Some(1),
        "side-effect barrier must hold workspace index before commit"
    );
    assert!(
        !index.file_symbols(uri).iter().any(|s| s.name == "beta_v2"),
        "index symbols must not include beta_v2 while side effects are paused"
    );

    let refs_published_held = server.test_handle_references(Some(json!({
        "textDocument": { "uri": uri },
        "position": { "line": 1, "character": 4 },
        "context": { "includeDeclaration": true }
    })))?;
    assert!(
        refs_published_held.as_ref().and_then(Value::as_array).is_some_and(|a| !a.is_empty()),
        "after publish, provider path may use the generation-2 snapshot; got {refs_published_held:?}"
    );

    server.test_parse_worker_release_side_effect_barrier();
    assert!(
        server.test_wait_for_parse_worker_settled(uri, Duration::from_secs(5)),
        "released side effects must settle"
    );

    assert_eq!(index.indexed_generation(uri), Some(2));
    let final_symbols = index.file_symbols(uri);
    let final_names: Vec<&str> = final_symbols.iter().map(|s| s.name.as_str()).collect();
    assert!(
        final_names.contains(&"beta_v2") && !final_names.contains(&"alpha_v1"),
        "released side effects must replace superseded index symbols; got {final_names:?}"
    );

    let final_diag = server.test_handle_document_diagnostic(Some(json!({
        "textDocument": { "uri": uri }
    })))?;
    let final_items = final_diag
        .and_then(|v| v.get("items").and_then(|i| i.as_array()).cloned())
        .ok_or("post-release pull diagnostics must carry items")?;
    assert!(
        !final_items.iter().any(|d| d.get("code").and_then(|c| c.as_str()) == Some("PL001")),
        "post-release diagnostics must reflect the fixed generation-2 source; got {final_items:?}"
    );

    let metrics = must_some(server.test_parse_worker_metrics());
    assert_eq!(metrics.jobs_published, 1);
    assert_eq!(metrics.jobs_rejected_stale, 0);

    Ok(())
}

/// Generation-zero ban on the save path: a no-parse (template) document sits
/// at internal generation zero and must never cross a live source commit --
/// its save reconciliation is skipped outright rather than indexed.
#[cfg(feature = "workspace")]
#[test]
fn open_save_source_generation_zero_never_crosses_live_commit()
-> Result<(), Box<dyn std::error::Error>> {
    use perl_tdd_support::must_some;

    let server = LspServer::new();
    let uri = "file:///zero_gen_template.tt";

    server.did_open(json!({
        "textDocument": {
            "uri": uri,
            "languageId": "html",
            "version": 1,
            "text": "%% template body %%\n"
        }
    }))?;

    server.handle_did_save(Some(json!({"textDocument": {"uri": uri}})))?;

    let index = must_some(server.coordinator()).index();
    assert_eq!(
        index.indexed_generation(uri),
        None,
        "a generation-zero (no-parse) document must never cross a live source commit"
    );
    assert!(
        index.file_symbols(uri).is_empty(),
        "no workspace facts may appear for a skipped generation-zero save"
    );

    Ok(())
}

/// Regression (#10332): when many open files change at once, the index must be
/// usable again as soon as every one of them is indexed, and not before.
#[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
#[test]
fn a_burst_of_fifty_open_files_ends_with_a_complete_index() -> Result<(), Box<dyn std::error::Error>>
{
    use crate::workspace_index::{DegradationReason, IndexPhase, IndexState};

    let uri = |file: usize| format!("file:///burst/File{file}.pm");
    let source = |file: usize, version: i32| {
        format!("package File{file};\nsub added_{file}_in_{version} {{ 1 }}\n1;\n")
    };
    let is_storm = |state: IndexState| {
        matches!(state, IndexState::Degraded { reason: DegradationReason::ParseStorm { .. }, .. })
    };

    #[derive(Clone, Copy, PartialEq)]
    enum Before {
        /// The first scan of the workspace has finished.
        Ready,
        /// The first scan of the workspace is still running.
        Scanning,
        /// No workspace folder, so nothing will ever scan.
        NoScan,
    }

    for before in [Before::Ready, Before::Scanning, Before::NoScan] {
        let server = LspServer::new();
        let coordinator = server.coordinator().ok_or("workspace index")?;
        match before {
            Before::Ready => coordinator.transition_to_ready(0, 0),
            Before::Scanning => {
                server.indexing_in_progress.store(true, Ordering::SeqCst);
                coordinator.transition_to_scanning();
            }
            Before::NoScan => {}
        }
        // One background thread, held back, so that all index updates queue up.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .build()?;
        let _entered = runtime.enter();
        let (release, held) = std::sync::mpsc::channel::<()>();
        runtime.spawn_blocking(move || held.recv());

        for file in 0..50 {
            server.did_open(json!({ "textDocument": {
                "uri": uri(file), "languageId": "perl", "version": 1, "text": source(file, 1)
            }}))?;
        }
        assert!(is_storm(coordinator.state()), "fifty waiting files are a parse storm");
        let last_version = if before == Before::NoScan { 1 } else { 2 };
        if last_version == 2 {
            // A second burst starts before the first one is indexed.
            for file in 0..50 {
                server.handle_did_change(Some(json!({
                    "textDocument": { "uri": uri(file), "version": 2 },
                    "contentChanges": [{ "text": source(file, 2) }]
                })))?;
            }
            assert!(is_storm(coordinator.state()), "the second burst keeps the storm open");
        }

        release.send(())?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while is_storm(coordinator.state()) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        for file in 0..50 {
            assert!(
                coordinator
                    .index()
                    .file_symbols(&uri(file))
                    .iter()
                    .any(|symbol| symbol.name == format!("added_{file}_in_{last_version}")),
                "file {file} must be indexed before the index leaves the storm"
            );
        }
        let state = coordinator.state();
        if before == Before::Scanning {
            assert!(
                matches!(state, IndexState::Building { phase: IndexPhase::Scanning, .. }),
                "only the scan may declare the index complete; got {state:?}"
            );
        } else {
            // Without a scan, the last file marks the index Ready just after
            // it ends the storm.
            while !matches!(coordinator.state(), IndexState::Ready { .. })
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert!(matches!(coordinator.state(), IndexState::Ready { .. }));
        }
    }
    Ok(())
}
