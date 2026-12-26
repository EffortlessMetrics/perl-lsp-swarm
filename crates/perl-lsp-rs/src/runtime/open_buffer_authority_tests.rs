//! Open-buffer authority across external change, delete, and rename (#8041).
//!
//! Internal proof for the backing-file transition policy: while a document
//! is open its editor buffer is the only authoritative source, external
//! filesystem events must not evict it or re-derive workspace facts from
//! contradicting disk bytes, and `didSave`/`didClose` complete the handoff
//! deterministically.
#![expect(
    clippy::expect_used,
    reason = "test-only policy proof: https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/3021"
)]
#![expect(
    clippy::panic,
    reason = "test-only barrier failure is a hard test error, not a production path"
)]

use super::{BackingFileTransition, LspServer};
use serde_json::json;
use tempfile::TempDir;

fn file_uri(dir: &TempDir, name: &str) -> String {
    url::Url::from_file_path(dir.path().join(name))
        .expect("temp path must convert to file URI")
        .to_string()
}

fn write_file(dir: &TempDir, name: &str, content: &str) {
    std::fs::write(dir.path().join(name), content).expect("write temp workspace file");
}

fn delete_file(dir: &TempDir, name: &str) {
    let _ = std::fs::remove_file(dir.path().join(name));
}

fn watched_changes(server: &LspServer, uri: &str, change_type: i32) {
    server
        .handle_did_change_watched_files(Some(json!({
            "changes": [{ "uri": uri, "type": change_type }]
        })))
        .expect("watched-files notification must parse");
}

/// Wait until the synchronous-fallback index tasks have settled.
fn wait_for_index_tasks(server: &LspServer) {
    for _ in 0..200 {
        if server.pending_index_task_count.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("background index tasks did not drain");
}

fn index_symbols(server: &LspServer, query: &str) -> Vec<(String, String)> {
    server
        .coordinator()
        .map(|coordinator| {
            coordinator
                .index()
                .find_symbols(query)
                .into_iter()
                .map(|symbol| (symbol.name, symbol.uri))
                .collect()
        })
        .unwrap_or_default()
}

fn document_text(server: &LspServer, uri: &str) -> Option<String> {
    let documents = server.documents.lock();
    server.get_document(&documents, uri).map(|doc| doc.text_str().to_string())
}

fn did_open(server: &LspServer, uri: &str, text: &str) {
    server
        .handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": text
            }
        })))
        .expect("didOpen params are valid");
    wait_for_index_tasks(server);
}

fn did_change_full(server: &LspServer, uri: &str, version: i32, text: &str) {
    server
        .handle_did_change(Some(json!({
            "textDocument": { "uri": uri, "version": version },
            "contentChanges": [{ "text": text }]
        })))
        .expect("didChange params are valid");
    wait_for_index_tasks(server);
}

fn did_close(server: &LspServer, uri: &str) {
    server
        .handle_did_close(Some(json!({
            "textDocument": { "uri": uri }
        })))
        .expect("didClose params are valid");
    wait_for_index_tasks(server);
}

fn did_create(server: &LspServer, uri: &str) {
    server
        .handle_did_create_files(Some(json!({
            "files": [{ "uri": uri }]
        })))
        .expect("didCreateFiles params are valid");
    wait_for_index_tasks(server);
}

#[test]
fn watched_change_on_open_document_never_indexes_disk_over_buffer() {
    let dir = TempDir::new().expect("tempdir");
    let uri = file_uri(&dir, "diverged.pl");

    write_file(&dir, "diverged.pl", "package Diverged;\nsub v1_only { }\n1;\n");
    let server = LspServer::new();
    did_open(&server, &uri, "package Diverged;\nsub v1_only { }\n1;\n");
    assert_eq!(index_symbols(&server, "v1_only").len(), 1, "v1 indexed from open baseline");

    // Unsaved editor edit to v2; the inline commit binds the index to the buffer.
    did_change_full(&server, &uri, 2, "package Diverged;\nsub v2_only { }\n1;\n");
    assert_eq!(
        index_symbols(&server, "v2_only").len(),
        1,
        "buffer snapshot committed at the edited generation"
    );

    // External disk write to v3 followed by the watcher observation.
    write_file(&dir, "diverged.pl", "package Diverged;\nsub v3_only { }\n1;\n");
    watched_changes(&server, &uri, 2);

    wait_for_index_tasks(&server);
    assert!(
        index_symbols(&server, "v3_only").is_empty(),
        "disk bytes behind an authoritative open buffer must never be indexed (#8041)"
    );
    assert_eq!(
        index_symbols(&server, "v2_only").len(),
        1,
        "the last accepted buffer snapshot remains the cross-file authority"
    );
    assert_eq!(
        document_text(&server, &uri).as_deref(),
        Some("package Diverged;\nsub v2_only { }\n1;\n"),
        "the open buffer text is untouched"
    );
    assert_eq!(
        server.take_backing_file_transition(&uri),
        Some(BackingFileTransition::Changed),
        "the divergence must be recorded for the save/close handoff"
    );
}

