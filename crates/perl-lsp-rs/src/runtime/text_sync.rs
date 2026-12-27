//! Text document synchronization
//!
//! Handles didOpen, didChange, didClose, didSave notifications.
//!
//! v0.18 advertises `TextDocumentSyncKind::Full` (1): the client sends complete
//! document text. Ranged incremental transfer is not the supported envelope.
//! After an accepted replacement the *entire* document is reparsed — incremental
//! *parsing* remains future work and is independent of the transfer kind.

#[cfg(test)]
use super::*;
use super::{
    Arc, AtomicBool, AtomicU32, DocumentState, HashMap, JsonRpcError, LspServer, Mutex, Node,
    NonZeroU32, Ordering, Parser, Value,
    diagnostics_sink::{PushDiagnosticIdentity, PushDiagnosticsDisposition},
    document_symbols_sink::DocumentSymbolIdentity as SymbolsIdentity,
    json, parse_worker,
};
use crate::protocol::invalid_params;
use crate::state::{DegradationTier, FIRST_ACCEPTED_DOCUMENT_GENERATION, ParsedSnapshot};
use perl_parser_core::source_file::is_binary_content;
#[cfg(feature = "workspace")]
use perl_workspace::workspace_index::{IndexPhase, IndexState, SourceCommit, SourceCommitOutcome};

mod admission_desync;
mod document_state;
mod lifecycle;
mod srp_helpers;
mod symbols;
use document_state::{empty_state, minimal_state, minimal_state_from_rope};
use srp_helpers::{is_embedded_template_uri, is_perl_language_id};

/// Last path segment of a document URI (bounded to 64 chars), used as the
/// `detail` field of a `PERL_LSP_TIMING` span. Never allocates on the hot path
/// unless timing is enabled (callers guard the call).
fn uri_tail(uri: &str) -> String {
    let tail = uri.rsplit(['/', '\\']).next().unwrap_or(uri);
    // Keep the last 64 chars on a char boundary to bound JSONL line length.
    tail.char_indices()
        .rev()
        .nth(63)
        .map(|(idx, _)| tail[idx..].to_string())
        .unwrap_or_else(|| tail.to_string())
}

impl LspServer {
    /// Reject malformed batches before accepted document or parser state changes.
    /// Obsolete editor-output streams still stop when the editor reports a change.
    pub(super) fn prepare_did_change_admission(
        &self,
        params: Option<&Value>,
    ) -> Result<(), JsonRpcError> {
        let params = params.ok_or_else(|| invalid_params("Missing didChange parameters"))?;
        if let Err(error) =
            perl_lsp_rs_core::protocol::schema::validate_did_change_content_changes(params)
        {
            let change_index = error
                .path
                .split_once("contentChanges[")
                .and_then(|(_, suffix)| suffix.split_once(']'))
                .and_then(|(index, _)| index.parse::<usize>().ok());
            let raw_uri = params.pointer("/textDocument/uri").and_then(Value::as_str);
            let valid_uri = raw_uri
                .map(|uri| self.normalize_uri_key(uri))
                .filter(|uri| crate::security::validate_document_uri(uri).is_ok());

            if valid_uri.is_some()
                && let Some(uri) = raw_uri
            {
                self.cancel_document_streams_for_change(
                    uri,
                    params.pointer("/textDocument/version").and_then(Value::as_i64),
                    false,
                );
            }

            match (change_index, valid_uri.as_deref()) {
                (Some(change_index), Some(uri)) => tracing::error!(
                    change_index,
                    error_category = "invalid_content_change",
                    uri,
                    "Rejected malformed didChange content change"
                ),
                (Some(change_index), None) => tracing::error!(
                    change_index,
                    error_category = "invalid_content_change",
                    "Rejected malformed didChange content change"
                ),
                (None, Some(uri)) => tracing::error!(
                    error_category = "invalid_content_change",
                    uri,
                    "Rejected malformed didChange content change batch"
                ),
                (None, None) => tracing::error!(
                    error_category = "invalid_content_change",
                    "Rejected malformed didChange content change batch"
                ),
            }

            // Full-document envelope: didChange is a notification. Outer and
            // member `contentChanges` failures fail-close last-good facts
            // instead of returning InvalidParams that cannot reach the client.
            return Ok(());
        }
        Ok(())
    }

    fn cancel_document_streams_for_change(
        &self,
        uri: &str,
        version: Option<i64>,
        allow_same_version: bool,
    ) {
        for key in Self::uri_key_variants(uri) {
            if let Some(version) = version.filter(|_| !allow_same_version) {
                self.stream_sessions().cancel_for_uri_version(&key, version);
            } else {
                self.stream_sessions().cancel_for_uri(&key);
            }
        }
    }

    /// Whether the dormant eager-incremental-maintenance fast-path
    /// (`incremental_doc`/`incremental_state`) is opted into for this
    /// server. Always `false` when the `incremental` cargo feature is not
    /// compiled in.
    ///
    /// `didChange` uses this to decide whether to take the off-lock async
    /// parse-worker path (#3396 Phase 3) or the synchronous fallback: eager
    /// incremental maintenance needs its own parse to run synchronously
    /// under the same `documents` lock as the text-state update, so it is
    /// incompatible with the async worker path today.
    fn incremental_eager_enabled(&self) -> bool {
        #[cfg(feature = "incremental")]
        {
            self.incremental_eager.load(Ordering::Relaxed)
        }
        #[cfg(not(feature = "incremental"))]
        {
            false
        }
    }

    /// Handle textDocument/didOpen notification.
    ///
    /// Delegates to [`Self::handle_did_open_with_cancellation`] with no token.
    pub(crate) fn handle_did_open(&self, params: Option<Value>) -> Result<(), JsonRpcError> {
        self.handle_did_open_with_cancellation(params, None)
    }

    /// Handle textDocument/didOpen with an optional parser cancellation token.
    ///
    /// When a cancellation token is provided the parser is constructed via
    /// `Parser::new_with_cancellation` so that setting the flag to `true` can
    /// cooperatively interrupt the parse.  Pass `None` for the legacy
    /// (non-cancellable) path.
    pub fn handle_did_open_with_cancellation(
        &self,
        params: Option<Value>,
        cancellation_token: Option<Arc<AtomicBool>>,
    ) -> Result<(), JsonRpcError> {
        let metadata_uri = Self::text_document_uri_of(params.as_ref());
        let result = self.handle_did_open_with_cancellation_inner(params, cancellation_token);
        if let Some(uri) = metadata_uri.filter(|_| result.is_ok()) {
            self.refresh_metadata_for_document_uri(&uri);
        }
        result
    }

    /// The `textDocument.uri` of a lifecycle notification, if present.
    ///
    /// Read before the params are consumed so the metadata refresh can run
    /// *after* the change is committed and no document lock is held.
    fn text_document_uri_of(params: Option<&Value>) -> Option<String> {
        params?.pointer("/textDocument/uri")?.as_str().map(str::to_string)
    }

