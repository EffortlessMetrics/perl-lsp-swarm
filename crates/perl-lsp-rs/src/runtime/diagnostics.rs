//! Diagnostic publishing and handling
//!
//! Handles both push and pull diagnostics for the LSP server.
//! - Push diagnostics: Server-initiated via `textDocument/publishDiagnostics`
//! - Pull diagnostics: Client-initiated via `textDocument/diagnostic` and `workspace/diagnostic`

#[cfg(test)]
use super::*;
use super::{
    Arc, DiagnosticsProvider, DocumentState, InternalDiagnosticSeverity, JsonRpcError, LspServer,
    Ordering, Value,
    diagnostics_sink::{
        DiagnosticSubject, PushDiagnosticIdentity, PushDiagnosticsCommitOutcome,
        PushDiagnosticsDisposition,
    },
    json, source_path_from_uri,
    types::best_workspace_folder_for_doc,
};
use crate::features::diagnostics::overlap::{codes_collapse_pair, is_native_critic_code};
use crate::features::diagnostics::report_identity::{
    DiagnosticProjectionFragment, PullPositionEncoding, PullReportResultId, compose_report_identity,
};
use crate::features::diagnostics::wire_code::{wire_code_category, wire_code_documentation_url};
use perl_lsp_rs_core::config::AcceptedCriticSnapshot;

use crate::features::diagnostics::{
    AcceptedStateCurrentness as PullAcceptedStateCurrentness, Diagnostic as InternalDiagnostic,
    DiagnosticTag as InternalDiagnosticTag, PullDiagnosticsContext,
    RelatedInformation as InternalRelatedInformation,
};
use crate::runtime::window::RequestProgressGuard;
use perl_diagnostics::codes::DiagnosticCode;

/// Serialize a slice of typed values to a JSON array (#4995).
fn to_json_array<T: serde::Serialize>(values: &[T]) -> Value {
    serde_json::to_value(values).unwrap_or(Value::Array(Vec::new()))
}

/// Build a typed LSP Diagnostic JSON value (#4995).
///
/// Replaces repeated inline `json!({...})` constructions with a single
/// typed constructor so the Diagnostic shape is defined in one place.
///
/// `message` is the already-projected wire value: a JSON string when markup
/// messages were not negotiated, or a `MarkupContent` object when they were
/// (#9131). Callers must pass the union through unchanged — recovering it
/// through string-only access such as `Value::as_str()` silently corrupts
/// markup-capable output into an empty message.
fn diagnostic_json(
    start_line: u32,
    start_char: u32,
    end_line: u32,
    end_char: u32,
    severity: u32,
    code: &str,
    source: &str,
    message: Value,
) -> Value {
    json!({
        "range": {
            "start": {"line": start_line, "character": start_char},
            "end": {"line": end_line, "character": end_char},
        },
        "severity": severity,
        "code": code,
        "source": source,
        "message": message,
    })
}

/// Build the typed `data` field for a diagnostic with explanation metadata (#4995).
fn diagnostic_data(code: &str, category: &str, fixable: bool, tags: &[String]) -> Value {
    json!({
        "code": code,
        "category": category,
        "fixable": fixable,
        "tags": tags,
    })
}

/// Build a publishDiagnostics notification params value (#4995).
fn publish_diagnostics_params(uri: &str, version: Option<i32>, diagnostics: &[Value]) -> Value {
    let mut params = json!({
        "uri": uri,
        "diagnostics": diagnostics,
    });
    if let Some(v) = version {
        params["version"] = json!(v);
    }
    params
}

/// Shared owning-root projection for capture, service gates, and publication.
/// A retained single-file project version supplies the adjacent-directory
/// fallback only when no workspace folder owns the document.
pub(super) fn critic_root_for_document(
    uri: &str,
    workspace_folders: &parking_lot::Mutex<Vec<super::workspace_folder::WorkspaceFolderState>>,
    root_path: &parking_lot::Mutex<Option<std::path::PathBuf>>,
    single_file_config: &parking_lot::Mutex<Option<perl_lsp_rs_core::config::ProjectConfig>>,
) -> Option<std::path::PathBuf> {
    let folders = workspace_folders.lock();
    best_workspace_folder_for_doc(&folders, uri)
        .and_then(|folder| folder.path.clone().or_else(|| source_path_from_uri(&folder.uri)))
        .or_else(|| {
            single_file_config.lock().as_ref()?.perl.version.as_ref()?;
            // Match document-key drive normalization for every capture and recheck.
            source_path_from_uri(&perl_uri::uri_key(uri))?.parent().map(ToOwned::to_owned)
        })
        .or_else(|| root_path.lock().clone())
}

fn project_version_for_doc(server: &LspServer, uri: &str) -> Option<String> {
    server.project_config_for_uri(uri)?.perl.version
}

fn project_config_generation_for_doc(server: &LspServer, uri: &str) -> Option<u64> {
    server.project_config_generation_for_uri(uri)
}
fn parse_error_base_message(error: &crate::error::ParseError) -> String {
    match error {
        crate::error::ParseError::UnexpectedToken { expected, found, .. } => {
            format!("Expected {expected}, found {found}")
        }
        crate::error::ParseError::SyntaxError { message, .. }
        | crate::error::ParseError::Advisory { message, .. } => message.clone(),
        crate::error::ParseError::Recovered { .. } => error.to_string(),
        crate::error::ParseError::UnexpectedEof => "Unexpected end of input".to_string(),
        crate::error::ParseError::LexerError { message } => message.clone(),
        crate::error::ParseError::RecursionLimit
        | crate::error::ParseError::InvalidNumber { .. }
        | crate::error::ParseError::InvalidString
        | crate::error::ParseError::UnclosedDelimiter { .. }
        | crate::error::ParseError::InvalidRegex { .. }
        | crate::error::ParseError::NestingTooDeep { .. }
        | crate::error::ParseError::Cancelled => error.to_string(),
        // `ParseError` is `#[non_exhaustive]`, so a wildcard is mandatory
        // outside perl-parser-core. It is safe here because this match only
        // selects message text, and `Display` is defined for every variant,
        // present and future. Source placement deliberately does not come from
        // this match — it comes from `resolved_diagnostic_anchor`, whose
        // exhaustiveness is enforced inside the defining crate, so a future
        // variant cannot silently anchor a diagnostic at byte 0.
        _ => error.to_string(),
    }
}

/// LSP severity for a parse error published without a tree. Shares its policy
/// with the tree-backed and pull routes, so one error has one severity.
fn parse_error_lsp_severity(error: &crate::error::ParseError) -> u32 {
    use perl_lsp_rs_core::providers::diagnostics::{DiagnosticSeverity, parse_error_severity};
    if parse_error_severity(error) == DiagnosticSeverity::Error { 1 } else { 2 }
}

fn resolved_parse_diagnostic_offset(error: &crate::error::ParseError, text: &str) -> usize {
    match error.resolved_diagnostic_anchor(text) {
        perl_parser::error::ResolvedParseDiagnosticAnchor::Exact(offset) => offset,
        perl_parser::error::ResolvedParseDiagnosticAnchor::EndOfInput(offset) => offset,
        perl_parser::error::ResolvedParseDiagnosticAnchor::NoSource => 0,
        perl_parser::error::ResolvedParseDiagnosticAnchor::InvalidOffset {
            reported,
            source_len,
        } => {
            tracing::error!(
                reported,
                source_len,
                "parser returned an out-of-range diagnostic anchor"
            );
            source_len
        }
        perl_parser::error::ResolvedParseDiagnosticAnchor::InvalidUtf8Boundary {
            reported,
            source_len,
        } => {
            tracing::error!(
                reported,
                source_len,
                "parser returned a UTF-8 interior diagnostic anchor"
            );
            source_len
        }
    }
}

/// A parser anchor is a byte offset; diagnostic ranges must end on the next
/// scalar boundary before conversion to the client's UTF-16 coordinates.
fn parse_error_position_range(
    text: &str,
    line_starts: &perl_parser::position::LineStartsCache,
    offset: usize,
) -> ((u32, u32), (u32, u32)) {
    let end = text
        .get(offset..)
        .and_then(|suffix| suffix.chars().next())
        .map_or(offset, |next| offset + next.len_utf8());
    (line_starts.offset_to_position(text, offset), line_starts.offset_to_position(text, end))
}

/// Orchestrator for pull diagnostics operations.
///
/// Coordinates between LspServer state and the pure-logic PullDiagnosticsProvider.
/// Handles:
/// - Building context from server state (config, workspace index, capabilities)
/// - Emitting workspace-scoped warnings (with deduplication)
/// - @INC path resolution for module diagnostics
pub struct PullDiagnosticsOrchestrator {}

impl PullDiagnosticsOrchestrator {
    /// Create a new orchestrator.
    pub fn new() -> Self {
        Self {}
    }

    /// Build context from LspServer state.
    pub fn build_context(
        &self,
        server: &LspServer,
        uri: &str,
    ) -> Result<PullDiagnosticsContext, crate::protocol::JsonRpcError> {
        let project_version = project_version_for_doc(server, uri);
        // Get workspace root for this document's containing folder (multi-root aware).
        // Falls back to the global root_path when no specific folder matches.
        //
        // Note: we inline the resolution here rather than calling `workspace_root_for_doc`
        // because `build_context` runs on all targets (including wasm32), while
        // `workspace_root_for_doc` is `#[cfg(not(target_arch = "wasm32"))]` since it is
        // only needed from the native perlcritic diagnostic paths.
        let workspace_root = critic_root_for_document(
            uri,
            &server.workspace_folders,
            &server.root_path,
            &server.single_file_project_config,
        );

        // The owning folder authority key for the report subject (#7480).
        // Absent authority stays absent: the report is then served in full
        // without a reusable result ID instead of minting an unsound one.
        let root_key = workspace_root.as_ref().map(|path| path.to_string_lossy().into_owned());

        // Get config values. The complete accepted critic state (#8253/#9062)
        // derives through the authority seam in this same single lock scope,
        // so the native critic service consumes one coherent generation.
        let (
            perlcritic_enabled,
            perlcritic_severity,
            perlcritic_profile,
            critic_engine,
            native_critic_profile,
            native_critic_include,
            native_critic_exclude,
            accepted_critic_snapshot,
        ) = {
            let cfg = server.config.lock();
            (
                cfg.perlcritic_enabled,
                cfg.perlcritic_severity,
                cfg.perlcritic_profile.clone(),
                cfg.critic_engine,
                cfg.native_critic_profile.clone(),
                cfg.native_critic_include.clone(),
                cfg.native_critic_exclude.clone(),
                AcceptedCriticSnapshot::capture(&cfg, root_key.as_deref()),
            )
        };

        // Live currentness authority for the snapshot above (#9062/#13304).
        // Same fingerprint comparison the push path uses, bound to the same
        // owning root, so one document cannot be judged current under a policy
        // that has already moved.
        let accepted_state_currentness = {
            let accepted_snapshot = accepted_critic_snapshot.clone();
            let config = std::sync::Arc::clone(&server.config);
            let workspace_folders = std::sync::Arc::clone(&server.workspace_folders);
            let root_path = std::sync::Arc::clone(&server.root_path);
            let single_file_config = std::sync::Arc::clone(&server.single_file_project_config);
            let topology_generation = std::sync::Arc::clone(&server.workspace_topology_generation);
            let topology_stable = std::sync::Arc::clone(&server.workspace_topology_stable);
            let accepted_topology_generation =
                topology_generation.load(std::sync::atomic::Ordering::SeqCst);
            let currentness_uri = uri.to_string();
            PullAcceptedStateCurrentness::new(std::sync::Arc::new(move || {
                let live_root = critic_root_for_document(
                    &currentness_uri,
                    &workspace_folders,
                    &root_path,
                    &single_file_config,
                )
                .map(|path| path.to_string_lossy().into_owned());
                let topology_stable = topology_stable.load(std::sync::atomic::Ordering::SeqCst);
                live_root.as_deref() == accepted_snapshot.owning_root()
                    && topology_stable
                    && topology_generation.load(std::sync::atomic::Ordering::SeqCst)
                        == accepted_topology_generation
                    && accepted_snapshot.is_current(&config.lock())
            }))
        };

        let profile = perlcritic_profile.filter(|p| !p.trim().is_empty());

        let identity_root_path = workspace_root.clone();

        // Get include paths for the document
        let include_paths: Vec<String> = server
            .include_paths_for_doc(uri)
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();

        // Get client capabilities
        let markup_message_support = server.client_capabilities.lock().markup_message_support;
        let position_encoding = server.position_encoding_for_coordinates()?;

        // Wait for index build, then sample per-document staleness before wiring
        // workspace semantic queries or dead-code analysis into pull diagnostics
        // (#5016 item 2).
        #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
        let workspace_index = {
            let _ = server.check_index_readiness(
                crate::runtime::readiness::IndexReadinessPolicy::WaitBriefly,
            );
            if server.workspace_index_stale_for_document(uri) {
                None
            } else {
                server.workspace_index()
            }
        };

        // Project-fact subject for the report identity: the live index write
        // version when the fact tier is fresh for this document, otherwise the
        // explicit unavailable state (#7480).
        #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
        let facts_generation = if server.workspace_index_stale_for_document(uri) {
            None
        } else {
            server.workspace_index().map(|index| index.write_version())
        };
        #[cfg(not(all(feature = "workspace", not(target_arch = "wasm32"))))]
        let facts_generation: Option<u64> = None;

        // Build context
        Ok(PullDiagnosticsContext {
            perlcritic_enabled,
            perlcritic_severity: perlcritic_severity.into(),
            perlcritic_profile: profile,
            critic_engine,
            native_critic_profile,
            native_critic_include,
            native_critic_exclude,
            workspace_root,
            include_paths,
            project_version,
            configuration_generation: project_config_generation_for_doc(server, uri),
            markup_message_support,
            identity_root_key: root_key,
            identity_root_path,
            facts_generation,
            accepted_critic_snapshot,
            accepted_state_currentness,
            projection: DiagnosticProjectionFragment {
                position_encoding: match position_encoding {
                    perl_position_tracking::PositionEncoding::Utf8 => PullPositionEncoding::Utf8,
                    perl_position_tracking::PositionEncoding::Utf16 => PullPositionEncoding::Utf16,
                    _ => {
                        return Err(crate::protocol::JsonRpcError::new(
                            crate::protocol::INVALID_REQUEST,
                            "active position encoding is unsupported",
                        ));
                    }
                },
                markup_messages: markup_message_support,
            },
            #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
            workspace_index,
        })
    }

    /// No-op stub for WASM targets.
    #[cfg(target_arch = "wasm32")]
    fn emit_warning(
        &self,
        _server: &LspServer,
        _code: super::session_warning_dedup::SessionWarningCode,
        _subject: Option<&str>,
        _message: &str,
    ) {
    }
}

impl Default for PullDiagnosticsOrchestrator {
    fn default() -> Self {
        Self::new()
    }
}

impl LspServer {
    /// Convert internal diagnostic tags to LSP tag values
    ///
    /// Maps internal `DiagnosticTag` variants to their LSP numeric equivalents:
    /// - Unnecessary â†’ 1
    /// - Deprecated â†’ 2
    fn diagnostic_tags_to_lsp(tags: &[InternalDiagnosticTag]) -> Vec<i32> {
        tags.iter()
            .map(|t| match t {
                InternalDiagnosticTag::Unnecessary => 1,
                InternalDiagnosticTag::Deprecated => 2,
                // Forward-compatible fallback for future variants (#2898)
                _ => 1,
            })
            .collect()
    }

    /// Publish diagnostics for a document (push diagnostics)
    ///
    /// Computes and publishes diagnostics for a Perl document including syntax
    /// errors, semantic issues, and Perl::Critic-style code quality checks.
    /// Uses push-based notification model for backward compatibility with LSP 3.16 clients.
    ///
    /// # LSP Protocol
    ///
    /// Notification: `textDocument/publishDiagnostics`
    /// Capability: `textDocument.publishDiagnostics`
    ///
    /// # Arguments
    ///
    /// * `uri` - Document URI to compute diagnostics for
    ///
    /// # Diagnostics Sources
    ///
    /// - Parse errors from Perl parser
    /// - Unused variable warnings from scope analysis
    /// - Perl::Critic built-in policy violations
    /// - External perlcritic violations (opt-in via config)
    /// - Semantic errors from type inference
    ///
    /// # Performance
    ///
    /// Only publishes if client doesn't support pull diagnostics to avoid
    /// double-flow for modern LSP 3.17+ clients.
    pub(crate) fn publish_diagnostics(&self, uri: &str) {
        if self.client_supports_pull_diags.load(Ordering::Relaxed) {
            return;
        }

        // Syntax-only mode: report parse errors only and skip the full
        // semantic / critic / module-resolution / dead-code stack. Latency
        // harnesses use this so "first useful answer" measurements don't
        // include the background analysis cost on every keystroke.
        if self.runtime_tuning.diagnostic_mode
            == perl_lsp_rs_core::runtime::tuning::DiagnosticMode::SyntaxOnly
        {
            self.publish_syntax_only_diagnostics(uri);
            return;
        }

        let normalized_uri = self.normalize_uri_key(uri);

        // Snapshot all fields needed from DocumentState while holding the lock briefly,
        // then drop the lock before calling resolve_module_to_path which also acquires
        // documents.lock().  Holding the lock across that call causes a reentrant deadlock
        // because parking_lot::Mutex is not reentrant.
        let snapshot = {
            let documents = self.documents.lock();
            documents.get(&normalized_uri).or_else(|| documents.get(uri)).and_then(|doc| {
                // `current_parsed()` is `None` when the document's text
                // generation is ahead of the last published parse snapshot
                // (#3396 PR4 -- the pending-parse gap a future async parse
                // worker can open). Skip the push entirely in that case
                // rather than falling through to the `ast: None` branch
                // below: that would publish an empty (or parse-error-only)
                // diagnostics set computed from no current-generation AST at
                // all, silently overwriting whatever the client is currently
                // displaying with a false "nothing wrong" claim. Preserve the
                // client's last-known-good display instead -- the debounced
                // publish (or the next didChange's publish) fires again once
                // a fresh snapshot lands for this generation.
                let parsed = doc.current_parsed()?;
                Some((
                    parsed.ast().cloned(),
                    std::sync::Arc::clone(&doc.text_arc),
                    parsed.parse_errors_arc(),
                    doc.version,
                    parsed.degradation_tier(),
                    doc.line_starts.clone(),
                    Arc::clone(&doc.generation),
                    doc.generation.load(Ordering::SeqCst),
                    Arc::clone(&parsed),
                    self.workspace_identity_generation.load(Ordering::SeqCst),
                    // Canonical regex analysis retained for this same snapshot
                    // (#7024). Snapshotted with the AST so the two cannot come
                    // from different generations.
                    parsed.regex_analysis().cloned(),
                ))
            })
            // lock is released here
        };
        let snapshot = snapshot.map(
            |(
                ast_opt,
                text,
                parse_errors,
                version,
                degradation_tier,
                line_starts,
                generation,
                gen_at_snapshot,
                parsed,
                workspace_gen_at_snapshot,
                regex_analysis,
            )| {
                (
                    ast_opt,
                    text,
                    parse_errors,
                    version,
                    degradation_tier,
                    line_starts,
                    generation,
                    gen_at_snapshot,
                    parsed,
                    workspace_gen_at_snapshot,
                    project_config_generation_for_doc(self, &normalized_uri),
                    regex_analysis,
                )
            },
        );

        let Some((
            ast_opt,
            text,
            parse_errors,
            version,
            degradation_tier,
            line_starts,
            generation,
            gen_at_snapshot,
            parsed,
            workspace_gen_at_snapshot,
            config_generation_at_snapshot,
            regex_analysis,
        )) = snapshot
        else {
            return;
        };

        // Materialize the generation-owned document analysis *after* the
        // documents lock is released (#7286). The snapshot Arc is carried out
        // of the closure rather than the analysis itself precisely so this
        // first-request build -- an AST-wide pragma/scope/symbol pass -- never
        // lengthens the critical section that every other document operation
        // contends on. On every subsequent evaluation of this generation the
        // cell is already populated and this is an `Arc` clone.
        let diagnostic_analysis = parsed.diagnostic_analysis();
        let topology_at_snapshot = self.workspace_topology_generation.load(Ordering::SeqCst);

        #[cfg(test)]
        if let Some(hook) = self.diagnostic_after_snapshot_hook.lock().as_ref() {
            hook();
        }

        // Position helper on the snapshotted line_starts + text (no rope clone).
        let pos16 = |offset: usize| line_starts.offset_to_position(&text, offset);

        // Accepted native critic policy behind whatever critic rows this
        // publication ends up carrying (#13304). Stays `None` for the
        // parse-error-only branch, which depends on no critic configuration.
        let mut accepted_critic_snapshot: Option<AcceptedCriticSnapshot> = None;
        let lsp_diagnostics: Vec<Value> = if let Some(ast) = &ast_opt {
            // Get diagnostics (already includes unused variable detection).
            // resolver is called with the documents lock *released* — no reentrant deadlock.
            //
            // The resolver is position-aware: it receives the byte offset of each `use`
            // statement so that `no lib` cancellations that precede the statement are
            // respected.  Passing `Some(use_site_offset)` to
            // `resolve_module_to_path_with_doc_at_offset` causes
            // `effective_inc_context_for_doc` to call
            // `resolve_use_lib_paths_from_source_at_offset` instead of the whole-file
            // scan, ensuring `no lib 'lib'` strips the path before `use GoneModule` is
            // checked.
            let provider = match regex_analysis.clone() {
                Some(table) => DiagnosticsProvider::new().with_regex_analysis(table),
                None => DiagnosticsProvider::new(),
            };
            let resolver = |module: &str, use_site_offset: usize| {
                self.resolve_module_to_path_with_doc_at_offset(
                    module,
                    Some(&text),
                    Some(uri),
                    Some(use_site_offset),
                )
                .is_some()
            };
            let search_context = self
                .effective_inc_context_for_doc(Some(uri), Some(&text), None)
                .map(|context| context.search_display_paths())
                .unwrap_or_default();
            let source_path = source_path_from_uri(uri);
            let project_version = project_version_for_doc(self, uri);

            // Sample staleness before touching the workspace index tier
            // (#5016 item 2). Sample after readiness and before any
            // documents_guard re-entry (#6199 deadlock lesson).
            //
            // Push diagnostics is a background stream: it uses the current
            // snapshot and never blocks on index readiness (the readiness
            // module's SnapshotOnly contract). Waiting here stalled every
            // debounced publish behind the post-open Building window for up
            // to INDEX_READY_WAIT_MS (#18774); the not-ready fallback below
            // keeps the payload honest until the index lands. The pull path
            // and workspace diagnostics keep WaitBriefly -- those are
            // explicit user requests where waiting is the point.
            #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
            let workspace_index_tier_enabled = {
                let _ = self.check_index_readiness(
                    crate::runtime::readiness::IndexReadinessPolicy::SnapshotOnly,
                );
                !self.workspace_index_stale_for_any_open_document()
            };

            // Wire semantic queries when workspace data is available for this URI.
            // Falls back to NullSemanticQueries (legacy behavior) when the URI is
            // not yet indexed, the workspace feature is disabled, or the index is
            // stale relative to this open document (#5016 item 2).
            //
            // When the file consumes roles via `with 'Role'`, build a bounded
            // per-request PackageGraphIndex that includes ComposesRole edges for
            // those roles (the persistent index only carries Inherits edges from
            // HIR). This enables PL303 cross-file detection without a whole-workspace
            // parse; files with no `with` clauses skip the build as a fast path.
            #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
            let mut diagnostics = {
                let semantic_diags = workspace_index_tier_enabled
                    .then(|| self.workspace_index())
                    .flatten()
                    .and_then(|workspace_index| {
                        use perl_lsp_rs_core::providers::diagnostics::role_graph_scope::{
                            build_role_scoped_package_graph, consumed_role_names,
                        };
                        let role_names = consumed_role_names(ast);
                        if role_names.is_empty() {
                            workspace_index.with_semantic_queries_for_uri(
                                uri,
                                |file_id, queries| {
                                    provider.get_diagnostics_with_search_context_and_semantics_with_analysis(
                                        ast,
                                        &parse_errors,
                                        &text,
                                        Some(&resolver),
                                        &search_context,
                                        source_path.as_deref(),
                                        file_id,
                                        &queries,
                                        project_version.as_deref(),
                                        diagnostic_analysis.as_deref(),
                                    )
                                },
                            )
                        } else {
                            let scoped_graph =
                                build_role_scoped_package_graph(&workspace_index, &role_names);
                            workspace_index.with_semantic_queries_for_uri_and_graph(
                                uri,
                                &scoped_graph,
                                |file_id, queries| {
                                    provider.get_diagnostics_with_search_context_and_semantics_with_analysis(
                                        ast,
                                        &parse_errors,
                                        &text,
                                        Some(&resolver),
                                        &search_context,
                                        source_path.as_deref(),
                                        file_id,
                                        &queries,
                                        project_version.as_deref(),
                                        diagnostic_analysis.as_deref(),
                                    )
                                },
                            )
                        }
                    });
                semantic_diags.unwrap_or_else(|| {
                    provider.get_diagnostics_with_search_context_with_analysis(
                        ast,
                        &parse_errors,
                        &text,
                        Some(&resolver),
                        &search_context,
                        source_path.as_deref(),
                        project_version.as_deref(),
                        diagnostic_analysis.as_deref(),
                    )
                })
            };
            #[cfg(not(all(feature = "workspace", not(target_arch = "wasm32"))))]
            let mut diagnostics = provider.get_diagnostics_with_search_context_with_analysis(
                ast,
                &parse_errors,
                &text,
                Some(&resolver),
                &search_context,
                source_path.as_deref(),
                project_version.as_deref(),
                diagnostic_analysis.as_deref(),
            );

            // Evaluate the native critic over one accepted subject, committing
            // nothing yet: policy can still move before this report reaches the
            // sink, so the contribution stays pending until the boundary below.
            let critic_source_identity = critic_source_identity_for(uri, gen_at_snapshot);
            let accepted_critic = self.capture_accepted_critic(uri);
            let pending_critic = self.evaluate_native_critic(
                ast,
                &text,
                uri,
                critic_source_identity,
                accepted_critic.clone(),
                &diagnostics,
                diagnostic_analysis.as_deref(),
            );

            // Add dead code diagnostics from workspace-wide symbol analysis.
            // Re-check freshness immediately before reading the index: readiness
            // work and semantic queries above may have crossed an index-generation
            // boundary since the first tier decision. Never let a stale snapshot
            // reach publish even if the earlier readiness sample was current.
            #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
            if workspace_index_tier_enabled
                && !self.workspace_index_stale_for_any_open_document()
                && let Some(workspace_index) = self.workspace_index()
            {
                let dead_code_diags = perl_lsp_rs_core::providers::diagnostics::detect_dead_code(
                    &workspace_index,
                    uri,
                    &text,
                    &line_starts,
                );
                // The workspace snapshot can become stale while the
                // workspace-wide query runs. Recheck after the query and
                // discard its result unless the complete computation is fresh.
                if !self.workspace_index_stale_for_any_open_document() {
                    diagnostics.extend(dead_code_diags);
                }
            }

            // Canonical Dancer2 bounded diagnostics (#8928): only
            // diagnostics whose truth is fully established by canonical
            // facts (excluded keyword use; handler-only keyword outside an
            // exact handler). Computed with the documents lock released.
            {
                let content_hash = perl_lsp_rs_core::tooling::perl_critic::hash_content(&text);
                let context = self.dancer2_request_context(uri, &text, content_hash, ast);
                for diagnostic in perl_lsp_rs_core::providers::dancer2::bounded_diagnostics(
                    ast,
                    &context.activations,
                    &context.facts,
                ) {
                    diagnostics.push(InternalDiagnostic {
                        range: (
                            usize::try_from(diagnostic.start).unwrap_or(0),
                            usize::try_from(diagnostic.end).unwrap_or(0),
                        ),
                        severity: InternalDiagnosticSeverity::Warning,
                        code: Some(diagnostic.code.to_string()),
                        message: diagnostic.message,
                        related_information: Vec::new(),
                        tags: Vec::new(),
                        suggestion: None,
                        fixable: false,
                        critic_observation: None,
                    });
                }
            }

            // Deduplicate diagnostics appended after the provider's own dedup pass
            // (critic, dead-code).  The native critic's `recommended` profile
            // overlaps with built-in lints (RequireUseStrict↔PL100, etc.) — both
            // fire on the same range with the same severity but different codes.
            // Collapse them, preferring built-in PL* codes over native-critic codes.
            // (#5088)
            // Publication boundary: commit or withhold the pending Critic
            // contribution against its own accepted subject. Only a still-current
            // subject may bind a policy into the irreversible sink identity.
            if self.finalize_pending_critic(&mut diagnostics, pending_critic) {
                accepted_critic_snapshot = Some(accepted_critic);
            }

            dedup_overlapping_diagnostics(&mut diagnostics);

            // Convert to LSP diagnostics
            diagnostics
                .into_iter()
                .map(|d| {
                    let (start_line, start_char) = pos16(d.range.0);
                    let (end_line, end_char) = pos16(d.range.1);

                    let severity = match d.severity {
                        InternalDiagnosticSeverity::Error => 1,
                        InternalDiagnosticSeverity::Warning => 2,
                        InternalDiagnosticSeverity::Information => 3,
                        InternalDiagnosticSeverity::Hint => 4,
                        // Forward-compatible fallback for future variants (#2898)
                        _ => 1,
                    };
                    let code_str = d.code.as_deref().unwrap_or("");
                    // Match the pull projection's message form: the suggestion
                    // is part of the published row the code action embeds.
                    let message = match d.suggestion {
                        Some(ref s) => format!("{}\nSuggestion: {}", d.message, s),
                        None => d.message.clone(),
                    };
                    let mut diag = diagnostic_json(
                        start_line,
                        start_char,
                        end_line,
                        end_char,
                        severity,
                        code_str,
                        push_diagnostic_source(d.code.as_deref()),
                        json!(message),
                    );
                    if !d.tags.is_empty() {
                        diag["tags"] = to_json_array(&Self::diagnostic_tags_to_lsp(&d.tags));
                    }

                    // Enrichment fields for push/pull parity (#1773):
                    // codeDescription, relatedInformation, and data. The
                    // resolution consults every owning registry so native
                    // critic and dead-code identities enrich exactly like
                    // built-in PL* codes (#17241).
                    if let Some(ref code_str) = d.code {
                        // codeDescription: link to documentation URL
                        if let Some(url) = wire_code_documentation_url(code_str) {
                            diag["codeDescription"] = json!({ "href": url });
                        }
                    }

                    // relatedInformation: additional context locations
                    if !d.related_information.is_empty() {
                        diag["relatedInformation"] = json!(
                            d.related_information
                                .iter()
                                .map(|ri| {
                                    let (ri_sl, ri_sc) = pos16(ri.location.0);
                                    let (ri_el, ri_ec) = pos16(ri.location.1);
                                    json!({
                                        "location": {
                                            "uri": uri,
                                            "range": {
                                                "start": {"line": ri_sl, "character": ri_sc},
                                                "end":   {"line": ri_el, "character": ri_ec},
                                            }
                                        },
                                        "message": ri.message
                                    })
                                })
                                .collect::<Vec<_>>()
                        );
                    }

                    // data: structured metadata (category, fixability, tags)
                    if let Some(ref code_str) = d.code {
                        let category = wire_code_category(code_str);
                        let fixable = d.fixable;
                        let tag_strings: Vec<String> = d
                            .tags
                            .iter()
                            .map(|t| match t {
                                InternalDiagnosticTag::Unnecessary => "Unnecessary".to_string(),
                                InternalDiagnosticTag::Deprecated => "Deprecated".to_string(),
                                // Forward-compatible fallback for future variants (#2898)
                                _ => "Unnecessary".to_string(),
                            })
                            .collect();
                        diag["data"] = diagnostic_data(code_str, &category, fixable, &tag_strings);
                    }

                    diag
                })
                .collect()
        } else {
            // No AST available (parse failed completely), so the full pipeline cannot
            // run. Parse errors are not the whole account though: the snapshot still
            // carries the table `finish(None)` retained, and with the legacy scan
            // suppressed those are the only regex findings left (#7024). They are
            // appended after this map.
            let mut fallback: Vec<Value> = parse_errors
                .iter()
                .map(|e| {
                    let base_message = parse_error_base_message(e);
                    let location = resolved_parse_diagnostic_offset(e, &text);

                    // Append hint so users see actionable guidance in push fallback path too
                    let message =
                        match perl_lsp_rs_core::providers::diagnostics::build_parse_error_hint(
                            e,
                            &base_message,
                        ) {
                            Some(hint) => format!("{base_message}\nSuggestion: {hint}"),
                            None => base_message,
                        };

                    let ((line, character), (end_line, end_character)) =
                        parse_error_position_range(&text, &line_starts, location);

                    diagnostic_json(
                        line,
                        character,
                        end_line,
                        end_character,
                        parse_error_lsp_severity(e),
                        DiagnosticCode::ParseError.as_str(),
                        "perl-lsp",
                        json!(message),
                    )
                })
                .collect();
            fallback.extend(Self::canonical_regex_items(
                regex_analysis.as_deref(),
                &text,
                &line_starts,
                false,
            ));
            fallback
        };

        tracing::debug!(
            count = lsp_diagnostics.len(),
            uri = %normalized_uri,
            version,
            tier = %degradation_tier,
            "Publishing diagnostics"
        );

        // Accepted-ticket sink boundary (#11673): the irreversible enqueue
        // re-validates document-instance identity AND accepted generation
        // under the push-diagnostics sink lock. This replaces the previous
        // value-only comparison, which passed for a closed-and-reopened
        // document whose stale instance counter had not moved (close/reopen
        // ABA) and left the send itself outside any currentness decision.
        let identity = PushDiagnosticIdentity::for_document(
            &normalized_uri,
            &generation,
            gen_at_snapshot,
            workspace_gen_at_snapshot,
        )
        .with_folder_config_generation(config_generation_at_snapshot)
        .with_accepted_critic_snapshot(accepted_critic_snapshot)
        .with_accepted_topology_generation(topology_at_snapshot);
        let disposition = if lsp_diagnostics.is_empty() {
            PushDiagnosticsDisposition::Clear
        } else {
            PushDiagnosticsDisposition::Replacement
        };
        let payload = publish_diagnostics_params(uri, Some(version), &lsp_diagnostics);
        match self.commit_push_diagnostics(&identity, payload, disposition) {
            PushDiagnosticsCommitOutcome::CommittedCurrent
            | PushDiagnosticsCommitOutcome::SafeClearCommitted => {}
            PushDiagnosticsCommitOutcome::RejectedDocumentClosed => tracing::debug!(
                uri = %normalized_uri,
                gen_at_snapshot,
                "Skipping diagnostic publish (document closed before sink boundary)"
            ),
            PushDiagnosticsCommitOutcome::RejectedWrongDocumentInstance => tracing::debug!(
                uri = %normalized_uri,
                gen_at_snapshot,
                "Skipping diagnostic publish (document instance replaced before sink boundary)"
            ),
            PushDiagnosticsCommitOutcome::RejectedSupersededGeneration
            | PushDiagnosticsCommitOutcome::RejectedSupersededPhase => tracing::debug!(
                uri = %normalized_uri,
                gen_at_snapshot,
                current_gen = generation.load(Ordering::SeqCst),
                "Skipping stale diagnostic publish (superseded at sink boundary; \
                 the debouncer fires again for the latest version)"
            ),
            PushDiagnosticsCommitOutcome::RejectedSupersededCriticPolicy => tracing::debug!(
                uri = %normalized_uri,
                gen_at_snapshot,
                "Skipping diagnostic publish (critic policy moved before sink boundary;                  the next cycle re-analyzes under the live policy)"
            ),
            PushDiagnosticsCommitOutcome::OutboundFailure => {
                tracing::error!(uri, "Failed to publish diagnostics")
            }
        }
    }