#[test]
fn did_create_over_open_document_never_indexes_disk_over_buffer() {
    let dir = TempDir::new().expect("tempdir");
    let uri = file_uri(&dir, "recreated.pl");

    write_file(&dir, "recreated.pl", "package Recreated;\nsub v1_only { }\n1;\n");
    let server = LspServer::new();
    did_open(&server, &uri, "package Recreated;\nsub v1_only { }\n1;\n");

    // Unsaved editor edit to v2; the inline commit binds the index to the buffer.
    did_change_full(&server, &uri, 2, "package Recreated;\nsub v2_only { }\n1;\n");
    assert_eq!(
        index_symbols(&server, "v2_only").len(),
        1,
        "buffer snapshot committed at the edited generation"
    );

    // External recreate puts v3 bytes on disk, then the client reports the
    // file-operation create over the still-open document.
    write_file(&dir, "recreated.pl", "package Recreated;\nsub v3_only { }\n1;\n");
    did_create(&server, &uri);

    assert!(
        index_symbols(&server, "v3_only").is_empty(),
        "disk bytes behind an authoritative open buffer must never be indexed via didCreateFiles (#8041)"
    );
    assert_eq!(
        index_symbols(&server, "v2_only").len(),
        1,
        "the last accepted buffer snapshot remains the cross-file authority"
    );
    assert_eq!(
        document_text(&server, &uri).as_deref(),
        Some("package Recreated;\nsub v2_only { }\n1;\n"),
        "the open buffer text is untouched by the create observation"
    );
    assert_eq!(
        server.take_backing_file_transition(&uri),
        Some(BackingFileTransition::Changed),
        "the external recreate must be recorded for the close handoff"
    );
}

#[test]
fn did_create_via_percent_encoded_alias_never_indexes_disk_over_buffer() {
    let dir = TempDir::new().expect("tempdir");
    let uri = file_uri(&dir, "aliased.pl");

    // The client reports the create through an equivalent but textually
    // different spelling: the filename's first character arrives
    // percent-encoded (`aliased.pl` → `%61liased.pl`). `uri_to_fs_path`
    // percent-decodes it to the same physical file, so openness must be
    // resolved through filesystem identity, not raw URI-key equality.
    let alias_uri = {
        let (prefix, name) = uri.rsplit_once('/').expect("file URIs contain path separators");
        let mut chars = name.chars();
        let first = chars.next().expect("created file name is non-empty");
        let rest: String = chars.collect();
        format!("{prefix}/%{:02X}{rest}", u32::from(first))
    };
    assert_ne!(uri, alias_uri, "the alias must be a cross-spelling observation");

    write_file(&dir, "aliased.pl", "package Aliased;\nsub v1_only { }\n1;\n");
    let server = LspServer::new();
    did_open(&server, &uri, "package Aliased;\nsub v1_only { }\n1;\n");

    // Unsaved editor edit to v2; the inline commit binds the index to the buffer.
    did_change_full(&server, &uri, 2, "package Aliased;\nsub v2_only { }\n1;\n");
    assert_eq!(
        index_symbols(&server, "v2_only").len(),
        1,
        "buffer snapshot committed at the edited generation"
    );

    // External recreate puts contradicting v3 bytes on disk, then the client
    // reports the create through the percent-encoded alias spelling.
    write_file(&dir, "aliased.pl", "package Aliased;\nsub v3_only { }\n1;\n");
    did_create(&server, &alias_uri);

    assert!(
        index_symbols(&server, "v3_only").is_empty(),
        "disk bytes behind an authoritative open buffer must never be indexed \
         through an encoded didCreateFiles alias (#8041)"
    );
    assert_eq!(
        index_symbols(&server, "v2_only").len(),
        1,
        "the last accepted buffer snapshot remains the cross-file authority"
    );
    assert_eq!(
        document_text(&server, &uri).as_deref(),
        Some("package Aliased;\nsub v2_only { }\n1;\n"),
        "the open buffer text is untouched by the alias-spelled create"
    );
    assert_eq!(
        server.take_backing_file_transition(&uri),
        Some(BackingFileTransition::Changed),
        "the alias-reported divergence must be recorded against the open \
         document's own identity so save/close complete the handoff"
    );
}