    fn handle_did_open_with_cancellation_inner(
        &self,
        params: Option<Value>,
        cancellation_token: Option<Arc<AtomicBool>>,
    ) -> Result<(), JsonRpcError> {
        let _capture_owner =
            crate::runtime::text_sync_work::owner_scope(std::ptr::from_ref(self) as usize);
        if let Some(params) = params {
            // Sink-owned admission (#8895): this operation turns URIs into
            // paths and stores buffers, so it owns URI policy. The check runs
            // on the normalized key so plain-path inputs this server
            // deliberately accepts are judged in their stored form. Failures
            // are typed InvalidParams owned by this method — not generic
            // protocol rejections.
            let uri = params
                .pointer("/textDocument/uri")
                .and_then(|v| v.as_str())
                .ok_or_else(|| invalid_params("Missing required parameter: textDocument.uri"))?;
            let admission_key = self.normalize_uri_key(uri);
            let _capture_document = crate::runtime::text_sync_work::document_scope(&admission_key);
            if let Err(err) = crate::security::validate_document_uri(&admission_key) {
                return Err(invalid_params(&err.to_string()));
            }
            let text_raw = params
                .pointer("/textDocument/text")
                .and_then(|v| v.as_str())
                .ok_or_else(|| invalid_params("Missing required parameter: textDocument.text"))?;
            // Strip UTF-8 BOM if present. Some editors on Windows send the BOM
            // as part of the document text, which shifts all column-0 offsets
            // by one character and produces stray glyph artifacts. (#5207)
            let text = crate::textdoc::strip_utf8_bom(text_raw);
            // Sink-owned resource bound (#8895 review): retain the former
            // preflight per-line parser-robustness bound where whole buffer
            // text enters. The sink's own size and binary guards cover the
            // remaining buffer conditions.
            if let Err(err) = crate::security::validate_buffer_line_lengths(text) {
                return Err(invalid_params(&err.to_string()));
            }
            let version_i64 =
                params.pointer("/textDocument/version").and_then(|v| v.as_i64()).unwrap_or(0);
            let version = i32::try_from(version_i64).unwrap_or(0);
            let language_id =
                params.pointer("/textDocument/languageId").and_then(|v| v.as_str()).unwrap_or("");

            tracing::debug!("Document opened: {}", uri);

            // Template guard: Mojolicious/TT template files are frequently opened
            // with an HTML/template language mode. Parsing those as plain Perl
            // creates noisy diagnostics and poor startup UX.
            if is_embedded_template_uri(uri) && !is_perl_language_id(language_id) {
                tracing::debug!(
                    "Skipping parse for template-like document {} (languageId={})",
                    uri,
                    language_id
                );

                let normalized_uri = self.normalize_uri_key(uri);
                // Guarded no-parse state still carries document identity
                // through the push-diagnostics sink (#11673).
                let guard_state = minimal_state(text, version);
                let symbols_identity = SymbolsIdentity::for_document(
                    &normalized_uri,
                    &guard_state.generation,
                    guard_state.current_generation(),
                );
                let identity = PushDiagnosticIdentity::for_document(
                    &normalized_uri,
                    &guard_state.generation,
                    guard_state.current_generation(),
                    self.workspace_identity_generation.load(Ordering::SeqCst),
                )
                .with_folder_config_generation(
                    self.project_config_generation_for_uri(&normalized_uri),
                );
                {
                    #[cfg(feature = "workspace")]
                    let _transition = self.indexing_transition_lock.lock();
                    self.documents.lock().insert(normalized_uri.clone(), guard_state);
                }
                // Guarded no-parse document: terminal readiness state (#11675).
                self.mark_active_document_guarded(
                    &normalized_uri,
                    &symbols_identity.document_instance,
                    symbols_identity.generation,
                    "template_parse_skipped",
                );

                let _outcome = self.commit_push_diagnostics(
                    &identity,
                    json!({
                        "uri": uri,
                        "diagnostics": []
                    }),
                    PushDiagnosticsDisposition::Clear,
                );
                self.clear_document_symbols_for_identity(&symbols_identity);

                return Ok(());
            }

            // Large file guard: skip parsing for oversized files
            let file_size = text.len();
            let size_limit = crate::state::max_file_size_bytes();
            if file_size > size_limit {
                tracing::warn!(
                    "Skipping parse for {} ({} bytes exceeds {} byte limit)",
                    uri,
                    file_size,
                    size_limit
                );

                // Store document state without AST
                let normalized_uri = self.normalize_uri_key(uri);
                let guard_state = minimal_state(text, version);
                let symbols_identity = SymbolsIdentity::for_document(
                    &normalized_uri,
                    &guard_state.generation,
                    guard_state.current_generation(),
                );
                let identity = PushDiagnosticIdentity::for_document(
                    &normalized_uri,
                    &guard_state.generation,
                    guard_state.current_generation(),
                    self.workspace_identity_generation.load(Ordering::SeqCst),
                )
                .with_folder_config_generation(
                    self.project_config_generation_for_uri(&normalized_uri),
                );
                {
                    #[cfg(feature = "workspace")]
                    let _transition = self.indexing_transition_lock.lock();
                    self.documents.lock().insert(normalized_uri.clone(), guard_state);
                }
                // Guarded no-parse document: terminal readiness state (#11675).
                self.mark_active_document_guarded(
                    &normalized_uri,
                    &symbols_identity.document_instance,
                    symbols_identity.generation,
                    "oversize_file_limit",
                );

                let _outcome = self.commit_push_diagnostics(
                    &identity,
                    json!({
                        "uri": uri,
                        "diagnostics": []
                    }),
                    PushDiagnosticsDisposition::Clear,
                );
                self.clear_document_symbols_for_identity(&symbols_identity);

                return Ok(());
            }

            // Binary content guard: skip parsing for binary files.
            // Detection is centralized in `perl_source_file::is_binary_content`.
            if is_binary_content(text) {
                tracing::warn!(
                    "Skipping parse for {} (binary content detected: null bytes present)",
                    uri
                );

                let normalized_uri = self.normalize_uri_key(uri);
                let guard_state = minimal_state(text, version);
                let symbols_identity = SymbolsIdentity::for_document(
                    &normalized_uri,
                    &guard_state.generation,
                    guard_state.current_generation(),
                );
                let identity = PushDiagnosticIdentity::for_document(
                    &normalized_uri,
                    &guard_state.generation,
                    guard_state.current_generation(),
                    self.workspace_identity_generation.load(Ordering::SeqCst),
                )
                .with_folder_config_generation(
                    self.project_config_generation_for_uri(&normalized_uri),
                );
                {
                    #[cfg(feature = "workspace")]
                    let _transition = self.indexing_transition_lock.lock();
                    self.documents.lock().insert(normalized_uri.clone(), guard_state);
                }
                // Guarded no-parse document: terminal readiness state (#11675).
                self.mark_active_document_guarded(
                    &normalized_uri,
                    &symbols_identity.document_instance,
                    symbols_identity.generation,
                    "binary_content",
                );

                let _outcome = self.commit_push_diagnostics(
                    &identity,
                    json!({
                        "uri": uri,
                        "diagnostics": [{
                            "range": {
                                "start": {"line": 0, "character": 0},
                                "end": {"line": 0, "character": 0}
                            },
                            "severity": 3,
                            "source": "perl-lsp",
                            "message": "File appears to contain binary content (null bytes detected). Perl diagnostics are disabled."
                        }]
                    }),
                    PushDiagnosticsDisposition::Replacement,
                );
                self.clear_document_symbols_for_identity(&symbols_identity);

                return Ok(());
            }

            // Notify coordinator of pending change (tracks parse storm)
            #[cfg(feature = "workspace")]
            if let Some(coordinator) = self.coordinator() {
                coordinator.notify_change(uri);
            }

            // Parse the document up to __DATA__ or __END__ marker.
            // No AST-only cache lookup: the retired AstCache stored only the
            // AST without parse errors, so a hit synthesised Vec::new() --
            // live semantic corruption for recovery-bearing source (#11215).
            // The parse runs inside a `RetainedRegexSession` (#7024) so this exact
            // source keeps its one canonical regex analysis. See `parse_worker`.
            let (ast, errors, regex_analysis) = {
                let code_text = crate::util::code_slice(text);
                let session = perl_parser_core::RetainedRegexSession::begin(code_text);
                let mut parser = match cancellation_token {
                    Some(token) => Parser::new_with_cancellation(code_text, token),
                    None => Parser::new(code_text),
                };
                match parser.parse() {
                    Ok(mut ast) => {
                        let table = session.finish(Some(&mut ast));
                        let errors = parser.errors().to_vec();
                        (Some(ast), errors, Arc::new(table))
                    }
                    Err(crate::error::ParseError::Cancelled) => {
                        tracing::debug!("Parse cancelled for {} — newer change pending", uri);
                        return Ok(());
                    }
                    Err(e) => (None, vec![e], Arc::new(session.finish(None))),
                }
            };

            // Convert AST to Arc for stable pointers
            let ast_arc = ast.map(Arc::new);

            let rope = ropey::Rope::from_str(text);

            // Store document state with normalized URI
            let normalized_uri = self.normalize_uri_key(uri);
            // #11305: the opened document instance accepts its first snapshot
            // at a non-zero generation so the workspace-source commit below
            // crosses the live API as an unambiguous live identity, never the
            // generation-zero sentinel shared with initial import.
            let generation = Arc::new(AtomicU32::new(FIRST_ACCEPTED_DOCUMENT_GENERATION.get()));

            // Initialize the incremental parsing state from the already-parsed
            // text (didOpen). Off by default (#3396): the committed AST that
            // providers read comes from the full parse above, and nothing on the
            // read path consumes these fields, so they are only maintained when
            // `set_incremental_eager(true)` opts into the dormant fast-path.
            // code_slice is applied here to match what the full parser sees.
            #[cfg(feature = "incremental")]
            let (incremental_doc, incremental_state) = if self
                .incremental_eager
                .load(Ordering::Relaxed)
            {
                use perl_parser::incremental::IncrementalState;
                use perl_parser::incremental::incremental_document::IncrementalDocument;
                let code_text = crate::util::code_slice(text);
                let inc_doc = match IncrementalDocument::new(code_text.to_string()) {
                    Ok(doc) => Some(doc),
                    Err(e) => {
                        tracing::warn!(
                            "Incremental parsing init failed for {}, falling back to full parsing: {}",
                            uri,
                            e
                        );
                        None
                    }
                };
                // IncrementalState tracks lexer checkpoints (Gap A, #2080) so
                // small ranged edits re-lex from the nearest safe boundary.
                let inc_state = Some(IncrementalState::new(code_text.to_string()));
                (inc_doc, inc_state)
            } else {
                (None, None)
            };

            let mut doc_state = DocumentState::from_parts(
                rope.clone(),
                text.to_string(),
                version,
                Arc::clone(&generation),
            );
            #[cfg(feature = "incremental")]
            {
                doc_state.incremental_doc = incremental_doc;
                doc_state.incremental_state = incremental_state;
            }
            // Publish the parse result as a single ParsedSnapshot rather than
            // writing ast/parse_errors/parent_map/degradation_tier
            // separately -- see `state::ParsedSnapshot`. `from_parse_result`
            // derives content_hash/parent_map/degradation_tier internally so
            // they can never disagree with `ast_arc`/`errors`/`text`. didOpen
            // always starts at its freshly minted first accepted generation
            // (created above, never edited yet), so this publication always
            // succeeds synchronously.
            let doc_generation = doc_state.current_generation();
            // Accepted-ticket identity for this open's parse-derived symbol
            // commit (#11674): the store mutation validates it at the sink
            // boundary, not merely before the handler section.
            let symbol_identity =
                SymbolsIdentity::for_document(&normalized_uri, &generation, doc_generation);
            // Active-document parser readiness for this exact generation is
            // installed BEFORE the accepted state lands (#11675): the entry
            // starts pending and can only advance through the acceptance and
            // required-effect stages below.
            self.install_active_document_pending(&normalized_uri, uri, &generation, doc_generation);
            let snapshot = Arc::new(
                ParsedSnapshot::from_parse_result(doc_generation, text, ast_arc.clone(), errors)
                    .with_regex_analysis(regex_analysis),
            );
            if crate::runtime::text_sync_work::is_enabled() {
                let tail = uri_tail(uri);
                let byte_len = u64::try_from(text.len()).unwrap_or(u64::MAX);
                crate::runtime::text_sync_work::record_full_source_bytes_copied(
                    tail.clone(),
                    Some(version),
                    doc_generation,
                    byte_len,
                    "did_open_document_state_owned_string",
                    "document_state",
                    "sync",
                );
            }
            if doc_state.publish_parsed_if_current(doc_generation, Arc::clone(&snapshot))
                && crate::runtime::text_sync_work::is_enabled()
            {
                crate::runtime::text_sync_work::record_accepted_parsed_snapshot(
                    uri_tail(uri),
                    doc_generation,
                    u64::try_from(text.len()).unwrap_or(u64::MAX),
                    "sync",
                );
            }

            {
                #[cfg(feature = "workspace")]
                let _transition = self.indexing_transition_lock.lock();
                self.documents.lock().insert(normalized_uri.clone(), doc_state);
            }
            let acceptance_class = if ast_arc.is_none() {
                crate::runtime::readiness::ParserAcceptanceClass::Failed
            } else if !snapshot.parse_errors_arc().is_empty() {
                crate::runtime::readiness::ParserAcceptanceClass::RecoveredOrLimited
            } else {
                crate::runtime::readiness::ParserAcceptanceClass::Clean
            };
            self.mark_active_document_parser_accepted(
                &normalized_uri,
                &generation,
                doc_generation,
                acceptance_class,
                None,
            );

            // Single-file mode: this cold didOpen path is the only production
            // moment that can populate the retained single-file project
            // authority (the initialize-time pass runs before any document
            // exists). Refresh it before the first publish so the documented
            // `[perl].version` PL900 fallback reaches the opened document
            // (#13195 review).
            self.refresh_single_file_project_config_if_unowned();

            if let Some(ref ast) = ast_arc {
                self.commit_document_symbols_from_ast(&symbol_identity, ast, text);
                // Update the workspace-wide index for cross-file features.
                // Indexing runs in a background task so the handler returns
                // immediately without blocking on file I/O or symbol extraction.
                // `notify_parse_complete` is called inside the background task.
                #[cfg(feature = "workspace")]
                if let Some(coordinator) = self.coordinator()
                    && let Ok(url) = url::Url::parse(uri)
                {
                    let workspace_index = Arc::clone(coordinator.index());
                    let coordinator_clone = Arc::clone(coordinator);
                    let text_owned = text.to_string();
                    let uri_owned = uri.to_string();
                    let generation = Arc::clone(&generation);
                    let documents_for_task =
                        parse_worker::DocumentsHandle(Arc::clone(&self.documents));
                    let normalized_uri_owned = normalized_uri.clone();
                    let indexing_transition_lock = Arc::clone(&self.indexing_transition_lock);
                    let indexing_in_progress = Arc::clone(&self.indexing_in_progress);
                    let task_counter = Arc::clone(&self.pending_index_task_count);
                    task_counter.fetch_add(1, Ordering::SeqCst);

                    let task = move || {
                        // #11305: the SAME sanctioned oracle every deferred
                        // post-parse side effect uses -- revalidates the exact
                        // document instance (`Arc::ptr_eq`) AND accepted
                        // generation immediately before commit. A close/reopen
                        // installs a fresh Arc even at an equal numeric value,
                        // so held work from a prior open cannot commit here
                        // (reopen ABA), and a newer edit advances the numeric
                        // past `FIRST_ACCEPTED_DOCUMENT_GENERATION`.
                        // Avoid preparing work that was superseded in the queue.
                        // The guarded check below still owns publication.
                        let committed = if document_generation_still_current(
                            &documents_for_task,
                            &normalized_uri_owned,
                            FIRST_ACCEPTED_DOCUMENT_GENERATION.get(),
                            &generation,
                        ) {
                            workspace_index.index_live_file_with_guard(
                                url,
                                text_owned,
                                SourceCommit::new(FIRST_ACCEPTED_DOCUMENT_GENERATION),
                                || {
                                    let transition = indexing_transition_lock.lock();
                                    commit_parse_effect_if_current(
                                        &documents_for_task,
                                        &normalized_uri_owned,
                                        FIRST_ACCEPTED_DOCUMENT_GENERATION.get(),
                                        &generation,
                                        || transition,
                                    )
                                },
                            )
                        } else {
                            None
                        };
                        // Report completion before the readiness check below. The
                        // last open of a burst ends the parse storm here, and only
                        // then can that check see an index nobody is building.
                        coordinator_clone.notify_parse_complete(&uri_owned);
                        match committed {
                            Some(SourceCommitOutcome::Accepted | SourceCommitOutcome::NoOp) => {
                                // Active-document readiness is minted by the
                                // accepted-ticket readiness state machine
                                // (#11675) when the required core effects
                                // attach -- NOT by this workspace-index
                                // commit. Workspace-index lifecycle
                                // bookkeeping below stays here.
                                // A claimed workspace scan owns the Ready
                                // transition. Until its thread has moved the
                                // coordinator to Scanning, the phase is still
                                // Idle; promoting a one-file index to Ready
                                // here would let cross-file readers skip the
                                // readiness wait and answer from this file
                                // alone. The slot is claimed and released under
                                // `indexing_transition_lock`, so check it there.
                                let _transition = indexing_transition_lock.lock();
                                if !indexing_in_progress.load(Ordering::Acquire)
                                    && matches!(
                                        coordinator_clone.state(),
                                        IndexState::Building { phase: IndexPhase::Idle, .. }
                                    )
                                {
                                    let symbol_count = workspace_index.symbol_count();
                                    let file_count = workspace_index.file_count();
                                    coordinator_clone.transition_to_ready(file_count, symbol_count);
                                    tracing::info!(
                                        "Index transitioned to Ready after first file \
                                             (symbols: {})",
                                        symbol_count
                                    );
                                }
                            }
                            Some(SourceCommitOutcome::RejectedStale) => {
                                tracing::debug!(
                                    uri = %uri_owned,
                                    "Skipping superseded background open-index task after \
                                     document close/change"
                                );
                            }
                            Some(SourceCommitOutcome::Failed(e)) => {
                                // The open buffer stays authoritative; only
                                // workspace facts lag (typed failed).
                                tracing::warn!("Failed to index file {}: {}", uri_owned, e);
                            }
                            None => {
                                tracing::debug!(
                                    uri = %uri_owned,
                                    "Skipping stale background index task after document \
                                     close/change"
                                );
                            }
                        }
                        task_counter.fetch_sub(1, Ordering::SeqCst);
                    };

                    // Spawn on the tokio blocking pool when a runtime is available
                    // (production path via Scheduler).  Fall back to synchronous
                    // execution in unit tests that construct LspServer directly.
                    match tokio::runtime::Handle::try_current() {
                        Ok(handle) => {
                            handle.spawn_blocking(task);
                            // Diagnostics are published below; coordinator completion
                            // happens asynchronously in the background task.
                        }
                        Err(_) => {
                            task();
                        }
                    }
                    // Skip the synchronous notify_parse_complete below — it was
                    // moved into the background task (or run inline on fallback).
                    self.publish_parse_errors_fast(uri);
                    self.publish_diagnostics_debounced(uri);
                    return Ok(());
                }
            } else {
                // Current parse failure supersedes old exact symbols via the
                // sink's declared clear policy (#11674).
                self.clear_document_symbols_for_identity(&symbol_identity);
            }

            // Notify coordinator that all work (parse + index) is complete (may trigger recovery)
            // Reached only when: no coordinator, URL parse fails, or workspace feature is off.
            #[cfg(feature = "workspace")]
            if let Some(coordinator) = self.coordinator() {
                coordinator.notify_parse_complete(uri);
            }

            // Send diagnostics (use original URI for client notification)
            self.publish_parse_errors_fast(uri);
            self.publish_diagnostics_debounced(uri);
        }

        Ok(())
    }

