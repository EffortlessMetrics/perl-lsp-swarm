use super::{Arc, AtomicU32, JsonRpcError, LspServer, NonZeroU32, Value, invalid_params, json};
#[cfg(feature = "workspace")]
use crate::runtime::file_discovery::DiscoveryConfig;
#[cfg(feature = "workspace")]
use crate::runtime::source_path_from_uri;
#[cfg(feature = "workspace")]
use crate::runtime::workspace::{
    OpenDocumentsHandle, path_is_in_current_workspace, read_perl_source_file,
};
#[cfg(feature = "workspace")]
use crate::state::FIRST_ACCEPTED_DOCUMENT_GENERATION;
#[cfg(feature = "workspace")]
use perl_workspace::workspace_index::{SourceCommit, SourceCommitOutcome};
#[cfg(feature = "workspace")]
use std::path::Path;

/// Read a closed document's file. `None` means that nothing on disk belongs
/// in the index; an error means that it is not known, for example because
/// another program has the file locked.
#[cfg(feature = "workspace")]
fn read_closed_file(path: &Path, admission: &DiscoveryConfig) -> std::io::Result<Option<String>> {
    use std::io::ErrorKind::{NotADirectory, NotFound};

    match read_perl_source_file(path, admission) {
        Err(error) if matches!(error.kind(), NotFound | NotADirectory) => Ok(None),
        text => text,
    }
}

impl LspServer {
    /// Handle didClose notification
    ///
    /// Deterministic state transition: notify coordinator of document close
    /// so it can update pending change tracking if needed.
    pub(crate) fn handle_did_close(&self, params: Option<Value>) -> Result<(), JsonRpcError> {
        if let Some(params) = params {
            let uri = params
                .pointer("/textDocument/uri")
                .and_then(|v| v.as_str())
                .ok_or_else(|| invalid_params("Missing required parameter: textDocument.uri"))?;

            tracing::debug!("Document closed: {}", uri);

            #[cfg(feature = "workspace")]
            let disk_text = source_path_from_uri(uri).map_or(Ok(None), |path| {
                // Read under the startup scan's rules, before taking any lock:
                // a file it would not index is not kept after a close either.
                read_closed_file(&path, &self.discovery_admission_config(&path))
            });
            #[cfg(feature = "workspace")]
            if let Some(coordinator) = self.coordinator() {
                coordinator.notify_change(uri);
            }

            // Serialize eviction with both the freshness check and the index
            // write of deferred didOpen/didChange tasks. An earlier commit
            // is reconciled here; a later task sees an evicted document.
            #[cfg(feature = "workspace")]
            let mut reload = None;
            {
                #[cfg(feature = "workspace")]
                let _transition = self.indexing_transition_lock.lock();
                #[cfg(all(test, feature = "workspace"))]
                crate::runtime::readiness::notify_indexing_commit_gate(&self.indexing_commit_gate);
                // Consume any divergence marker once, before eviction (#8041).
                // The comparison with the disk below covers what it reports,
                // unless the disk could not be read.
                #[cfg(feature = "workspace")]
                let diverged = self.take_backing_file_transition(uri).is_some();
                #[cfg(not(feature = "workspace"))]
                let _ = self.take_backing_file_transition(uri);
                // An edited buffer may hold text that never reached the disk.
                #[cfg(feature = "workspace")]
                let edited = {
                    let documents = self.documents_guard();
                    self.get_document(&documents, uri).is_some_and(|document| {
                        document.current_generation() > FIRST_ACCEPTED_DOCUMENT_GENERATION.get()
                    })
                };
                self.evict_open_document_session_state(uri);
                self.clear_formatting_receipt_for_close(uri);

                #[cfg(feature = "workspace")]
                if let Some(coordinator) = self.coordinator() {
                    // The disk owns a closed file. The index may still hold
                    // edits that the user discarded (#17740), and the buffer's
                    // last text can't tell: its indexing runs behind the edits.
                    let index = coordinator.index();
                    let current = match &disk_text {
                        Ok(text) => {
                            text.as_ref().is_some_and(|text| index.is_indexed_text(uri, text))
                        }
                        // Without the disk to compare with, keep the facts
                        // only if neither the buffer nor the file was seen to
                        // change. Discarded edits must not outlive the buffer
                        // (#17740); a later event brings the disk text back.
                        Err(error) => {
                            tracing::debug!(uri, %error, "Could not read the closed document");
                            !edited && !diverged
                        }
                    };
                    for key in Self::uri_key_variants(uri) {
                        if current {
                            // Keep disk-backed symbols, but let a reopened
                            // document restart at generation one (#5438).
                            index.reset_generation_for_close(&key);
                        } else {
                            index.remove_file(&key);
                        }
                    }
                    if !current {
                        reload = disk_text.ok().flatten();
                    }
                }
            }

            // Parsing a large file takes a second or more, so it must hold up
            // neither the lock other documents need nor the next request.
            #[cfg(feature = "workspace")]
            if let Some(content) = reload {
                self.index_closed_file(uri, content);
            }

            // Closing hands project metadata authority back to disk (or to
            // definite absence for an unsaved metadata file). The open buffer
            // has been evicted and no document/folder lock is held here.
            self.refresh_metadata_for_document_uri(uri);

            // Notify coordinator that cleanup is complete
            #[cfg(feature = "workspace")]
            if let Some(coordinator) = self.coordinator() {
                coordinator.notify_parse_complete(uri);
            }

            // Clear diagnostics for this file using centralized notify
            if let Err(e) = self.notify(
                "textDocument/publishDiagnostics",
                json!({
                    "uri": uri,
                    "diagnostics": []
                }),
            ) {
                tracing::warn!("Failed to clear diagnostics for {}: {}", uri, e);
            }
        }

        Ok(())
    }