#[test]
fn did_create_of_closed_file_still_indexes_disk_truth() {
    let dir = TempDir::new().expect("tempdir");
    let uri = file_uri(&dir, "fresh_created.pl");

    write_file(&dir, "fresh_created.pl", "package FreshCreated;\nsub created_on_disk { }\n1;\n");
    let server = LspServer::new();
    did_create(&server, &uri);

    assert_eq!(
        index_symbols(&server, "created_on_disk").len(),
        1,
        "the open-buffer guard must not suppress indexing for genuinely closed creates"
    );
    assert_eq!(server.take_backing_file_transition(&uri), None);
}

#[test]
fn watched_delete_preserves_open_unsaved_document_and_generation() {
    let dir = TempDir::new().expect("tempdir");
    let uri = file_uri(&dir, "doomed.pl");
    let v2 = "package Doomed;\nsub unsaved_work { }\n1;\n";

    write_file(&dir, "doomed.pl", "package Doomed;\nsub original { }\n1;\n");
    let server = LspServer::new();
    did_open(&server, &uri, "package Doomed;\nsub original { }\n1;\n");
    did_change_full(&server, &uri, 2, v2);

    let generation_arc = server.document_freshness(&uri).expect("open document").2;

    delete_file(&dir, "doomed.pl");
    watched_changes(&server, &uri, 3);

    assert_eq!(
        document_text(&server, &uri).as_deref(),
        Some(v2),
        "a watched disk deletion must not evict the open buffer"
    );
    assert_ne!(
        generation_arc.load(std::sync::atomic::Ordering::SeqCst),
        u32::MAX,
        "the document generation must survive the external delete"
    );
    assert!(
        server.coordinator().is_none_or(|c| c.index().indexed_generation(&uri).is_none()),
        "stale disk-backed facts must be unavailable after the delete"
    );
    assert_eq!(server.take_backing_file_transition(&uri), Some(BackingFileTransition::Deleted),);
}

#[test]
fn close_after_external_delete_removes_subject_without_resurrection() {
    let dir = TempDir::new().expect("tempdir");
    let uri = file_uri(&dir, "gone_on_close.pl");

    write_file(&dir, "gone_on_close.pl", "package GoneOnClose;\nsub pre_delete { }\n1;\n");
    let server = LspServer::new();
    did_open(&server, &uri, "package GoneOnClose;\nsub pre_delete { }\n1;\n");
    did_change_full(&server, &uri, 2, "package GoneOnClose;\nsub unsaved { }\n1;\n");

    delete_file(&dir, "gone_on_close.pl");
    watched_changes(&server, &uri, 3);
    did_close(&server, &uri);

    assert!(
        document_text(&server, &uri).is_none(),
        "close with the backing file absent removes the source subject"
    );
    assert!(
        server.coordinator().is_none_or(|c| c.index().indexed_generation(&uri).is_none()),
        "no disk-backed facts may be resurrected after close-after-delete"
    );
    assert!(index_symbols(&server, "unsaved").is_empty());
    assert!(index_symbols(&server, "pre_delete").is_empty());
    assert_eq!(
        server.take_backing_file_transition(&uri),
        None,
        "the transition marker must be consumed exactly once by close"
    );
}