    /// Convenience wrapper to open a document from tests
    pub fn did_open(&self, params: Value) -> Result<(), JsonRpcError> {
        self.handle_did_open(Some(params))
    }

    /// Handle didChange notification.
    ///
    /// Delegates to [`Self::handle_did_change_with_cancellation`] with no token.
    pub(crate) fn handle_did_change(&self, params: Option<Value>) -> Result<(), JsonRpcError> {
        self.handle_did_change_with_cancellation(params, None)
    }

    /// Handle didChange with an optional parser cancellation token.
    ///
    /// When a cancellation token is provided the parser is constructed via
    /// `Parser::new_with_cancellation` so that setting the flag to `true` can
    /// cooperatively interrupt the parse.  Pass `None` for the legacy
    /// (non-cancellable) path.
    pub fn handle_did_change_with_cancellation(
        &self,
        params: Option<Value>,
        cancellation_token: Option<Arc<AtomicBool>>,
    ) -> Result<(), JsonRpcError> {
        let metadata_uri = Self::text_document_uri_of(params.as_ref());
        let result = self.handle_did_change_with_version_policy(params, cancellation_token, false);
        if let Some(uri) = metadata_uri.filter(|_| result.is_ok()) {
            self.refresh_metadata_for_document_uri(&uri);
        }
        result
    }

    /// Reconcile `didSave.text` through the normal full-document lifecycle.
    ///
    /// A save carries no new document version authority. The lifecycle still
    /// needs to advance the internal generation and enqueue a parse, but must
    /// preserve the latest client version already known for the buffer. The
    /// equal-version policy is therefore private to this save path.
    pub(crate) fn handle_did_save_text_replacement(
        &self,
        uri: &str,
        text: &str,
        version: i32,
    ) -> Result<(), JsonRpcError> {
        self.handle_did_change_with_version_policy(
            Some(serde_json::json!({
                "textDocument": {"uri": uri, "version": version},
                "contentChanges": [{"text": text}],
            })),
            None,
            true,
        )
    }