    /// Build LSP diagnostics from a document's `parse_errors`, without the
    /// AST-based semantic / critic / dead-code / module-resolution passes.
    ///
    /// Returns an empty `Vec` when the document has no parse errors —
    /// publishing this still produces an empty `publishDiagnostics` payload,
    /// which is how LSP signals "the parse cleared". This is what makes the
    /// `syntax_only_clears_when_parse_errors_clear` acceptance case work.
    /// Canonical regex findings for the paths that publish `parse_errors` alone (#7024).
    ///
    /// Two callers publish `parse_errors` alone: syntax-only mode by design, and the
    /// push fallback because a fatal parse left no AST to run the full pipeline over.
    /// For both, that was a complete account of regex findings only while the legacy
    /// per-operator scan emitted them as parser `Advisory` entries. A
    /// `RetainedRegexSession` suppresses that scan, so without this projection both
    /// lose those findings outright — measured, a nested quantifier leaves
    /// `parse_errors` empty where it previously carried one advisory.
    ///
    /// Neither caller pays for anything it was avoiding. The retained table comes from
    /// the parse each has already performed, not from the semantic, critic,
    /// module-resolution, or dead-code stack that syntax-only exists to skip and that a
    /// fatal parse cannot feed.
    ///
    /// Freshness is checked exactly as the full provider checks it, against the code
    /// slice rather than the whole document, because the parser never sees past
    /// `__DATA__` / `__END__`.
    fn canonical_regex_items(
        regex_analysis: Option<&perl_parser_core::RegexAnalysisTable>,
        text: &str,
        line_starts: &perl_parser::position::LineStartsCache,
        markup_message_support: bool,
    ) -> Vec<Value> {
        let Some(table) =
            regex_analysis.filter(|table| table.source_matches(perl_lexer::code_slice(text)))
        else {
            return Vec::new();
        };
        let pos16 = |offset: usize| line_starts.offset_to_position(text, offset);
        perl_lsp_rs_core::providers::diagnostics::regex_canonical::project_canonical_regex_diagnostics(
            table,
        )
        .into_iter()
        .map(|d| {
            let (start_line, start_char) = pos16(d.range.0);
            let (end_line, end_char) = pos16(d.range.1);
            let severity = match d.severity {
                InternalDiagnosticSeverity::Error => 1,
                InternalDiagnosticSeverity::Warning => 2,
                InternalDiagnosticSeverity::Information => 3,
                InternalDiagnosticSeverity::Hint => 4,
                // Forward-compatible fallback for future variants (#2898)
                _ => 1,
            };
            let msg_val =
                Self::diagnostic_message_value(&d.message, None, markup_message_support);
            let mut diag = diagnostic_json(
                start_line,
                start_char,
                end_line,
                end_char,
                severity,
                d.code.as_deref().unwrap_or_default(),
                "perl-lsp",
                msg_val,
            );
            // Enrichment parity (#1773, #17241). Resolution goes through the
            // shared wire-code authority, so these rows answer both fields
            // exactly as the full path does — a `PL1000` should not lose its
            // documentation link merely because the server is running in
            // syntax-only mode, and any provider identity this route can
            // carry enriches identically.
            if let Some(code_str) = d.code.as_deref() {
                if let Some(url) = wire_code_documentation_url(code_str) {
                    diag["codeDescription"] = json!({ "href": url });
                }
                let category = wire_code_category(code_str);
                diag["data"] = diagnostic_data(code_str, &category, d.fixable, &[]);
            }
            diag
        })
        .collect()
    }

    fn syntax_only_lsp_diagnostics(
        parse_errors: &[perl_parser::error::ParseError],
        regex_analysis: Option<&perl_parser_core::RegexAnalysisTable>,
        text: &str,
        line_starts: &perl_parser::position::LineStartsCache,
        markup_message_support: bool,
    ) -> Vec<Value> {
        let mut items: Vec<Value> =
            parse_errors
                .iter()
                .map(|e| {
                    let base_message = parse_error_base_message(e);
                    let location = resolved_parse_diagnostic_offset(e, text);
                    let message =
                        match perl_lsp_rs_core::providers::diagnostics::build_parse_error_hint(
                            e,
                            &base_message,
                        ) {
                            Some(hint) => format!("{base_message}\nSuggestion: {hint}"),
                            None => base_message,
                        };
                    let ((line, character), (end_line, end_character)) =
                        parse_error_position_range(text, line_starts, location);
                    let msg_val =
                        Self::diagnostic_message_value(&message, None, markup_message_support);
                    diagnostic_json(
                        line,
                        character,
                        end_line,
                        end_character,
                        parse_error_lsp_severity(e),
                        DiagnosticCode::ParseError.as_str(),
                        "perl-lsp",
                        // Preserve the negotiated String | MarkupContent union
                        // (#9131): coercing through `as_str()` dropped the object
                        // shape and emitted an empty message for markup-capable
                        // clients.
                        msg_val,
                    )
                })
                .collect();
        items.extend(Self::canonical_regex_items(
            regex_analysis,
            text,
            line_starts,
            markup_message_support,
        ));
        items
    }

    /// Push-path publication restricted to parse errors. See
    /// [`Self::publish_diagnostics`] for the full pipeline.
    fn publish_syntax_only_diagnostics(&self, uri: &str) {
        let normalized_uri = self.normalize_uri_key(uri);

        let snapshot = {
            let documents = self.documents.lock();
            documents.get(&normalized_uri).or_else(|| documents.get(uri)).and_then(|doc| {
                // Pending-parse gap guard (#3396 PR4) -- mirrors `publish_diagnostics`.
                // Skip the push entirely rather than publishing an empty
                // parse-errors set computed from no current-generation
                // snapshot; that would overwrite whatever the client is
                // currently displaying with a false "no errors" claim.
                let parsed = doc.current_parsed()?;
                Some((
                    parsed.parse_errors_arc(),
                    // Same generation as the parse errors above: both come off the
                    // one `current_parsed()` snapshot (#7024).
                    parsed.regex_analysis().cloned(),
                    std::sync::Arc::clone(&doc.text_arc),
                    doc.version,
                    doc.line_starts.clone(),
                    Arc::clone(&doc.generation),
                    doc.generation.load(Ordering::SeqCst),
                ))
            })
        };
        let snapshot = snapshot.map(
            |(
                parse_errors,
                regex_analysis,
                text,
                version,
                line_starts,
                generation,
                gen_at_snapshot,
            )| {
                (
                    parse_errors,
                    regex_analysis,
                    text,
                    version,
                    line_starts,
                    generation,
                    gen_at_snapshot,
                    project_config_generation_for_doc(self, &normalized_uri),
                )
            },
        );

        let Some((
            parse_errors,
            regex_analysis,
            text,
            version,
            line_starts,
            generation,
            gen_at_snapshot,
            config_generation_at_snapshot,
        )) = snapshot
        else {
            return;
        };

        let lsp_diagnostics = Self::syntax_only_lsp_diagnostics(
            &parse_errors,
            regex_analysis.as_deref(),
            &text,
            &line_starts,
            false,
        );

        // Accepted-ticket sink boundary (#11673): same contract as the full
        // path -- validate instance + generation at the enqueue, not before.
        let identity = PushDiagnosticIdentity::for_document(
            &normalized_uri,
            &generation,
            gen_at_snapshot,
            self.workspace_identity_generation.load(Ordering::SeqCst),
        )
        .with_folder_config_generation(config_generation_at_snapshot);
        let payload = publish_diagnostics_params(uri, Some(version), &lsp_diagnostics);
        match self.commit_push_diagnostics(
            &identity,
            payload,
            PushDiagnosticsDisposition::Replacement,
        ) {
            PushDiagnosticsCommitOutcome::CommittedCurrent
            | PushDiagnosticsCommitOutcome::SafeClearCommitted => {}
            PushDiagnosticsCommitOutcome::RejectedDocumentClosed
            | PushDiagnosticsCommitOutcome::RejectedWrongDocumentInstance => tracing::debug!(
                uri = %normalized_uri,
                gen_at_snapshot,
                "Skipping syntax-only diagnostic publish (document gone or replaced)"
            ),
            PushDiagnosticsCommitOutcome::RejectedSupersededGeneration
            | PushDiagnosticsCommitOutcome::RejectedSupersededPhase => tracing::debug!(
                uri = %normalized_uri,
                gen_at_snapshot,
                current_gen = generation.load(Ordering::SeqCst),
                "Skipping stale syntax-only diagnostic publish (superseded at sink boundary)"
            ),
            PushDiagnosticsCommitOutcome::RejectedSupersededCriticPolicy => tracing::debug!(
                uri = %normalized_uri,
                gen_at_snapshot,
                "Skipping syntax-only diagnostic publish (critic policy moved at sink boundary)"
            ),
            PushDiagnosticsCommitOutcome::OutboundFailure => {
                tracing::error!(uri, "Failed to publish syntax-only diagnostics")
            }
        }
    }

    /// Publish parse-error diagnostics immediately (fast path, ~10ms).
    ///
    /// Called on `didChange` before the full debounced diagnostic cycle so that
    /// syntax errors are visible to the user as soon as parsing completes, without
    /// waiting for the 250ms debounce that gates the slower scope-analysis and
    /// perlcritic passes.
    ///
    /// Only emits a notification when:
    /// - The client uses push diagnostics (no pull-diagnostic capability), AND
    /// - The document has at least one parse error to report.
    ///
    /// The slow path (`publish_diagnostics`) will follow and replace this
    /// notification with the full diagnostic set â€” LSP publishDiagnostics is
    /// replace-mode, so the client never sees a partial accumulation.
    pub(crate) fn publish_parse_errors_fast(&self, uri: &str) {
        // Fast path is only meaningful for push-diagnostic clients.
        // Pull-diagnostic clients request diagnostics on-demand.
        if self.client_supports_pull_diags.load(Ordering::Relaxed) {
            return;
        }

        let normalized_uri = self.normalize_uri_key(uri);
        let snapshot = {
            let documents = self.documents.lock();
            documents.get(&normalized_uri).or_else(|| documents.get(uri)).map(|doc| {
                // Pending-parse gap (#3396 PR4): `current_parsed()` is `None`
                // when the text generation is ahead of the last published
                // snapshot. `parse_errors` deliberately collapses to empty in
                // that case rather than falling back to a stale generation's
                // errors -- the empty-check right below then skips the fast
                // publish entirely, which is exactly the desired "don't
                // publish a claim for a generation we haven't parsed yet"
                // behavior (same policy as `publish_diagnostics`).
                let parse_errors = doc
                    .current_parsed()
                    .map_or_else(|| Arc::from([]) as Arc<[_]>, |p| p.parse_errors_arc());
                (
                    parse_errors,
                    doc.version,
                    doc.line_starts.clone(),
                    std::sync::Arc::clone(&doc.text_arc),
                    std::sync::Arc::clone(&doc.generation),
                    doc.current_generation(),
                )
            })
            // lock is released here
        };
        let snapshot = snapshot.map(
            |(parse_errors, version, line_starts, text, generation, gen_at_snapshot)| {
                (
                    parse_errors,
                    version,
                    line_starts,
                    text,
                    generation,
                    gen_at_snapshot,
                    project_config_generation_for_doc(self, &normalized_uri),
                )
            },
        );
        let Some((
            parse_errors,
            version,
            line_starts,
            text,
            generation,
            gen_at_snapshot,
            config_generation_at_snapshot,
        )) = snapshot
        else {
            return;
        };

        // Nothing to fast-publish when there are no parse errors (this also
        // covers the pending-parse gap -- see comment above).
        if parse_errors.is_empty() {
            return;
        }

        // Test seam mirroring the full path (#11673): lets a falsifier mutate
        // document state between this snapshot and the sink-boundary enqueue.
        #[cfg(test)]
        if let Some(hook) = self.diagnostic_after_snapshot_hook.lock().as_ref() {
            hook();
        }

        let lsp_diagnostics: Vec<Value> =
            parse_errors
                .iter()
                .map(|e| {
                    let base_message = parse_error_base_message(e);
                    let location = resolved_parse_diagnostic_offset(e, &text);
                    let message =
                        match perl_lsp_rs_core::providers::diagnostics::build_parse_error_hint(
                            e,
                            &base_message,
                        ) {
                            Some(hint) => format!("{base_message}\nSuggestion: {hint}"),
                            None => base_message,
                        };
                    let ((line, character), (end_line, end_character)) =
                        parse_error_position_range(&text, &line_starts, location);
                    diagnostic_json(
                        line,
                        character,
                        end_line,
                        end_character,
                        parse_error_lsp_severity(e),
                        DiagnosticCode::ParseError.as_str(),
                        "perl-lsp",
                        json!(message),
                    )
                })
                .collect();

        tracing::debug!(
            count = lsp_diagnostics.len(),
            uri = %normalized_uri,
            version,
            "Publishing fast parse-error diagnostics"
        );

        // Accepted-ticket sink boundary (#11673): the fast path previously
        // enqueued with no commit-time currency check at all -- any wait
        // between the snapshot above and this send could publish stale-N
        // errors after N+1 acceptance, or onto a reopened instance of the
        // same URI.
        let mut identity = PushDiagnosticIdentity::for_document(
            &normalized_uri,
            &generation,
            gen_at_snapshot,
            self.workspace_identity_generation.load(Ordering::SeqCst),
        )
        .with_folder_config_generation(config_generation_at_snapshot);
        identity.parse_errors_only = true;
        let payload = json!({
            "uri": uri,
            "version": version,
            "diagnostics": lsp_diagnostics
        });
        match self.commit_push_diagnostics(
            &identity,
            payload,
            PushDiagnosticsDisposition::Replacement,
        ) {
            PushDiagnosticsCommitOutcome::CommittedCurrent
            | PushDiagnosticsCommitOutcome::SafeClearCommitted => {}
            PushDiagnosticsCommitOutcome::RejectedDocumentClosed => tracing::debug!(
                uri = %normalized_uri,
                gen_at_snapshot,
                "Skipping fast parse-error publish (document closed before sink boundary)"
            ),
            PushDiagnosticsCommitOutcome::RejectedWrongDocumentInstance => tracing::debug!(
                uri = %normalized_uri,
                gen_at_snapshot,
                "Skipping fast parse-error publish (document instance replaced before \
                 sink boundary)"
            ),
            PushDiagnosticsCommitOutcome::RejectedSupersededGeneration
            | PushDiagnosticsCommitOutcome::RejectedSupersededPhase => tracing::debug!(
                uri = %normalized_uri,
                gen_at_snapshot,
                current_gen = generation.load(Ordering::SeqCst),
                "Skipping fast parse-error publish (superseded at sink boundary)"
            ),
            PushDiagnosticsCommitOutcome::RejectedSupersededCriticPolicy => tracing::debug!(
                uri = %normalized_uri,
                gen_at_snapshot,
                "Skipping fast parse-error publish (critic policy moved at sink boundary)"
            ),
            PushDiagnosticsCommitOutcome::OutboundFailure => {
                tracing::error!(
                    uri,
                    "Failed to publish fast parse-error diagnostics at sink boundary"
                );
            }
        }
    }

    /// Handle textDocument/diagnostic request (pull diagnostics - LSP 3.17)
    ///
    /// Computes diagnostics for a single document using the pull-based model
    /// introduced in LSP 3.17. Uses PullDiagnosticsProvider with context
    /// from the orchestrator for clean separation of concerns.
    ///
    /// # LSP Protocol
    ///
    /// Request: `textDocument/diagnostic`
    /// Response: `DocumentDiagnosticReport`
    /// Capability: `textDocument.diagnostic`
    ///
    /// # Arguments
    ///
    /// * `params` - JSON-RPC parameters containing document URI and optional previousResultId
    ///
    /// # Returns
    ///
    /// DocumentDiagnosticReport with kind "unchanged" or "full" depending on content changes
    ///
    /// # Caching Strategy
    ///
    /// Result IDs are derived from the complete evaluation and projection
    /// subject (#7480): logical source revision, owning folder authority,
    /// accepted configuration, project-fact state, resolver environment and
    /// the negotiated wire projection. Returns "unchanged" only when the
    /// client's prior resultId parses under the current schema and equals the
    /// complete current subject; valid-but-not-reusable reports come back in
    /// full without a resultId.
    pub(super) fn handle_document_diagnostic(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        // Gate unadvertised feature
        if !self.advertised_features.lock().diagnostic_provider {
            return Err(crate::protocol::method_not_advertised());
        }

        use crate::features::diagnostics::PullDiagnosticsProvider;
        use crate::protocol::invalid_params;
        use lsp_types::Uri;

        // LSP 3.17: missing or malformed params/URI is a client protocol error, not a
        // silent empty response.  Return InvalidParams so the client can distinguish
        // "no diagnostics for this file" from "I didn't understand your request".
        let params =
            params.ok_or_else(|| invalid_params("textDocument/diagnostic requires params"))?;
        let uri_str = params["textDocument"]["uri"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| invalid_params("Missing required parameter: textDocument.uri"))?;
        let previous_result_id = match params.get("previousResultId") {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) => Some(id.clone()),
            Some(_) => {
                return Err(invalid_params(
                    "textDocument/diagnostic params.previousResultId must be a string resultId from an earlier diagnostic report; omit it or use null to request a full report.",
                ));
            }
        };

        // Parse URI — an unparseable URI is a client-side protocol error (LSP 3.17)
        let uri: Uri =
            uri_str.parse().map_err(|_| invalid_params("Invalid URI in textDocument.uri"))?;

        // Desynchronized document (#17752): a rejected ranged didChange left
        // retained last-good text that no longer claims currentness. Pull
        // diagnostics must not reparse that predecessor or mint a reusable
        // resultId from it; only an explicit full resync restores analysis.
        {
            let documents = self.documents.lock();
            if self.get_document(&documents, uri_str).is_some_and(|doc| doc.full_sync_required()) {
                return Ok(Some(Self::empty_full_diagnostic_report()));
            }
        }

        // Syntax-only short-circuit for pull diagnostics. Mirrors the
        // push-path gate in `publish_diagnostics`.
        if self.runtime_tuning.diagnostic_mode
            == perl_lsp_rs_core::runtime::tuning::DiagnosticMode::SyntaxOnly
        {
            // Capture the generation Arc alongside the document clone so we can
            // detect a concurrent didChange that arrives during syntax analysis.
            let doc_snapshot = {
                let documents = self.documents.lock();
                self.get_document(&documents, uri_str).map(|doc| {
                    (
                        doc.clone(),
                        std::sync::Arc::clone(&doc.generation),
                        doc.generation.load(std::sync::atomic::Ordering::SeqCst),
                    )
                })
            };
            if let Some((doc, generation, gen_at_snapshot)) = doc_snapshot {
                let markup_message_support = self.client_capabilities.lock().markup_message_support;
                // Both come off the one `current_parsed()` snapshot so the regex
                // table cannot describe a different generation than the parse
                // errors beside it (#7024).
                let parsed = doc.current_parsed();
                let parse_errors = parsed
                    .as_ref()
                    .map_or_else(|| Arc::from([]) as Arc<[_]>, |p| p.parse_errors_arc());
                let regex_analysis = parsed.as_ref().and_then(|p| p.regex_analysis().cloned());
                let items = Self::syntax_only_lsp_diagnostics(
                    &parse_errors,
                    regex_analysis.as_deref(),
                    &doc.text,
                    &doc.line_starts,
                    markup_message_support,
                );
                // Generation-aware staleness guard: discard if a didChange arrived
                // while we were analysing the parse errors.
                let current_gen = generation.load(std::sync::atomic::Ordering::SeqCst);
                if current_gen != gen_at_snapshot {
                    tracing::debug!(
                        uri = uri_str,
                        gen_at_snapshot,
                        current_gen,
                        "Skipping stale syntax-only diagnostic (generation advanced during computation)"
                    );
                    return Ok(Some(Self::empty_full_diagnostic_report()));
                }
                return Ok(Some(Self::full_diagnostic_report(items)));
            }
            let _ = previous_result_id;
            return Ok(Some(Self::empty_full_diagnostic_report()));
        }

        // Snapshot the document, capturing a clone of the generation Arc so
        // we can re-check after computation (mirrors the push-path guard).
        let doc_snapshot = {
            let documents = self.documents.lock();
            self.get_document(&documents, uri_str).map(|doc| {
                (
                    doc.clone(),
                    std::sync::Arc::clone(&doc.generation),
                    doc.generation.load(std::sync::atomic::Ordering::SeqCst),
                    self.workspace_identity_generation.load(std::sync::atomic::Ordering::SeqCst),
                )
            })
        };

        if let Some((doc, generation, gen_at_snapshot, workspace_gen_at_snapshot)) = doc_snapshot {
            // A rejected change leaves last-good text for recovery, not current
            // editor-buffer truth. Do not let the provider's reparse fallback
            // resurrect its diagnostics or mint a reusable result ID (#17752).
            if doc.full_sync_required() {
                return Ok(Some(Self::empty_full_diagnostic_report()));
            }

            // Coarse workDoneProgress for the full pull-diagnostics path, which
            // may analyze many native rules over large trees. Initialized
            // here (after the document-existence check) so that immediately-
            // failing or empty requests don't trigger an unnecessary
            // workDoneProgress/create round-trip (#4626, gemini review).
            let _progress = RequestProgressGuard::new(self, "diagnostics", "Running diagnostics");

            // Bind the topology before capturing policy and folder configuration.
            let topology_at_context = self.workspace_topology_generation.load(Ordering::SeqCst);
            let context = self.pull_diagnostics_orchestrator.build_context(self, uri_str)?;

            // Use PullDiagnosticsProvider for clean, testable logic
            let provider = PullDiagnosticsProvider::new();
            let report = provider.get_document_diagnostics_with_context(
                &uri,
                &doc.text,
                previous_result_id,
                &context,
                Some(&doc),
            );

            // Generation-aware staleness guard: if a newer didChange arrived while
            // diagnostics were being computed, discard this result — the next
            // diagnostic request will compute from the latest version.  Mirrors the
            // guard already present in the push path.
            let current_gen = generation.load(std::sync::atomic::Ordering::SeqCst);
            if current_gen != gen_at_snapshot {
                tracing::debug!(
                    uri = uri_str,
                    gen_at_snapshot,
                    current_gen,
                    "Skipping stale document diagnostic (generation advanced during computation)"
                );
                // Return an empty full report with no resultId so the client
                // does not cache this stale result and retries on the next request.
                return Ok(Some(Self::empty_full_diagnostic_report()));
            }
            let response = self.document_report_to_json(&report, &doc, uri_str);
            return Ok(Some(
                self.commit_if_diagnostic_subject_current(
                    DiagnosticSubject {
                        uri: uri_str,
                        document_instance: &generation,
                        generation: gen_at_snapshot,
                        workspace_generation: Some(workspace_gen_at_snapshot),
                        accepted_folder_config_generation: context.configuration_generation,
                        accepted_critic_snapshot: Some(&context.accepted_critic_snapshot),
                        accepted_topology_generation: Some(topology_at_context),
                    },
                    || response,
                )
                .unwrap_or_else(|_| Self::empty_full_diagnostic_report()),
            ));
        }