#[test]
fn close_after_external_divergence_reloads_current_disk_bytes() {
    let dir = TempDir::new().expect("tempdir");
    let uri = file_uri(&dir, "reload_on_close.pl");

    write_file(&dir, "reload_on_close.pl", "package ReloadOnClose;\nsub v1_only { }\n1;\n");
    let server = LspServer::new();
    did_open(&server, &uri, "package ReloadOnClose;\nsub v1_only { }\n1;\n");
    did_change_full(&server, &uri, 2, "package ReloadOnClose;\nsub buffer_only { }\n1;\n");

    // External change observed while open: skipped under buffer authority.
    write_file(&dir, "reload_on_close.pl", "package ReloadOnClose;\nsub fresh_disk_only { }\n1;\n");
    watched_changes(&server, &uri, 2);
    did_close(&server, &uri);

    let symbols = index_symbols(&server, "_only");
    assert!(
        symbols.iter().any(|(name, _)| name == "fresh_disk_only"),
        "closed-file authority reloads stable current disk source, got {symbols:?}"
    );
    assert!(
        !symbols.iter().any(|(name, _)| name == "v1_only"),
        "pre-divergence bytes must not survive close"
    );
    assert!(
        !symbols.iter().any(|(name, _)| name == "buffer_only"),
        "the discarded buffer must not leak into closed-file facts"
    );
}

#[test]
fn save_after_external_delete_recoheres_index_from_authoritative_buffer() {
    let dir = TempDir::new().expect("tempdir");
    let uri = file_uri(&dir, "saved_back.pl");
    let saved = "package SavedBack;\nsub recreated_by_save { }\n1;\n";

    write_file(&dir, "saved_back.pl", "package SavedBack;\nsub original { }\n1;\n");
    let server = LspServer::new();
    did_open(&server, &uri, "package SavedBack;\nsub original { }\n1;\n");
    did_change_full(&server, &uri, 2, saved);

    // Delete observed externally, then the editor recreates the file on save.
    delete_file(&dir, "saved_back.pl");
    watched_changes(&server, &uri, 3);

    write_file(&dir, "saved_back.pl", saved);
    let doc_generation = server.document_generation(&uri).expect("still open");
    server
        .handle_did_save(Some(json!({ "textDocument": { "uri": uri } })))
        .expect("didSave params are valid");
    wait_for_index_tasks(&server);

    let indexed = server.coordinator().and_then(|c| c.index().indexed_generation(&uri));
    assert_eq!(
        indexed,
        Some(doc_generation),
        "save must commit the authoritative buffer snapshot at its own generation"
    );
    assert_eq!(
        index_symbols(&server, "recreated_by_save").len(),
        1,
        "workspace facts re-cohere with the saved buffer"
    );
    assert_eq!(
        server.take_backing_file_transition(&uri),
        None,
        "save consumes the divergence marker"
    );
}

#[test]
fn rename_of_open_document_keeps_instance_and_prevents_duplicate_facts() {
    let dir = TempDir::new().expect("tempdir");
    let old_uri = file_uri(&dir, "renamed_clean.pm");
    let new_uri = file_uri(&dir, "renamed_new.pm");

    write_file(&dir, "renamed_clean.pm", "package RenamedClean;\nsub clean_body { }\n1;\n");
    write_file(&dir, "renamed_new.pm", "package RenamedClean;\nsub clean_body { }\n1;\n");
    let server = LspServer::new();
    did_open(&server, &old_uri, "package RenamedClean;\nsub clean_body { }\n1;\n");

    server
        .handle_did_rename_files(Some(json!({
            "files": [{ "oldUri": old_uri, "newUri": new_uri }]
        })))
        .expect("didRenameFiles params are valid");
    wait_for_index_tasks(&server);

    assert!(
        document_text(&server, &old_uri).is_some(),
        "file-operation authority does not retarget an open buffer's identity"
    );
    assert!(
        document_text(&server, &new_uri).is_none(),
        "the buffer instance must not silently move to the new URI"
    );
    assert!(
        server.coordinator().is_none_or(|c| c.index().indexed_generation(&old_uri).is_none()),
        "old rename identity must not remain a current workspace fact"
    );
    assert_eq!(
        index_symbols(&server, "clean_body").iter().map(|(_, uri)| uri.clone()).collect::<Vec<_>>(),
        vec![normalize_like_index(&new_uri)],
        "exactly one current fact for the renamed subject, bound to the new path"
    );
    assert_eq!(
        server.take_backing_file_transition(&old_uri),
        Some(BackingFileTransition::RenamedOrMoved { new_uri: normalize_like_index(&new_uri) }),
    );
}

fn normalize_like_index(uri: &str) -> String {
    perl_uri::uri_key(uri)
}