    fn handle_did_change_with_version_policy(
        &self,
        params: Option<Value>,
        cancellation_token: Option<Arc<AtomicBool>>,
        allow_same_version: bool,
    ) -> Result<(), JsonRpcError> {
        let _capture_owner =
            crate::runtime::text_sync_work::owner_scope(std::ptr::from_ref(self) as usize);
        if let Some(params) = params {
            // Direct callers bypass the JSON-RPC dispatcher, so retain the
            // same admission guard before accepted-state mutation.
            self.prepare_did_change_admission(Some(&params))?;
            // Sink-owned admission (#8895): same URI policy as didOpen,
            // enforced where the change is applied and judged on the
            // normalized key. Typed InvalidParams belongs to this method, not
            // generic preflight.
            let uri = params
                .pointer("/textDocument/uri")
                .and_then(|v| v.as_str())
                .ok_or_else(|| invalid_params("Missing required parameter: textDocument.uri"))?;
            let admission_key = self.normalize_uri_key(uri);
            let _capture_document = crate::runtime::text_sync_work::document_scope(&admission_key);
            if let Err(err) = crate::security::validate_document_uri(&admission_key) {
                return Err(invalid_params(&err.to_string()));
            }
            let incoming_version_i64 =
                params.pointer("/textDocument/version").and_then(|v| v.as_i64());
            let incoming_version = incoming_version_i64.and_then(|v| i32::try_from(v).ok());

            // Stop output based on the editor's predecessor even if the later
            // line bound rejects this buffer. Saves also cancel same-version work.
            self.cancel_document_streams_for_change(uri, incoming_version_i64, allow_same_version);

            let missing_changes: [Value; 0] = [];
            let changes = match params.get("contentChanges") {
                Some(Value::Array(items)) => items.as_slice(),
                _ => {
                    tracing::warn!(
                        "didChange contentChanges missing or not an array for {uri}; treating as Full-sync violation"
                    );
                    &missing_changes
                }
            };
            {
                // Phase-1 latency instrumentation (opt-in via PERL_LSP_TIMING).
                // Instrumentation only — no behavior change to the mutation path.
                let timing_on = crate::runtime::timing::is_enabled();
                let mut sync_path: &'static str =
                    if !self.incremental_eager_enabled() && self.parse_worker().is_some() {
                        "pending"
                    } else {
                        "sync_fallback"
                    };
                let t_did_change_start = std::time::Instant::now();

                // Get current document state or create new one. Disabled capture
                // must not allocate a bounded URI label on every edit.
                let work_uri_tail = if crate::runtime::text_sync_work::is_enabled() {
                    uri_tail(uri)
                } else {
                    String::new()
                };
                let work_gen_hint = if crate::runtime::text_sync_work::is_enabled() {
                    let docs = self.documents.lock();
                    docs.get(&self.normalize_uri_key(uri))
                        .or_else(|| docs.get(uri))
                        .map(|d| d.current_generation())
                        .unwrap_or(0)
                } else {
                    0
                };
                let t_lock_start = std::time::Instant::now();
                let mut documents = crate::runtime::text_sync_work::DocumentsLockScope::enter(
                    &self.documents,
                    work_uri_tail.clone(),
                    incoming_version,
                    work_gen_hint,
                    "did_change_mutation",
                    sync_path,
                );
                let lock_wait_ms = crate::runtime::timing::elapsed_ms(t_lock_start);
                let normalized_uri = self.normalize_uri_key(uri);
                let existing_doc =
                    documents.get(&normalized_uri).or_else(|| documents.get(uri)).cloned();

                // LSP requires didChange only for opened documents (#10254).
                // Applying any change — ranged or full — for a document we
                // never opened would fabricate state from an empty buffer
                // and publish answers for a document the client never
                // opened. Ignore the notification and wait for didOpen.
                if existing_doc.is_none() {
                    tracing::warn!("Ignoring didChange for unopened document {}", uri);
                    return Ok(());
                }

                let document_was_open = existing_doc.is_some();
                let mut doc_state =
                    existing_doc.unwrap_or_else(|| empty_state(incoming_version.unwrap_or(0)));

                // Ignore stale didChange notifications that arrive out of order.
                // We only gate on explicit client-provided versions; if a client omits
                // the version field we preserve legacy behavior and treat the change as new.
                if let Some(version) = incoming_version
                    && (version < doc_state.version
                        || (!allow_same_version && version == doc_state.version))
                {
                    tracing::debug!(
                        "Ignoring stale didChange for {} (incoming version {} <= current {})",
                        uri,
                        version,
                        doc_state.version
                    );
                    return Ok(());
                }

                // didChange version is required by LSP, but keep a fallback for tolerant
                // handling of non-conforming clients in tests/custom integrations.
                let version =
                    incoming_version.unwrap_or_else(|| doc_state.version.saturating_add(1));
                // Infer didOpen's template parse policy from the last publication,
                // not from `current_parsed()`. A Full-sync violation fail-closes
                // current facts (`None`) without meaning “this template was
                // intentionally skipped,” which would strand a previously parsed
                // Perl-mode `.ep`/`.tt` document after recovery.
                let skip_template_parse = is_embedded_template_uri(uri)
                    && doc_state
                        .latest_parsed()
                        .map(|s| s.degradation_tier())
                        .unwrap_or(DegradationTier::Minimal)
                        == DegradationTier::Minimal;

                let admission =
                    super::v0_18_text_sync_envelope::admit_full_document_changes(changes);
                // An admitted full replacement that cannot be stored is still a
                // synchronization loss: didChange is a notification, so
                // InvalidParams never reaches the client. Keep last-good text
                // as evidence and fail-close current answers until a later
                // acceptable full replacement, reopen, or restart.
                let admitted_or_unavailable = match admission {
                    super::v0_18_text_sync_envelope::FullDocumentAdmission::Accepted {
                        replacements,
                    } => {
                        // Every normalized member must pass the hard admission
                        // bound; a short final text cannot hide an earlier violation.
                        match replacements.iter().try_for_each(|text| {
                            crate::security::validate_buffer_line_lengths(text)
                        }) {
                            Ok(()) => {
                                Ok(super::v0_18_text_sync_envelope::final_full_replacement_text(
                                    &replacements,
                                )
                                .unwrap_or("")
                                .to_string())
                            }
                            Err(err) => {
                                tracing::warn!(
                                    "Admitted full replacement for {uri} exceeds per-line buffer bound ({err}); last-good text was not mutated"
                                );
                                Err((
                                    "admitted full replacement exceeds per-line buffer bound",
                                    None,
                                    None,
                                ))
                            }
                        }
                    }
                    super::v0_18_text_sync_envelope::FullDocumentAdmission::Violation {
                        reason,
                        change_index,
                    } => Err((
                        reason,
                        change_index,
                        Some(super::v0_18_text_sync_envelope::INVALID_CONTENT_CHANGE),
                    )),
                };
                let text = match admitted_or_unavailable {
                    Ok(text) => text,
                    Err((reason, change_index, error_category)) => {
                        if !document_was_open {
                            tracing::warn!(
                                "Ignoring unsupported didChange for unopened document {}: {reason}",
                                uri
                            );
                            return Ok(());
                        }
                        // Exact-process redaction (`lsp_text_sync_redaction`) requires
                        // URI context plus a stable category and member index, and
                        // forbids echoing member payloads in this event.
                        match (change_index, error_category) {
                            (Some(change_index), Some(error_category)) => tracing::warn!(
                                uri = %uri,
                                change_index,
                                error_category,
                                "{reason}; last-good text was not mutated"
                            ),
                            (None, Some(error_category)) => tracing::warn!(
                                uri = %uri,
                                error_category,
                                "{reason}; last-good text was not mutated"
                            ),
                            (_, None) => tracing::warn!(
                                "Full-sync unavailable for {uri}: {reason}; last-good text was not mutated"
                            ),
                        }
                        if let Some(observed) = incoming_version {
                            doc_state.observe_change_version(observed);
                        }
                        doc_state.mark_full_sync_required();
                        let desync_gen = doc_state.current_generation();
                        // Supersede predecessor parser-core readiness: generation
                        // advanced, but no replacement parse will run for this
                        // ticket. UnavailableTerminal is the honest current fact.
                        self.install_active_document_pending(
                            &normalized_uri,
                            uri,
                            &doc_state.generation,
                            desync_gen,
                        );
                        self.mark_active_document_parser_accepted(
                            &normalized_uri,
                            &doc_state.generation,
                            desync_gen,
                            crate::runtime::readiness::ParserAcceptanceClass::Failed,
                            Some("full_sync_required".to_string()),
                        );
                        let symbols_identity = SymbolsIdentity::for_document(
                            &normalized_uri,
                            &doc_state.generation,
                            desync_gen,
                        );
                        let identity = PushDiagnosticIdentity::for_document(
                            &normalized_uri,
                            &doc_state.generation,
                            desync_gen,
                            self.workspace_identity_generation.load(Ordering::SeqCst),
                        )
                        .with_folder_config_generation(
                            self.project_config_generation_for_uri(&normalized_uri),
                        );
                        documents.insert(normalized_uri.clone(), doc_state);
                        drop(documents);
                        let _outcome = self.commit_push_diagnostics(
                            &identity,
                            json!({
                                "uri": uri,
                                "diagnostics": []
                            }),
                            PushDiagnosticsDisposition::Clear,
                        );
                        self.clear_document_symbols_for_identity(&symbols_identity);
                        return Ok(());
                    }
                };

                // An admitted full replacement is the declared recovery path.
                doc_state.clear_full_sync_required();

                // Increment generation counter for this change
                let next_gen = doc_state.generation.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
                let target_version = version;

                // Pending readiness for the exact replacement generation,
                // installed before any parse work for it begins (#11675).
                // Supersedes the prior generation's readiness by construction.
                self.install_active_document_pending(
                    &normalized_uri,
                    uri,
                    &doc_state.generation,
                    next_gen,
                );

                use crate::textdoc::Doc;
                let t_apply_start = std::time::Instant::now();
                let doc = Doc { rope: ropey::Rope::from_str(&text), version };
                let apply_changes_ms = crate::runtime::timing::elapsed_ms(t_apply_start);

                let t_rope_start = std::time::Instant::now();
                let text_arc: std::sync::Arc<str> = std::sync::Arc::from(text.as_str());
                let rope_to_string_ms = crate::runtime::timing::elapsed_ms(t_rope_start);
                if crate::runtime::text_sync_work::is_enabled() {
                    let byte_len = u64::try_from(text.len()).unwrap_or(u64::MAX);
                    crate::runtime::text_sync_work::record_full_source_materialized(
                        work_uri_tail.clone(),
                        incoming_version,
                        next_gen,
                        byte_len,
                        "did_change_materialize",
                        sync_path,
                    );
                    crate::runtime::text_sync_work::record_full_source_bytes_copied(
                        work_uri_tail.clone(),
                        incoming_version,
                        next_gen,
                        byte_len,
                        "did_change_materialize",
                        "document_state",
                        sync_path,
                    );
                    crate::runtime::text_sync_work::record_full_source_allocation(
                        work_uri_tail.clone(),
                        incoming_version,
                        next_gen,
                        byte_len,
                        "did_change_arc_str",
                        "parse_job_transport",
                        sync_path,
                    );
                    crate::runtime::text_sync_work::record_full_source_bytes_copied(
                        work_uri_tail.clone(),
                        incoming_version,
                        next_gen,
                        byte_len,
                        "did_change_arc_str",
                        "parse_job_transport",
                        sync_path,
                    );
                    crate::runtime::text_sync_work::record_rope_rebuilt(
                        work_uri_tail.clone(),
                        incoming_version,
                        next_gen,
                        sync_path,
                    );
                }
                tracing::debug!("Document changed: {} (version {})", uri, version);

                #[cfg(feature = "incremental")]
                let incremental_edits_opt: Option<
                    perl_parser::incremental::incremental_edit::IncrementalEditSet,
                > = None;

                // The candidate is private until the line bound passes. Keep the
                // document lock so validation and these effects use the same
                // predecessor; rejection must preserve its generation/readiness.
                // No per-file cache invalidation here: the CriticService is
                // stateless (freshness is keyed by content/state fingerprint),
                // and the orchestrator's per-file violation cache was removed
                // with the old analyzer plumbing (#9062).

                // Keep template documents that were intentionally skipped on didOpen
                // in no-parse mode across subsequent didChange notifications.
                if skip_template_parse {
                    let normalized_uri = self.normalize_uri_key(uri);
                    doc_state = minimal_state_from_rope(
                        doc.rope.clone(),
                        text.to_string(),
                        version,
                        doc_state.generation.clone(),
                    );
                    let symbols_identity = SymbolsIdentity::for_document(
                        &normalized_uri,
                        &doc_state.generation,
                        doc_state.current_generation(),
                    );
                    let identity = PushDiagnosticIdentity::for_document(
                        &normalized_uri,
                        &doc_state.generation,
                        doc_state.current_generation(),
                        self.workspace_identity_generation.load(Ordering::SeqCst),
                    )
                    .with_folder_config_generation(
                        self.project_config_generation_for_uri(&normalized_uri),
                    );
                    documents.insert(normalized_uri.clone(), doc_state);
                    // Guarded no-parse document: terminal readiness state (#11675).
                    self.mark_active_document_guarded(
                        &normalized_uri,
                        &symbols_identity.document_instance,
                        symbols_identity.generation,
                        "template_parse_skipped",
                    );
                    drop(documents);

                    let _outcome = self.commit_push_diagnostics(
                        &identity,
                        json!({
                            "uri": uri,
                            "diagnostics": []
                        }),
                        PushDiagnosticsDisposition::Clear,
                    );
                    self.clear_document_symbols_for_identity(&symbols_identity);

                    return Ok(());
                }

                // Large file guard: skip parsing for oversized files
                let file_size = text.len();
                let size_limit = crate::state::max_file_size_bytes();
                if file_size > size_limit {
                    tracing::warn!(
                        "Skipping parse for {} ({} bytes exceeds {} byte limit)",
                        uri,
                        file_size,
                        size_limit
                    );

                    // Update document state without AST
                    let normalized_uri = self.normalize_uri_key(uri);
                    doc_state = minimal_state_from_rope(
                        doc.rope.clone(),
                        text.to_string(),
                        version,
                        doc_state.generation.clone(),
                    );
                    let symbols_identity = SymbolsIdentity::for_document(
                        &normalized_uri,
                        &doc_state.generation,
                        doc_state.current_generation(),
                    );
                    let identity = PushDiagnosticIdentity::for_document(
                        &normalized_uri,
                        &doc_state.generation,
                        doc_state.current_generation(),
                        self.workspace_identity_generation.load(Ordering::SeqCst),
                    )
                    .with_folder_config_generation(
                        self.project_config_generation_for_uri(&normalized_uri),
                    );
                    documents.insert(normalized_uri.clone(), doc_state);
                    // Guarded no-parse document: terminal readiness state (#11675).
                    self.mark_active_document_guarded(
                        &normalized_uri,
                        &symbols_identity.document_instance,
                        symbols_identity.generation,
                        "oversize_file_limit",
                    );
                    drop(documents);

                    let _outcome = self.commit_push_diagnostics(
                        &identity,
                        json!({
                            "uri": uri,
                            "diagnostics": []
                        }),
                        PushDiagnosticsDisposition::Clear,
                    );
                    self.clear_document_symbols_for_identity(&symbols_identity);

                    return Ok(());
                }

                // Binary content guard: skip parsing for binary files.
                // Detection is centralized in `perl_source_file::is_binary_content`.
                if is_binary_content(&text) {
                    tracing::warn!(
                        "Skipping parse for {} (binary content detected via didChange)",
                        uri
                    );

                    let normalized_uri = self.normalize_uri_key(uri);
                    doc_state = minimal_state_from_rope(
                        doc.rope.clone(),
                        text.to_string(),
                        version,
                        doc_state.generation.clone(),
                    );
                    let symbols_identity = SymbolsIdentity::for_document(
                        &normalized_uri,
                        &doc_state.generation,
                        doc_state.current_generation(),
                    );
                    let identity = PushDiagnosticIdentity::for_document(
                        &normalized_uri,
                        &doc_state.generation,
                        doc_state.current_generation(),
                        self.workspace_identity_generation.load(Ordering::SeqCst),
                    )
                    .with_folder_config_generation(
                        self.project_config_generation_for_uri(&normalized_uri),
                    );
                    documents.insert(normalized_uri.clone(), doc_state);
                    // Guarded no-parse document: terminal readiness state (#11675).
                    self.mark_active_document_guarded(
                        &normalized_uri,
                        &symbols_identity.document_instance,
                        symbols_identity.generation,
                        "binary_content",
                    );
                    drop(documents);

                    let _outcome = self.commit_push_diagnostics(
                        &identity,
                        json!({
                            "uri": uri,
                            "diagnostics": [{
                                "range": {
                                    "start": {"line": 0, "character": 0},
                                    "end": {"line": 0, "character": 0}
                                },
                                "severity": 3,
                                "source": "perl-lsp",
                                "message": "File appears to contain binary content (null bytes detected). Perl diagnostics are disabled."
                            }]
                        }),
                        PushDiagnosticsDisposition::Replacement,
                    );
                    self.clear_document_symbols_for_identity(&symbols_identity);

                    return Ok(());
                }

                // ---- Off-lock async parse path (#3396 Phase 3, default) ----
                //
                // Active whenever a parse worker is installed (the
                // production runtime via `Scheduler::new`, or a test that
                // opted in explicitly) AND the dormant `incremental_eager`
                // fast-path is not in play (that flag needs its own parse
                // to happen synchronously under this same lock -- see
                // `DocumentState::incremental_doc`/`incremental_state`
                // docs). Falls through to the synchronous fallback path
                // below otherwise, so a bare `LspServer::new()` (used by
                // hundreds of existing unit tests that assert
                // `current_parsed()` is available immediately after
                // `handle_did_change` returns) is unaffected.
                if !self.incremental_eager_enabled()
                    && let Some(worker) = self.parse_worker()
                {
                    // Commit the text-only mutation now; the parse +
                    // parent-map + publish happen off this lock, in the
                    // worker. `current_parsed()` reports `None` for
                    // this document until the worker publishes for
                    // `next_gen` (or forever, if a newer edit
                    // supersedes it first); `latest_parsed()` keeps
                    // answering with the pre-edit snapshot in the
                    // meantime -- see `state::DocumentState` module
                    // docs and the #3589 pending-parse provider
                    // policies.
                    doc_state.replace_text_state(doc.rope.clone(), text_arc.to_string(), version);
                    if crate::runtime::text_sync_work::is_enabled() {
                        let byte_len = u64::try_from(text_arc.len()).unwrap_or(u64::MAX);
                        crate::runtime::text_sync_work::record_full_source_bytes_copied(
                            work_uri_tail.clone(),
                            incoming_version,
                            next_gen,
                            byte_len,
                            "replace_text_state_owned_string",
                            "document_state",
                            sync_path,
                        );
                    }
                    #[cfg(feature = "incremental")]
                    {
                        doc_state.incremental_doc = None;
                        doc_state.incremental_state = None;
                    }
                    let generation_handle = doc_state.generation.clone();
                    // Coordinator notification for a NEW pending-parse
                    // lifecycle (tracks parse storm) is fired from INSIDE
                    // `enqueue` itself. Admission is checked under the
                    // coordinator state lock, so shutdown cannot win between
                    // worker selection and queue insertion. If it already
                    // won, retain `doc_state` and continue through the
                    // synchronous fallback below rather than stranding the
                    // text-only mutation.
                    let enqueue_result = worker.try_enqueue(
                        uri.to_string(),
                        normalized_uri.clone(),
                        next_gen,
                        Arc::clone(&generation_handle),
                        Arc::clone(&text_arc),
                        allow_same_version,
                    );
                    if enqueue_result.is_ok() {
                        sync_path = "async";
                        if crate::runtime::text_sync_work::is_enabled() {
                            crate::runtime::text_sync_work::record_source_buffer_share(
                                work_uri_tail.clone(),
                                next_gen,
                                "parse_worker_enqueue",
                                "parse_worker",
                                sync_path,
                            );
                            let byte_len = u64::try_from(text_arc.len()).unwrap_or(u64::MAX);
                            crate::runtime::text_sync_work::record_parse_worker_enqueue(
                                work_uri_tail,
                                next_gen,
                                byte_len,
                                sync_path,
                            );
                        }
                        documents.insert(normalized_uri.clone(), doc_state);
                        drop(documents);

                        if timing_on {
                            use crate::runtime::timing::{TimingSpan, elapsed_ms, emit};
                            let tail = uri_tail(uri);
                            let bytes = text.len();
                            let edits = changes.len();
                            let ver = i64::from(version);
                            let total_ms = elapsed_ms(t_did_change_start);
                            for (name, ms) in [
                                ("didChange.total", total_ms),
                                ("didChange.lock_wait", lock_wait_ms),
                                ("didChange.apply_changes", apply_changes_ms),
                                ("didChange.rope_to_string", rope_to_string_ms),
                            ] {
                                emit(TimingSpan::document(
                                    name,
                                    ms,
                                    tail.clone(),
                                    ver,
                                    bytes,
                                    edits,
                                ));
                            }
                        }

                        return Ok(());
                    }

                    tracing::debug!(
                        "parse worker stopped during didChange admission for {}; using synchronous fallback",
                        uri
                    );
                }

                // ---- Synchronous fallback path (unchanged behavior) ----
                // Active when no worker is installed, or `incremental_eager`
                // opted into the dormant fast-path that needs the parse
                // to happen synchronously under this same lock. Every call
                // here fully parses before returning (no coalescing is
                // possible), so `notify_change` below is always followed by
                // exactly one matching `notify_parse_complete` for THIS
                // edit -- unlike the async branch above, this unconditional
                // call is already balanced.
                #[cfg(feature = "workspace")]
                if let Some(coordinator) = self.coordinator() {
                    coordinator.notify_change(uri);
                }

                // Parse the document up to __DATA__ or __END__ marker.
                // No AST-only cache lookup: the retired AstCache stored only
                // the AST without parse errors, so a hit synthesised Vec::new()
                // -- live semantic corruption for recovery-bearing source
                // (#11215).
                let t_parse_start = std::time::Instant::now();
                // Retained canonical regex analysis for this generation (#7024).
                let (ast, errors, regex_analysis) = {
                    let code_text = crate::util::code_slice(&text);
                    let session = perl_parser_core::RetainedRegexSession::begin(code_text);
                    let mut parser = match cancellation_token {
                        Some(token) => Parser::new_with_cancellation(code_text, token),
                        None => Parser::new(code_text),
                    };
                    match parser.parse() {
                        Ok(mut ast) => {
                            let table = session.finish(Some(&mut ast));
                            let errors = parser.errors().to_vec();
                            (Some(ast), errors, Arc::new(table))
                        }
                        Err(crate::error::ParseError::Cancelled) => {
                            tracing::debug!("Parse cancelled for {} — newer change pending", uri);
                            // The cooperative cancellation flag fired mid-parse — record
                            // it so a typing storm's discarded parses are observable.
                            if timing_on {
                                crate::runtime::timing::emit(
                                    crate::runtime::timing::TimingSpan::labeled(
                                        "parse.cancel_seen",
                                        crate::runtime::timing::elapsed_ms(t_did_change_start),
                                        uri_tail(uri),
                                    ),
                                );
                            }
                            return Ok(());
                        }
                        Err(e) => (None, vec![e], Arc::new(session.finish(None))),
                    }
                };
                let full_parse_ms = crate::runtime::timing::elapsed_ms(t_parse_start);

                // Convert AST to Arc for stable pointers
                let ast_arc = ast.map(Arc::new);

                // Build the ParsedSnapshot now, while `errors` is still
                // available to move -- `from_parse_result` derives
                // content_hash/parent_map/degradation_tier internally from
                // `text`/`ast_arc`/`errors` so they can never disagree (see
                // `state::ParsedSnapshot`). Timed as `parent_map_ms` since
                // parent-map construction (inside `from_parse_result`)
                // dominates this call's cost; hashing and tier derivation
                // are cheap by comparison. Published later, once `doc_state`
                // has been rebuilt below.
                let t_parent_map_start = std::time::Instant::now();
                let snapshot = Arc::new(
                    ParsedSnapshot::from_parse_result(next_gen, &text, ast_arc.clone(), errors)
                        .with_regex_analysis(regex_analysis),
                );
                let parent_map_ms = crate::runtime::timing::elapsed_ms(t_parent_map_start);

                let t_incremental_start = std::time::Instant::now();
                // Maintain the per-document incremental parsing state — but only
                // when eagerly opted in (#3396). The committed AST that every
                // provider reads was produced by the full `Parser::new` parse
                // above; `incremental_doc` / `incremental_state` feed nothing on
                // the read path, so on the default keystroke path we skip this
                // work entirely (it measured ~14x the full parse while committing
                // nothing to the AST). The stale prior state, if any, is dropped
                // when `doc_state` is reassigned below. Toggling this changes
                // neither the committed AST, parse errors, parent map, nor the
                // stale-read generation semantics.
                #[cfg(feature = "incremental")]
                let (incremental_doc, incremental_state) = if self
                    .incremental_eager
                    .load(Ordering::Relaxed)
                {
                    // Update or reinitialize IncrementalDocument for the new text.
                    // - Ranged edits: apply to existing incremental_doc (fast path).
                    // - Full replace or no existing doc: reinitialize from new text (fallback).
                    // Clone the edit set so the incremental_state block below can also use it.
                    let incremental_edits_opt_clone = incremental_edits_opt.clone();
                    let incremental_doc = {
                        use perl_parser::incremental::incremental_document::IncrementalDocument;
                        let code_text = crate::util::code_slice(&text);
                        match (doc_state.incremental_doc.take(), incremental_edits_opt) {
                            (Some(mut inc), Some(edits)) => {
                                // Try applying the incremental edits to the existing tree
                                match inc.apply_edits(&edits) {
                                    Ok(()) => Some(inc),
                                    Err(e) => {
                                        // Fallback: reinitialize from the post-change source
                                        tracing::warn!(
                                            "Incremental edit application failed for {}, reinitializing: {}",
                                            uri,
                                            e
                                        );
                                        match IncrementalDocument::new(code_text.to_string()) {
                                            Ok(doc) => Some(doc),
                                            Err(e2) => {
                                                tracing::warn!(
                                                    "Incremental parsing reinit failed for {}, falling back to full parsing: {}",
                                                    uri,
                                                    e2
                                                );
                                                None
                                            }
                                        }
                                    }
                                }
                            }
                            // Full-document replace or no prior incremental state: reinitialize
                            _ => match IncrementalDocument::new(code_text.to_string()) {
                                Ok(doc) => Some(doc),
                                Err(e) => {
                                    tracing::warn!(
                                        "Incremental parsing reinit failed for {}, falling back to full parsing: {}",
                                        uri,
                                        e
                                    );
                                    None
                                }
                            },
                        }
                    };

                    // Apply edits to the checkpoint-based IncrementalState (Gap A, #2080).
                    //
                    // On a ranged edit we try to apply via `perl_parser::incremental::apply_edits`,
                    // which re-lexes from the nearest checkpoint rather than offset 0. This speeds
                    // up the token stream used by downstream passes for large files. On failure
                    // (edit > 64 KB, > 10 changed lines, or no prior state) we reinitialize the
                    // state from the already-parsed `text` so future edits can use checkpoints.
                    //
                    // The AST for this change still comes from the `Parser::new` call above —
                    // `IncrementalState` speeds up the lexer pass only; the parser pass is unchanged.
                    let incremental_state = {
                        use perl_parser::incremental::{
                            Edit as IncEdit, IncrementalState, apply_edits as inc_apply_edits,
                        };
                        let code_text = crate::util::code_slice(&text);
                        match (doc_state.incremental_state.take(), &incremental_edits_opt_clone) {
                            (Some(mut inc_state), Some(edit_set)) => {
                                // Convert IncrementalEditSet -> Vec<IncEdit> for apply_edits
                                let edits: Vec<IncEdit> = edit_set
                                    .edits
                                    .iter()
                                    .map(|e| IncEdit {
                                        start_byte: e.start_byte,
                                        old_end_byte: e.old_end_byte,
                                        new_end_byte: e.start_byte + e.new_text.len(),
                                        new_text: e.new_text.clone(),
                                    })
                                    .collect();
                                match inc_apply_edits(&mut inc_state, &edits) {
                                    Ok(result) => {
                                        tracing::debug!(
                                            "Incremental state fast-path for {}: reparsed {} of {} bytes",
                                            uri,
                                            result.reparsed_bytes,
                                            inc_state.source.len()
                                        );
                                        Some(inc_state)
                                    }
                                    Err(e) => {
                                        // Fast-path failed (e.g. large edit); reinitialize checkpoints
                                        tracing::debug!(
                                            "Incremental state apply_edits failed for {}, reinitializing: {}",
                                            uri,
                                            e
                                        );
                                        Some(IncrementalState::new(code_text.to_string()))
                                    }
                                }
                            }
                            // Full-document replace or no prior state: reinitialize checkpoints
                            _ => Some(IncrementalState::new(code_text.to_string())),
                        }
                    };
                    (incremental_doc, incremental_state)
                } else {
                    // Default path: the incremental edit set and any prior
                    // incremental state are simply dropped — nothing reads them.
                    (None, None)
                };
                let incremental_doc_update_ms =
                    crate::runtime::timing::elapsed_ms(t_incremental_start);

                // Update document state's text fields IN PLACE (not a fresh
                // `DocumentState::from_parts`) so the previously-published
                // snapshot -- whatever was published for the pre-edit
                // generation -- is preserved rather than silently
                // discarded. `generation` was
                // already bumped to `next_gen` above (same Arc<AtomicU32>),
                // before this edit's text was applied, so `current_parsed()`
                // already reports stale for the remainder of this handler
                // (correctly: the just-parsed snapshot below hasn't
                // published yet) while `latest_parsed()` keeps exposing the
                // pre-edit snapshot until the `publish_parsed_if_current`
                // call below lands the new one -- see
                // `state::DocumentState::replace_text_state`.
                doc_state.replace_text_state(doc.rope.clone(), text_arc.to_string(), version);
                #[cfg(feature = "incremental")]
                {
                    doc_state.incremental_doc = incremental_doc;
                    doc_state.incremental_state = incremental_state;
                }
                // Publish the snapshot built above -- `doc_state`'s
                // generation Arc was already bumped to `next_gen` earlier
                // (same atomic, cloned), so this publication always succeeds
                // in today's synchronous parse-under-the-lock world. Clone
                // (not move) so `snapshot` is still available below to
                // build the `PublishedParseTicket` for
                // `run_post_parse_side_effects`.
                doc_state.publish_parsed_if_current(next_gen, Arc::clone(&snapshot));

                // Check if a newer change arrived while we were parsing
                if let Some(existing_doc) = self.get_document(documents.guard(), uri)
                    && (existing_doc.generation.load(Ordering::SeqCst) != next_gen
                        || existing_doc.version > target_version)
                {
                    tracing::debug!(
                        "Discarding stale parse result for {} (gen {} != {} or version {} > {})",
                        uri,
                        next_gen,
                        existing_doc.generation.load(Ordering::SeqCst),
                        existing_doc.version,
                        target_version
                    );
                    // Still notify completion even if discarding, to keep coordinator state consistent
                    #[cfg(feature = "workspace")]
                    if let Some(coordinator) = self.coordinator() {
                        coordinator.notify_parse_complete(uri);
                    }
                    return Ok(());
                }

                let generation_for_index_task = doc_state.generation.clone();
                let t_commit_start = std::time::Instant::now();
                documents.insert(normalized_uri.clone(), doc_state);
                // The synchronous parse published its snapshot: the exact
                // ticket for this generation is now accepted (#11675).
                self.mark_active_document_parser_accepted(
                    &normalized_uri,
                    &generation_for_index_task,
                    next_gen,
                    if snapshot.ast().is_none() {
                        crate::runtime::readiness::ParserAcceptanceClass::Failed
                    } else if !snapshot.parse_errors_arc().is_empty() {
                        crate::runtime::readiness::ParserAcceptanceClass::RecoveredOrLimited
                    } else {
                        crate::runtime::readiness::ParserAcceptanceClass::Clean
                    },
                    None,
                );

                // Must drop the lock before calling publish_diagnostics
                drop(documents);
                let commit_ms = crate::runtime::timing::elapsed_ms(t_commit_start);

                // Emit the phase-1 didChange timing spans (opt-in). This is the
                // mutation critical section: every span above ran while the
                // documents lock was held, so a keystroke's read latency includes
                // the full-parse + parent-map cost recorded here.
                if timing_on {
                    use crate::runtime::timing::{TimingSpan, elapsed_ms, emit};
                    let tail = uri_tail(uri);
                    let bytes = text.len();
                    let edits = changes.len();
                    let ver = i64::from(version);
                    let total_ms = elapsed_ms(t_did_change_start);
                    for (name, ms) in [
                        ("didChange.total", total_ms),
                        ("didChange.lock_wait", lock_wait_ms),
                        ("didChange.apply_changes", apply_changes_ms),
                        ("didChange.rope_to_string", rope_to_string_ms),
                        ("didChange.full_parse", full_parse_ms),
                        ("didChange.parent_map", parent_map_ms),
                        ("didChange.incremental_doc_update", incremental_doc_update_ms),
                        ("didChange.commit", commit_ms),
                    ] {
                        emit(TimingSpan::document(name, ms, tail.clone(), ver, bytes, edits));
                    }
                }

                // Symbol reindex, workspace index, diagnostics -- shared
                // with the async parse worker's post-publish callback (see
                // `Self::run_post_parse_side_effects`). Only reached here
                // after a successful synchronous publish above, matching
                // the worker's "only after a successful, freshness-gated
                // publish" invariant. `ast_arc` is intentionally not passed
                // separately -- the ticket carries `snapshot`, and every
                // side effect derives `ast` from `snapshot.ast()` so there
                // is exactly one source of truth for it.
                self.run_post_parse_side_effects(parse_worker::PublishedParseTicket {
                    uri: uri.to_string(),
                    document_instance: generation_for_index_task,
                    generation: next_gen,
                    snapshot,
                    text: Arc::from(text.as_str()),
                    refresh_consumers_after_index: allow_same_version,
                    // No worker, no queue, no `finish()` settle hook on
                    // this path -- `run_post_parse_side_effects` must keep
                    // firing `notify_parse_complete` itself. See
                    // `PublishedParseTicket`'s doc comment and #3660.
                    settle_notified_by_worker: false,
                });
            }
        }

        Ok(())
    }

