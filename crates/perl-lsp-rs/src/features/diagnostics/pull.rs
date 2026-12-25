//! Pull-based diagnostics support (LSP 3.17).

use std::collections::HashMap;
use std::path::PathBuf;

use lsp_types::{
    CodeDescription, Diagnostic as LspDiagnostic, DiagnosticRelatedInformation,
    DiagnosticSeverity as LspDiagnosticSeverity, DiagnosticTag as LspDiagnosticTag,
    DocumentDiagnosticReport, FullDocumentDiagnosticReport, Location, NumberOrString, Position,
    Range, RelatedFullDocumentDiagnosticReport, RelatedUnchangedDocumentDiagnosticReport,
    UnchangedDocumentDiagnosticReport, Uri, WorkspaceDiagnosticReport,
    WorkspaceDiagnosticReportPartialResult, WorkspaceDocumentDiagnosticReport,
    WorkspaceFullDocumentDiagnosticReport, WorkspaceUnchangedDocumentDiagnosticReport,
};

use serde::{Deserialize, Serialize};

use crate::state::DocumentState;
use crate::util::escape_markdown_text;
use crate::util::uri::parse_uri;
use perl_diagnostics::codes::DiagnosticCode;
use perl_lsp_rs_core::config::{AcceptedCriticSnapshot, CriticEngine, ServerConfig};
use perl_lsp_rs_core::providers::diagnostics::{parse_error_code, parse_error_severity};
use perl_lsp_rs_core::tooling::perl_critic::Severity;
use perl_module::{
    UseLibOperation, extract_use_lib_operations_with_offsets,
    no_lib_cancelled_paths_from_operations_at_offset,
    resolve_use_lib_paths_from_operations_at_offset,
};
use perl_parser::Parser;
use perl_parser::error::{ParseError, ResolvedParseDiagnosticAnchor};
#[cfg(test)]
use perl_parser::error::{RecoveryKind, RecoverySite};
use perl_parser::position::offset_to_utf16_line_col;
use perl_parser::util::code_slice;

// Import core diagnostics types from perl-lsp-providers (via parent module re-export)
use super::report_identity::{
    DiagnosticProjectionFragment, PullPositionEncoding, PullReportResultId, compose_report_identity,
};
use super::{
    Diagnostic as InternalDiagnostic, DiagnosticSeverity as InternalDiagnosticSeverity,
    DiagnosticTag as InternalDiagnosticTag, DiagnosticsProvider, RelatedInformation,
};

/// Root authority assumed by contexts built without an explicit workspace
/// binding. The convenience constructors define their own complete (degenerate)
/// report-subject scope so equal inputs stay deterministic; production paths
/// always bind the real owning folder or leave the authority explicitly absent
/// (fail-closed, full-report-without-ID).
const PROVIDER_DEFAULT_ROOT_AUTHORITY: &str = "perl-lsp:pull-provider-default-root";

/// Live currentness predicate for the accepted critic state behind one pull
/// report (#9062/#13304).
///
/// `PullDiagnosticsContext` carries an immutable `AcceptedCriticSnapshot`
/// snapshot taken when the report subject was composed. Rule evaluation and
/// report composition both happen after that snapshot, so configuration can
/// move underneath a run in flight. This predicate is the transport's live
/// authority: production wires it to the same fingerprint comparison the push
/// path uses, and it is consulted twice — inside the native critic service at
/// its settlement barrier, and again at the report boundary before a reusable
/// result ID may be minted.
///
/// The default is `always_current`, which is honest only where no live
/// configuration exists to move: default and test contexts.
#[derive(Clone)]
pub struct AcceptedStateCurrentness(Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>);

impl AcceptedStateCurrentness {
    /// A predicate for contexts with no live configuration authority behind
    /// them; the snapshot cannot go stale because nothing can move it.
    #[must_use]
    pub fn always_current() -> Self {
        Self(None)
    }

    /// Bind one caller-owned liveness predicate. `true` means the accepted
    /// state behind this context still equals live configuration.
    #[must_use]
    pub fn new(check: std::sync::Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        Self(Some(check))
    }

    /// Whether the accepted state behind this context is still current.
    #[must_use]
    pub fn holds(&self) -> bool {
        self.0.as_ref().is_none_or(|check| check())
    }
}

impl std::fmt::Debug for AcceptedStateCurrentness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("AcceptedStateCurrentness")
            .field(&if self.0.is_some() { "live" } else { "always-current" })
            .finish()
    }
}

/// Context for pull diagnostics operations.
///
/// Contains all configuration and state needed to compute diagnostics
/// without direct LspServer dependencies, enabling testability and
/// clean separation of concerns.
#[derive(Clone)]
pub struct PullDiagnosticsContext {
    /// Deprecated raw migration observation; not Critic behavior authority.
    pub perlcritic_enabled: bool,
    /// Deprecated raw migration observation; not Critic behavior authority.
    pub perlcritic_severity: i32,
    /// Deprecated raw migration observation; not Critic behavior authority.
    pub perlcritic_profile: Option<String>,
    /// Deprecated raw migration observation; not Critic behavior authority.
    pub critic_engine: CriticEngine,
    /// Deprecated raw migration observation; not Critic behavior authority.
    pub native_critic_profile: String,
    /// Deprecated raw migration observation; not Critic behavior authority.
    pub native_critic_include: Vec<String>,
    /// Deprecated raw migration observation; not Critic behavior authority.
    pub native_critic_exclude: Vec<String>,
    /// Workspace root for .perlcriticrc discovery
    pub workspace_root: Option<PathBuf>,
    /// @INC paths for module resolution
    pub include_paths: Vec<String>,
    /// Folder-owned `[perl].version` fallback for PL900.
    pub project_version: Option<String>,
    /// Owning folder's `project_config_generation`, or the single-file
    /// project-config generation when no folder owns the document; distinct
    /// from the server-wide `workspace_identity_generation`.
    pub configuration_generation: Option<u64>,
    /// Whether client supports LSP 3.18 markup messages
    pub markup_message_support: bool,
    /// Optional workspace index for dead code detection
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    pub workspace_index: Option<std::sync::Arc<perl_workspace::workspace_index::WorkspaceIndex>>,
    /// Owning folder/root authority key binding this document's report subject.
    ///
    /// `None` means no root authority could be established: the report stays
    /// valid but can never carry a reusable result ID (#7480).
    pub identity_root_key: Option<String>,
    /// Filesystem path of the same owning root that produced
    /// [`Self::identity_root_key`], used only to express the document's logical
    /// path *relative to that root* (#15555).
    ///
    /// Kept separate from the root key on purpose. The key is the root's durable
    /// authority material; this is local evidence for relativization and must
    /// never itself become identity input.
    ///
    /// `None` does **not** mean "no root authority" — that is
    /// [`Self::identity_root_key`]'s job. With a key but no path the document
    /// cannot be positioned inside the root, so it falls back to a standalone
    /// identity relative to its own directory and still carries a reusable result
    /// ID. Only a missing *key* yields no ID at all.
    pub identity_root_path: Option<PathBuf>,
    /// Current project-fact (workspace index) generation, when the fact tier
    /// is live and fresh for this document. `None` encodes the explicit
    /// not-ready/unavailable fact state.
    pub facts_generation: Option<u64>,
    /// One sealed accepted Critic authority derived through #8253 for this
    /// document/root. Evaluation, finalization and result identity all consume
    /// this exact value. The raw sibling fields above are migration
    /// observations only: changing them cannot change Critic behaviour or
    /// identity (#9062/#12067 review).
    pub accepted_critic_snapshot: AcceptedCriticSnapshot,
    /// Live currentness authority for [`Self::accepted_critic_snapshot`]
    /// (#9062/#13304). Consulted at the native critic service's settlement
    /// barrier and again at the report boundary, so configuration movement
    /// under an in-flight run can neither publish stale native rows nor mint a
    /// reusable result ID for a report that dropped them.
    pub accepted_state_currentness: AcceptedStateCurrentness,
    /// Behavior-bearing negotiated wire-projection state (#7480).
    pub projection: DiagnosticProjectionFragment,
}

impl PullDiagnosticsContext {
    /// Derive the accepted critic state through the #8253 authority from one
    /// coherent raw sibling snapshot (#9062). Used where no live
    /// `ServerConfig` exists (default/test contexts); every production path
    /// derives straight from its live configuration.
    fn accepted_snapshot_from_defaults(
        enabled: bool,
        severity: i32,
        root: Option<&str>,
    ) -> AcceptedCriticSnapshot {
        let mut config = ServerConfig::default();
        config.perlcritic_enabled = enabled;
        config.perlcritic_severity = severity.clamp(1, 5) as u8;
        AcceptedCriticSnapshot::capture(&config, root)
    }

    /// Create a new empty context with default values.
    pub fn new() -> Self {
        Self {
            perlcritic_enabled: true,
            perlcritic_severity: 3,
            perlcritic_profile: None,
            critic_engine: CriticEngine::Native,
            native_critic_profile: "recommended".to_string(),
            native_critic_include: Vec::new(),
            native_critic_exclude: Vec::new(),
            workspace_root: None,
            include_paths: Vec::new(),
            project_version: None,
            configuration_generation: None,
            markup_message_support: false,
            identity_root_key: Some(PROVIDER_DEFAULT_ROOT_AUTHORITY.to_string()),
            identity_root_path: None,
            facts_generation: None,
            accepted_critic_snapshot: Self::accepted_snapshot_from_defaults(
                true,
                3,
                Some(PROVIDER_DEFAULT_ROOT_AUTHORITY),
            ),
            accepted_state_currentness: AcceptedStateCurrentness::always_current(),
            projection: DiagnosticProjectionFragment {
                position_encoding: PullPositionEncoding::Utf16,
                markup_messages: false,
            },
            #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
            workspace_index: None,
        }
    }

    /// Create a context with workspace index for dead code detection.
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32"), test))]
    pub fn with_workspace_index(
        index: std::sync::Arc<perl_workspace::workspace_index::WorkspaceIndex>,
    ) -> Self {
        Self {
            perlcritic_enabled: true,
            perlcritic_severity: 3,
            perlcritic_profile: None,
            critic_engine: CriticEngine::Native,
            native_critic_profile: "recommended".to_string(),
            native_critic_include: Vec::new(),
            native_critic_exclude: Vec::new(),
            workspace_root: None,
            include_paths: Vec::new(),
            project_version: None,
            configuration_generation: None,
            markup_message_support: false,
            identity_root_key: Some(PROVIDER_DEFAULT_ROOT_AUTHORITY.to_string()),
            identity_root_path: None,
            facts_generation: None,
            accepted_critic_snapshot: Self::accepted_snapshot_from_defaults(
                true,
                3,
                Some(PROVIDER_DEFAULT_ROOT_AUTHORITY),
            ),
            accepted_state_currentness: AcceptedStateCurrentness::always_current(),
            projection: DiagnosticProjectionFragment {
                position_encoding: PullPositionEncoding::Utf16,
                markup_messages: false,
            },
            workspace_index: Some(index),
        }
    }
}

impl std::fmt::Debug for PullDiagnosticsContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PullDiagnosticsContext")
            .field("perlcritic_enabled", &self.perlcritic_enabled)
            .field("perlcritic_severity", &self.perlcritic_severity)
            .field("perlcritic_profile", &self.perlcritic_profile)
            .field("critic_engine", &self.critic_engine)
            .field("native_critic_profile", &self.native_critic_profile)
            .field("native_critic_include", &self.native_critic_include)
            .field("native_critic_exclude", &self.native_critic_exclude)
            .field("workspace_root", &self.workspace_root)
            .field("include_paths", &self.include_paths)
            .field("project_version", &self.project_version)
            .field("configuration_generation", &self.configuration_generation)
            .field("markup_message_support", &self.markup_message_support)
            .field("identity_root_key", &self.identity_root_key)
            .field("identity_root_path", &self.identity_root_path)
            .field("facts_generation", &self.facts_generation)
            .field("accepted_critic_snapshot", &self.accepted_critic_snapshot)
            .field("accepted_state_currentness", &self.accepted_state_currentness)
            .field("projection", &self.projection)
            .field("workspace_index", &"<WorkspaceIndex>")
            .finish()
    }
}

/// Native Critic work evaluated but not yet committed to a pull report.
///
/// Keeping the run and its exact accepted snapshot together prevents an early
/// append from surviving policy movement between service settlement and the
/// report boundary.
struct PendingPullCriticContribution {
    snapshot: AcceptedCriticSnapshot,
    run: perl_lsp_rs_core::tooling::perl_critic::NativeCriticRun,
}

/// Diagnostics staged before the irreversible pull-report boundary.
struct PendingPullDiagnostics {
    core: Vec<InternalDiagnostic>,
    projected: Vec<LspDiagnostic>,
    critic: Option<PendingPullCriticContribution>,
}

impl PendingPullDiagnostics {
    fn projected(diagnostics: Vec<LspDiagnostic>) -> Self {
        Self { core: Vec::new(), projected: diagnostics, critic: None }
    }
}

impl PendingPullCriticContribution {
    /// Whether this staged run may be presented as the current Critic answer
    /// for `context`: the run is publishable, its accepted snapshot is still
    /// the context's snapshot, and the context's live currentness authority
    /// still holds. Shared by the pull report boundary and
    /// [`PullDiagnosticsProvider::critic_outcome_for_document`] so the two
    /// cannot disagree about when a run is current (#6969).
    fn is_current_for(&self, context: &PullDiagnosticsContext) -> bool {
        self.run.is_publishable()
            && self.snapshot == context.accepted_critic_snapshot
            && context.accepted_state_currentness.holds()
    }
}

/// The native Critic contribution that pull diagnostics would commit for one
/// document, exposed for `perl.runCritic` (#6969).
///
/// Produced by the exact pull composition — same parse-snapshot reuse, core
/// diagnostics, overlap observations, accepted snapshot and service call — so
/// the command and `textDocument/diagnostic` cannot diverge for the same
/// buffer generation and context.
pub(crate) enum PullCriticOutcome {
    /// No Critic contribution was evaluated (no AST for this text).
    NotEvaluated,
    /// The run settled but cannot be presented as current: unpublishable, or
    /// the accepted policy moved before the boundary.
    Withheld {
        /// The service reported cancellation rather than staleness.
        cancelled: bool,
    },
    /// The publishable, current native findings, in service order, each with
    /// the row the pull report shows for it.
    Current(Vec<PullCriticRow>),
}

/// One native Critic finding and the pull-report row that carries it.
pub(crate) struct PullCriticRow {
    /// The normalized service finding.
    pub(crate) finding: perl_lsp_rs_core::tooling::perl_critic::NormalizedCriticFinding,
    /// The row in the committed pull report: the finding's own projection, or
    /// the ordinary `PL*` twin the report's overlap collapse kept instead.
    pub(crate) shown: LspDiagnostic,
}

/// Whether `code` is a registered alias of `finding`'s canonical identity.
fn finding_has_registered_alias(
    finding: &perl_lsp_rs_core::tooling::perl_critic::NormalizedCriticFinding,
    code: &str,
) -> bool {
    use perl_lsp_rs_core::tooling::perl_critic::CriticIdentityRegistry;

    finding
        .canonical_id()
        .and_then(CriticIdentityRegistry::aliases_for)
        .is_some_and(|aliases| aliases.iter().any(|alias| alias.code() == code))
}

/// Wire code of an LSP diagnostic, when it carries a string code.
fn lsp_code_str(code: Option<&NumberOrString>) -> Option<&str> {
    match code {
        Some(NumberOrString::String(code)) => Some(code),
        _ => None,
    }
}

/// Provider for pull-based diagnostics (LSP 3.17).
pub struct PullDiagnosticsProvider;

impl PullDiagnosticsProvider {
    /// Create a new pull diagnostics provider.
    pub fn new() -> Self {
        Self
    }

    /// Handle textDocument/diagnostic request.
    ///
    /// The `include_paths` parameter allows specifying @INC search paths for PL701
    /// (ModuleNotFound) diagnostics. When `None`, the context is created with empty
    /// include_paths (backward compatible with existing call sites).
    pub fn get_document_diagnostics(
        &self,
        uri: &Uri,
        content: &str,
        previous_result_id: Option<String>,
        include_paths: Option<Vec<String>>,
    ) -> DocumentDiagnosticReport {
        let mut context = PullDiagnosticsContext::new();
        if let Some(paths) = include_paths {
            context.include_paths = paths;
        }
        self.get_document_diagnostics_with_context(uri, content, previous_result_id, &context, None)
    }

    /// Handle textDocument/diagnostic request with full context.
    ///
    /// This is the production entry point that includes all diagnostic sources:
    /// - Parse errors and AST-based diagnostics
    /// - External perlcritic integration (if enabled in context)
    /// - Dead code detection (if workspace index available)
    /// - Built-in Perl::Critic policy analysis
    /// - @INC-aware module resolution diagnostics
    pub fn get_document_diagnostics_with_context(
        &self,
        uri: &Uri,
        content: &str,
        previous_result_id: Option<String>,
        context: &PullDiagnosticsContext,
        doc_state: Option<&DocumentState>,
    ) -> DocumentDiagnosticReport {
        // The report subject encodes the accepted critic policy snapshotted
        // when this context was built. If configuration has already moved, the
        // composed identity describes a policy that is no longer live: it must
        // neither answer `Unchanged` nor be handed back as reusable (#13304).
        let accepted_state_current = context.accepted_state_currentness.holds();
        let result_id = compose_report_identity(
            &uri.to_string(),
            content,
            doc_state.map(DocumentState::current_generation).map(u64::from),
            context,
            accepted_state_current,
        );

        // `Unchanged` only for a prior ID that parses under the current schema
        // and equals the complete current report subject (#7480).
        let unchanged_prior = previous_result_id
            .as_deref()
            .and_then(PullReportResultId::from_wire)
            .filter(|prior| result_id.as_ref() == Some(prior));
        if let Some(prior) = unchanged_prior
            && context.accepted_state_currentness.holds()
        {
            return self.build_unchanged_report(prior.into_string());
        }

        let pending =
            self.collect_diagnostics_for_text_with_context(uri, content, context, doc_state);
        let (diagnostics, critic_subject_current) =
            self.finalize_pending_diagnostics(uri, content, context, pending);
        let reusable_id = critic_subject_current.then_some(result_id).flatten();
        self.build_full_report(reusable_id, diagnostics)
    }