#[test]
fn rename_of_open_unsaved_document_indexes_disk_not_buffer() {
    let dir = TempDir::new().expect("tempdir");
    let old_uri = file_uri(&dir, "dirty_old.pm");
    let new_uri = file_uri(&dir, "dirty_new.pm");

    write_file(&dir, "dirty_old.pm", "package DirtyOld;\nsub old_disk_leaf { }\n1;\n");
    write_file(&dir, "dirty_new.pm", "package DirtyNew;\nsub new_disk_leaf { }\n1;\n");
    let server = LspServer::new();
    did_open(&server, &old_uri, "package DirtyOld;\nsub old_disk_leaf { }\n1;\n");
    did_change_full(&server, &old_uri, 2, "package DirtyOld;\nsub buffer_only_leaf { }\n1;\n");

    server
        .handle_did_rename_files(Some(json!({
            "files": [{ "oldUri": old_uri, "newUri": new_uri }]
        })))
        .expect("didRenameFiles params are valid");
    wait_for_index_tasks(&server);

    assert_eq!(
        document_text(&server, &old_uri).as_deref(),
        Some("package DirtyOld;\nsub buffer_only_leaf { }\n1;\n"),
        "unsaved source survives the rename observation untouched"
    );
    assert_eq!(
        index_symbols(&server, "new_disk_leaf").len(),
        1,
        "the new path is indexed from disk truth for the closed successor subject"
    );
    assert!(
        index_symbols(&server, "buffer_only_leaf").is_empty(),
        "cross-file facts must not derive from the old URI's diverged buffer via the rename"
    );
    assert!(
        index_symbols(&server, "old_disk_leaf").is_empty(),
        "duplicate old/new identities must not coexist as current workspace facts"
    );
}

#[test]
fn save_after_rename_restores_original_path_facts_from_authoritative_buffer() {
    let dir = TempDir::new().expect("tempdir");
    let old_uri = file_uri(&dir, "saveback_old.pm");
    let new_uri = file_uri(&dir, "saveback_new.pm");
    let buffer_text = "package SaveBack;\nsub recreated_by_save { }\n1;\n";

    write_file(&dir, "saveback_old.pm", "package SaveBack;\nsub moved_away { }\n1;\n");
    write_file(&dir, "saveback_new.pm", "package SaveBack;\nsub moved_away { }\n1;\n");
    let server = LspServer::new();
    did_open(&server, &old_uri, buffer_text);

    server
        .handle_did_rename_files(Some(json!({
            "files": [{ "oldUri": old_uri, "newUri": new_uri }]
        })))
        .expect("didRenameFiles params are valid");
    wait_for_index_tasks(&server);

    let facts_at = |query: &str, uri_key: String| {
        index_symbols(&server, query)
            .into_iter()
            .filter(|(_, uri)| perl_uri::uri_key(uri) == uri_key)
            .count()
    };
    assert_eq!(
        facts_at("moved_away", perl_uri::uri_key(&old_uri)),
        0,
        "the abandoned old path has no facts after the rename"
    );
    assert_eq!(
        facts_at("moved_away", perl_uri::uri_key(&new_uri)),
        1,
        "exactly one successor fact survives at the new path"
    );

    // The client saves the still-open buffer at its ORIGINAL URI, recreating
    // the file there; the save must restore that subject's facts from the
    // authoritative buffer (#8041 review: RenamedOrMoved handoff).
    write_file(&dir, "saveback_old.pm", buffer_text);
    let doc_generation = server.document_generation(&old_uri).expect("still open");
    server
        .handle_did_save(Some(json!({ "textDocument": { "uri": old_uri } })))
        .expect("didSave params are valid");
    wait_for_index_tasks(&server);

    assert_eq!(
        facts_at("recreated_by_save", perl_uri::uri_key(&old_uri)),
        1,
        "the recreated original path regains facts from the saved buffer"
    );
    assert_eq!(
        server.coordinator().and_then(|c| c.index().indexed_generation(&old_uri)),
        Some(doc_generation),
        "the restored entry binds to the saved document's generation"
    );
    assert_eq!(server.take_backing_file_transition(&old_uri), None);
}