    /// Run post-parse side effects (symbol reindex, workspace index,
    /// diagnostics) for a just-published parse carried by `ticket`.
    ///
    /// Shared by the synchronous fallback path (called inline, after its
    /// own `publish_parsed_if_current`) and the async parse worker's
    /// post-publish callback (`LspServer::install_default_parse_worker`,
    /// invoked from `parse_worker::process_job` only after a successful
    /// freshness-gated publish). Every call site must only reach this
    /// method after a publish it knows to have succeeded -- a rejected
    /// publish must never call this, or a stale generation's diagnostics /
    /// index entry / symbol table would leak past the freshness gate that
    /// exists specifically to prevent that.
    ///
    /// ## Publication validity != side-effect validity
    ///
    /// A successful `publish_parsed_if_current` proves the snapshot was
    /// current *at publish time* -- it does not prove these *deferred*
    /// side effects are still current by the time they actually commit.
    /// Between the async worker's publish-lock release and each side effect
    /// below actually running, a newer edit can land and supersede
    /// `ticket.generation`. Every mutating side effect therefore commits
    /// through [`Self::commit_parse_effect_if_current`] -- the single
    /// sanctioned oracle that re-validates freshness immediately before
    /// commit, not merely once at this method's entry. This makes "a side
    /// effect forgot to re-check freshness at all" structurally impossible
    /// to introduce by accident: there is no other sanctioned way to write
    /// parse-derived state, so a future side effect either goes through the
    /// oracle or has no path to commit at all. It does NOT make the
    /// check-then-commit sequence atomic -- see the TOCTOU note on
    /// [`document_generation_still_current`] for the residual (nanosecond-
    /// scale, `documents.lock()`-released-before-`commit()`-runs) window a
    /// newer edit can still land in.
    pub(crate) fn run_post_parse_side_effects(&self, ticket: parse_worker::PublishedParseTicket) {
        let _capture_owner =
            crate::runtime::text_sync_work::owner_scope(std::ptr::from_ref(self) as usize);
        if crate::runtime::text_sync_work::is_enabled() {
            let _capture_document = crate::runtime::text_sync_work::document_scope(
                &self.normalize_uri_key(&ticket.uri),
            );
            // This method is reached only after a freshness-gated publication,
            // so it supplies real document identity and distinguishes accepted
            // snapshots from constructor work later rejected as stale.
            let sync_path =
                if ticket.settle_notified_by_worker { "async" } else { "sync_fallback" };
            crate::runtime::text_sync_work::record_accepted_parsed_snapshot(
                uri_tail(&ticket.uri),
                ticket.generation,
                u64::try_from(ticket.snapshot.source().len()).unwrap_or(u64::MAX),
                sync_path,
            );
        }
        let ast_arc = ticket.snapshot.ast().cloned();
        // The async worker's publish is the acceptance event for this exact
        // ticket (#11675); classify the parser outcome for the readiness
        // state machine. A non-clean degradation tier is carried as the
        // limitation that keeps recovered results out of exact clean
        // readiness.
        let acceptance_limitation = match ticket.snapshot.degradation_tier() {
            DegradationTier::Full => None,
            tier => Some(format!("{tier:?}")),
        };
        self.mark_active_document_parser_accepted(
            &self.normalize_uri_key(&ticket.uri),
            &ticket.document_instance,
            ticket.generation,
            if ast_arc.is_none() {
                crate::runtime::readiness::ParserAcceptanceClass::Failed
            } else if !ticket.snapshot.parse_errors_arc().is_empty() {
                crate::runtime::readiness::ParserAcceptanceClass::RecoveredOrLimited
            } else {
                crate::runtime::readiness::ParserAcceptanceClass::Clean
            },
            acceptance_limitation,
        );
        // The outer wrapper below is cheap coalescing only (#11674): the
        // symbol store mutation itself re-validates this exact ticket at the
        // document-symbol sink boundary.
        let symbol_identity = SymbolsIdentity::for_document(
            &self.normalize_uri_key(&ticket.uri),
            &ticket.document_instance,
            ticket.generation,
        );

        let symbols_committed = self.commit_parse_effect_if_current(&ticket, || {
            if let Some(ref ast) = ast_arc {
                self.commit_document_symbols_from_ast(&symbol_identity, ast, &ticket.text);
            } else {
                self.clear_document_symbols_for_identity(&symbol_identity);
            }
        });

        if symbols_committed.is_none() {
            // Stale by the time these side effects were about to commit --
            // a newer edit already superseded `ticket.generation`. Skip
            // every remaining mutating effect below; only keep the
            // coordinator's completion bookkeeping consistent (mirrors the
            // pre-existing "still notify completion even if discarding, to
            // keep coordinator state consistent" precedent in the
            // synchronous fallback path's own stale-parse discard branch)
            // -- unless the async worker's settle hook already owns this
            // lifecycle's decrement (see `PublishedParseTicket` and #3660).
            if !ticket.settle_notified_by_worker {
                #[cfg(feature = "workspace")]
                if let Some(coordinator) = self.coordinator() {
                    coordinator.notify_parse_complete(&ticket.uri);
                }
            }
            return;
        }

        // Index symbols for workspace search.
        // Indexing runs in a background task so the handler returns
        // immediately; `notify_parse_complete` is called inside the task.
        //
        // This task is the highest-risk deferred side effect: it can run
        // arbitrarily later than the other side effects above (scheduled on
        // the blocking pool or run inline), so its own commit-time oracle
        // call -- not just the entry-point check above -- is load-bearing,
        // not defense-in-depth.
        if ast_arc.is_some() {
            #[cfg(feature = "workspace")]
            if let Some(coordinator) = self.coordinator()
                && let Ok(url) = url::Url::parse(&ticket.uri)
            {
                let workspace_index = Arc::clone(coordinator.index());
                let coordinator_clone = Arc::clone(coordinator);
                let doc_content = ticket.text.to_string();
                let uri_owned = ticket.uri.clone();
                let normalized_uri_owned = self.normalize_uri_key(&ticket.uri);
                let documents_for_task =
                    crate::runtime::parse_worker::DocumentsHandle(Arc::clone(&self.documents));
                let expected_generation = ticket.generation;
                let document_instance = Arc::clone(&ticket.document_instance);
                let task_counter = Arc::clone(&self.pending_index_task_count);
                let indexing_transition_lock = Arc::clone(&self.indexing_transition_lock);
                #[cfg(test)]
                let indexing_commit_gate = Arc::clone(&self.indexing_commit_gate);
                #[cfg(test)]
                let prepared_gate = Arc::clone(&self.live_index_prepared_gate);
                let settle_notified_by_worker = ticket.settle_notified_by_worker;
                task_counter.fetch_add(1, Ordering::SeqCst);

                let task = move || {
                    // Build the private candidate first. The owner guard returned
                    // by this callback spans the actual write, so close either
                    // evicts the result or prevents the commit altogether.
                    let indexed = match NonZeroU32::new(expected_generation) {
                        // Skip queued work cheaply. This precheck does not authorize a write.
                        Some(_)
                            if !document_generation_still_current(
                                &documents_for_task,
                                &normalized_uri_owned,
                                expected_generation,
                                &document_instance,
                            ) =>
                        {
                            None
                        }
                        Some(generation) => workspace_index.index_live_file_with_guard(
                            url,
                            doc_content,
                            SourceCommit::new(generation),
                            || {
                                #[cfg(test)]
                                crate::runtime::readiness::notify_indexing_commit_gate(
                                    &prepared_gate,
                                );
                                let transition = indexing_transition_lock.lock();
                                commit_parse_effect_if_current(
                                    &documents_for_task,
                                    &normalized_uri_owned,
                                    expected_generation,
                                    &document_instance,
                                    || {
                                        #[cfg(test)]
                                        crate::runtime::readiness::notify_indexing_commit_gate(
                                            &indexing_commit_gate,
                                        );
                                        transition
                                    },
                                )
                            },
                        ),
                        None => Some(SourceCommitOutcome::Failed(
                            "zero generation is not a live commit identity".to_string(),
                        )),
                    };
                    // Active-document readiness for this edit's generation
                    // is minted by the readiness state machine (#11675) when
                    // its required core effects attach -- not by this
                    // workspace index commit.
                    match indexed {
                        Some(SourceCommitOutcome::RejectedStale) => tracing::debug!(
                            uri = %uri_owned,
                            expected_generation,
                            "Live index commit rejected stale after newer source won"
                        ),
                        Some(SourceCommitOutcome::Failed(ref error)) => {
                            tracing::warn!("Failed to index file {}: {}", uri_owned, error);
                        }
                        _ => {}
                    }
                    if indexed.is_none() {
                        tracing::debug!(
                            uri = %uri_owned,
                            expected_generation,
                            "Skipping stale background index task after document close/change"
                        );
                    }
                    // See `PublishedParseTicket` and #3660: the async
                    // worker's settle hook already owns this
                    // lifecycle's decrement when `true`.
                    if !settle_notified_by_worker {
                        coordinator_clone.notify_parse_complete(&uri_owned);
                    }
                    task_counter.fetch_sub(1, Ordering::SeqCst);
                    matches!(
                        indexed,
                        Some(SourceCommitOutcome::Accepted | SourceCommitOutcome::NoOp)
                    )
                };

                if ticket.refresh_consumers_after_index {
                    // Already on the off-lock parse worker for ordinary saves.
                    // Keep the accepted ticket's index commit before its consumer
                    // refresh; spawning another task would reopen the gap.
                    if task() {
                        self.commit_parse_effect_if_current(&ticket, || {
                            self.refresh_diagnostics_after_watched_change();
                        });
                    }
                } else {
                    match tokio::runtime::Handle::try_current() {
                        Ok(handle) => {
                            handle.spawn_blocking(task);
                        }
                        Err(_) => {
                            task();
                        }
                    }
                }

                // Fast path: immediately publish parse-error diagnostics so
                // syntax errors appear before the slow debounce fires.
                // The debounced full publish replaces this notification.
                self.commit_parse_effect_if_current(&ticket, || {
                    self.publish_parse_errors_fast(&ticket.uri);
                });
                // Send full diagnostics (debounced); coordinator completion is async.
                self.commit_parse_effect_if_current(&ticket, || {
                    self.publish_diagnostics_debounced(&ticket.uri);
                });
                return;
            }
        }

        // Notify coordinator synchronously when no coordinator/URL/workspace
        // feature -- unless the async worker's settle hook already owns
        // this lifecycle's decrement (see `PublishedParseTicket` and #3660).
        if !ticket.settle_notified_by_worker {
            #[cfg(feature = "workspace")]
            if let Some(coordinator) = self.coordinator() {
                coordinator.notify_parse_complete(&ticket.uri);
            }
        }

        // Fast path: immediately publish parse-error diagnostics.
        self.commit_parse_effect_if_current(&ticket, || {
            self.publish_parse_errors_fast(&ticket.uri);
        });
        // Send full diagnostics (use original URI for client notification)
        // Debounced: coalesces rapid typing into a single publication
        self.commit_parse_effect_if_current(&ticket, || {
            self.publish_diagnostics_debounced(&ticket.uri);
        });
        if ticket.refresh_consumers_after_index {
            self.commit_parse_effect_if_current(&ticket, || {
                self.refresh_diagnostics_after_watched_change();
            });
        }
    }