        // Return empty diagnostics if document not found or document not yet open
        Ok(Some(Self::empty_full_diagnostic_report()))
    }

    fn empty_full_diagnostic_report() -> Value {
        Self::full_diagnostic_report(Vec::new())
    }

    fn full_diagnostic_report(items: Vec<Value>) -> Value {
        json!({
            "kind": "full",
            "items": items,
        })
    }

    fn diagnostic_message_value(
        message: &str,
        message_data: Option<&Value>,
        markup_message_support: bool,
    ) -> Value {
        if !markup_message_support {
            return json!(message);
        }

        if let Some(markup) = message_data.and_then(|data| data.get("messageMarkup"))
            && Self::is_markup_content_value(markup)
        {
            return markup.clone();
        }

        json!({
            "kind": "markdown",
            "value": message,
        })
    }

    fn is_markup_content_value(value: &Value) -> bool {
        matches!(value.get("kind").and_then(Value::as_str), Some("markdown" | "plaintext"))
            && value.get("value").and_then(Value::as_str).is_some()
    }

    /// Convert DocumentDiagnosticReport to JSON, merging perlcritic diagnostics.
    fn document_report_to_json(
        &self,
        report: &lsp_types::DocumentDiagnosticReport,
        doc: &crate::state::DocumentState,
        uri: &str,
    ) -> Value {
        use lsp_types::DocumentDiagnosticReport;

        match report {
            DocumentDiagnosticReport::Full(full) => {
                let markup_message_support = self.client_capabilities.lock().markup_message_support;
                let items: Vec<Value> = full
                    .full_document_diagnostic_report
                    .items
                    .iter()
                    .map(|d| self.lsp_diagnostic_to_json(d, doc, uri, markup_message_support))
                    .collect();

                let mut payload = json!({
                    "kind": "full",
                    "items": items
                });
                // A valid-but-not-reusable subject is served in full without a
                // resultId (#7480); omit the key instead of emitting null.
                if let Some(result_id) = &full.full_document_diagnostic_report.result_id {
                    payload["resultId"] = json!(result_id);
                }
                payload
            }
            DocumentDiagnosticReport::Unchanged(unchanged) => {
                json!({
                    "kind": "unchanged",
                    "resultId": unchanged.unchanged_document_diagnostic_report.result_id
                })
            }
        }
    }

    /// Convert LSP diagnostic to JSON value.
    ///
    /// Uses `serde_json::to_value` for the standard fields (aligning push and
    /// pull on the same wire shape — the pull path already uses
    /// `lsp_types::Diagnostic` directly), then overrides `message` with the
    /// markup-aware version when the client supports markdown messages (#5017).
    fn lsp_diagnostic_to_json(
        &self,
        d: &lsp_types::Diagnostic,
        _doc: &crate::state::DocumentState,
        _uri: &str,
        markup_message_support: bool,
    ) -> Value {
        // `to_value` is infallible for `Diagnostic` (every field is serializable),
        // but fall back to the hand-built shape if a future field breaks
        // serialization rather than dropping the diagnostic entirely.
        let Ok(mut diag) = serde_json::to_value(d) else {
            return json!({
                "range": d.range,
                "severity": d.severity,
                "source": d.source,
                "message": d.message,
            });
        };

        // Override the message field with the markup-aware version. When the
        // client supports markdown, render structured markup from `data`; when
        // it does not, the plain string is correct (and `to_value` already
        // produced it, so this is a no-op in the common case).
        let message_value =
            Self::diagnostic_message_value(&d.message, d.data.as_ref(), markup_message_support);
        if diag.get("message") != Some(&message_value) {
            diag["message"] = message_value;
        }

        diag
    }

    /// Handle workspace/diagnostic request (LSP 3.17 pull diagnostics)
    ///
    /// Computes diagnostics for all open documents in the workspace using the
    /// pull-based model. Provides efficient batch processing with incremental
    /// updates via complete-subject result IDs (#7480).
    ///
    /// # LSP Protocol
    ///
    /// Request: `workspace/diagnostic`
    /// Response: `WorkspaceDiagnosticReport`
    /// Capability: `workspace.diagnostics`
    ///
    /// # Arguments
    ///
    /// * `params` - JSON-RPC parameters with optional previousResultIds map
    ///
    /// # Returns
    ///
    /// WorkspaceDiagnosticReport containing document diagnostic reports with
    /// "unchanged" or "full" kind per document based on content changes
    ///
    /// # Performance
    ///
    /// - Cooperative yielding every 8 documents for responsiveness
    /// - Complete-subject identity composition for change detection (#7480)
    /// - Lock-free document snapshot to avoid blocking other requests
    pub(super) fn handle_workspace_diagnostic(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        // Gate unadvertised feature
        if !self.advertised_features.lock().diagnostic_provider {
            return Err(crate::protocol::method_not_advertised());
        }

        // Incoming client URIs are normalized to the same canonical keys the
        // handler emits, so an unchanged folder keeps its cached report valid
        // regardless of drive-letter/legacy spelling in the echo (#14862).
        // An entry with a usable URI but a missing/non-string `value` is
        // malformed, but dropping it entirely would also drop the URI from
        // the tombstone pass below: a closed document would then keep its
        // stale diagnostics forever (#17332). Keep the URI with no reusable
        // ID so it can still be tombstoned, and simply never matches
        // `unchanged` for a still-open document.
        let previous_result_ids: Vec<(String, Option<String>)> = if let Some(params) = &params {
            if let Some(ids) = params["previousResultIds"].as_array() {
                ids.iter()
                    .filter_map(|item| {
                        let uri = item["uri"].as_str()?;
                        let id = item["value"].as_str().map(|value| value.to_string());
                        Some((self.normalize_uri_key(uri), id))
                    })
                    .collect()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        let mut items = Vec::new();
        let markup_message_support = self.client_capabilities.lock().markup_message_support;

        // Collect document snapshots without holding lock.
        // Also capture each document's generation Arc and the generation value
        // observed at snapshot time so we can guard against stale results below
        // (mirrors the guard already present in handle_document_diagnostic and
        // the push path).
        let workspace_gen_at_snapshot =
            self.workspace_identity_generation.load(std::sync::atomic::Ordering::SeqCst);
        let docs_snapshot: Vec<(
            String,
            DocumentState,
            std::sync::Arc<std::sync::atomic::AtomicU32>,
            u32,
            u64,
        )> = {
            let documents = self.documents.lock();
            documents
                .iter()
                .map(|(k, v)| {
                    let generation_arc = std::sync::Arc::clone(&v.generation);
                    let gen_val = v.generation.load(std::sync::atomic::Ordering::SeqCst);
                    (k.clone(), v.clone(), generation_arc, gen_val, workspace_gen_at_snapshot)
                })
                .collect()
        };
        let docs_snapshot: Vec<(
            String,
            DocumentState,
            std::sync::Arc<std::sync::atomic::AtomicU32>,
            u32,
            u64,
            Option<u64>,
        )> = docs_snapshot
            .into_iter()
            .map(|(uri, doc, generation, gen_at_snapshot, workspace_gen_at_snapshot)| {
                let config_generation_at_snapshot = project_config_generation_for_doc(self, &uri);
                (
                    uri,
                    doc,
                    generation,
                    gen_at_snapshot,
                    workspace_gen_at_snapshot,
                    config_generation_at_snapshot,
                )
            })
            .collect();

        // Wait for index build before sampling per-document staleness for the
        // workspace semantic tier (#5016 item 2).
        #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
        let _ = self
            .check_index_readiness(crate::runtime::readiness::IndexReadinessPolicy::WaitBriefly);

        // Coarse workDoneProgress for the workspace diagnostic path, which
        // iterates over every open document and invokes perlcritic per
        // document — the path most consistent with #4626's "may spawn the
        // perlcritic subprocess over large trees" rationale (#4626, factory-droid review).
        let _workspace_progress = RequestProgressGuard::new(
            self,
            "workspace-diagnostics",
            "Scanning workspace diagnostics",
        );

        #[cfg(test)]
        if let Some(hook) = self.diagnostic_after_snapshot_hook.lock().as_ref() {
            hook();
        }

        for (
            i,
            (
                uri_str,
                doc,
                generation,
                gen_at_snapshot,
                workspace_gen_at_snapshot,
                config_generation_at_snapshot,
            ),
        ) in docs_snapshot.iter().enumerate()
        {
            // Cooperative yield every 8 documents
            if i & 0x7 == 0 {
                std::thread::yield_now();
            }

            // Check if we have a previous result ID for this document
            let prev_id = previous_result_ids
                .iter()
                .find(|(u, _)| u == uri_str)
                .and_then(|(_, id)| id.clone());

            // Full-sync loss cannot finish parsing until explicit recovery.
            // Unlike a transient pending parse, omission would leave the
            // client's predecessor findings visible indefinitely (#17998).
            if doc.full_sync_required() {
                if let Ok(report) = self.commit_if_diagnostic_subject_current(
                    DiagnosticSubject {
                        uri: uri_str,
                        document_instance: generation,
                        generation: *gen_at_snapshot,
                        workspace_generation: Some(*workspace_gen_at_snapshot),
                        accepted_folder_config_generation: *config_generation_at_snapshot,
                        accepted_critic_snapshot: None,
                        accepted_topology_generation: None,
                    },
                    || {
                        json!({
                            "uri": uri_str,
                            "version": doc.version,
                            "kind": "full",
                            "items": []
                        })
                    },
                ) {
                    items.push(report);
                }
                continue;
            }

            let Some(parsed) = doc.current_parsed() else { continue };

            // Syntax-only short-circuit for workspace pull. Mirrors the
            // push-path gate in `publish_diagnostics` and the document-pull
            // gate above: report parse errors (plus canonical regex
            // findings) only, and skip the semantic / critic /
            // module-resolution stack, so a latency harness measuring
            // `workspace/diagnostic` sees the same reduced subject as the
            // other two transports (#17332). No resultId is minted: an ID
            // computed under the reduced subject must not be reusable as
            // `unchanged` under the full subject.
            //
            // A document without a tree has nothing else to report in any mode.
            // Omitting it would hide why it was not analyzed (#18537).
            if self.runtime_tuning.diagnostic_mode
                == perl_lsp_rs_core::runtime::tuning::DiagnosticMode::SyntaxOnly
                || parsed.ast().is_none()
            {
                if generation.load(std::sync::atomic::Ordering::SeqCst) != *gen_at_snapshot {
                    continue;
                }
                if doc.full_sync_required() {
                    items.push(json!({
                        "uri": uri_str,
                        "version": doc.version,
                        "kind": "full",
                        "items": []
                    }));
                    continue;
                }
                let parse_errors = parsed.parse_errors_arc();
                let regex_analysis = parsed.regex_analysis().cloned();
                let syntax_items = Self::syntax_only_lsp_diagnostics(
                    &parse_errors,
                    regex_analysis.as_deref(),
                    &doc.text,
                    &doc.line_starts,
                    markup_message_support,
                );
                items.push(json!({
                    "uri": uri_str,
                    "version": doc.version,
                    "kind": "full",
                    "items": syntax_items
                }));
                continue;
            }

            if let Some(ast) = parsed.ast() {
                let parse_errors = parsed.parse_errors();
                // `workspace/diagnostic` is a third production evaluation route
                // over the same accepted generation, so it consumes the same
                // generation-owned analysis as push and `textDocument/diagnostic`
                // rather than rebuilding the passes for itself (#7286).
                let diagnostic_analysis = parsed.diagnostic_analysis();
                let provider = match parsed.regex_analysis().cloned() {
                    Some(table) => DiagnosticsProvider::new().with_regex_analysis(table),
                    None => DiagnosticsProvider::new(),
                };
                // Position-aware resolver: each `use` statement is checked against only
                // the @INC roots that are lexically active at its offset, so `no lib`
                // cancellations that precede the statement are respected.
                let resolver = |module: &str, use_site_offset: usize| {
                    self.resolve_module_to_path_with_doc_at_offset(
                        module,
                        Some(&doc.text),
                        Some(uri_str),
                        Some(use_site_offset),
                    )
                    .is_some()
                };
                let search_context = self
                    .effective_inc_context_for_doc(Some(uri_str), Some(&doc.text), None)
                    .map(|context| context.search_display_paths())
                    .unwrap_or_default();
                let source_path = source_path_from_uri(uri_str);
                let project_version = project_version_for_doc(self, uri_str);

                #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
                let workspace_index_tier_enabled =
                    !self.workspace_index_stale_for_document(uri_str);

                // Wire semantic queries when workspace data is available for this URI.
                // When the file consumes roles via `with 'Role'`, build a bounded
                // per-request PackageGraphIndex with ComposesRole edges so PL303
                // cross-file detection is reachable (the persistent index only holds
                // Inherits edges). Files without `with` clauses skip the build.
                // Skipped when the workspace index is stale for this document (#5016 item 2).
                #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
                let mut diagnostics = {
                    let semantic_diags = workspace_index_tier_enabled
                        .then(|| self.workspace_index())
                        .flatten()
                        .and_then(|workspace_index| {
                            use perl_lsp_rs_core::providers::diagnostics::role_graph_scope::{
                                build_role_scoped_package_graph, consumed_role_names,
                            };
                            let role_names = consumed_role_names(ast);
                            if role_names.is_empty() {
                                workspace_index.with_semantic_queries_for_uri(
                                    uri_str,
                                    |file_id, queries| {
                                        provider.get_diagnostics_with_search_context_and_semantics_with_analysis(
                                            ast,
                                            parse_errors,
                                            &doc.text,
                                            Some(&resolver),
                                            &search_context,
                                            source_path.as_deref(),
                                            file_id,
                                            &queries,
                                            project_version.as_deref(),
                                            diagnostic_analysis.as_deref(),
                                        )
                                    },
                                )
                            } else {
                                let scoped_graph =
                                    build_role_scoped_package_graph(&workspace_index, &role_names);
                                workspace_index.with_semantic_queries_for_uri_and_graph(
                                    uri_str,
                                    &scoped_graph,
                                    |file_id, queries| {
                                        provider.get_diagnostics_with_search_context_and_semantics_with_analysis(
                                            ast,
                                            parse_errors,
                                            &doc.text,
                                            Some(&resolver),
                                            &search_context,
                                            source_path.as_deref(),
                                            file_id,
                                            &queries,
                                            project_version.as_deref(),
                                            diagnostic_analysis.as_deref(),
                                        )
                                    },
                                )
                            }
                        });
                    semantic_diags.unwrap_or_else(|| {
                        provider.get_diagnostics_with_search_context_with_analysis(
                            ast,
                            parse_errors,
                            &doc.text,
                            Some(&resolver),
                            &search_context,
                            source_path.as_deref(),
                            project_version.as_deref(),
                            diagnostic_analysis.as_deref(),
                        )
                    })
                };
                #[cfg(not(all(feature = "workspace", not(target_arch = "wasm32"))))]
                let mut diagnostics = provider.get_diagnostics_with_search_context_with_analysis(
                    ast,
                    parse_errors,
                    &doc.text,
                    Some(&resolver),
                    &search_context,
                    source_path.as_deref(),
                    project_version.as_deref(),
                    diagnostic_analysis.as_deref(),
                );

                // One accepted Critic subject per document, captured once and
                // then used for evaluation, finalization and result identity
                // alike. Nothing Critic-policy-bearing is hoisted outside this
                // loop any more: hoisting is what let identity describe an older
                // policy than the rows.
                let mut identity_context =
                    PullDiagnosticsOrchestrator::new().build_context(self, uri_str)?;
                identity_context.project_version = project_version.clone();
                identity_context.configuration_generation = *config_generation_at_snapshot;
                let critic_source_identity = critic_source_identity_for(uri_str, *gen_at_snapshot);
                let pending_critic = self.begin_workspace_critic_transaction(
                    ast,
                    &doc.text,
                    uri_str,
                    critic_source_identity,
                    identity_context,
                    Some(u64::from(doc.current_generation())),
                    &diagnostics,
                    diagnostic_analysis.as_deref(),
                );

                // Add dead code diagnostics from workspace-wide symbol analysis
                #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
                if workspace_index_tier_enabled
                    && let Some(workspace_index) = self.workspace_index()
                {
                    let dead_code_diags =
                        perl_lsp_rs_core::providers::diagnostics::detect_dead_code(
                            &workspace_index,
                            uri_str,
                            &doc.text,
                            &doc.line_starts,
                        );
                    diagnostics.extend(dead_code_diags);
                }

                // Generation-aware staleness guard: if a newer didChange arrived
                // while diagnostics were being computed, skip this document's
                // result — the next workspace/diagnostic request will compute
                // from the latest version.  Mirrors the guard in the push path
                // and handle_document_diagnostic.
                if generation.load(std::sync::atomic::Ordering::SeqCst) != *gen_at_snapshot {
                    tracing::debug!(
                        uri = uri_str,
                        gen_at_snapshot,
                        current_gen = generation.load(std::sync::atomic::Ordering::SeqCst),
                        "Skipping stale workspace diagnostic (generation advanced during computation)"
                    );
                    continue;
                }
                if project_config_generation_for_doc(self, uri_str)
                    != *config_generation_at_snapshot
                {
                    tracing::debug!(
                        uri = uri_str,
                        config_generation_at_snapshot,
                        current_config_generation =
                            project_config_generation_for_doc(self, uri_str),
                        "Skipping stale workspace diagnostic (folder configuration changed)"
                    );
                    continue;
                }
                if self.workspace_identity_generation.load(Ordering::SeqCst)
                    != *workspace_gen_at_snapshot
                {
                    tracing::debug!(
                        uri = uri_str,
                        workspace_gen_at_snapshot,
                        current_workspace_gen =
                            self.workspace_identity_generation.load(Ordering::SeqCst),
                        "Skipping stale workspace diagnostic (workspace ownership/configuration changed)"
                    );
                    continue;
                }

                // The composed identity encodes the critic policy this report
                // was evaluated under. A run that could not publish leaves the
                // report incomplete for that policy, and a policy that has since
                // moved makes the identity describe a dead subject - neither may
                // be handed back as reusable (#13304).
                // Publication boundary for this document: commit or withhold
                // the pending contribution against its own subject, and let the
                // same answer decide Critic result-ID reuse.
                let critic_identity =
                    self.finalize_workspace_critic_transaction(&mut diagnostics, pending_critic);
                let result_id_json = critic_identity
                    .result_id
                    .as_ref()
                    .map(|id| Value::String(id.as_str().to_string()));

                // `Unchanged` requires a prior ID that parses under the current
                // schema and equals the complete current subject (#7480).
                let prev_matches =
                    prev_id.as_deref().is_some_and(|prior| critic_identity.matches_previous(prior));

                // Check if unchanged
                let mut report = if let Some(prev) = prev_id {
                    if prev_matches {
                        json!({
                            "uri": uri_str,
                            "version": doc.version,
                            "kind": "unchanged",
                            "resultId": prev
                        })
                    } else {
                        // Convert diagnostics (prev_id exists but content changed)
                        let lsp_diagnostics: Vec<Value> = diagnostics
                            .into_iter()
                            .enumerate()
                            .map(|(j, d)| {
                                // Cooperative yield every 32 items
                                if j & 0x1f == 0 {
                                    std::thread::yield_now();
                                }
                                let start_pos =
                                    doc.line_starts.offset_to_position_rope(&doc.rope, d.range.0);
                                let end_pos =
                                    doc.line_starts.offset_to_position_rope(&doc.rope, d.range.1);

                                let message = match d.suggestion {
                                    Some(ref s) => format!("{}\nSuggestion: {}", d.message, s),
                                    None => d.message.clone(),
                                };

                                let mut diag = json!({
                                    "range": {
                                        "start": {
                                            "line": start_pos.0,
                                            "character": start_pos.1,
                                        },
                                        "end": {
                                            "line": end_pos.0,
                                            "character": end_pos.1,
                                        },
                                    },
                                    "severity": match d.severity {
                                        InternalDiagnosticSeverity::Error => 1,
                                        InternalDiagnosticSeverity::Warning => 2,
                                        InternalDiagnosticSeverity::Information => 3,
                                        InternalDiagnosticSeverity::Hint => 4,
                                        // Forward-compatible fallback for future variants (#2898)
                                        _ => 1,
                                    },
                                    "code": d.code.clone(),
                                    "source": diagnostic_source(d.code.as_deref()),
                                    "message": Self::diagnostic_message_value(
                                        &message,
                                        None,
                                        markup_message_support,
                                    ),
                                });
                                if !d.tags.is_empty() {
                                    diag["tags"] = to_json_array(&Self::diagnostic_tags_to_lsp(&d.tags));
                                }
                                if !d.related_information.is_empty() {
                                    diag["relatedInformation"] = json!(
                                        d.related_information.iter().map(|ri| {
                                            let ri_start = doc.line_starts.offset_to_position_rope(&doc.rope, ri.location.0);
                                            let ri_end = doc.line_starts.offset_to_position_rope(&doc.rope, ri.location.1);
                                            json!({
                                                "location": {
                                                    "uri": uri_str,
                                                    "range": {
                                                        "start": {"line": ri_start.0, "character": ri_start.1},
                                                        "end":   {"line": ri_end.0,   "character": ri_end.1},
                                                    }
                                                },
                                                "message": ri.message
                                            })
                                        }).collect::<Vec<_>>()
                                    );
                                }
                                if let Some(ref code_str) = d.code {
                                    let category = wire_code_category(code_str);
                                    if let Some(url) = wire_code_documentation_url(code_str) {
                                        diag["codeDescription"] = json!({ "href": url });
                                    }
                                    let fixable = d.fixable;
                                    let tag_strings: Vec<String> =
                                        d.tags.iter().map(|t| match t {
                                            InternalDiagnosticTag::Unnecessary => "Unnecessary".to_string(),
                                            InternalDiagnosticTag::Deprecated => "Deprecated".to_string(),
                                            // Forward-compatible fallback for future variants (#2898)
                                            _ => "Unnecessary".to_string(),
                                        }).collect();
                                    diag["data"] = diagnostic_data(
                                        code_str,
                                        &category,
                                        fixable,
                                        &tag_strings,
                                    );
                                }
                                diag
                            })
                            .collect();

                        json!({
                            "uri": uri_str,
                            "version": doc.version,
                            "kind": "full",
                            "resultId": result_id_json.clone(),
                            "items": lsp_diagnostics
                        })
                    }
                } else {
                    // No previous result, return full
                    let lsp_diagnostics: Vec<Value> = diagnostics
                        .into_iter()
                        .enumerate()
                        .map(|(j, d)| {
                            // Cooperative yield every 32 items
                            if j & 0x1f == 0 {
                                std::thread::yield_now();
                            }
                            let start_pos =
                                doc.line_starts.offset_to_position_rope(&doc.rope, d.range.0);
                            let end_pos =
                                doc.line_starts.offset_to_position_rope(&doc.rope, d.range.1);

                            let message = match d.suggestion {
                                Some(ref s) => format!("{}\nSuggestion: {}", d.message, s),
                                None => d.message.clone(),
                            };

                            let mut diag = json!({
                                "range": {
                                    "start": {
                                        "line": start_pos.0,
                                        "character": start_pos.1,
                                    },
                                    "end": {
                                        "line": end_pos.0,
                                        "character": end_pos.1,
                                    },
                                },
                                "severity": match d.severity {
                                    InternalDiagnosticSeverity::Error => 1,
                                    InternalDiagnosticSeverity::Warning => 2,
                                    InternalDiagnosticSeverity::Information => 3,
                                    InternalDiagnosticSeverity::Hint => 4,
                                    // Forward-compatible fallback for future variants (#2898)
                                    _ => 1,
                                },
                                "code": d.code.clone(),
                                "source": diagnostic_source(d.code.as_deref()),
                                "message": Self::diagnostic_message_value(
                                    &message,
                                    None,
                                    markup_message_support,
                                ),
                            });
                            if !d.tags.is_empty() {
                                diag["tags"] = to_json_array(&Self::diagnostic_tags_to_lsp(&d.tags));
                            }
                            if !d.related_information.is_empty() {
                                diag["relatedInformation"] = json!(
                                    d.related_information.iter().map(|ri| {
                                        let ri_start = doc.line_starts.offset_to_position_rope(&doc.rope, ri.location.0);
                                        let ri_end = doc.line_starts.offset_to_position_rope(&doc.rope, ri.location.1);
                                        json!({
                                            "location": {
                                                "uri": uri_str,
                                                "range": {
                                                    "start": {"line": ri_start.0, "character": ri_start.1},
                                                    "end":   {"line": ri_end.0,   "character": ri_end.1},
                                                }
                                            },
                                            "message": ri.message
                                        })
                                    }).collect::<Vec<_>>()
                                );
                            }
                            if let Some(ref code_str) = d.code {
                                let category = wire_code_category(code_str);
                                if let Some(url) = wire_code_documentation_url(code_str) {
                                    diag["codeDescription"] = json!({ "href": url });
                                }
                                let fixable = d.fixable;
                                let tag_strings: Vec<String> =
                                    d.tags.iter().map(|t| match t {
                                        InternalDiagnosticTag::Unnecessary => "Unnecessary".to_string(),
                                        InternalDiagnosticTag::Deprecated => "Deprecated".to_string(),
                                        // Forward-compatible fallback for future variants (#2898)
                                        _ => "Unnecessary".to_string(),
                                    }).collect();
                                diag["data"] = diagnostic_data(
                                    code_str,
                                    &category,
                                    fixable,
                                    &tag_strings,
                                );
                            }
                            diag
                        })
                        .collect();

                    json!({
                        "uri": uri_str,
                        "version": doc.version,
                        "kind": "full",
                        "resultId": result_id_json.clone(),
                        "items": lsp_diagnostics
                    })
                };

                // A valid-but-not-reusable subject returns full WITHOUT a
                // resultId key rather than null (#7480).
                if report.get("resultId") == Some(&Value::Null)
                    && let Some(object) = report.as_object_mut()
                {
                    object.remove("resultId");
                }

                items.push(report);
            }
        }

        // Tombstones for vanished documents (#17332): a URI the client still
        // holds a previous result ID for, but which is no longer in the
        // open-document snapshot (closed or deleted), would otherwise get no
        // row at all and the client would keep its stale diagnostics forever.
        // Emit a full report with empty items and a null version (there is no
        // live document version) and no resultId, so the client replaces the
        // file's diagnostics with none and drops the stale ID. Documents
        // still in the snapshot -- including ones skipped above while a newer
        // generation settles -- are never tombstoned.
        let snapshot_uris: std::collections::HashSet<&str> =
            docs_snapshot.iter().map(|(uri, ..)| uri.as_str()).collect();
        let mut tombstoned: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for (uri, _previous_id) in &previous_result_ids {
            if !snapshot_uris.contains(uri.as_str()) && tombstoned.insert(uri.as_str()) {
                items.push(json!({
                    "uri": uri,
                    "version": Value::Null,
                    "kind": "full",
                    "items": []
                }));
            }
        }

        let _identity_guard = self.workspace_identity_lock.lock();
        if !self.workspace_topology_stable.load(Ordering::SeqCst)
            || self.workspace_identity_generation.load(Ordering::SeqCst)
                != workspace_gen_at_snapshot
        {
            tracing::debug!(
                workspace_gen_at_snapshot,
                current_workspace_gen = self.workspace_identity_generation.load(Ordering::SeqCst),
                "Skipping stale workspace diagnostic response (workspace ownership/configuration changed)"
            );
            return Ok(Some(json!({ "items": [] })));
        }
        Ok(Some(json!({ "items": items })))
    }

    /// Capture the accepted Critic subject for one document (#12067 review).
    ///
    /// Owning root and accepted state are resolved together, once. Every
    /// downstream use -- evaluation, final publication currentness, and the
    /// Critic portion of report identity -- consumes this same value, so a
    /// transport cannot evaluate under one policy while composing identity from
    /// another.
    pub(crate) fn capture_accepted_critic(&self, subject: &str) -> AcceptedCriticSnapshot {
        let root_key = critic_root_for_document(
            subject,
            &self.workspace_folders,
            &self.root_path,
            &self.single_file_project_config,
        )
        .map(|path| path.to_string_lossy().into_owned());
        let config = self.config.lock();
        AcceptedCriticSnapshot::capture(&config, root_key.as_deref())
    }

    /// Begin one workspace pull transaction from a single sealed context.
    ///
    /// The caller cannot pass a second accepted snapshot: evaluation derives
    /// it from the same owned context that finalization later consumes for
    /// result identity.
    // Nine parameters: #7286 threads the generation-owned analysis through to
    // the critic service alongside the eight the transaction already needed.
    // Grouping them into a struct would create a one-use parameter object for
    // a private helper whose arguments have no other shared lifetime or
    // meaning, so the local convention is preferred here.
    #[allow(clippy::too_many_arguments)]
    fn begin_workspace_critic_transaction(
        &self,
        ast: &std::sync::Arc<perl_parser::ast::Node>,
        doc_text: &str,
        subject: &str,
        source_identity: perl_lsp_rs_core::tooling::perl_critic::CriticSourceIdentity,
        identity_context: PullDiagnosticsContext,
        document_generation: Option<u64>,
        diagnostics: &[InternalDiagnostic],
        analysis: Option<&perl_lsp_rs_core::providers::diagnostics::DocumentDiagnosticAnalysis>,
    ) -> PendingWorkspaceCriticTransaction {
        let candidate_result_id = compose_report_identity(
            subject,
            doc_text,
            document_generation,
            &identity_context,
            true,
        );
        let contribution = self.evaluate_native_critic(
            ast,
            doc_text,
            subject,
            source_identity,
            identity_context.accepted_critic_snapshot.clone(),
            diagnostics,
            analysis,
        );
        PendingWorkspaceCriticTransaction {
            candidate_result_id,
            accepted_state_currentness: identity_context.accepted_state_currentness.clone(),
            contribution,
        }
    }

    /// Commit or withhold, then compose identity from the same owned context.
    fn finalize_workspace_critic_transaction(
        &self,
        diagnostics: &mut Vec<InternalDiagnostic>,
        transaction: PendingWorkspaceCriticTransaction,
    ) -> FinalizedWorkspaceCriticIdentity {
        let PendingWorkspaceCriticTransaction {
            candidate_result_id,
            accepted_state_currentness,
            contribution,
        } = transaction;
        let critic_subject_current = self.finalize_pending_critic(diagnostics, contribution);
        FinalizedWorkspaceCriticIdentity {
            result_id: critic_subject_current.then_some(candidate_result_id).flatten(),
            accepted_state_currentness,
        }
    }

    /// Evaluate native critic rules over one accepted subject, committing
    /// nothing.
    ///
    /// Deliberately pure with respect to configuration and to the diagnostic
    /// set: it does not lock config, derive a root, take a fresh accepted state,
    /// mutate `diagnostics`, or surrender overlap carriers. That is what makes
    /// the workspace "identity old / evaluation new" race unrepresentable --
    /// there is no second sampling point left inside evaluation.
    fn evaluate_native_critic(
        &self,
        ast: &std::sync::Arc<perl_parser::ast::Node>,
        doc_text: &str,
        subject: &str,
        source_identity: perl_lsp_rs_core::tooling::perl_critic::CriticSourceIdentity,
        snapshot: AcceptedCriticSnapshot,
        diagnostics: &[InternalDiagnostic],
        analysis: Option<&perl_lsp_rs_core::providers::diagnostics::DocumentDiagnosticAnalysis>,
    ) -> PendingCriticContribution {
        use perl_lsp_rs_core::providers::diagnostics::critic_overlap_observations;
        use perl_lsp_rs_core::tooling::perl_critic::{
            NativeCriticService, NativeCriticSubject, RunGate,
        };

        // Read the producer-declared overlap observations non-destructively: an
        // unpublishable or superseded outcome must leave every independent core
        // row intact, so carriers are surrendered only at finalization.
        let overlap_observations = critic_overlap_observations(diagnostics);

        let workspace_folders = std::sync::Arc::clone(&self.workspace_folders);
        let root_path = std::sync::Arc::clone(&self.root_path);
        let single_file_config = std::sync::Arc::clone(&self.single_file_project_config);
        let topology_stable = std::sync::Arc::clone(&self.workspace_topology_stable);
        let config = std::sync::Arc::clone(&self.config);
        let topology_generation = std::sync::Arc::clone(&self.workspace_topology_generation);
        let accepted_topology_generation =
            topology_generation.load(std::sync::atomic::Ordering::SeqCst);
        let gate_subject = subject.to_string();
        let gate_snapshot = snapshot.clone();
        let snapshot_is_current = move || {
            let live_root = critic_root_for_document(
                &gate_subject,
                &workspace_folders,
                &root_path,
                &single_file_config,
            )
            .map(|path| path.to_string_lossy().into_owned());
            topology_stable.load(std::sync::atomic::Ordering::SeqCst)
                && live_root.as_deref() == gate_snapshot.owning_root()
                && topology_generation.load(std::sync::atomic::Ordering::SeqCst)
                    == accepted_topology_generation
                && gate_snapshot.is_current(&config.lock())
        };

        let critic_subject = NativeCriticSubject::accepted(
            subject,
            source_identity,
            ast,
            doc_text,
            snapshot.state().clone(),
            overlap_observations,
            RunGate::open(),
            RunGate::new(&snapshot_is_current),
        );
        let run = NativeCriticService::analyze(match analysis {
            Some(analysis) => {
                // #7286: the analysis is offered, not trusted — the service
                // consults it only behind its own `matches(ast, source)` gate,
                // so a stale handle degrades to the self-computed context
                // without changing a finding.
                critic_subject.with_analysis(analysis)
            }
            None => critic_subject,
        });

        PendingCriticContribution { subject: subject.to_string(), snapshot, run }
    }

    /// Commit or withhold a pending Critic contribution at the publication
    /// boundary (#12067 review).
    ///
    /// This is the only path that may append normalized native rows or drain
    /// overlap carriers, and it always consults final accepted-subject
    /// currentness first. Service settlement is not the irreversible boundary:
    /// policy can move between settlement and the report leaving the server.
    ///
    /// Returns whether the Critic subject behind this report is still current,
    /// which is what decides Critic result-ID reuse.
    fn finalize_pending_critic(
        &self,
        diagnostics: &mut Vec<InternalDiagnostic>,
        pending: PendingCriticContribution,
    ) -> bool {
        use perl_lsp_rs_core::providers::diagnostics::take_critic_overlap_observations;

        let PendingCriticContribution { subject, snapshot, run } = pending;
        if self.capture_accepted_critic(&subject) != snapshot {
            // The subject moved after evaluation. Core rows stay exactly as
            // their emitters produced them, no native row enters the report,
            // and the report cannot be cached as current for this policy.
            return false;
        }
        if !run.is_publishable() {
            return false;
        }
        // A `Disabled` run is publishable and current, but evaluates nothing and
        // consumes no observation, so it supersedes no carrier. Draining here
        // would delete independently owned core rows -- the PL603 case.
        if run.superseded_overlap_carriers() {
            take_critic_overlap_observations(diagnostics);
        }
        diagnostics.extend(run.findings().iter().map(normalized_critic_finding_to_diagnostic));
        true
    }
}

/// Deduplicate diagnostics that share the same `(range, severity)`, which occurs
/// when the native perlcritic engine and built-in lints report the same finding
/// (e.g. `RequireUseStrictRule` ↔ PL100).  When collapsing, prefer built-in PL*
/// codes over native-critic codes.  (#5088)
///
/// The reviewed overlap pairs migrated into the normalized critic seam
/// (#11918) are exempt: their duplicate prevention happens upstream at
/// producer-owned emission, so a regression that re-splits those rows must
/// surface as duplicate diagnostics instead of being silently hidden here.
fn dedup_overlapping_diagnostics(diagnostics: &mut Vec<perl_lsp_rs_core::providers::Diagnostic>) {
    // Sort so that PL* codes come before native.* codes at the same (range, severity).
    diagnostics.sort_by(|a, b| {
        (a.range, a.severity, is_native_critic_code(a.code.as_deref())).cmp(&(
            b.range,
            b.severity,
            is_native_critic_code(b.code.as_deref()),
        ))
    });
    // Only collapse pairs where exactly one is a native-critic code — this
    // eliminates the native-critic↔built-in-lint overlap (e.g.
    // native.testing.require_use_strict vs PL100) without collapsing two
    // distinct PL* codes that happen to share range+severity (e.g. PL100
    // MissingStrict vs PL101 MissingWarnings, both at (0,0) Warning).
    diagnostics.dedup_by(|a, b| {
        a.range == b.range
            && a.severity == b.severity
            && codes_collapse_pair(a.code.as_deref(), b.code.as_deref())
    });
}

/// Determine the diagnostic source based on the code.
///
/// Source taxonomy (see issue #4627):
/// - `perl-lsp` — all built-in diagnostics: parse errors, built-in lints, and
///   native critic findings (`native.*` codes).
/// - `perl-lsp-critic` — findings from the external `perlcritic` binary, whose
///   codes are fully-qualified Perl::Critic policy names (`Policy::Name`).
fn diagnostic_source(code: Option<&str>) -> &'static str {
    match code {
        Some(code) if code.contains("::") && DiagnosticCode::parse_code(code).is_none() => {
            "perl-lsp-critic"
        }
        _ => "perl-lsp",
    }
}

/// Determine the push-path diagnostic source based on the code.
///
/// Mirrors [`diagnostic_source`] so the same logical finding carries the same
/// source regardless of whether it traveled the push or pull transport. Parse
/// errors previously used the divergent `perl-parser` string here; they now use
/// `perl-lsp` to match the pull path (see issue #4627).
fn push_diagnostic_source(code: Option<&str>) -> &'static str {
    match code {
        Some(code) if code.contains("::") && DiagnosticCode::parse_code(code).is_none() => {
            "perl-lsp-critic"
        }
        _ => "perl-lsp",
    }
}

/// Convert one normalized logical critic finding to an internal diagnostic.
///
/// This is the only place the push-diagnostics path reads normalized critic
/// rows; producer spellings never reach this projection directly (#7475).
/// The contributing ordinary producer's user-visible remediation rides along
/// so the merged row renders exactly what its retired twin rendered (#12004).
/// One evaluated-but-uncommitted native Critic contribution (#12067 review).
///
/// Holds the exact accepted subject the run was evaluated under together with
/// the run itself, so finalization can re-check that same subject rather than
/// re-deriving one. Deliberately runtime-private: `AcceptedCriticSnapshot` is
/// the cross-layer domain seam, while this is transport orchestration.
///
/// No `Published`/`Withheld` discriminant: `NativeCriticRun` already carries the
/// richer truth (completeness, carrier supersession, work receipt), and the
/// snapshot carries the identity, so a second encoding could only disagree.
struct PendingCriticContribution {
    subject: String,
    snapshot: AcceptedCriticSnapshot,
    run: perl_lsp_rs_core::tooling::perl_critic::NativeCriticRun,
}

/// One live workspace pull transaction before its report boundary.
struct PendingWorkspaceCriticTransaction {
    candidate_result_id: Option<PullReportResultId>,
    accepted_state_currentness: PullAcceptedStateCurrentness,
    contribution: PendingCriticContribution,
}

/// Result identity and its still-live currentness authority after commit.
struct FinalizedWorkspaceCriticIdentity {
    result_id: Option<PullReportResultId>,
    accepted_state_currentness: PullAcceptedStateCurrentness,
}

impl FinalizedWorkspaceCriticIdentity {
    fn matches_previous(&self, previous: &str) -> bool {
        PullReportResultId::from_wire(previous)
            .is_some_and(|previous| self.result_id.as_ref() == Some(&previous))
            && self.accepted_state_currentness.holds()
    }
}

fn normalized_critic_finding_to_diagnostic(
    finding: &perl_lsp_rs_core::tooling::perl_critic::NormalizedCriticFinding,
) -> InternalDiagnostic {
    let related_information = finding
        .remediation_related_information()
        .iter()
        .map(|note| {
            InternalRelatedInformation::new(
                (note.range.start.byte, note.range.end.byte),
                note.message.clone(),
            )
        })
        .collect();
    InternalDiagnostic {
        range: (finding.range().start.byte, finding.range().end.byte),
        severity: critic_severity_to_internal(finding.severity()),
        code: Some(finding.public_code().to_string()),
        message: finding.message().to_string(),
        related_information,
        tags: Vec::new(),
        suggestion: finding.remediation_suggestion().map(str::to_string),
        fixable: finding.has_available_fix(),
        critic_observation: None,
    }
}

/// Build the logical source subject for one document generation.
///
/// The source key is an opaque per-process document identity derived from the
/// URI; equal generations from different documents therefore cannot merge in
/// normalization. Every candidate of one call shares it, so output ordering
/// stays deterministic regardless of hash seed.
fn critic_source_identity_for(
    uri: &str,
    generation: u32,
) -> perl_lsp_rs_core::tooling::perl_critic::CriticSourceIdentity {
    perl_lsp_rs_core::tooling::perl_critic::critic_source_identity_for_uri(uri, generation)
}