    /// Native Critic contribution for one document, computed through the
    /// pull-diagnostics path (#6969).
    ///
    /// `perl.runCritic` consumes this instead of assembling its own subject,
    /// so its findings are the rows [`Self::get_document_diagnostics_with_context`]
    /// commits for the same `content`, `context` and `doc_state`.
    pub(crate) fn critic_outcome_for_document(
        &self,
        uri: &Uri,
        content: &str,
        context: &PullDiagnosticsContext,
        doc_state: Option<&DocumentState>,
    ) -> PullCriticOutcome {
        use perl_lsp_rs_core::tooling::perl_critic::NativeCriticRunCompleteness;

        let pending =
            self.collect_diagnostics_for_text_with_context(uri, content, context, doc_state);
        let Some(critic) = pending.critic.as_ref() else {
            return PullCriticOutcome::NotEvaluated;
        };
        if !critic.is_current_for(context) {
            return PullCriticOutcome::Withheld {
                cancelled: matches!(
                    critic.run.completeness(),
                    NativeCriticRunCompleteness::Cancelled
                ),
            };
        }
        let candidates: Vec<_> = critic
            .run
            .findings()
            .iter()
            .map(|finding| {
                (finding.clone(), self.normalized_finding_to_lsp_diagnostic(uri, content, finding))
            })
            .collect();

        // Commit through the same report boundary pull uses. Its push/pull
        // overlap collapse replaces a native row with the ordinary `PL*` twin
        // at the same range and severity (one fact, one row); the command
        // then shows that same twin, so it neither hides the fact nor names
        // it differently from the editor's diagnostics.
        let (mut report_rows, current) =
            self.finalize_pending_diagnostics(uri, content, context, pending);
        if !current {
            return PullCriticOutcome::Withheld { cancelled: false };
        }
        // Pair each finding with exactly one committed row. Pass one takes the
        // finding's own projection, or a collapse twin whose code is one of
        // the finding's registered aliases (PL100 for require_use_strict), so
        // coincident twins such as PL100/PL101 at one insertion point are
        // never cross-assigned. Pass two gives any remaining finding the
        // coincident collapse twin left over, so the fact is not hidden.
        let is_collapse_twin = |row: &LspDiagnostic, projected: &LspDiagnostic| {
            row.range == projected.range
                && row.severity == projected.severity
                && super::overlap::codes_collapse_pair(
                    lsp_code_str(projected.code.as_ref()),
                    lsp_code_str(row.code.as_ref()),
                )
        };
        let mut shown: Vec<Option<LspDiagnostic>> = vec![None; candidates.len()];
        for (slot, (finding, projected)) in shown.iter_mut().zip(&candidates) {
            let position = report_rows.iter().position(|row| row == projected).or_else(|| {
                report_rows.iter().position(|row| {
                    is_collapse_twin(row, projected)
                        && lsp_code_str(row.code.as_ref())
                            .is_some_and(|code| finding_has_registered_alias(finding, code))
                })
            });
            if let Some(position) = position {
                *slot = Some(report_rows.swap_remove(position));
            }
        }
        for (slot, (_, projected)) in shown.iter_mut().zip(&candidates) {
            if slot.is_none()
                && let Some(position) =
                    report_rows.iter().position(|row| is_collapse_twin(row, projected))
            {
                *slot = Some(report_rows.swap_remove(position));
            }
        }
        let rows = candidates
            .into_iter()
            .zip(shown)
            .filter_map(|((finding, _), shown)| Some(PullCriticRow { finding, shown: shown? }))
            .collect();
        PullCriticOutcome::Current(rows)
    }

    /// Handle workspace/diagnostic request.
    pub fn get_workspace_diagnostics(
        &self,
        documents: &HashMap<String, DocumentState>,
        previous_result_ids: Vec<(Uri, String)>,
    ) -> WorkspaceDiagnosticReport {
        self.get_workspace_diagnostics_with_context(documents, previous_result_ids, &|_| {
            PullDiagnosticsContext::new()
        })
    }

    /// Handle workspace/diagnostic request with one sealed context per URI.
    pub fn get_workspace_diagnostics_with_context<F>(
        &self,
        documents: &HashMap<String, DocumentState>,
        previous_result_ids: Vec<(Uri, String)>,
        context_for_uri: &F,
    ) -> WorkspaceDiagnosticReport
    where
        F: Fn(&str) -> PullDiagnosticsContext,
    {
        let mut items = Vec::new();
        let prev_ids: HashMap<Uri, String> = previous_result_ids.into_iter().collect();

        for (uri_str, doc_state) in documents {
            let document_context = context_for_uri(uri_str);
            let uri = parse_uri(uri_str);
            let prev_id = prev_ids.get(&uri).cloned();

            // A pending-parse gap (#3396 PR4) is an explicit not-ready subject:
            // the report stays full but never carries a reusable ID, so it can
            // never be echoed back as `Unchanged` (#7480).
            //
            // Accepted critic policy that has already moved is the same kind of
            // not-ready subject: the composed identity would describe a dead
            // policy (#13304).
            let ready = doc_state.current_parsed().is_some()
                && document_context.accepted_state_currentness.holds();
            let result_id = compose_report_identity(
                uri_str,
                &doc_state.text,
                Some(u64::from(doc_state.current_generation())),
                &document_context,
                ready,
            );

            let unchanged_prior = if ready { prev_id.as_deref() } else { None }
                .and_then(PullReportResultId::from_wire)
                .filter(|prior| result_id.as_ref() == Some(prior));

            let report = match unchanged_prior
                .filter(|_| document_context.accepted_state_currentness.holds())
            {
                Some(prior) => self.build_unchanged_report(prior.into_string()),
                None => {
                    // Without readiness the composed identity is suppressed so
                    // the not-ready subject cannot be cached client-side.
                    let pending = self.collect_diagnostics_for_state_with_context(
                        &uri,
                        doc_state,
                        &document_context,
                    );
                    let (diagnostics, critic_subject_current) = self.finalize_pending_diagnostics(
                        &uri,
                        &doc_state.text,
                        &document_context,
                        pending,
                    );
                    let reusable_id =
                        (ready && critic_subject_current).then_some(result_id).flatten();
                    self.build_full_report(reusable_id, diagnostics)
                }
            };

            items.push(self.to_workspace_report(uri, Some(doc_state.version), report));
        }

        WorkspaceDiagnosticReport { items }
    }

    /// Handle workspace/diagnostic partial result with one sealed context per
    /// URI. A caller cannot accidentally reuse root A's accepted authority for
    /// root B merely because both documents share one workspace request.
    pub fn get_workspace_diagnostics_partial_with_context<F>(
        &self,
        documents: &[(String, String)],
        batch_size: usize,
        context_for_uri: &F,
    ) -> Vec<WorkspaceDiagnosticReportPartialResult>
    where
        F: Fn(&str) -> PullDiagnosticsContext,
    {
        let mut results = Vec::new();

        for chunk in documents.chunks(batch_size) {
            let mut items = Vec::new();

            for (uri_str, content) in chunk {
                let document_context = context_for_uri(uri_str);
                let uri = parse_uri(uri_str);
                // Partial workspace progress items use the same per-document
                // identity authority as document and full workspace reports.
                let result_id = compose_report_identity(
                    uri_str,
                    content,
                    None,
                    &document_context,
                    document_context.accepted_state_currentness.holds(),
                );
                // For partial results, we need to parse the content
                let pending = self.collect_diagnostics_for_text_with_context(
                    &uri,
                    content,
                    &document_context,
                    None,
                );
                let (diagnostics, critic_subject_current) =
                    self.finalize_pending_diagnostics(&uri, content, &document_context, pending);
                let reusable_id = critic_subject_current.then_some(result_id).flatten();
                let report = self.build_full_report(reusable_id, diagnostics);

                items.push(self.to_workspace_report(uri, None, report));
            }

            results.push(WorkspaceDiagnosticReportPartialResult { items });
        }

        results
    }

    fn collect_diagnostics_for_text_with_context(
        &self,
        uri: &Uri,
        content: &str,
        context: &PullDiagnosticsContext,
        doc_state: Option<&DocumentState>,
    ) -> PendingPullDiagnostics {
        // Reuse `doc_state`'s already-published parse snapshot instead of
        // re-parsing when it demonstrably describes this exact `content`
        // (#7286): same generation's AST, parse errors, regex analysis, and
        // (if already built) diagnostic analysis, so a diagnostic evaluation
        // over unchanged text doesn't pay a second parse or duplicate the
        // pragma/scope/symbol passes. The reuse gate is exact string
        // equality on the full buffer -- deliberately not a hash, not a
        // generation number -- so any actual divergence between `doc_state`
        // and `content` (a stale caller, a race) falls back to the safe
        // re-parse path below rather than risking a wrong reuse.
        if let Some(state) = doc_state
            && state.text.as_str() == content
            && let Some(snapshot) = state.current_parsed()
            && let Some(ast) = snapshot.ast()
        {
            let ast = std::sync::Arc::clone(ast);
            let parse_errors: Vec<ParseError> = snapshot.parse_errors().to_vec();
            let diagnostic_analysis = snapshot.diagnostic_analysis();
            let regex_analysis = snapshot.regex_analysis().cloned();
            return self.collect_diagnostics_for_parsed_with_context(
                uri,
                &ast,
                &parse_errors,
                regex_analysis,
                content,
                context,
                doc_state,
                diagnostic_analysis,
            );
        }

        let code_text = code_slice(content);
        // Retain the canonical regex analysis for this exact parse (#7024) so the
        // pull path publishes the same regex findings as the push path.
        let session = perl_parser_core::RetainedRegexSession::begin(code_text);
        let mut parser = Parser::new(code_text);

        match parser.parse() {
            Ok(mut ast) => {
                let regex_analysis = std::sync::Arc::new(session.finish(Some(&mut ast)));
                // Retrieve any collected parse errors from error recovery
                let parse_errors: Vec<ParseError> = parser.errors().to_vec();
                let ast = std::sync::Arc::new(ast);
                self.collect_diagnostics_for_parsed_with_context(
                    uri,
                    &ast,
                    &parse_errors,
                    Some(regex_analysis),
                    content,
                    context,
                    doc_state,
                    None,
                )
            }
            Err(error) => {
                // Finish the session even with no tree: it retains the geometry the
                // parser recorded before failing, and dropping it here would discard
                // findings the suppressed legacy scan is no longer producing (#7024).
                let regex_analysis = session.finish(None);
                let mut diagnostics = vec![
                    self.parse_error_to_diagnostic_with_context(uri, content, &error, context),
                ];
                diagnostics.extend(self.canonical_regex_lsp_diagnostics(
                    uri,
                    content,
                    Some(&regex_analysis),
                    context,
                ));
                PendingPullDiagnostics::projected(diagnostics)
            }
        }
    }

    /// Shared diagnostic-computation body for
    /// [`Self::collect_diagnostics_for_text_with_context`], parameterized
    /// over an already-available `ast`/`parse_errors` pair and an optional
    /// prebuilt [`perl_lsp_rs_core::providers::diagnostics::DocumentDiagnosticAnalysis`]
    /// (#7286). The caller either just re-parsed `content` (`diagnostic_analysis: None`)
    /// or reused a matching `ParsedSnapshot` (`diagnostic_analysis: Some(_)`
    /// when the snapshot had already built one, or lazily built here via the
    /// `_with_analysis` provider calls below).
    // Ten parameters: #7286 adds the snapshot's retained regex table and the
    // generation-owned analysis to the shared pull body. Grouping them into a
    // struct would create a one-use parameter object for a private helper
    // whose arguments have no other shared lifetime or meaning, so the local
    // convention (documented on the sibling critic helpers) is preferred.
    #[allow(clippy::too_many_arguments)]
    fn collect_diagnostics_for_parsed_with_context(
        &self,
        uri: &Uri,
        ast: &std::sync::Arc<perl_parser::ast::Node>,
        parse_errors: &[ParseError],
        regex_analysis: Option<std::sync::Arc<perl_parser_core::RegexAnalysisTable>>,
        content: &str,
        context: &PullDiagnosticsContext,
        doc_state: Option<&DocumentState>,
        diagnostic_analysis: Option<
            std::sync::Arc<perl_lsp_rs_core::providers::diagnostics::DocumentDiagnosticAnalysis>,
        >,
    ) -> PendingPullDiagnostics {
        // Retain the canonical regex analysis for this exact parse (#7024) so
        // the pull path publishes the same regex findings as the push path. A
        // reused snapshot hands over the table its own parse retained; a fresh
        // parse hands over the table the session just finished.
        let provider = match regex_analysis {
            Some(table) => DiagnosticsProvider::new().with_regex_analysis(table),
            None => DiagnosticsProvider::new(),
        };
        let uri_str = uri.to_string();
        // Same URI-to-path authority the push route uses, so one document has
        // one source path on every platform. The previous strict
        // `Url::to_file_path` here silently produced `None` on Windows for
        // drive-less `file:///name.pl` URIs while push resolved them, which
        // made path-conditional lints (PL200's script-file skip) disagree
        // between transports -- caught by the push/pull parity control.
        let source_path = perl_uri::source_path_from_uri_or_path(&uri_str);
        // Build the baseline include paths (configured + PERL5LIB, without lexical
        // `use lib`/`no lib`). The resolver re-evaluates lexical paths per use-site
        // offset so that `no lib` cancellations that precede each `use` statement
        // are respected.
        let base_include_paths = context.include_paths.clone();

        // Extract lexical `use lib` / `no lib` operations once per diagnostic
        // cycle so each `use Module` resolver call filters the cached ops instead
        // of re-scanning the source prefix (#1683).
        let source_path_ref = source_path.as_deref();
        let workspace_root = context
            .workspace_root
            .as_deref()
            .or_else(|| source_path_ref.and_then(std::path::Path::parent))
            .unwrap_or(std::path::Path::new("."));
        let file_dir = source_path_ref.and_then(std::path::Path::parent);
        let use_lib_ops = extract_use_lib_operations_with_offsets(content);

        // Position-aware resolver: for each `use Module` statement, recompute the
        // effective include paths at that statement's byte offset so that `no lib`
        // directives appearing before it cancel the appropriate `use lib` paths.
        let resolver = |module: &str, use_site_offset: usize| {
            let paths = self.effective_include_paths_at_offset(
                &base_include_paths,
                &use_lib_ops,
                workspace_root,
                file_dir,
                use_site_offset,
            );
            self.resolve_module_with_paths(module, &paths, source_path_ref)
        };

        // Search context for PL701 display: compute once for the whole file (end
        // offset) so the diagnostic message shows what paths were searched overall.
        let search_paths: Vec<String> = self.effective_include_paths(
            &base_include_paths,
            &use_lib_ops,
            workspace_root,
            file_dir,
        );

        // Wire workspace semantic queries when available (pull-text path).
        #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
        let core_diagnostics: Vec<_> = {
            let semantic_diags = context.workspace_index.as_ref().and_then(|workspace_index| {
                workspace_index.with_semantic_queries_for_uri(&uri_str, |file_id, queries| {
                    provider.get_diagnostics_with_path_and_semantics_with_analysis(
                        ast,
                        parse_errors,
                        content,
                        Some(&resolver),
                        &search_paths,
                        source_path.as_deref(),
                        file_id,
                        &queries,
                        context.project_version.as_deref(),
                        diagnostic_analysis.as_deref(),
                    )
                })
            });
            semantic_diags.unwrap_or_else(|| {
                provider.get_diagnostics_with_path_with_analysis(
                    ast,
                    parse_errors,
                    content,
                    Some(&resolver),
                    &search_paths,
                    source_path.as_deref(),
                    context.project_version.as_deref(),
                    diagnostic_analysis.as_deref(),
                )
            })
        };
        #[cfg(not(all(feature = "workspace", not(target_arch = "wasm32"))))]
        let core_diagnostics: Vec<_> = provider.get_diagnostics_with_path_with_analysis(
            ast,
            parse_errors,
            content,
            Some(&resolver),
            &search_paths,
            source_path.as_deref(),
            context.project_version.as_deref(),
            diagnostic_analysis.as_deref(),
        );

        // Critic composition runs over the producer-owned core rows so
        // declared overlap observations can enter the normalized seam
        // before LSP projection (#11918); surviving rows are mapped
        // afterwards at the report boundary. The generation-owned analysis
        // (#7286) rides along: when it provably describes this exact tree
        // and text, the native service reuses its pragma/scope facts instead
        // of re-deriving them per evaluation.
        let critic_generation = doc_state.map(|state| state.current_generation()).unwrap_or(0);
        let critic = self.evaluate_policy_critic(
            uri,
            ast,
            content,
            context,
            perl_lsp_rs_core::tooling::perl_critic::critic_source_identity_for_uri(
                &uri.to_string(),
                critic_generation,
            ),
            &core_diagnostics,
            diagnostic_analysis.as_deref(),
        );

        PendingPullDiagnostics {
            core: core_diagnostics,
            projected: Vec::new(),
            critic: Some(critic),
        }
    }

    /// Resolve a module to a path using the provided include paths.
    fn resolve_module_with_paths(
        &self,
        module: &str,
        include_paths: &[String],
        source_path: Option<&std::path::Path>,
    ) -> bool {
        // Convert module name to path
        let module_path = module.replace("::", "/") + ".pm";

        // Check include paths
        for path in include_paths {
            let include_root = {
                let include_path = std::path::Path::new(path);
                if include_path.is_absolute() {
                    include_path.to_path_buf()
                } else if let Some(source_parent) = source_path.and_then(std::path::Path::parent) {
                    source_parent.join(include_path)
                } else {
                    include_path.to_path_buf()
                }
            };
            let full_path = include_root.join(&module_path);
            if full_path.exists() {
                return true;
            }
        }

        // Check relative to source file
        if let Some(source) = source_path
            && let Some(parent) = source.parent()
        {
            let relative_path = parent.join(&module_path);
            if relative_path.exists() {
                return true;
            }
        }

        false
    }

    fn effective_include_paths(
        &self,
        include_paths: &[String],
        use_lib_ops: &[UseLibOperation],
        workspace_root: &std::path::Path,
        file_dir: Option<&std::path::Path>,
    ) -> Vec<String> {
        let mut effective_paths = include_paths.to_vec();
        let dynamic_paths = resolve_use_lib_paths_from_operations_at_offset(
            use_lib_ops,
            usize::MAX,
            workspace_root,
            file_dir,
        );
        for path in dynamic_paths.into_iter().rev() {
            effective_paths.retain(|existing| existing != &path);
            effective_paths.insert(0, path);
        }

        effective_paths
    }