    /// The ONLY sanctioned way to commit a deferred post-parse side effect.
    ///
    /// Every side effect derived from a [`parse_worker::PublishedParseTicket`]
    /// -- diagnostics, document-symbol reindex, workspace-index replacement,
    /// symbol-cache updates, semantic-fact publication, any
    /// freshness-claiming trace -- routes through this function rather than
    /// hand-rolling its own generation re-check. Re-validates document
    /// instance identity + generation freshness immediately before `commit`
    /// runs (not merely when the ticket was constructed, and not merely once
    /// at some earlier "entry point") via [`document_generation_still_current`].
    /// Runs `commit` and returns `Some` only if `ticket`'s
    /// `(document_instance, generation)` still matched the live document at
    /// the instant the check ran; otherwise the effect is dropped entirely
    /// and this returns `None`.
    ///
    /// NOT atomic with `commit` itself: the check takes `documents.lock()`,
    /// reads, and releases it before `commit` runs (`commit` closures do
    /// I/O -- notifications, index writes -- that must not run while holding
    /// the documents lock, or every side effect would serialize behind it
    /// and defeat the point of moving parse work off that lock). A newer
    /// edit can therefore still land in the gap between the check passing
    /// and `commit` actually writing. In practice this window is
    /// nanoseconds wide (no `.await`, no I/O, no blocking call between the
    /// check returning and `commit()` being invoked) and is not eliminated,
    /// only made vanishingly unlikely; a caller that needs a hard guarantee
    /// must not rely on this function for it.
    pub(crate) fn commit_parse_effect_if_current<T>(
        &self,
        ticket: &parse_worker::PublishedParseTicket,
        commit: impl FnOnce() -> T,
    ) -> Option<T> {
        let normalized_uri = self.normalize_uri_key(&ticket.uri);
        commit_parse_effect_if_current(
            &self.documents,
            &normalized_uri,
            ticket.generation,
            &ticket.document_instance,
            commit,
        )
    }
}