/// Map a Perl::Critic severity onto an internal diagnostic severity.
///
/// Perl::Critic scores violations 1 (least severe) to 5 (most severe). The
/// variant names run the other way -- they are `perlcritic` threshold names --
/// so `Gentle` is numeric 5 and becomes `Error`, and `Brutal` is numeric 1 and
/// becomes `Hint`. See `perl_lsp_rs_core::tooling::perl_critic::Severity` for
/// the full explanation.
///
/// This is the only place the perlcritic-to-internal mapping is written for
/// the runtime diagnostics path; every caller routes through it.
pub(crate) fn critic_severity_to_internal(
    severity: crate::perl_critic::Severity,
) -> InternalDiagnosticSeverity {
    match severity {
        crate::perl_critic::Severity::Gentle => InternalDiagnosticSeverity::Error,
        crate::perl_critic::Severity::Stern | crate::perl_critic::Severity::Harsh => {
            InternalDiagnosticSeverity::Warning
        }
        crate::perl_critic::Severity::Cruel => InternalDiagnosticSeverity::Information,
        crate::perl_critic::Severity::Brutal => InternalDiagnosticSeverity::Hint,
    }
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::unwrap_used,
        reason = "tracked conversion debt: https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/3021"
    )]
    // Tests are permitted to use `.expect()` on Result/Option per the repo's
    // coding standards (unlike production code, where it is banned).
    #![allow(clippy::expect_used)]

    use super::*;
    use serde_json::json;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::Arc as StdArc;
    use std::time::{Duration, Instant};

    /// Expand 8.3 short names (and strip a Windows `\\?\` prefix) once at the
    /// temp root so later joins match the server's canonicalized folder paths.
    fn resolved_temp_root(temp: &tempfile::TempDir) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let canonical = std::fs::canonicalize(temp.path())?;
        Ok(crate::execute_command::normalize_path_for_external_command(&canonical))
    }

    /// Production PL900 lookup: the document must bind to `expected_folder`,
    /// then the folder-local `[perl].version` is returned. A tempfile spelling
    /// mismatch fails closed here instead of looking like an isolation leak.
    fn bound_folder_project_version(
        server: &LspServer,
        doc_uri: &str,
        expected_folder: &Path,
    ) -> Result<Option<String>, Box<dyn std::error::Error>> {
        let folder = server
            .folder_for_doc_uri(doc_uri)
            .ok_or_else(|| format!("document {doc_uri} is not bound to any workspace folder"))?;
        if folder.path.as_deref() != Some(expected_folder) {
            return Err(format!(
                "document {doc_uri} bound to folder {:?}, expected {}",
                folder.path,
                expected_folder.display()
            )
            .into());
        }
        Ok(server.project_config_for_uri(doc_uri).and_then(|config| config.perl.version))
    }

    /// Shared-buffer writer for capturing outbound LSP notifications in tests.
    struct SharedVecWriter {
        inner: StdArc<parking_lot::Mutex<Vec<u8>>>,
    }
    impl Write for SharedVecWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.inner.lock().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    fn make_server_with_capture() -> (LspServer, StdArc<parking_lot::Mutex<Vec<u8>>>) {
        let buf = StdArc::new(parking_lot::Mutex::new(Vec::<u8>::new()));
        let writer = SharedVecWriter { inner: StdArc::clone(&buf) };
        let server =
            LspServer::with_io(Box::new(std::io::Cursor::new(Vec::<u8>::new())), Box::new(writer));
        // Diagnostics only ever run inside an initialized session, so give the
        // fixture the coordinate authority initialize would have published.
        // Publishing directly rather than calling handle_initialize keeps the
        // workspace-root and project-config premises of these tests untouched.
        server.publish_position_encoding_session_context();
        (server, buf)
    }

    fn drain_pending_index_tasks(server: &LspServer) {
        let deadline = Instant::now() + Duration::from_secs(1);
        while server.pending_index_tasks() > 0 {
            assert!(
                Instant::now() < deadline,
                "background index tasks did not drain before diagnostic assertion"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn make_server_with_capture_and_tuning(
        runtime_tuning: perl_lsp_rs_core::runtime::tuning::RuntimeTuning,
    ) -> (LspServer, StdArc<parking_lot::Mutex<Vec<u8>>>) {
        let buf = StdArc::new(parking_lot::Mutex::new(Vec::<u8>::new()));
        let writer = SharedVecWriter { inner: StdArc::clone(&buf) };
        let server = LspServer::with_io_feature_profile_and_tuning(
            Box::new(std::io::Cursor::new(Vec::<u8>::new())),
            Box::new(writer),
            FeatureProfile::current(),
            runtime_tuning,
        );
        // Diagnostics only ever run inside an initialized session, so give the
        // fixture the coordinate authority initialize would have published.
        // Publishing directly rather than calling handle_initialize keeps the
        // workspace-root and project-config premises of these tests untouched.
        server.publish_position_encoding_session_context();
        (server, buf)
    }

    fn capture_until(
        buffer: &StdArc<parking_lot::Mutex<Vec<u8>>>,
        predicate: impl Fn(&str) -> bool,
    ) -> String {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let output = String::from_utf8_lossy(&buffer.lock()).into_owned();
            if predicate(&output) || Instant::now() >= deadline {
                return output;
            }
            std::thread::yield_now();
        }
    }

    fn install_project_version_folder(
        server: &LspServer,
        temp: &tempfile::TempDir,
        version: &str,
    ) -> Result<(String, String), Box<dyn std::error::Error>> {
        use perl_lsp_rs_core::config::ProjectConfig;

        let folder = temp.path().join("project");
        std::fs::create_dir_all(&folder)?;
        let file = folder.join("main.pl");
        let uri = url::Url::from_file_path(&file)
            .map_err(|()| "failed to build project file URI")?
            .to_string();
        let folder_uri = url::Url::from_directory_path(&folder)
            .map_err(|()| "failed to build project folder URI")?
            .to_string();
        let mut project = ProjectConfig::default();
        project.perl.version = Some(version.to_string());
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(folder_uri)
                .with_path(folder)
                .with_project_config(project),
        );
        Ok((uri, file.to_string_lossy().into_owned()))
    }

    fn install_single_file_project_config(
        temp: &tempfile::TempDir,
        version: &str,
    ) -> Result<(String, String), Box<dyn std::error::Error>> {
        let folder = temp.path().join("single-file");
        std::fs::create_dir_all(&folder)?;
        std::fs::write(
            folder.join(".perl-lsp.toml"),
            format!("[perl]\nversion = \"{version}\"\n"),
        )?;
        let file = folder.join("main.pl");
        let uri = url::Url::from_file_path(&file)
            .map_err(|()| "failed to build single-file URI")?
            .to_string();
        Ok((uri, file.to_string_lossy().into_owned()))
    }

    #[test]
    fn production_push_workspace_and_pull_paths_emit_project_version_pl900()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = "sub f ($x) { return $x; }\n";

        let temp = tempfile::tempdir()?;
        let (push_server, push_buffer) = make_server_with_capture();
        let (push_uri, _) = install_project_version_folder(&push_server, &temp, "5.20")?;
        push_server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": push_uri, "languageId": "perl", "version": 1, "text": source}
        })))?;
        push_server.publish_diagnostics(&push_uri);
        drop(push_server);
        let push_output = String::from_utf8(push_buffer.lock().clone())?;
        assert!(push_output.contains("PL900"), "push path must emit PL900: {push_output}");
        assert!(
            push_output.contains("project [perl].version"),
            "push path must identify the project fallback: {push_output}"
        );

        let workspace_server = make_server_with_capture().0;
        let (workspace_uri, _) = install_project_version_folder(&workspace_server, &temp, "5.20")?;
        workspace_server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": workspace_uri, "languageId": "perl", "version": 1, "text": source}
        })))?;
        let workspace_report = workspace_server
            .handle_workspace_diagnostic(Some(json!({"previousResultIds": []})))?
            .ok_or("workspace diagnostic response missing")?;
        let workspace_text = workspace_report.to_string();
        assert!(
            workspace_text.contains("PL900"),
            "workspace path must emit PL900: {workspace_text}"
        );
        assert!(
            workspace_text.contains("project [perl].version"),
            "workspace path must identify the project fallback: {workspace_text}"
        );

        let pull_server = make_server_with_capture().0;
        let (pull_uri, _) = install_project_version_folder(&pull_server, &temp, "5.20")?;
        pull_server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": pull_uri, "languageId": "perl", "version": 1, "text": source}
        })))?;
        let pull_report = pull_server
            .handle_document_diagnostic(Some(json!({"textDocument": {"uri": pull_uri}})))?
            .ok_or("pull diagnostic response missing")?;
        let pull_text = pull_report.to_string();
        assert!(pull_text.contains("PL900"), "pull path must emit PL900: {pull_text}");
        assert!(
            pull_text.contains("project [perl].version"),
            "pull path must identify the project fallback: {pull_text}"
        );

        let (invalid_server, invalid_buffer) = make_server_with_capture();
        let (invalid_uri, _) =
            install_project_version_folder(&invalid_server, &temp, "not-a-version")?;
        invalid_server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": invalid_uri, "languageId": "perl", "version": 1, "text": "use v5.40; use builtin 'inf'; builtin::inf();\n"}
        })))?;
        invalid_buffer.lock().clear();
        invalid_server.publish_diagnostics(&invalid_uri);
        drop(invalid_server);
        let invalid_output = String::from_utf8(invalid_buffer.lock().clone())?;
        let invalid_frame = latest_published_diagnostics(&invalid_output, &invalid_uri)
            .ok_or("invalid project diagnostic frame missing")?;
        assert_eq!(invalid_frame.matches("Invalid project [perl].version").count(), 1);
        assert!(!invalid_frame.contains("requires Perl"));

        let invalid_pull_server = make_server_with_capture().0;
        let (invalid_pull_uri, _) =
            install_project_version_folder(&invalid_pull_server, &temp, "not-a-version")?;
        invalid_pull_server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": invalid_pull_uri, "languageId": "perl", "version": 1, "text": source}
        })))?;
        let invalid_pull_report = invalid_pull_server
            .handle_document_diagnostic(Some(json!({"textDocument": {"uri": invalid_pull_uri}})))?
            .ok_or("invalid document pull response missing")?;
        let invalid_pull_text = invalid_pull_report.to_string();
        assert_eq!(invalid_pull_text.matches("Invalid project [perl].version").count(), 1);
        assert!(!invalid_pull_text.contains("requires Perl"));

        let invalid_workspace_server = make_server_with_capture().0;
        let (invalid_workspace_uri, _) =
            install_project_version_folder(&invalid_workspace_server, &temp, "not-a-version")?;
        invalid_workspace_server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": invalid_workspace_uri, "languageId": "perl", "version": 1, "text": source}
        })))?;
        let invalid_workspace_report = invalid_workspace_server
            .handle_workspace_diagnostic(Some(json!({"previousResultIds": []})))?
            .ok_or("invalid workspace pull response missing")?;
        let invalid_workspace_text = invalid_workspace_report.to_string();
        assert_eq!(invalid_workspace_text.matches("Invalid project [perl].version").count(), 1);
        assert!(!invalid_workspace_text.contains("requires Perl"));
        Ok(())
    }

    #[test]
    fn production_unregistered_single_file_config_reaches_all_diagnostic_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = "use builtin 'inf'; builtin::inf();\n";

        let temp = tempfile::tempdir()?;
        let (push_server, push_buffer) = make_server_with_capture();
        let (push_uri, _) = install_single_file_project_config(&temp, "5.20")?;
        push_server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": push_uri, "languageId": "perl", "version": 1, "text": source}
        })))?;
        push_server.load_and_apply_project_config();
        let context = PullDiagnosticsOrchestrator::new()
            .build_context(&push_server, &push_uri)
            .map_err(|e| e.message)?;
        if context.accepted_critic_snapshot != push_server.capture_accepted_critic(&push_uri)
            || !context.accepted_state_currentness.holds()
        {
            return Err(
                "single-file push and pull must share current project root authority".into()
            );
        }

        push_server.publish_diagnostics(&push_uri);
        drop(push_server);
        let push_output = String::from_utf8(push_buffer.lock().clone())?;
        assert!(push_output.contains("PL900"), "single-file push must emit PL900: {push_output}");

        let (pull_server, _) = make_server_with_capture();
        let (pull_uri, _) = install_single_file_project_config(&temp, "5.20")?;
        pull_server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": pull_uri, "languageId": "perl", "version": 1, "text": source}
        })))?;
        pull_server.load_and_apply_project_config();
        let pull_report = pull_server
            .handle_document_diagnostic(Some(json!({"textDocument": {"uri": pull_uri}})))?
            .ok_or("single-file document pull response missing")?;
        assert!(pull_report.to_string().contains("PL900"));

        let (workspace_server, _) = make_server_with_capture();
        let (workspace_uri, _) = install_single_file_project_config(&temp, "5.20")?;
        workspace_server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": workspace_uri, "languageId": "perl", "version": 1, "text": source}
        })))?;
        workspace_server.load_and_apply_project_config();
        let workspace_report = workspace_server
            .handle_workspace_diagnostic(Some(json!({"previousResultIds": []})))?
            .ok_or("single-file workspace pull response missing")?;
        assert!(workspace_report.to_string().contains("PL900"));
        Ok(())
    }

    #[test]
    fn single_file_did_open_discovers_project_version_without_manual_reload()
    -> Result<(), Box<dyn std::error::Error>> {
        // Production single-file mode never runs config discovery before the
        // first didOpen (initialize finds no documents), so the opened
        // document itself must populate the retained single-file authority:
        // no manual load_and_apply call here.
        let temp = tempfile::tempdir()?;
        let (server, buffer) = make_server_with_capture();
        let (uri, _) = install_single_file_project_config(&temp, "5.20")?;
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "use builtin 'inf'; builtin::inf();\n"
            }
        })))?;
        assert_eq!(
            project_version_for_doc(&server, &uri).as_deref(),
            Some("5.20"),
            "didOpen alone must resolve the single-file project fallback"
        );
        server.publish_diagnostics(&uri);
        let output = capture_until(&buffer, |output| output.contains("PL900"));
        assert!(
            output.contains("PL900"),
            "push publication must emit the discovered fallback PL900: {output}"
        );
        Ok(())
    }

    /// One document, two transports, one identity (#15564).
    ///
    /// Both pull transports resolve the identity root through one shared chain
    /// (`build_context` → `critic_root_for_document`), so a result ID minted
    /// by `textDocument/diagnostic` must be reusable by `workspace/diagnostic`
    /// for the same document. The topology here is the one where the two
    /// builders historically diverged: an unregistered document with discovered
    /// single-file project configuration and no server root. Pre-convergence
    /// the workspace path had no root authority there and could not reuse the
    /// document transport's ID; it must now report the document `unchanged`
    /// against it.
    #[test]
    fn document_and_workspace_pulls_share_one_identity_for_one_document()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = "use builtin 'inf'; builtin::inf();\n";
        let temp = tempfile::tempdir()?;
        let (server, _) = make_server_with_capture();
        let (uri, _) = install_single_file_project_config(&temp, "5.20")?;
        server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": uri, "languageId": "perl", "version": 1, "text": source}
        })))?;

        let document_report = server
            .handle_document_diagnostic(Some(json!({"textDocument": {"uri": uri}})))?
            .ok_or("document pull response missing")?;
        let document_result_id = document_report["resultId"]
            .as_str()
            .ok_or("document pull must mint a reusable result ID")?
            .to_string();

        let workspace_report = server
            .handle_workspace_diagnostic(Some(json!({
                "previousResultIds": [{"uri": uri, "value": document_result_id}]
            })))?
            .ok_or("workspace pull response missing")?;
        let item = workspace_report["items"]
            .get(0)
            .ok_or("workspace pull response must contain the document item")?;
        assert_eq!(
            item["kind"], "unchanged",
            "workspace pull must reuse the document transport's result ID: {item}"
        );
        assert_eq!(
            item["resultId"].as_str(),
            Some(document_result_id.as_str()),
            "unchanged report must echo the reused result ID"
        );
        Ok(())
    }

    /// A URI the client still holds a result ID for, but which is no longer
    /// in the open-document snapshot (closed/deleted), must get a full
    /// empty-items row so the client clears its stale diagnostics (#17332).
    /// A still-open unchanged document must keep its `unchanged` reuse.
    #[test]
    fn workspace_pull_emits_empty_full_row_for_closed_document()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let folder = temp.path().join("tombstone-project");
        std::fs::create_dir_all(&folder)?;
        std::fs::write(folder.join(".perl-lsp.toml"), "[perl]\nversion = \"5.20\"\n")?;
        let survivor_file = folder.join("survivor.pl");
        let closed_file = folder.join("closed.pl");
        let survivor_uri = url::Url::from_file_path(&survivor_file)
            .map_err(|()| "failed to build survivor URI")?
            .to_string();
        let closed_uri = url::Url::from_file_path(&closed_file)
            .map_err(|()| "failed to build closed URI")?
            .to_string();
        let folder_uri = url::Url::from_directory_path(&folder)
            .map_err(|()| "failed to build folder URI")?
            .to_string();
        let (server, _) = make_server_with_capture();
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(folder_uri)
                .with_path(folder.clone()),
        );
        server.load_and_apply_project_config();
        let source = "sub f ($x) { return $x; }\n";
        server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": survivor_uri, "languageId": "perl", "version": 1, "text": source}
        })))?;
        server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": closed_uri, "languageId": "perl", "version": 1, "text": source}
        })))?;

        // Emitted URIs use the server's canonical (normalized) key spelling.
        let survivor_key = server.normalize_uri_key(&survivor_uri);
        let closed_key = server.normalize_uri_key(&closed_uri);
        let first = server
            .handle_workspace_diagnostic(Some(json!({"previousResultIds": []})))?
            .ok_or("first workspace diagnostic response missing")?;
        let first_items = first["items"].as_array().ok_or("first items must be an array")?;
        let result_id_for = |uri: &str| -> Result<String, Box<dyn std::error::Error>> {
            first_items
                .iter()
                .find(|item| item["uri"].as_str() == Some(uri))
                .and_then(|item| item["resultId"].as_str())
                .map(str::to_string)
                .ok_or_else(|| {
                    format!("first pull must mint a result ID for {uri}: {first}").into()
                })
        };
        let survivor_id = result_id_for(&survivor_key)?;
        let closed_id = result_id_for(&closed_key)?;

        // Baseline: with nothing changed, both open documents reuse their IDs.
        let reuse = server
            .handle_workspace_diagnostic(Some(json!({
                "previousResultIds": [
                    {"uri": survivor_uri, "value": survivor_id},
                    {"uri": closed_uri, "value": closed_id}
                ]
            })))?
            .ok_or("reuse workspace diagnostic response missing")?;
        let reuse_items = reuse["items"].as_array().ok_or("reuse items must be an array")?;
        for (key, id) in [(&survivor_key, &survivor_id), (&closed_key, &closed_id)] {
            let row = reuse_items
                .iter()
                .find(|item| item["uri"].as_str() == Some(key.as_str()))
                .ok_or_else(|| format!("reuse pull must contain {key}: {reuse}"))?;
            assert_eq!(
                row["kind"], "unchanged",
                "unchanged open document must keep resultId reuse: {reuse}"
            );
            assert_eq!(row["resultId"].as_str(), Some(id.as_str()));
        }

        server.test_apply_did_close(&closed_uri)?;

        // The closed URI is listed twice: duplicates must not duplicate the row.
        let second = server
            .handle_workspace_diagnostic(Some(json!({
                "previousResultIds": [
                    {"uri": survivor_uri, "value": survivor_id},
                    {"uri": closed_uri, "value": closed_id},
                    {"uri": closed_uri, "value": closed_id}
                ]
            })))?
            .ok_or("second workspace diagnostic response missing")?;
        let items = second["items"].as_array().ok_or("second items must be an array")?;
        let rows_for = |uri: &str| {
            items.iter().filter(|item| item["uri"].as_str() == Some(uri)).collect::<Vec<_>>()
        };
        let survivor_rows = rows_for(&survivor_key);
        assert_eq!(survivor_rows.len(), 1, "survivor must appear once: {second}");
        // Closing a sibling may legitimately advance workspace facts and
        // re-mint the survivor's identity, so it may be `full` here; it must
        // never receive the empty tombstone while it is still open.
        assert!(
            survivor_rows[0]["kind"] == "unchanged"
                || survivor_rows[0]["items"].as_array().is_some_and(|diag| !diag.is_empty()),
            "still-open survivor must not be tombstoned: {second}"
        );
        let closed_rows = rows_for(&closed_key);
        assert_eq!(
            closed_rows.len(),
            1,
            "closed document must get exactly one tombstone row so stale diagnostics clear: {second}"
        );
        assert_eq!(
            closed_rows[0]["kind"], "full",
            "tombstone must be a full report, not unchanged: {second}"
        );
        assert_eq!(
            closed_rows[0]["items"].as_array().map(Vec::len),
            Some(0),
            "tombstone must carry empty items so the client clears the file: {second}"
        );
        Ok(())
    }

    /// A malformed `previousResultIds` entry (missing or non-string
    /// `value`) must not silently drop its URI: a closed document still
    /// needs its empty tombstone row, and a still-open document must fall
    /// back to a full report rather than `unchanged` (#17332).
    #[test]
    fn workspace_pull_tombstones_closed_document_with_malformed_previous_id()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let folder = temp.path().join("malformed-previous-id-project");
        std::fs::create_dir_all(&folder)?;
        std::fs::write(folder.join(".perl-lsp.toml"), "[perl]\nversion = \"5.20\"\n")?;
        let survivor_uri = url::Url::from_file_path(folder.join("survivor.pl"))
            .map_err(|()| "failed to build survivor URI")?
            .to_string();
        let closed_uri = url::Url::from_file_path(folder.join("closed.pl"))
            .map_err(|()| "failed to build closed URI")?
            .to_string();
        let folder_uri = url::Url::from_directory_path(&folder)
            .map_err(|()| "failed to build folder URI")?
            .to_string();
        let (server, _) = make_server_with_capture();
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(folder_uri)
                .with_path(folder.clone()),
        );
        server.load_and_apply_project_config();
        let source = "sub f ($x) { return $x; }\n";
        server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": survivor_uri, "languageId": "perl", "version": 1, "text": source}
        })))?;
        server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": closed_uri, "languageId": "perl", "version": 1, "text": source}
        })))?;
        server.test_apply_did_close(&closed_uri)?;

        let survivor_key = server.normalize_uri_key(&survivor_uri);
        let closed_key = server.normalize_uri_key(&closed_uri);
        let report = server
            .handle_workspace_diagnostic(Some(json!({
                "previousResultIds": [
                    {"uri": survivor_uri, "value": 42},
                    {"uri": closed_uri}
                ]
            })))?
            .ok_or("workspace diagnostic response missing")?;
        let items = report["items"].as_array().ok_or("items must be an array")?;
        let rows_for = |uri: &str| {
            items.iter().filter(|item| item["uri"].as_str() == Some(uri)).collect::<Vec<_>>()
        };

        let closed_rows = rows_for(&closed_key);
        assert_eq!(
            closed_rows.len(),
            1,
            "closed document with malformed previous ID must still be tombstoned: {report}"
        );
        assert_eq!(closed_rows[0]["kind"], "full");
        assert_eq!(closed_rows[0]["items"].as_array().map(Vec::len), Some(0));

        let survivor_rows = rows_for(&survivor_key);
        assert_eq!(survivor_rows.len(), 1, "survivor must appear once: {report}");
        assert_eq!(
            survivor_rows[0]["kind"], "full",
            "still-open document with malformed previous ID must not reuse it as unchanged: {report}"
        );
        assert!(
            survivor_rows[0]["items"].as_array().is_some_and(|diag| !diag.is_empty()),
            "still-open survivor must get its real diagnostics, not a tombstone: {report}"
        );
        Ok(())
    }

    #[test]
    fn workspace_folder_change_republishes_push_diagnostics_for_open_documents()
    -> Result<(), Box<dyn std::error::Error>> {
        // Legacy push clients keep stale PL900 rows after a folder reload
        // installs a new [perl].version unless the folder-change path
        // schedules push republish. The document starts outside every folder
        // and in a subdirectory without its own .perl-lsp.toml, so the first
        // publish cannot carry the fallback.
        let temp = tempfile::tempdir()?;
        let ws = temp.path().join("ws");
        let sub = ws.join("sub");
        std::fs::create_dir_all(&sub)?;
        let doc = sub.join("main.pl");
        let uri = url::Url::from_file_path(&doc)
            .map_err(|()| "failed to build document URI")?
            .to_string();
        let folder_uri = url::Url::from_directory_path(&ws)
            .map_err(|()| "failed to build folder URI")?
            .to_string();

        let (server, buffer) = make_server_with_capture();
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "use builtin 'inf'; builtin::inf();\n"
            }
        })))?;
        let before = capture_until(&buffer, |output| output.contains("publishDiagnostics"));
        assert!(
            !before.contains("requires Perl"),
            "pre-folder publish must not carry a project-version PL900: {before}"
        );

        std::fs::write(ws.join(".perl-lsp.toml"), "[perl]\nversion = \"5.20\"\n")?;
        server.handle_did_change_workspace_folders(Some(json!({
            "event": {
                "added": [{ "uri": folder_uri, "name": "ws" }],
                "removed": []
            }
        })))?;

        let after = capture_until(&buffer, |output| output.contains("requires Perl"));
        assert!(
            after.contains("PL900"),
            "folder change must republish push diagnostics with the new project fallback: {after}"
        );
        Ok(())
    }

    #[test]
    fn folder_mode_clears_retained_single_file_authority() -> Result<(), Box<dyn std::error::Error>>
    {
        // A registered folder is the per-folder configuration authority: once
        // folder mode begins, a config discovered from a document directory in
        // single-file mode must not leak into a folder that has no
        // .perl-lsp.toml of its own.
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("root");
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub)?;
        std::fs::write(sub.join(".perl-lsp.toml"), "[perl]\nversion = \"5.20\"\n")?;
        let doc = sub.join("main.pl");
        let uri = url::Url::from_file_path(&doc)
            .map_err(|()| "failed to build document URI")?
            .to_string();
        let folder_uri = url::Url::from_directory_path(&root)
            .map_err(|()| "failed to build folder URI")?
            .to_string();

        let (server, buffer) = make_server_with_capture();
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "use builtin 'inf'; builtin::inf();\n"
            }
        })))?;
        assert_eq!(
            project_version_for_doc(&server, &uri).as_deref(),
            Some("5.20"),
            "single-file discovery must apply before the folder change"
        );
        server.publish_diagnostics(&uri);
        let before = capture_until(&buffer, |output| output.contains("PL900"));
        assert!(
            before.contains("PL900"),
            "single-file fallback must reach publication before the folder change: {before}"
        );

        server.handle_did_change_workspace_folders(Some(json!({
            "event": {
                "added": [{ "uri": folder_uri, "name": "root" }],
                "removed": []
            }
        })))?;

        assert!(
            project_version_for_doc(&server, &uri).is_none(),
            "a registered folder without its own .perl-lsp.toml must not inherit \
             the retained single-file version"
        );
        Ok(())
    }

    #[test]
    fn concurrent_single_file_reload_and_workspace_pull_complete_without_lock_cycle()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let (uri, _) = install_single_file_project_config(&temp, "5.20")?;
        let server = StdArc::new(LspServer::new());
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "use builtin 'inf'; builtin::inf();\n"
            }
        })))?;

        let barrier = StdArc::new(std::sync::Barrier::new(3));
        let (reload_tx, reload_rx) = std::sync::mpsc::channel();
        let reload_server = StdArc::clone(&server);
        let reload_barrier = StdArc::clone(&barrier);
        std::thread::spawn(move || {
            reload_barrier.wait();
            reload_server.load_and_apply_project_config();
            let _ = reload_tx.send(());
        });

        let (diagnostic_tx, diagnostic_rx) = std::sync::mpsc::channel();
        let diagnostic_server = StdArc::clone(&server);
        let diagnostic_barrier = StdArc::clone(&barrier);
        std::thread::spawn(move || {
            diagnostic_barrier.wait();
            let _ = diagnostic_server
                .handle_workspace_diagnostic(Some(json!({"previousResultIds": []})));
            let _ = diagnostic_tx.send(());
        });

        barrier.wait();
        reload_rx.recv_timeout(Duration::from_secs(10))?;
        diagnostic_rx.recv_timeout(Duration::from_secs(10))?;
        Ok(())
    }

    #[test]
    fn production_source_version_authority_survives_recovery_and_ambiguity()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let (recovered_server, recovered_buffer) = make_server_with_capture();
        let (recovered_uri, _) = install_project_version_folder(&recovered_server, &temp, "5.40")?;
        recovered_server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": recovered_uri,
                "languageId": "perl",
                "version": 1,
                "text": "use v5.20; use builtin 'inf'; builtin::inf(); my $broken = (\n"
            }
        })))?;
        recovered_server.publish_diagnostics(&recovered_uri);
        drop(recovered_server);
        let recovered_output = String::from_utf8(recovered_buffer.lock().clone())?;
        assert!(
            !recovered_output.contains("target from project [perl].version"),
            "recovered source must not be treated as definitively absent and replaced by project fallback: {recovered_output}"
        );
        assert!(
            recovered_output.contains("PL001"),
            "the recovered parse must remain explicitly represented by parser diagnostics: {recovered_output}"
        );

        let (ambiguous_server, ambiguous_buffer) = make_server_with_capture();
        let (ambiguous_uri, _) = install_project_version_folder(&ambiguous_server, &temp, "5.20")?;
        ambiguous_server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": ambiguous_uri,
                "languageId": "perl",
                "version": 1,
                "text": "use v5.20; use v5.40; use builtin 'inf'; builtin::inf();\n"
            }
        })))?;
        ambiguous_server.publish_diagnostics(&ambiguous_uri);
        drop(ambiguous_server);
        let ambiguous_output = String::from_utf8(ambiguous_buffer.lock().clone())?;
        assert!(
            !ambiguous_output.contains("target from project [perl].version"),
            "ambiguous source declarations must not be replaced by project fallback: {ambiguous_output}"
        );
        assert!(
            !ambiguous_output.contains("requires Perl v5.36+"),
            "the highest source declaration must remain authoritative: {ambiguous_output}"
        );
        Ok(())
    }

    #[test]
    fn workspace_project_version_reload_invalidates_result_identity()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let folder = temp.path().join("reload-project");
        std::fs::create_dir_all(&folder)?;
        let config_path = folder.join(".perl-lsp.toml");
        std::fs::write(&config_path, "[perl]\nversion = \"5.20\"\n")?;
        let file = folder.join("main.pl");
        let uri = url::Url::from_file_path(&file)
            .map_err(|()| "failed to build reload file URI")?
            .to_string();
        let folder_uri = url::Url::from_directory_path(&folder)
            .map_err(|()| "failed to build reload folder URI")?
            .to_string();
        let server = make_server_with_capture().0;
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(folder_uri)
                .with_path(folder.clone()),
        );
        server.load_and_apply_project_config();
        server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": uri, "languageId": "perl", "version": 1, "text": "sub f ($x) { return $x; }\n"}
        })))?;

        let first = server
            .handle_workspace_diagnostic(Some(json!({"previousResultIds": []})))?
            .ok_or("first workspace diagnostic response missing")?;
        let first_item = first["items"]
            .as_array()
            .and_then(|items| items.first())
            .ok_or_else(|| format!("first report item missing: {first}"))?;
        let first_id =
            first_item["resultId"].as_str().ok_or("first result ID missing")?.to_string();

        std::fs::write(&config_path, "[perl]\nversion = \"5.40\"\n")?;
        server.load_and_apply_project_config();
        let second = server
            .handle_workspace_diagnostic(Some(json!({
                "previousResultIds": [{"uri": uri, "value": first_id}]
            })))?
            .ok_or("second workspace diagnostic response missing")?;
        let second_item = second["items"]
            .as_array()
            .and_then(|items| items.first())
            .ok_or("second report item missing")?;
        assert_eq!(second_item["kind"], "full", "config reload must not reuse the old report");
        assert_ne!(
            second_item["resultId"].as_str(),
            Some(first_id.as_str()),
            "project version changes must invalidate workspace report identity"
        );
        assert!(
            second_item.to_string().contains("PL900"),
            "5.40 project fallback must not enable lexical signature features: {second_item}"
        );
        Ok(())
    }

    /// #16598: the reported defect is that an unusable `[critic]` /
    /// `[formatting]` value reached only `tracing` (stderr), so an editor user
    /// saw the setting silently do nothing. This asserts the message reaches
    /// the LSP wire as a `window/showMessage` Warning naming the setting.
    #[test]
    fn unusable_critic_and_formatting_values_reach_the_editor_as_warnings()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let folder = temp.path().join("rejected-values");
        std::fs::create_dir_all(&folder)?;
        std::fs::write(
            folder.join(".perl-lsp.toml"),
            "[critic]\nengine = \"turbo\"\n\n[formatting]\nengine = \"perltide\"\n",
        )?;
        let (server, output) = make_server_with_capture();
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(
                url::Url::from_directory_path(&folder)
                    .map_err(|()| "failed to build rejected-values folder URI")?
                    .to_string(),
            )
            .with_path(folder.clone()),
        );

        server.load_and_apply_project_config();

        let warning_output = capture_until(&output, |output| {
            output.contains("critic.engine")
                && output.contains("formatting.engine")
                && output.contains("window/showMessage")
        });

        assert!(
            warning_output.contains("window/showMessage"),
            "a rejected .perl-lsp.toml value must reach the client, not only stderr: {warning_output}"
        );
        assert!(
            warning_output.contains("critic.engine"),
            "the unusable critic.engine must be named: {warning_output}"
        );
        assert!(
            warning_output.contains("turbo"),
            "the rejected value must be shown so the user can correct it: {warning_output}"
        );
        assert!(
            warning_output.contains("formatting.engine"),
            "the unusable formatting.engine must be named: {warning_output}"
        );
        assert!(
            warning_output.contains("perltide"),
            "the rejected formatting value must be shown: {warning_output}"
        );
        // The message is a Warning, not an Error: a bad value is recoverable by
        // editing the file.
        assert!(
            warning_output.contains("\"type\":2") || warning_output.contains("\"type\": 2"),
            "the warning must be LSP Warning level: {warning_output}"
        );
        Ok(())
    }

    /// Guard (not a regression test for #16598: it held before this change):
    /// the rejected value is never applied, so the engine stays at what the
    /// server would use without the file.
    #[test]
    fn an_unusable_setting_value_leaves_the_prior_accepted_value_in_force()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let folder = temp.path().join("retained-value");
        std::fs::create_dir_all(&folder)?;
        std::fs::write(folder.join(".perl-lsp.toml"), "[formatting]\nengine = \"perltide\"\n")?;
        let (server, _output) = make_server_with_capture();
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(
                url::Url::from_directory_path(&folder)
                    .map_err(|()| "failed to build retained-value folder URI")?
                    .to_string(),
            )
            .with_path(folder.clone()),
        );
        let prior = server.config.lock().formatting_engine;

        server.load_and_apply_project_config();

        let after = server.config.lock().formatting_engine;
        assert_eq!(
            after, prior,
            "an unusable .perl-lsp.toml value must not change the accepted setting"
        );
        Ok(())
    }

    /// Re-reading the same config on every `didOpen` must not re-pop the same
    /// warning: the folder load runs again, and the user is warned once.
    #[test]
    fn a_repeated_config_load_does_not_repeat_the_same_setting_warning()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let folder = temp.path().join("repeat-warning");
        std::fs::create_dir_all(&folder)?;
        std::fs::write(folder.join(".perl-lsp.toml"), "[critic]\nengine = \"turbo\"\n")?;
        let (server, output) = make_server_with_capture();
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(
                url::Url::from_directory_path(&folder)
                    .map_err(|()| "failed to build repeat-warning folder URI")?
                    .to_string(),
            )
            .with_path(folder.clone()),
        );

        server.load_and_apply_project_config();
        let first = capture_until(&output, |output| {
            output.contains("critic.engine") && output.contains("window/showMessage")
        });
        let first_count = first.matches("critic.engine = turbo").count();
        assert!(first_count > 0, "the first load must warn: {first}");

        // Second load of the identical file: the persisted condition is the
        // same, so the client must not be asked to dismiss it again (#16548).
        // The predicate never holds, so this waits out the capture window and
        // returns everything written, including any late duplicate.
        server.load_and_apply_project_config();
        let second = capture_until(&output, |output| {
            output.matches("critic.engine = turbo").count() > first_count
        });
        assert_eq!(
            second.matches("critic.engine = turbo").count(),
            first_count,
            "an unchanged rejected value must warn once per session, not once per load: {second}"
        );
        Ok(())
    }

    /// Single-file mode (no workspace folders) applies the file through its
    /// own path, which the folder-backed tests above never reach.
    #[test]
    fn single_file_mode_shows_an_unusable_setting_value_to_the_editor()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let folder = temp.path().join("single-file-rejected");
        std::fs::create_dir_all(&folder)?;
        std::fs::write(folder.join(".perl-lsp.toml"), "[formatting]\nengine = \"perltide\"\n")?;
        let file = folder.join("main.pl");
        let uri =
            url::Url::from_file_path(&file).map_err(|()| "failed to build single-file URI")?;
        let (server, output) = make_server_with_capture();
        assert!(server.workspace_folders.lock().is_empty(), "fixture must be single-file mode");

        server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": uri.as_str(), "languageId": "perl", "version": 1, "text": "1;\n"}
        })))?;

        let warning_output = capture_until(&output, |output| {
            output.contains("formatting.engine") && output.contains("window/showMessage")
        });
        assert!(
            warning_output.contains("window/showMessage")
                && warning_output.contains("formatting.engine = perltide")
                && warning_output.contains("single-file project"),
            "the single-file load path must show the rejected value: {warning_output}"
        );
        Ok(())
    }

    /// In a multi-root workspace the popup must name the folder whose file
    /// carries the bad value, not every folder that has a config.
    #[test]
    fn multi_root_warning_names_only_the_folder_with_the_bad_value()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let clean = temp.path().join("clean-root");
        let broken = temp.path().join("broken-root");
        std::fs::create_dir_all(&clean)?;
        std::fs::create_dir_all(&broken)?;
        std::fs::write(clean.join(".perl-lsp.toml"), "[features]\ninlay_hints = true\n")?;
        std::fs::write(broken.join(".perl-lsp.toml"), "[critic]\nengine = \"turbo\"\n")?;
        let (server, output) = make_server_with_capture();
        for folder in [&clean, &broken] {
            server.workspace_folders.lock().push(
                crate::runtime::workspace_folder::WorkspaceFolderState::new(
                    url::Url::from_directory_path(folder)
                        .map_err(|()| "failed to build multi-root folder URI")?
                        .to_string(),
                )
                .with_path(folder.clone()),
            );
        }

        server.load_and_apply_project_config();

        let warning_output = capture_until(&output, |output| {
            output.contains("critic.engine") && output.contains("window/showMessage")
        });
        let line = warning_output
            .split("Content-Length")
            .find(|frame| frame.contains("critic.engine = turbo"))
            .ok_or_else(|| format!("no rejected-value warning: {warning_output}"))?;
        assert!(line.contains("broken-root"), "must name the folder to edit: {line}");
        assert!(!line.contains("clean-root"), "must not blame the clean folder: {line}");
        assert!(
            line.contains("no [critic] or critic-related"),
            "a critic rejection must say the whole critic section was dropped: {line}"
        );
        Ok(())
    }

    #[test]
    fn workspace_reload_drops_malformed_and_absent_project_versions()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let folder = temp.path().join("lifecycle-project");
        std::fs::create_dir_all(&folder)?;
        let config_path = folder.join(".perl-lsp.toml");
        std::fs::write(&config_path, "[perl]\nversion = \"5.20\"\n")?;
        let file = folder.join("main.pl");
        let uri = url::Url::from_file_path(&file)
            .map_err(|()| "failed to build lifecycle file URI")?
            .to_string();
        let folder_uri = url::Url::from_directory_path(&folder)
            .map_err(|()| "failed to build lifecycle folder URI")?
            .to_string();
        let (server, output) = make_server_with_capture();
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(folder_uri)
                .with_path(folder.clone()),
        );
        server.load_and_apply_project_config();
        let initial_config_generation = server
            .workspace_folders
            .lock()
            .first()
            .ok_or("folder state missing after initial config load")?
            .project_config_generation;
        server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": uri, "languageId": "perl", "version": 1, "text": "sub f ($x) { return $x; }\n"}
        })))?;
        let initial = server
            .handle_workspace_diagnostic(Some(json!({"previousResultIds": []})))?
            .ok_or("initial lifecycle report missing")?;
        let initial_item = initial["items"]
            .as_array()
            .and_then(|items| items.first())
            .ok_or("initial lifecycle item missing")?;
        let initial_id = initial_item["resultId"]
            .as_str()
            .ok_or("initial lifecycle result ID missing")?
            .to_string();
        assert!(initial_item.to_string().contains("PL900"));

        std::fs::write(&config_path, "[perl]\nversion = \"5.20.1\"\n")?;
        server.load_and_apply_project_config();
        assert_eq!(
            server
                .workspace_folders
                .lock()
                .first()
                .ok_or("folder state missing after malformed config")?
                .project_config_generation,
            initial_config_generation + 1,
            "malformed config must advance the folder-local report generation"
        );
        let warning_output = capture_until(&output, |output| {
            output.contains("invalid [perl].version")
                && output.contains("expected a major.minor target")
        });
        assert!(
            warning_output.contains("invalid [perl].version")
                && warning_output.contains("expected a major.minor target"),
            "invalid project versions must produce an actionable warning: {warning_output}"
        );
        let malformed = server
            .handle_workspace_diagnostic(Some(json!({
                "previousResultIds": [{"uri": uri, "value": initial_id}]
            })))?
            .ok_or("malformed lifecycle report missing")?;
        let malformed_item = malformed["items"]
            .as_array()
            .and_then(|items| items.first())
            .ok_or("malformed lifecycle item missing")?;
        assert_eq!(malformed_item["kind"], "full");
        let malformed_text = malformed_item.to_string();
        assert_eq!(
            malformed_text.matches("Invalid project [perl].version").count(),
            1,
            "malformed project configuration must remain actionable: {malformed_text}"
        );
        assert!(
            !malformed_text.contains("requires Perl"),
            "malformed project configuration must not become a fallback PL900 target: {malformed_text}"
        );

        let malformed_id = malformed_item["resultId"]
            .as_str()
            .ok_or("malformed lifecycle result ID missing")?
            .to_string();
        std::fs::remove_file(&config_path)?;
        server.load_and_apply_project_config();
        let absent = server
            .handle_workspace_diagnostic(Some(json!({
                "previousResultIds": [{"uri": uri, "value": malformed_id}]
            })))?
            .ok_or("absent lifecycle report missing")?;
        let absent_item = absent["items"]
            .as_array()
            .and_then(|items| items.first())
            .ok_or("absent lifecycle item missing")?;
        // #16611: with the project version absent, a signed sub carries no
        // declared-version fallback, so the versionless PL900 warning is
        // the intended report (not the pre-#18270 silence).
        let absent_text = absent_item.to_string();
        assert!(
            absent_text.contains("PL900"),
            "absent project version must keep the versionless PL900 warning: {absent_text}"
        );
        assert!(
            absent_text.contains("no Perl version declared"),
            "absent project version must use the versionless PL900 message: {absent_text}"
        );
        Ok(())
    }

    /// Reloading one folder's `[perl].version` must not retarget a sibling
    /// folder's PL900 fallback or invalidate its cached workspace report.
    ///
    /// Folder matching uses filesystem-path prefix, so both folders are built
    /// from `resolved_temp_root`. A tempfile 8.3 / symlink spelling mismatch
    /// fails the binding oracle rather than looking like an isolation leak
    /// (#14862, #14854).
    #[test]
    fn workspace_reload_preserves_per_folder_project_version_isolation()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = resolved_temp_root(&temp)?;
        let first_folder = root.join("first-project");
        let second_folder = root.join("second-project");
        std::fs::create_dir_all(&first_folder)?;
        std::fs::create_dir_all(&second_folder)?;
        std::fs::write(first_folder.join(".perl-lsp.toml"), "[perl]\nversion = \"5.20\"\n")?;
        std::fs::write(second_folder.join(".perl-lsp.toml"), "[perl]\nversion = \"5.20\"\n")?;

        let first_file = first_folder.join("main.pl");
        let second_file = second_folder.join("main.pl");
        let first_uri = url::Url::from_file_path(&first_file)
            .map_err(|()| "failed to build first file URI")?
            .to_string();
        let second_uri = url::Url::from_file_path(&second_file)
            .map_err(|()| "failed to build second file URI")?
            .to_string();
        let first_folder_uri = url::Url::from_directory_path(&first_folder)
            .map_err(|()| "failed to build first folder URI")?
            .to_string();
        let second_folder_uri = url::Url::from_directory_path(&second_folder)
            .map_err(|()| "failed to build second folder URI")?
            .to_string();
        let server = make_server_with_capture().0;
        server.workspace_folders.lock().extend([
            crate::runtime::workspace_folder::WorkspaceFolderState::new(first_folder_uri.clone())
                .with_path(first_folder.clone()),
            crate::runtime::workspace_folder::WorkspaceFolderState::new(second_folder_uri.clone())
                .with_path(second_folder.clone()),
        ]);
        server.load_and_apply_project_config();
        let source = "use builtin 'inf'; builtin::inf();\n";
        let (first_config_generation, second_config_generation) = {
            let folders = server.workspace_folders.lock();
            let first = folders
                .iter()
                .find(|folder| folder.uri == first_folder_uri)
                .ok_or("first folder state missing")?
                .project_config_generation;
            let second = folders
                .iter()
                .find(|folder| folder.uri == second_folder_uri)
                .ok_or("second folder state missing")?
                .project_config_generation;
            (first, second)
        };
        let first_uri_key = server.normalize_uri_key(&first_uri);
        let second_uri_key = server.normalize_uri_key(&second_uri);
        for uri in [&first_uri, &second_uri] {
            server.test_handle_did_open(Some(json!({
                "textDocument": {"uri": uri, "languageId": "perl", "version": 1, "text": source}
            })))?;
        }
        assert_eq!(
            bound_folder_project_version(&server, &first_uri, &first_folder)?,
            Some("5.20".to_string()),
            "first folder must start on the 5.20 project target"
        );
        assert_eq!(
            bound_folder_project_version(&server, &second_uri, &second_folder)?,
            Some("5.20".to_string()),
            "second folder must start on the 5.20 project target"
        );

        let first_report = server
            .handle_workspace_diagnostic(Some(json!({"previousResultIds": []})))?
            .ok_or("initial workspace diagnostic response missing")?;
        let first_items = first_report["items"].as_array().ok_or("initial report items missing")?;
        let first_item = first_items
            .iter()
            .find(|item| item["uri"].as_str() == Some(first_uri_key.as_str()))
            .ok_or_else(|| format!("first folder report missing: {first_report}"))?;
        let second_item = first_items
            .iter()
            .find(|item| item["uri"].as_str() == Some(second_uri_key.as_str()))
            .ok_or("second folder report missing")?;
        let first_id = first_item["resultId"].as_str().ok_or("first folder result ID missing")?;
        let second_id =
            second_item["resultId"].as_str().ok_or("second folder result ID missing")?;
        assert!(first_item.to_string().contains("PL900"));
        assert!(second_item.to_string().contains("PL900"));

        std::fs::write(first_folder.join(".perl-lsp.toml"), "[perl]\nversion = \"5.40\"\n")?;
        server.load_and_apply_project_config();
        let (reloaded_first_config_generation, reloaded_second_config_generation) = {
            let folders = server.workspace_folders.lock();
            let first = folders
                .iter()
                .find(|folder| folder.uri == first_folder_uri)
                .ok_or("reloaded first folder state missing")?
                .project_config_generation;
            let second = folders
                .iter()
                .find(|folder| folder.uri == second_folder_uri)
                .ok_or("reloaded second folder state missing")?
                .project_config_generation;
            (first, second)
        };
        assert_eq!(reloaded_first_config_generation, first_config_generation + 1);
        assert_eq!(reloaded_second_config_generation, second_config_generation);
        assert_eq!(
            bound_folder_project_version(&server, &first_uri, &first_folder)?,
            Some("5.40".to_string()),
            "first folder must accept the reloaded 5.40 target"
        );
        assert_eq!(
            bound_folder_project_version(&server, &second_uri, &second_folder)?,
            Some("5.20".to_string()),
            "second folder must keep its 5.20 target after a sibling reload"
        );
        let reloaded = server
            .handle_workspace_diagnostic(Some(json!({
                "previousResultIds": [
                    {"uri": first_uri, "value": first_id},
                    {"uri": second_uri, "value": second_id}
                ]
            })))?
            .ok_or("reloaded workspace diagnostic response missing")?;
        let reloaded_items = reloaded["items"].as_array().ok_or("reloaded report items missing")?;
        let reloaded_first = reloaded_items
            .iter()
            .find(|item| item["uri"].as_str() == Some(first_uri_key.as_str()))
            .ok_or("reloaded first report missing")?;
        let reloaded_second = reloaded_items
            .iter()
            .find(|item| item["uri"].as_str() == Some(second_uri_key.as_str()))
            .ok_or("reloaded second report missing")?;
        assert_eq!(reloaded_first["kind"], "full");
        assert!(!reloaded_first.to_string().contains("PL900"));
        assert_eq!(
            reloaded_second["kind"], "unchanged",
            "an unchanged folder configuration must keep the client's cached report valid: {reloaded_second}"
        );
        assert_ne!(reloaded_first["resultId"].as_str(), Some(first_id));
        assert_eq!(reloaded_second["resultId"].as_str(), Some(second_id));

        let recomputed = server
            .handle_workspace_diagnostic(Some(json!({"previousResultIds": []})))?
            .ok_or("recomputed workspace diagnostic response missing")?;
        let recomputed_items =
            recomputed["items"].as_array().ok_or("recomputed report items missing")?;
        let recomputed_first = recomputed_items
            .iter()
            .find(|item| item["uri"].as_str() == Some(first_uri_key.as_str()))
            .ok_or("recomputed first report missing")?;
        let recomputed_second = recomputed_items
            .iter()
            .find(|item| item["uri"].as_str() == Some(second_uri_key.as_str()))
            .ok_or("recomputed second report missing")?;
        assert!(
            !recomputed_first.to_string().contains("PL900"),
            "recomputed first folder must retain its 5.40 target: {recomputed_first}"
        );
        assert!(
            recomputed_second.to_string().contains("PL900"),
            "recomputed second folder must retain its 5.20 target: {recomputed_second}"
        );
        Ok(())
    }

    #[test]
    fn workspace_diagnostics_drops_in_flight_reload_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let (server, _) = make_server_with_capture();
        let (uri, _) = install_project_version_folder(&server, &temp, "5.20")?;
        server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": uri, "languageId": "perl", "version": 1, "text": "sub f ($x) { return $x; }\n"}
        })))?;

        let workspace_generation = std::sync::Arc::clone(&server.workspace_identity_generation);
        *server.diagnostic_after_snapshot_hook.lock() = Some(Box::new(move || {
            workspace_generation.fetch_add(1, Ordering::SeqCst);
        }));
        let report = server
            .handle_workspace_diagnostic(Some(json!({"previousResultIds": []})))?
            .ok_or("in-flight reload workspace response missing")?;
        assert_eq!(
            report["items"].as_array().map(Vec::len),
            Some(0),
            "a reload during the snapshot must discard the stale PL900 report"
        );
        Ok(())
    }

    #[test]
    fn workspace_diagnostics_drops_only_the_folder_with_in_flight_config_reload()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let first_folder = temp.path().join("first-project");
        let second_folder = temp.path().join("second-project");
        std::fs::create_dir_all(&first_folder)?;
        std::fs::create_dir_all(&second_folder)?;
        for folder in [&first_folder, &second_folder] {
            std::fs::write(folder.join(".perl-lsp.toml"), "[perl]\nversion = \"5.20\"\n")?;
        }
        let first_file = first_folder.join("main.pl");
        let second_file = second_folder.join("main.pl");
        let first_uri = url::Url::from_file_path(&first_file)
            .map_err(|()| "failed to build first file URI")?
            .to_string();
        let second_uri = url::Url::from_file_path(&second_file)
            .map_err(|()| "failed to build second file URI")?
            .to_string();
        let first_folder_uri = url::Url::from_directory_path(&first_folder)
            .map_err(|()| "failed to build first folder URI")?
            .to_string();
        let second_folder_uri = url::Url::from_directory_path(&second_folder)
            .map_err(|()| "failed to build second folder URI")?
            .to_string();
        let (server, _) = make_server_with_capture();
        let first_folder_path = first_folder.clone();
        server.workspace_folders.lock().extend([
            crate::runtime::workspace_folder::WorkspaceFolderState::new(first_folder_uri)
                .with_path(first_folder),
            crate::runtime::workspace_folder::WorkspaceFolderState::new(second_folder_uri)
                .with_path(second_folder),
        ]);
        server.load_and_apply_project_config();
        for uri in [&first_uri, &second_uri] {
            server.test_handle_did_open(Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": "sub f ($x) { return $x; }\n"
                }
            })))?;
        }

        let folders = std::sync::Arc::clone(&server.workspace_folders);
        *server.diagnostic_after_snapshot_hook.lock() = Some(Box::new(move || {
            if let Some(folder) = folders
                .lock()
                .iter_mut()
                .find(|folder| folder.path.as_ref() == Some(&first_folder_path))
            {
                folder.project_config_generation =
                    folder.project_config_generation.saturating_add(1);
            }
        }));
        let first_uri_key = server.normalize_uri_key(&first_uri);
        let second_uri_key = server.normalize_uri_key(&second_uri);
        let report = server
            .handle_workspace_diagnostic(Some(json!({"previousResultIds": []})))?
            .ok_or("in-flight per-folder reload response missing")?;
        let items = report["items"].as_array().ok_or("workspace items missing")?;
        assert!(
            items.iter().all(|item| item["uri"].as_str() != Some(first_uri_key.as_str())),
            "changed folder must be dropped from mixed-generation response: {report}"
        );
        assert!(
            items.iter().any(|item| item["uri"].as_str() == Some(second_uri_key.as_str())),
            "unrelated folder must remain current: {report}"
        );
        Ok(())
    }

    /// Positive case: when no concurrent change arrives during diagnostic computation,
    /// `publish_diagnostics` MUST send a `textDocument/publishDiagnostics` notification.
    #[test]
    fn stable_generation_publishes_diagnostics() {
        let (server, buf) = make_server_with_capture();
        let uri = "file:///stable_gen_test.pl";
        server
            .test_handle_did_open(Some(json!({
                "textDocument": {"uri": uri, "languageId": "perl", "version": 1, "text": "my $x = 1;\n"}
            })))
            .unwrap();

        // No concurrent change: generation is stable throughout, publish must fire.
        server.publish_diagnostics(uri);
        drop(server);
        std::thread::sleep(Duration::from_millis(50)); // flush outbound writer

        let bytes = buf.lock().clone();
        let text = String::from_utf8(bytes).unwrap_or_default();
        assert!(
            text.contains("publishDiagnostics"),
            "stable generation must produce a publishDiagnostics notification; got: {text:?}"
        );
    }

    /// #7286: the push route must actually *consume* the generation-owned
    /// facts, not merely obtain them.
    ///
    /// This closes the one bypass every other oracle in this claim is blind to.
    /// A route that calls `parsed.diagnostic_analysis()` and then hands the
    /// provider `None` warms the snapshot's cell (so the construction counter
    /// still reads 1) and returns byte-identical diagnostics (so the
    /// equivalence fixtures still pass) while the provider quietly builds a
    /// throwaway analysis of its own. The shared fact cells are the only thing
    /// that can tell the difference: they stay cold unless the supplied
    /// analysis is what the provider read.
    ///
    /// Verified by mutation: replacing every provider analysis argument with
    /// `None` fails this test on the pragma assertion while
    /// `push_then_pull_builds_diagnostic_analysis_exactly_once` stays green.
    ///
    /// Asserting on a well-formed document, where `DiagnosticsProvider` runs
    /// its whole pragma/scope/symbol block, so all three facts must be warm.
    #[test]
    fn push_consumes_the_generation_owned_facts_not_just_the_cell()
    -> Result<(), Box<dyn std::error::Error>> {
        let (server, buf) = make_server_with_capture();
        let uri = "file:///push_consumes_shared_facts.pl";
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "use strict;\nsub f { my $unused = 1; print $undeclared; }\n"
            }
        })))?;
        std::thread::sleep(Duration::from_millis(50));
        buf.lock().clear();

        let committed_before_push =
            server.test_last_committed_push_diagnostic(&server.normalize_uri_key(uri));
        server.publish_diagnostics(uri);
        std::thread::sleep(Duration::from_millis(50));
        // Positive control: the push under test really committed, so a skipped
        // push cannot pass this by leaving the cells untouched.
        assert_push_committed(&server, uri, committed_before_push)?;

        let analysis = {
            let documents = server.documents.lock();
            let doc = documents.get(uri).ok_or("missing open document")?;
            let snapshot =
                doc.current_parsed().ok_or("document must have a current parse snapshot")?;
            snapshot.diagnostic_analysis().ok_or("well-formed snapshot must offer an analysis")?
        };

        assert!(
            analysis.pragma_map_materialized(),
            "the push must have read this generation's pragma timeline; a cold cell means the \
             route obtained the analysis and then passed None, letting the provider rebuild"
        );
        assert!(
            analysis.scope_issues_materialized(),
            "the push must have read this generation's scope issues rather than rebuilding them"
        );
        assert!(
            analysis.symbol_table_materialized(),
            "a well-formed document runs the provider's symbol-consuming lints, so the shared \
             symbol table must be the one they read"
        );

        Ok(())
    }

    /// #7286 hard contract: one accepted document generation has AT MOST ONE
    /// `DocumentDiagnosticAnalysis` construction, however many final
    /// diagnostic evaluations run against it. A push publish followed by a
    /// pull request for the same (unchanged) generation must build the
    /// analysis exactly once -- proven directly via the snapshot's own
    /// build-count counter, not merely by comparing output.
    #[test]
    fn push_then_pull_builds_diagnostic_analysis_exactly_once()
    -> Result<(), Box<dyn std::error::Error>> {
        let (server, buf) = make_server_with_capture();
        let uri = "file:///push_pull_analysis_once.pl";
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "sub f { my $unused = 1; print $undeclared; }\n"
            }
        })))?;
        std::thread::sleep(Duration::from_millis(50));
        buf.lock().clear();

        let build_count = |server: &LspServer| -> Result<usize, Box<dyn std::error::Error>> {
            let documents = server.documents.lock();
            let doc = documents.get(uri).ok_or("missing open document")?;
            let snapshot =
                doc.current_parsed().ok_or("document must have a current parse snapshot")?;
            Ok(snapshot.diagnostic_analysis_build_count())
        };

        // Push cycle: production's server-initiated publish.
        let committed_before_push =
            server.test_last_committed_push_diagnostic(&server.normalize_uri_key(uri));
        server.publish_diagnostics(uri);
        std::thread::sleep(Duration::from_millis(50));

        // `after_push == 1` below does not on its own prove this push ran:
        // `didOpen` publishes too, so the cell is already warm at 1 before
        // `publish_diagnostics` is called, and a write-once cell reads 1 either
        // way. Require the commit itself, whose ledger sequence advances on
        // every commit -- including one whose byte-identical frame #18774
        // suppresses on the wire.
        assert_push_committed(&server, uri, committed_before_push)?;

        let after_push = build_count(&server)?;
        assert_eq!(
            after_push, 1,
            "the push route must build this generation's analysis through the snapshot's \
             shared cell exactly once; got {after_push}"
        );

        // Pull request for the SAME accepted generation, no edit in between.
        server.test_handle_document_diagnostic(Some(json!({
            "textDocument": {"uri": uri}
        })))?;

        let after_pull = build_count(&server)?;
        assert_eq!(
            after_pull, 1,
            "one accepted generation must have at most one DocumentDiagnosticAnalysis \
             construction, however many diagnostic evaluations (here: push then pull) ran \
             against it; got {after_pull}"
        );

        // Discrimination guard: `after_pull == 1` on its own is also what a pull
        // that bypassed the snapshot entirely would produce -- it would parse its
        // own AST, build a throwaway analysis inside the provider, and leave this
        // counter at the 1 the push already put there. Ordering the pull second
        // and asserting the cell was *already* materialized before it ran does
        // not close that gap either. So additionally require that a pull on a
        // generation whose cell is still cold materializes it: that can only
        // happen through the snapshot-reuse path. Without this, disabling the
        // reuse gate in `collect_diagnostics_for_text_with_context` leaves this
        // test green (verified by mutation).
        //
        // A pull-only client is the realistic way to get a cold cell: `didOpen`
        // otherwise publishes, which warms it before any pull runs.
        server.client_supports_pull_diags.store(true, Ordering::Relaxed);
        let uri_pull_first = "file:///pull_first_analysis_once.pl";
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri_pull_first,
                "languageId": "perl",
                "version": 1,
                "text": "sub g { my $other_unused = 1; print $other_undeclared; }\n"
            }
        })))?;
        std::thread::sleep(Duration::from_millis(50));

        let cold = {
            let documents = server.documents.lock();
            let doc = documents.get(uri_pull_first).ok_or("missing pull-first document")?;
            let snapshot =
                doc.current_parsed().ok_or("pull-first document must have a snapshot")?;
            snapshot.diagnostic_analysis_build_count()
        };
        assert_eq!(cold, 0, "fixture invariant: the cell must be cold before the pull; got {cold}");

        server.test_handle_document_diagnostic(Some(json!({
            "textDocument": {"uri": uri_pull_first}
        })))?;

        let after_cold_pull = {
            let documents = server.documents.lock();
            let doc = documents.get(uri_pull_first).ok_or("missing pull-first document")?;
            let snapshot =
                doc.current_parsed().ok_or("pull-first document must have a snapshot")?;
            snapshot.diagnostic_analysis_build_count()
        };
        assert_eq!(
            after_cold_pull, 1,
            "a pull on a cold generation must build the analysis through the snapshot's \
             shared cell -- proving the pull route consumes the generation-owned analysis \
             rather than reparsing and building its own; got {after_cold_pull}"
        );

        Ok(())
    }

    /// Push-coverage guard for the critic-reuse tests below.
    ///
    /// Those tests assert a rebuild count of *zero*, which is exactly what a
    /// push that never ran would also produce: a `sleep` after
    /// `publish_diagnostics` is not proof the publish happened, so a skipped
    /// or raced push would leave them green while proving nothing about the
    /// push route -- only about the pull that follows.
    ///
    /// The *committed* ledger is the instrument that can tell the difference.
    /// Its per-URI sequence advances on every commit -- including a commit
    /// whose outbound frame was suppressed by #18774's identical-content law
    /// -- and it does not advance at all when no commit happened.
    ///
    /// The outbound frame used to serve this role and no longer can.
    /// `publishDiagnostics` is replace-mode, so a publication whose
    /// diagnostics are byte-identical to the last committed one carries no
    /// new client-visible information and is deliberately not sent. A
    /// frame-observing guard therefore cannot distinguish "the push ran and
    /// published" from "the push ran, committed, and was suppressed" -- two
    /// states the identical-content law made indistinguishable on the wire --
    /// and it never could distinguish "the push never ran". The committed
    /// ledger distinguishes all three, and it names the generation the push
    /// committed against.
    ///
    /// The snapshot's `diagnostic_analysis_build_count` still cannot
    /// substitute here -- `didOpen` publishes too, so it has already warmed
    /// that cell to 1 before the push runs, and the counter reads 1 whether or
    /// not the push happened.
    ///
    /// `before` is the ledger record observed immediately before the push
    /// under test.
    fn assert_push_committed(
        server: &LspServer,
        uri: &str,
        before: Option<(u32, u64)>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let key = server.normalize_uri_key(uri);
        let after = server.test_last_committed_push_diagnostic(&key).ok_or_else(|| {
            format!("the push under test must have committed diagnostics for {uri}")
        })?;
        let before_sequence = before.map(|record| record.1).unwrap_or(0);
        assert!(
            after.1 > before_sequence,
            "the push under test must have committed diagnostics for {uri}; the committed \
             sequence did not advance (before={before:?} after={after:?}), so the rebuild \
             count asserted below measures only the pull route"
        );
        Ok(())
    }

    /// #7286 whole-evaluation contract: the native critic composition step is a
    /// *separate* evaluation stage from the core provider, and
    /// `NativeCriticRegistry::check_unfiltered` rebuilds both
    /// `PragmaTracker::build` and `ScopeAnalyzer::analyze` for itself whenever
    /// its caller does not supply them. Native is the default engine, so a
    /// version of this change that
    /// migrated only the core provider would leave the shared analysis bypassed
    /// on essentially every real evaluation while
    /// `diagnostic_analysis_build_count` still read 1 — the cell counter cannot
    /// see this stage at all.
    ///
    /// This asserts the thing that counter cannot: across a push and a pull over
    /// one accepted generation, the critic registry rebuilds the scope/pragma
    /// passes *zero* times, because both routes hand it the generation-owned
    /// analysis.
    ///
    /// The counter is thread-local (a process-global one is unusable under the
    /// package's contracted `--test-threads=2` form — a concurrent test's own
    /// diagnostic evaluation would increment it between this test's reset and
    /// its read). That makes a bare zero insufficient on its own: a zero would
    /// also be what you'd see if the instrument were dead, or if critic
    /// composition had moved off this thread. So this test additionally proves
    /// the counter is live on its own thread by driving a rebuild deliberately
    /// and requiring it to register.
    ///
    /// Instrument liveness is still not the same claim as *this evaluation
    /// composed*. Zero rebuilds is also what a route that never reaches native
    /// composition at all would report — a non-native engine, a configuration
    /// that disables the stage, or a caller that simply stopped invoking it —
    /// and a liveness guard driving its own registry says nothing about the
    /// production route under test. So each route is additionally required to
    /// increment the reuse counter, which only the branch that consumes
    /// caller-supplied facts touches. Read per route rather than in total, so a
    /// push that composed cannot stand in for a pull that did not.
    #[test]
    fn native_critic_reuses_generation_analysis_across_push_and_pull()
    -> Result<(), Box<dyn std::error::Error>> {
        use perl_lsp_rs_core::tooling::perl_critic::{
            native_critic_scope_rebuild_count, native_critic_scope_reuse_count,
            reset_native_critic_scope_rebuild_count, reset_native_critic_scope_reuse_count,
        };

        let (server, buf) = make_server_with_capture();
        let uri = "file:///critic_analysis_reuse.pl";
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "sub f { my $unused = 1; print $undeclared; }\n"
            }
        })))?;
        std::thread::sleep(Duration::from_millis(50));
        buf.lock().clear();

        // Reset only after didOpen's own publish has settled, so the counters
        // measure exactly the push and pull below.
        reset_native_critic_scope_rebuild_count();
        reset_native_critic_scope_reuse_count();

        let committed_before_push =
            server.test_last_committed_push_diagnostic(&server.normalize_uri_key(uri));
        server.publish_diagnostics(uri);
        std::thread::sleep(Duration::from_millis(50));
        assert_push_committed(&server, uri, committed_before_push)?;

        // Read the push's contribution before the pull runs: a total taken at
        // the end cannot tell a pull that composed from a pull that skipped the
        // stage while the push carried the count.
        let push_rebuilds = native_critic_scope_rebuild_count();
        let push_reuses = native_critic_scope_reuse_count();
        assert_eq!(
            push_rebuilds, 0,
            "the push route must consume the generation-owned document analysis; a non-zero \
             count means native composition re-walked the AST to rebuild pragma/scope facts \
             this generation already owns (got {push_rebuilds})"
        );
        assert!(
            push_reuses > 0,
            "the push route must actually reach native critic composition, and reach it with \
             this generation's facts: the zero rebuilds asserted above is equally what a push \
             that never composed at all would report (got {push_reuses} reuses)"
        );

        server.test_handle_document_diagnostic(Some(json!({
            "textDocument": {"uri": uri}
        })))?;

        let rebuilds = native_critic_scope_rebuild_count();
        assert_eq!(
            rebuilds, 0,
            "native critic composition must consume the generation-owned document analysis on \
             both the push and pull routes; a non-zero count means it re-walked the AST to \
             rebuild pragma/scope facts this generation already owns (got {rebuilds})"
        );
        let reuses = native_critic_scope_reuse_count();
        assert!(
            reuses > push_reuses,
            "the pull route must reach native composition with this generation's facts too; an \
             unchanged reuse count means the pull's zero rebuilds only says the stage did not \
             run (push {push_reuses}, after pull {reuses})"
        );

        // Liveness guard: prove the zero above is a real measurement on this
        // thread and not a dead instrument. Running the registry with a context
        // that carries no pre-computed facts must take the rebuild branch, on
        // this thread, and register. Without this, deleting the counter's
        // increment would leave the assertion above green.
        {
            use perl_lsp_rs_core::tooling::perl_critic::{
                CriticConfig, CriticContext, NativeCriticProfile, NativeCriticRegistry,
            };
            let source = "sub g { my $x = 1; }\n";
            let mut parser = perl_parser::Parser::new(source);
            let ast = parser.parse().map_err(|e| format!("liveness fixture must parse: {e:?}"))?;
            let config = CriticConfig::default();
            let registry =
                NativeCriticRegistry::for_profile_with_config(NativeCriticProfile::Strict, &config);
            let _ = registry.check_unfiltered(&CriticContext::new(source, &ast, &config));
            let after = native_critic_scope_rebuild_count();
            assert_eq!(
                after, 1,
                "instrument liveness: a critic run with no pre-computed facts must register a \
                 rebuild on this thread, otherwise the zero asserted above proves nothing \
                 (got {after})"
            );
        }

        Ok(())
    }

    /// #7286, malformed-document case: the generation-owned analysis must reach
    /// the native critic stage even when the document has a blocking parse
    /// error.
    ///
    /// This is the case an earlier revision got wrong. `DiagnosticsProvider`
    /// skips its pragma/scope/symbol block for a blocking parse error, so
    /// `ParsedSnapshot::diagnostic_analysis` used to return `None` for such a
    /// snapshot as "nothing useful to build". But native critic composition
    /// runs under no parse-error guard, so that `None` made it rebuild the
    /// pragma map and scope analysis on every evaluation -- on exactly the
    /// documents a user is most likely to be looking at, since a file is
    /// malformed for most of the time it is being typed into.
    ///
    /// Asserts zero critic rebuilds across a push and a pull over one such
    /// generation, with the same instrument-liveness and per-route composition
    /// guards used by the well-formed case.
    ///
    /// The fixture's premise is *measured*, not asserted in prose. This test is
    /// only about malformed documents if its document really is one in the sense
    /// the production branch uses, and that cannot be read off the source text:
    /// the v3 parser's recovery returns `ParseError::Recovered` for many
    /// malformed inputs, and `Recovered` deliberately does **not** suppress the
    /// semantic stack. An unbalanced brace that came back as `Recovered` would
    /// silently turn this into a duplicate of the well-formed case. So the
    /// snapshot is checked against
    /// `parse_errors_suppress_semantic_analysis` — the same predicate
    /// `DiagnosticsProvider` branches on — and against having an AST at all,
    /// since an AST-less snapshot offers no analysis and would make the counts
    /// below vacuous for a different reason.
    #[test]
    fn native_critic_reuses_analysis_for_a_malformed_document()
    -> Result<(), Box<dyn std::error::Error>> {
        use perl_lsp_rs_core::tooling::perl_critic::{
            native_critic_scope_rebuild_count, native_critic_scope_reuse_count,
            reset_native_critic_scope_rebuild_count, reset_native_critic_scope_reuse_count,
        };

        let (server, buf) = make_server_with_capture();
        let uri = "file:///malformed_critic_reuse.pl";
        // Unbalanced brace: recovery still yields an AST, and the parse errors
        // are blocking, which is the combination that used to withhold the
        // analysis. Both halves are asserted below rather than assumed.
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "sub f { my $unused = 1; print $undeclared;\n"
            }
        })))?;
        std::thread::sleep(Duration::from_millis(50));
        buf.lock().clear();

        let (has_ast, suppresses) = {
            let documents = server.documents.lock();
            let doc = documents.get(uri).ok_or("missing open document")?;
            let snapshot =
                doc.current_parsed().ok_or("document must have a current parse snapshot")?;
            (
                snapshot.ast().is_some(),
                perl_lsp_rs_core::providers::diagnostics::parse_errors_suppress_semantic_analysis(
                    snapshot.parse_errors(),
                ),
            )
        };
        assert!(
            has_ast,
            "fixture invariant: recovery must still yield an AST, otherwise the snapshot offers \
             no analysis and the counts below are vacuous"
        );
        assert!(
            suppresses,
            "fixture invariant: this document's parse errors must be blocking in the sense \
             DiagnosticsProvider branches on, otherwise this is a second well-formed case and \
             proves nothing about the path that used to withhold the analysis"
        );

        reset_native_critic_scope_rebuild_count();
        reset_native_critic_scope_reuse_count();

        let committed_before_push =
            server.test_last_committed_push_diagnostic(&server.normalize_uri_key(uri));
        server.publish_diagnostics(uri);
        std::thread::sleep(Duration::from_millis(50));
        assert_push_committed(&server, uri, committed_before_push)?;

        let push_rebuilds = native_critic_scope_rebuild_count();
        let push_reuses = native_critic_scope_reuse_count();
        assert_eq!(
            push_rebuilds, 0,
            "a malformed document's push must consume the generation-owned analysis; a non-zero \
             count means the blocking-parse-error path is withholding it again (got \
             {push_rebuilds})"
        );
        assert!(
            push_reuses > 0,
            "the push must have reached native composition with this generation's facts; zero \
             rebuilds on a stage that never ran proves nothing (got {push_reuses} reuses)"
        );

        server.test_handle_document_diagnostic(Some(json!({
            "textDocument": {"uri": uri}
        })))?;

        let rebuilds = native_critic_scope_rebuild_count();
        assert_eq!(
            rebuilds, 0,
            "a malformed document's critic evaluations must consume the generation-owned \
             analysis; a non-zero count means the blocking-parse-error path is withholding it \
             again and the critic is re-walking the AST per evaluation (got {rebuilds})"
        );
        let reuses = native_critic_scope_reuse_count();
        assert!(
            reuses > push_reuses,
            "the pull route must reach native composition on a malformed document too (push \
             {push_reuses}, after pull {reuses})"
        );

        // Instrument liveness, as in the well-formed case: a thread-local zero
        // is also what a dead counter reads.
        {
            use perl_lsp_rs_core::tooling::perl_critic::{
                CriticConfig, CriticContext, NativeCriticProfile, NativeCriticRegistry,
            };
            let source = "sub g { my $x = 1; }\n";
            let mut parser = perl_parser::Parser::new(source);
            let ast = parser.parse().map_err(|e| format!("liveness fixture must parse: {e:?}"))?;
            let config = CriticConfig::default();
            let registry =
                NativeCriticRegistry::for_profile_with_config(NativeCriticProfile::Strict, &config);
            let _ = registry.check_unfiltered(&CriticContext::new(source, &ast, &config));
            assert_eq!(
                native_critic_scope_rebuild_count(),
                1,
                "instrument liveness: the counter must register a real rebuild on this thread"
            );
        }

        Ok(())
    }

    /// #7286 negative control: push and pull must agree on the same
    /// document-local diagnostic facts for one exact input. Sharing the
    /// analysis between the two transports must not change *which*
    /// diagnostics are reported -- only how many times the underlying
    /// pragma/scope/symbol passes run.
    ///
    /// Compares only `PL`-prefixed codes -- the ones `DiagnosticsProvider`
    /// itself produces from the shared analysis and its `check_*` lints.
    /// Codes from layers composed on *top* of the provider call (native
    /// critic findings, workspace-wide dead-code detection) are deliberately
    /// excluded: they are separate, independently-configured subsystems
    /// outside #7286's document-analysis-sharing claim, and — for dead-code
    /// specifically — are timing-dependent on background indexing even
    /// within a single transport, which would make a raw full-set comparison
    /// flaky regardless of this issue.
    #[cfg(feature = "workspace")]
    #[test]
    fn push_and_pull_agree_on_core_diagnostic_codes_for_identical_source()
    -> Result<(), Box<dyn std::error::Error>> {
        let (server, buf) = make_server_with_capture();
        let uri = "file:///push_pull_parity.pl";
        let source = "use strict;\nsub f { my $unused = 1; print $undeclared; }\n";
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": source
            }
        })))?;
        std::thread::sleep(Duration::from_millis(50));
        buf.lock().clear();

        // #18774's identical-content law suppresses an outbound frame whose
        // diagnostics array is byte-identical to the last committed one. This
        // test's claim is about the *codes* the push route publishes, so it
        // needs the frame itself: detach the committed ledger so the push
        // reaches the wire unconditionally. That is the falsifier the sink
        // ships for exactly this purpose.
        server.test_clear_committed_push_diagnostics();
        server.publish_diagnostics(uri);
        std::thread::sleep(Duration::from_millis(50));

        let push_message = {
            let bytes = buf.lock().clone();
            let text = String::from_utf8(bytes)?;
            let frame = latest_published_diagnostics(&text, uri)
                .ok_or("expected a publishDiagnostics notification in the captured output")?;
            serde_json::from_str::<Value>(frame)?
        };
        let core_codes = |diags: &Value| -> Option<Vec<String>> {
            let mut codes: Vec<String> = diags
                .as_array()?
                .iter()
                .filter_map(|d| d.get("code").and_then(Value::as_str))
                .filter(|code| code.starts_with("PL"))
                .map(str::to_string)
                .collect();
            codes.sort();
            Some(codes)
        };
        let push_codes = core_codes(&push_message["params"]["diagnostics"])
            .ok_or("push notification must carry a diagnostics array")?;

        let pull_report = server
            .test_handle_document_diagnostic(Some(json!({"textDocument": {"uri": uri}})))?
            .ok_or("pull request must return a report")?;
        let pull_codes =
            core_codes(&pull_report["items"]).ok_or("pull report must carry an items array")?;

        assert!(
            !push_codes.is_empty(),
            "fixture must produce at least one core diagnostic on the push route; got {push_message:?}"
        );
        assert_eq!(
            push_codes, pull_codes,
            "push and pull must agree on the same core document-local diagnostic codes for identical source"
        );

        Ok(())
    }

    /// #7024: canonical regex findings must survive retained-analysis projection
    /// into the push journey. A repeated group with a nested quantifier reaches
    /// the client as `PL1000` in the `textDocument/publishDiagnostics`
    /// notification on didOpen, and a didChange to an invalid-modifier pattern
    /// publishes the parse-time modifier diagnostic — proving the retained table
    /// is re-derived for the changed snapshot instead of serving stale analysis.
    ///
    /// Since #14980 an unknown match modifier is rejected by the strict
    /// match-family extractor before analysis runs (the `s///` contract, see
    /// #14762), so the didChange half pins the typed `SyntaxError` rather than
    /// the analysis-level `PL1002`.
    #[test]
    fn push_diagnostics_include_canonical_regex_codes() {
        let (server, buf) = make_server_with_capture();
        let uri = "file:///push_canonical_regex_test.pl";
        server
            .test_handle_did_open(Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": "my $re = qr/(a+)+b/;\n"
                }
            })))
            .unwrap();
        server.publish_diagnostics(uri);

        server
            .test_handle_did_change(Some(json!({
                "textDocument": {"uri": uri, "version": 2},
                "contentChanges": [{"text": "if ($s =~ m/foo/zz) { }\n"}]
            })))
            .unwrap();
        server.publish_diagnostics(uri);
        drop(server);
        std::thread::sleep(Duration::from_millis(50)); // flush outbound writer

        let bytes = buf.lock().clone();
        let text = String::from_utf8(bytes).unwrap_or_default();
        assert!(
            text.contains("PL1000"),
            "didOpen push must publish the canonical regex backtracking code PL1000; got: {text:?}"
        );
        assert!(
            text.contains("Invalid match modifier 'z'"),
            "didChange push must publish the parse-time modifier diagnostic naming the letter; got: {text:?}"
        );
        assert!(
            !text.contains("PL1002"),
            "the bogus letter is rejected before analysis, so no PL1002 may appear; got: {text:?}"
        );
    }

    /// #1773: push diagnostics must include enrichment fields (codeDescription,
    /// data) for parity with the pull-based path. A code like PL103 (undefined
    /// variable) should produce both a `codeDescription.href` link and a `data`
    /// object with category/fixable metadata.
    #[test]
    fn push_diagnostics_include_enrichment_fields() {
        let (server, buf) = make_server_with_capture();
        let uri = "file:///push_enrichment_test.pl";
        // Code that produces an UndefinedVariable (PL103) diagnostic under strict
        server
            .test_handle_did_open(Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": "use strict;\nprint $undeclared_var;\n"
                }
            })))
            .unwrap();

        server.publish_diagnostics(uri);
        drop(server);
        std::thread::sleep(Duration::from_millis(50));

        let bytes = buf.lock().clone();
        let text = String::from_utf8(bytes).unwrap_or_default();

        // The push path must include codeDescription with an href link
        assert!(
            text.contains("codeDescription"),
            "push diagnostics must include codeDescription (#1773); got: {text:?}"
        );
        assert!(
            text.contains("href"),
            "codeDescription must include href URL (#1773); got: {text:?}"
        );

        // The push path must include data with structured metadata
        assert!(
            text.contains("\"data\""),
            "push diagnostics must include data field (#1773); got: {text:?}"
        );
        assert!(text.contains("category"), "data must include category (#1773); got: {text:?}");
        assert!(text.contains("fixable"), "data must include fixable flag (#1773); got: {text:?}");
    }

    /// Pending-parse gap (#3396 PR4): bumping the generation counter WITHOUT
    /// publishing a new `ParsedSnapshot` for it forces `current_parsed()` to
    /// return `None` -- exactly the state a future async parse worker can
    /// leave the document in between a fast text update and a slower parse
    /// completion. `publish_diagnostics` must skip the push entirely in that
    /// state rather than publishing an empty/parse-error-only diagnostics set
    /// computed from no current-generation AST: that would silently overwrite
    /// whatever the client is currently displaying with a false "nothing
    /// wrong" claim.
    ///
    /// Before #3396 PR4 this scenario (deliberately) published anyway, because
    /// the only guard was "did the generation change during computation" --
    /// it never checked whether the snapshot was already stale *before*
    /// computation started. This test replaces the old
    /// `pre_advanced_generation_does_not_suppress_publish` assertion, which
    /// encoded the pre-ParsedSnapshot-seam behavior that this PR corrects.
    #[test]
    fn pending_parse_gap_suppresses_push_publish() -> Result<(), Box<dyn std::error::Error>> {
        let (server, buf) = make_server_with_capture();
        let uri = "file:///pre_advanced_gen_test.pl";
        server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": uri, "languageId": "perl", "version": 1, "text": "my $y = 2;\n"}
        })))?;
        // `didOpen` publishes once via the outbound notification channel,
        // which flushes to `buf` on a background writer thread -- wait for
        // it to land before clearing, otherwise the clear can race ahead of
        // the write and this test would flakily "see" the didOpen publish
        // instead of the (correctly suppressed) publish under test.
        std::thread::sleep(Duration::from_millis(50));
        buf.lock().clear();

        // Advance generation BEFORE calling publish_diagnostics, WITHOUT
        // republishing a snapshot for it -- this opens the pending-parse gap.
        server
            .test_apply_text_change_without_reparse(uri, "my $y = 2;\n", 2)
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

        server.publish_diagnostics(uri);
        drop(server);
        std::thread::sleep(Duration::from_millis(50));

        let bytes = buf.lock().clone();
        let text = String::from_utf8(bytes)?;
        assert!(
            !text.contains("publishDiagnostics"),
            "pending-parse gap (current_parsed() == None) must suppress the push publish \
             instead of overwriting the client's display with an empty/parse-error-only \
             diagnostics set; got: {text:?}"
        );
        Ok(())
    }

    /// Companion to `pending_parse_gap_suppresses_push_publish`: once a
    /// snapshot is published for the current generation, `publish_diagnostics`
    /// resumes normally -- the gap is transient, not a permanent suppression.
    #[test]
    fn publish_resumes_once_generation_gap_closes() -> Result<(), Box<dyn std::error::Error>> {
        let (server, buf) = make_server_with_capture();
        let uri = "file:///gap_closes_publish_test.pl";
        server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": uri, "languageId": "perl", "version": 1, "text": "my $y = 2;\n"}
        })))?;
        // Wait for didOpen's own publish to flush through the outbound
        // channel before clearing, so the clear can't race ahead of it (see
        // the identical comment in `pending_parse_gap_suppresses_push_publish`).
        std::thread::sleep(Duration::from_millis(50));

        server
            .test_apply_text_change_without_reparse(uri, "my $y = 3;\n", 2)
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        buf.lock().clear();

        let key = server.normalize_uri_key(uri);
        let committed_before_gap_push = server.test_last_committed_push_diagnostic(&key);

        // While the gap is open, nothing is published.
        server.publish_diagnostics(uri);
        {
            let bytes = buf.lock().clone();
            let text = String::from_utf8(bytes)?;
            assert!(
                !text.contains("publishDiagnostics"),
                "gap must still suppress publish before republication; got: {text:?}"
            );
            // The frame alone proves nothing under #18774's identical-content
            // law: a suppressed frame and a gap-suppressed publish look
            // identical on the wire. The committed ledger does not -- a
            // gap-suppressed publish never reaches the commit boundary, so
            // the committed sequence cannot advance.
            assert_eq!(
                server.test_last_committed_push_diagnostic(&key),
                committed_before_gap_push,
                "the pending-parse gap must suppress the commit, not merely the frame"
            );
        }

        // Close the gap by publishing a snapshot for the current generation.
        server
            .test_publish_parse_for_current_generation(uri)
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        server.publish_diagnostics(uri);
        std::thread::sleep(Duration::from_millis(50));

        // The publish must have *resumed*. `my $y = 2;` and `my $y = 3;`
        // differ only in a literal that appears in no diagnostic, so the
        // diagnostics array is byte-identical and #18774 correctly suppresses
        // the redundant frame. The commit still happens and the ledger records
        // it, so the ledger -- not the wire -- is what proves the resume.
        let committed_after_resume = server.test_last_committed_push_diagnostic(&key);
        assert!(
            committed_after_resume.map(|record| record.1).unwrap_or(0)
                > committed_before_gap_push.map(|record| record.1).unwrap_or(0),
            "publish must resume once a fresh snapshot closes the pending-parse gap; \
             the committed ledger did not advance: before={committed_before_gap_push:?} \
             after={committed_after_resume:?}"
        );
        drop(server);
        Ok(())
    }

    #[test]
    fn publish_diagnostics_boundary_discriminator_syntax_only_mode()
    -> Result<(), Box<dyn std::error::Error>> {
        let (server, buf) = make_server_with_capture_and_tuning(
            perl_lsp_rs_core::runtime::tuning::RuntimeTuning::e2e_defaults(),
        );
        let uri = "file:///syntax_only_publish_boundary.pl";
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "sub broken {\n"
            }
        })))?;

        server.publish_diagnostics(uri);
        drop(server);
        std::thread::sleep(Duration::from_millis(50));

        let bytes = buf.lock().clone();
        let text = String::from_utf8(bytes)?;
        assert!(
            text.contains("publishDiagnostics") && text.contains("\"source\":\"perl-lsp\""),
            "input that hits the boundary: self.runtime_tuning.diagnostic_mode\n            == perl_lsp_rs_core::runtime::tuning::DiagnosticMode::SyntaxOnly; got: {text:?}"
        );
        Ok(())
    }

    #[test]
    fn publish_diagnostics_boundary_discriminator_generation_changed_after_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        let (server, buf) = make_server_with_capture();
        let uri = "file:///stale_publish_boundary.pl";
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "my $stable = 1;\n"
            }
        })))?;
        std::thread::sleep(Duration::from_millis(50));
        buf.lock().clear();

        let generation = {
            let documents = server.documents.lock();
            let document = documents.get(uri).ok_or("missing open document")?;
            StdArc::clone(&document.generation)
        };
        let generation_after_publish = StdArc::clone(&generation);
        *server.diagnostic_after_snapshot_hook.lock() = Some(Box::new(move || {
            generation.fetch_add(1, Ordering::SeqCst);
        }));

        let generation_before_publish = generation_after_publish.load(Ordering::SeqCst);
        server.publish_diagnostics(uri);
        assert_eq!(
            generation_after_publish.load(Ordering::SeqCst),
            generation_before_publish + 1,
            "test hook must advance generation after the diagnostics snapshot"
        );
        drop(server);
        std::thread::sleep(Duration::from_millis(50));

        let bytes = buf.lock().clone();
        let text = String::from_utf8(bytes)?;
        assert!(
            !text.contains("publishDiagnostics"),
            "input that hits the boundary: generation.load(Ordering::SeqCst) != gen_at_snapshot; got: {text:?}"
        );
        Ok(())
    }

    #[test]
    fn native_critic_engine_publishes_native_policy_diagnostics() {
        let (server, buf) = make_server_with_capture();
        server.test_configure_critic_engine(perl_lsp_rs_core::config::CriticEngine::Native);
        server.test_configure_native_critic_profile("strict");
        let uri = "file:///native_critic_push_test.pl";
        server
            .test_handle_did_open(Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": "my $x = 1;\nmy $x = 2;\nmy $unused = 3;\nmy $shadow = 4;\nmy $outer_param = 0;\nmy $cond = 0;\nmy $path = 'file.txt';\nmy $eval_code = 'print 1';\nmy $cmd_out = `ls`;\nmy $qx_out = qx(date);\nmy $readpipe_out = readpipe($path);\nif ($cond = 1) { print $cond; }\nif ($path == undef) { print $path; }\neval { die $path; };\nif ($@) { warn $@; }\nopen(FH, '<', 'file.txt');\nopen(my $log_fh, $path);\nopen(my $pipe_fh, '-|', 'ls');\neval $eval_code;\nsystem($path);\nexec('ls', '-la');\nprint $log_fh;\nprint $pipe_fh;\n{ my $shadow = 5; print $shadow; }\nsub helper($used_param, $unused_param) { return $used_param; }\nsub duplicate_param($dup_param, $dup_param) { return $dup_param; }\nsub shadow_param($outer_param) { return $outer_param; }\nsub unreachable_helper { return 1; my $dead_after_return = 2; }\nprint $x + $shadow + $outer_param + $cond + $cmd_out + $qx_out + $readpipe_out;\n"
                }
            })))
            .unwrap();

        server.publish_diagnostics(uri);
        drop(server);
        std::thread::sleep(Duration::from_millis(50));

        let bytes = buf.lock().clone();
        let text = String::from_utf8(bytes).unwrap_or_default();
        // After dedup (#5088), native-critic diagnostics that overlap with built-in
        // PL* lints are collapsed — the PL* code wins.  Verify the strict/warnings
        // findings are present via their PL* codes, and that native-only findings
        // (no PL* equivalent) still appear.
        assert!(
            text.contains("PL100"),
            "strict finding should be present (PL100 after dedup); got: {text:?}"
        );
        // PL101 (MissingWarnings) must survive — the XOR dedup only collapses
        // native-critic↔PL* pairs, not PL*↔PL* pairs. Both PL100 and PL101
        // are distinct built-in lints at (0,0) Warning and must both appear.
        assert!(
            text.contains("PL101"),
            "warnings finding should be present (PL101 NOT collapsed with PL100); got: {text:?}"
        );
        // Verify deduplication: the native strict/warnings diagnostics should NOT
        // duplicate the built-in PL100/PL101 findings.
        assert!(
            !text.contains("native.testing.require_use_strict"),
            "native strict should be deduped to PL100; got: {text:?}"
        );
        // Native-only findings (no PL* equivalent) should still appear:
        assert!(
            text.contains("native.common.stale_dollar_at"),
            "native stale-$@ finding (no PL* equivalent) should still be present; got: {text:?}"
        );
        // PL601 (SecurityBacktickExec) and native.security.backtick_exec both
        // emit at Warning severity after the #5285 fix. Since they share the same
        // range+severity, the dedup collapses the native-critic one — PL601 wins.
        assert!(
            text.contains("PL601"),
            "backtick-exec should be present as PL601 (deduped from native.security.backtick_exec); got: {text:?}"
        );
        assert!(
            !text.contains("native.security.backtick_exec"),
            "native backtick-exec should be deduped to PL601 (same severity after #5285); got: {text:?}"
        );
        assert!(
            text.contains("PL404"),
            "undef-comparison finding should be present (PL404 after dedup); got: {text:?}"
        );
        // Findings that overlap with PL* codes at the same severity are deduped.
        // Verify the PL* equivalents are present:
        assert!(
            text.contains("PL403") || text.contains("native.common.assignment_in_condition"),
            "assignment-in-condition finding should be present; got: {text:?}"
        );
        assert!(
            text.contains("PL400") || text.contains("native.io.bareword_filehandle"),
            "bareword-filehandle finding should be present; got: {text:?}"
        );
        assert!(
            text.contains("PL401") || text.contains("native.io.two_arg_open"),
            "two-arg-open finding should be present; got: {text:?}"
        );
        assert!(
            text.contains("PL605") || text.contains("native.io.pipe_open"),
            "pipe-open finding should be present; got: {text:?}"
        );
        assert!(
            text.contains("PL600") || text.contains("native.security.string_eval"),
            "string-eval finding should be present; got: {text:?}"
        );
        assert!(
            text.contains("PL603") || text.contains("native.security.system_exec"),
            "system-exec finding should be present; got: {text:?}"
        );
        assert!(
            text.contains("\"source\":\"perl-lsp\""),
            "native critic diagnostics should use perl-lsp source; got: {text:?}"
        );
        assert!(
            !text.contains("TestingAndDebugging::RequireUseStrict"),
            "native critic engine should not publish legacy built-in critic policy IDs; got: {text:?}"
        );
    }

    #[test]
    fn native_critic_recommended_profile_publishes_lower_noise_policy_diagnostics() {
        let (server, buf) = make_server_with_capture();
        server.test_configure_critic_engine(perl_lsp_rs_core::config::CriticEngine::Native);
        server.test_configure_native_critic_profile("recommended");
        let uri = "file:///native_critic_recommended_push_test.pl";
        server
            .test_handle_did_open(Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": "my $unused = 1;\nmy $cond = 0;\nif ($cond = 1) { print $cond; }\n"
                }
            })))
            .unwrap();

        server.publish_diagnostics(uri);
        drop(server);
        std::thread::sleep(Duration::from_millis(50));

        let bytes = buf.lock().clone();
        let text = String::from_utf8(bytes).unwrap_or_default();
        // After dedup (#5088), strict/warnings appear as PL100/PL101 instead of
        // native.testing.*.  The recommended profile's assignment-in-condition
        // rule maps to PL403.
        assert!(
            text.contains("PL100"),
            "recommended profile should publish strict finding (PL100 after dedup); got: {text:?}"
        );
        assert!(
            text.contains("PL403"),
            "recommended profile should publish assignment-in-condition (PL403 after dedup); got: {text:?}"
        );
        assert!(
            !text.contains("native.variables.unused_lexical"),
            "recommended native critic profile should omit broader variable-noise findings; got: {text:?}"
        );
    }

    #[test]
    fn accepted_critic_state_normalizes_profile_case_and_whitespace_for_push() {
        // Intended #8253/#9062 behavior change: the push path no longer
        // reparses a raw profile carrier with exact-token legacy semantics
        // (invalid case => strict fallback). The accepted state derivation
        // normalizes case and surrounding whitespace, so this carrier yields
        // the recommended profile and the strict-only POD rule stays absent.
        let (server, buf) = make_server_with_capture();
        server.test_configure_critic_engine(perl_lsp_rs_core::config::CriticEngine::Native);
        server.config.lock().native_critic_profile = " RECOMMENDED ".to_string();
        let uri = "file:///native_critic_normalized_profile_test.pl";
        server
            .test_handle_did_open(Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": "=pod\n=head1 NAME\n=cut\n"
                }
            })))
            .unwrap();

        server.publish_diagnostics(uri);
        drop(server);
        std::thread::sleep(Duration::from_millis(50));

        let text = String::from_utf8(buf.lock().clone()).unwrap_or_default();
        assert!(
            !text.contains("native.documentation.require_pod_sections"),
            "accepted normalization must not widen to the strict profile; got: {text:?}"
        );
    }

    #[test]
    fn native_critic_push_diagnostics_honor_include_and_exclude_filters() {
        let (server, buf) = make_server_with_capture();
        server.test_configure_critic_engine(perl_lsp_rs_core::config::CriticEngine::Native);
        server.test_configure_native_critic_profile("recommended");
        server.test_configure_native_critic_filters(
            vec!["native.testing.require_use_strict".to_string()],
            vec!["native.common.assignment_in_condition".to_string()],
        );
        let uri = "file:///native_critic_filtered_push_test.pl";
        server
            .test_handle_did_open(Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": "my $cond = 0;\nif ($cond = 1) { print $cond; }\n"
                }
            })))
            .unwrap();

        server.publish_diagnostics(uri);
        drop(server);
        std::thread::sleep(Duration::from_millis(50));

        let bytes = buf.lock().clone();
        let text = String::from_utf8(bytes).unwrap_or_default();
        // After dedup (#5088), native.testing.require_use_strict collapses to PL100.
        // The include filter still works (the strict finding is present via PL100).
        // The exclude filter removes the native critic's assignment rule, but PL403
        // (the built-in lint equivalent) still fires independently — the exclude
        // filter only affects the critic engine, not the built-in lints.
        assert!(
            text.contains("PL100"),
            "native include should keep selected strict rule (PL100 after dedup); got: {text:?}"
        );
        assert!(
            !text.contains("native.common.assignment_in_condition"),
            "native exclude should suppress native assignment rule; got: {text:?}"
        );
        // PL101 (MissingWarnings) is a built-in lint, not a native-critic rule.
        // The include/exclude filter only affects the native-critic engine.
        // PL101 fires independently and is NOT collapsed by the XOR dedup
        // (it's PL* vs PL*, not native vs PL*).
        assert!(
            text.contains("PL101"),
            "PL101 (built-in MissingWarnings) should be present — not affected by critic filters; got: {text:?}"
        );
    }

    #[test]
    fn native_critic_exclusion_by_compat_spelling_strips_critic_and_keeps_the_core_row() {
        // #7475 discriminating control: excluding a reviewed compatibility
        // spelling must remove the whole Critic alias set. Producer-side
        // rule-ID gating alone could never honor `PL601`.
        //
        // #14209 (residual of #13798/#13999): the exclude is Critic-producer
        // policy, so it strips the Critic contribution and may not revoke the
        // independently owned built-in core proposition; removing the core
        // row itself is a built-in-policy decision, never Critic config.
        let (server, buf) = make_server_with_capture();
        server.test_configure_critic_engine(perl_lsp_rs_core::config::CriticEngine::Native);
        server.test_configure_native_critic_profile("strict");
        server.test_configure_native_critic_filters(Vec::new(), vec!["PL601".to_string()]);
        let uri = "file:///native_critic_alias_exclude_test.pl";
        server
            .test_handle_did_open(Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": "use strict;\nuse warnings;\nmy $out = `ls`;\nprint $out;\n"
                }
            })))
            .unwrap();

        server.publish_diagnostics(uri);
        drop(server);
        std::thread::sleep(Duration::from_millis(50));

        let bytes = buf.lock().clone();
        let text = String::from_utf8(bytes).unwrap_or_default();
        assert!(
            !text.contains("native.security.backtick_exec"),
            "excluding PL601 must strip the backtick Critic contribution; got: {text:?}"
        );
        // #11918/#14209: the built-in contributor survives beside the excluded
        // native alias as a core-only PL601 row.
        assert!(
            text.contains("PL601"),
            "excluding PL601 may only strip the Critic side; the built-in core \
             proposition must survive; got: {text:?}"
        );
    }

    #[test]
    fn native_critic_suppression_honors_compat_selector_after_normalization() {
        // #7475 discriminating control: a single-target compatibility
        // selector suppresses the normalized logical row. Raw producer-side
        // suppression matched only exact rule IDs and could not honor it.
        let (server, buf) = make_server_with_capture();
        server.test_configure_critic_engine(perl_lsp_rs_core::config::CriticEngine::Native);
        server.test_configure_native_critic_profile("strict");
        let uri = "file:///native_critic_alias_suppression_test.pl";
        server
            .test_handle_did_open(Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": "## no critic PL603\nuse strict;\nuse warnings;\nsystem('ls');\n"
                }
            })))
            .unwrap();

        server.publish_diagnostics(uri);
        drop(server);
        std::thread::sleep(Duration::from_millis(50));

        let bytes = buf.lock().clone();
        let text = String::from_utf8(bytes).unwrap_or_default();
        assert!(
            !text.contains("native.security.system_exec"),
            "PL603 selector must suppress the system_exec logical row; got: {text:?}"
        );
        // #11918: the merged logical row is the product row, so suppressing
        // by the built-in spelling removes the built-in contributor's
        // presentation too — the whole row disappears, not just the native
        // half.
        assert!(
            !text.contains("PL603"),
            "suppression must remove the complete alias row, PL603 included; got: {text:?}"
        );
    }

    #[test]
    fn native_critic_overlap_rows_merge_into_one_product_row_before_projection() {
        // #11918 duplicate-count proof: with the transport-level XOR dedup
        // retired for the migrated alias pairs, only the normalized seam
        // prevents duplicates. `system()` fires both the PL603 core lint and
        // the native rule; the published set must carry exactly one row.
        let (server, buf) = make_server_with_capture();
        server.test_configure_critic_engine(perl_lsp_rs_core::config::CriticEngine::Native);
        server.test_configure_native_critic_profile("strict");
        let uri = "file:///native_critic_overlap_merge_test.pl";
        server
            .test_handle_did_open(Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": "use strict;\nuse warnings;\nsystem('ls');\n"
                }
            })))
            .unwrap();

        server.publish_diagnostics(uri);
        drop(server);
        std::thread::sleep(Duration::from_millis(50));

        let bytes = buf.lock().clone();
        let text = String::from_utf8(bytes).unwrap_or_default();
        assert!(
            !text.contains("native.security.system_exec"),
            "the native spelling must not appear as a separate row; got: {text:?}"
        );
        // The transport may publish the same set more than once; every
        // published set must carry exactly one merged PL603 row. The row
        // signature `"code":"PL603","codeDescription` matches only the outer
        // diagnostic code, not the data-block echo.
        for published in text.split(r#""method":"textDocument/publishDiagnostics""#).skip(1) {
            assert_eq!(
                published.matches(r#""code":"PL603","codeDescription"#).count(),
                1,
                "each published set carries exactly one merged PL603 row; got: {published:?}"
            );
        }
    }

    #[test]
    fn workspace_push_publishes_exactly_one_merged_system_row_with_both_contributors_and_remediation()
    -> Result<(), Box<dyn std::error::Error>> {
        // #12004 push-side count-level proof: one exact system() document must
        // surface exactly one PL603 logical row carrying both contributor
        // identities (the built-in spelling presents, the native spelling is
        // retired into the row), plus the ordinary twin's preserved Suggestion
        // text and related information. This server-initiated workspace
        // surface is the push renderer that appends twin suggestions.
        let (server, _buf) = make_server_with_capture();
        server.test_configure_critic_engine(perl_lsp_rs_core::config::CriticEngine::Native);
        server.test_configure_native_critic_profile("strict");
        let uri = "file:///overlap_remediation_push_test.pl";
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "use strict;\nuse warnings;\nsystem('ls -la');\n"
            }
        })))?;

        let report = server
            .handle_workspace_diagnostic(Some(json!({
                "identifier": "perl-lsp",
                "previousResultIds": []
            })))?
            .ok_or("workspace diagnostic response missing")?;
        let items = report["items"].as_array().ok_or("workspace diagnostic items missing")?;
        let file_report = items
            .iter()
            .find(|item| item["uri"].as_str() == Some(uri))
            .ok_or("workspace diagnostic report missing opened document")?;
        let diagnostics =
            file_report["items"].as_array().ok_or("workspace diagnostic report missing items")?;

        let pl603_rows: Vec<&Value> =
            diagnostics.iter().filter(|diagnostic| diagnostic["code"] == json!("PL603")).collect();
        assert_eq!(
            pl603_rows.len(),
            1,
            "exactly one logical PL603 product row may exist on the push path: {diagnostics:#?}"
        );
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| diagnostic["code"] != json!("native.security.system_exec")),
            "the native spelling must survive only as a contributor, not a second row: {diagnostics:#?}"
        );

        let row = pl603_rows[0];
        let message = row["message"].as_str().ok_or("row must carry a string message")?;
        assert_eq!(
            message,
            "system() executes a shell command. Ensure input is sanitized.\nSuggestion: Use the list form: system($cmd, @args) instead of system(\"$cmd @args\") to avoid shell injection",
            "merged row must preserve the retiring twin's Suggestion text verbatim"
        );
        assert_eq!(
            row["severity"],
            json!(2),
            "matched declarations project to the LSP warning scale the twin always had"
        );
        let related =
            row["relatedInformation"].as_array().ok_or("row must carry related information")?;
        assert!(
            related.iter().any(|info| info["message"]
                == json!(
                    "Use the list form system($cmd, @args) to avoid shell injection when arguments come from user input"
                )),
            "merged row must keep the twin's related information: {related:?}"
        );
        Ok(())
    }

    #[test]
    fn native_critic_overlap_rows_stay_distinct_per_reviewed_shape() {
        // #11918: `qx` and backtick are two reviewed PL601 shapes; each keeps
        // its own logical row (qx merges with the native qx alias, backtick
        // with the native backtick alias) and readpipe stays PL606.
        let (server, buf) = make_server_with_capture();
        server.test_configure_critic_engine(perl_lsp_rs_core::config::CriticEngine::Native);
        server.test_configure_native_critic_profile("strict");
        let uri = "file:///native_critic_overlap_shapes_test.pl";
        server
            .test_handle_did_open(Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": "use strict;\nuse warnings;\nmy $a = `ls`;\nmy $b = qx(date);\nmy $c = readpipe('id');\nprint $a . $b . $c;\n"
                }
            })))
            .unwrap();

        server.publish_diagnostics(uri);
        drop(server);
        std::thread::sleep(Duration::from_millis(50));

        let bytes = buf.lock().clone();
        let text = String::from_utf8(bytes).unwrap_or_default();
        let count_rows = |published: &str, code: &str| {
            published.matches(&format!(r#""code":"{code}","codeDescription"#)).count()
        };
        let mut checked_any_publish = false;
        for published in text.split(r#""method":"textDocument/publishDiagnostics""#).skip(1) {
            if !published.contains("PL601") && !published.contains("PL606") {
                continue;
            }
            checked_any_publish = true;
            assert_eq!(
                count_rows(published, "PL601"),
                2,
                "backtick and qx each keep one merged row: {published:?}"
            );
            assert_eq!(
                count_rows(published, "PL606"),
                1,
                "readpipe keeps its own row: {published:?}"
            );
        }
        assert!(
            checked_any_publish,
            "at least one published set must carry the command-execution rows; got: {text:?}"
        );
        assert!(
            !text.contains("native.security.backtick_exec")
                && !text.contains("native.security.qx_readpipe"),
            "native spellings ride inside the merged rows, not beside them: {text:?}"
        );
    }

    #[test]
    fn deprecated_engine_value_cannot_select_the_legacy_analyzer_for_push() {
        // #9062/#8253: `EffectiveCriticState` is `Disabled | Native`, so a
        // deprecated raw `legacy` value is a migration observation and cannot
        // construct runtime state. The proposition is behavioral equivalence:
        // the deprecated value cannot change what the push transport publishes.
        //
        // Asserting on a native rule code would be the wrong observable here --
        // the transport dedup (#5088) collapses `native.testing.require_use_strict`
        // into the core `PL100` row at the same range and severity. Comparing the
        // two configurations directly is immune to that.
        fn published_for(engine: perl_lsp_rs_core::config::CriticEngine) -> String {
            let (server, buf) = make_server_with_capture();
            server.test_configure_critic_engine(engine);
            server.test_configure_native_critic_profile("strict");
            let uri = "file:///deprecated_engine_push_test.pl";
            server
                .test_handle_did_open(Some(json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": "perl",
                        "version": 1,
                        "text": "my $path = 'f.txt';
system($path);
"
                    }
                })))
                .expect("did_open must succeed");
            server.publish_diagnostics(uri);
            drop(server);
            std::thread::sleep(Duration::from_millis(50));
            String::from_utf8(buf.lock().clone()).unwrap_or_default()
        }

        let deprecated = published_for(perl_lsp_rs_core::config::CriticEngine::Legacy);
        let native = published_for(perl_lsp_rs_core::config::CriticEngine::Native);

        assert!(
            !deprecated.contains("Perl::Critic"),
            "a deprecated raw engine value must not brand rows with Perl::Critic; got: {deprecated:?}"
        );
        assert_eq!(
            deprecated, native,
            "a deprecated raw engine value must not change what the push transport publishes"
        );
    }

    #[test]
    fn push_pl701_uses_effective_inc_context_labels() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(workspace.join("lib"))?;
        let script = workspace.join("script.pl");
        let uri = url::Url::from_file_path(&script)
            .map_err(|()| "failed to build script URI")?
            .to_string();
        let folder_uri = url::Url::from_directory_path(&workspace)
            .map_err(|()| "failed to build workspace URI")?
            .to_string();

        let (server, buf) = make_server_with_capture();
        *server.root_path.lock() = Some(workspace.clone());
        let mut config = perl_lsp_rs_core::config::WorkspaceConfig::default();
        config.include_paths = vec!["lib".to_string()];
        config.use_system_inc = false;
        config.use_perl5lib = false;
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(folder_uri)
                .with_path(workspace.clone())
                .with_effective_workspace_config(config),
        );

        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "use Missing::From::Lib;\n"
            }
        })))?;

        server.publish_diagnostics(&uri);
        drop(server);
        std::thread::sleep(Duration::from_millis(50));

        let bytes = buf.lock().clone();
        let text = String::from_utf8(bytes)?;
        assert!(text.contains("PL701"), "missing module should publish PL701; got: {text:?}");
        assert!(
            text.contains("Searched @INC"),
            "PL701 should include searched @INC context; got: {text:?}"
        );
        assert!(
            text.contains("workspace includePaths"),
            "PL701 should label the include root source; got: {text:?}"
        );
        Ok(())
    }

    #[test]
    fn native_critic_engine_adds_native_workspace_diagnostics()
    -> Result<(), Box<dyn std::error::Error>> {
        let (server, _buf) = make_server_with_capture();
        server.test_configure_critic_engine(perl_lsp_rs_core::config::CriticEngine::Native);
        server.test_configure_native_critic_profile("strict");
        let uri = "file:///native_critic_workspace_test.pl";
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "my $x = 1;\nmy $x = 2;\nmy $unused = 3;\nmy $shadow = 4;\nmy $outer_param = 0;\nmy $cond = 0;\nmy $path = 'file.txt';\nmy $eval_code = 'print 1';\nmy $cmd_out = `ls`;\nmy $qx_out = qx(date);\nmy $readpipe_out = readpipe($path);\nif ($cond = 1) { print $cond; }\nif ($path == undef) { print $path; }\neval { die $path; };\nif ($@) { warn $@; }\nopen(FH, '<', 'file.txt');\nopen(my $log_fh, $path);\nopen(my $pipe_fh, '-|', 'ls');\neval $eval_code;\nsystem($path);\nexec('ls', '-la');\nprint $log_fh;\nprint $pipe_fh;\n{ my $shadow = 5; print $shadow; }\nsub helper($used_param, $unused_param) { return $used_param; }\nsub duplicate_param($dup_param, $dup_param) { return $dup_param; }\nsub shadow_param($outer_param) { return $outer_param; }\nsub unreachable_helper { return 1; my $dead_after_return = 2; }\nprint $x + $shadow + $outer_param + $cond + $cmd_out + $qx_out + $readpipe_out;\n"
            }
        })))?;

        let report = server
            .handle_workspace_diagnostic(Some(json!({
                "identifier": "perl-lsp",
                "previousResultIds": []
            })))?
            .ok_or("workspace diagnostic response missing")?;
        let items = report["items"].as_array().ok_or("workspace diagnostic items missing")?;
        let file_report = items
            .iter()
            .find(|item| item["uri"].as_str() == Some(uri))
            .ok_or("workspace diagnostic report missing opened document")?;
        let diagnostics =
            file_report["items"].as_array().ok_or("workspace diagnostic report missing items")?;

        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("native.testing.require_use_strict")
                    && diag["source"].as_str() == Some("perl-lsp")
            }),
            "native critic engine should add native strict finding to workspace diagnostics: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("native.testing.require_use_warnings")
                    && diag["source"].as_str() == Some("perl-lsp")
            }),
            "native critic engine should add native warnings finding to workspace diagnostics: {report}"
        );
        // Workspace rows resolve category and documentation through the same
        // owning registries as push/pull (#17241): the native strict row
        // carries its critic-identity category and its PL100 alias page.
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("native.testing.require_use_strict")
                    && diag["data"]["category"].as_str() == Some("Syntax")
                    && diag["codeDescription"]["href"].as_str()
                        == Some("https://docs.perl-lsp.org/errors/PL100")
            }),
            "workspace native row must carry wire category and codeDescription: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("native.common.assignment_in_condition")
                    && diag["source"].as_str() == Some("perl-lsp")
                    && diag["message"].as_str()
                        == Some("Assignment in condition - did you mean '=='?")
            }),
            "native critic engine should add native assignment-in-condition finding to workspace diagnostics: {report}"
        );
        // #11918: the literal-undef comparison merges into one logical row
        // presented with the built-in spelling; the native spelling rides
        // inside the row as a contributor instead of appearing beside it.
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("PL404")
                    && diag["source"].as_str() == Some("perl-lsp")
                    && diag["message"].as_str().is_some_and(|message| message.contains("defined"))
            }),
            "merged literal-undef comparison row should be presented as PL404: {report}"
        );
        assert!(
            !diagnostics
                .iter()
                .any(|diag| diag["code"].as_str() == Some("native.common.undef_comparison")),
            "native undef spelling must not appear as a separate row: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("native.common.stale_dollar_at")
                    && diag["source"].as_str() == Some("perl-lsp")
                    && diag["message"].as_str()
                        == Some("Checking $@ after eval can observe a stale error")
            }),
            "native critic engine should add native stale-dollar-at finding to workspace diagnostics: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("native.common.unreachable_code")
                    && diag["source"].as_str() == Some("perl-lsp")
                    && diag["message"].as_str()
                        == Some("Unreachable code: this statement cannot be executed")
            }),
            "native critic engine should add native unreachable-code finding to workspace diagnostics: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("native.common.unreachable_code")
                    && diag["data"]["fixable"] == true
            }),
            "push native unreachable-code finding should preserve available remediation: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("native.io.bareword_filehandle")
                    && diag["source"].as_str() == Some("perl-lsp")
                    && diag["message"].as_str()
                        == Some("Bareword filehandle 'FH' should be lexical")
            }),
            "native critic engine should add native bareword filehandle finding to workspace diagnostics: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("native.io.two_arg_open")
                    && diag["source"].as_str() == Some("perl-lsp")
                    && diag["message"].as_str()
                        == Some("Two-argument open should use an explicit mode")
            }),
            "native critic engine should add native two-arg open finding to workspace diagnostics: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("native.io.pipe_open")
                    && diag["source"].as_str() == Some("perl-lsp")
                    && diag["message"].as_str() == Some("Pipe-open executes a shell command")
            }),
            "native critic engine should add native pipe-open finding to workspace diagnostics: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("native.io.unchecked_open_close")
                    && diag["source"].as_str() == Some("perl-lsp")
                    && diag["message"].as_str() == Some("open() return value should be checked")
            }),
            "native critic engine should add native unchecked open/close finding to workspace diagnostics: {report}"
        );
        assert!(
            diagnostics.iter().filter(|diag| diag["code"].as_str() == Some("PL601")).count() == 2,
            "backtick and qx rows merge per reviewed shape into two PL601 rows: {report}"
        );
        assert!(
            !diagnostics
                .iter()
                .any(|diag| diag["code"].as_str() == Some("native.security.backtick_exec")),
            "native backtick spelling must not appear as a separate row: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("PL606")
                    && diag["source"].as_str() == Some("perl-lsp")
                    && diag["message"].as_str()
                        == Some(
                            "readpipe() executes a shell command (equivalent to qx//). Ensure input is sanitized.\nSuggestion: Use open(my $fh, '-|', @cmd) or IPC::Run for safer command execution",
                        )
            }),
            "merged readpipe row should be presented as PL606: {report}"
        );
        assert!(
            !diagnostics
                .iter()
                .any(|diag| diag["code"].as_str() == Some("native.security.qx_readpipe")),
            "native qx/readpipe spelling must not appear as a separate row: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("native.security.string_eval")
                    && diag["source"].as_str() == Some("perl-lsp")
                    && diag["message"].as_str() == Some("String eval is a security risk")
            }),
            "native critic engine should add native string eval finding to workspace diagnostics: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("PL603")
                    && diag["source"].as_str() == Some("perl-lsp")
                    && diag["message"].as_str()
                        == Some(
                            "system() executes a shell command. Ensure input is sanitized.\nSuggestion: Use the list form: system($cmd, @args) instead of system(\"$cmd @args\") to avoid shell injection",
                        )
            }),
            "merged system row should be presented as PL603: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("PL604")
                    && diag["source"].as_str() == Some("perl-lsp")
                    && diag["message"].as_str().is_some_and(|m| m.starts_with("exec()"))
            }),
            "merged exec row should be presented as PL604: {report}"
        );
        assert!(
            !diagnostics
                .iter()
                .any(|diag| diag["code"].as_str() == Some("native.security.system_exec")),
            "native system/exec spelling must not appear as a separate row: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("native.variables.unused_lexical")
                    && diag["source"].as_str() == Some("perl-lsp")
                    && diag["message"].as_str()
                        == Some("Lexical variable '$unused' is declared but never used")
            }),
            "native critic engine should add native unused lexical finding to workspace diagnostics: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("native.variables.unused_parameter")
                    && diag["source"].as_str() == Some("perl-lsp")
                    && diag["message"].as_str() == Some("Parameter '$unused_param' is never used")
            }),
            "native critic engine should add native unused parameter finding to workspace diagnostics: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("native.variables.duplicate_parameter")
                    && diag["source"].as_str() == Some("perl-lsp")
                    && diag["message"].as_str()
                        == Some("Parameter '$dup_param' appears more than once in this signature")
            }),
            "native critic engine should add native duplicate parameter finding to workspace diagnostics: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("native.variables.parameter_shadows_global")
                    && diag["source"].as_str() == Some("perl-lsp")
                    && diag["message"].as_str()
                        == Some("Parameter '$outer_param' shadows an outer declaration")
            }),
            "native critic engine should add native parameter shadowing finding to workspace diagnostics: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("native.variables.duplicate_lexical")
                    && diag["source"].as_str() == Some("perl-lsp")
                    && diag["message"].as_str()
                        == Some(
                            "Lexical variable '$x' is declared more than once in the same scope",
                        )
            }),
            "native critic engine should add native duplicate lexical finding to workspace diagnostics: {report}"
        );
        assert!(
            diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("native.variables.shadowed_lexical")
                    && diag["source"].as_str() == Some("perl-lsp")
                    && diag["message"].as_str()
                        == Some("Lexical variable '$shadow' shadows an outer declaration")
            }),
            "native critic engine should add native shadowed lexical finding to workspace diagnostics: {report}"
        );
        assert!(
            !diagnostics.iter().any(|diag| {
                diag["code"].as_str() == Some("TestingAndDebugging::RequireUseStrict")
            }),
            "native critic workspace diagnostics should not publish legacy built-in policy IDs: {report}"
        );

        Ok(())
    }

    /// Positive case: `publish_parse_errors_fast` must immediately emit a
    /// `textDocument/publishDiagnostics` notification when the document has
    /// parse errors and the client uses push diagnostics.
    #[test]
    fn fast_path_emits_notification_for_documents_with_parse_errors() {
        let (server, buf) = make_server_with_capture();
        let uri = "file:///fast_path_parse_err_test.pl";
        // Open a document with a deliberate syntax error.
        server
            .test_handle_did_open(Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": "sub { SYNTAX ERROR HERE }\n"
                }
            })))
            .unwrap();

        server.publish_parse_errors_fast(uri);
        // Drop server to flush the writer thread, then inspect the buffer.
        drop(server);

        let bytes = buf.lock().clone();
        let text = String::from_utf8(bytes).unwrap_or_default();
        assert!(
            text.contains("publishDiagnostics"),
            "fast path must emit publishDiagnostics when parse errors exist; got: {text:?}"
        );
    }

    #[test]
    fn push_diagnostic_preserves_recovered_anchor() {
        let error = perl_parser::error::ParseError::Recovered {
            site: perl_parser::error::RecoverySite::InfixRhs,
            kind: perl_parser::error::RecoveryKind::MissingOperand,
            location: 2,
        };

        assert_eq!(resolved_parse_diagnostic_offset(&error, "ab + ;"), 2);
    }

    #[test]
    fn push_diagnostic_rejects_out_of_range_anchor() {
        let error = perl_parser::error::ParseError::SyntaxError {
            location: 42,
            message: "bad syntax".to_string(),
        };

        assert_eq!(resolved_parse_diagnostic_offset(&error, "abc"), 3);
    }

    #[test]
    fn push_diagnostic_rejects_utf8_interior_anchor() {
        let error = perl_parser::error::ParseError::SyntaxError {
            location: 1,
            message: "bad syntax".to_string(),
        };

        assert_eq!(resolved_parse_diagnostic_offset(&error, "💖"), 4);
    }

    /// Guard: `publish_parse_errors_fast` with a pull-diagnostic client must NOT
    /// emit any notification (pull clients handle diagnostics on demand).
    #[test]
    fn fast_path_silent_for_pull_diagnostic_clients() {
        let (server, buf) = make_server_with_capture();
        let uri = "file:///fast_path_pull_diags_test.pl";
        // Simulate a client that supports pull diagnostics by setting the flag.
        server.client_supports_pull_diags.store(true, Ordering::Relaxed);
        server
            .test_handle_did_open(Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    // Intentional syntax error â€” fast path would fire if not guarded.
                    "text": "sub { SYNTAX ERROR }\n"
                }
            })))
            .unwrap();

        // didOpen may enqueue active-document readiness asynchronously; drain it
        // and let the outbound writer thread flush before isolating fast-path behavior.
        drain_pending_index_tasks(&server);
        std::thread::sleep(Duration::from_millis(50));

        // Record buffer length before the fast-path call.
        let len_before = buf.lock().len();
        server.publish_parse_errors_fast(uri);
        let len_after = buf.lock().len();
        drop(server);

        assert_eq!(
            len_before,
            len_after,
            "fast path must not emit any bytes for pull-diagnostic clients; \
             buffer grew by {} bytes",
            len_after.saturating_sub(len_before)
        );
    }

    /// Guard: the full diagnostic path must also stay silent for pull clients.
    /// This prevents didOpen from doing slow push-diagnostic work for clients
    /// that will request diagnostics on demand.
    #[test]
    fn slow_path_silent_for_pull_diagnostic_clients() -> Result<(), Box<dyn std::error::Error>> {
        let (server, buf) = make_server_with_capture();
        let uri = "file:///slow_path_pull_diags_test.pl";
        server.client_supports_pull_diags.store(true, Ordering::Relaxed);
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "sub { SYNTAX ERROR }\n"
            }
        })))?;

        // `didOpen` enqueues active-document readiness asynchronously and an
        // outbound writer thread flushes it, so the buffer is not reliably
        // empty here — it legitimately carries a
        // `perl-lsp/active-document-ready` notification, which is not a
        // diagnostic. Drain and let the writer flush, exactly as the fast-path
        // guard above does, then assert the invariant this test actually names
        // rather than byte-emptiness.
        drain_pending_index_tasks(&server);
        std::thread::sleep(Duration::from_millis(50));

        let after_did_open = String::from_utf8(buf.lock().clone())?;
        assert!(
            !after_did_open.contains("publishDiagnostics"),
            "didOpen must not emit push diagnostics for pull-diagnostic clients; got: {after_did_open:?}"
        );

        server.publish_diagnostics(uri);
        drop(server);
        let bytes = buf.lock().clone();
        let text = String::from_utf8(bytes)?;
        assert!(
            !text.contains("publishDiagnostics"),
            "slow path must not emit push diagnostics for pull-diagnostic clients; got: {text:?}"
        );

        Ok(())
    }

    // --- build_context workspace root tests ---

    /// build_context must use the workspace root of the folder that owns the document,
    /// not the global root_path (which points to the first workspace folder).
    #[test]
    fn build_context_uses_doc_scoped_workspace_root() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let folder_a = temp.path().join("folder-a");
        let folder_b = temp.path().join("folder-b");
        let script_b = folder_b.join("script.pl");
        std::fs::create_dir_all(&folder_a)?;
        std::fs::create_dir_all(&folder_b)?;
        std::fs::write(&script_b, "use strict;\n")?;

        let doc_uri = url::Url::from_file_path(&script_b).map_err(|_| "bad uri")?.to_string();

        let (server, _buf) = make_server_with_capture();
        server.handle_initialize(Some(json!({"capabilities": {}})))?;
        // root_path points to folder_a (the "primary" folder)
        *server.root_path.lock() = Some(folder_a.clone());
        {
            let mut folders = server.workspace_folders.lock();
            folders.push(
                crate::runtime::workspace_folder::WorkspaceFolderState::new(
                    url::Url::from_directory_path(&folder_a).map_err(|_| "bad uri_a")?.to_string(),
                )
                .with_path(folder_a.clone()),
            );
            folders.push(
                crate::runtime::workspace_folder::WorkspaceFolderState::new(
                    url::Url::from_directory_path(&folder_b).map_err(|_| "bad uri_b")?.to_string(),
                )
                .with_path(folder_b.clone()),
            );
        }

        let orchestrator = PullDiagnosticsOrchestrator::new();
        let context = orchestrator.build_context(&server, &doc_uri)?;

        assert_eq!(
            context.workspace_root.as_deref(),
            Some(folder_b.as_path()),
            "workspace_root must be the folder containing the document, not root_path"
        );
        if context.identity_root_path.as_deref() != Some(folder_b.as_path())
            || context.identity_root_key.as_deref() != Some(folder_b.to_string_lossy().as_ref())
            || context.accepted_critic_snapshot.owning_root()
                != context.identity_root_key.as_deref()
        {
            return Err(
                "source path, root key and accepted Critic must share the document owner".into()
            );
        }
        Ok(())
    }

    /// When no workspace folder contains the document, build_context must fall back
    /// to the global root_path.
    #[test]
    fn build_context_falls_back_to_root_path_when_no_folder_matches()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let outside = temp.path().join("outside");
        let script = outside.join("script.pl");
        std::fs::create_dir_all(&workspace)?;
        std::fs::create_dir_all(&outside)?;
        std::fs::write(&script, "use strict;\n")?;

        let doc_uri = url::Url::from_file_path(&script).map_err(|_| "bad uri")?.to_string();

        let (server, _buf) = make_server_with_capture();
        server.handle_initialize(Some(json!({"capabilities": {}})))?;
        *server.root_path.lock() = Some(workspace.clone());
        {
            let mut folders = server.workspace_folders.lock();
            folders.push(
                crate::runtime::workspace_folder::WorkspaceFolderState::new(
                    url::Url::from_directory_path(&workspace)
                        .map_err(|_| "bad folder uri")?
                        .to_string(),
                )
                .with_path(workspace.clone()),
            );
        }

        let orchestrator = PullDiagnosticsOrchestrator::new();
        let context = orchestrator.build_context(&server, &doc_uri)?;

        assert_eq!(
            context.workspace_root.as_deref(),
            Some(workspace.as_path()),
            "workspace_root must fall back to root_path when no folder contains the document"
        );
        Ok(())
    }

    /// A workspace-folder ownership rebind is accepted-subject movement even
    /// when the global Critic configuration itself is byte-identical.
    #[test]
    fn pull_context_currentness_rejects_workspace_folder_rebind()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let fallback = temp.path().join("fallback");
        let original_owner = temp.path().join("owner");
        let script = original_owner.join("script.pl");
        std::fs::create_dir_all(&fallback)?;
        std::fs::create_dir_all(&original_owner)?;
        std::fs::write(&script, "use strict;\n")?;

        let doc_uri =
            url::Url::from_file_path(&script).map_err(|_| "bad document uri")?.to_string();
        let owner_uri = url::Url::from_directory_path(&original_owner)
            .map_err(|_| "bad owner uri")?
            .to_string();
        let (server, _buf) = make_server_with_capture();
        *server.root_path.lock() = Some(fallback);
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(owner_uri)
                .with_path(original_owner),
        );

        let context = PullDiagnosticsOrchestrator::new()
            .build_context(&server, &doc_uri)
            .map_err(|e| e.message)?;
        if !context.accepted_state_currentness.holds() {
            return Err("newly captured document ownership must initially be current".into());
        }

        server.workspace_folders.lock().clear();
        if context.accepted_state_currentness.holds() {
            return Err(
                "moving the document from its folder owner to fallback root must stale the snapshot"
                    .into(),
            );
        }
        Ok(())
    }

    #[test]
    fn build_context_uses_server_owned_encoding_after_initialize()
    -> Result<(), Box<dyn std::error::Error>> {
        let (server, _buf) = make_server_with_capture();
        // A utf-8-only offer records the client's preference in the accepted
        // contract receipt while the session encoding stays UTF-16.
        server.handle_initialize(Some(serde_json::json!({
            "capabilities": {"general": {"positionEncodings": ["utf-8"]}}
        })))?;

        let context =
            PullDiagnosticsOrchestrator::new().build_context(&server, "file:///test.pl")?;

        assert_eq!(
            context.projection.position_encoding,
            PullPositionEncoding::Utf16,
            "diagnostic projection must use the server-owned active encoding"
        );
        Ok(())
    }

    #[test]
    fn build_context_keeps_project_version_isolated_to_owning_folder()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let folder_a = temp.path().join("folder-a");
        let folder_b = temp.path().join("folder-b");
        let script_b = folder_b.join("script.pl");
        std::fs::create_dir_all(&folder_a)?;
        std::fs::create_dir_all(&folder_b)?;
        std::fs::write(&script_b, "sub f ($x) { $x }\n")?;
        let doc_uri = url::Url::from_file_path(&script_b).map_err(|_| "bad uri")?.to_string();

        let mut config_a = perl_lsp_rs_core::config::ProjectConfig::default();
        config_a.perl.version = Some("5.20".to_string());
        let mut config_b = perl_lsp_rs_core::config::ProjectConfig::default();
        config_b.perl.version = Some("5.40".to_string());

        let (server, _buf) = make_server_with_capture();
        let mut folders = server.workspace_folders.lock();
        folders.push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(
                url::Url::from_directory_path(&folder_a).map_err(|_| "bad uri_a")?.to_string(),
            )
            .with_path(folder_a)
            .with_project_config(config_a),
        );
        folders.push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(
                url::Url::from_directory_path(&folder_b).map_err(|_| "bad uri_b")?.to_string(),
            )
            .with_path(folder_b)
            .with_project_config(config_b),
        );
        drop(folders);

        let context = PullDiagnosticsOrchestrator::new().build_context(&server, &doc_uri)?;
        assert_eq!(context.project_version.as_deref(), Some("5.40"));
        Ok(())
    }

    #[test]
    fn build_context_is_rootless_without_project_version_authority()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let script = temp.path().join("script.pl");
        std::fs::write(&script, "sub f ($x) { $x }\n")?;
        let doc_uri = url::Url::from_file_path(&script).map_err(|_| "bad uri")?.to_string();
        let (server, _buf) = make_server_with_capture();

        let context = PullDiagnosticsOrchestrator::new().build_context(&server, &doc_uri)?;
        assert!(context.project_version.is_none());
        assert!(context.identity_root_key.is_none());
        Ok(())
    }

    #[test]
    fn build_context_does_not_discover_rootless_adjacent_project_version()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let script = temp.path().join("script.pl");
        std::fs::write(temp.path().join(".perl-lsp.toml"), "[perl]\nversion = \"v5.20\"\n")?;
        std::fs::write(&script, "sub f ($x) { $x }\n")?;
        let doc_uri = url::Url::from_file_path(&script).map_err(|_| "bad uri")?.to_string();
        let (server, _buf) = make_server_with_capture();

        let context = PullDiagnosticsOrchestrator::new().build_context(&server, &doc_uri)?;

        assert!(context.project_version.is_none());
        assert!(context.workspace_root.is_none());
        assert!(context.identity_root_key.is_none());
        Ok(())
    }

    /// Regression guard for scenario_14_no_lib_cancellation:
    ///
    /// When `use lib 'lib'` is followed by `no lib 'lib'` and then `use GoneModule`,
    /// push diagnostics must emit PL701 (missing module) for GoneModule, NOT PL700
    /// (unused import). PL700 would mean the resolver found the module, which would
    /// be wrong — the `no lib` should have cancelled the path.
    ///
    /// This test uses the DEFAULT WorkspaceConfig (include_paths = ["lib", ".", ...])
    /// to match the UX harness scenario where no explicit includePaths are configured.
    #[test]
    fn push_pl701_fires_after_no_lib_cancels_default_include_path()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(workspace.join("lib"))?;
        // Create GoneModule.pm in lib/ so that without no-lib it WOULD be found.
        std::fs::write(
            workspace.join("lib").join("GoneModule.pm"),
            "package GoneModule;\nsub gone { 1 }\n1;\n",
        )?;
        let script = workspace.join("fixture.pl");
        let uri = url::Url::from_file_path(&script)
            .map_err(|()| "failed to build script URI")?
            .to_string();
        let folder_uri = url::Url::from_directory_path(&workspace)
            .map_err(|()| "failed to build workspace URI")?
            .to_string();

        let (server, buf) = make_server_with_capture();
        *server.root_path.lock() = Some(workspace.clone());
        // Use default config — include_paths = ["lib", ".", "local/lib/perl5"], use_perl5lib = true.
        // This matches the UX harness startup state (no workspace/didChangeConfiguration sent).
        let config = perl_lsp_rs_core::config::WorkspaceConfig::default();
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(folder_uri)
                .with_path(workspace.clone())
                .with_effective_workspace_config(config),
        );

        let source = "use strict;\n\
use warnings;\n\
use lib 'lib';\n\
no lib 'lib';\n\
use GoneModule;\n\
\n\
print \"unreachable\\n\";\n";

        server.test_handle_did_open(Some(serde_json::json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": source
            }
        })))?;

        server.publish_diagnostics(&uri);
        drop(server);
        std::thread::sleep(Duration::from_millis(50));

        let bytes = buf.lock().clone();
        let text = String::from_utf8(bytes)?;

        assert!(
            text.contains("PL701"),
            "PL701 MUST fire: 'no lib' cancelled the path, GoneModule must not be found.\n\
             Published: {text:?}"
        );
        assert!(
            !text.contains("PL700"),
            "PL700 must not fire after 'no lib' cancels the path; that would mean \
             the missing module was still treated as resolved.\n\
             Published: {text:?}"
        );
        Ok(())
    }

    // ── pull-diagnostic params-validation tests (#2292) ──────────────────────

    /// `textDocument/diagnostic` with `None` params must return `INVALID_PARAMS`
    /// (LSP 3.17 — missing params is a client protocol error, not silent empty).
    #[test]
    fn pull_diagnostic_none_params_returns_invalid_params() {
        let server = LspServer::new();
        let result = server.test_handle_document_diagnostic(None);
        assert!(result.is_err(), "None params must produce an error, not Ok(empty report)");
        let err = result.unwrap_err();
        assert_eq!(
            err.code,
            crate::protocol::INVALID_PARAMS,
            "error code must be INVALID_PARAMS (-32602); got {}",
            err.code
        );
        assert!(
            err.message.contains("requires params"),
            "error message must explain that params are required; got: {}",
            err.message
        );
    }

    /// `textDocument/diagnostic` where `textDocument.uri` is absent must return
    /// `INVALID_PARAMS`.
    #[test]
    fn pull_diagnostic_missing_uri_returns_invalid_params() {
        let server = LspServer::new();
        let result = server.test_handle_document_diagnostic(Some(json!({ "textDocument": {} })));
        assert!(result.is_err(), "missing textDocument.uri must produce an error");
        let err = result.unwrap_err();
        assert_eq!(
            err.code,
            crate::protocol::INVALID_PARAMS,
            "error code must be INVALID_PARAMS (-32602); got {}",
            err.code
        );
        assert!(
            err.message.contains("textDocument.uri"),
            "error message must name the missing field; got: {}",
            err.message
        );
    }

    /// `textDocument/diagnostic` where `textDocument.uri` is an empty string
    /// must return `INVALID_PARAMS`.
    #[test]
    fn pull_diagnostic_empty_uri_returns_invalid_params() {
        let server = LspServer::new();
        let result =
            server.test_handle_document_diagnostic(Some(json!({ "textDocument": { "uri": "" } })));
        assert!(result.is_err(), "empty textDocument.uri must produce an error");
        let err = result.unwrap_err();
        assert_eq!(
            err.code,
            crate::protocol::INVALID_PARAMS,
            "error code must be INVALID_PARAMS (-32602); got {}",
            err.code
        );
    }

    /// `textDocument/diagnostic` where `textDocument.uri` cannot be parsed as
    /// a valid URI must return `INVALID_PARAMS`.
    #[test]
    fn pull_diagnostic_unparseable_uri_returns_invalid_params() {
        let server = LspServer::new();
        let result = server.test_handle_document_diagnostic(Some(
            json!({ "textDocument": { "uri": ":::not a uri:::" } }),
        ));
        assert!(result.is_err(), "unparseable URI must produce an error");
        let err = result.unwrap_err();
        assert_eq!(
            err.code,
            crate::protocol::INVALID_PARAMS,
            "error code must be INVALID_PARAMS (-32602); got {}",
            err.code
        );
    }

    #[test]
    fn pull_diagnostic_boundary_discriminator_syntax_only_mode()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::new_with_tuning(
            perl_lsp_rs_core::runtime::tuning::RuntimeTuning::e2e_defaults(),
        );
        let uri = "file:///syntax_only_pull_boundary.pl";
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "sub broken {\n"
            }
        })))?;

        let report = server
            .test_handle_document_diagnostic(Some(json!({
                "textDocument": { "uri": uri },
                "identifier": "perl-lsp",
                "previousResultId": null
            })))?
            .ok_or("syntax-only pull diagnostic must return a report")?;
        assert_eq!(
            report.get("kind").and_then(serde_json::Value::as_str),
            Some("full"),
            "input that hits the boundary: self.runtime_tuning.diagnostic_mode\n            == perl_lsp_rs_core::runtime::tuning::DiagnosticMode::SyntaxOnly"
        );
        let items = report
            .get("items")
            .and_then(serde_json::Value::as_array)
            .ok_or("syntax-only pull diagnostic report must include items")?;

        assert!(
            !items.is_empty(),
            "input that hits the boundary: self.runtime_tuning.diagnostic_mode\n            == perl_lsp_rs_core::runtime::tuning::DiagnosticMode::SyntaxOnly"
        );
        Ok(())
    }

    #[test]
    fn pull_syntax_only_diagnostic_boundary_discriminator_current_gen_ne_gen_at_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = StdArc::new(LspServer::new_with_tuning(
            perl_lsp_rs_core::runtime::tuning::RuntimeTuning::e2e_defaults(),
        ));
        let uri = "file:///stale_syntax_only_pull_boundary.pl";
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "sub broken {\n"
            }
        })))?;

        let capabilities_guard = server.client_capabilities.lock();
        let worker_server = StdArc::clone(&server);
        let handle = std::thread::spawn(move || {
            worker_server.test_handle_document_diagnostic(Some(json!({
                "textDocument": { "uri": uri },
                "identifier": "perl-lsp",
                "previousResultId": null
            })))
        });

        std::thread::sleep(Duration::from_millis(50));
        {
            let documents = server.documents.lock();
            let document = documents.get(uri).ok_or("missing open document")?;
            document.generation.fetch_add(1, Ordering::SeqCst);
        }
        drop(capabilities_guard);

        let report = handle
            .join()
            .map_err(|_| std::io::Error::other("syntax-only diagnostic worker panicked"))??
            .ok_or("stale syntax-only pull diagnostic must return an empty full report")?;
        assert_eq!(
            report,
            json!({"kind": "full", "items": []}),
            "input that hits the boundary: current_gen != gen_at_snapshot"
        );
        let items = report
            .get("items")
            .and_then(serde_json::Value::as_array)
            .ok_or("stale syntax-only pull diagnostic report must include items")?;
        assert!(items.is_empty(), "input that hits the boundary: current_gen != gen_at_snapshot");
        Ok(())
    }

    #[test]
    fn pull_diagnostic_boundary_discriminator_current_gen_ne_gen_at_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = StdArc::new(LspServer::new());
        // Coordinate-bearing diagnostics require the server-owned encoding
        // authority, which only exists inside an initialized session.
        server.handle_initialize(Some(json!({"capabilities": {}})))?;
        let uri = "file:///stale_pull_boundary.pl";
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": uri,
                "languageId": "perl",
                "version": 1,
                "text": "my $unused = 1;\n"
            }
        })))?;

        let workspace_guard = server.workspace_folders.lock();
        let worker_server = StdArc::clone(&server);
        let handle = std::thread::spawn(move || {
            worker_server.test_handle_document_diagnostic(Some(json!({
                "textDocument": { "uri": uri },
                "identifier": "perl-lsp",
                "previousResultId": null
            })))
        });

        std::thread::sleep(Duration::from_millis(50));
        {
            let documents = server.documents.lock();
            let document = documents.get(uri).ok_or("missing open document")?;
            document.generation.fetch_add(1, Ordering::SeqCst);
        }
        drop(workspace_guard);

        let report = handle
            .join()
            .map_err(|_| std::io::Error::other("diagnostic worker panicked"))??
            .ok_or("stale pull diagnostic must return an empty full report")?;
        assert_eq!(
            report,
            json!({"kind": "full", "items": []}),
            "input that hits the boundary: current_gen != gen_at_snapshot"
        );
        assert_eq!(
            report.get("kind").and_then(serde_json::Value::as_str),
            Some("full"),
            "stale pull diagnostic must return a full report"
        );
        let items = report
            .get("items")
            .and_then(serde_json::Value::as_array)
            .ok_or("stale pull diagnostic report must include items")?;
        assert!(items.is_empty(), "input that hits the boundary: current_gen != gen_at_snapshot");
        assert!(
            report.get("resultId").is_none(),
            "stale pull diagnostic must not cache a result id"
        );
        Ok(())
    }

    /// Positive control: a valid URI for a document that was never opened must
    /// return `Ok({"kind":"full","items":[]})` — genuinely-no-diagnostics is
    /// correct and must NOT be conflated with the error cases above.
    #[test]
    fn pull_diagnostic_valid_uri_unopened_returns_empty_full_report()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::new();
        let result = server.test_handle_document_diagnostic(Some(
            json!({ "textDocument": { "uri": "file:///never_opened.pl" } }),
        ));
        assert!(result.is_ok(), "valid URI for unopened file must return Ok; got: {:?}", result);
        let value = result?.unwrap_or_default();
        assert_eq!(
            value["kind"].as_str(),
            Some("full"),
            "report kind must be 'full'; got: {value:?}"
        );
        let items = value["items"].as_array().ok_or("report must have an items array")?;
        assert!(
            items.is_empty(),
            "report items must be empty for an unopened file; got: {value:?}"
        );
        Ok(())
    }

    /// #13304: switching the critic off must not delete ordinary core rows on
    /// the push path either. PL603 is a core shell-injection warning that
    /// carries a critic overlap observation (#11918) purely so a merged logical
    /// row can replace it when the critic runs. A `Disabled` accepted state is
    /// publishable but evaluates nothing, so a transport that surrenders
    /// carriers on publishability alone silently drops a security diagnostic.
    #[test]
    fn disabled_critic_state_retains_core_overlap_carrier_rows_on_push() {
        let (server, _buf) = make_server_with_capture();
        server.test_configure_critic_engine(perl_lsp_rs_core::config::CriticEngine::Native);
        server.test_configure_perlcritic(false, 3, None);
        let uri = "file:///disabled_carrier_push.pl";
        server
            .test_handle_did_open(Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": "my $path = 'f.txt';
system($path);
"
                }
            })))
            .expect("did_open must succeed");

        let report = server
            .test_handle_document_diagnostic(Some(json!({ "textDocument": { "uri": uri } })))
            .expect("document diagnostic must succeed")
            .unwrap_or_default();
        let codes: Vec<String> = report["items"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|row| row["code"].as_str().map(str::to_string))
            .collect();

        assert!(
            codes.iter().any(|code| code == "PL603"),
            "disabling the critic must not delete the core PL603 security row; got: {codes:?}"
        );
    }

    /// The finalization law, pinned directly (#12067 review).
    ///
    /// This is the cheapest proof of the transaction; the transport tests then
    /// prove the transports actually route through it. It replaces the semantic
    /// distinctions the retired `NativeCriticContribution` enum used to carry.
    #[test]
    fn finalize_pending_critic_matrix() {
        // `system($path)` gives a core PL603 security row that also declares a
        // critic overlap observation, so carrier survival is observable.
        const SOURCE: &str = "my $path = 'f.txt';
system($path);
";

        fn core_rows(server: &LspServer, uri: &str) -> Vec<InternalDiagnostic> {
            let documents = server.documents_guard();
            let doc = server.get_document(&documents, uri).expect("open document");
            let parsed = doc.current_parsed().expect("parsed");
            let ast = parsed.ast().expect("ast");
            DiagnosticsProvider::new().get_diagnostics(
                ast,
                &parsed.parse_errors_arc(),
                &doc.text,
                None,
            )
        }

        fn evaluate_with(
            server: &LspServer,
            uri: &str,
            diagnostics: &[InternalDiagnostic],
            snapshot: AcceptedCriticSnapshot,
        ) -> PendingCriticContribution {
            let documents = server.documents_guard();
            let doc = server.get_document(&documents, uri).expect("open document");
            let parsed = doc.current_parsed().expect("parsed");
            let ast = std::sync::Arc::clone(parsed.ast().expect("ast"));
            let text = doc.text.clone();
            let generation = doc.current_generation();
            drop(documents);
            server.evaluate_native_critic(
                &ast,
                &text,
                uri,
                critic_source_identity_for(uri, generation),
                snapshot,
                diagnostics,
                None,
            )
        }

        fn evaluate(
            server: &LspServer,
            uri: &str,
            diagnostics: &[InternalDiagnostic],
        ) -> PendingCriticContribution {
            evaluate_with(server, uri, diagnostics, server.capture_accepted_critic(uri))
        }

        fn open(uri: &str, enabled: bool) -> LspServer {
            let (server, _buf) = make_server_with_capture();
            server.test_configure_critic_engine(perl_lsp_rs_core::config::CriticEngine::Native);
            server.test_configure_native_critic_profile("strict");
            server.test_configure_perlcritic(enabled, 3, None);
            server
                .test_handle_did_open(Some(json!({
                    "textDocument": {
                        "uri": uri, "languageId": "perl", "version": 1, "text": SOURCE
                    }
                })))
                .expect("did_open");
            server
        }

        let has_native = |rows: &[InternalDiagnostic]| {
            rows.iter().any(|d| d.code.as_deref().is_some_and(|c| c.starts_with("native.")))
        };
        let has_pl603 =
            |rows: &[InternalDiagnostic]| rows.iter().any(|d| d.code.as_deref() == Some("PL603"));

        // Row 1: publishable native + current subject -> commit.
        let server = open("file:///fin_a.pl", true);
        let mut rows = core_rows(&server, "file:///fin_a.pl");
        assert!(has_pl603(&rows), "fixture must emit the core PL603 carrier");
        let pending = evaluate(&server, "file:///fin_a.pl", &rows);
        assert!(server.finalize_pending_critic(&mut rows, pending), "current subject is reusable");
        assert!(has_native(&rows), "a current publishable run must commit its rows");

        // Row 2: publishable native, subject moves before the boundary -> withhold.
        let server = open("file:///fin_b.pl", true);
        let mut rows = core_rows(&server, "file:///fin_b.pl");
        let pending = evaluate(&server, "file:///fin_b.pl", &rows);
        server.test_configure_perlcritic(true, 5, None);
        assert!(
            !server.finalize_pending_critic(&mut rows, pending),
            "a moved subject must not be reusable"
        );
        assert!(!has_native(&rows), "a moved subject must commit no native rows");
        assert!(has_pl603(&rows), "core rows must survive a moved subject");

        // Row 3: disabled accepted state, current -> commits nothing, keeps core
        // rows, and remains a reusable subject. This is the PL603 regression row.
        let server = open("file:///fin_c.pl", false);
        let mut rows = core_rows(&server, "file:///fin_c.pl");
        let pending = evaluate(&server, "file:///fin_c.pl", &rows);
        assert!(
            server.finalize_pending_critic(&mut rows, pending),
            "a current disabled subject is still a current subject"
        );
        assert!(!has_native(&rows), "a disabled run evaluates nothing");
        assert!(has_pl603(&rows), "a disabled critic must not delete core security rows");

        // Row 4: disabled, then the subject moves -> not reusable, core intact.
        let server = open("file:///fin_d.pl", false);
        let mut rows = core_rows(&server, "file:///fin_d.pl");
        let pending = evaluate(&server, "file:///fin_d.pl", &rows);
        server.test_configure_perlcritic(true, 3, None);
        assert!(
            !server.finalize_pending_critic(&mut rows, pending),
            "enabling the critic must invalidate a disabled subject"
        );
        assert!(has_pl603(&rows), "core rows must survive a moved disabled subject");

        // Row 5: the subject is current at the boundary, but the run itself is
        // unpublishable. Arranged without touching production: move the policy
        // so the service settles the run Stale, then restore it so finalization
        // sees a current subject. This proves the run disposition is consulted
        // independently of the final snapshot gate.
        let server = open("file:///fin_e.pl", true);
        let mut rows = core_rows(&server, "file:///fin_e.pl");
        let snapshot = server.capture_accepted_critic("file:///fin_e.pl");
        server.test_configure_perlcritic(true, 5, None);
        let pending = evaluate_with(&server, "file:///fin_e.pl", &rows, snapshot);
        assert!(
            !pending.run.is_publishable(),
            "moving the policy during evaluation must settle the run unpublishable"
        );
        server.test_configure_perlcritic(true, 3, None);
        assert!(
            !server.finalize_pending_critic(&mut rows, pending),
            "a current subject cannot make an unpublishable run reusable"
        );
        assert!(!has_native(&rows), "an unpublishable run must commit no native rows");
        assert!(has_pl603(&rows), "an unpublishable run must surrender no core carriers");
    }

    /// Full-range code-action params for a freshly opened perl document.
    fn code_action_params(uri: &str) -> Value {
        json!({
            "textDocument": { "uri": uri },
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 50, "character": 0 },
            },
            "context": { "diagnostics": [] },
        })
    }

    #[test]
    fn native_critic_code_actions_use_native_source_not_perl_critic() {
        // On the default native engine, critic quick-fixes must carry the
        // diagnostic identity the publish path emits — `source: perl-lsp`,
        // never the external tool's `Perl::Critic` brand. This is the #3276
        // native-product-surface leak: the code-action handler previously ran
        // the legacy analyzer unconditionally and hardcoded
        // `source: "Perl::Critic"`. Since the #5088 transport collapse now
        // retires twin-covered native spellings on push and pull alike
        // (#17241), the publish identity for require-use-strict is the
        // built-in PL100 row, and the action embeds that same identity.
        let (server, _buf) = make_server_with_capture();
        server.test_configure_critic_engine(perl_lsp_rs_core::config::CriticEngine::Native);
        server.test_configure_native_critic_profile("strict");
        let uri = "file:///native_critic_code_action.pl";
        server
            .test_handle_did_open(Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": "my $x = 1;\nprint $x;\n"
                }
            })))
            .expect("did_open must succeed");

        let result = server
            .test_handle_code_action(Some(code_action_params(uri)))
            .expect("code_action must succeed")
            .unwrap_or_default();
        let text = result.to_string();

        // The brand must never appear anywhere in the native response.
        assert!(
            !text.contains("Perl::Critic"),
            "native engine code actions must NOT leak the Perl::Critic brand; got: {text}"
        );
        assert!(
            !text.contains("TestingAndDebugging::RequireUseStrict"),
            "native engine code actions must NOT leak the legacy policy spelling; got: {text}"
        );

        // Structural check: SOME code action must carry an embedded diagnostic
        // whose `code` and `source` line up on the same object with the
        // identity the publish path emits for the strict fact — the built-in
        // PL100 row after the transport collapse. A loose whole-response
        // substring match would pass even if the code and source landed on two
        // different actions.
        let actions = result.as_array().cloned().unwrap_or_default();
        let has_published_identity = actions.iter().any(|a| {
            a["diagnostics"].as_array().is_some_and(|diags| {
                diags.iter().any(|d| {
                    d["code"].as_str() == Some("PL100") && d["source"].as_str() == Some("perl-lsp")
                })
            })
        });
        assert!(
            has_published_identity,
            "a code action must carry the published strict identity (PL100) AND source `perl-lsp` on the SAME diagnostic; got: {text}"
        );
    }

    /// #13304: the action transport must present the SAME logical row as the
    /// diagnostic transports.
    ///
    /// Two properties are proven at once. First, reaching this assertion at all
    /// proves the runtime document guard was released before the native critic
    /// run: `native_critic_code_actions` re-acquires `documents_guard()` to
    /// revalidate the accepted generation, so an implementation that still held
    /// the guard across the service call (the state this repaired) deadlocks
    /// here instead of returning. Second, the action's embedded diagnostic must
    /// carry the normalized public identity — code, severity and message — that
    /// the pull report publishes, not producer-local fields, or a client cannot
    /// associate the fix with the problem it resolves.
    #[test]
    fn native_critic_code_action_diagnostic_matches_the_published_row() {
        let (server, buf) = make_server_with_capture();
        server.test_configure_critic_engine(perl_lsp_rs_core::config::CriticEngine::Native);
        server.test_configure_native_critic_profile("strict");
        let uri = "file:///native_critic_action_parity.pl";
        server
            .test_handle_did_open(Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": "my $path = 'f.txt';\nmy $out = `ls`;\nmy $u;\nif ($u == undef) { print $u; }\nsystem($path);\nprint $out;\n"
                }
            })))
            .expect("did_open must succeed");

        let actions = server
            .test_handle_code_action(Some(code_action_params(uri)))
            .expect("code_action must succeed")
            .unwrap_or_default();

        let report = server
            .test_handle_document_diagnostic(Some(json!({
                "textDocument": { "uri": uri }
            })))
            .expect("document diagnostic must succeed")
            .unwrap_or_default();
        let published = report["items"]
            .as_array()
            .cloned()
            .or_else(|| report["diagnostics"].as_array().cloned())
            .unwrap_or_default();

        // Every diagnostic row an action embeds must exist, identically, in
        // the published set. The comparison is not limited to `native.*`
        // spellings: a transport-coincidence native fact that push and pull
        // collapse into its built-in twin (#5088, #17241) embeds the twin's
        // published identity, so client association holds for every row.
        let mut compared = 0usize;
        for action in actions.as_array().cloned().unwrap_or_default() {
            for embedded in action["diagnostics"].as_array().cloned().unwrap_or_default() {
                let Some(code) = embedded["code"].as_str() else { continue };
                let found = published.iter().find(|row| row["code"].as_str() == Some(code));
                assert!(
                    found.is_some(),
                    "action embedded row `{code}` has no published counterpart;                      published: {published:?}"
                );
                let Some(matching) = found else { continue };
                assert_eq!(
                    embedded["message"], matching["message"],
                    "action and published message must be the same normalized text for {code}"
                );
                assert_eq!(
                    embedded["severity"], matching["severity"],
                    "action and published severity must agree for {code}"
                );
                assert_eq!(
                    embedded["source"], matching["source"],
                    "action and published source must agree for {code}"
                );
                compared += 1;
            }
        }
        assert!(
            compared > 0,
            "the fixture must produce at least one action row to compare;              actions: {actions}"
        );

        // The push transport must publish the same normalized row: an embedded
        // PL100 message (with its appended suggestion) must appear verbatim in
        // the publishDiagnostics payload, not as the bare producer message.
        let push_text = capture_until(&buf, |output| output.contains("publishDiagnostics"));
        let embedded_pl100 = actions
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .flat_map(|action| action["diagnostics"].as_array().cloned().unwrap_or_default())
            .find(|row| row["code"].as_str() == Some("PL100"))
            .expect("fixture must embed a PL100 action row");
        assert!(
            push_text.contains(&embedded_pl100["message"].to_string()),
            "push payload must carry the embedded PL100 message verbatim; got: {push_text}"
        );
    }

    #[test]
    fn deprecated_engine_value_cannot_select_the_legacy_analyzer_for_code_actions() {
        // Same ruling on the action transport: the deprecated raw value cannot
        // select a second evaluator, so no action may carry the external
        // `Perl::Critic` brand or a legacy policy name. Before the cutover this
        // path ran `BuiltInAnalyzer` directly and emitted both.
        let (server, _buf) = make_server_with_capture();
        server.test_configure_critic_engine(perl_lsp_rs_core::config::CriticEngine::Legacy);
        server.test_configure_native_critic_profile("strict");
        let uri = "file:///deprecated_engine_code_action.pl";
        server
            .test_handle_did_open(Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": "my $x = 1;\nprint $x;\nsub f { return 1; print 2; }\n"
                }
            })))
            .expect("did_open must succeed");
        // The liveness probe is a twin-less-on-this-severity native fact
        // (#17241): `native.common.unreachable_code` survives the transport
        // collapse beside its Hint-severity PL406 twin and carries a Safe fix,
        // so the native service's own action row stays observable on the wire.

        let result = server
            .test_handle_code_action(Some(code_action_params(uri)))
            .expect("code_action must succeed")
            .unwrap_or_default();
        let text = result.to_string();

        assert!(
            !text.contains("Perl::Critic"),
            "a deprecated raw engine value must not brand actions with Perl::Critic; got: {text}"
        );
        assert!(
            !text.contains("TestingAndDebugging::RequireUseStrict"),
            "a deprecated raw engine value must not select the legacy analyzer; got: {text}"
        );
        let actions = result.as_array().cloned().unwrap_or_default();
        let native_action = actions.iter().any(|action| {
            action["diagnostics"].as_array().is_some_and(|diags| {
                diags.iter().any(|d| {
                    d["code"].as_str().is_some_and(|c| c.starts_with("native."))
                        && d["source"].as_str() == Some("perl-lsp")
                })
            })
        });
        assert!(native_action, "the native service must still supply the action rows; got: {text}");
    }

    fn native_critic_quickfixes_for_code<'a>(actions: &'a [Value], code: &str) -> Vec<&'a Value> {
        actions
            .iter()
            .filter(|action| {
                action.get("kind").and_then(Value::as_str) == Some("quickfix")
                    && action.get("diagnostics").and_then(Value::as_array).is_some_and(|diags| {
                        diags
                            .iter()
                            .any(|diag| diag.get("code").and_then(Value::as_str) == Some(code))
                    })
            })
            .collect()
    }

    fn open_native_critic_document(server: &LspServer, uri: &str, text: &str) {
        server.test_configure_critic_engine(perl_lsp_rs_core::config::CriticEngine::Native);
        server.test_configure_native_critic_profile("strict");
        server
            .test_handle_did_open(Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": text,
                }
            })))
            .expect("did_open must succeed");
    }

    #[test]
    fn native_critic_shadowed_lexical_suggested_fix_is_not_a_quickfix() {
        let (server, _buf) = make_server_with_capture();
        let uri = "file:///native_critic_shadowed_lexical_code_action.pl";
        let text = "use strict;\nuse warnings;\nmy $value = 1;\n{ my $value = 2; print $value; }\nprint $value;\n";
        open_native_critic_document(&server, uri, text);

        let result = server
            .test_handle_code_action(Some(code_action_params(uri)))
            .expect("code_action must succeed")
            .unwrap_or_default();
        let actions = result.as_array().cloned().unwrap_or_default();
        let quickfixes =
            native_critic_quickfixes_for_code(&actions, "native.variables.shadowed_lexical");

        assert!(
            quickfixes.is_empty(),
            "Suggested shadowed_lexical fixes must not surface as quickfixes; got: {result}"
        );
    }

    #[test]
    fn native_critic_duplicate_parameter_suggested_fix_is_not_a_quickfix() {
        let (server, _buf) = make_server_with_capture();
        let uri = "file:///native_critic_duplicate_parameter_code_action.pl";
        let text = "use strict;\nuse warnings;\nsub helper($arg, $arg) { return $arg; }\n";
        open_native_critic_document(&server, uri, text);

        let result = server
            .test_handle_code_action(Some(code_action_params(uri)))
            .expect("code_action must succeed")
            .unwrap_or_default();
        let actions = result.as_array().cloned().unwrap_or_default();
        let quickfixes =
            native_critic_quickfixes_for_code(&actions, "native.variables.duplicate_parameter");

        assert!(
            quickfixes.is_empty(),
            "Suggested duplicate_parameter fixes must not surface as quickfixes; got: {result}"
        );
    }

    #[test]
    fn native_critic_require_use_strict_safe_fix_remains_a_quickfix() {
        let (server, _buf) = make_server_with_capture();
        let uri = "file:///native_critic_require_use_strict_code_action.pl";
        let text = "my $x = 1;\nprint $x;\n";
        open_native_critic_document(&server, uri, text);

        let result = server
            .test_handle_code_action(Some(code_action_params(uri)))
            .expect("code_action must succeed")
            .unwrap_or_default();
        let actions = result.as_array().cloned().unwrap_or_default();
        // The safe fix keeps its one-click surface; since the transport
        // collapse (#5088, #17241) retires the twin-covered native spelling on
        // every surface, the quickfix embeds the published built-in twin
        // resolved through the owning identity registry.
        let published_code = perl_lsp_rs_core::tooling::perl_critic::CriticIdentityRegistry::
unambiguous_builtin_alias_code("native.testing.require_use_strict")
            .expect("require_use_strict has one reviewed built-in alias");
        let quickfixes = native_critic_quickfixes_for_code(&actions, published_code);

        assert_eq!(
            quickfixes.len(),
            1,
            "Safe require_use_strict fixes must remain one-click quickfixes; got: {result}"
        );
        assert!(
            quickfixes[0].get("edit").is_some(),
            "require_use_strict quickfix must include a workspace edit: {result}"
        );
    }

    #[cfg(feature = "workspace")]
    fn stale_dead_code_indexed_source() -> &'static str {
        "package StaleDeadUnused;\nsub stale_unused_sub { }\n1;\n"
    }

    #[cfg(feature = "workspace")]
    fn stale_dead_code_used_source() -> &'static str {
        "package StaleDeadUnused;\nsub stale_unused_sub { } stale_unused_sub();\n1;\n"
    }

    #[cfg(feature = "workspace")]
    fn make_document_index_stale_for_diagnostics(
        server: &LspServer,
        uri: &str,
        indexed_text: &str,
        updated_text: &str,
        capture: Option<&StdArc<parking_lot::Mutex<Vec<u8>>>>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        server.test_apply_did_open(uri, indexed_text, 1)?;
        if let Some(buf) = capture {
            wait_for_published_diagnostics(buf, uri)?;
        }
        server
            .test_index_file_in_building_state(uri, indexed_text)
            .map_err(std::io::Error::other)?;
        server.test_simulate_indexing_complete();
        server
            .test_replace_document_without_index(uri, updated_text, 2)
            .map_err(std::io::Error::other)?;

        assert!(
            server.workspace_index_stale_for_document(uri),
            "test setup must leave the open document newer than the workspace index"
        );
        assert!(
            server.workspace_index_stale_for_any_open_document(),
            "test setup must leave at least one edited open document stale"
        );

        Ok(())
    }

    /// Sole owner of the `publishDiagnostics` method literal in this test
    /// module -- a call-site ratchet counts occurrences of it in this file, so
    /// a test that needs to recognize a published frame calls this rather than
    /// spelling the marker out again.
    fn latest_published_diagnostics<'a>(text: &'a str, uri: &str) -> Option<&'a str> {
        let marker = "\"method\":\"textDocument/publishDiagnostics\"";
        let uri_key = format!("\"uri\":\"{uri}\"");
        let mut remaining = text;
        let mut latest = None;

        while let Some(header_start) = remaining.find("Content-Length:") {
            let Some(after_header) = remaining.get(header_start + "Content-Length:".len()..) else {
                break;
            };
            let Some((header, body)) = after_header.split_once("\r\n\r\n") else {
                break;
            };
            let Some(length_text) = header.lines().next() else {
                break;
            };
            let Ok(length) = length_text.trim().parse::<usize>() else {
                break;
            };
            let body_bytes = body.as_bytes();
            let Some(frame_bytes) = body_bytes.get(..length) else {
                break;
            };
            let Some(rest) = body_bytes.get(length..) else {
                break;
            };
            let Ok(frame) = std::str::from_utf8(frame_bytes) else {
                break;
            };
            if frame.contains(marker) && frame.contains(&uri_key) {
                latest = Some(frame);
            }
            let Ok(next) = std::str::from_utf8(rest) else {
                break;
            };
            remaining = next;
        }

        latest
    }

    #[cfg(feature = "workspace")]
    fn wait_for_published_diagnostics(
        buf: &StdArc<parking_lot::Mutex<Vec<u8>>>,
        uri: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let text = String::from_utf8_lossy(&buf.lock()).into_owned();
            if latest_published_diagnostics(&text, uri).is_some() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(
                    format!("timed out waiting for publishDiagnostics frame for {uri}").into()
                );
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[cfg(feature = "workspace")]
    fn pull_diagnostic_codes(report: &Value) -> Vec<String> {
        report
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|diag| diag.get("code").and_then(Value::as_str).map(str::to_string))
            .collect()
    }

    /// Regression (#5016 item 2): stale workspace index must not drive
    /// `detect_dead_code` on the pull diagnostic path.
    #[cfg(feature = "workspace")]
    #[test]
    fn pull_diagnostic_skips_stale_workspace_dead_code_tier()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        // Coordinate-bearing diagnostics require the server-owned encoding
        // authority, which only exists inside an initialized session.
        server.handle_initialize(Some(json!({"capabilities": {}})))?;
        let uri = "file:///workspace/stale_dead_code_pull.pl";
        make_document_index_stale_for_diagnostics(
            &server,
            uri,
            stale_dead_code_indexed_source(),
            stale_dead_code_used_source(),
            None,
        )?;

        let report = server
            .test_handle_document_diagnostic(Some(json!({
                "textDocument": { "uri": uri }
            })))?
            .ok_or("pull diagnostic must return a report")?;
        let codes = pull_diagnostic_codes(&report);
        assert!(
            !codes.iter().any(|code| code == "dead-code-subroutine"),
            "stale workspace index must not emit dead-code diagnostics from outdated symbols: {codes:?}"
        );

        Ok(())
    }

    /// Positive control (#5016 item 2): fresh workspace index still reports
    /// unused subroutines via `detect_dead_code` on the publish path.
    #[cfg(feature = "workspace")]
    #[test]
    fn publish_diagnostic_reports_dead_code_when_workspace_index_is_fresh()
    -> Result<(), Box<dyn std::error::Error>> {
        let (server, buf) = make_server_with_capture();
        let uri = "file:///workspace/fresh_dead_code_publish.pl";
        let source = stale_dead_code_indexed_source();
        server.test_apply_did_open(uri, source, 1)?;
        wait_for_published_diagnostics(&buf, uri)?;
        server.test_index_file_in_building_state(uri, source).map_err(std::io::Error::other)?;
        server.test_simulate_indexing_complete();

        buf.lock().clear();
        // #18774's identical-content law suppresses an outbound frame whose
        // diagnostics array is byte-identical to the last committed one. This
        // test's claim is about the dead-code diagnostic the publish route
        // produces, so it needs the frame itself: detach the committed ledger
        // so the publish reaches the wire unconditionally.
        server.test_clear_committed_push_diagnostics();
        server.publish_diagnostics(uri);
        wait_for_published_diagnostics(&buf, uri)?;
        drop(server);

        let text = String::from_utf8(buf.lock().clone())?;
        assert!(
            text.contains("dead-code-subroutine"),
            "fresh workspace index should publish dead-code-subroutine; got: {text:?}"
        );

        Ok(())
    }

    /// Regression (#5016 item 2): stale workspace index must not drive
    /// `detect_dead_code` on the publish diagnostic path.
    #[cfg(feature = "workspace")]
    #[test]
    fn publish_diagnostic_skips_stale_workspace_dead_code_tier()
    -> Result<(), Box<dyn std::error::Error>> {
        let (server, buf) = make_server_with_capture();
        let uri = "file:///workspace/stale_dead_code_publish.pl";
        make_document_index_stale_for_diagnostics(
            &server,
            uri,
            stale_dead_code_indexed_source(),
            stale_dead_code_used_source(),
            Some(&buf),
        )?;

        buf.lock().clear();
        server.publish_diagnostics(uri);
        wait_for_published_diagnostics(&buf, uri)?;
        drop(server);

        let text = String::from_utf8(buf.lock().clone())?;
        let latest = latest_published_diagnostics(&text, uri)
            .ok_or("stale publish regression must emit a target diagnostic frame")?;
        assert!(
            !latest.contains("dead-code-subroutine"),
            "latest stale-target publish must not contain dead-code diagnostics: {latest:?}"
        );

        Ok(())
    }

    /// Regression: workspace-wide dead-code analysis must not publish from a
    /// fresh target URI while another edited open document is stale.
    #[cfg(feature = "workspace")]
    #[test]
    fn publish_diagnostic_skips_dead_code_when_other_open_document_is_stale()
    -> Result<(), Box<dyn std::error::Error>> {
        let (server, buf) = make_server_with_capture();
        let target_uri = "file:///workspace/fresh_target_dead_code_publish.pl";
        let contributor_uri = "file:///workspace/stale_contributor_dead_code_publish.pl";
        let target_source = stale_dead_code_indexed_source();

        server.test_apply_did_open(target_uri, target_source, 1)?;
        wait_for_published_diagnostics(&buf, target_uri)?;
        server
            .test_index_file_in_building_state(target_uri, target_source)
            .map_err(std::io::Error::other)?;
        server.test_simulate_indexing_complete();

        make_document_index_stale_for_diagnostics(
            &server,
            contributor_uri,
            stale_dead_code_indexed_source(),
            stale_dead_code_used_source(),
            Some(&buf),
        )?;

        buf.lock().clear();
        server.publish_diagnostics(target_uri);
        wait_for_published_diagnostics(&buf, target_uri)?;
        drop(server);

        let text = String::from_utf8(buf.lock().clone())?;
        let latest = latest_published_diagnostics(&text, target_uri)
            .ok_or("stale contributor regression must emit a target diagnostic frame")?;
        assert!(
            !latest.contains("dead-code-subroutine"),
            "latest target publish must suppress stale-contributor dead-code diagnostics: {latest:?}"
        );

        Ok(())
    }

    // ------------------------------------------------------------------
    // #9131 recurrence: the negotiated String | MarkupContent message
    // union must survive syntax-only and merged document-pull
    // serialization without string-only coercion. Reintroducing an
    // `as_str().unwrap_or("")` recovery on the union flips the
    // markup-capable assertions below to `""` and fails them.
    // ------------------------------------------------------------------

    const MESSAGE_UNION_PARSE_ERROR_DOCUMENT: &str = "sub broken {\n";

    fn message_union_server(
        tuning: perl_lsp_rs_core::runtime::tuning::RuntimeTuning,
        markup_message_support: bool,
    ) -> LspServer {
        let (server, _buffer) = make_server_with_capture_and_tuning(tuning);
        let capabilities = if markup_message_support {
            json!({
                "textDocument": { "diagnostic": { "markupMessageSupport": true } }
            })
        } else {
            json!({})
        };
        server
            .test_handle_initialize_dispatch(Some(json!({
                "processId": 1,
                "capabilities": capabilities,
            })))
            .expect("initialize should succeed");
        let _ = server.test_handle_initialized_dispatch();
        server
    }

    fn message_union_uri(name: &str) -> String {
        if cfg!(windows) { format!("file:///C:/tmp/{name}") } else { format!("file:///tmp/{name}") }
    }

    fn syntax_only_pull_items(markup_message_support: bool) -> Vec<Value> {
        let mut tuning = perl_lsp_rs_core::runtime::tuning::RuntimeTuning::normal_defaults();
        tuning.diagnostic_mode = perl_lsp_rs_core::runtime::tuning::DiagnosticMode::SyntaxOnly;
        let server = message_union_server(tuning, markup_message_support);
        let uri = message_union_uri("9131_syntax_only.pl");
        server
            .test_apply_did_open(&uri, MESSAGE_UNION_PARSE_ERROR_DOCUMENT, 1)
            .expect("didOpen should succeed");
        let report = server
            .test_handle_document_diagnostic(Some(json!({
                "textDocument": { "uri": uri },
            })))
            .expect("syntax-only document pull should not error");
        let items = report
            .and_then(|r| r.get("items").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        assert!(!items.is_empty(), "syntax-only pull must report parse errors; got {items:?}");
        items
    }

    /// Workspace pull must honor SyntaxOnly exactly like push and
    /// document pull (#17332): parse errors survive, the semantic /
    /// module-resolution stack does not run, and no reusable resultId is
    /// minted under the reduced subject.
    #[test]
    fn workspace_pull_syntax_only_reports_parse_errors_only()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut tuning = perl_lsp_rs_core::runtime::tuning::RuntimeTuning::normal_defaults();
        tuning.diagnostic_mode = perl_lsp_rs_core::runtime::tuning::DiagnosticMode::SyntaxOnly;
        let server = message_union_server(tuning, false);
        let broken_uri = message_union_uri("17332_ws_syntax_only_broken.pl");
        let missing_uri = message_union_uri("17332_ws_syntax_only_missing.pl");
        server.test_apply_did_open(&broken_uri, MESSAGE_UNION_PARSE_ERROR_DOCUMENT, 1)?;
        server.test_apply_did_open(
            &missing_uri,
            "use strict;\nuse Local::Missing;\nprint Local::Missing::helper(), \"\\n\";\n",
            1,
        )?;

        let report = server
            .handle_workspace_diagnostic(Some(json!({ "previousResultIds": [] })))?
            .ok_or("syntax-only workspace pull response missing")?;
        let rows = report["items"].as_array().ok_or("workspace pull items missing")?;
        let row_for = |uri: &str| {
            rows.iter().find(|row| {
                row["uri"].as_str().is_some_and(|u| {
                    u == uri || server.normalize_uri_key(u) == server.normalize_uri_key(uri)
                })
            })
        };
        let codes_for = |row: &Value| -> Vec<String> {
            row["items"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item["code"].as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };

        let broken_row = row_for(&broken_uri).ok_or("broken document row missing")?;
        assert_eq!(broken_row["kind"], "full");
        assert!(
            codes_for(broken_row).iter().any(|code| code == DiagnosticCode::ParseError.as_str()),
            "syntax-only workspace pull must keep parse errors: {broken_row}"
        );

        let missing_row = row_for(&missing_uri).ok_or("missing-module document row missing")?;
        assert_eq!(missing_row["kind"], "full");
        assert!(
            missing_row.get("resultId").is_none(),
            "syntax-only workspace pull must not mint a reusable resultId: {missing_row}"
        );
        let missing_codes = codes_for(missing_row);
        assert!(
            !missing_codes.iter().any(|code| code == "PL701"),
            "syntax-only workspace pull must skip module resolution: {missing_row}"
        );

        // Control: the same fixture under normal tuning does emit PL701, so
        // the absence above is the gate and not a dead fixture.
        let control = message_union_server(
            perl_lsp_rs_core::runtime::tuning::RuntimeTuning::normal_defaults(),
            false,
        );
        let control_uri = message_union_uri("17332_ws_syntax_only_missing.pl");
        control.test_apply_did_open(
            &control_uri,
            "use strict;\nuse Local::Missing;\nprint Local::Missing::helper(), \"\\n\";\n",
            1,
        )?;
        let control_report = control
            .handle_workspace_diagnostic(Some(json!({ "previousResultIds": [] })))?
            .ok_or("control workspace pull response missing")?;
        assert!(
            control_report.to_string().contains("PL701"),
            "control workspace pull must emit PL701: {control_report}"
        );
        Ok(())
    }

    /// Syntax-only mode must still publish canonical regex findings (#7024).
    ///
    /// Before retention a nested quantifier reached this mode as a parser `Advisory`
    /// inside `parse_errors`, which syntax-only publishes. A `RetainedRegexSession`
    /// suppresses that legacy scan, so projecting the retained table here is what keeps
    /// the finding from disappearing for anyone running `--diagnostic-mode syntax-only`.
    ///
    /// Measured with the session active and no projection, `parse_errors` for this
    /// document is empty; without the session it carries exactly one advisory.
    /// The AST-less path must not invent findings whose truth it cannot know (#7024).
    ///
    /// Retaining geometry across a fatal parse leaves no pragma environment, since that
    /// is built from the tree. Deriving the language profile from a *default*
    /// environment asserted `utf8` was off, so a valid non-ASCII capture under
    /// `use utf8;` published `PL1006` — a warning about correct code, caused only by an
    /// unrelated syntax failure elsewhere in the file. Measured before the fix, this
    /// document published `["PL001", "PL1006"]`.
    ///
    /// The profile now reports `Unknown`, which is what is actually true, and the
    /// analyzer withholds the profile-dependent findings while keeping the ones that do
    /// not depend on it.
    #[test]
    fn a_fatal_parse_does_not_invent_profile_dependent_findings() {
        let source = format!("use utf8;\nmy $re = qr/(?<café>x)/;\n{}\n", "if (1) {".repeat(3000));
        let tuning = perl_lsp_rs_core::runtime::tuning::RuntimeTuning::normal_defaults();
        let server = message_union_server(tuning, false);
        let uri = message_union_uri("7024_fatal_parse_utf8.pl");
        server.test_apply_did_open(&uri, &source, 1).expect("didOpen should succeed");
        let report = server
            .test_handle_document_diagnostic(Some(json!({ "textDocument": { "uri": uri } })))
            .expect("pull should not error");
        let items = report
            .and_then(|r| r.get("items").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        let codes: Vec<&str> =
            items.iter().filter_map(|i| i.get("code").and_then(Value::as_str)).collect();

        // Control: the path is live, so absence below is withholding rather than silence.
        assert!(codes.contains(&"PL001"), "the parse error must still publish: {codes:?}");
        assert!(
            !codes.contains(&"PL1006"),
            "a valid capture under `use utf8` must not warn after a fatal parse: {codes:?}"
        );
    }

    /// The AST-less pull path must render remediation exactly as the AST path does.
    ///
    /// `to_lsp_diagnostic` appends the catalog `context_hint` *and* the suggestion, and
    /// the projection initializes that suggestion from the same hint — so routing
    /// canonical findings through it printed the identical paragraph twice, once behind
    /// a 💡 and once behind "Suggestion:". The AST paths use the context-aware
    /// conversion and render it once.
    #[test]
    fn a_fatal_parse_renders_remediation_like_the_ast_path() {
        let backtracking = "my $re = qr/(a+)+b/;\n";
        let fatal = format!("{backtracking}{}\n", "if (1) {".repeat(3000));

        let message_for = |text: &str, name: &str| -> String {
            let tuning = perl_lsp_rs_core::runtime::tuning::RuntimeTuning::normal_defaults();
            let server = message_union_server(tuning, false);
            let uri = message_union_uri(name);
            server.test_apply_did_open(&uri, text, 1).expect("didOpen should succeed");
            let report = server
                .test_handle_document_diagnostic(Some(json!({ "textDocument": { "uri": uri } })))
                .expect("pull should not error");
            report
                .and_then(|r| r.get("items").and_then(Value::as_array).cloned())
                .unwrap_or_default()
                .iter()
                .find(|item| item.get("code").and_then(Value::as_str) == Some("PL1000"))
                .and_then(|item| item.get("message").and_then(Value::as_str))
                .unwrap_or_default()
                .to_string()
        };

        let ast_message = message_for(backtracking, "7024_hint_ast.pl");
        let fatal_message = message_for(&fatal, "7024_hint_fatal.pl");

        // Control: both paths actually produced the finding, so equality below is not
        // two empty strings matching.
        assert!(!ast_message.is_empty(), "the AST path must publish PL1000");
        assert!(!fatal_message.is_empty(), "the fatal path must publish PL1000");
        assert_eq!(
            fatal_message, ast_message,
            "the AST-less path must render the same message as the AST path"
        );
    }

    /// A fatal parse must still publish its regex findings (#7024).
    ///
    /// Retaining the geometry in `finish(None)` is only half the route: the AST-less
    /// pull branches reported parse errors and stopped, so the retained table reached
    /// no client. With the legacy per-operator scan suppressed by the session, that
    /// finding was lost. Measured before the fix, this document published only
    /// `["PL001"]`.
    #[test]
    fn a_fatal_parse_still_publishes_canonical_regex_findings() {
        let source = format!("my $re = qr/(a+)+b/;\n{}\n", "if (1) {".repeat(3000));
        let tuning = perl_lsp_rs_core::runtime::tuning::RuntimeTuning::normal_defaults();
        let server = message_union_server(tuning, false);
        let uri = message_union_uri("7024_fatal_parse_regex.pl");
        server.test_apply_did_open(&uri, &source, 1).expect("didOpen should succeed");
        let report = server
            .test_handle_document_diagnostic(Some(json!({ "textDocument": { "uri": uri } })))
            .expect("pull should not error");
        let items = report
            .and_then(|r| r.get("items").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        let codes: Vec<&str> =
            items.iter().filter_map(|i| i.get("code").and_then(Value::as_str)).collect();

        // Control: the fatal parse error must still be reported, so this cannot pass by
        // having replaced one loss with another.
        assert!(codes.contains(&"PL001"), "the parse error must survive: {codes:?}");
        assert!(
            codes.contains(&"PL1000"),
            "the backtracking risk must survive a fatal parse: {codes:?}"
        );

        // The push path and the state-based pull branch carry the same fix, but are
        // NOT asserted here. Push publication can land asynchronously relative to the
        // parse in this harness — an assertion on it passed alone and failed in the
        // full suite — and the state branch was not reachable from any pull this
        // harness could drive. Both are proven only by symmetry with the text path
        // above, which is stated in the commit rather than implied by a green test.
    }

    #[test]
    fn syntax_only_pull_publishes_canonical_regex_findings() {
        const BACKTRACKING_DOCUMENT: &str = "my $re = qr/(a+)+b/;\n";

        let mut tuning = perl_lsp_rs_core::runtime::tuning::RuntimeTuning::normal_defaults();
        tuning.diagnostic_mode = perl_lsp_rs_core::runtime::tuning::DiagnosticMode::SyntaxOnly;
        let server = message_union_server(tuning, false);
        let uri = message_union_uri("7024_syntax_only_regex.pl");
        server.test_apply_did_open(&uri, BACKTRACKING_DOCUMENT, 1).expect("didOpen should succeed");
        let report = server
            .test_handle_document_diagnostic(Some(json!({
                "textDocument": { "uri": uri },
            })))
            .expect("syntax-only document pull should not error");
        let items = report
            .and_then(|r| r.get("items").and_then(Value::as_array).cloned())
            .unwrap_or_default();

        // Control: this document parses cleanly, so a passing assertion below cannot
        // be an artifact of some unrelated parse error carrying the finding.
        assert!(
            items.iter().all(|item| item.get("code").and_then(Value::as_str)
                != Some(DiagnosticCode::ParseError.as_str())),
            "fixture must not rely on a parse error: {items:?}"
        );
        let risk: Vec<_> = items
            .iter()
            .filter(|item| item.get("code").and_then(Value::as_str) == Some("PL1000"))
            .collect();
        assert_eq!(risk.len(), 1, "syntax-only must publish the backtracking risk: {items:?}");

        // Enrichment parity (#1773): a catalog-backed code keeps its documentation
        // link and structured metadata in this mode too, so a client does not see a
        // different shape for the same code depending on how the server was started.
        let item = risk[0];
        assert!(
            item.pointer("/codeDescription/href").and_then(Value::as_str).is_some(),
            "PL1000 must carry its catalog documentation link: {item:?}"
        );
        assert_eq!(
            item.pointer("/data/code").and_then(Value::as_str),
            Some("PL1000"),
            "PL1000 must carry structured data: {item:?}"
        );
    }

    #[test]
    fn syntax_only_pull_keeps_nonempty_string_message_without_markup() {
        let items = syntax_only_pull_items(false);
        assert_eq!(items.len(), 1, "exactly one parse error must be reported");
        let item = &items[0];
        assert_eq!(item["source"], "perl-lsp");
        assert_eq!(item["severity"], 1, "a parse error that blocks a clean parse is severity 1");
        let message = item["message"]
            .as_str()
            .expect("message must stay a JSON string when markup was not negotiated");
        assert!(!message.is_empty(), "string message must be non-empty");
    }

    #[test]
    fn syntax_only_pull_keeps_markupcontent_message_with_markup() {
        let string_items = syntax_only_pull_items(false);
        let markup_items = syntax_only_pull_items(true);
        assert_eq!(markup_items.len(), 1, "exactly one parse error must be reported");
        let item = &markup_items[0];

        let message = &item["message"];
        assert!(
            message.is_object(),
            "markup-capable syntax-only pull must keep the MarkupContent object; got {message}"
        );
        assert_eq!(message["kind"], "markdown");
        let value = message["value"].as_str().expect("MarkupContent.value must be a string");
        assert!(!value.is_empty(), "MarkupContent.value must be non-empty");

        // Absent markup metadata falls back to the wrapper carrying the
        // original message text, identical to the string-only transport.
        let string_message = string_items[0]["message"]
            .as_str()
            .expect("string-only run must keep a string message");
        assert_eq!(value, string_message, "message text must not change with capability state");

        // Count, code, severity, range, and source are capability-invariant.
        assert_eq!(item["severity"], string_items[0]["severity"]);
        assert_eq!(item["code"], string_items[0]["code"]);
        assert_eq!(item["source"], string_items[0]["source"]);
        assert_eq!(item["range"], string_items[0]["range"]);
    }

    #[test]
    fn merged_pull_internal_finding_keeps_message_union() {
        // Native findings now enter the typed report before the final serializer.
        // Exercise that production serializer's negotiated message union.
        let doc = crate::state::DocumentState::new("print 'hello';\n", 1);
        let server = LspServer::new();
        let finding = lsp_types::Diagnostic {
            range: lsp_types::Range::new(
                lsp_types::Position::new(0, 0),
                lsp_types::Position::new(0, 5),
            ),
            severity: Some(lsp_types::DiagnosticSeverity::WARNING),
            code: Some(lsp_types::NumberOrString::String(
                "native.testing.require_use_strict".to_string(),
            )),
            message: "9131 merged critic finding".to_string(),
            source: Some("perl-lsp".to_string()),
            ..Default::default()
        };

        let string_diag = server.lsp_diagnostic_to_json(&finding, &doc, "file:///test.pl", false);
        let string_message = string_diag["message"]
            .as_str()
            .expect("message must stay a JSON string when markup was not negotiated");
        assert!(!string_message.is_empty(), "string message must be non-empty");
        assert_eq!(string_message, finding.message);

        let markup_diag = server.lsp_diagnostic_to_json(&finding, &doc, "file:///test.pl", true);
        let message = &markup_diag["message"];
        assert!(
            message.is_object(),
            "markup-capable merged pull must keep the MarkupContent object; got {message}"
        );
        assert_eq!(message["kind"], "markdown");
        let value = message["value"].as_str().expect("MarkupContent.value must be a string");
        assert!(!value.is_empty(), "MarkupContent.value must be non-empty");
        assert_eq!(value, string_message, "message text must not change with capability state");

        // Count/code/severity/range/source invariants across capability states.
        assert_eq!(markup_diag["code"], string_diag["code"]);
        assert_eq!(markup_diag["severity"], string_diag["severity"]);
        assert_eq!(markup_diag["source"], string_diag["source"]);
        assert_eq!(markup_diag["range"], string_diag["range"]);
        assert_eq!(markup_diag["code"], "native.testing.require_use_strict");
    }

    // ── #18771 end-to-end: undefined methods and stray =cut reach the wire ──

    /// The Fixer-persona repro, over the real push path: a typo'd method call
    /// on a constructor-inferred receiver publishes exactly one PL306, the
    /// correctly-spelled sibling publishes none, and the stray-`=cut` file
    /// publishes PL412 on the `=cut` line.
    #[test]
    fn issue_18771_fixer_fixtures_reach_the_push_path() -> Result<(), Box<dyn std::error::Error>> {
        let typo_source = r#"package Inventory;
sub new { bless {}, shift }
sub find_sku { my ($self, $sku) = @_; return $sku; }
sub demo {
    my $inv = Inventory->new;
    $inv->find_skku('GIZMO-B');
}
"#;
        let control_source = typo_source.replace("find_skku", "find_sku");
        let stray_cut_source = "use strict;
sub before { 1 };
=cut
sub after { 2 }
";

        let (typo_server, typo_buf) = make_server_with_capture();
        let typo_uri = "file:///issue_18771_typo.pl";
        typo_server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": typo_uri, "languageId": "perl", "version": 1, "text": typo_source}
        })))?;
        typo_server.publish_diagnostics(typo_uri);
        drop(typo_server);
        let typo_text = String::from_utf8(typo_buf.lock().clone())?;
        let typo_frame = latest_published_diagnostics(&typo_text, typo_uri)
            .ok_or("typo fixture must publish diagnostics")?;
        let typo_items = serde_json::from_str::<Value>(typo_frame)?["params"]["diagnostics"]
            .as_array()
            .ok_or("typo frame must carry a diagnostics array")?
            .clone();
        let pl306_items: Vec<&Value> =
            typo_items.iter().filter(|item| item["code"].as_str() == Some("PL306")).collect();
        assert_eq!(
            pl306_items.len(),
            1,
            "the typo must publish exactly one PL306; got {typo_items:?}"
        );
        assert_eq!(pl306_items[0]["severity"], 2, "PL306 must publish as Warning (2)");
        assert!(
            pl306_items[0]["message"].as_str().is_some_and(|m| m.contains("find_skku")),
            "the warning must name the typo: {}",
            pl306_items[0]["message"]
        );

        let (control_server, control_buf) = make_server_with_capture();
        let control_uri = "file:///issue_18771_control.pl";
        control_server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": control_uri, "languageId": "perl", "version": 1, "text": control_source}
        })))?;
        control_server.publish_diagnostics(control_uri);
        drop(control_server);
        let control_text = String::from_utf8(control_buf.lock().clone())?;
        let control_frame = latest_published_diagnostics(&control_text, control_uri)
            .ok_or("control fixture must publish diagnostics")?;
        assert!(
            !control_frame.contains("PL306"),
            "the correctly-spelled call must not publish PL306: {control_frame}"
        );

        let (cut_server, cut_buf) = make_server_with_capture();
        let cut_uri = "file:///issue_18771_stray_cut.pl";
        cut_server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": cut_uri, "languageId": "perl", "version": 1, "text": stray_cut_source}
        })))?;
        cut_server.publish_diagnostics(cut_uri);
        drop(cut_server);
        let cut_text = String::from_utf8(cut_buf.lock().clone())?;
        let cut_frame = latest_published_diagnostics(&cut_text, cut_uri)
            .ok_or("stray-cut fixture must publish diagnostics")?;
        let cut_items = serde_json::from_str::<Value>(cut_frame)?["params"]["diagnostics"]
            .as_array()
            .ok_or("cut frame must carry a diagnostics array")?
            .clone();
        let pl412_items: Vec<&Value> =
            cut_items.iter().filter(|item| item["code"].as_str() == Some("PL412")).collect();
        assert_eq!(
            pl412_items.len(),
            1,
            "the lone =cut must publish exactly one PL412; got {cut_items:?}"
        );
        // The stray `=cut` is on line 3 (1-based); the published range start
        // character must fall on that line.
        let cut_line =
            pl412_items[0]["range"]["start"]["line"].as_u64().ok_or("PL412 must carry a line")?;
        assert_eq!(cut_line, 2, "PL412 must land on the =cut line (0-based): {pl412_items:?}");
        Ok(())
    }

    /// SyntaxOnly mode (latency-harness path) must stay lint-free: no PL306
    /// and no PL412 may appear even for the #18771 fixtures.
    #[test]
    fn issue_18771_lints_stay_out_of_syntax_only_mode() -> Result<(), Box<dyn std::error::Error>> {
        let mut tuning = perl_lsp_rs_core::runtime::tuning::RuntimeTuning::normal_defaults();
        tuning.diagnostic_mode = perl_lsp_rs_core::runtime::tuning::DiagnosticMode::SyntaxOnly;
        let (server, buf) = make_server_with_capture_and_tuning(tuning);
        let typo_uri = "file:///issue_18771_syntax_only_typo.pl";
        server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": typo_uri, "languageId": "perl", "version": 1,
                "text": "package Inventory;
sub new { bless {}, shift }
sub find_sku { }
sub demo { my $inv = Inventory->new; $inv->find_skku('x'); }
"}
        })))?;
        let cut_uri = "file:///issue_18771_syntax_only_cut.pl";
        server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": cut_uri, "languageId": "perl", "version": 1,
                "text": "use strict;