    /// Compute effective include paths at a specific byte offset.
    ///
    /// Identical to [`effective_include_paths`] but uses position-aware
    /// `use lib` / `no lib` evaluation: only operations that precede
    /// `use_site_offset` in the source text are considered. This means a
    /// `no lib 'lib'` directive that appears before the offset correctly
    /// removes the `lib` path, even though it appears after the initial
    /// `use lib 'lib'`.
    fn effective_include_paths_at_offset(
        &self,
        include_paths: &[String],
        use_lib_ops: &[UseLibOperation],
        workspace_root: &std::path::Path,
        file_dir: Option<&std::path::Path>,
        use_site_offset: usize,
    ) -> Vec<String> {
        // Determine which configured paths were explicitly cancelled by `no lib`
        // at this offset. A `no lib 'lib'` directive removes `lib` from `@INC`
        // regardless of whether it arrived via `use lib` or workspace config.
        let cancelled = no_lib_cancelled_paths_from_operations_at_offset(
            use_lib_ops,
            use_site_offset,
            workspace_root,
            file_dir,
        );

        // Start from configured paths, excluding any that `no lib` cancelled.
        let mut effective_paths: Vec<String> =
            include_paths.iter().filter(|p| !cancelled.contains(p)).cloned().collect();

        // Prepend lexical `use lib` paths that are active at this offset.
        let dynamic_paths = resolve_use_lib_paths_from_operations_at_offset(
            use_lib_ops,
            use_site_offset,
            workspace_root,
            file_dir,
        );
        for path in dynamic_paths.into_iter().rev() {
            effective_paths.retain(|existing| existing != &path);
            effective_paths.insert(0, path);
        }

        effective_paths
    }

    /// Add configured policy critic diagnostics.
    ///
    /// Under the native engine this also consumes core diagnostics whose
    /// emitter declared a reviewed critic overlap observation: those ordinary
    /// rows are replaced by the normalized logical rows appended to
    /// `critic_rows`, merged with their native aliases (#11918).
    fn evaluate_policy_critic(
        &self,
        uri: &Uri,
        ast: &std::sync::Arc<perl_parser::ast::Node>,
        content: &str,
        context: &PullDiagnosticsContext,
        source_identity: perl_lsp_rs_core::tooling::perl_critic::CriticSourceIdentity,
        core_diagnostics: &[InternalDiagnostic],
        analysis: Option<&perl_lsp_rs_core::providers::diagnostics::DocumentDiagnosticAnalysis>,
    ) -> PendingPullCriticContribution {
        // #9062: routing authority is the accepted state (#8253), never the raw
        // engine setting. `EffectiveCriticState` is `Disabled | Native`, so a
        // deprecated `legacy`/`external`/`perlcritic` value is a migration
        // observation that cannot construct runtime state and cannot select a
        // second evaluator here. The service owns the disabled contribution
        // too, so there is no consumer-side branch left to get wrong.
        self.evaluate_native_critic(
            uri,
            ast,
            content,
            context,
            source_identity,
            core_diagnostics,
            analysis,
        )
    }

    /// Add native critic policy diagnostics.
    ///
    /// Routed through the one protocol-neutral [`NativeCriticService`]
    /// (#9062). The immutable context carries the complete accepted state
    /// (#8253), so the service — not this transport — owns registry
    /// construction, candidate collection, canonical normalization, policy,
    /// and ordering. This method only extracts emitter-declared overlap
    /// observations (#11918) and projects the resulting logical rows. The
    /// caller's generation-owned analysis (#7286), when offered, lets the
    /// service reuse this generation's pragma/scope facts behind its own
    /// freshness gate instead of re-deriving them per evaluation.
    fn evaluate_native_critic(
        &self,
        uri: &Uri,
        ast: &std::sync::Arc<perl_parser::ast::Node>,
        content: &str,
        context: &PullDiagnosticsContext,
        source_identity: perl_lsp_rs_core::tooling::perl_critic::CriticSourceIdentity,
        core_diagnostics: &[InternalDiagnostic],
        analysis: Option<&perl_lsp_rs_core::providers::diagnostics::DocumentDiagnosticAnalysis>,
    ) -> PendingPullCriticContribution {
        use perl_lsp_rs_core::providers::diagnostics::critic_overlap_observations;
        use perl_lsp_rs_core::tooling::perl_critic::{
            NativeCriticService, NativeCriticSubject, RunGate,
        };

        // Core lint emitters that declared a reviewed critic overlap
        // observation surrender their ordinary diagnostic here (#11918): the
        // logical row comes out of the same normalization inside the service,
        // merged with the native alias and carrying both contributor
        // identities. Read non-destructively first (#9062): carriers are
        // surrendered only after a publishable normalized replacement exists,
        // so an unpublishable run retains every independent core row.
        let overlap_observations = critic_overlap_observations(core_diagnostics);

        // The accepted state was snapshotted when the report subject was
        // composed; configuration can move while rules evaluate. The service
        // re-checks this gate at its settlement barrier, so a run whose policy
        // moved underneath it settles `Stale` and publishes nothing (#13304).
        let accepted_state_is_current = || context.accepted_state_currentness.holds();

        let snapshot = context.accepted_critic_snapshot.clone();
        // Bound first so the label outlives the subject that borrows it:
        // the #7286 analysis arm keeps the subject alive past the accepted()
        // expression.
        let uri_label = uri.to_string();
        let subject = NativeCriticSubject::accepted(
            &uri_label,
            source_identity,
            ast,
            content,
            snapshot.state().clone(),
            overlap_observations,
            RunGate::open(),
            RunGate::new(&accepted_state_is_current),
        );
        // #7286: the analysis is offered, not trusted — the service consults
        // it only behind its own `matches(ast, source)` gate, so a stale
        // handle degrades to the self-computed context without changing a
        // finding.
        let run = NativeCriticService::analyze(match analysis {
            Some(analysis) => subject.with_analysis(analysis),
            None => subject,
        });

        PendingPullCriticContribution { snapshot, run }
    }

    /// Commit or withhold the staged Critic contribution at the report
    /// boundary. This is the only pull path allowed to drain overlap carriers
    /// or append normalized native rows.
    fn finalize_pending_diagnostics(
        &self,
        uri: &Uri,
        content: &str,
        context: &PullDiagnosticsContext,
        mut pending: PendingPullDiagnostics,
    ) -> (Vec<LspDiagnostic>, bool) {
        use perl_lsp_rs_core::providers::diagnostics::take_critic_overlap_observations;

        let mut critic_subject_current = context.accepted_state_currentness.holds();
        if let Some(critic) = pending.critic {
            critic_subject_current &= critic.is_current_for(context);
            if critic_subject_current {
                if critic.run.superseded_overlap_carriers() {
                    take_critic_overlap_observations(&mut pending.core);
                }
                pending.projected.extend(critic.run.findings().iter().map(|finding| {
                    self.normalized_finding_to_lsp_diagnostic(uri, content, finding)
                }));
            }
        }

        let mut diagnostics: Vec<LspDiagnostic> = pending
            .core
            .into_iter()
            .map(|diagnostic| {
                self.to_lsp_diagnostic_with_context(uri, content, diagnostic, context)
            })
            .collect();
        diagnostics.extend(pending.projected);
        // Transport parity with push (#5088, #17241 F2): collapse the
        // native↔built-in overlap pairs push collapsed before publication, so
        // a fact reported once on push is not double-reported here.
        super::overlap::collapse_overlapping_lsp_diagnostics(&mut diagnostics);
        (diagnostics, critic_subject_current)
    }

    fn normalized_finding_to_lsp_diagnostic(
        &self,
        uri: &Uri,
        text: &str,
        finding: &perl_lsp_rs_core::tooling::perl_critic::NormalizedCriticFinding,
    ) -> LspDiagnostic {
        let range =
            lsp_range_from_offsets(text, finding.range().start.byte, finding.range().end.byte);
        let severity = Some(native_critic_severity_to_lsp(finding.severity()));
        let code = Some(NumberOrString::String(finding.public_code().to_string()));
        let data = Some(serde_json::json!({
            "code": finding.public_code(),
            "category": finding.category().map(|category| format!("{category:?}")).unwrap_or_else(|| "Other".to_string()),
            "fixable": finding.has_available_fix(),
            "tags": [],
            "suppressionKey": finding.public_code(),
            "explanation": finding.explanation(),
        }));

        // #12004: render the contributing ordinary producer's user-visible
        // remediation exactly the way the ordinary-row path renders it. The
        // composition is owned by the normalized finding so the code-action
        // surface renders the identical text (#13304).
        let message = finding.user_visible_message();
        let remediation_notes: Vec<RelatedInformation> = finding
            .remediation_related_information()
            .iter()
            .map(|note| RelatedInformation {
                location: (note.range.start.byte, note.range.end.byte),
                message: note.message.clone(),
            })
            .collect();
        let related_information = to_lsp_related_information(uri, text, &remediation_notes);

        LspDiagnostic {
            range,
            severity,
            code,
            // Push/pull parity (#1773, #17241): a critic-seam row carries the
            // same catalog identity as the push row for the same fact, so it
            // links the same documentation page instead of rendering
            // second-class without a codeDescription.
            code_description: lsp_code_description_from_str(finding.public_code()),
            source: Some("perl-lsp".to_string()),
            message,
            related_information,
            tags: None,
            data,
        }
    }

    fn collect_diagnostics_for_state_with_context(
        &self,
        uri: &Uri,
        doc_state: &DocumentState,
        context: &PullDiagnosticsContext,
    ) -> PendingPullDiagnostics {
        // No published snapshot at all (e.g. a document that never parsed --
        // large-file/binary/template guards) behaves like the pre-migration
        // default: no AST, no parse errors, nothing to report.
        let Some(parsed) = doc_state.current_parsed() else {
            return PendingPullDiagnostics::projected(Vec::new());
        };
        if let Some(ast) = parsed.ast() {
            let parse_errors = parsed.parse_errors();
            let diagnostic_analysis = parsed.diagnostic_analysis();
            let provider = match parsed.regex_analysis().cloned() {
                Some(table) => DiagnosticsProvider::new().with_regex_analysis(table),
                None => DiagnosticsProvider::new(),
            };
            // Same URI-to-path authority the push route uses (see the
            // text-path note): `Url::to_file_path` is platform-strict and
            // returned `None` for drive-less file URIs on Windows, so pull and
            // push disagreed on path-conditional lints for one document.
            let source_path = perl_uri::source_path_from_uri_or_path(&uri.to_string());
            // Build the baseline include paths (configured + PERL5LIB, without lexical
            // `use lib`/`no lib`). The resolver re-evaluates lexical paths per use-site
            // offset so that `no lib` cancellations that precede each `use` statement
            // are respected.
            let base_include_paths = context.include_paths.clone();
            let doc_text = doc_state.text_arc.to_string();
            let source_path_ref = source_path.as_deref();

            // Extract lexical `use lib` / `no lib` operations once per diagnostic
            // cycle (#1683).
            let workspace_root = context
                .workspace_root
                .as_deref()
                .or_else(|| source_path_ref.and_then(std::path::Path::parent))
                .unwrap_or(std::path::Path::new("."));
            let file_dir = source_path_ref.and_then(std::path::Path::parent);
            let use_lib_ops = extract_use_lib_operations_with_offsets(&doc_text);

            // Position-aware resolver: for each `use Module` statement, recompute the
            // effective include paths at that statement's byte offset so that `no lib`
            // directives appearing before it cancel the appropriate `use lib` paths.
            let resolver = |module: &str, use_site_offset: usize| {
                let paths = self.effective_include_paths_at_offset(
                    &base_include_paths,
                    &use_lib_ops,
                    workspace_root,
                    file_dir,
                    use_site_offset,
                );
                self.resolve_module_with_paths(module, &paths, source_path_ref)
            };

            // Search context for PL701 display: compute once for the whole file (end
            // offset) so the diagnostic message shows what paths were searched overall.
            let search_paths: Vec<String> = self.effective_include_paths(
                &base_include_paths,
                &use_lib_ops,
                workspace_root,
                file_dir,
            );
            let uri_str = uri.to_string();

            // Wire workspace semantic queries when available (pull-state path).
            #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
            let core_diagnostics: Vec<_> = {
                let semantic_diags = context.workspace_index.as_ref().and_then(|workspace_index| {
                    workspace_index.with_semantic_queries_for_uri(&uri_str, |file_id, queries| {
                        provider.get_diagnostics_with_path_and_semantics_with_analysis(
                            ast,
                            parse_errors,
                            &doc_state.text,
                            Some(&resolver),
                            &search_paths,
                            source_path.as_deref(),
                            file_id,
                            &queries,
                            context.project_version.as_deref(),
                            diagnostic_analysis.as_deref(),
                        )
                    })
                });
                semantic_diags.unwrap_or_else(|| {
                    provider.get_diagnostics_with_path_with_analysis(
                        ast,
                        parse_errors,
                        &doc_state.text,
                        Some(&resolver),
                        &search_paths,
                        source_path.as_deref(),
                        context.project_version.as_deref(),
                        diagnostic_analysis.as_deref(),
                    )
                })
            };
            #[cfg(not(all(feature = "workspace", not(target_arch = "wasm32"))))]
            let core_diagnostics: Vec<_> = provider.get_diagnostics_with_path_with_analysis(
                ast,
                parse_errors,
                &doc_state.text,
                Some(&resolver),
                &search_paths,
                source_path.as_deref(),
                context.project_version.as_deref(),
                diagnostic_analysis.as_deref(),
            );

            let mut core_diagnostics = core_diagnostics;
            // Critic composition over producer-owned core rows first (#11918);
            // surviving rows map to LSP afterwards.
            let critic = self.evaluate_policy_critic(
                uri,
                ast,
                &doc_state.text,
                context,
                perl_lsp_rs_core::tooling::perl_critic::critic_source_identity_for_uri(
                    &uri.to_string(),
                    doc_state.current_generation(),
                ),
                &core_diagnostics,
                diagnostic_analysis.as_deref(),
            );

            // Add dead code diagnostics from workspace-wide symbol analysis
            #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
            {
                if let Some(ref workspace_index) = context.workspace_index {
                    let dead_code_diags =
                        perl_lsp_rs_core::providers::diagnostics::detect_dead_code(
                            workspace_index,
                            &uri_str,
                            &doc_state.text,
                            &doc_state.line_starts,
                        );
                    // Convert dead code diagnostics to LSP format
                    for d in dead_code_diags {
                        core_diagnostics.push(d);
                    }
                }
            }

            PendingPullDiagnostics {
                core: core_diagnostics,
                projected: Vec::new(),
                critic: Some(critic),
            }
        } else if parsed.parse_errors().is_empty() {
            PendingPullDiagnostics::projected(Vec::new())
        } else {
            // No AST, so the full pipeline cannot run — but the snapshot still carries
            // the table `finish(None)` retained, and those findings are the only regex
            // evidence left once the legacy scan is suppressed (#7024).
            let mut diagnostics: Vec<LspDiagnostic> = parsed
                .parse_errors()
                .iter()
                .map(|error| {
                    self.parse_error_to_diagnostic_with_context(
                        uri,
                        &doc_state.text,
                        error,
                        context,
                    )
                })
                .collect();
            diagnostics.extend(self.canonical_regex_lsp_diagnostics(
                uri,
                &doc_state.text,
                parsed.regex_analysis().map(std::sync::Arc::as_ref),
                context,
            ));
            PendingPullDiagnostics::projected(diagnostics)
        }
    }

    fn build_unchanged_report(&self, result_id: String) -> DocumentDiagnosticReport {
        DocumentDiagnosticReport::Unchanged(RelatedUnchangedDocumentDiagnosticReport {
            related_documents: None,
            unchanged_document_diagnostic_report: UnchangedDocumentDiagnosticReport { result_id },
        })
    }

    fn build_full_report(
        &self,
        result_id: Option<PullReportResultId>,
        diagnostics: Vec<LspDiagnostic>,
    ) -> DocumentDiagnosticReport {
        DocumentDiagnosticReport::Full(RelatedFullDocumentDiagnosticReport {
            related_documents: None,
            full_document_diagnostic_report: FullDocumentDiagnosticReport {
                // `None` is the honest full report for a valid-but-not-reusable
                // subject (#7480): LSP result IDs are optional.
                result_id: result_id.map(PullReportResultId::into_string),
                items: diagnostics,
            },
        })
    }

    fn to_workspace_report(
        &self,
        uri: Uri,
        version: Option<i32>,
        report: DocumentDiagnosticReport,
    ) -> WorkspaceDocumentDiagnosticReport {
        let version = version.map(i64::from);

        match report {
            DocumentDiagnosticReport::Full(full) => {
                let RelatedFullDocumentDiagnosticReport { full_document_diagnostic_report, .. } =
                    full;
                WorkspaceDocumentDiagnosticReport::Full(WorkspaceFullDocumentDiagnosticReport {
                    uri,
                    version,
                    full_document_diagnostic_report,
                })
            }
            DocumentDiagnosticReport::Unchanged(unchanged) => {
                let RelatedUnchangedDocumentDiagnosticReport {
                    unchanged_document_diagnostic_report,
                    ..
                } = unchanged;
                WorkspaceDocumentDiagnosticReport::Unchanged(
                    WorkspaceUnchangedDocumentDiagnosticReport {
                        uri,
                        version,
                        unchanged_document_diagnostic_report,
                    },
                )
            }
        }
    }

    /// Canonical regex findings for a document whose parse produced no AST (#7024).
    ///
    /// `finish(None)` retains the geometry the parser recorded before a fatal failure,
    /// but retention alone publishes nothing: the AST-less branches below report parse
    /// errors and stop. Since the session has already suppressed the legacy
    /// per-operator scan, a finding that reaches neither route is simply lost —
    /// measured end-to-end, a document with a nested quantifier followed by a fatal
    /// construct published only `PL001`.
    ///
    /// Freshness is checked exactly as the full path checks it, against the code slice
    /// rather than whole document text.
    fn canonical_regex_lsp_diagnostics(
        &self,
        uri: &Uri,
        text: &str,
        regex_analysis: Option<&perl_parser_core::RegexAnalysisTable>,
        context: &PullDiagnosticsContext,
    ) -> Vec<LspDiagnostic> {
        let Some(table) = regex_analysis.filter(|table| table.source_matches(code_slice(text)))
        else {
            return Vec::new();
        };
        perl_lsp_rs_core::providers::diagnostics::regex_canonical::project_canonical_regex_diagnostics(
            table,
        )
        .into_iter()
        // The context-aware conversion, which is what the AST paths use. Plain
        // `to_lsp_diagnostic` appends the catalog `context_hint` *and* the suggestion,
        // and for these codes the projection initializes the suggestion from that same
        // hint — so it rendered the identical remediation paragraph twice, once behind
        // a 💡 and once behind "Suggestion:". Measured against the AST path, which
        // renders it once.
        .map(|diagnostic| self.to_lsp_diagnostic_with_context(uri, text, diagnostic, context))
        .collect()
    }