    /// Index the text on disk of a file that was just closed.
    ///
    /// Runs in the background when a runtime is available, and counts as a
    /// pending index task until it is done. A re-open or a watcher that wins
    /// meanwhile takes precedence over this initial import (#8041).
    #[cfg(feature = "workspace")]
    pub(crate) fn index_closed_file(&self, uri: &str, mut content: String) {
        use std::sync::atomic::Ordering;

        // Enough to outlast a file being rewritten; a change after that is
        // reported by the file watcher.
        const MAX_ATTEMPTS: usize = 3;

        let (Some(coordinator), Ok(url), Some(path)) =
            (self.coordinator(), url::Url::parse(uri), source_path_from_uri(uri))
        else {
            return;
        };
        let index = Arc::clone(coordinator.index());
        let documents = OpenDocumentsHandle { documents: Arc::clone(&self.documents) };
        let transition_lock = Arc::clone(&self.indexing_transition_lock);
        let admission = self.discovery_admission_config(&path);
        let workspace_folders = Arc::clone(&self.workspace_folders);
        // A file outside every folder was never the folders' to remove.
        let was_in_workspace = path_is_in_current_workspace(&path, &workspace_folders.lock());
        let uri = uri.to_string();
        let reload = move || {
            for attempt in 1..=MAX_ATTEMPTS {
                if documents.is_open(&uri) {
                    return;
                }
                let imported = index.index_initial_file_if_absent(url.clone(), content, || {
                    let transition = transition_lock.lock();
                    let left_workspace = was_in_workspace
                        && !path_is_in_current_workspace(&path, &workspace_folders.lock());
                    (!documents.is_open(&uri) && !left_workspace).then_some(transition)
                });
                match imported {
                    None => return,
                    Some(Err(error)) => {
                        tracing::warn!("Failed to re-index {} on close: {}", uri, error);
                        return;
                    }
                    Some(Ok(())) => {}
                }
                // The file may have changed or gone while it was parsed, and
                // its watcher event may have come before these facts did.
                let Ok(latest) = read_closed_file(&path, &admission) else {
                    return;
                };
                // The text of the last attempt is more use than nothing.
                if latest.as_ref().is_some_and(|text| {
                    attempt == MAX_ATTEMPTS || index.is_indexed_text(&uri, text)
                }) {
                    return;
                }
                let _transition = transition_lock.lock();
                if documents.is_open(&uri) {
                    return;
                }
                for key in Self::uri_key_variants(&uri) {
                    index.remove_file(&key);
                }
                match latest {
                    Some(text) => content = text,
                    None => return,
                }
            }
        };

        let pending = Arc::clone(&self.pending_index_task_count);
        pending.fetch_add(1, Ordering::SeqCst);
        let task = move || {
            reload();
            pending.fetch_sub(1, Ordering::SeqCst);
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn_blocking(task);
            }
            // Unit tests construct the server without a runtime.
            Err(_) => task(),
        }
    }

    /// Handle didSave notification
    pub(crate) fn handle_did_save(&self, params: Option<Value>) -> Result<(), JsonRpcError> {
        if let Some(params) = params {
            let uri = params
                .pointer("/textDocument/uri")
                .and_then(|v| v.as_str())
                .ok_or_else(|| invalid_params("Missing required parameter: textDocument.uri"))?;
            let normalized_uri = self.normalize_uri_key(uri);
            // Sink-owned admission (#8895): the save path resolves the URI for
            // diagnostics and index refresh, so it owns URI policy, judged on
            // the normalized key it will actually use.
            if let Err(err) = crate::security::validate_document_uri(&normalized_uri) {
                return Err(invalid_params(&err.to_string()));
            };
            tracing::debug!("Document saved: {}", uri);

            // Open-buffer authority (#8041): a save writes the editor buffer
            // to disk, re-cohering any recorded divergence (deleted or
            // externally changed backing file). Consume the marker exactly
            // once so it cannot leak into a later handoff.
            let backing_transition = self.take_backing_file_transition(uri);

            // When the client sends the full saved text in params.text,
            // reconcile the document's content through the normal full
            // replacement lifecycle (#4963/#5679). This ensures diagnostics
            // reflect the saved content without pairing new text with the
            // previous generation's parse snapshot.
            if let Some(saved_text) = params.pointer("/text").and_then(|v| v.as_str()) {
                let replacement = {
                    let documents = self.documents.lock();
                    self.get_document(&documents, &normalized_uri).and_then(|doc| {
                        // Identical-text is a no-op only while the buffer is
                        // already synchronized. After a Full-sync violation the
                        // retained predecessor still equals the saved snapshot,
                        // but current answers stay closed until an admitted
                        // full replacement recovers the document.
                        (doc.full_sync_required() || doc.text.as_str() != saved_text)
                            .then(|| (saved_text.to_owned(), doc.version))
                    })
                };
                if let Some((saved_text, version)) = replacement {
                    tracing::debug!(uri, "didSave text differs from in-memory buffer; reconciling");
                    let result = self.handle_did_save_text_replacement(uri, &saved_text, version);
                    // didSave is a notification: an unstorable replacement can
                    // return Ok while marking Full-sync required. Refresh only
                    // when the saved text became the current admitted buffer.
                    if result.is_ok() {
                        let accepted = {
                            let documents = self.documents_guard();
                            self.get_document(&documents, &normalized_uri).is_some_and(|doc| {
                                !doc.full_sync_required() && doc.text_str() == saved_text.as_str()
                            })
                        };
                        if accepted {
                            self.refresh_metadata_for_document_uri(uri);
                            // The accepted parse ticket owns the consumer
                            // refresh after its index commit (#18116). Enqueue
                            // success alone does not establish fresh facts.
                        }
                    }
                    return result;
                }
            }

            // Reconcile: if the saved document's index is stale (generation
            // lag from coalesced parse jobs), re-index it now from the
            // in-memory text. This prevents permanent index lag where no
            // async parse ticket ever catches the index up. (#5111)
            //
            // #8041: a save resolves ANY recorded backing-file transition by
            // committing the authoritative buffer snapshot at its current
            // generation. `Changed` means disk moved on while open;
            // `Deleted` removed the index entry entirely so the generation
            // check alone would never fire; `RenamedOrMoved` recreates the
            // original path on save, which must regain its own facts.
            #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
            {
                // Read generation, document-instance handle, and -- only when
                // a commit is actually warranted -- the text in a SINGLE lock
                // to avoid TOCTOU. The staleness gate runs inside the lock
                // scope so the common up-to-date save does not pay the
                // full-text clone. The non-zero requirement is applied here
                // so generation zero (minimal/no-parse documents) can never
                // cross a live source commit.
                let doc_info = {
                    let documents = self.documents_guard();
                    self.get_document(&documents, &normalized_uri).and_then(|d| {
                        // A didSave without includeText cannot recover Full-sync.
                        // Predecessor `text_str` stays evidence only; generation-only
                        // index admission must not republish it as current.
                        if d.full_sync_required() {
                            return None;
                        }
                        let doc_gen_val = NonZeroU32::new(d.current_generation())?;
                        let needs_commit = backing_transition.is_some()
                            || self.coordinator().is_some_and(|coordinator| {
                                coordinator
                                    .index()
                                    .is_index_generation_stale(&normalized_uri, doc_gen_val.get())
                            });
                        needs_commit
                            .then(|| (doc_gen_val, d.generation.clone(), d.text_str().to_string()))
                    })
                };
                let mut index_reconciled = false;
                if let Some((doc_gen_val, instance, text)) = doc_info
                    && let Some(coordinator) = self.coordinator()
                {
                    let index = coordinator.index();
                    if backing_transition.is_some()
                        && let Ok(url) = url::Url::parse(&normalized_uri)
                    {
                        tracing::debug!(
                            "Re-cohering workspace index from saved buffer for {} (#8041)",
                            normalized_uri
                        );
                        let outcome = self.commit_live_save_reconciliation(
                            index,
                            &normalized_uri,
                            url,
                            doc_gen_val,
                            &instance,
                            text,
                            "#8041 backing-file re-cohere",
                        );
                        index_reconciled = matches!(
                            outcome,
                            Some(SourceCommitOutcome::Accepted | SourceCommitOutcome::NoOp)
                        );
                    } else if index.is_index_generation_stale(&normalized_uri, doc_gen_val.get())
                        && let Ok(url) = url::Url::parse(&normalized_uri)
                    {
                        tracing::debug!(
                            "Reconciling stale index for {} (doc gen {} > indexed gen)",
                            normalized_uri,
                            doc_gen_val.get()
                        );
                        // #11305: the captured accepted generation is the
                        // commit identity -- it is no longer discarded in
                        // favor of the initial-import path.
                        let outcome = self.commit_live_save_reconciliation(
                            index,
                            &normalized_uri,
                            url,
                            doc_gen_val,
                            &instance,
                            text,
                            "stale-index reconciliation",
                        );
                        index_reconciled = matches!(
                            outcome,
                            Some(SourceCommitOutcome::Accepted | SourceCommitOutcome::NoOp)
                        );
                    }
                }

                // Reconciliation restores source-generation freshness, even
                // for same-content NoOp outcomes. Republish consumers the
                // same way the watched-file tails do (#18116); relying on the
                // client's watcher to echo the save is client-dependent.
                if index_reconciled {
                    self.refresh_diagnostics_after_watched_change();
                }
            }

            // Refresh through the generation-aware, canonical diagnostics path
            // after the synchronous stale-index reconciliation above. This
            // ordering matters when immediate diagnostics are enabled: semantic
            // projections must observe the same current index generation as the
            // saved document rather than publishing once from stale workspace
            // state and waiting for a later edit/save to correct it.
            //
            // The publisher snapshots the document under a brief lock, computes
            // off-lock, preserves push/pull policy, and rejects stale document
            // generations.
            self.publish_diagnostics_debounced(uri);

            // Optionally, trigger any post-save hooks here
            // For example: format on save, run tests, etc.
        }

        Ok(())
    }

    /// Commit one didSave workspace-source reconciliation through the live
    /// source API (#11305).
    ///
    /// The save's captured `(document instance, accepted generation)` is
    /// revalidated by the sanctioned oracle
    /// ([`super::document_generation_still_current`]) immediately before the
    /// commit, then crosses [`WorkspaceIndex::index_live_file`] as a typed
    /// non-zero [`SourceCommit`]. Consequences:
    ///
    /// - a newer accepted edit makes the held save stale (`None`, no
    ///   workspace mutation);
    /// - close/reopen under the same URI makes the old instance's save work
    ///   stale even at an equal numeric generation (instance `Arc::ptr_eq`);
    /// - same-content saves remain proved no-ops bound to the SAME current
    ///   instance/generation;
    /// - failures stay typed and never roll back or discard the open buffer.
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    pub(crate) fn commit_live_save_reconciliation(
        &self,
        index: &perl_workspace::workspace_index::WorkspaceIndex,
        normalized_uri: &str,
        url: url::Url,
        generation: NonZeroU32,
        instance: &Arc<AtomicU32>,
        text: String,
        reason: &str,
    ) -> Option<SourceCommitOutcome> {
        if !super::document_generation_still_current(
            &self.documents,
            normalized_uri,
            generation.get(),
            instance,
        ) {
            tracing::debug!(
                uri = %normalized_uri,
                reason,
                "Skipping save reconciliation: document superseded before live commit"
            );
            return None;
        }
        let outcome = index.index_live_file(url, text, SourceCommit::new(generation));
        match &outcome {
            SourceCommitOutcome::Accepted | SourceCommitOutcome::NoOp => {}
            SourceCommitOutcome::RejectedStale => {
                tracing::debug!(
                    uri = %normalized_uri,
                    reason,
                    "Save reconciliation rejected: workspace accepted newer source"
                );
            }
            SourceCommitOutcome::Failed(e) => {
                tracing::warn!("Failed {} for {}: {}", reason, normalized_uri, e);
            }
        }
        Some(outcome)
    }

    /// Handle willSave notification
    pub(crate) fn handle_will_save(&self, params: Option<Value>) -> Result<(), JsonRpcError> {
        if let Some(params) = params {
            let uri = params["textDocument"]["uri"].as_str().unwrap_or("");
            let reason = params["reason"].as_u64().unwrap_or(1); // 1 = Manual, 2 = AfterDelay, 3 = FocusOut

            tracing::debug!("Document will save: {} (reason: {})", uri, reason);

            // Pre-save validation or cleanup can be done here
            // For example: remove trailing whitespace, fix imports, etc.
        }

        Ok(())
    }

    /// Handle willSaveWaitUntil request.
    ///
    /// Formatter-owned edits are withdrawn (#11955): this surface is no longer
    /// advertised and direct requests receive the truthful method-not-advertised
    /// refusal rather than an executable edit or a successful empty result.
    /// #8092 owns selecting and proving one save owner.
    pub(crate) fn handle_will_save_wait_until(
        &self,
        _params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        Err(crate::protocol::method_not_advertised())
    }
}