sub before { 1 };
=cut
sub after { 2 }
"}
        })))?;
        server.publish_diagnostics(typo_uri);
        server.publish_diagnostics(cut_uri);
        drop(server);
        let text = String::from_utf8(buf.lock().clone())?;
        assert!(
            !text.contains("PL306"),
            "SyntaxOnly must not run the undefined-method lint: {text:?}"
        );
        assert!(!text.contains("PL412"), "SyntaxOnly must not run the stray-cut lint: {text:?}");
        Ok(())
    }

    /// #18774: the push publish path must not block on workspace-index
    /// readiness. With `indexing_in_progress` set and the coordinator held
    /// in Building -- exactly the post-open eager-indexing window -- the
    /// old WaitBriefly policy stalled every debounced publish in a 1ms
    /// poll loop for up to INDEX_READY_WAIT_MS (2s). SnapshotOnly must
    /// publish from the current snapshot well inside that budget.
    #[cfg(feature = "workspace")]
    #[test]
    fn push_publish_does_not_block_while_workspace_index_is_building()
    -> Result<(), Box<dyn std::error::Error>> {
        let (server, _buf) = make_server_with_capture();
        let uri = "file:///sink_building_index_publish.pl";
        let text = "package Building;\nsub new { bless {}, shift }\n1;\n";
        server.test_handle_did_open(Some(json!({
            "textDocument": {"uri": uri, "languageId": "perl", "version": 1, "text": text}
        })))?;

        // Hold the exact post-open window: coordinator Building plus the
        // background-indexing flag -- the condition WaitBriefly polls on.
        server.test_index_file_in_building_state(uri, text)?;
        server.test_simulate_indexing_start();

        let start = Instant::now();
        server.publish_diagnostics(uri);
        let elapsed = start.elapsed();

        server.test_simulate_indexing_complete();

        assert!(
            elapsed < Duration::from_secs(1),
            "push publish must use the current snapshot instead of waiting \
             for index readiness; took {elapsed:?} (the WaitBriefly budget is 2s)"
        );
        Ok(())
    }
}