    /// Convert internal diagnostic to LSP diagnostic with context support.
    fn to_lsp_diagnostic_with_context(
        &self,
        uri: &Uri,
        text: &str,
        diagnostic: InternalDiagnostic,
        context: &PullDiagnosticsContext,
    ) -> LspDiagnostic {
        let range = lsp_range_from_offsets(text, diagnostic.range.0, diagnostic.range.1);
        let severity = Some(to_lsp_severity(diagnostic.severity));
        let code = diagnostic.code.map(NumberOrString::String);
        let code_for_source = code.clone();
        let related_information =
            to_lsp_related_information(uri, text, &diagnostic.related_information);

        // Collect tag strings before diagnostic is partially moved by the suggestion match
        let tag_strings: Vec<String> = diagnostic
            .tags
            .iter()
            .map(|t| match t {
                InternalDiagnosticTag::Unnecessary => "Unnecessary".to_string(),
                InternalDiagnosticTag::Deprecated => "Deprecated".to_string(),
                // Forward-compatible fallback for future variants (#2898)
                _ => "Unnecessary".to_string(),
            })
            .collect();
        let tags = to_lsp_tags(&diagnostic.tags);
        let fixable = diagnostic.fixable;

        // Append the suggestion to the message when present so users see it inline
        let message = match diagnostic.suggestion {
            Some(ref suggestion) => format!("{}\nSuggestion: {}", diagnostic.message, suggestion),
            None => diagnostic.message.clone(),
        };

        let data = code.as_ref().and_then(|c| {
            if let NumberOrString::String(code_str) = c {
                // Core rows carry the same identity spaces push enriches
                // (#17241): built-in PL* codes, perlcritic policy names, and
                // provider-owned identities such as `dead-code-*`. Resolve
                // through the shared wire-code authority so a row reports the
                // same category on both transports.
                let category =
                    if code_str.contains("::") && DiagnosticCode::parse_code(code_str).is_none() {
                        "PerlCritic".to_string()
                    } else {
                        super::wire_code::wire_code_category(code_str)
                    };
                let data_obj = DiagnosticData {
                    code: code_str.clone(),
                    category,
                    fixable,
                    tags: tag_strings.clone(),
                };

                // Add LSP 3.18 markup message support if enabled
                if context.markup_message_support {
                    // The plain message has already accumulated the suggestion.
                    // Render that same complete content, escaping source-derived
                    // text before placing it in Markdown.
                    let markdown = format!("**{}**: {}", code_str, escape_markdown_text(&message));
                    return serde_json::to_value(data_obj).ok().map(|mut v| {
                        v["messageMarkup"] = serde_json::json!({
                            "kind": "markdown",
                            "value": markdown
                        });
                        v
                    });
                }

                serde_json::to_value(data_obj).ok()
            } else {
                None
            }
        });

        let code_description = lsp_code_description(code.as_ref());

        LspDiagnostic {
            range,
            severity,
            code,
            code_description,
            source: diagnostic_source(code_for_source.as_ref()),
            message,
            related_information,
            tags,
            data,
        }
    }

    #[cfg(test)]
    fn parse_error_to_diagnostic(
        &self,
        uri: &Uri,
        text: &str,
        error: &ParseError,
    ) -> LspDiagnostic {
        let context = PullDiagnosticsContext::new();
        self.parse_error_to_diagnostic_with_context(uri, text, error, &context)
    }

    fn parse_error_to_diagnostic_with_context(
        &self,
        uri: &Uri,
        text: &str,
        error: &ParseError,
        context: &PullDiagnosticsContext,
    ) -> LspDiagnostic {
        // Keep message formatting local, but let parser-core own source placement.
        let base_message = match error {
            ParseError::UnexpectedToken { expected, found, .. } => {
                format!("Expected {expected}, found {found}")
            }
            ParseError::SyntaxError { message, .. } | ParseError::Advisory { message, .. } => {
                message.clone()
            }
            ParseError::Recovered { .. } => error.to_string(),
            ParseError::UnexpectedEof => "Unexpected end of input".to_string(),
            ParseError::LexerError { message } => message.clone(),
            ParseError::RecursionLimit
            | ParseError::InvalidNumber { .. }
            | ParseError::InvalidString
            | ParseError::UnclosedDelimiter { .. }
            | ParseError::InvalidRegex { .. }
            | ParseError::NestingTooDeep { .. }
            | ParseError::Cancelled => error.to_string(),
            // `ParseError` is `#[non_exhaustive]`, so a wildcard is mandatory
            // outside perl-parser-core. It is safe here because this match only
            // selects message text, and `Display` is defined for every variant,
            // present and future. Source placement deliberately does not come
            // from this match — it comes from `resolved_diagnostic_anchor`,
            // whose exhaustiveness is enforced inside the defining crate, so a
            // future variant cannot silently anchor a diagnostic at byte 0.
            _ => error.to_string(),
        };

        // Append the suggestion inline so users see actionable hints in the fallback path,
        // matching the behaviour of to_lsp_diagnostic for the AST-present path.
        let suggestion =
            perl_lsp_rs_core::providers::diagnostics::build_parse_error_hint_with_source(
                error,
                &base_message,
                text,
            );
        let message = match suggestion.as_deref() {
            Some(hint) => format!("{base_message}\nSuggestion: {hint}"),
            None => base_message,
        };

        let offset = resolved_parse_diagnostic_offset(error, text);
        let end_offset = text.get(offset..).map_or(offset, |suffix| {
            // CRLF is one logical separator; its CR alone projects to the
            // same UTF-16 position as the start of the pair.
            if suffix.starts_with("\r\n") {
                offset + 2
            } else {
                suffix.chars().next().map_or(offset, |next| offset + next.len_utf8())
            }
        });
        let range = lsp_range_from_offsets(text, offset, end_offset);

        let code = parse_error_code(error);
        let code_str = code.as_str();

        let data_obj = DiagnosticData {
            code: code_str.to_string(),
            category: format!("{:?}", code.category()),
            fixable: is_fixable_diagnostic(code_str),
            tags: vec![],
        };

        // Add LSP 3.18 markup message support if enabled
        let data = if context.markup_message_support {
            let markdown = format!("**{}**: {}", code_str, escape_markdown_text(&message));
            serde_json::to_value(data_obj).ok().map(|mut v| {
                v["messageMarkup"] = serde_json::json!({
                    "kind": "markdown",
                    "value": markdown
                });
                v
            })
        } else {
            serde_json::to_value(data_obj).ok()
        };

        LspDiagnostic {
            range,
            severity: Some(to_lsp_severity(parse_error_severity(error))),
            code: Some(NumberOrString::String(code_str.to_string())),
            code_description: lsp_code_description_from_str(code_str),
            source: Some("perl-lsp".to_string()),
            message,
            related_information: to_lsp_related_information(uri, text, &[]),
            tags: None,
            data,
        }
    }
}

fn lsp_code_description(code: Option<&NumberOrString>) -> Option<CodeDescription> {
    match code {
        Some(NumberOrString::String(code_str)) => lsp_code_description_from_str(code_str),
        _ => None,
    }
}

fn lsp_code_description_from_str(code_str: &str) -> Option<CodeDescription> {
    super::wire_code::wire_code_documentation_url(code_str)
        .and_then(|url| url.parse::<Uri>().ok())
        .map(|href| CodeDescription { href })
}

fn lsp_range_from_offsets(text: &str, start: usize, end: usize) -> Range {
    let (start, end) = if start <= end { (start, end) } else { (end, start) };
    let (start_line, start_col) = offset_to_utf16_line_col(text, start);
    let (end_line, end_col) = offset_to_utf16_line_col(text, end);
    Range::new(Position::new(start_line, start_col), Position::new(end_line, end_col))
}

fn resolved_parse_diagnostic_offset(error: &ParseError, text: &str) -> usize {
    match error.resolved_diagnostic_anchor(text) {
        ResolvedParseDiagnosticAnchor::Exact(offset) => offset,
        ResolvedParseDiagnosticAnchor::EndOfInput(offset) => offset,
        ResolvedParseDiagnosticAnchor::NoSource => 0,
        ResolvedParseDiagnosticAnchor::InvalidOffset { reported, source_len } => {
            tracing::error!(
                reported,
                source_len,
                "parser returned an out-of-range diagnostic anchor"
            );
            source_len
        }
        ResolvedParseDiagnosticAnchor::InvalidUtf8Boundary { reported, source_len } => {
            tracing::error!(
                reported,
                source_len,
                "parser returned a UTF-8 interior diagnostic anchor"
            );
            source_len
        }
    }
}

fn to_lsp_severity(severity: InternalDiagnosticSeverity) -> LspDiagnosticSeverity {
    match severity {
        InternalDiagnosticSeverity::Error => LspDiagnosticSeverity::ERROR,
        InternalDiagnosticSeverity::Warning => LspDiagnosticSeverity::WARNING,
        InternalDiagnosticSeverity::Information => LspDiagnosticSeverity::INFORMATION,
        InternalDiagnosticSeverity::Hint => LspDiagnosticSeverity::HINT,
        // Forward-compatible fallback for future variants (#2898)
        _ => LspDiagnosticSeverity::ERROR,
    }
}

fn native_critic_severity_to_lsp(severity: Severity) -> LspDiagnosticSeverity {
    severity.to_diagnostic_severity()
}

fn to_lsp_tags(tags: &[InternalDiagnosticTag]) -> Option<Vec<LspDiagnosticTag>> {
    if tags.is_empty() {
        return None;
    }

    Some(
        tags.iter()
            .map(|tag| match tag {
                InternalDiagnosticTag::Unnecessary => LspDiagnosticTag::UNNECESSARY,
                InternalDiagnosticTag::Deprecated => LspDiagnosticTag::DEPRECATED,
                // Forward-compatible fallback for future variants (#2898)
                _ => LspDiagnosticTag::UNNECESSARY,
            })
            .collect(),
    )
}

fn to_lsp_related_information(
    uri: &Uri,
    text: &str,
    infos: &[RelatedInformation],
) -> Option<Vec<DiagnosticRelatedInformation>> {
    if infos.is_empty() {
        return None;
    }

    Some(
        infos
            .iter()
            .map(|info| DiagnosticRelatedInformation {
                location: Location {
                    uri: uri.clone(),
                    range: lsp_range_from_offsets(text, info.location.0, info.location.1),
                },
                message: info.message.clone(),
            })
            .collect(),
    )
}

/// Structured data attached to each LSP diagnostic for client integration.
///
/// Serialized into the `data` field of `lsp_types::Diagnostic` so that clients can
/// identify fixable diagnostics, filter by category, and integrate with code actions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticData {
    /// The diagnostic code string (e.g., "PL001")
    pub code: String,
    /// Category name derived from `DiagnosticCode::category()` (e.g., "Parser", "StrictWarnings")
    pub category: String,
    /// Whether a quick-fix code action is currently available for this diagnostic
    pub fixable: bool,
    /// Tag names (e.g., ["Unnecessary"], ["Deprecated"])
    pub tags: Vec<String>,
}

/// Returns `true` when a quick-fix code action exists for the given diagnostic code.
///
/// The authoritative source is `crates/perl-lsp-code-actions/src/code_actions.rs`.
fn is_fixable_diagnostic(code: &str) -> bool {
    if matches!(
        code,
        "TestingAndDebugging::RequireUseStrict"
            | "TestingAndDebugging::RequireUseWarnings"
            | "native.testing.require_use_strict"
            | "native.testing.require_use_warnings"
            | "native.common.deprecated_defined"
            | "native.common.undef_comparison"
            | "native.common.unreachable_code"
            | "native.io.bareword_filehandle"
            | "native.io.two_arg_open"
            | "InputOutput::ProhibitBarewordFileHandles"
            | "InputOutput::RequireBriefOpen"
            | "InputOutput::RequireThreeArgOpen"
            | "Variables::ProhibitUnusedVariables"
    ) {
        return true;
    }

    matches!(
        DiagnosticCode::parse_code(code),
        Some(
            DiagnosticCode::ParseError
                | DiagnosticCode::MissingStrict
                | DiagnosticCode::MissingWarnings
                | DiagnosticCode::PhaseScopedStrictPragma
                | DiagnosticCode::PhaseScopedWarningsPragma
                | DiagnosticCode::UnusedVariable
                | DiagnosticCode::UndefinedVariable
                | DiagnosticCode::VariableShadowing
                | DiagnosticCode::UnusedParameter
                | DiagnosticCode::UnquotedBareword
                | DiagnosticCode::BarewordFilehandle
                | DiagnosticCode::TwoArgOpen
                | DiagnosticCode::AssignmentInCondition
                | DiagnosticCode::NumericComparisonWithUndef
                | DiagnosticCode::DeprecatedDefined
                | DiagnosticCode::MissingPackageDeclaration
                | DiagnosticCode::VariableRedeclaration
                | DiagnosticCode::MisspelledPragma
                | DiagnosticCode::UnreachableCode
                | DiagnosticCode::DuplicateSubroutine
                | DiagnosticCode::MissingReturn
        )
    )
}