#[test]
fn watcher_observed_rename_pair_preserves_open_buffer() {
    let dir = TempDir::new().expect("tempdir");
    let old_uri = file_uri(&dir, "watch_renamed.pm");
    let new_uri = file_uri(&dir, "watch_renamed_new.pm");

    write_file(&dir, "watch_renamed.pm", "package WatchRenamed;\nsub before_move { }\n1;\n");
    write_file(&dir, "watch_renamed_new.pm", "package WatchRenamed;\nsub before_move { }\n1;\n");
    let server = LspServer::new();
    did_open(&server, &old_uri, "package WatchRenamed;\nsub before_move { }\n1;\n");
    did_change_full(&server, &old_uri, 2, "package WatchRenamed;\nsub unsaved_keep { }\n1;\n");

    // A watcher-only rename surfaces as DELETED(old) + CREATED(new).
    watched_changes(&server, &old_uri, 3);
    watched_changes(&server, &new_uri, 1);

    assert_eq!(
        document_text(&server, &old_uri).as_deref(),
        Some("package WatchRenamed;\nsub unsaved_keep { }\n1;\n"),
        "the watcher pair must not destroy or retarget the open buffer"
    );
    assert!(
        server.coordinator().is_none_or(|c| c.index().indexed_generation(&old_uri).is_none()),
        "facts for the abandoned old path are gone"
    );
    assert_eq!(
        index_symbols(&server, "before_move").len(),
        1,
        "the successor path carries exactly one disk-backed fact"
    );
}

#[test]
fn late_watcher_batch_resolves_authority_at_execution_time() {
    let dir = TempDir::new().expect("tempdir");
    let uri = file_uri(&dir, "late_batch.pl");

    write_file(&dir, "late_batch.pl", "package LateBatch;\nsub on_disk_late { }\n1;\n");
    let server = LspServer::new();
    did_open(&server, &uri, "package LateBatch;\nsub on_disk_late { }\n1;\n");
    did_change_full(&server, &uri, 2, "package LateBatch;\nsub buffer_late { }\n1;\n");

    // A debounced batch firing while the document is still open must not
    // pull disk bytes in behind the buffer's back.
    server.handle_watched_file_batch(vec![uri.clone()]);
    wait_for_index_tasks(&server);
    assert!(
        index_symbols(&server, "on_disk_late").is_empty(),
        "late work cannot re-derive the open subject from stale disk bytes"
    );
    assert_eq!(
        index_symbols(&server, "buffer_late").len(),
        1,
        "the buffer-bound snapshot stays the current workspace fact"
    );

    // After close the same late batch observes a closed disk-backed subject.
    did_close(&server, &uri);
    server.handle_watched_file_batch(vec![uri.clone()]);
    wait_for_index_tasks(&server);
    assert_eq!(
        index_symbols(&server, "on_disk_late").len(),
        1,
        "once closed, the watcher path indexes disk truth again"
    );
}

// =====================================================================
// A deleted file that stays open must not affect the rest (#19852)
// =====================================================================

const KEPT_MODULE: &str = "package J::A;\nsub aa_sub { 1 }\n1;\n";
const DELETED_MODULE: &str = "package J::G;\nsub gg_sub { 1 }\n1;\n";
const CALLER: &str = "use J::A;\nJ::A::aa_sub();\n";

/// `c.pl` calls into the closed `lib/A.pm`; `gone/G.pm` is open as well.
struct DeletedWhileOpen {
    dir: TempDir,
    server: LspServer,
    caller: String,
    deleted: String,
}

impl DeletedWhileOpen {
    fn new() -> Self {
        let dir = TempDir::new().expect("tempdir");
        std::fs::create_dir(dir.path().join("gone")).expect("create directory");
        write_file(&dir, "A.pm", KEPT_MODULE);
        write_file(&dir, "gone/G.pm", DELETED_MODULE);
        let (caller, deleted) = (file_uri(&dir, "c.pl"), file_uri(&dir, "gone/G.pm"));
        let server = LspServer::new();
        let kept = url::Url::parse(&file_uri(&dir, "A.pm")).expect("module URI");
        server
            .coordinator()
            .expect("index coordinator")
            .index()
            .index_file(kept, KEPT_MODULE.to_string())
            .expect("index the closed module");
        did_open(&server, &caller, CALLER);
        did_open(&server, &deleted, DELETED_MODULE);
        let fixture = Self { dir, server, caller, deleted };
        fixture.assert_kept_module_reachable("before the delete");
        assert_eq!(fixture.symbols("gg_sub"), 1, "before the delete");
        fixture
    }

    fn delete_backing_file(&self) {
        delete_file(&self.dir, "gone/G.pm");
        watched_changes(&self.server, &self.deleted, 3);
    }