/// Whether `generation` (identified by `generation_handle`) is still the
/// current generation of the document stored at `normalized_uri`.
///
/// A deferred side effect (symbol reindex, workspace-index mutation,
/// diagnostics) must re-validate freshness at its own commit point, not
/// only trust that the `ParsedSnapshot` it was derived from published
/// successfully at some earlier point in time -- a newer edit can supersede
/// `generation` in the window between that publish and this side effect
/// actually committing. Two independent checks are required:
///
/// - **Document-instance identity** (`Arc::ptr_eq`): closes the
///   close/reopen ABA hole -- a didClose+didOpen cycle on the same URI
///   installs a brand-new `DocumentState` with a fresh `Arc<AtomicU32>`
///   generation counter that could coincidentally reach the same numeric
///   value `generation_handle` is still holding.
/// - **Live generation number**: even for the *same* document instance, a
///   later edit bumps the generation past `generation`.
///
/// Both must hold, checked together under one `documents.lock()`
/// acquisition, for the side effect to be considered still valid to commit.
/// A document that has been closed entirely (removed from the map) also
/// fails this check, since `documents.get(normalized_uri)` returns `None`.
pub(crate) fn document_generation_still_current(
    documents: &Mutex<HashMap<String, DocumentState>>,
    normalized_uri: &str,
    generation: u32,
    generation_handle: &Arc<AtomicU32>,
) -> bool {
    let docs = documents.lock();
    docs.get(normalized_uri).is_some_and(|doc| {
        Arc::ptr_eq(&doc.generation, generation_handle) && doc.current_generation() == generation
    })
}

/// Free-function core of the single sanctioned post-parse side-effect
/// oracle -- see [`LspServer::commit_parse_effect_if_current`] for the
/// `&self` convenience wrapper most call sites use. This standalone form
/// exists so a detached background task (which does not carry `&self`,
/// only the individually `Arc`-cloned pieces it needs -- see the
/// background workspace-index task in
/// [`LspServer::run_post_parse_side_effects`]) can still commit through the
/// exact same freshness check rather than a hand-rolled duplicate.
pub(crate) fn commit_parse_effect_if_current<T>(
    documents: &Mutex<HashMap<String, DocumentState>>,
    normalized_uri: &str,
    generation: u32,
    generation_handle: &Arc<AtomicU32>,
    commit: impl FnOnce() -> T,
) -> Option<T> {
    if document_generation_still_current(documents, normalized_uri, generation, generation_handle) {
        Some(commit())
    } else {
        None
    }
}

#[cfg(test)]
mod tests;