/// Determine the diagnostic source based on the code.
///
/// Source taxonomy (see issue #4627):
/// - `perl-lsp` — all built-in diagnostics: parse errors (`PL***` codes),
///   built-in lints, and native critic findings (`native.*` codes).
/// - `perl-lsp-critic` — findings from the external `perlcritic` binary,
///   whose codes are fully-qualified Perl::Critic policy names (`Policy::Name`).
///
/// This resolves the former fragmentation across four strings
/// (`perl-lsp`, `perl-lsp-critic`, `perlcritic`, `perl-parser`) so that the
/// same logical finding carries the same source regardless of transport path.
fn diagnostic_source(code: Option<&NumberOrString>) -> Option<String> {
    match code {
        Some(NumberOrString::String(code_str)) => {
            // External Perl::Critic policies contain "::" and are not in our
            // DiagnosticCode enum. Native critic codes (`native.*`) and built-in
            // lint codes (`PL***`) are both built-in and use `perl-lsp`.
            if code_str.contains("::") && DiagnosticCode::parse_code(code_str).is_none() {
                Some("perl-lsp-critic".to_string())
            } else {
                Some("perl-lsp".to_string())
            }
        }
        _ => Some("perl-lsp".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_types::{DocumentDiagnosticReport, NumberOrString};
    /// Derive an accepted critic snapshot through the #8253 authority from the
    /// raw siblings a test wants to exercise (#9062). Mirrors exactly what a
    /// live `ServerConfig` snapshot does in production.
    fn accepted_state(
        profile: &str,
        severity: u8,
        include: Vec<String>,
        exclude: Vec<String>,
    ) -> AcceptedCriticSnapshot {
        accepted_state_at_root(profile, severity, include, exclude, PROVIDER_DEFAULT_ROOT_AUTHORITY)
    }

    fn accepted_state_at_root(
        profile: &str,
        severity: u8,
        include: Vec<String>,
        exclude: Vec<String>,
        root: &str,
    ) -> AcceptedCriticSnapshot {
        let mut config = perl_lsp_rs_core::config::ServerConfig::default();
        config.native_critic_profile = profile.to_string();
        config.perlcritic_severity = severity;
        config.native_critic_include = include;
        config.native_critic_exclude = exclude;
        AcceptedCriticSnapshot::capture(&config, Some(root))
    }

    fn strict_accepted_state(severity: u8) -> AcceptedCriticSnapshot {
        accepted_state("strict", severity, Vec::new(), Vec::new())
    }

    fn get_full_items(report: DocumentDiagnosticReport) -> Vec<lsp_types::Diagnostic> {
        match report {
            DocumentDiagnosticReport::Full(full) => full.full_document_diagnostic_report.items,
            _ => vec![],
        }
    }

    #[test]
    fn diagnostic_data_for_parse_error() -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///test.pl".parse()?;
        let items =
            get_full_items(provider.get_document_diagnostics(&uri, "my $x = ;", None, None));
        assert!(!items.is_empty());
        // Find the PL001 (ParseError) diagnostic — ordering may vary depending on
        // which lints run first (e.g., PL100 MissingStrict may precede PL001).
        let diag = items
            .iter()
            .find(|d| d.data.as_ref().and_then(|v| v["code"].as_str()) == Some("PL001"))
            .ok_or("expected a PL001 ParseError diagnostic in the results")?;
        let data = diag.data.as_ref().ok_or("data should be populated")?;
        assert_eq!(data["code"], "PL001");
        assert_eq!(data["category"], "Parser");
        assert_eq!(data["fixable"], true);
        let code_description = diag
            .code_description
            .as_ref()
            .ok_or("codeDescription should be populated for PL001")?;
        let expected_url =
            DiagnosticCode::ParseError.documentation_url().ok_or("PL001 should have docs")?;
        assert_eq!(code_description.href.to_string(), expected_url);
        let tags = data["tags"].as_array().ok_or("tags should be an array")?;
        assert!(tags.is_empty());
        Ok(())
    }

    #[test]
    fn diagnostic_data_none_when_no_code() -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///test.pl".parse()?;
        let report = provider.get_document_diagnostics(&uri, "my $x = 1;\n", None, None);
        let items = get_full_items(report);
        // Any diagnostic without a code must also have data: None
        assert!(items.iter().all(|d| d.code.is_some() || d.data.is_none()));
        Ok(())
    }

    #[test]
    fn diagnostic_data_for_missing_strict() -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///test.pl".parse()?;
        let code = "print 'hello';\n";
        let items = get_full_items(provider.get_document_diagnostics(&uri, code, None, None));
        let diag = items
            .iter()
            .find(|d| {
                d.code.as_ref().map(|c| matches!(c, NumberOrString::String(s) if s == "PL100"))
                    == Some(true)
            })
            .ok_or("expected PL100 (missing strict) diagnostic for bare print statement")?;
        let data = diag.data.as_ref().ok_or("data should be Some for PL100")?;
        assert_eq!(data["code"], "PL100");
        assert_eq!(data["category"], "StrictWarnings");
        assert_eq!(data["fixable"], true);
        let code_description = diag
            .code_description
            .as_ref()
            .ok_or("codeDescription should be populated for PL100")?;
        let expected_url =
            DiagnosticCode::MissingStrict.documentation_url().ok_or("PL100 should have docs")?;
        assert_eq!(code_description.href.to_string(), expected_url);
        Ok(())
    }

    #[test]
    fn diagnostic_data_for_canonical_regex_backtracking() -> Result<(), Box<dyn std::error::Error>>
    {
        // The pull path must publish the retained-analysis projection (#7024):
        // a repeated group with a nested quantifier reaches the client as the
        // canonical regex code PL1000, with the same data/codeDescription
        // enrichment the other PL codes carry.
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///test.pl".parse()?;
        let code = "my $re = qr/(a+)+b/;\n";
        let items = get_full_items(provider.get_document_diagnostics(&uri, code, None, None));
        let diag = items
            .iter()
            .find(|d| {
                d.code.as_ref().map(|c| matches!(c, NumberOrString::String(s) if s == "PL1000"))
                    == Some(true)
            })
            .ok_or("expected PL1000 (regex backtracking risk) diagnostic for repeated group")?;
        let data = diag.data.as_ref().ok_or("data should be Some for PL1000")?;
        assert_eq!(data["code"], "PL1000");
        assert_eq!(data["category"], "RegexAnalysis");
        let code_description = diag
            .code_description
            .as_ref()
            .ok_or("codeDescription should be populated for PL1000")?;
        let expected_url = DiagnosticCode::RegexBacktrackingRisk
            .documentation_url()
            .ok_or("PL1000 should have docs")?;
        assert_eq!(code_description.href.to_string(), expected_url);
        Ok(())
    }

    #[test]
    fn markup_keeps_regex_and_parse_error_remediation() -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///markup_remediation.pl".parse()?;
        let mut context = PullDiagnosticsContext::new();
        context.markup_message_support = true;

        let cases = [("my $re = qr/(a+)+b/;\n", "PL1000"), ("sub broken {\n", "PL002")];
        for (source, expected_code) in cases {
            let items = get_full_items(
                provider.get_document_diagnostics_with_context(&uri, source, None, &context, None),
            );
            let diagnostic = items
                .iter()
                .find(|item| {
                    item.code.as_ref().is_some_and(|code| {
                        matches!(code, NumberOrString::String(value) if value == expected_code)
                    })
                })
                .ok_or(format!("expected {expected_code} for {source:?}"))?;
            assert!(
                diagnostic.message.contains("Suggestion:"),
                "control: the plain diagnostic must carry remediation: {diagnostic:?}"
            );
            let markup = diagnostic
                .data
                .as_ref()
                .and_then(|data| data["messageMarkup"]["value"].as_str())
                .ok_or("expected markup for a markup-capable client")?;
            assert!(
                markup.contains("Suggestion:"),
                "{expected_code} markup lost the plain diagnostic's remediation: {markup:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn code_description_is_catalog_backed_and_fail_closed() -> Result<(), Box<dyn std::error::Error>>
    {
        let parse_error_description =
            lsp_code_description_from_str("PL001").ok_or("PL001 should have codeDescription")?;
        let parse_error_url =
            DiagnosticCode::ParseError.documentation_url().ok_or("PL001 should have docs")?;
        assert_eq!(parse_error_description.href.to_string(), parse_error_url);

        assert!(lsp_code_description_from_str("TestingAndDebugging::RequireUseStrict").is_none());
        assert!(lsp_code_description_from_str("PC101").is_none());
        assert!(lsp_code_description(Some(&NumberOrString::Number(101))).is_none());
        assert!(lsp_code_description(None).is_none());
        Ok(())
    }

    #[test]
    fn diagnostic_data_fixable_true_for_variable_redeclaration()
    -> Result<(), Box<dyn std::error::Error>> {
        // PL105 (VariableRedeclaration) offers a quick-fix that removes the duplicate `my`,
        // so the enriched diagnostic data must advertise it as fixable.
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///test.pl".parse()?;
        // Redeclare $x in the same scope to trigger PL105
        let code = "use strict; use warnings; my $x = 1; my $x = 2;\n";
        let items = get_full_items(provider.get_document_diagnostics(&uri, code, None, None));
        if let Some(diag) = items.iter().find(|d| {
            d.code.as_ref().map(|c| matches!(c, NumberOrString::String(s) if s == "PL105"))
                == Some(true)
        }) {
            let data = diag.data.as_ref().ok_or("data should be Some for PL105")?;
            assert_eq!(data["code"], "PL105");
            assert_eq!(data["fixable"], true, "PL105 now has a quick-fix; fixable must stay true");
        }
        // Also verify that every diagnostic with a code has a valid data object
        for d in &items {
            if d.code.is_some() {
                let data = d.data.as_ref().ok_or("data must be Some when code is Some")?;
                assert!(data["fixable"].is_boolean(), "fixable must always be a boolean");
            }
        }
        Ok(())
    }

    #[test]
    fn diagnostic_data_is_valid_json_object() -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///test.pl".parse()?;
        let items =
            get_full_items(provider.get_document_diagnostics(&uri, "my $x = ;", None, None));
        for diag in &items {
            if diag.code.is_some() {
                let data = diag.data.as_ref().ok_or("data must be Some when code is Some")?;
                assert!(data.is_object(), "data must be a JSON object");
                assert!(data["code"].is_string());
                assert!(data["category"].is_string());
                assert!(data["fixable"].is_boolean());
                assert!(data["tags"].is_array());
            }
        }
        Ok(())
    }

    #[test]
    fn invalid_prototype_syntax_error_maps_to_pl302_warning()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///test.pl".parse()?;
        let diagnostic = provider.parse_error_to_diagnostic(
            &uri,
            "sub foo (XYZ) {}",
            &ParseError::SyntaxError {
                location: 8,
                message: "Invalid prototype character(s) 'X'".to_string(),
            },
        );

        assert_eq!(diagnostic.code, Some(NumberOrString::String("PL302".to_string())));
        assert_eq!(diagnostic.severity, Some(LspDiagnosticSeverity::WARNING));
        let data = diagnostic.data.as_ref().ok_or("data should be populated")?;
        assert_eq!(data["code"], "PL302");
        Ok(())
    }

    #[test]
    fn pull_diagnostic_preserves_recovered_anchor() -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///test.pl".parse()?;
        let diagnostic = provider.parse_error_to_diagnostic(
            &uri,
            "ab + ;",
            &ParseError::Recovered {
                site: RecoverySite::InfixRhs,
                kind: RecoveryKind::MissingOperand,
                location: 2,
            },
        );

        assert_eq!(diagnostic.range.start, Position::new(0, 2));
        Ok(())
    }

    #[test]
    fn pull_diagnostic_rejects_out_of_range_anchor() -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///test.pl".parse()?;
        let diagnostic = provider.parse_error_to_diagnostic(
            &uri,
            "abc",
            &ParseError::SyntaxError { location: 42, message: "bad syntax".to_string() },
        );

        assert_eq!(diagnostic.range.start, Position::new(0, 3));
        assert_eq!(diagnostic.range.end, Position::new(0, 3));
        Ok(())
    }

    #[test]
    fn pull_diagnostic_rejects_utf8_interior_anchor() -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///test.pl".parse()?;
        let diagnostic = provider.parse_error_to_diagnostic(
            &uri,
            "💖",
            &ParseError::SyntaxError { location: 1, message: "bad syntax".to_string() },
        );

        assert_eq!(diagnostic.range.start, Position::new(0, 2));
        assert_eq!(diagnostic.range.end, Position::new(0, 2));
        Ok(())
    }

    #[test]
    fn perlcritic_policy_codes_are_marked_fixable_in_diagnostic_data() {
        assert!(is_fixable_diagnostic("PL502"));
        assert!(is_fixable_diagnostic("PL503"));
        assert!(is_fixable_diagnostic("TestingAndDebugging::RequireUseStrict"));
        assert!(is_fixable_diagnostic("TestingAndDebugging::RequireUseWarnings"));
        assert!(is_fixable_diagnostic("native.common.undef_comparison"));
        assert!(is_fixable_diagnostic("InputOutput::RequireThreeArgOpen"));
        assert!(is_fixable_diagnostic("Variables::ProhibitUnusedVariables"));
    }

    #[test]
    fn native_critic_engine_emits_opt_in_lsp_diagnostics() -> Result<(), Box<dyn std::error::Error>>
    {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///test.pl".parse()?;
        let mut context = PullDiagnosticsContext::new();
        context.critic_engine = CriticEngine::Native;
        context.native_critic_profile = "strict".to_string();
        context.accepted_critic_snapshot = strict_accepted_state(3);
        context.perlcritic_severity = 3;

        let items = get_full_items(provider.get_document_diagnostics_with_context(
            &uri,
            "my $x = 1;\nmy $x = 2;\nmy $unused = 3;\nmy $shadow = 4;\nmy $outer_param = 0;\nmy $cond = 0;\nmy $path = 'file.txt';\nmy @items = (1, 2);\nmy $eval_code = 'print 1';\nmy $cmd_out = `ls`;\nmy $qx_out = qx(date);\nmy $readpipe_out = readpipe($path);\nif ($cond = 1) { print $cond; }\nif (defined @items) { print @items; }\nif ($path == undef) { print $path; }\neval { die $path; };\nif ($@) { warn $@; }\nprintf \"%s %s\", $path;\nopen(FH, '<', 'file.txt');\nopen(my $log_fh, $path);\nopen(my $pipe_fh, '-|', 'ls');\neval $eval_code;\nsystem($path);\nexec('ls', '-la');\nprint $log_fh;\nprint $pipe_fh;\n{ my $shadow = 5; print $shadow; }\nsub helper($used_param, $unused_param) { return $used_param; }\nsub duplicate_param($dup_param, $dup_param) { return $dup_param; }\nsub shadow_param($outer_param) { return $outer_param; }\nsub unreachable_helper { return 1; my $dead_after_return = 2; }\nprint $x + $shadow + $outer_param + $cond + $cmd_out + $qx_out + $readpipe_out;\nopen(my $unchecked_fh, '<', 'other.txt');\n=head1 NAME\n\nDemo\n\n=cut\n",
            None,
            &context,
            None,
        ));

        // #17241 F2: the native critic's require-use-strict fact collapses at
        // equal (range, severity) into the built-in PL100 row, exactly as the
        // push transport collapses it (#5088). The logical finding is
        // represented once, with the built-in spelling.
        let strict = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL100"),
                )
            })
            .ok_or("expected strict finding row")?;
        assert_eq!(strict.source.as_deref(), Some("perl-lsp"));
        assert_eq!(strict.severity, Some(LspDiagnosticSeverity::WARNING));
        assert_eq!(
            strict.message,
            "Consider adding 'use strict;' for better error checking\nSuggestion: Add 'use \
             strict;' at the top of the file"
        );
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.testing.require_use_strict"),
                )
            }),
            "native strict spelling must not appear as a separate row beside PL100"
        );

        let warnings = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL101"),
                )
            })
            .ok_or("expected warnings finding row")?;
        assert_eq!(warnings.source.as_deref(), Some("perl-lsp"));
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.testing.require_use_warnings"),
                )
            }),
            "native warnings spelling must not appear as a separate row beside PL101"
        );

        // The recommended-profile native assignment fact collapses into PL403
        // the same way (#5088/#17241); the built-in message renders the row.
        let assignment = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL403"),
                )
            })
            .ok_or("expected assignment-in-condition finding row")?;
        assert_eq!(assignment.source.as_deref(), Some("perl-lsp"));
        assert_eq!(assignment.severity, Some(LspDiagnosticSeverity::WARNING));
        assert_eq!(
            assignment.message,
            "Assignment in condition - did you mean '=='?\nSuggestion: Replace '=' with '==' \
             for numeric comparison or 'eq' for string comparison"
        );
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.common.assignment_in_condition"),
                )
            }),
            "native assignment-in-condition spelling must not appear as a separate row beside PL403"
        );

        let printf_format = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL405"),
                )
            })
            .ok_or("expected printf format arity finding row")?;
        assert_eq!(printf_format.source.as_deref(), Some("perl-lsp"));
        assert_eq!(printf_format.severity, Some(LspDiagnosticSeverity::WARNING));
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.common.printf_format_arity"),
                )
            }),
            "native printf format arity spelling must not appear as a separate row beside PL405"
        );

        let deprecated_defined = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL500"),
                )
            })
            .ok_or("expected deprecated-defined finding row")?;
        assert_eq!(deprecated_defined.source.as_deref(), Some("perl-lsp"));
        assert_eq!(deprecated_defined.severity, Some(LspDiagnosticSeverity::WARNING));
        assert_eq!(
            deprecated_defined.message,
            "Use of 'defined @items' is deprecated\nSuggestion: Replace with 'if (@items)'"
        );
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.common.deprecated_defined"),
                )
            }),
            "native deprecated-defined spelling must not appear as a separate row beside PL500"
        );

        // #11918: the literal-undef comparison merges with its built-in PL404
        // observation into one logical row presented with the built-in
        // spelling; the native spelling rides inside the row, not beside it.
        let undef_comparison = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL404"),
                )
            })
            .ok_or("expected merged undef-comparison row")?;
        assert_eq!(undef_comparison.source.as_deref(), Some("perl-lsp"));
        assert!(
            undef_comparison.message.contains("defined"),
            "merged row carries the producer message: {}",
            undef_comparison.message
        );
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.common.undef_comparison"),
                )
            }),
            "native undef-comparison spelling must not appear as a separate row"
        );

        let stale_dollar_at = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.common.stale_dollar_at"),
                )
            })
            .ok_or("expected native stale-dollar-at finding")?;
        assert_eq!(stale_dollar_at.source.as_deref(), Some("perl-lsp"));
        assert_eq!(stale_dollar_at.severity, Some(LspDiagnosticSeverity::WARNING));
        assert_eq!(stale_dollar_at.message, "Checking $@ after eval can observe a stale error");
        let data = stale_dollar_at
            .data
            .as_ref()
            .ok_or("native stale-dollar-at data should be populated")?;
        assert_eq!(data["code"], "native.common.stale_dollar_at");
        assert_eq!(data["suppressionKey"], "native.common.stale_dollar_at");
        assert_eq!(data["fixable"], false);

        let unreachable_code = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.common.unreachable_code"),
                )
            })
            .ok_or("expected native unreachable-code finding")?;
        assert_eq!(unreachable_code.source.as_deref(), Some("perl-lsp"));
        assert_eq!(unreachable_code.severity, Some(LspDiagnosticSeverity::WARNING));
        assert_eq!(unreachable_code.message, "Unreachable code: this statement cannot be executed");
        let data = unreachable_code
            .data
            .as_ref()
            .ok_or("native unreachable-code data should be populated")?;
        assert_eq!(data["code"], "native.common.unreachable_code");
        assert_eq!(data["suppressionKey"], "native.common.unreachable_code");
        assert_eq!(data["fixable"], true);

        let bareword_filehandle = items
            .iter()
            .find(|diag| {
                diag.code
                    .as_ref()
                    .is_some_and(|code| matches!(code, NumberOrString::String(value) if value == "native.io.bareword_filehandle"))
            })
            .ok_or("expected native bareword filehandle finding")?;
        assert_eq!(bareword_filehandle.source.as_deref(), Some("perl-lsp"));
        assert_eq!(bareword_filehandle.severity, Some(LspDiagnosticSeverity::WARNING));
        assert_eq!(bareword_filehandle.message, "Bareword filehandle 'FH' should be lexical");
        let data = bareword_filehandle
            .data
            .as_ref()
            .ok_or("native bareword filehandle data should be populated")?;
        assert_eq!(data["code"], "native.io.bareword_filehandle");
        assert_eq!(data["suppressionKey"], "native.io.bareword_filehandle");
        assert_eq!(data["fixable"], true);

        // The native two-arg-open fact collapses into the same-range built-in
        // PL401 row (#5088/#17241); the unchecked-open-close rule reports at
        // its own range on the three-argument open further below.
        let two_arg_open = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL401"),
                )
            })
            .ok_or("expected two-arg open finding row")?;
        assert_eq!(two_arg_open.source.as_deref(), Some("perl-lsp"));
        assert_eq!(two_arg_open.severity, Some(LspDiagnosticSeverity::WARNING));
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.io.two_arg_open"),
                )
            }),
            "native two-arg open spelling must not appear as a separate row beside PL401"
        );

        // The native pipe-open fact collapses into the built-in PL605 row.
        let pipe_open = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL605"),
                )
            })
            .ok_or("expected pipe-open finding row")?;
        assert_eq!(pipe_open.source.as_deref(), Some("perl-lsp"));
        assert_eq!(pipe_open.severity, Some(LspDiagnosticSeverity::WARNING));
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.io.pipe_open"),
                )
            }),
            "native pipe-open spelling must not appear as a separate row beside PL605"
        );

        let unchecked_open_close = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.io.unchecked_open_close"),
                )
            })
            .ok_or("expected native unchecked open/close finding")?;
        assert_eq!(unchecked_open_close.source.as_deref(), Some("perl-lsp"));
        assert_eq!(unchecked_open_close.severity, Some(LspDiagnosticSeverity::WARNING));
        assert_eq!(unchecked_open_close.message, "open() return value should be checked");
        let data = unchecked_open_close
            .data
            .as_ref()
            .ok_or("native unchecked open/close data should be populated")?;
        assert_eq!(data["code"], "native.io.unchecked_open_close");
        assert_eq!(data["suppressionKey"], "native.io.unchecked_open_close");
        assert_eq!(data["fixable"], false);

        // #11918: backtick and qx each keep one merged PL601 row per reviewed
        // shape; the native spellings ride inside the merged rows.
        let pl601_rows = items
            .iter()
            .filter(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL601"),
                )
            })
            .count();
        assert_eq!(pl601_rows, 2, "backtick and qx each merge into one PL601 row");
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.security.backtick_exec"),
                )
            }),
            "native backtick spelling must not appear as a separate row"
        );

        let readpipe = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL606"),
                )
            })
            .ok_or("expected merged readpipe row")?;
        assert_eq!(readpipe.source.as_deref(), Some("perl-lsp"));
        // #12004: the merged row renders the retired ordinary twin's
        // suggestion text exactly as that twin always rendered it.
        assert_eq!(
            readpipe.message,
            "readpipe() executes a shell command (equivalent to qx//). Ensure input is \
             sanitized.\nSuggestion: Use open(my $fh, '-|', @cmd) or IPC::Run for safer \
             command execution"
        );
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.security.qx_readpipe"),
                )
            }),
            "native qx/readpipe spelling must not appear as a separate row"
        );

        // The native string-eval fact collapses into the built-in PL600 row.
        let string_eval = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL600"),
                )
            })
            .ok_or("expected string eval finding row")?;
        assert_eq!(string_eval.source.as_deref(), Some("perl-lsp"));
        assert_eq!(string_eval.severity, Some(LspDiagnosticSeverity::WARNING));
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.security.string_eval"),
                )
            }),
            "native string eval spelling must not appear as a separate row beside PL600"
        );

        // #11918: system and exec merge with their built-in PL603/PL604
        // observations; the native spelling rides inside the merged rows.
        let system_exec = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL603"),
                )
            })
            .ok_or("expected merged system row")?;
        assert_eq!(system_exec.source.as_deref(), Some("perl-lsp"));
        assert_eq!(
            system_exec.message,
            "system() executes a shell command. Ensure input is sanitized.\nSuggestion: Use the list form: system($cmd, @args) instead of system(\"$cmd @args\") to avoid shell injection"
        );
        assert!(
            items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL604"),
                )
            }),
            "expected merged exec row"
        );
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.security.system_exec"),
                )
            }),
            "native system/exec spelling must not appear as a separate row"
        );

        // The strict-profile native unused-variable fact collapses into the
        // built-in PL102 row at the same (range, severity).
        let unused = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL102"),
                ) && diag.range.start == Position::new(2, 3)
            })
            .ok_or("expected merged unused lexical row")?;
        assert_eq!(unused.source.as_deref(), Some("perl-lsp"));
        assert_eq!(unused.severity, Some(LspDiagnosticSeverity::WARNING));
        assert_eq!(
            unused.message,
            "Variable '$unused' is declared but never used -- prefix with '_' or remove it\n\
             Suggestion: Prefix as '_unused'"
        );
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.variables.unused_lexical"),
                )
            }),
            "native unused lexical spelling must not appear as a separate row beside PL102"
        );

        let unused_parameter = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL108"),
                )
            })
            .ok_or("expected merged unused parameter row")?;
        assert_eq!(unused_parameter.source.as_deref(), Some("perl-lsp"));
        assert_eq!(unused_parameter.severity, Some(LspDiagnosticSeverity::WARNING));
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.variables.unused_parameter"),
                )
            }),
            "native unused parameter spelling must not appear as a separate row beside PL108"
        );

        let duplicate_parameter = items
            .iter()
            .find(|diag| {
                diag.code
                    .as_ref()
                    .is_some_and(|code| matches!(code, NumberOrString::String(value) if value == "native.variables.duplicate_parameter"))
            })
            .ok_or("expected native duplicate parameter finding")?;
        assert_eq!(duplicate_parameter.source.as_deref(), Some("perl-lsp"));
        assert_eq!(duplicate_parameter.severity, Some(LspDiagnosticSeverity::WARNING));
        assert_eq!(
            duplicate_parameter.message,
            "Parameter '$dup_param' appears more than once in this signature"
        );
        let data = duplicate_parameter
            .data
            .as_ref()
            .ok_or("native duplicate parameter data should be populated")?;
        assert_eq!(data["code"], "native.variables.duplicate_parameter");
        assert_eq!(data["suppressionKey"], "native.variables.duplicate_parameter");
        assert_eq!(data["fixable"], true);

        // The native parameter-shadowing fact collapses into the built-in
        // PL107 row; the native duplicate facts survive because their built-in
        // twins carry a different severity (PL105/PL106 are errors).
        let parameter_shadow = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL107"),
                )
            })
            .ok_or("expected merged parameter shadowing row")?;
        assert_eq!(parameter_shadow.source.as_deref(), Some("perl-lsp"));
        assert_eq!(parameter_shadow.severity, Some(LspDiagnosticSeverity::WARNING));
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.variables.parameter_shadows_global"),
                )
            }),
            "native parameter shadowing spelling must not appear as a separate row beside PL107"
        );

        let duplicate = items
            .iter()
            .find(|diag| {
                diag.code
                    .as_ref()
                    .is_some_and(|code| matches!(code, NumberOrString::String(value) if value == "native.variables.duplicate_lexical"))
            })
            .ok_or("expected native duplicate lexical finding")?;
        assert_eq!(duplicate.source.as_deref(), Some("perl-lsp"));
        assert_eq!(duplicate.severity, Some(LspDiagnosticSeverity::WARNING));
        assert_eq!(
            duplicate.message,
            "Lexical variable '$x' is declared more than once in the same scope"
        );
        let data =
            duplicate.data.as_ref().ok_or("native duplicate lexical data should be populated")?;
        assert_eq!(data["code"], "native.variables.duplicate_lexical");
        assert_eq!(data["suppressionKey"], "native.variables.duplicate_lexical");
        assert_eq!(data["fixable"], true);

        // The native shadowed-lexical fact collapses into the built-in PL104
        // row at the same (range, severity).
        let shadowed = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL104"),
                )
            })
            .ok_or("expected merged shadowed lexical row")?;
        assert_eq!(shadowed.source.as_deref(), Some("perl-lsp"));
        assert_eq!(shadowed.severity, Some(LspDiagnosticSeverity::WARNING));
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.variables.shadowed_lexical"),
                )
            }),
            "native shadowed lexical spelling must not appear as a separate row beside PL104"
        );

        let require_pod_sections = items
            .iter()
            .find(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.documentation.require_pod_sections"),
                )
            })
            .ok_or("expected native required POD sections finding")?;
        assert_eq!(require_pod_sections.source.as_deref(), Some("perl-lsp"));
        assert_eq!(require_pod_sections.severity, Some(LspDiagnosticSeverity::WARNING));
        assert_eq!(
            require_pod_sections.message,
            "POD is missing required =head1 DESCRIPTION section"
        );
        let data = require_pod_sections
            .data
            .as_ref()
            .ok_or("native required POD sections data should be populated")?;
        assert_eq!(data["code"], "native.documentation.require_pod_sections");
        assert_eq!(data["suppressionKey"], "native.documentation.require_pod_sections");
        assert_eq!(data["fixable"], false);
        Ok(())
    }

    #[test]
    fn native_critic_recommended_profile_filters_pull_diagnostics()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///test.pl".parse()?;
        let mut context = PullDiagnosticsContext::new();
        context.critic_engine = CriticEngine::Native;
        context.native_critic_profile = "recommended".to_string();

        let items = get_full_items(provider.get_document_diagnostics_with_context(
            &uri,
            "my $unused = 1;\nmy $cond = 0;\nif ($cond = 1) { print $cond; }\n",
            None,
            &context,
            None,
        ));

        // #17241 F2: the profile's strict and assignment facts collapse into
        // their built-in twins exactly as push collapses them (#5088); the
        // profile filter itself is proven by which rows exist at all.
        assert!(
            items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL100"),
                )
            }),
            "recommended native critic profile should keep the strict finding row: {items:?}"
        );
        assert!(
            items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL403"),
                )
            }),
            "recommended native critic profile should keep the assignment finding row: {items:?}"
        );
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.testing.require_use_strict"),
                ) || diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.common.assignment_in_condition"),
                )
            }),
            "collapsed native spellings must not appear as separate rows: {items:?}"
        );
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.variables.unused_lexical"),
                )
            }),
            "recommended native critic profile should omit broader variable findings: {items:?}"
        );

        Ok(())
    }

    #[test]
    fn accepted_critic_state_normalizes_profile_case_and_whitespace()
    -> Result<(), Box<dyn std::error::Error>> {
        // Intended #8253/#9062 behavior change: migrated transports no longer
        // reparse a raw profile carrier with exact-token legacy semantics
        // (invalid case => strict fallback). The accepted state derivation
        // normalizes case and surrounding whitespace, so this carrier yields
        // the recommended profile: the strict-only unused-lexical rule must
        // stay absent while native rows keep flowing.
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///test.pl".parse()?;
        let mut context = PullDiagnosticsContext::new();
        context.critic_engine = CriticEngine::Native;
        context.native_critic_profile = " RECOMMENDED ".to_string();
        context.accepted_critic_snapshot =
            accepted_state(" RECOMMENDED ", 3, Vec::new(), Vec::new());

        let items = get_full_items(provider.get_document_diagnostics_with_context(
            &uri,
            "use strict;\nuse warnings;\nmy $unused = 1;\nprint 1;\n",
            None,
            &context,
            None,
        ));

        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.variables.unused_lexical"),
                )
            }),
            "accepted normalization must not widen to the strict profile: {items:?}"
        );

        Ok(())
    }

    /// `(finding canonical id, shown code)` pairs of a command outcome.
    fn outcome_pairs(outcome: PullCriticOutcome) -> Result<Vec<(String, String)>, String> {
        let PullCriticOutcome::Current(rows) = outcome else {
            return Err("expected a current critic outcome".to_string());
        };
        Ok(rows
            .into_iter()
            .map(|row| {
                let shown = match row.shown.code {
                    Some(NumberOrString::String(code)) => code,
                    _ => String::new(),
                };
                (row.finding.canonical_id().unwrap_or_default().to_string(), shown)
            })
            .collect())
    }

    #[test]
    fn critic_outcome_pairs_coincident_pragma_twins_by_alias()
    -> Result<(), Box<dyn std::error::Error>> {
        // #6969: PL100 and PL101 share one insertion range and severity, so
        // the report's overlap collapse leaves two coincident twins. Each
        // native finding must be shown under its own alias, including when
        // the strict rule is excluded and only the warnings finding remains.
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///pragmas.pl".parse()?;
        let text = "my $x = 1;\nprint $x;\n";
        let strict = "critic.testing.require_use_strict".to_string();
        let warnings = "critic.testing.require_use_warnings".to_string();

        let mut context = PullDiagnosticsContext::new();
        context.accepted_critic_snapshot = accepted_state("recommended", 3, Vec::new(), Vec::new());
        let both = outcome_pairs(provider.critic_outcome_for_document(&uri, text, &context, None))?;
        assert!(both.contains(&(strict.clone(), "PL100".to_string())), "{both:?}");
        assert!(both.contains(&(warnings.clone(), "PL101".to_string())), "{both:?}");

        let mut context = PullDiagnosticsContext::new();
        context.accepted_critic_snapshot = accepted_state(
            "recommended",
            3,
            Vec::new(),
            vec!["native.testing.require_use_strict".to_string()],
        );
        let report_codes: Vec<String> = get_full_items(
            provider.get_document_diagnostics_with_context(&uri, text, None, &context, None),
        )
        .into_iter()
        .filter_map(|diag| match diag.code {
            Some(NumberOrString::String(code)) => Some(code),
            _ => None,
        })
        .collect();
        assert!(
            report_codes.iter().any(|code| code == "PL100")
                && report_codes.iter().any(|code| code == "PL101"),
            "precondition: both ordinary pragma rows are in the report: {report_codes:?}"
        );
        let warnings_only =
            outcome_pairs(provider.critic_outcome_for_document(&uri, text, &context, None))?;
        assert!(
            warnings_only.contains(&(warnings, "PL101".to_string())),
            "warnings finding must be shown as PL101: {warnings_only:?}"
        );
        assert!(
            !warnings_only.iter().any(|(_, shown)| shown == "PL100"),
            "no finding may be shown as the strict twin: {warnings_only:?}"
        );
        Ok(())
    }

    #[test]
    fn native_critic_runtime_context_honors_include_and_exclude_filters()
    -> Result<(), Box<dyn std::error::Error>> {
        // #17241 F2: twin-covered facts (require-use-strict, assignment) collapse
        // into their built-in rows on this transport exactly as on push, so the
        // filters are proven on twin-less native rows: one the include keeps,
        // one the exclude suppresses, one the non-empty include narrows away.
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///test.pl".parse()?;
        let mut context = PullDiagnosticsContext::new();
        context.critic_engine = CriticEngine::Native;
        context.native_critic_profile = "recommended".to_string();
        context.native_critic_include = vec!["native.common.stale_dollar_at".to_string()];
        context.native_critic_exclude = vec!["native.io.unchecked_open_close".to_string()];
        context.accepted_critic_snapshot = accepted_state(
            "recommended",
            3,
            vec!["native.common.stale_dollar_at".to_string()],
            vec!["native.io.unchecked_open_close".to_string()],
        );

        let items = get_full_items(provider.get_document_diagnostics_with_context(
            &uri,
            "eval { die 'x'; };\nif ($@) { warn $@; }\nopen(FH, '<', 'f.txt');\nopen(my $fh, '<', 'g.txt');\nprint $fh;\n",
            None,
            &context,
            None,
        ));

        assert!(
            items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.common.stale_dollar_at"),
                )
            }),
            "native include should keep selected stale-dollar-at rule: {items:?}"
        );
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.io.unchecked_open_close"),
                )
            }),
            "native exclude should suppress the unchecked open/close rule: {items:?}"
        );
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.io.bareword_filehandle"),
                )
            }),
            "non-empty native include should narrow away the bareword-filehandle rule: {items:?}"
        );

        Ok(())
    }

    #[test]
    fn native_critic_include_enables_a_strict_only_rule_under_recommended()
    -> Result<(), Box<dyn std::error::Error>> {
        // Strict-only rules named in `include` used to yield no diagnostics at
        // all under the recommended profile, because the profile registry
        // never carried the rule. `native.syntax.prohibit_leading_zeros`
        // carries the include proof on its own wire identity: it has no
        // built-in twin, so the transport collapse (#5088, #17241) cannot
        // substitute a core row for it.
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///test.pl".parse()?;
        let mut context = PullDiagnosticsContext::new();
        context.critic_engine = CriticEngine::Native;
        context.native_critic_profile = "recommended".to_string();
        context.native_critic_include = vec!["native.syntax.prohibit_leading_zeros".to_string()];
        context.accepted_critic_snapshot = accepted_state(
            "recommended",
            3,
            vec!["native.syntax.prohibit_leading_zeros".to_string()],
            Vec::new(),
        );

        let items = get_full_items(provider.get_document_diagnostics_with_context(
            &uri,
            "use strict;\nuse warnings;\nmy $mode = 0777;\nprint $mode;\n",
            None,
            &context,
            None,
        ));

        assert!(
            items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "native.syntax.prohibit_leading_zeros"),
                )
            }),
            "strict-only include should run under the recommended profile: {items:?}"
        );

        Ok(())
    }

    #[test]
    fn native_critic_engine_is_default_for_pull_diagnostics()
    -> Result<(), Box<dyn std::error::Error>> {
        // The default engine is proven on a twin-less native fact: a checked-
        // contract open with no built-in twin cannot be substituted by a core
        // row, and the legacy external critic would brand its rows
        // `Perl::Critic` instead of emitting native identities.
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///test.pl".parse()?;
        let items = get_full_items(provider.get_document_diagnostics(
            &uri,
            "open(my $fh, '<', 'file.txt');\nprint $fh;\n",
            None,
            None,
        ));

        assert!(items.iter().any(|diag| {
            diag.code.as_ref().is_some_and(
                |code| matches!(code, NumberOrString::String(value) if value == "native.io.unchecked_open_close"),
            )
        }));
        assert!(!items.iter().any(|diag| {
            diag.code.as_ref().is_some_and(
                |code| matches!(code, NumberOrString::String(value) if value.contains("::")),
            )
        }));
        Ok(())
    }

    #[test]
    fn pull_overlap_rows_merge_into_one_product_row_before_projection()
    -> Result<(), Box<dyn std::error::Error>> {
        // #11918: the pull transport historically had no XOR dedup at all, so
        // the core PL603 row and the native system row appeared as duplicates.
        // The normalized seam now merges them for both transports.
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///overlap.pl".parse()?;
        let mut context = PullDiagnosticsContext::new();
        context.critic_engine = CriticEngine::Native;
        context.native_critic_profile = "strict".to_string();

        let items = get_full_items(provider.get_document_diagnostics_with_context(
            &uri,
            "use strict;\nuse warnings;\nsystem('ls');\n",
            None,
            &context,
            None,
        ));

        let pl603 = items
            .iter()
            .filter(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL603"),
                )
            })
            .count();
        assert_eq!(pl603, 1, "exactly one merged logical row carries PL603: {items:?}");
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(|code| {
                    matches!(code, NumberOrString::String(value) if value == "native.security.system_exec")
                })
            }),
            "the native spelling must ride inside the merged row: {items:?}"
        );
        Ok(())
    }

    #[test]
    fn pull_merged_system_row_preserves_the_retired_twin_suggestion_verbatim()
    -> Result<(), Box<dyn std::error::Error>> {
        // #12004: retiring the ordinary overlap twin must not retire its
        // user-visible remediation. The merged row renders the producer's
        // exact Suggestion text and related information.
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///overlap_remediation_system.pl".parse()?;
        let mut context = PullDiagnosticsContext::new();
        context.critic_engine = CriticEngine::Native;
        context.native_critic_profile = "strict".to_string();

        let items = get_full_items(provider.get_document_diagnostics_with_context(
            &uri,
            "use strict;\nuse warnings;\nsystem('ls -la');\n",
            None,
            &context,
            None,
        ));

        let pl603_rows: Vec<_> = items
            .iter()
            .filter(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL603"),
                )
            })
            .collect();
        assert_eq!(pl603_rows.len(), 1, "one merged PL603 row: {items:?}");
        assert!(
            pl603_rows[0].message.contains(
                "system() executes a shell command. Ensure input is sanitized.\nSuggestion: Use the list form: system($cmd, @args) instead of system(\"$cmd @args\") to avoid shell injection",
            ),
            "merged message must carry the twin's verbatim Suggestion text: {}",
            pl603_rows[0].message
        );
        let related = pl603_rows[0].related_information.as_deref().unwrap_or_default();
        assert!(
            related.iter().any(|info| info.message
                == "Use the list form system($cmd, @args) to avoid shell injection when arguments come from user input"),
            "merged row must keep the twin's related information: {related:?}"
        );
        Ok(())
    }

    #[test]
    fn pull_merged_undef_comparison_row_preserves_the_retired_twin_suggestion_verbatim()
    -> Result<(), Box<dyn std::error::Error>> {
        // #12004: the literal-undef PL404 row merges with its native alias;
        // the ordinary emitter's suggestion text and related information must
        // survive that merge byte-for-byte on the pull transport too.
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///overlap_remediation_undef.pl".parse()?;
        let mut context = PullDiagnosticsContext::new();
        context.critic_engine = CriticEngine::Native;
        context.native_critic_profile = "strict".to_string();

        let items = get_full_items(provider.get_document_diagnostics_with_context(
            &uri,
            "use strict;\nuse warnings;\nif (5 == undef) { }\n",
            None,
            &context,
            None,
        ));

        let pl404_rows: Vec<_> = items
            .iter()
            .filter(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL404"),
                )
            })
            .collect();
        assert_eq!(pl404_rows.len(), 1, "one merged literal-undef PL404 row: {items:?}");
        assert!(
            pl404_rows[0].message.contains(
                "Using '==' with potentially undefined value -- use 'defined()' to check first\nSuggestion: Guard with 'defined($var)' or use the '//' (defined-or) operator",
            ),
            "merged message must carry the twin's verbatim Suggestion text: {}",
            pl404_rows[0].message
        );
        let related = pl404_rows[0].related_information.as_deref().unwrap_or_default();
        assert!(
            related
                .iter()
                .any(|info| info.message == "Consider using 'defined' check or '//' operator"),
            "merged row must keep the twin's related information: {related:?}"
        );
        Ok(())
    }

    #[test]
    fn pull_overlap_merges_respect_reviewed_shapes_and_distinct_findings()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///shapes.pl".parse()?;
        let mut context = PullDiagnosticsContext::new();
        context.critic_engine = CriticEngine::Native;
        context.native_critic_profile = "strict".to_string();

        let items = get_full_items(provider.get_document_diagnostics_with_context(
            &uri,
            "use strict;\nuse warnings;\nmy $a = `ls`;\nmy $b = qx(date);\nmy $c = readpipe('id');\nif (5 == undef) { }\nif ($undeclared_var == 5) { }\nprint $a . $b . $c;\n",
            None,
            &context,
            None,
        ));

        let count_code = |needle: &str| {
            items
                .iter()
                .filter(|diag| {
                    diag.code.as_ref().is_some_and(
                        |code| matches!(code, NumberOrString::String(value) if value == needle),
                    )
                })
                .count()
        };
        assert_eq!(count_code("PL601"), 2, "backtick and qx each keep one row: {items:?}");
        assert_eq!(count_code("PL606"), 1, "readpipe keeps its own row: {items:?}");
        assert_eq!(count_code("PL604"), 0, "no exec finding in this document: {items:?}");
        // Literal-undef PL404 merges with its native alias into one row; the
        // data-flow PL404 stays a distinct built-in-only row.
        assert_eq!(count_code("PL404"), 2, "literal and data-flow PL404 rows: {items:?}");
        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(|code| {
                    matches!(code, NumberOrString::String(value) if value == "native.common.undef_comparison")
                })
            }),
            "the native literal spelling rides inside its merged row: {items:?}"
        );
        Ok(())
    }

    #[test]
    fn pull_suppression_by_compat_spelling_removes_the_complete_alias_row()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///suppress.pl".parse()?;
        let mut context = PullDiagnosticsContext::new();
        context.critic_engine = CriticEngine::Native;
        context.native_critic_profile = "strict".to_string();

        let items = get_full_items(provider.get_document_diagnostics_with_context(
            &uri,
            "## no critic PL603\nuse strict;\nuse warnings;\nsystem('ls');\n",
            None,
            &context,
            None,
        ));

        assert!(
            !items.iter().any(|diag| {
                diag.code.as_ref().is_some_and(
                    |code| matches!(code, NumberOrString::String(value) if value == "PL603"),
                )
            }),
            "suppression must remove the whole logical row in the pull path too: {items:?}"
        );
        Ok(())
    }

    #[test]
    fn unknown_subroutine_attribute_syntax_error_stays_warning()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///test.pl".parse()?;
        let diagnostic = provider.parse_error_to_diagnostic(
            &uri,
            "sub foo :wat {}",
            &ParseError::SyntaxError {
                location: 8,
                message: "unknown subroutine attribute ':wat'".to_string(),
            },
        );

        assert_eq!(diagnostic.code, Some(NumberOrString::String("PL002".to_string())));
        assert_eq!(diagnostic.severity, Some(LspDiagnosticSeverity::WARNING));
        let data = diagnostic.data.as_ref().ok_or("data should be populated")?;
        assert_eq!(data["code"], "PL002");
        Ok(())
    }

    // ── pending-parse gap (#3396 PR4 / #7480) ─────────────────────────────
    //
    // `get_workspace_diagnostics_with_context` is not reachable from the live
    // `workspace/diagnostic` JSON-RPC dispatch today (the hand-rolled
    // `LspServer::handle_workspace_diagnostic` in `runtime/diagnostics.rs`
    // handles that request directly and is exercised in
    // `tests/pull_diagnostics_freshness_tests.rs`). It remains public API on
    // `PullDiagnosticsProvider`, so it must uphold the pending-parse policy:
    // a `DocumentState` with no current-generation `ParsedSnapshot` is an
    // explicitly not-ready subject — its report is returned in full but never
    // carries a reusable result ID and never comes back as `Unchanged`,
    // even when the client echoes a known prior ID.
    // `DocumentState::new` never publishes a snapshot, so `current_parsed()`
    // is `None` by construction -- exactly the gap state.

    #[test]
    fn workspace_diagnostics_returns_full_without_result_id_for_gapped_doc_with_known_prior()
    -> Result<(), Box<dyn std::error::Error>> {
        let doc = DocumentState::new("my $x = 1;\n", 1);
        assert!(doc.current_parsed().is_none(), "fresh DocumentState must have no snapshot yet");

        let mut documents = HashMap::new();
        documents.insert("file:///gap_known.pl".to_string(), doc);
        let previous_result_ids =
            vec![("file:///gap_known.pl".parse()?, "stale-result-id".to_string())];

        let provider = PullDiagnosticsProvider::new();
        let report = provider.get_workspace_diagnostics(&documents, previous_result_ids);
        assert_eq!(report.items.len(), 1);
        match &report.items[0] {
            WorkspaceDocumentDiagnosticReport::Full(full) => {
                assert!(
                    full.full_document_diagnostic_report.result_id.is_none(),
                    "a not-ready (gapped) subject must not receive a reusable resultId"
                );
                Ok(())
            }
            other => Err(format!(
                "expected a Full report without resultId for a pending-parse-gap document \
                 with a known prior ID, got: {other:?}"
            )
            .into()),
        }
    }

    #[test]
    fn workspace_diagnostics_falls_through_for_gapped_doc_without_known_result_id()
    -> Result<(), Box<dyn std::error::Error>> {
        let doc = DocumentState::new("my $x = 1;\n", 1);
        assert!(doc.current_parsed().is_none(), "fresh DocumentState must have no snapshot yet");

        let mut documents = HashMap::new();
        documents.insert("file:///gap_unknown.pl".to_string(), doc);

        let provider = PullDiagnosticsProvider::new();
        let report = provider.get_workspace_diagnostics(&documents, Vec::new());
        assert_eq!(report.items.len(), 1);
        match &report.items[0] {
            WorkspaceDocumentDiagnosticReport::Full(full) => {
                assert!(
                    full.full_document_diagnostic_report.result_id.is_none(),
                    "a not-ready (gapped) subject must not receive a reusable resultId"
                );
                assert!(
                    full.full_document_diagnostic_report.items.is_empty(),
                    "no current-generation AST means no diagnostics can be computed"
                );
                Ok(())
            }
            other => Err(format!(
                "expected a (empty) Full report without resultId when there is no previous \
                 resultId to protect, got: {other:?}"
            )
            .into()),
        }
    }

    // ── complete-subject result identity (#7480) ──────────────────────────

    fn full_result_id(report: &DocumentDiagnosticReport) -> Option<String> {
        match report {
            DocumentDiagnosticReport::Full(full) => {
                full.full_document_diagnostic_report.result_id.clone()
            }
            DocumentDiagnosticReport::Unchanged(unchanged) => {
                Some(unchanged.unchanged_document_diagnostic_report.result_id.clone())
            }
        }
    }

    /// Review probe: a disabled accepted state must not delete ordinary core
    /// rows. `PL603` is a core security lint about shell injection; it carries
    /// a critic overlap observation (#11918) only so a merged logical row can
    /// replace it when the native critic actually runs. With critic disabled no
    /// replacement is produced, so the ordinary row must survive.
    #[test]
    fn disabled_critic_state_retains_core_overlap_carrier_rows()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = native_document_uri("disabled_carrier.pl").parse()?;
        let source = "my $path = 'f.txt';