    fn symbols(&self, query: &str) -> usize {
        self.server
            .handle_workspace_symbols_v2(Some(json!({ "query": query })))
            .expect("workspace symbols must answer")
            .and_then(|result| result.as_array().map(Vec::len))
            .unwrap_or_default()
    }

    fn assert_kept_module_reachable(&self, when: &str) {
        let definition = self
            .server
            .handle_definition(Some(json!({
                "textDocument": { "uri": self.caller },
                "position": { "line": 1, "character": 8 }
            })))
            .expect("definition must answer")
            .unwrap_or_default();
        assert!(
            definition.to_string().contains("A.pm"),
            "definition into an unrelated file {when}: {definition}"
        );
        assert_eq!(self.symbols("aa_sub"), 1, "symbols of an unrelated file {when}");
    }
}

#[test]
fn deleting_an_open_file_leaves_other_files_navigable_and_hides_its_symbols() {
    for how in ["watched delete", "didDeleteFiles", "deleted directory"] {
        let fixture = DeletedWhileOpen::new();
        delete_file(&fixture.dir, "gone/G.pm");
        match how {
            "watched delete" => watched_changes(&fixture.server, &fixture.deleted, 3),
            "didDeleteFiles" => {
                fixture
                    .server
                    .handle_did_delete_files(Some(json!({ "files": [{ "uri": fixture.deleted }] })))
                    .expect("didDeleteFiles params are valid");
            }
            _ => watched_changes(&fixture.server, &file_uri(&fixture.dir, "gone"), 3),
        }

        fixture.assert_kept_module_reachable(how);
        assert_eq!(fixture.symbols("gg_sub"), 0, "{how}");

        // Editing the leftover buffer does not put the file back on disk.
        did_change_full(&fixture.server, &fixture.deleted, 2, "package J::G;\nsub gg_sub2 { 1 }\n");
        fixture.assert_kept_module_reachable("after editing the deleted file");
        assert_eq!(fixture.symbols("gg_sub"), 0, "{how}, after an edit");
    }
}

#[test]
fn saving_a_deleted_open_file_brings_its_symbols_back() {
    let fixture = DeletedWhileOpen::new();
    fixture.delete_backing_file();
    assert_eq!(fixture.symbols("gg_sub"), 0);

    write_file(&fixture.dir, "gone/G.pm", DELETED_MODULE);
    fixture
        .server
        .handle_did_save(Some(json!({ "textDocument": { "uri": fixture.deleted } })))
        .expect("didSave params are valid");
    wait_for_index_tasks(&fixture.server);

    assert_eq!(fixture.symbols("gg_sub"), 1);
    fixture.assert_kept_module_reachable("after the save");
}

/// Switching branches deletes a file and writes it again while it stays open,
/// with no save or edit in between.
#[test]
fn a_deleted_open_file_recreated_on_disk_is_indexed_from_the_buffer_again() {
    let fixture = DeletedWhileOpen::new();
    fixture.delete_backing_file();

    // A change event debounced past the delete is about a file that is gone.
    watched_changes(&fixture.server, &fixture.deleted, 2);
    assert_eq!(fixture.symbols("gg_sub"), 0);
    fixture.assert_kept_module_reachable("after a late change event");

    write_file(&fixture.dir, "gone/G.pm", "package J::G;\nsub disk_only { 1 }\n");
    watched_changes(&fixture.server, &fixture.deleted, 1);
    assert_eq!(fixture.symbols("gg_sub"), 1, "the open buffer is authoritative");
    assert_eq!(fixture.symbols("disk_only"), 0, "disk text must not replace the buffer");
    fixture.assert_kept_module_reachable("after the file came back");
}

/// The exemption covers only the missing file. An edit elsewhere that the
/// index has not caught up with still blocks stale cross-file answers.
#[test]
fn a_deleted_open_file_does_not_hide_another_documents_stale_index() {
    let fixture = DeletedWhileOpen::new();
    fixture.delete_backing_file();
    assert!(!fixture.server.workspace_index_stale_for_any_open_document());

    fixture
        .server
        .test_replace_document_without_index(&fixture.caller, "J::A::aa_sub();\n", 2)
        .expect("replace the caller");
    assert!(fixture.server.workspace_index_stale_for_any_open_document());
}