system($path);
";

        let mut context = PullDiagnosticsContext::new();
        context.critic_engine = CriticEngine::Native;
        let mut disabled_config = ServerConfig::default();
        disabled_config.perlcritic_enabled = false;
        context.accepted_critic_snapshot = AcceptedCriticSnapshot::capture(
            &disabled_config,
            Some(PROVIDER_DEFAULT_ROOT_AUTHORITY),
        );
        context.perlcritic_enabled = false;

        let report =
            provider.get_document_diagnostics_with_context(&uri, source, None, &context, None);
        if full_result_id(&report).is_none() {
            return Err("a current Disabled snapshot must remain reusable".into());
        }
        let items = get_full_items(report);

        if has_native_critic_row(&items) {
            return Err("a Disabled snapshot must not publish native rows".into());
        }

        let has_pl603 = items.iter().any(|diag| {
            diag.code
                .as_ref()
                .is_some_and(|code| matches!(code, NumberOrString::String(v) if v == "PL603"))
        });
        if !has_pl603 {
            return Err(format!(
                "disabling native Critic must retain PL603; got: {:?}",
                items.iter().filter_map(|d| d.code.clone()).collect::<Vec<_>>()
            )
            .into());
        }
        Ok(())
    }

    // ── accepted-state currentness at the pull result boundary (#13304) ────

    fn native_document_uri(filename: &str) -> String {
        let root = if cfg!(windows) { "file:///C:/" } else { "file:///" };
        format!("{root}{filename}")
    }

    /// Build the strict native context the currentness proofs share.
    fn strict_native_context() -> PullDiagnosticsContext {
        let mut context = PullDiagnosticsContext::new();
        context.critic_engine = CriticEngine::Native;
        context.native_critic_profile = "strict".to_string();
        context.accepted_critic_snapshot = strict_accepted_state(3);
        context.perlcritic_severity = 3;
        context
    }

    fn has_native_critic_row(items: &[LspDiagnostic]) -> bool {
        items.iter().any(|diag| {
            diag.code.as_ref().is_some_and(|code| {
                matches!(code, NumberOrString::String(value) if value.starts_with("native."))
            })
        })
    }

    /// #13304: a pull run whose accepted policy moved underneath it must
    /// neither publish its native rows nor hand back a reusable result ID. An
    /// implementation that passes `RunGate::open()` for currentness (the state
    /// this repaired) returns the dead-policy rows and caches them.
    #[test]
    fn moved_policy_withholds_native_rows_and_reusable_result_id()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = native_document_uri("pull_currentness.pl").parse()?;
        // The liveness probe is a twin-less native fact (#17241 F2): a
        // checked-contract open has no built-in twin, so its row survives the
        // transport collapse and proves the critic actually contributed.
        let source = "my $x = 1;
open(my $fh, '<', 'f.txt');
print $fh;
";

        // Control: with the accepted policy still live, this subject really
        // does produce native rows and a reusable ID — so the assertions below
        // are discriminating rather than vacuous.
        let current = strict_native_context();
        let live =
            provider.get_document_diagnostics_with_context(&uri, source, None, &current, None);
        assert!(
            has_native_critic_row(&get_full_items(live.clone())),
            "the fixture must produce native critic rows while the policy is live"
        );
        assert!(
            full_result_id(&live).is_some(),
            "a fully current subject must carry a reusable result ID"
        );

        // The accepted policy is dead for the whole run.
        let mut moved = strict_native_context();
        moved.accepted_state_currentness =
            AcceptedStateCurrentness::new(std::sync::Arc::new(|| false));
        let report =
            provider.get_document_diagnostics_with_context(&uri, source, None, &moved, None);

        assert!(
            !has_native_critic_row(&get_full_items(report.clone())),
            "rows produced under a dead policy must not reach the client"
        );
        assert!(
            full_result_id(&report).is_none(),
            "a report that dropped its critic rows must not be cacheable as current"
        );
        Ok(())
    }

    /// #13304: the gate must also close for a policy that was live when the
    /// report subject was composed and moved while rules evaluated. Checking
    /// currentness only before collection leaves this run cacheable.
    #[test]
    fn policy_moving_during_collection_withholds_the_reusable_result_id()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = native_document_uri("pull_currentness_race.pl").parse()?;

        // Current for identity composition and service settlement, dead only
        // at the report boundary. This is the exact early-append falsifier.
        let observations = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&observations);
        let mut context = strict_native_context();
        context.accepted_state_currentness =
            AcceptedStateCurrentness::new(std::sync::Arc::new(move || {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2
            }));

        let report = provider.get_document_diagnostics_with_context(
            &uri,
            "my $path = 'f.txt';
system($path);
",
            None,
            &context,
            None,
        );

        if observations.load(std::sync::atomic::Ordering::SeqCst) <= 1 {
            return Err("the currentness authority must be consulted again after collection".into());
        }
        if full_result_id(&report).is_some() {
            return Err(
                "a policy that moved during collection must suppress the reusable result ID".into(),
            );
        }
        let items = get_full_items(report);
        if has_native_critic_row(&items) {
            return Err(
                "service-current native rows must remain staged when the report boundary is stale"
                    .into(),
            );
        }
        if !items.iter().any(|diagnostic| {
            matches!(&diagnostic.code, Some(NumberOrString::String(code)) if code == "PL603")
        }) {
            return Err(
                "withholding the staged Critic contribution must preserve the core overlap carrier"
                    .into(),
            );
        }
        Ok(())
    }

    /// Exact same complete subject/profile → deterministic same ID and a valid
    /// `Unchanged` on the next pull (#7480 fixture).
    #[test]
    fn pull_document_unchanged_for_identical_complete_subject()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = native_document_uri("identity_stable.pl").parse()?;
        let context = PullDiagnosticsContext::new();

        let first = provider.get_document_diagnostics_with_context(
            &uri,
            "my $x = 1;\n",
            None,
            &context,
            None,
        );
        let result_id = full_result_id(&first).ok_or("full report must carry a reusable ID")?;

        let second = provider.get_document_diagnostics_with_context(
            &uri,
            "my $x = 1;\n",
            Some(result_id.clone()),
            &context,
            None,
        );
        match &second {
            DocumentDiagnosticReport::Unchanged(unchanged) => {
                assert_eq!(
                    unchanged.unchanged_document_diagnostic_report.result_id, result_id,
                    "unchanged response must echo the composed subject ID"
                );
            }
            other => Err(format!("expected Unchanged for identical subject, got: {other:?}"))?,
        }

        Ok(())
    }

    #[test]
    fn matching_previous_id_with_moved_subject_never_returns_unchanged()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = native_document_uri("identity_moved_before_unchanged.pl").parse()?;
        let source = "my $x = 1;\n";
        let baseline_context = strict_native_context();
        let first = provider.get_document_diagnostics_with_context(
            &uri,
            source,
            None,
            &baseline_context,
            None,
        );
        let previous = full_result_id(&first).ok_or("baseline result ID missing")?;

        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = std::sync::Arc::clone(&calls);
        let mut moved = baseline_context;
        moved.accepted_state_currentness =
            AcceptedStateCurrentness::new(std::sync::Arc::new(move || {
                observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
            }));
        let report = provider.get_document_diagnostics_with_context(
            &uri,
            source,
            Some(previous),
            &moved,
            None,
        );
        if !matches!(report, DocumentDiagnosticReport::Full(_)) {
            return Err("a moved accepted snapshot must never return Unchanged".into());
        }
        Ok(())
    }

    /// Source-identical but later document instance (generation advance) is a
    /// different subject than the pre-edit instance (#7480 fixture).
    #[test]
    fn pull_document_full_after_generation_advance_with_identical_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = native_document_uri("identity_generation.pl").parse()?;
        let context = PullDiagnosticsContext::new();

        let before = DocumentState::new("my $x = 1;\n", 1);
        let first = provider.get_document_diagnostics_with_context(
            &uri,
            "my $x = 1;\n",
            None,
            &context,
            Some(&before),
        );
        let before_id = full_result_id(&first).ok_or("expected reusable ID before edit")?;

        // Simulate edit + revert to identical bytes: generation advanced.
        let after = DocumentState::new("my $y = 9;\nmy $x = 1;\n", 3);
        let second = provider.get_document_diagnostics_with_context(
            &uri,
            "my $y = 9;\nmy $x = 1;\n",
            Some(before_id.clone()),
            &context,
            Some(&after),
        );
        let after_id =
            full_result_id(&second).ok_or("edited content must produce a fresh reusable ID")?;
        assert_ne!(before_id, after_id, "a source edit must supersede the prior result");

        Ok(())
    }

    /// Behavior-bearing configuration movement over unchanged bytes must move
    /// the ID (negative control: keeping the old ID would authorize false
    /// `Unchanged`) (#7480 fixture/negative control).
    #[test]
    fn pull_document_supersedes_on_config_movement_over_unchanged_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = native_document_uri("identity_config.pl").parse()?;
        let mut context = PullDiagnosticsContext::new();

        let first = provider.get_document_diagnostics_with_context(
            &uri,
            "my $x = 1;\n",
            None,
            &context,
            None,
        );
        let baseline_id = full_result_id(&first).ok_or("expected reusable baseline ID")?;

        // Accepted severity movement with identical bytes.
        context.accepted_critic_snapshot = strict_accepted_state(4);
        let severity_moved = provider.get_document_diagnostics_with_context(
            &uri,
            "my $x = 1;\n",
            Some(baseline_id.clone()),
            &context,
            None,
        );
        let severity_id =
            full_result_id(&severity_moved).ok_or("config-moved report must stay reusable")?;
        assert_ne!(
            baseline_id, severity_id,
            "accepted-config movement must invalidate the prior result ID"
        );

        // Negotiated projection movement (markup support) with identical bytes.
        let mut context = PullDiagnosticsContext::new();
        context.projection.markup_messages = true;
        let markup_moved = provider.get_document_diagnostics_with_context(
            &uri,
            "my $x = 1;\n",
            Some(severity_id.clone()),
            &context,
            None,
        );
        assert!(matches!(markup_moved, DocumentDiagnosticReport::Full(_)));
        assert_ne!(
            Some(severity_id),
            full_result_id(&markup_moved),
            "projection-profile movement must invalidate the prior result ID"
        );

        Ok(())
    }

    /// Deprecated raw selector fields are migration observations only. They
    /// cannot select product behaviour or move the accepted Critic result ID.
    #[test]
    fn raw_legacy_selector_movement_changes_neither_rows_nor_identity()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = native_document_uri("identity_raw_observation.pl").parse()?;
        let source = "my $x = 1;\n";
        let baseline_context = strict_native_context();
        let baseline = provider.get_document_diagnostics_with_context(
            &uri,
            source,
            None,
            &baseline_context,
            None,
        );
        let baseline_id = full_result_id(&baseline).ok_or("baseline result ID missing")?;
        let baseline_items = get_full_items(baseline);

        let mut observed = baseline_context.clone();
        observed.critic_engine = CriticEngine::Legacy;
        observed.perlcritic_enabled = false;
        observed.perlcritic_severity = 5;
        observed.perlcritic_profile = Some("/ignored/.perlcriticrc".to_string());
        observed.native_critic_profile = "recommended".to_string();
        observed.native_critic_include = vec!["ignored.include".to_string()];
        observed.native_critic_exclude = vec!["ignored.exclude".to_string()];

        let report =
            provider.get_document_diagnostics_with_context(&uri, source, None, &observed, None);
        if full_result_id(&report).as_deref() != Some(baseline_id.as_str()) {
            return Err("raw selector observations must not move the result ID".into());
        }
        if get_full_items(report) != baseline_items {
            return Err("raw selector observations must not move product behaviour".into());
        }
        Ok(())
    }

    /// Include/resolver environment movement over unchanged bytes must move
    /// the ID (#7480 fixture).
    #[test]
    fn pull_document_supersedes_on_resolver_environment_movement()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = native_document_uri("identity_resolver.pl").parse()?;
        let mut context = PullDiagnosticsContext::new();

        let first = provider.get_document_diagnostics_with_context(
            &uri,
            "my $x = 1;\n",
            None,
            &context,
            None,
        );
        let baseline_id = full_result_id(&first).ok_or("expected reusable baseline ID")?;

        context.include_paths = vec!["/opt/site/lib".to_string()];
        let moved = provider.get_document_diagnostics_with_context(
            &uri,
            "my $x = 1;\n",
            Some(baseline_id),
            &context,
            None,
        );

        assert_ne!(
            PullDiagnosticsContext::new().include_paths,
            context.include_paths,
            "fixture must actually move the resolver environment"
        );
        assert!(
            matches!(moved, DocumentDiagnosticReport::Full(_)),
            "resolver-environment movement must supersede, never return Unchanged"
        );

        Ok(())
    }

    /// A prior ID minted under a foreign/older scheme never authorizes
    /// `Unchanged`, even over identical bytes (#7480 fixture/negative control).
    #[test]
    fn pull_document_treats_foreign_schema_prior_as_full() -> Result<(), Box<dyn std::error::Error>>
    {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = native_document_uri("identity_foreign_prior.pl").parse()?;
        let context = PullDiagnosticsContext::new();

        let report = provider.get_document_diagnostics_with_context(
            &uri,
            "my $x = 1;\n",
            Some("5d41402abc4b2a76b9719d911017c592".to_string()),
            &context,
            None,
        );

        assert!(
            matches!(report, DocumentDiagnosticReport::Full(_)),
            "an unknown-schema prior ID must produce full, not unchanged"
        );

        Ok(())
    }

    /// Document and partial-workspace transports mint identical per-document
    /// IDs through the same identity authority (#7480 fixture).
    #[test]
    fn document_and_workspace_transports_share_per_document_identity()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri_str = native_document_uri("identity_shared.pl");
        let uri: Uri = uri_str.parse()?;
        let content = "my $x = 1;\n";
        let context = PullDiagnosticsContext::new();

        let document_report =
            provider.get_document_diagnostics_with_context(&uri, content, None, &context, None);
        let document_id =
            full_result_id(&document_report).ok_or("document transport must mint a reusable ID")?;

        let partial = provider.get_workspace_diagnostics_partial_with_context(
            &[(uri_str, content.into())],
            8,
            &|_| context.clone(),
        );
        let [chunk] = partial.as_slice() else {
            return Err("expected exactly one partial chunk".into());
        };
        let [item] = chunk.items.as_slice() else {
            return Err("expected exactly one partial item".into());
        };
        let WorkspaceDocumentDiagnosticReport::Full(workspace_full) = item else {
            return Err(format!("expected workspace Full report, got: {item:?}").into());
        };

        assert_eq!(
            workspace_full.full_document_diagnostic_report.result_id.as_deref(),
            Some(document_id.as_str()),
            "workspace partial items must reuse the document identity authority"
        );

        Ok(())
    }

    // ── pull-text snapshot reuse gate (#7286) ──

    /// Build a `DocumentState` at generation 1 with a real published parse
    /// snapshot for `text`, using the same guarded construction path
    /// production publication uses.
    fn doc_state_with_published_snapshot(text: &str) -> DocumentState {
        let mut doc_state = DocumentState::new(text, 1);
        let generation = doc_state.current_generation();
        let mut parser = perl_parser::Parser::new(text);
        let (ast, errors) = match parser.parse() {
            Ok(ast) => (Some(ast), parser.errors().to_vec()),
            Err(e) => (None, vec![e]),
        };
        let ast_arc = ast.map(std::sync::Arc::new);
        let snapshot = std::sync::Arc::new(crate::state::ParsedSnapshot::from_parse_result(
            generation, text, ast_arc, errors,
        ));
        assert!(doc_state.publish_parsed_if_current(generation, snapshot));
        doc_state
    }

    /// When `content` exactly matches `doc_state`'s published text, the
    /// pull-text path reuses that snapshot's AST/parse-errors/analysis
    /// instead of re-parsing. Proven directly (not just by output
    /// equivalence): reuse necessarily calls `snapshot.diagnostic_analysis()`,
    /// which is observable as the snapshot's build count going from 0 to 1 --
    /// a re-parse path would never touch this snapshot's cell at all, so the
    /// count would stay 0.
    #[test]
    fn text_reuse_gate_reuses_matching_doc_state_snapshot() -> Result<(), Box<dyn std::error::Error>>
    {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///reuse.pl".parse()?;
        let context = PullDiagnosticsContext::new();
        let content = "sub f { my $unused = 1; print $undeclared; }\n";

        let doc_state = doc_state_with_published_snapshot(content);
        let snapshot_before =
            doc_state.current_parsed().ok_or("snapshot must be published and current")?;
        assert_eq!(
            snapshot_before.diagnostic_analysis_build_count(),
            0,
            "the snapshot's analysis cell must start unbuilt"
        );

        let _ = provider.collect_diagnostics_for_text_with_context(
            &uri,
            content,
            &context,
            Some(&doc_state),
        );

        let snapshot_after =
            doc_state.current_parsed().ok_or("snapshot must still be published and current")?;
        assert_eq!(
            snapshot_after.diagnostic_analysis_build_count(),
            1,
            "an exact content match must reuse doc_state's snapshot, which builds its \
             diagnostic analysis exactly once through the shared cell"
        );

        Ok(())
    }

    /// When `content` does NOT match `doc_state.text` (a stale or differing
    /// buffer), the pull-text path must fall back to re-parsing `content`
    /// rather than reusing the stale snapshot. Proven two ways: (1) the stale
    /// snapshot's analysis cell is never touched (build count stays 0), and
    /// (2) the returned diagnostics describe `content`, not the stale text --
    /// they equal the diagnostics produced with no `doc_state` at all, and do
    /// NOT contain a diagnostic that only the stale text would produce.
    #[test]
    fn text_reuse_gate_falls_back_to_reparse_when_content_differs()
    -> Result<(), Box<dyn std::error::Error>> {
        let provider = PullDiagnosticsProvider::new();
        let uri: Uri = "file:///stale.pl".parse()?;
        let context = PullDiagnosticsContext::new();

        let stale_text = "sub stale_fn { my $stale_marker_unused = 1; }\n";
        let doc_state = doc_state_with_published_snapshot(stale_text);

        let fresh_content = "print $totally_different_undeclared;\n";
        assert_ne!(doc_state.text, fresh_content, "fixture must actually differ from doc_state");

        // Both routes now stage a `PendingPullDiagnostics` (#9062); the report
        // boundary is where critic rows are committed or withheld, so the
        // equivalence claim is made at that same boundary.
        let (reused_path, _) = provider.finalize_pending_diagnostics(
            &uri,
            fresh_content,
            &context,
            provider.collect_diagnostics_for_text_with_context(
                &uri,
                fresh_content,
                &context,
                Some(&doc_state),
            ),
        );
        let (reparsed_directly, _) = provider.finalize_pending_diagnostics(
            &uri,
            fresh_content,
            &context,
            provider.collect_diagnostics_for_text_with_context(&uri, fresh_content, &context, None),
        );

        assert_eq!(
            reused_path, reparsed_directly,
            "a content mismatch must force re-parsing `content`, producing the same result as \
             calling with no doc_state at all"
        );
        assert!(
            !reused_path.iter().any(|d| d.message.contains("stale_marker_unused")),
            "the stale snapshot's own diagnostics must never leak in on a content mismatch"
        );

        let snapshot_after =
            doc_state.current_parsed().ok_or("snapshot must still be published and current")?;
        assert_eq!(
            snapshot_after.diagnostic_analysis_build_count(),
            0,
            "the stale snapshot's analysis cell must never be touched on a content mismatch"
        );

        Ok(())
    }

    /// A workspace request is a collection of document transactions, not one
    /// root transaction cloned across every item. Root A is deliberately
    /// Disabled while root B is strict-native; both full and partial APIs must
    /// resolve the contradictory authority for each URI independently.
    #[test]
    fn workspace_full_and_partial_capture_a_sealed_context_per_document()
    -> Result<(), Box<dyn std::error::Error>> {
        const ROOT_A: &str = if cfg!(windows) { "C:/root-a" } else { "/root-a" };
        const ROOT_B: &str = if cfg!(windows) { "C:/root-b" } else { "/root-b" };
        const URI_A: &str =
            if cfg!(windows) { "file:///C:/root-a/a.pl" } else { "file:///root-a/a.pl" };
        const URI_B: &str =
            if cfg!(windows) { "file:///C:/root-b/b.pl" } else { "file:///root-b/b.pl" };
        // The native-presence probe is a twin-less native fact (#17241 F2): a
        // checked-contract open survives the transport collapse, so only a
        // root whose own critic authority is live reports it.
        const SOURCE: &str = "my $x = 1;\nprint $x;\nopen(my $fh, '<', 'f.txt');\nprint $fh;\n";

        fn context_for(uri: &str) -> PullDiagnosticsContext {
            let (root, enabled) = if uri == URI_A { (ROOT_A, false) } else { (ROOT_B, true) };
            let mut context = PullDiagnosticsContext::new();
            context.identity_root_key = Some(root.to_string());
            context.workspace_root = Some(PathBuf::from(root));
            context.identity_root_path = Some(PathBuf::from(root));
            context.accepted_critic_snapshot = if enabled {
                accepted_state_at_root("strict", 3, Vec::new(), Vec::new(), root)
            } else {
                let mut disabled_config = ServerConfig::default();
                disabled_config.perlcritic_enabled = false;
                AcceptedCriticSnapshot::capture(&disabled_config, Some(root))
            };
            context
        }

        fn current_document() -> Result<DocumentState, Box<dyn std::error::Error>> {
            let mut parser = Parser::new(SOURCE);
            let ast = parser.parse().map_err(|error| error.to_string())?;
            let errors = parser.errors().to_vec();
            let mut document = DocumentState::new(SOURCE, 1);
            let generation = document.current_generation();
            let snapshot = crate::state::ParsedSnapshot::from_parse_result(
                generation,
                SOURCE,
                Some(std::sync::Arc::new(ast)),
                errors,
            );
            if !document.publish_parsed_if_current(generation, std::sync::Arc::new(snapshot)) {
                return Err("current parse snapshot must publish".into());
            }
            Ok(document)
        }

        fn native_presence(
            items: &[WorkspaceDocumentDiagnosticReport],
            uri: &str,
        ) -> Result<(bool, Option<String>), Box<dyn std::error::Error>> {
            let item = items
                .iter()
                .find(|item| match item {
                    WorkspaceDocumentDiagnosticReport::Full(full) => full.uri.to_string() == uri,
                    WorkspaceDocumentDiagnosticReport::Unchanged(unchanged) => {
                        unchanged.uri.to_string() == uri
                    }
                })
                .ok_or_else(|| format!("missing workspace item for {uri}"))?;
            let WorkspaceDocumentDiagnosticReport::Full(full) = item else {
                return Err(format!("expected Full workspace item for {uri}").into());
            };
            Ok((
                has_native_critic_row(&full.full_document_diagnostic_report.items),
                full.full_document_diagnostic_report.result_id.clone(),
            ))
        }

        let provider = PullDiagnosticsProvider::new();
        let mut documents = HashMap::new();
        documents.insert(URI_A.to_string(), current_document()?);
        documents.insert(URI_B.to_string(), current_document()?);
        let full =
            provider.get_workspace_diagnostics_with_context(&documents, Vec::new(), &context_for);
        let full_a = native_presence(&full.items, URI_A)?;
        let full_b = native_presence(&full.items, URI_B)?;
        if full_a.0 || !full_b.0 {
            return Err("full workspace reused one root's Critic authority across documents".into());
        }
        if full_a.1.is_none() || full_b.1.is_none() || full_a.1 == full_b.1 {
            return Err("full workspace identities must bind each document's distinct root".into());
        }

        let partial = provider.get_workspace_diagnostics_partial_with_context(
            &[(URI_A.to_string(), SOURCE.to_string()), (URI_B.to_string(), SOURCE.to_string())],
            8,
            &context_for,
        );
        let partial_items = partial.first().ok_or("expected one partial workspace chunk")?;
        let partial_a = native_presence(&partial_items.items, URI_A)?;
        let partial_b = native_presence(&partial_items.items, URI_B)?;
        if partial_a.0 || !partial_b.0 {
            return Err(
                "partial workspace reused one root's Critic authority across documents".into()
            );
        }
        if partial_a.1.is_none() || partial_b.1.is_none() || partial_a.1 == partial_b.1 {
            return Err(
                "partial workspace identities must bind each document's distinct root".into()
            );
        }
        Ok(())
    }

    /// Full and partial workspace reports obey the same report-boundary
    /// commit-or-withhold law when accepted policy moves after service
    /// settlement.
    #[test]
    fn workspace_full_and_partial_withhold_the_same_stale_contribution()
    -> Result<(), Box<dyn std::error::Error>> {
        const URI: &str = if cfg!(windows) {
            "file:///C:/workspace_transaction_parity.pl"
        } else {
            "file:///workspace_transaction_parity.pl"
        };
        const SOURCE: &str = "my $path = 'f.txt';\nsystem($path);\n";

        fn moving_context() -> PullDiagnosticsContext {
            let observations = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let seen = std::sync::Arc::clone(&observations);
            let mut context = strict_native_context();
            context.accepted_state_currentness =
                AcceptedStateCurrentness::new(std::sync::Arc::new(move || {
                    seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2
                }));
            context
        }

        fn current_document() -> Result<DocumentState, Box<dyn std::error::Error>> {
            let mut parser = Parser::new(SOURCE);
            let ast = parser.parse().map_err(|error| error.to_string())?;
            let errors = parser.errors().to_vec();
            let mut document = DocumentState::new(SOURCE, 1);
            let generation = document.current_generation();
            let snapshot = crate::state::ParsedSnapshot::from_parse_result(
                generation,
                SOURCE,
                Some(std::sync::Arc::new(ast)),
                errors,
            );
            if !document.publish_parsed_if_current(generation, std::sync::Arc::new(snapshot)) {
                return Err("current parse snapshot must publish".into());
            }
            Ok(document)
        }

        fn verify_withheld(
            report: &WorkspaceFullDocumentDiagnosticReport,
        ) -> Result<Vec<LspDiagnostic>, Box<dyn std::error::Error>> {
            let full = &report.full_document_diagnostic_report;
            if full.result_id.is_some() {
                return Err("stale workspace Critic subject must not carry a result ID".into());
            }
            if has_native_critic_row(&full.items) {
                return Err(
                    "stale workspace Critic contribution must not publish native rows".into()
                );
            }
            if !full.items.iter().any(|diagnostic| {
                matches!(&diagnostic.code, Some(NumberOrString::String(code)) if code == "PL603")
            }) {
                return Err("withholding must retain the PL603 overlap carrier".into());
            }
            Ok(full.items.clone())
        }

        let provider = PullDiagnosticsProvider::new();
        let mut documents = HashMap::new();
        documents.insert(URI.to_string(), current_document()?);
        let full = provider
            .get_workspace_diagnostics_with_context(&documents, Vec::new(), &|_| moving_context());
        let [full_item] = full.items.as_slice() else {
            return Err("expected one full-workspace item".into());
        };
        let WorkspaceDocumentDiagnosticReport::Full(full_report) = full_item else {
            return Err("expected full-workspace Full report".into());
        };
        let full_items = verify_withheld(full_report)?;

        let partial = provider.get_workspace_diagnostics_partial_with_context(
            &[(URI.to_string(), SOURCE.to_string())],
            8,
            &|_| moving_context(),
        );
        let [chunk] = partial.as_slice() else {
            return Err("expected one partial-workspace chunk".into());
        };
        let [partial_item] = chunk.items.as_slice() else {
            return Err("expected one partial-workspace item".into());
        };
        let WorkspaceDocumentDiagnosticReport::Full(partial_report) = partial_item else {
            return Err("expected partial-workspace Full report".into());
        };
        let partial_items = verify_withheld(partial_report)?;
        if full_items != partial_items {
            return Err("full and partial workspace transactions must withhold identically".into());
        }
        Ok(())
    }

    /// Both identity-root fields exist for different jobs, and the default
    /// provider shape is deliberately *key without path*: a key establishes root
    /// authority, while the path only positions a document inside that root.
    /// Asserting the shape here keeps the standalone branch load-bearing rather
    /// than incidental — with no path, a document cannot be positioned inside the
    /// root and must fall back to its own directory, which is exactly the
    /// configuration every provider default produces.
    #[test]
    fn provider_default_contexts_carry_root_authority_without_a_root_path() {
        let contexts = [("new", PullDiagnosticsContext::new())];
        for (label, context) in contexts {
            assert_eq!(
                context.identity_root_key.as_deref(),
                Some(PROVIDER_DEFAULT_ROOT_AUTHORITY),
                "{label} must establish provider-default root authority"
            );
            assert_eq!(
                context.identity_root_path, None,
                "{label} must not claim a filesystem root it never resolved"
            );
        }
    }

    /// A missing path is not a missing key. These two `None`s mean different
    /// things — no key yields no reusable ID at all, while no path only forces a
    /// standalone identity — so a caller must be able to tell them apart on the
    /// same value.
    #[test]
    fn root_key_and_root_path_are_independently_observable() {
        let mut context = PullDiagnosticsContext::new();
        context.identity_root_path = Some(PathBuf::from("/ws"));
        assert!(context.identity_root_key.is_some() && context.identity_root_path.is_some());

        context.identity_root_path = None;
        assert!(
            context.identity_root_key.is_some(),
            "clearing the root path must not clear root authority"
        );

        context.identity_root_key = None;
        context.identity_root_path = Some(PathBuf::from("/ws"));
        assert!(
            context.identity_root_key.is_none() && context.identity_root_path.is_some(),
            "a root path must not stand in for absent root authority"
        );
    }

    /// The hand-written `Debug` impl enumerates fields explicitly, so a newly
    /// added field is easy to omit. Render both states and discriminate between
    /// them, so an omission fails here instead of silently degrading diagnostics.
    #[test]
    fn debug_renders_the_identity_root_path_in_both_states() {
        let mut context = PullDiagnosticsContext::new();
        let without = format!("{context:?}");
        assert!(
            without.contains("identity_root_path: None"),
            "default Debug must render the absent root path: {without}"
        );

        context.identity_root_path = Some(PathBuf::from("/ws/root"));
        let with = format!("{context:?}");
        assert!(with.contains("/ws/root"), "Debug must render a present root path: {with}");
        assert_ne!(without, with, "Debug must discriminate the two root-path states");
    }
}
