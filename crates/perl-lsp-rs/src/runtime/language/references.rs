//! Reference handlers for find references and document highlights
//!
//! Handles textDocument/references and textDocument/documentHighlight requests.
//!
//! # Lifecycle-Aware Behavior
//!
//! Uses `IndexCoordinator` for state-aware dispatch:
//! - **Ready state**: Full workspace index + text search across all files
//! - **Building/Degraded state**: Same-file semantic analysis + open document scan

use super::super::{DocumentHighlightProvider, LspServer, Value, json};
use super::reference_text::{
    TextReferenceQuery, callable_declarations, finalize_named_reference_locations,
    normalized_text_query, search_document_texts_with_declarations,
    shrink_declaration_span_to_name_span, uri_keys_from_reference_locations,
};
use crate::protocol::{
    JsonRpcError, JsonRpcId, REQUEST_CANCELLED, REQUEST_FAILED, req_position, req_uri,
};
use crate::runtime::window::RequestProgressGuard;
use crate::state::{reference_search_deadline, references_cap};
use crate::util::token_under_cursor;
use std::collections::BinaryHeap;
use std::time::Instant;

/// Serialize a slice of typed values to a JSON array (#4995).
fn to_json_array<T: serde::Serialize>(values: &[T]) -> Value {
    serde_json::to_value(values).unwrap_or(Value::Array(Vec::new()))
}

#[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
use perl_lsp_rs_core::providers::navigation::references_shadow::{
    ReferencesCutoverResult, find_references_live_source_backed,
};
#[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
use perl_lsp_rs_core::providers::semantic_port::{
    SemanticQueriesResolveSource, accepted_generation_basis, resolve_at_position, stable_basis_view,
};
#[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
use perl_semantic_facts::AnchorId;
#[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
use perl_workspace::semantic::queries::{QueryContext, SemanticQueries};

#[cfg(feature = "workspace")]
use crate::runtime::readiness::IndexReadinessPolicy;
#[cfg(feature = "workspace")]
use crate::runtime::routing::{IndexAccessMode, route_index_access};

const REFERENCE_TEXT_FALLBACK_MAX_DOCUMENTS: usize = 128;
const REFERENCE_TEXT_FALLBACK_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Rollback anchor for the first Phase 2 references provider promotion.
///
/// When enabled, only same-file lexical variable requests that explicitly set
/// `includeDeclaration=false` may enter the live semantic source-backed tier.
/// Declaration-including variable requests and all unsupported shapes keep the
/// existing fallback cascade. Flip to `false` to restore the pre-P8 routing
/// boundary without changing the fallback tiers.
#[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
const ENABLE_SEMANTIC_SOURCE_BACKED_REFERENCES_LIVE: bool = true;

fn lsp_location_count(value: Option<&Value>) -> usize {
    match value {
        Some(Value::Array(items)) => items.len(),
        Some(Value::Object(obj)) if obj.contains_key("uri") || obj.contains_key("targetUri") => 1,
        _ => 0,
    }
}

#[derive(Debug)]
struct ReferencesDecisionTraceContext {
    uri: String,
    line: u32,
    character: u32,
    include_declaration: bool,
}

/// Which tier of the 9-internal-tier cascade answered a `textDocument/references` request.
///
/// The 9 internal tiers are collapsed to 8 observable labels for the decision trace.
/// `WorkspaceMixed` distinguishes the case where both index and text search contributed
/// results — a signal that would be lost if collapsed into `WorkspaceExact`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReferencesAnsweringTier {
    /// Tier 1 — live semantic source-backed references (most precise).
    SemanticSourceBacked,
    /// Tiers 2, 4, 5 — workspace index `find_refs`/`find_def`/`find_references` only.
    WorkspaceExact,
    /// Tier 3 combined — both index and text search contributed results.
    WorkspaceMixed,
    /// Tier 3 text-only — text search across workspace files, no index hit.
    WorkspaceText,
    /// Tier 7 — partial index `find_refs` (index building/degraded state).
    PartialIndex,
    /// Tier 8 — open-document text search (same-file fallback).
    OpenDocumentText,
    /// Tier 9 — same-file `SemanticAnalyzer::find_all_references`.
    SemanticAnalyzer,
    /// No tier produced a non-empty result.
    Empty,
}

/// Outcome of attempting the live semantic source-backed references path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SourceBackedReferenceAttempt {
    /// The source-backed path produced exact locations.
    Exact(Vec<Value>),
    /// The source-backed path declined with a named first-failure stage.
    Declined(SourceBackedReferenceDecline),
}

/// Named first-failure stages for the source-backed references attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SourceBackedReferenceDecline {
    /// The request byte offset could not be represented by the semantic query API.
    ByteOffsetOutOfRange,
    /// No workspace index was available.
    WorkspaceIndexUnavailable,
    /// The workspace index is stale relative to the request document.
    WorkspaceIndexStale,
    /// The accepted view moved between generation-basis capture and the guarded
    /// semantic read, so the basis would mislabel the resolved facts.
    WorkspaceIndexMovedDuringResolve,
    /// Semantic queries could not be opened for the request URI.
    SemanticQueriesUnavailableForUri,
    /// Entity resolution did not produce one exact entity.
    EntityUnresolved { symbol_at_found: bool, exact_candidate_count: usize },
    /// The semantic cutover returned a non-exact class.
    CutoverNotExact { result_class: &'static str },
    /// The entity had no usable declaration anchor.
    DeclarationAnchorUnavailable,
    /// The declaration anchor had no wire location.
    DeclarationLocationUnavailable,
    /// The declaration wire location carried a URI that is not a valid protocol URI.
    ///
    /// Distinct from [`Self::DeclarationLocationUnavailable`]: an anchor was found and
    /// produced a location, but its URI could not be converted without naming a
    /// different resource, so the attempt declines rather than emitting one.
    DeclarationLocationUriInvalid,
    /// The declaration location could not be serialized for the wire response.
    DeclarationSerializationFailed,
    /// The initialized lexical declaration gate rejected the source shape.
    InitializedLexicalGateRejected,
    /// The cursor or a proposed occurrence is not provably active for the
    /// selected lexical binding (#18369).
    LexicalBindingScopeRejected,
    /// An occurrence had no wire location anchor.
    OccurrenceLocationUnavailable,
    /// An occurrence wire location carried a URI that is not a valid protocol URI.
    ///
    /// Distinct from [`Self::OccurrenceLocationUnavailable`]: the anchor produced a
    /// location, but its URI could not be converted without naming a different
    /// resource, so the attempt declines rather than emitting one.
    OccurrenceLocationUriInvalid,
    /// An occurrence location could not be serialized for the wire response.
    OccurrenceSerializationFailed,
    /// The exact path produced no locations after filtering.
    EmptyExactResult,
}

impl SourceBackedReferenceAttempt {
    fn receipt_fields(&self) -> SourceBackedReceiptFields {
        match self {
            Self::Exact(_) => SourceBackedReceiptFields {
                attempted: true,
                outcome: "exact",
                decline_stage: None,
                symbol_at_found: false,
                exact_candidate_count: 0,
                cutover_result: Some("exact"),
            },
            Self::Declined(decline) => {
                let (stage, symbol_at_found, exact_candidate_count, cutover_result) = match decline
                {
                    SourceBackedReferenceDecline::ByteOffsetOutOfRange => {
                        ("byte_offset", false, 0, None)
                    }
                    SourceBackedReferenceDecline::WorkspaceIndexUnavailable => {
                        ("workspace_index", false, 0, None)
                    }
                    SourceBackedReferenceDecline::WorkspaceIndexStale => {
                        ("workspace_index_stale", false, 0, None)
                    }
                    SourceBackedReferenceDecline::WorkspaceIndexMovedDuringResolve => {
                        ("workspace_index_moved", false, 0, None)
                    }
                    SourceBackedReferenceDecline::SemanticQueriesUnavailableForUri => {
                        ("semantic_queries", false, 0, None)
                    }
                    SourceBackedReferenceDecline::EntityUnresolved {
                        symbol_at_found,
                        exact_candidate_count,
                    } => ("entity_resolution", *symbol_at_found, *exact_candidate_count, None),
                    SourceBackedReferenceDecline::CutoverNotExact { result_class } => {
                        ("cutover", false, 0, Some(*result_class))
                    }
                    SourceBackedReferenceDecline::DeclarationAnchorUnavailable => {
                        ("declaration_anchor", false, 0, None)
                    }
                    SourceBackedReferenceDecline::DeclarationLocationUnavailable => {
                        ("declaration_location", false, 0, None)
                    }
                    SourceBackedReferenceDecline::DeclarationLocationUriInvalid => {
                        ("declaration_location_uri", false, 0, None)
                    }
                    SourceBackedReferenceDecline::DeclarationSerializationFailed => {
                        ("declaration_serialization", false, 0, None)
                    }
                    SourceBackedReferenceDecline::InitializedLexicalGateRejected => {
                        ("initialized_lexical_gate", false, 0, None)
                    }
                    SourceBackedReferenceDecline::LexicalBindingScopeRejected => {
                        ("lexical_binding_scope", false, 0, None)
                    }
                    SourceBackedReferenceDecline::OccurrenceLocationUnavailable => {
                        ("occurrence_location", false, 0, None)
                    }
                    SourceBackedReferenceDecline::OccurrenceLocationUriInvalid => {
                        ("occurrence_location_uri", false, 0, None)
                    }
                    SourceBackedReferenceDecline::OccurrenceSerializationFailed => {
                        ("occurrence_serialization", false, 0, None)
                    }
                    SourceBackedReferenceDecline::EmptyExactResult => {
                        ("empty_exact_result", false, 0, None)
                    }
                };
                SourceBackedReceiptFields {
                    attempted: true,
                    outcome: "declined",
                    decline_stage: Some(stage),
                    symbol_at_found,
                    exact_candidate_count,
                    cutover_result,
                }
            }
        }
    }
}

/// Stable receipt fields derived from a source-backed references attempt.
pub(crate) struct SourceBackedReceiptFields {
    pub(crate) attempted: bool,
    pub(crate) outcome: &'static str,
    pub(crate) decline_stage: Option<&'static str>,
    pub(crate) symbol_at_found: bool,
    pub(crate) exact_candidate_count: usize,
    pub(crate) cutover_result: Option<&'static str>,
}

#[derive(Debug, Clone)]
struct ReferenceTextFallbackReceipt {
    scanned_documents: usize,
    scanned_bytes: usize,
    scan_budget_documents: usize,
    scan_budget_bytes: usize,
    budget_exhausted: bool,
    deadline_exhausted: bool,
    cancellation_observed: bool,
    fallback_completeness: &'static str,
    fallback_reason: Option<String>,
}

impl Default for ReferenceTextFallbackReceipt {
    fn default() -> Self {
        Self {
            scanned_documents: 0,
            scanned_bytes: 0,
            scan_budget_documents: REFERENCE_TEXT_FALLBACK_MAX_DOCUMENTS,
            scan_budget_bytes: REFERENCE_TEXT_FALLBACK_MAX_BYTES,
            budget_exhausted: false,
            deadline_exhausted: false,
            cancellation_observed: false,
            fallback_completeness: "not_attempted",
            fallback_reason: None,
        }
    }
}

struct ReferenceTextFallbackBudget {
    max_documents: usize,
    max_bytes: usize,
    deadline: Instant,
}

impl ReferencesAnsweringTier {
    /// Stable snake_case label for the tier, written to the decision trace JSON.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::SemanticSourceBacked => "semantic_source_backed",
            Self::WorkspaceExact => "workspace_exact",
            Self::WorkspaceMixed => "workspace_mixed",
            Self::WorkspaceText => "workspace_text",
            Self::PartialIndex => "partial_index",
            Self::OpenDocumentText => "open_document_text",
            Self::SemanticAnalyzer => "semantic_analyzer",
            Self::Empty => "empty",
        }
    }

    /// Returns `true` only when semantic source-backed facts answered this request.
    pub(crate) fn is_source_backed(self) -> bool {
        matches!(self, Self::SemanticSourceBacked)
    }

    /// Coarse fact-source label for provider-decision receipts.
    pub(crate) fn fact_source(self) -> &'static str {
        match self {
            // Today this tier is backed by canonical semantic facts generated from
            // AST/index data. It is intentionally not labeled `compiler_fact`;
            // #3046 tracks the future PIR-A-vs-AST split once compiler facts exist.
            Self::SemanticSourceBacked => "semantic_fact",
            Self::WorkspaceExact
            | Self::WorkspaceMixed
            | Self::WorkspaceText
            | Self::PartialIndex
            | Self::OpenDocumentText
            | Self::SemanticAnalyzer
            | Self::Empty => "fallback",
        }
    }

    /// Tier-specific source-backed state for provider-decision receipts.
    pub(crate) fn source_backed_state(self) -> &'static str {
        match self {
            Self::SemanticSourceBacked => "semantic_source_backed_ast_index",
            Self::WorkspaceExact => "workspace_exact_fallback",
            Self::WorkspaceMixed => "workspace_mixed_fallback",
            Self::WorkspaceText => "workspace_text_fallback",
            Self::PartialIndex => "partial_index_fallback",
            Self::OpenDocumentText => "open_document_text_fallback",
            Self::SemanticAnalyzer => "semantic_analyzer_fallback",
            Self::Empty => "no_references_result",
        }
    }

    /// Freshness of the facts this tier answered from, relative to the request.
    ///
    /// Written to the provider-decision receipt, so it must be derived rather than
    /// asserted: a receipt that always reports `fresh` cannot distinguish an answer
    /// computed over current source from one computed over a workspace index that
    /// the handler already observed to be stale (#14156; principle 2,
    /// "Tamper-evident + fail-closed", of `docs/reference/SCOREBOARD_DOCTRINE.md`).
    ///
    /// `index_state` is the `"full" | "partial" | "none"` label captured at the
    /// branch point, which is downgraded to `"none"` when the workspace index is
    /// stale for any open document.
    ///
    /// `"none"` conflates a positively-observed stale index with an absent one, so
    /// this reports `unknown` rather than `stale`: understating what we know is
    /// fail-closed, whereas claiming `stale` would replace one false precision with
    /// another. Splitting those cases requires `index_state` to carry the
    /// distinction and is deliberately not attempted here.
    pub(crate) fn freshness(self, index_state: &str) -> &'static str {
        match self {
            // These two answer from the current file's own text and parsed AST
            // rather than from the workspace index, so no cached index stands
            // between the request and the source they answered from. Index
            // staleness — the axis this derivation keys on — cannot make them
            // wrong, which is why they do not consult `index_state`.
            //
            // They read a snapshot, though, not the live buffer:
            // `handle_references_inner` clones the document under the documents
            // lock and drops it, and `symbol_key`, `offset`, and `needle` all
            // derive from that generation (see the consistency note at the
            // `doc_owned` capture). A `didChange` racing in after the capture
            // leaves the answer computed over generation N while the map moves
            // to N+1, and this arm still reports `fresh`. That is the
            // document-generation half of the same residual window #14320 covers
            // for the index, and it needs the same remedy: the generation that
            // actually answered carried to the receipt boundary. Do not read
            // this arm as a claim that no mid-request edit can affect them.
            Self::OpenDocumentText | Self::SemanticAnalyzer => "fresh",
            // `WorkspaceExact`, `WorkspaceMixed`, and `PartialIndex` answer from
            // the workspace index, so they are only as current as it is. `Empty`
            // joins them because a "no references" claim is exactly as complete
            // as the index coverage behind it.
            //
            // `SemanticSourceBacked` belongs here too, despite reading compiler
            // facts rather than raw index entries: it resolves them through
            // `workspace_index.with_semantic_queries_for_uri`, so its cross-file
            // facts are index-derived and can be invalidated by an edit. The
            // source-backed path declines outright on an index it observes to be
            // stale (`SourceBackedReferenceDecline::WorkspaceIndexStale`), so in
            // the ordinary case it only ever answers over a full index and this
            // branch yields `fresh`. Deriving from `index_state` rather than
            // asserting `fresh` is what makes it fail closed when the receipt
            // boundary revalidates that state away underneath it.
            //
            // `WorkspaceText` is grouped here for reachability, not data source:
            // its results come from `bounded_open_document_snapshot`, a scan of
            // the live open buffers, so it is current in the same sense as
            // `OpenDocumentText`. It is only ever reached from inside the
            // `IndexAccessMode::Full` arm, where this branch yields `fresh`
            // anyway, so the two groupings are indistinguishable today. If that
            // path ever becomes reachable under a lesser index state, move it to
            // the live-source arm above rather than letting it report `unknown`
            // for an answer read from live buffers.
            Self::SemanticSourceBacked
            | Self::WorkspaceExact
            | Self::WorkspaceMixed
            | Self::WorkspaceText
            | Self::PartialIndex
            | Self::Empty => {
                if index_state == "full" {
                    "fresh"
                } else {
                    "unknown"
                }
            }
        }
    }

    /// Fallback state normalized by the provider-decision receipt model.
    pub(crate) fn fallback_state(self, result_count: usize) -> &'static str {
        if result_count == 0 {
            "no_result"
        } else if self.is_source_backed() {
            "live_provider"
        } else {
            "legacy_provider"
        }
    }
}

/// Classify the combined workspace+text return site into the correct tier.
///
/// Call this with the counts of index-sourced and text-sourced results BEFORE any
/// truncation so the tier accurately reflects what contributed. Extracted as a pure
/// function so the branch is covered by `--lib` unit tests even when the surrounding
/// handler line is only reached via integration tests.
///
/// - `index_count > 0` and `text_count > 0` → `WorkspaceMixed` (both sources contributed)
/// - `index_count > 0` only → `WorkspaceExact` (pure index answer)
/// - else → `WorkspaceText` (pure text-search answer)
pub(crate) fn classify_combined_tier(
    index_count: usize,
    text_count: usize,
) -> ReferencesAnsweringTier {
    match (index_count > 0, text_count > 0) {
        (true, true) => ReferencesAnsweringTier::WorkspaceMixed,
        (true, false) => ReferencesAnsweringTier::WorkspaceExact,
        _ => ReferencesAnsweringTier::WorkspaceText,
    }
}

#[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
fn may_use_source_backed_references(symbol_is_variable: bool, include_declaration: bool) -> bool {
    !symbol_is_variable || (ENABLE_SEMANTIC_SOURCE_BACKED_REFERENCES_LIVE && !include_declaration)
}

#[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
fn line_has_initialized_lexical_declaration(line: &str, sigil: char, name: &str) -> bool {
    let my_pattern = format!("my {sigil}{name}");
    let state_pattern = format!("state {sigil}{name}");
    for pattern in [my_pattern, state_pattern] {
        let Some(start) = line.find(&pattern) else {
            continue;
        };
        let tail = &line[start + pattern.len()..];
        if tail.contains('=') {
            return true;
        }
    }
    false
}

/// Source ranges of every PIR lexical fact for one variable spelling, joined
/// to its canonical HIR binding. Built from a single parse so the P8 scope
/// gate (#18369) does not reparse the document once per occurrence.
#[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
struct LexicalBindingIndex {
    ranges: Vec<(usize, usize, Option<perl_parser_core::hir::HirBindingId>)>,
}

#[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
impl LexicalBindingIndex {
    fn build(source: &str, sigil: char, name: &str) -> Self {
        use perl_parser_core::Parser;
        use perl_parser_core::hir::lower_ast;
        use perl_parser_core::pir::extract_lexical_facts;

        let sigil_str = sigil.to_string();
        let mut parser = Parser::new(source);
        let output = parser.parse_with_recovery();
        let hir = lower_ast(&output.ast);
        let receipt = extract_lexical_facts(&hir);
        let ranges = receipt
            .bodies
            .iter()
            .flat_map(|body| body.facts.iter())
            .filter(|fact| fact.name.sigil.as_str() == sigil_str && fact.name.name == name)
            .filter_map(|fact| {
                let range = fact.source_anchor.range.as_ref()?;
                Some((range.start, range.end, fact.binding))
            })
            .collect();
        Self { ranges }
    }

    fn binding_at(&self, byte_offset: usize) -> Option<perl_parser_core::hir::HirBindingId> {
        self.ranges
            .iter()
            .find(|(start, end, _)| byte_offset >= *start && byte_offset < *end)
            .and_then(|(_, _, binding)| *binding)
    }
}

/// The textual reach of the cursor's `my`/`state` binding (#18368).
///
/// Every fallback tier below the P8 slice matches variables by sigil and
/// spelling, so an unrelated `my $x` in another file, or a same-named `my $x`
/// in another sub of the same file, joins the answer. A file-local lexical
/// cannot be named from another file, and in its own file it can only be
/// named between its declaration and the end of the scope that owns it.
///
/// The extent is deliberately an over-approximation: HIR records a
/// condition or C-style `for (my $i ...)` declaration in the enclosing scope,
/// and inner same-named shadows (#18175) are not subtracted. So the filter can
/// keep a location that is not a true reference, but it never drops one that
/// is, whether or not the location has its own lexical fact.
#[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
pub(super) struct FileLocalLexicalScope {
    uri_key: String,
    /// The request document generation the extent was resolved against, so
    /// result positions convert against the same text.
    pub(super) doc: crate::state::DocumentState,
    /// Byte offset of the declaration token.
    start: usize,
    /// End byte offset of the declaration token.
    declaration_end: usize,
    /// End byte offset of the scope that owns the binding.
    end: usize,
    /// Whether the request asked for the declaration itself.
    include_declaration: bool,
    /// Occurrence ranges that HIR binds to the cursor's binding inside its
    /// extent, declaration included. A lower bound of the true set.
    pub(super) own: Vec<(usize, usize)>,
    /// Occurrence ranges inside the extent that HIR binds to a different
    /// same-named binding which reaches them: a nested `my`/`state`, a
    /// closure's own declaration, a loop variable.
    shadowed: Vec<(usize, usize)>,
    /// Where a later same-named, same-sigil binding inside the extent is
    /// visible: `(visible_from, extent end)`. Covers occurrences HIR does not
    /// record, such as `"$x"` interpolated inside a nested `my $x` block.
    shadow_extents: Vec<(usize, usize)>,
}

/// A highlight for an occurrence the binding owns that the provider missed.
#[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
fn scope_highlight(
    start: usize,
    end: usize,
    declaration: bool,
) -> perl_lsp_rs_core::providers::document_highlight::DocumentHighlight {
    use perl_lsp_rs_core::providers::document_highlight::{
        DocumentHighlight, DocumentHighlightKind,
    };
    DocumentHighlight {
        location: perl_ast::SourceLocation { start, end },
        kind: if declaration { DocumentHighlightKind::Write } else { DocumentHighlightKind::Read },
    }
}

/// What [`FileLocalLexicalScope::resolve`] establishes about one binding.
#[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
struct ResolvedLexical {
    start: usize,
    declaration_end: usize,
    end: usize,
    own: Vec<(usize, usize)>,
    shadowed: Vec<(usize, usize)>,
    shadow_extents: Vec<(usize, usize)>,
}

#[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
impl FileLocalLexicalScope {
    /// Resolve the binding named at `offset` in `source` to its extent.
    ///
    /// A binding is visible from its declaration to the end of its owning
    /// scope (walking through statement-form `package` frames), and no further
    /// than the end of the construct whose `if`/`elsif`/`unless`/`while`/
    /// C-style `for` header declares it, which HIR does not model. The cursor
    /// takes HIR's binding unless that extent does not reach it; then, and
    /// for positions HIR records nothing at (such as `$x++`), it takes the
    /// latest-visible same-named binding whose extent reaches it. Returns
    /// `None` unless that binding is a `my` or `state`, so `our`, `local` and
    /// globals keep the cascade's answer.
    fn resolve(source: &str, offset: usize, sigil: char, name: &str) -> Option<ResolvedLexical> {
        use perl_parser_core::hir::{ScopeKind, StorageClass, lower_ast};
        use perl_parser_core::{Node, NodeKind, Parser};

        /// `(header start, header end, construct end)` for every condition or
        /// C-style `for` init/condition expression.
        fn collect_headers(node: &Node, headers: &mut Vec<(usize, usize, usize)>) {
            let end = node.location.end;
            match &node.kind {
                NodeKind::If { condition, elsif_branches, .. } => {
                    headers.push((condition.location.start, condition.location.end, end));
                    for (elsif_condition, _) in elsif_branches {
                        headers.push((
                            elsif_condition.location.start,
                            elsif_condition.location.end,
                            end,
                        ));
                    }
                }
                NodeKind::While { condition, .. } => {
                    headers.push((condition.location.start, condition.location.end, end));
                }
                NodeKind::For { init, condition, .. } => {
                    for header in [init, condition].into_iter().flatten() {
                        headers.push((header.location.start, header.location.end, end));
                    }
                }
                _ => {}
            }
            for child in node.children() {
                collect_headers(child, headers);
            }
        }

        let mut parser = Parser::new(source);
        let output = parser.parse_with_recovery();
        let hir = lower_ast(&output.ast);
        let graph = &hir.scope_graph;
        let mut headers = Vec::new();
        collect_headers(&output.ast, &mut headers);
        let sigil = sigil.to_string();

        let scope_end = |binding: &perl_parser_core::hir::Binding| -> Option<usize> {
            let mut scope = graph.scopes.iter().find(|scope| scope.id == binding.scope_id)?;
            while scope.kind == ScopeKind::Package {
                let Some(parent) = scope.parent else { break };
                scope = graph.scopes.iter().find(|candidate| candidate.id == parent)?;
            }
            Some(scope.range.end)
        };
        let extent_end = |binding: &perl_parser_core::hir::Binding| -> Option<usize> {
            let scope_end = scope_end(binding)?;
            let declaration = binding.range.start;
            let construct_end = headers
                .iter()
                .filter(|(start, end, _)| declaration >= *start && declaration < *end)
                .map(|(_, _, construct_end)| *construct_end)
                .min();
            Some(construct_end.map_or(scope_end, |construct_end| construct_end.min(scope_end)))
        };
        let reaches = |binding: &perl_parser_core::hir::Binding| {
            extent_end(binding).is_some_and(|end| offset >= binding.range.start && offset < end)
        };

        // HIR's own answer comes first: the declaration token under the
        // cursor, else the reference's resolved binding. That keeps HIR's
        // handling of `foreach` lists and of `$h{k}` / `$a[0]` naming `%h` /
        // `@a`. It is overridden only when the binding's extent does not
        // reach the cursor, which is HIR resolving a later use to a binding
        // declared in an earlier construct's header.
        let hir_binding = graph
            .bindings
            .iter()
            .find(|binding| {
                binding.name == name && offset >= binding.range.start && offset < binding.range.end
            })
            .or_else(|| {
                graph
                    .references
                    .iter()
                    .find(|reference| {
                        reference.name == name
                            && offset >= reference.range.start
                            && offset < reference.range.end
                    })
                    .and_then(|reference| reference.resolved_binding)
                    .and_then(|id| graph.bindings.iter().find(|binding| binding.id == id))
            });
        let sigil = hir_binding.map_or(sigil, |binding| binding.sigil.clone());
        let binding = match hir_binding {
            Some(binding) if reaches(binding) => binding,
            _ => graph
                .bindings
                .iter()
                .filter(|binding| {
                    binding.sigil == sigil
                        && binding.name == name
                        && binding.visible_from <= offset
                        && reaches(binding)
                })
                .max_by_key(|binding| binding.visible_from)?,
        };
        let end = extent_end(binding)?;
        if !matches!(binding.storage, StorageClass::LexicalMy | StorageClass::LexicalState) {
            return None;
        }

        let in_extent = |position: usize| position >= binding.range.start && position < end;
        let other_reaches = |other: &perl_parser_core::hir::Binding, position: usize| {
            extent_end(other)
                .is_some_and(|other_end| position >= other.range.start && position < other_end)
        };
        let mut own = vec![(binding.range.start, binding.range.end)];
        let mut shadowed = Vec::new();
        let mut shadow_extents = Vec::new();
        for other in
            graph.bindings.iter().filter(|other| other.name == name && other.id != binding.id)
        {
            if in_extent(other.range.start) {
                shadowed.push((other.range.start, other.range.end));
                if other.sigil == binding.sigil
                    && other.visible_from > binding.range.start
                    && let Some(other_end) = extent_end(other)
                {
                    shadow_extents.push((other.visible_from, other_end));
                }
            }
        }
        for reference in graph.references.iter().filter(|reference| reference.name == name) {
            let position = reference.range.start;
            if !in_extent(position) {
                continue;
            }
            let Some(resolved) = reference.resolved_binding else { continue };
            if resolved == binding.id {
                own.push((reference.range.start, reference.range.end));
            } else if let Some(other) = graph.bindings.iter().find(|other| other.id == resolved)
                && other_reaches(other, position)
            {
                shadowed.push((reference.range.start, reference.range.end));
            }
        }
        Some(ResolvedLexical {
            start: binding.range.start,
            declaration_end: binding.range.end,
            end,
            own,
            shadowed,
            shadow_extents,
        })
    }

    /// Whether a same-file byte position names this binding.
    ///
    /// It must be inside the binding's extent. An occurrence HIR binds to
    /// this binding is then owned; otherwise one HIR binds to another
    /// binding, or one where a later same-named binding is visible, is not.
    pub(super) fn owns(&self, location_uri: &str, start_byte: usize) -> bool {
        let within = |ranges: &[(usize, usize)]| {
            ranges.iter().any(|(start, end)| start_byte >= *start && start_byte < *end)
        };
        self.admits(location_uri, Some(start_byte))
            && (within(&self.own) || !(within(&self.shadowed) || within(&self.shadow_extents)))
    }

    /// Whether a reference location may name the cursor's lexical.
    ///
    /// Locations in other files never do; same-file locations do only inside
    /// the binding's extent. With `includeDeclaration:false`, a location on
    /// the declaration token itself is not a reference either. A location
    /// whose position cannot be read is kept.
    fn admits(&self, location_uri: &str, start_byte: Option<usize>) -> bool {
        if perl_uri::uri_key(location_uri) != self.uri_key {
            return false;
        }
        start_byte.is_none_or(|start_byte| {
            let on_declaration = start_byte >= self.start && start_byte < self.declaration_end;
            start_byte >= self.start
                && start_byte < self.end
                && (self.include_declaration || !on_declaration)
        })
    }
}

/// An occurrence in another file that the P8 scope gate (#18369) must still
/// prove is not a file-local lexical before the exact set can be admitted.
#[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct P8ForeignOccurrence {
    uri: String,
    start_byte: usize,
}

/// Decide whether an exact P8 occurrence set is provably bound to the selected
/// declaration (#18369).
///
/// Two declaration shapes are distinguished:
///
/// * **Lexical declaration** (the declaration resolves to a HIR binding): the
///   cursor and every proposed occurrence must resolve to that same binding. A
///   file-local lexical cannot have members in another file, so any foreign
///   occurrence declines.
/// * **Package declaration** (no lexical binding exists at the declaration):
///   the lexical check does not apply, but nothing in the set may be a
///   lexical. The cursor and every same-file occurrence must resolve to no
///   lexical binding, and every foreign occurrence is returned so the caller
///   proves the same thing against that file's text outside the semantic view.
///
/// Returns `None` to decline, or the foreign occurrences still owed proof.
#[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
fn p8_lexical_binding_scope_admits<Q: perl_workspace::semantic::queries::SemanticQueries>(
    source: &str,
    request_uri: &str,
    cursor_byte_offset: usize,
    sigil: char,
    name: &str,
    decl_anchor: perl_semantic_facts::AnchorId,
    occurrences: &[perl_semantic_facts::OccurrenceFact],
    queries: &Q,
) -> Option<Vec<P8ForeignOccurrence>> {
    let decl_span = queries.anchor_source_span(decl_anchor)?;
    if decl_span.source_uri != request_uri {
        return None;
    }
    let decl_byte = usize::try_from(decl_span.start_byte).ok()?;
    let index = LexicalBindingIndex::build(source, sigil, name);
    // `None` here means the declaration is not a lexical (a package
    // declaration); every member must then also resolve to no lexical.
    let decl_binding = index.binding_at(decl_byte);
    if index.binding_at(cursor_byte_offset) != decl_binding {
        return None;
    }

    let occurrence_anchor_ids: Vec<_> =
        occurrences.iter().map(|occurrence| occurrence.anchor_id).collect();
    let spans = queries.anchor_source_spans(&occurrence_anchor_ids);
    if spans.len() != occurrences.len() {
        return None;
    }
    let mut foreign = Vec::new();
    for span in spans {
        let span = span?;
        let start_byte = usize::try_from(span.start_byte).ok()?;
        if span.source_uri != request_uri {
            if decl_binding.is_some() {
                return None;
            }
            foreign.push(P8ForeignOccurrence { uri: span.source_uri, start_byte });
            continue;
        }
        if index.binding_at(start_byte) != decl_binding {
            return None;
        }
    }
    Some(foreign)
}

impl LspServer {
    fn check_references_cancellation(
        &self,
        request_id: Option<&JsonRpcId>,
        receipt: &mut ReferenceTextFallbackReceipt,
    ) -> Result<(), JsonRpcError> {
        let Some(request_id) = request_id else {
            return Ok(());
        };
        if !self.is_cancelled(request_id) {
            return Ok(());
        }
        receipt.cancellation_observed = true;
        receipt.fallback_completeness = "cancelled";
        receipt.fallback_reason = Some("request_cancelled_during_text_fallback".to_owned());
        self.cancel_clear(request_id);
        Err(JsonRpcError {
            code: REQUEST_CANCELLED,
            message: "Request cancelled during references text fallback".to_owned(),
            data: None,
        })
    }

    fn references_decision_trace_context(
        params: Option<&Value>,
    ) -> Result<Option<ReferencesDecisionTraceContext>, JsonRpcError> {
        let Some(params) = params else {
            return Ok(None);
        };
        let uri = req_uri(params)?.to_string();
        let (line, character) = req_position(params)?;
        let include_declaration = if let Some(context) = params.get("context") {
            context["includeDeclaration"].as_bool().unwrap_or(true)
        } else {
            true
        };
        Ok(Some(ReferencesDecisionTraceContext { uri, line, character, include_declaration }))
    }

    #[allow(clippy::too_many_arguments)]
    fn record_references_provider_decision_trace(
        &self,
        context: Option<&ReferencesDecisionTraceContext>,
        request_id: Option<&Value>,
        result: Option<&Value>,
        tier: ReferencesAnsweringTier,
        index_state: &str,
        index_result_count: usize,
        text_result_count: usize,
        latency_us: u128,
        source_backed_attempt: Option<&SourceBackedReferenceAttempt>,
        fallback_receipt: &ReferenceTextFallbackReceipt,
    ) {
        let Some(context) = context else {
            return;
        };
        let deadline_exhausted = fallback_receipt.deadline_exhausted;
        let candidate_count = lsp_location_count(result);
        let result_count = if deadline_exhausted { 0 } else { candidate_count };
        let (decision, reason) = if deadline_exhausted {
            ("blocked", "reference_search_deadline_exceeded")
        } else if result_count == 0 {
            ("fallback", "no_result")
        } else {
            ("acted", "live_provider_result")
        };
        // The request may have routed through a full index and then yielded to an
        // open-document edit before this receipt is written. Revalidate the
        // request-local index claim here so index-backed and empty answers report
        // `none` rather than a stale `full` snapshot. Live-source tiers retain
        // their tier semantics: their freshness stays `fresh` even when this
        // recheck downgrades the incidental index state carried in the receipt.
        //
        // This NARROWS the window; it does not close it. The call below is a
        // point-in-time boolean, not a generation-bound join with the answer or
        // with the write that follows, so an edit landing between this check and
        // the trace write still produces a `fresh` receipt — the same false
        // currency, in a shorter interval. `handle_references_revalidates_index_
        // state_after_open_document_edit` proves the edit-before-recheck ordering
        // only; there is no barrier-driven edit-after-recheck control, because
        // there is no seam to place one against.
        //
        // Closing it needs the index/source generation that actually answered to
        // be carried to this point and committed against the current generation
        // under one synchronization boundary (or the receipt emitted from an
        // immutable request snapshot). That is #14320, deliberately not attempted
        // here: it is a concurrency-ownership change on a hot path, not a receipt
        // repair, and this candidate's claim is scoped to the sentinel removal.
        let index_state = {
            #[cfg(feature = "workspace")]
            {
                if index_state == "full" && self.workspace_index_stale_for_any_open_document() {
                    "none"
                } else {
                    index_state
                }
            }
            #[cfg(not(feature = "workspace"))]
            {
                index_state
            }
        };
        let fallback_state =
            if deadline_exhausted { "request_failed" } else { tier.fallback_state(result_count) };
        // Confidence is high only when the semantic source-backed tier answered.
        let confidence =
            if !deadline_exhausted && tier.is_source_backed() { "high" } else { "low" };
        // source_backed_result_count is the total result count only for source-backed answers
        let source_backed_result_count: usize =
            if !deadline_exhausted && tier.is_source_backed() { result_count } else { 0 };

        let SourceBackedReceiptFields {
            attempted: source_backed_attempted,
            outcome: source_backed_outcome,
            decline_stage: source_backed_decline_stage,
            symbol_at_found: source_backed_symbol_at_found,
            exact_candidate_count: source_backed_exact_candidate_count,
            cutover_result: source_backed_cutover_result,
        } = match source_backed_attempt {
            Some(attempt) => attempt.receipt_fields(),
            None => SourceBackedReceiptFields {
                attempted: false,
                outcome: "not_attempted",
                decline_stage: None,
                symbol_at_found: false,
                exact_candidate_count: 0,
                cutover_result: None,
            },
        };

        let mut receipt = json!({
            "provider": "references",
            "provider_action": "textDocument/references",
            "decision": decision,
            "reason": reason,
            "uri": context.uri,
            "line": context.line,
            "character": context.character,
            "include_declaration": context.include_declaration,
            "result_count": result_count,
            "index_result_count": if deadline_exhausted { 0 } else { index_result_count },
            "text_result_count": if deadline_exhausted { 0 } else { text_result_count },
            "terminal_outcome": if deadline_exhausted { "request_failed_deadline" } else { "result" },
            "source_backed_result_count": source_backed_result_count,
            "fact_source": if deadline_exhausted { "provider_runtime" } else { tier.fact_source() },
            "confidence": confidence,
            "freshness": if deadline_exhausted { "unknown" } else { tier.freshness(index_state) },
            "source_backed": !deadline_exhausted && tier.is_source_backed(),
            "source_backed_state": if deadline_exhausted { "not_returned" } else { tier.source_backed_state() },
            "answering_tier": if deadline_exhausted { "none" } else { tier.as_str() },
            "index_state": index_state,
            "latency_us": latency_us,
            "fallback_state": fallback_state,
            "dynamic_boundary": false,
            "trace_only_no_live_behavior_change": !deadline_exhausted,
            "source_backed_attempted": source_backed_attempted,
            "source_backed_outcome": source_backed_outcome,
            "source_backed_decline_stage": source_backed_decline_stage,
            "source_backed_symbol_at_found": source_backed_symbol_at_found,
            "source_backed_exact_candidate_count": source_backed_exact_candidate_count,
            "source_backed_cutover_result": source_backed_cutover_result,
            "scanned_documents": fallback_receipt.scanned_documents,
            "scanned_bytes": fallback_receipt.scanned_bytes,
            "scan_budget_documents": fallback_receipt.scan_budget_documents,
            "scan_budget_bytes": fallback_receipt.scan_budget_bytes,
            "budget_exhausted": fallback_receipt.budget_exhausted,
            "deadline_exhausted": fallback_receipt.deadline_exhausted,
            "cancellation_observed": fallback_receipt.cancellation_observed,
            "fallback_completeness": fallback_receipt.fallback_completeness,
            "fallback_reason": fallback_receipt.fallback_reason,
            "claim_boundary": if fallback_receipt.deadline_exhausted {
                "deadline-truncated references fail the request; no broader live references cutover"
            } else {
                "records existing references response only; no broader live references cutover"
            }
        });
        if deadline_exhausted && let Some(object) = receipt.as_object_mut() {
            object.insert("discarded_candidate_count".to_owned(), json!(candidate_count));
            object.insert("discarded_index_candidate_count".to_owned(), json!(index_result_count));
            object.insert("discarded_text_candidate_count".to_owned(), json!(text_result_count));
            object.insert("discarded_candidate_tier".to_owned(), json!(tier.as_str()));
        }
        if let Some(request_id) = request_id
            && let Some(object) = receipt.as_object_mut()
        {
            object.insert("request_id".to_string(), request_id.clone());
        }
        self.record_provider_decision_trace("references", &receipt);
    }

    fn invalidate_references_trace_for_request(&self, request_id: Option<&Value>) {
        let Some(request_id) = request_id else {
            return;
        };
        let mut traces = self.provider_decision_traces.lock();
        let remove =
            traces.get("references").and_then(|trace| trace.get("request_id")) == Some(request_id);
        if remove {
            traces.remove("references");
        }
    }

    /// Handle textDocument/references request with lifecycle-aware dispatch
    ///
    /// Uses `IndexCoordinator` for state-aware behavior:
    /// - **Ready state**: Full workspace index search + text-based fallback
    /// - **Building/Degraded state**: Same-file semantic analysis only
    ///
    /// Includes deadline enforcement to prevent blocking on large workspaces.
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    #[tracing::instrument(skip(self, params), name = "textDocument/references")]
    pub(crate) fn handle_references(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        self.handle_references_with_request_id(params, None)
    }

    pub(crate) fn handle_references_with_request_id(
        &self,
        params: Option<Value>,
        request_id: Option<&Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        let _progress = RequestProgressGuard::new(self, "references", "Finding references");
        let trace_context = match Self::references_decision_trace_context(params.as_ref()) {
            Ok(context) => context,
            Err(error) => {
                self.invalidate_references_trace_for_request(request_id);
                return Err(error);
            }
        };
        let outcome = self.handle_references_inner(params, request_id, reference_search_deadline());
        let (
            result,
            tier,
            index_state,
            index_result_count,
            text_result_count,
            latency_us,
            source_backed_attempt,
            fallback_receipt,
        ) = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                self.invalidate_references_trace_for_request(request_id);
                return Err(error);
            }
        };
        self.record_references_provider_decision_trace(
            trace_context.as_ref(),
            request_id,
            result.as_ref(),
            tier,
            index_state,
            index_result_count,
            text_result_count,
            latency_us,
            source_backed_attempt.as_ref(),
            &fallback_receipt,
        );
        if fallback_receipt.deadline_exhausted {
            return Err(JsonRpcError {
                code: REQUEST_FAILED,
                message: "Reference search deadline exceeded before the result was complete"
                    .to_owned(),
                data: None,
            });
        }
        Ok(result)
    }

    /// Returns the provider result, tier, index/text counts, latency, source-backed attempt,
    /// and bounded fallback receipt.
    ///
    /// - `index_state`: `"full" | "partial" | "none"` derived from the observed `IndexAccessMode`
    ///   at the branch point — NOT inferred from the tier (a Full index can still fall through
    ///   to `semantic_analyzer` when no symbol is found).
    /// - `index_result_count`: results sourced from the workspace index (before truncation).
    /// - `text_result_count`: results sourced from regex/text search (before truncation).
    /// - `latency_us`: wall-clock microseconds for the full dispatch.
    #[allow(clippy::type_complexity)]
    fn handle_references_inner(
        &self,
        params: Option<Value>,
        request_id: Option<&Value>,
        deadline: std::time::Duration,
    ) -> Result<
        (
            Option<Value>,
            ReferencesAnsweringTier,
            &'static str,
            usize,
            usize,
            u128,
            Option<SourceBackedReferenceAttempt>,
            ReferenceTextFallbackReceipt,
        ),
        JsonRpcError,
    > {
        #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
        let lexical_scope =
            params.as_ref().and_then(|params| self.file_local_lexical_scope(params));
        #[allow(unused_mut)]
        let mut outcome = self.handle_references_cascade(params, request_id, deadline)?;
        #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
        if let Some(scope) = lexical_scope.as_ref()
            && let Some(Value::Array(locations)) = outcome.0.as_mut()
        {
            locations.retain(|location| {
                let Some(location_uri) = location.get("uri").and_then(Value::as_str) else {
                    return false;
                };
                let start_byte = (|| {
                    let start = location.get("range")?.get("start")?;
                    let line = u32::try_from(start.get("line")?.as_u64()?).ok()?;
                    let character = u32::try_from(start.get("character")?.as_u64()?).ok()?;
                    Some(self.pos16_to_offset(&scope.doc, line, character))
                })();
                scope.admits(location_uri, start_byte)
            });
        }
        Ok(outcome)
    }

    /// Resolve the cursor to a file-local `my`/`state` binding (#18368).
    ///
    /// Returns `None` for anything that is not a sigil variable bound to a
    /// lexical declaration in the request document, including package (`our`)
    /// variables, whose cross-file references stay with the cascade.
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    pub(super) fn file_local_lexical_scope(&self, params: &Value) -> Option<FileLocalLexicalScope> {
        let uri = req_uri(params).ok()?;
        let (line, character) = req_position(params).ok()?;
        let doc = {
            let documents = self.documents_guard();
            self.get_document(&documents, uri).cloned()
        }?;
        let parsed = doc.current_parsed();
        let ast = parsed.as_ref().and_then(|parsed| parsed.ast())?;
        let offset = self.pos16_to_offset(&doc, line, character);
        let current_package = crate::declaration::current_package_at(ast, offset);
        let symbol_key = crate::declaration::symbol_at_cursor_with_source(
            ast,
            offset,
            current_package,
            &doc.text,
        )?;
        // A cursor inside an interpolating string has no AST variable symbol,
        // so it is not resolved here and keeps the cascade's answer.
        let sigil = symbol_key.sigil?;
        let name = symbol_key.name.to_string();
        let ResolvedLexical { start, declaration_end, end, own, shadowed, shadow_extents } =
            FileLocalLexicalScope::resolve(&doc.text, offset, sigil, &name)?;
        let include_declaration = params
            .get("context")
            .and_then(|context| context["includeDeclaration"].as_bool())
            .unwrap_or(true);
        Some(FileLocalLexicalScope {
            uri_key: perl_uri::uri_key(uri),
            doc,
            start,
            declaration_end,
            end,
            include_declaration,
            own,
            shadowed,
            shadow_extents,
        })
    }

    #[allow(clippy::type_complexity)]
    fn handle_references_cascade(
        &self,
        params: Option<Value>,
        request_id: Option<&Value>,
        deadline: std::time::Duration,
    ) -> Result<
        (
            Option<Value>,
            ReferencesAnsweringTier,
            &'static str,
            usize,
            usize,
            u128,
            Option<SourceBackedReferenceAttempt>,
            ReferenceTextFallbackReceipt,
        ),
        JsonRpcError,
    > {
        let start = Instant::now();
        let cap = references_cap();
        let mut source_backed_attempt: Option<SourceBackedReferenceAttempt> = None;
        let mut fallback_receipt = ReferenceTextFallbackReceipt::default();
        // Function-scoped copy of the index access state observed at the branch
        // point. The deeper `index_state` binding is not in scope at the terminal
        // no-result return, which used to hard-code "none" there and so reported a
        // full index as absent whenever the answer came back empty (#14156).
        // "none" remains the correct default for a request that never reaches
        // index routing at all.
        #[cfg(feature = "workspace")]
        let mut observed_index_state: &'static str = "none";
        #[cfg(not(feature = "workspace"))]
        let observed_index_state: &'static str = "none";
        let fallback_budget = ReferenceTextFallbackBudget {
            max_documents: REFERENCE_TEXT_FALLBACK_MAX_DOCUMENTS,
            max_bytes: REFERENCE_TEXT_FALLBACK_MAX_BYTES,
            deadline: start + deadline,
        };
        let typed_request_id = request_id.and_then(JsonRpcId::try_from_value);
        self.check_references_cancellation(typed_request_id.as_ref(), &mut fallback_receipt)?;

        if let Some(params) = params {
            let uri = req_uri(&params)?;
            let (line, character) = req_position(&params)?;
            let req_version =
                params["textDocument"]["version"].as_i64().and_then(|n| i32::try_from(n).ok());
            self.ensure_latest(uri, req_version)?;
            let include_declaration = if let Some(context) = params.get("context") {
                context["includeDeclaration"].as_bool().unwrap_or(true)
            } else {
                true
            };

            // Phase 1: grab an owned `DocumentState` clone under a brief
            // documents-map lock, then drop the guard before doing any analysis
            // (#3396 off-lock provider consumption). Below, the two full-
            // workspace text-snapshot fallbacks (qualified-name scan, open-doc
            // scan) each re-acquire a fresh, equally brief lock only at the
            // point they need it -- neither acquisition holds the guard across
            // any analysis in between. `ScopedSpan` covers the whole analysis
            // block via `Drop`, so it emits correctly regardless of which of
            // this function's several early `return` points fires.
            //
            // Consistency note: each `docs_snapshot` fetch is a fresh,
            // independent lock acquisition, so in general it observes
            // whatever generation of each document is live *at that later
            // point* -- not necessarily the same generation `doc_owned`
            // captured above. For every *other* open document that's fine
            // (the fallback is a heuristic, name-based regex scan with no
            // offset dependency on `doc_owned`). For `uri` itself it is not:
            // `symbol_key`/`offset`/`needle` below are all derived from
            // `doc_owned`'s generation, so searching them against a *fresher*
            // re-read of the same uri (if a `didChange` races in between the
            // two lock acquisitions) would pair a generation-N identity with
            // generation-N+1 text for the same document -- the exact
            // single-instance/single-generation invariant this off-lock
            // pattern must preserve to stay behavior-identical. Each
            // `docs_snapshot` construction below therefore pins `uri`'s own
            // entry to `doc.text` (i.e. `doc_owned`, not the live map) and
            // only lets *other* documents float to the freshest read.
            let timing_on = crate::runtime::timing::is_enabled();
            let t_lock_start = std::time::Instant::now();
            let doc_owned = {
                let documents = self.documents_guard();
                self.get_document(&documents, uri).cloned()
            };
            // documents guard dropped here
            if timing_on {
                crate::runtime::timing::emit(crate::runtime::timing::TimingSpan::labeled(
                    "provider.references.lock_hold",
                    crate::runtime::timing::elapsed_ms(t_lock_start),
                    crate::runtime::timing::uri_tail(uri),
                ));
            }

            if let Some(doc) = doc_owned.as_ref() {
                let _analyze_span =
                    crate::runtime::timing::ScopedSpan::start("provider.references.analyze", uri);
                let parsed = doc.current_parsed();
                if let Some(ast) = parsed.as_ref().and_then(|p| p.ast()) {
                    let offset = self.pos16_to_offset(doc, line, character);

                    let needle = token_under_cursor(&doc.text, line as usize, character as usize)
                        .unwrap_or_default();

                    let current_package = crate::declaration::current_package_at(ast, offset);
                    let symbol_key = crate::declaration::symbol_at_cursor_with_source(
                        ast,
                        offset,
                        current_package,
                        &doc.text,
                    );

                    // Capture the true index state BEFORE branching. Declared here (outside the
                    // cfg block) so it remains in scope for the semantic-analyzer fallback path
                    // when the workspace feature is enabled but no index path early-returned.
                    // When the workspace feature is disabled, the non-workspace cfg below wins.
                    #[cfg(feature = "workspace")]
                    let index_state: &'static str;
                    #[cfg(not(feature = "workspace"))]
                    let index_state: &'static str = "none";

                    // Wait for the workspace index to finish building before querying it.
                    // Without this, a references request while the index is in Building state
                    // routes to Partial and misses cross-file usages in non-open files.
                    // The text-search fallback masks this in tests (open files are scanned),
                    // but production users on large workspaces see empty cross-file results.
                    // Mirrors the pattern used by completion (#3069) and workspace/symbol (#1514).
                    #[cfg(feature = "workspace")]
                    let _ = self.check_index_readiness(IndexReadinessPolicy::WaitBriefly);

                    // Sample after the readiness wait and before index/semantic use; do
                    // not call while holding `documents_guard()` (#5016 / #6199 deadlock lesson).
                    #[cfg(feature = "workspace")]
                    let workspace_index_stale_for_any_open_document =
                        self.workspace_index_stale_for_any_open_document();

                    // Check index state and use appropriate search strategy
                    #[cfg(feature = "workspace")]
                    {
                        let mut access_mode = route_index_access(self.coordinator());
                        if workspace_index_stale_for_any_open_document {
                            access_mode = IndexAccessMode::None;
                        }
                        // A Full index can still fall through to semantic_analyzer when no symbol
                        // is found, so inferring index_state from the tier would be wrong.
                        index_state = match &access_mode {
                            IndexAccessMode::Full(_) => "full",
                            IndexAccessMode::Partial(_) => "partial",
                            IndexAccessMode::None => "none",
                        };
                        // Carry the observed state out to the terminal no-result
                        // return, which is below this block's scope.
                        observed_index_state = index_state;
                        let workspace_symbol_key =
                            symbol_key.as_ref().map(super::to_workspace_symbol_key);
                        // A fallback caller package is not an import origin or a
                        // receiver type. Restrict declaration identity only when
                        // the clean cursor AST supplies a declaration or explicit
                        // namespace; preserve other inclusion candidates.
                        let text_package_known = parsed
                            .as_ref()
                            .is_some_and(|parsed| parsed.parse_errors().is_empty())
                            && crate::declaration::find_node_at_offset(ast, offset).is_some_and(
                                |node| match &node.kind {
                                    perl_parser::ast::NodeKind::Subroutine {
                                        name: Some(_),
                                        ..
                                    } => true,
                                    perl_parser::ast::NodeKind::FunctionCall { name, .. }
                                    | perl_parser::ast::NodeKind::AmperCall { name, .. } => {
                                        name.contains("::")
                                    }
                                    _ => false,
                                },
                            );

                        // #1849: a cursor on a package-prefix component of a
                        // fully-qualified sub name -- `Foo`, or the `::`, in
                        // `Foo::bar()` -- does not name the sub `bar`, so it has no
                        // references to report for it.
                        //
                        // This must run before any tier consumes the symbol key.
                        // `symbol_at_cursor_with_source` above always takes the
                        // final `::` component regardless of cursor position, and
                        // every tier below (semantic source-backed, index
                        // `find_refs`, partial index, text fallback) is driven by
                        // that key. Guarding only the qualified-name regex fallback
                        // further down leaves the earlier tiers answering with the
                        // sub's references.
                        //
                        // Restricted to a *bare sub* key on purpose. Only there do
                        // the `::` components name separate things, so only there is
                        // the cursor's component the deciding fact. A package
                        // variable (`$Foo::bar`, sigil `Some`) and a package name
                        // (`use My::Module`, `SymKind::Pack`) are each one symbol
                        // whose spelling merely contains `::`; the cursor refers to
                        // the same symbol wherever it sits inside them, and
                        // suppressing those would drop references the server
                        // correctly reports today.
                        //
                        // It sits after `index_state` is derived so the decision
                        // receipt still reports the index access mode actually
                        // observed. The classification itself is a fact about the
                        // buffer's own text and the cursor's own symbol; it consults
                        // no index.
                        //
                        // Classify over the whole line, not a radius window: a
                        // window can end inside a long middle component, which makes
                        // that component look like the final one and lets the wrong
                        // target through. A Perl qualified name cannot span a line
                        // break, so the line always contains the whole name.
                        let bare_sub_key = workspace_symbol_key.as_ref().filter(|key| {
                            key.sigil.is_none()
                                && matches!(key.kind, crate::workspace_index::SymKind::Sub)
                        });
                        if let Some(bare_sub_key) = bare_sub_key {
                            // The question the guard actually asks is "does the
                            // cursor sit on the token that names the sub every tier
                            // below is about to search for?" -- the same question
                            // `rename.rs` asks before editing, through the predicate
                            // the two share (#14757).
                            let cursor_is_off_the_named_sub =
                                super::navigation::cursor_is_off_named_symbol(
                                    &doc.text,
                                    offset,
                                    Some(&*bare_sub_key.name),
                                );
                            if cursor_is_off_the_named_sub {
                                return Ok((
                                    Some(json!([])),
                                    ReferencesAnsweringTier::Empty,
                                    index_state,
                                    0,
                                    0,
                                    start.elapsed().as_micros(),
                                    source_backed_attempt.clone(),
                                    fallback_receipt.clone(),
                                ));
                            }
                        }

                        match access_mode {
                            IndexAccessMode::Full(coordinator) => {
                                let index = coordinator.index();
                                if let Some(symbol_key) = workspace_symbol_key.as_ref() {
                                    // Guard: sigil-prefixed lexical variables may use the semantic
                                    // source-backed tier only for the Phase 2 P8 slice:
                                    // includeDeclaration=false and the rollback gate enabled.
                                    // Declaration-including lexical requests remain on the
                                    // existing fallback cascade. Subroutine references (no sigil)
                                    // may use the semantic tier with includeDeclaration=true —
                                    // that is the #2673 fix for VS Code's default request shape.
                                    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
                                    let symbol_is_variable = symbol_key.sigil.is_some();
                                    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
                                    if may_use_source_backed_references(
                                        symbol_is_variable,
                                        include_declaration,
                                    ) {
                                        let live_attempt = self
                                            .live_source_backed_reference_locations(
                                                uri,
                                                symbol_key.name.as_ref(),
                                                doc.text.as_str(),
                                                symbol_key.sigil,
                                                offset,
                                                include_declaration,
                                            );
                                        match live_attempt {
                                            SourceBackedReferenceAttempt::Exact(
                                                mut live_locations,
                                            ) => {
                                                // The receipt only needs the outcome marker. Keep
                                                // its vector empty so the exact response is not
                                                // cloned solely for observability.
                                                source_backed_attempt = Some(
                                                    SourceBackedReferenceAttempt::Exact(Vec::new()),
                                                );
                                                let narrowing_keys =
                                                    uri_keys_from_reference_locations(
                                                        &live_locations,
                                                    );
                                                let narrowing_docs = self
                                                    .open_document_texts_for_range_narrowing(
                                                        uri,
                                                        &doc.text,
                                                        &narrowing_keys,
                                                    );
                                                live_locations = finalize_named_reference_locations(
                                                    live_locations,
                                                    cap,
                                                    &narrowing_docs,
                                                    symbol_key.name.as_ref(),
                                                    symbol_key.sigil,
                                                );
                                                // Precompute before the tracing macro so these
                                                // expressions are unconditionally instrumented
                                                // rather than lazily evaluated only when the
                                                // debug subscriber is active.
                                                let ref_count = live_locations.len();
                                                let elapsed = start.elapsed();
                                                tracing::debug!(
                                                    ref_count,
                                                    elapsed = ?elapsed,
                                                    "References: returned live semantic source-backed facts"
                                                );
                                                let result_count = live_locations.len();
                                                return Ok((
                                                    Some(Value::Array(live_locations)),
                                                    ReferencesAnsweringTier::SemanticSourceBacked,
                                                    index_state,
                                                    result_count,
                                                    0,
                                                    start.elapsed().as_micros(),
                                                    source_backed_attempt,
                                                    fallback_receipt.clone(),
                                                ));
                                            }
                                            SourceBackedReferenceAttempt::Declined(decline) => {
                                                source_backed_attempt = Some(
                                                    SourceBackedReferenceAttempt::Declined(decline),
                                                );
                                            }
                                        }
                                    }

                                    tracing::debug!(key = ?symbol_key, "Looking for references");

                                    // Snapshot before the index queries: the declaration
                                    // entry the index returns shrinks to its name token
                                    // against the declaring document's open text so both
                                    // tiers share one location identity (#17242).
                                    // Snapshot only (uri, text) to minimize cloning
                                    // overhead - we don't need AST, rope, or other
                                    // DocumentState fields for text search.
                                    // Re-acquires a fresh, brief documents-map lock only at
                                    // this point of use (#3396 off-lock provider
                                    // consumption) -- the outer lock was already dropped
                                    // after fetching `doc` above.
                                    //
                                    // `uri`'s own entry is pinned to `doc.text` (the exact
                                    // generation captured in `doc_owned` above) rather than
                                    // whatever is live now -- see the identical rationale on
                                    // the pre-#17242 placement of this snapshot below.
                                    let docs_snapshot = self.bounded_open_document_snapshot(
                                        uri,
                                        &doc.text,
                                        &fallback_budget,
                                        &mut fallback_receipt,
                                        typed_request_id.as_ref(),
                                    )?;

                                    self.check_references_cancellation(
                                        typed_request_id.as_ref(),
                                        &mut fallback_receipt,
                                    )?;

                                    // Try to find references using the symbol key
                                    let mut all_refs = index.find_refs(symbol_key);

                                    // Add the definition if includeDeclaration is true,
                                    // narrowed to the declaration's name token so it shares
                                    // occurrence identity with the text tier's declaration
                                    // entry (#17242).
                                    if include_declaration
                                        && let Some(mut def) = index.find_def(symbol_key)
                                    {
                                        let doc_refs: Vec<(&str, &str)> = docs_snapshot
                                            .iter()
                                            .map(|(doc_uri, doc_text)| {
                                                (doc_uri.as_str(), doc_text.as_str())
                                            })
                                            .collect();
                                        shrink_declaration_span_to_name_span(
                                            &mut def,
                                            &doc_refs,
                                            symbol_key.name.as_ref(),
                                            symbol_key.sigil,
                                        );
                                        all_refs.push(def);
                                    }

                                    let mut workspace_locations: Vec<Value> = Vec::new();
                                    if !all_refs.is_empty() {
                                        tracing::debug!(
                                            count = all_refs.len(),
                                            "Found references via find_refs"
                                        );
                                        // Convert internal Locations to LSP Locations
                                        let lsp_locations =
                                            crate::workspace_index::lsp_adapter::to_lsp_locations(
                                                all_refs,
                                            );
                                        for loc in lsp_locations {
                                            workspace_locations.push(json!(loc));
                                        }
                                    }

                                    // Check deadline before text search
                                    if start.elapsed() >= deadline {
                                        fallback_receipt.deadline_exhausted = true;
                                        fallback_receipt.fallback_completeness = "partial";
                                        fallback_receipt.fallback_reason = Some(
                                            "reference_scan_deadline_before_text_search".to_owned(),
                                        );
                                        tracing::debug!(
                                            "References: deadline exceeded before text search"
                                        );
                                        let index_count = workspace_locations.len();
                                        let workspace_locations =
                                            finalize_named_reference_locations(
                                                workspace_locations,
                                                cap,
                                                &docs_snapshot,
                                                symbol_key.name.as_ref(),
                                                symbol_key.sigil,
                                            );
                                        return Ok((
                                            Some(to_json_array(&workspace_locations)),
                                            ReferencesAnsweringTier::WorkspaceExact,
                                            index_state,
                                            index_count,
                                            0,
                                            start.elapsed().as_micros(),
                                            source_backed_attempt.clone(),
                                            fallback_receipt.clone(),
                                        ));
                                    }

                                    // Enhanced fallback: always search for both qualified and unqualified references
                                    // The snapshot was taken above, before the index queries, so
                                    // the declaration entry could shrink against the declaring
                                    // document's open text (#17242).
                                    if start.elapsed() >= deadline {
                                        fallback_receipt.deadline_exhausted = true;
                                        fallback_receipt.fallback_completeness = "partial";
                                        fallback_receipt.fallback_reason = Some(
                                            "reference_scan_deadline_during_search".to_owned(),
                                        );
                                        tracing::debug!(
                                            "References: deadline exceeded during text search"
                                        );
                                    }
                                    let index_count = workspace_locations.len();
                                    let enhanced_locations = if fallback_receipt.deadline_exhausted
                                    {
                                        Vec::new()
                                    } else {
                                        // Identifier-boundary scan treats `:` as a separator, so
                                        // `Pkg::name` is a hit for needle `name`. Kind filtering
                                        // drops hash keys; identity dedup collapses overlap with
                                        // index hits. Scan past `cap` by the current index size so
                                        // index+text duplicates cannot exhaust the budget before
                                        // merge (#16638).
                                        self.search_open_document_references(
                                            &docs_snapshot,
                                            TextReferenceQuery {
                                                needle: symbol_key.name.as_ref(),
                                                package: text_package_known
                                                    .then_some(symbol_key.pkg.as_ref()),
                                                sigil: symbol_key.sigil,
                                                include_declaration,
                                            },
                                            cap.saturating_add(index_count),
                                        )
                                    };
                                    self.check_references_cancellation(
                                        typed_request_id.as_ref(),
                                        &mut fallback_receipt,
                                    )?;

                                    // Combine workspace index results with text search results.
                                    // Capture counts BEFORE extending so classify_combined_tier
                                    // knows whether each source contributed — a mixed result
                                    // (WorkspaceMixed) must not be collapsed into WorkspaceExact.
                                    // Dedup before cap so identical index+text pairs cannot
                                    // consume the budget (#16638).
                                    let text_count = enhanced_locations.len();
                                    workspace_locations.extend(enhanced_locations);
                                    let all_combined_locations = finalize_named_reference_locations(
                                        workspace_locations,
                                        cap,
                                        &docs_snapshot,
                                        symbol_key.name.as_ref(),
                                        symbol_key.sigil,
                                    );

                                    if !all_combined_locations.is_empty() {
                                        tracing::debug!(
                                            count = all_combined_locations.len(),
                                            cap,
                                            elapsed = ?start.elapsed(),
                                            "Found total references via combined search"
                                        );
                                        return Ok((
                                            Some(Value::Array(all_combined_locations)),
                                            classify_combined_tier(index_count, text_count),
                                            index_state,
                                            index_count,
                                            text_count,
                                            start.elapsed().as_micros(),
                                            source_backed_attempt.clone(),
                                            fallback_receipt.clone(),
                                        ));
                                    }

                                    // Also try with find_references for backward compatibility
                                    let symbol_name = if symbol_key.kind
                                        == crate::workspace_index::SymKind::Sub
                                    {
                                        format!("{}::{}", symbol_key.pkg, symbol_key.name)
                                    } else {
                                        symbol_key.name.to_string()
                                    };

                                    let mut refs = index.find_references(&symbol_name);
                                    if !include_declaration {
                                        // Unlike find_refs, the compatibility query includes
                                        // definitions. An unused callable must stay empty after
                                        // its text declaration has been excluded.
                                        let declarations = index.find_defs(symbol_key);
                                        refs.retain(|location| !declarations.contains(location));
                                    }
                                    if !refs.is_empty() {
                                        // Cap results before conversion
                                        let capped_refs: Vec<_> =
                                            refs.into_iter().take(cap).collect();
                                        tracing::debug!(
                                            count = capped_refs.len(),
                                            symbol = %symbol_name,
                                            cap,
                                            "Found references via find_references"
                                        );
                                        // Convert internal Locations to LSP Locations,
                                        // through the same occurrence-identity finalizer as
                                        // every other tier (#17242), then narrow call
                                        // expressions to the identifier (#9825).
                                        let lsp_locations = finalize_named_reference_locations(
                                            crate::workspace_index::lsp_adapter::to_lsp_locations(
                                                capped_refs,
                                            )
                                            .into_iter()
                                            .map(|loc| json!(loc))
                                            .collect(),
                                            cap,
                                            &docs_snapshot,
                                            symbol_key.name.as_ref(),
                                            symbol_key.sigil,
                                        );
                                        if !lsp_locations.is_empty() {
                                            let result_count = lsp_locations.len();
                                            return Ok((
                                                Some(Value::Array(lsp_locations)),
                                                ReferencesAnsweringTier::WorkspaceExact,
                                                index_state,
                                                result_count,
                                                0,
                                                start.elapsed().as_micros(),
                                                source_backed_attempt.clone(),
                                                fallback_receipt.clone(),
                                            ));
                                        }
                                    }
                                }

                                // Regex-based fallback for fully-qualified symbols like Package::sub references
                                //
                                // Uses the same whole-line window as the
                                // cursor-component guard above, so both see the same
                                // match and derive `pkg`/`name` from the complete
                                // qualified name. A radius window could clip a long
                                // name here and yield a truncated package.
                                let (text_start, text_around) =
                                    crate::util::line_window_around_offset(&doc.text, offset);
                                let cursor_in_text = offset.saturating_sub(text_start);

                                // Use cached regex to avoid per-request compilation overhead
                                // `navigation.rs` owns the one copy of this
                                // pattern. This file kept a byte-identical second
                                // `OnceLock` until #14757; the guard above and
                                // this fallback must see the same match, and two
                                // owners is the drift that costs.
                                if let Ok(qualified_name_re) = super::navigation::get_fqn_regex() {
                                    for captures in qualified_name_re.captures_iter(text_around) {
                                        if let Some(m) = captures.get(1)
                                            && cursor_in_text >= m.start()
                                            && cursor_in_text <= m.end()
                                        {
                                            let parts: Vec<&str> = m.as_str().split("::").collect();
                                            if parts.len() >= 2 {
                                                // The cursor must be on this match's *final*
                                                // component for it to name the sub whose
                                                // references we are about to report (#1849).
                                                //
                                                // The guard earlier in this function does not
                                                // cover every path here. It runs only when the
                                                // resolved symbol is a bare sub, so a prefix
                                                // cursor whose symbol key is absent or of another
                                                // kind -- a `Foo::bar` inside a comment or string,
                                                // an unresolved module name -- reaches this
                                                // fallback unclassified. Without this check the
                                                // package prefix in `# see Foo::bar for info`
                                                // reports `sub bar`'s references.
                                                let final_component_start =
                                                    m.as_str().rfind("::").map_or(0, |i| i + 2);
                                                if cursor_in_text
                                                    < m.start() + final_component_start
                                                {
                                                    break;
                                                }
                                                let name =
                                                    parts.last().copied().unwrap_or("").to_string();
                                                let pkg = parts[..parts.len() - 1].join("::");
                                                let key = crate::workspace_index::SymbolKey {
                                                    pkg: pkg.clone().into(),
                                                    name: name.clone().into(),
                                                    sigil: None,
                                                    kind: crate::workspace_index::SymKind::Sub,
                                                };

                                                // Search for all references to this qualified symbol.
                                                // The snapshot is taken first so the declaration
                                                // entry can shrink to its name token against the
                                                // declaring document's open text (#17242).
                                                let docs_snapshot = self
                                                    .bounded_open_document_snapshot(
                                                        uri,
                                                        &doc.text,
                                                        &fallback_budget,
                                                        &mut fallback_receipt,
                                                        typed_request_id.as_ref(),
                                                    )?;

                                                self.check_references_cancellation(
                                                    typed_request_id.as_ref(),
                                                    &mut fallback_receipt,
                                                )?;

                                                let mut all_refs = Vec::new();

                                                // Find references via symbol key
                                                let refs = index.find_refs(&key);
                                                all_refs.extend(refs);

                                                // Also try with qualified name
                                                let symbol_name = format!("{}::{}", pkg, name);
                                                let alt_refs = index.find_references(&symbol_name);
                                                all_refs.extend(alt_refs);

                                                // The compatibility query includes definitions.
                                                // Exclude them from the union before adding the
                                                // name anchors under includeDeclaration.
                                                let declarations = index.find_defs(&key);
                                                all_refs.retain(|location| {
                                                    !declarations.contains(location)
                                                });

                                                // Add definitions if includeDeclaration is true,
                                                // narrowed to each declaration's name token so they
                                                // share occurrence identity with the text tier
                                                // (#17242).
                                                if include_declaration {
                                                    let doc_refs: Vec<(&str, &str)> = docs_snapshot
                                                        .iter()
                                                        .map(|(doc_uri, doc_text)| {
                                                            (doc_uri.as_str(), doc_text.as_str())
                                                        })
                                                        .collect();
                                                    for mut def in declarations {
                                                        shrink_declaration_span_to_name_span(
                                                            &mut def, &doc_refs, &name, None,
                                                        );
                                                        all_refs.push(def);
                                                    }
                                                }

                                                if !all_refs.is_empty() {
                                                    // Cap results, then run the same
                                                    // occurrence-identity finalizer as every other
                                                    // tier (#17242): this path concatenates three
                                                    // producers (key refs, qualified-name refs,
                                                    // declaration) whose shapes overlap.
                                                    let capped_refs: Vec<_> =
                                                        all_refs.into_iter().take(cap).collect();
                                                    let lsp_locations =
                                                        finalize_named_reference_locations(
                                                        crate::workspace_index::lsp_adapter::to_lsp_locations(capped_refs)
                                                            .into_iter()
                                                            .map(|loc| json!(loc))
                                                            .collect(),
                                                        cap,
                                                        &docs_snapshot,
                                                        &name,
                                                        None,
                                                    );
                                                    if !lsp_locations.is_empty() {
                                                        let result_count = lsp_locations.len();
                                                        return Ok((
                                                            Some(Value::Array(lsp_locations)),
                                                            ReferencesAnsweringTier::WorkspaceExact,
                                                            index_state,
                                                            result_count,
                                                            0,
                                                            start.elapsed().as_micros(),
                                                            source_backed_attempt.clone(),
                                                            fallback_receipt.clone(),
                                                        ));
                                                    }
                                                }

                                                // Fallback: scan open documents for qualified name references
                                                // (the snapshot above serves this scan; `qualified_name`
                                                // was derived from `doc.text`, so `uri`'s pinned entry
                                                // matches the generation the key came from).
                                                if start.elapsed() >= deadline {
                                                    fallback_receipt.deadline_exhausted = true;
                                                    fallback_receipt.fallback_completeness =
                                                        "partial";
                                                    fallback_receipt.fallback_reason = Some(
                                                        "reference_scan_deadline_during_search"
                                                            .to_owned(),
                                                    );
                                                    continue;
                                                }
                                                let qualified_name = format!("{}::{}", pkg, name);
                                                if start.elapsed() >= deadline {
                                                    fallback_receipt.deadline_exhausted = true;
                                                    fallback_receipt.fallback_completeness =
                                                        "partial";
                                                    fallback_receipt.fallback_reason = Some(
                                                        "reference_scan_deadline_during_search"
                                                            .to_owned(),
                                                    );
                                                    continue;
                                                }
                                                let all_locations = self
                                                    .search_open_document_references(
                                                        &docs_snapshot,
                                                        TextReferenceQuery {
                                                            needle: &qualified_name,
                                                            package: text_package_known
                                                                .then_some(pkg.as_str()),
                                                            sigil: None,
                                                            include_declaration,
                                                        },
                                                        cap,
                                                    );
                                                self.check_references_cancellation(
                                                    typed_request_id.as_ref(),
                                                    &mut fallback_receipt,
                                                )?;

                                                if !all_locations.is_empty() {
                                                    let text_count = all_locations.len();
                                                    return Ok((
                                                        Some(Value::Array(all_locations)),
                                                        ReferencesAnsweringTier::WorkspaceText,
                                                        index_state,
                                                        0,
                                                        text_count,
                                                        start.elapsed().as_micros(),
                                                        source_backed_attempt.clone(),
                                                        fallback_receipt.clone(),
                                                    ));
                                                }
                                            }
                                            break;
                                        }
                                    }
                                }
                            }
                            IndexAccessMode::Partial(reason) => {
                                tracing::debug!(
                                    reason,
                                    "References: attempting partial workspace lookup"
                                );
                                if let (Some(coordinator), Some(symbol_key)) =
                                    (self.coordinator(), workspace_symbol_key.as_ref())
                                {
                                    let index = coordinator.index();
                                    let mut partial_refs = index.find_refs(symbol_key);

                                    if include_declaration
                                        && let Some(mut def) = index.find_def(symbol_key)
                                    {
                                        // Shrink the declaration entry to its name token
                                        // against the declaring document's open text so it
                                        // shares occurrence identity with the text tier
                                        // (#17242).
                                        let docs_snapshot = self.bounded_open_document_snapshot(
                                            uri,
                                            &doc.text,
                                            &fallback_budget,
                                            &mut fallback_receipt,
                                            typed_request_id.as_ref(),
                                        )?;
                                        self.check_references_cancellation(
                                            typed_request_id.as_ref(),
                                            &mut fallback_receipt,
                                        )?;
                                        let doc_refs: Vec<(&str, &str)> = docs_snapshot
                                            .iter()
                                            .map(|(doc_uri, doc_text)| {
                                                (doc_uri.as_str(), doc_text.as_str())
                                            })
                                            .collect();
                                        shrink_declaration_span_to_name_span(
                                            &mut def,
                                            &doc_refs,
                                            symbol_key.name.as_ref(),
                                            symbol_key.sigil,
                                        );
                                        partial_refs.push(def);
                                    }

                                    if !partial_refs.is_empty() {
                                        // The same occurrence-identity finalizer as every
                                        // other tier (#17242), then identifier narrowing
                                        // (#9825).
                                        let lsp_values: Vec<Value> =
                                            crate::workspace_index::lsp_adapter::to_lsp_locations(
                                                partial_refs.iter().take(cap).cloned(),
                                            )
                                            .into_iter()
                                            .map(|loc| json!(loc))
                                            .collect();
                                        let narrowing_keys =
                                            uri_keys_from_reference_locations(&lsp_values);
                                        let narrowing_docs = self
                                            .open_document_texts_for_range_narrowing(
                                                uri,
                                                &doc.text,
                                                &narrowing_keys,
                                            );
                                        let lsp_locations = finalize_named_reference_locations(
                                            lsp_values,
                                            cap,
                                            &narrowing_docs,
                                            symbol_key.name.as_ref(),
                                            symbol_key.sigil,
                                        );
                                        if !lsp_locations.is_empty() {
                                            self.check_references_cancellation(
                                                typed_request_id.as_ref(),
                                                &mut fallback_receipt,
                                            )?;
                                            if start.elapsed() >= deadline {
                                                fallback_receipt.deadline_exhausted = true;
                                                fallback_receipt.fallback_completeness = "partial";
                                                fallback_receipt.fallback_reason = Some(
                                                    "reference_scan_deadline_before_partial_index_result"
                                                        .to_owned(),
                                                );
                                            }
                                            tracing::debug!(
                                                count = lsp_locations.len(),
                                                elapsed = ?start.elapsed(),
                                                "References: returned partial-index results"
                                            );
                                            let result_count = lsp_locations.len();
                                            return Ok((
                                                Some(Value::Array(lsp_locations)),
                                                ReferencesAnsweringTier::PartialIndex,
                                                index_state,
                                                result_count,
                                                0,
                                                start.elapsed().as_micros(),
                                                source_backed_attempt.clone(),
                                                fallback_receipt.clone(),
                                            ));
                                        }
                                    }
                                }

                                tracing::debug!(reason, "References: using same-file fallback");
                                if !needle.is_empty() {
                                    // Re-acquires a fresh, brief documents-map lock only at this
                                    // point of use (#3396 off-lock provider consumption) -- the
                                    // outer lock was already dropped after fetching `doc` above.
                                    //
                                    // `uri`'s own entry is pinned to `doc.text` (the generation
                                    // captured in `doc_owned` above) -- `needle` was derived from
                                    // that same capture (`token_under_cursor(&doc.text, ...)`
                                    // above), so this document must not be re-read at a fresher
                                    // generation for this search. Every other open document still
                                    // gets the freshest available read.
                                    let docs_snapshot = self.bounded_open_document_snapshot(
                                        uri,
                                        &doc.text,
                                        &fallback_budget,
                                        &mut fallback_receipt,
                                        typed_request_id.as_ref(),
                                    )?;
                                    let open_doc_locations = self.search_open_document_references(
                                        &docs_snapshot,
                                        TextReferenceQuery {
                                            needle: &needle,
                                            package: workspace_symbol_key
                                                .as_ref()
                                                .filter(|_| text_package_known)
                                                .map(|key| key.pkg.as_ref()),
                                            sigil: workspace_symbol_key
                                                .as_ref()
                                                .and_then(|key| key.sigil),
                                            include_declaration,
                                        },
                                        cap,
                                    );
                                    self.check_references_cancellation(
                                        typed_request_id.as_ref(),
                                        &mut fallback_receipt,
                                    )?;
                                    if !open_doc_locations.is_empty() {
                                        tracing::debug!(
                                            count = open_doc_locations.len(),
                                            elapsed = ?start.elapsed(),
                                            "References: returned open-document results"
                                        );
                                        let result_count = open_doc_locations.len();
                                        return Ok((
                                            Some(Value::Array(open_doc_locations)),
                                            ReferencesAnsweringTier::OpenDocumentText,
                                            index_state,
                                            0,
                                            result_count,
                                            start.elapsed().as_micros(),
                                            source_backed_attempt.clone(),
                                            fallback_receipt.clone(),
                                        ));
                                    }
                                }
                                // Fall through to same-file semantic analysis
                            }
                            IndexAccessMode::None => {
                                // Fall through to same-file semantic analysis
                            }
                        }
                    }

                    // Fall back to same-file references.
                    // `index_state` was captured before the workspace block above.
                    let analyzer = crate::semantic::SemanticAnalyzer::analyze(ast);

                    // Find all references at the position
                    let references = analyzer.find_all_references(offset, include_declaration);

                    if !references.is_empty() {
                        let locations: Vec<Value> = references
                            .iter()
                            .map(|loc| {
                                let (start_line, start_char) = self.offset_to_pos16(doc, loc.start);
                                let (end_line, end_char) = self.offset_to_pos16(doc, loc.end);

                                json!({
                                    "uri": uri,
                                    "range": {
                                        "start": {
                                            "line": start_line,
                                            "character": start_char,
                                        },
                                        "end": {
                                            "line": end_line,
                                            "character": end_char,
                                        },
                                    },
                                })
                            })
                            .collect();
                        let narrowing_keys = uri_keys_from_reference_locations(&locations);
                        let narrowing_docs = self.open_document_texts_for_range_narrowing(
                            uri,
                            &doc.text,
                            &narrowing_keys,
                        );
                        let locations = finalize_named_reference_locations(
                            locations,
                            cap,
                            &narrowing_docs,
                            needle.as_str(),
                            None,
                        );

                        tracing::debug!(
                            count = locations.len(),
                            elapsed = ?start.elapsed(),
                            "References: returned same-file results"
                        );
                        return Ok((
                            Some(Value::Array(locations)),
                            ReferencesAnsweringTier::SemanticAnalyzer,
                            index_state,
                            0,
                            0,
                            start.elapsed().as_micros(),
                            source_backed_attempt.clone(),
                            fallback_receipt.clone(),
                        ));
                    }
                }
            }
        }

        Ok((
            Some(json!([])),
            ReferencesAnsweringTier::Empty,
            observed_index_state,
            0,
            0,
            start.elapsed().as_micros(),
            source_backed_attempt.clone(),
            fallback_receipt,
        ))
    }

    fn search_open_document_references(
        &self,
        documents: &[(String, String)],
        query: TextReferenceQuery<'_>,
        cap: usize,
    ) -> Vec<Value> {
        if matches!(normalized_text_query(query.needle, query.sigil).1, Some('$' | '@' | '%')) {
            return search_document_texts_with_declarations(
                documents.iter().map(|(uri, text)| (uri.as_str(), text.as_str(), &[][..])),
                query,
                cap,
            );
        }
        // Clone current parse authority under a short lock, then project off-lock.
        // Equality binds metadata to the already-budgeted text snapshot. A stale,
        // unavailable or erroneous parse is not inferred from workspace readiness.
        let parsed: Vec<_> = {
            let open = self.documents_guard();
            documents
                .iter()
                .map(|(uri, text)| {
                    self.get_document(&open, uri).and_then(|doc| doc.current_parsed()).filter(
                        |parsed| parsed.source() == text && parsed.parse_errors().is_empty(),
                    )
                })
                .collect()
        };
        let declarations: Vec<_> = parsed
            .iter()
            .map(|parsed| {
                parsed
                    .as_ref()
                    .and_then(|parsed| parsed.ast())
                    .map(|ast| callable_declarations(ast))
                    .unwrap_or_default()
            })
            .collect();
        search_document_texts_with_declarations(
            documents.iter().zip(&declarations).map(|((uri, text), declarations)| {
                (uri.as_str(), text.as_str(), declarations.as_slice())
            }),
            query,
            cap,
        )
    }

    /// Open-document texts used to narrow reference ranges to identifier
    /// tokens (#9825). Pins `current_uri` to the generation already captured
    /// for this request so a racing `didChange` cannot mix identities. Only
    /// loads documents whose URIs appear in `needed_uri_keys` plus the
    /// current file.
    fn open_document_texts_for_range_narrowing(
        &self,
        current_uri: &str,
        current_text: &str,
        needed_uri_keys: &[String],
    ) -> Vec<(String, String)> {
        let current_key = perl_uri::uri_key(current_uri);
        let mut want: std::collections::HashSet<String> = needed_uri_keys.iter().cloned().collect();
        want.insert(current_key.clone());

        let documents = self.documents_guard();
        let mut out = Vec::with_capacity(want.len().max(1));
        let mut saw_current = false;
        for (uri, state) in documents.iter() {
            let key = perl_uri::uri_key(uri);
            if !want.contains(&key) {
                continue;
            }
            if key == current_key {
                out.push((uri.clone(), current_text.to_owned()));
                saw_current = true;
            } else {
                out.push((uri.clone(), state.text.clone()));
            }
        }
        if !saw_current && want.contains(&current_key) {
            out.push((current_uri.to_owned(), current_text.to_owned()));
        }
        out
    }

    /// Prove that no foreign member of a package-variable exact P8 set is a
    /// file-local lexical in its own file (#18369). A member whose file is not
    /// open has no text to prove against, so it declines rather than being
    /// admitted unexamined.
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    fn p8_foreign_occurrences_are_not_lexical(
        &self,
        current_uri: &str,
        current_text: &str,
        sigil: char,
        name: &str,
        foreign: &[P8ForeignOccurrence],
    ) -> bool {
        if foreign.is_empty() {
            return true;
        }
        let needed: Vec<String> =
            foreign.iter().map(|occurrence| perl_uri::uri_key(&occurrence.uri)).collect();
        let texts =
            self.open_document_texts_for_range_narrowing(current_uri, current_text, &needed);
        let mut indexes: std::collections::HashMap<String, LexicalBindingIndex> =
            std::collections::HashMap::new();
        for occurrence in foreign {
            let key = perl_uri::uri_key(&occurrence.uri);
            if !indexes.contains_key(&key) {
                let Some((_, text)) = texts.iter().find(|(uri, _)| perl_uri::uri_key(uri) == key)
                else {
                    return false;
                };
                indexes.insert(key.clone(), LexicalBindingIndex::build(text, sigil, name));
            }
            let Some(index) = indexes.get(&key) else {
                return false;
            };
            if index.binding_at(occurrence.start_byte).is_some() {
                return false;
            }
        }
        true
    }

    fn bounded_open_document_snapshot(
        &self,
        current_uri: &str,
        current_text: &str,
        budget: &ReferenceTextFallbackBudget,
        receipt: &mut ReferenceTextFallbackReceipt,
        request_id: Option<&JsonRpcId>,
    ) -> Result<Vec<(String, String)>, JsonRpcError> {
        self.bounded_open_document_snapshot_with_deadline_check(
            current_uri,
            current_text,
            budget,
            receipt,
            request_id,
            &mut || Instant::now() >= budget.deadline,
        )
    }

    fn bounded_open_document_snapshot_with_deadline_check(
        &self,
        current_uri: &str,
        current_text: &str,
        budget: &ReferenceTextFallbackBudget,
        receipt: &mut ReferenceTextFallbackReceipt,
        request_id: Option<&JsonRpcId>,
        deadline_expired: &mut impl FnMut() -> bool,
    ) -> Result<Vec<(String, String)>, JsonRpcError> {
        receipt.fallback_completeness = "partial";
        receipt.fallback_reason = Some("bounded_open_document_text_scan".to_owned());
        receipt.scan_budget_documents = budget.max_documents;
        receipt.scan_budget_bytes = budget.max_bytes;

        self.check_references_cancellation(request_id, receipt)?;
        if deadline_expired() {
            receipt.deadline_exhausted = true;
            receipt.fallback_reason = Some("reference_scan_deadline_before_snapshot".to_owned());
            return Ok(Vec::new());
        }
        if receipt.scanned_documents >= budget.max_documents
            || receipt.scanned_bytes.saturating_add(current_text.len()) > budget.max_bytes
        {
            receipt.budget_exhausted = true;
            receipt.fallback_reason = Some("current_document_exceeds_scan_byte_budget".to_owned());
            return Ok(Vec::new());
        }

        let mut snapshot = vec![(current_uri.to_owned(), current_text.to_owned())];
        receipt.scanned_documents += 1;
        receipt.scanned_bytes += current_text.len();

        let candidate_limit = budget.max_documents.saturating_sub(1);
        let mut candidates = BinaryHeap::with_capacity(candidate_limit);
        let mut candidate_overflowed = false;
        {
            let documents = self.documents_guard();
            for uri in documents.keys() {
                if uri.as_str() == current_uri {
                    continue;
                }
                self.check_references_cancellation(request_id, receipt)?;
                if deadline_expired() {
                    receipt.deadline_exhausted = true;
                    receipt.fallback_reason =
                        Some("reference_scan_deadline_during_snapshot".to_owned());
                    break;
                }
                if candidate_limit == 0 {
                    candidate_overflowed = true;
                    break;
                }

                let uri = uri.clone();
                if candidates.len() < candidate_limit {
                    candidates.push(uri);
                } else if let Some(largest) = candidates.peek()
                    && uri.as_str() < largest.as_str()
                {
                    candidates.pop();
                    candidates.push(uri);
                    candidate_overflowed = true;
                } else {
                    candidate_overflowed = true;
                }
            }
        }
        let mut candidates = candidates.into_vec();
        candidates.sort();

        if candidate_overflowed {
            receipt.budget_exhausted = true;
            receipt.fallback_reason = Some("reference_scan_document_budget".to_owned());
        }

        for document_uri in candidates {
            self.check_references_cancellation(request_id, receipt)?;
            if deadline_expired() {
                receipt.deadline_exhausted = true;
                receipt.fallback_reason =
                    Some("reference_scan_deadline_during_snapshot".to_owned());
                break;
            }
            if receipt.scanned_documents >= budget.max_documents {
                receipt.budget_exhausted = true;
                receipt.fallback_reason = Some("reference_scan_document_budget".to_owned());
                break;
            }
            let document_text = {
                let documents = self.documents_guard();
                let Some(document) = documents.get(&document_uri) else {
                    continue;
                };
                if receipt.scanned_bytes.saturating_add(document.text.len()) > budget.max_bytes {
                    None
                } else {
                    Some(document.text_arc.to_string())
                }
            };
            let Some(document_text) = document_text else {
                receipt.budget_exhausted = true;
                receipt.fallback_reason = Some("reference_scan_byte_budget".to_owned());
                break;
            };
            receipt.scanned_documents += 1;
            receipt.scanned_bytes += document_text.len();
            snapshot.push((document_uri, document_text));
        }

        if !receipt.budget_exhausted && !receipt.deadline_exhausted {
            receipt.fallback_completeness = "complete";
        }
        Ok(snapshot)
    }

    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    fn live_source_backed_reference_locations(
        &self,
        uri: &str,
        symbol: &str,
        source: &str,
        sigil: Option<char>,
        byte_offset: usize,
        include_declaration: bool,
    ) -> SourceBackedReferenceAttempt {
        let byte_offset = match u32::try_from(byte_offset) {
            Ok(byte_offset) => byte_offset,
            Err(_) => {
                return SourceBackedReferenceAttempt::Declined(
                    SourceBackedReferenceDecline::ByteOffsetOutOfRange,
                );
            }
        };
        let Some(workspace_index) = self.workspace_index() else {
            return SourceBackedReferenceAttempt::Declined(
                SourceBackedReferenceDecline::WorkspaceIndexUnavailable,
            );
        };
        if self.workspace_index_stale_for_any_open_document() {
            return SourceBackedReferenceAttempt::Declined(
                SourceBackedReferenceDecline::WorkspaceIndexStale,
            );
        }

        // Resolve the legacy locations BEFORE entering the callback: the live
        // cutover path must not re-enter `WorkspaceIndex` while
        // `with_semantic_queries_for_uri` holds its read guards (#15644).
        let legacy_locations = workspace_index.find_references(symbol);

        // One shared basis for this request (#8977). The semantic view it
        // resolves against must describe the same snapshot: a writer that
        // commits between basis capture and the guarded view would let the
        // outcome claim a generation it never saw. `stable_basis_view` (#5116,
        // #8977) brackets the pair on `write_version` and retries within a
        // bound; exhaustion is an explicit decline, not a torn result.
        const VIEW_BASIS_ATTEMPTS: u8 = 3;
        let Some((_resolve_generation, semantic_resolution)) = stable_basis_view(
            || accepted_generation_basis(workspace_index.as_ref(), uri),
            || workspace_index.write_version(),
            |resolve_generation| {
                // Resolve the semantic outcome plus the declaration anchor when either
                // the caller wants it included or the P8 lexical slice needs to prove
                // this entity is an initialized lexical declaration.
                workspace_index
                    .with_semantic_queries_for_uri(uri, |file_id, queries| {
                        let ctx = QueryContext::new(file_id, None, Some(byte_offset));

                        // Two-step entity resolution: prefer the typed occurrence at
                        // the cursor, fall back to a uniquely-matching definition
                        // candidate.  When resolving via definitions we keep the
                        // anchor around so we can include it as the declaration site.
                        //
                        // The cursor stage is the shared provider-neutral rule (#8977)
                        // rather than a references-private reading of `symbol_at`, so
                        // definition and references start from one occurrence identity.
                        // `bound_entity_id` reports what the producer published without
                        // asserting exactness, which keeps this path's acceptance
                        // identical to the previous `occurrence.entity_id` read.
                        //
                        // The name-keyed `definitions` fallback below stays here, in
                        // the provider: it matches by spelling, so it is deliberately
                        // not admitted as an exact identity by the shared layer.
                        let resolve_source = SemanticQueriesResolveSource::new(&queries);
                        let resolved_at_cursor = resolve_at_position(
                            &resolve_source,
                            file_id,
                            byte_offset,
                            resolve_generation,
                            false,
                        );
                        let symbol_at_found = resolved_at_cursor.occurrence_was_published();
                        let entity_id = match resolved_at_cursor.bound_entity_id() {
                            Some(entity_id) => entity_id,
                            None => {
                                let exact_candidates: Vec<_> = queries
                                    .definitions(symbol, &ctx)
                                    .into_iter()
                                    .filter(|candidate| {
                                        candidate.confidence
                                            == perl_semantic_facts::Confidence::High
                                            && matches!(
                                        candidate.provenance,
                                        perl_semantic_facts::Provenance::ExactAst
                                            | perl_semantic_facts::Provenance::ImportExportInference
                                            | perl_semantic_facts::Provenance::LiteralRequireImport
                                    ) && queries
                                            .anchor_source_span(candidate.anchor_id)
                                            .is_some()
                                    })
                                    .collect();
                                match exact_candidates.as_slice() {
                                    [candidate] => candidate.entity_id,
                                    _ => {
                                        return Some(Err(
                                            SourceBackedReferenceDecline::EntityUnresolved {
                                                symbol_at_found,
                                                exact_candidate_count: exact_candidates.len(),
                                            },
                                        ));
                                    }
                                }
                            }
                        };

                        // Find the declaration anchor for this entity.  We accept the
                        // anchor from the resolved cursor occurrence if it is a
                        // definition kind, or look up a high-confidence definition
                        // candidate otherwise.  Reading it off the shared resolution
                        // (#8977) rather than re-querying `symbol_at` keeps this
                        // request to one cursor-identity step.
                        let decl_anchor: Option<AnchorId> =
                            if include_declaration || sigil.is_some() {
                                use perl_semantic_facts::OccurrenceKind;
                                let from_resolved_cursor = resolved_at_cursor
                                    .published_occurrence()
                                    .filter(|resolved| resolved.role == OccurrenceKind::Definition)
                                    .map(|resolved| resolved.occurrence_anchor_id);
                                from_resolved_cursor.or_else(|| {
                                    queries
                                        .definitions(symbol, &ctx)
                                        .into_iter()
                                        .filter(|c| {
                                            c.confidence == perl_semantic_facts::Confidence::High
                                                && c.entity_id == entity_id
                                                && queries.anchor_source_span(c.anchor_id).is_some()
                                        })
                                        .map(|c| c.anchor_id)
                                        .next()
                                })
                            } else {
                                None
                            };

                        let outcome = find_references_live_source_backed(
                            legacy_locations.clone(),
                            &queries,
                            symbol,
                            entity_id,
                        );
                        let mut foreign_scope_proof = Vec::new();
                        if let Some(sigil) = sigil
                            && let perl_lsp_rs_core::providers::navigation::references_shadow::ReferencesCutoverResult::Exact(ref occurrences) =
                                outcome.result
                        {
                            let Some(decl_anchor) = decl_anchor else {
                                return Some(Err(
                                    SourceBackedReferenceDecline::LexicalBindingScopeRejected,
                                ));
                            };
                            let Some(foreign) = p8_lexical_binding_scope_admits(
                                source,
                                uri,
                                byte_offset as usize,
                                sigil,
                                symbol,
                                decl_anchor,
                                occurrences,
                                &queries,
                            ) else {
                                return Some(Err(
                                    SourceBackedReferenceDecline::LexicalBindingScopeRejected,
                                ));
                            };
                            foreign_scope_proof = foreign;
                        }
                        Some(Ok((outcome, decl_anchor, foreign_scope_proof)))
                    })
                    .flatten()
            },
            VIEW_BASIS_ATTEMPTS,
        ) else {
            return SourceBackedReferenceAttempt::Declined(
                SourceBackedReferenceDecline::WorkspaceIndexMovedDuringResolve,
            );
        };
        let Some(semantic_resolution) = semantic_resolution else {
            return SourceBackedReferenceAttempt::Declined(
                SourceBackedReferenceDecline::SemanticQueriesUnavailableForUri,
            );
        };
        if self.workspace_index_stale_for_any_open_document() {
            return SourceBackedReferenceAttempt::Declined(
                SourceBackedReferenceDecline::WorkspaceIndexStale,
            );
        }
        let (outcome, decl_anchor, foreign_scope_proof) = match semantic_resolution {
            Ok(resolution) => resolution,
            Err(decline) => return SourceBackedReferenceAttempt::Declined(decline),
        };
        // Foreign members of a package-variable exact set are proved here,
        // outside the semantic view's read guards, against the open document
        // text of the file that owns them (#18369).
        if let Some(sigil) = sigil
            && !self.p8_foreign_occurrences_are_not_lexical(
                uri,
                source,
                sigil,
                symbol,
                &foreign_scope_proof,
            )
        {
            return SourceBackedReferenceAttempt::Declined(
                SourceBackedReferenceDecline::LexicalBindingScopeRejected,
            );
        }

        let occurrences = match outcome.result {
            ReferencesCutoverResult::Exact(occurrences) => occurrences,
            ReferencesCutoverResult::Ambiguous(_) => {
                return SourceBackedReferenceAttempt::Declined(
                    SourceBackedReferenceDecline::CutoverNotExact { result_class: "ambiguous" },
                );
            }
            ReferencesCutoverResult::LegacyFallback(_) => {
                return SourceBackedReferenceAttempt::Declined(
                    SourceBackedReferenceDecline::CutoverNotExact {
                        result_class: "legacy_fallback",
                    },
                );
            }
        };

        if let Some(sigil) = sigil {
            let Some(decl_anchor) = decl_anchor else {
                return SourceBackedReferenceAttempt::Declined(
                    SourceBackedReferenceDecline::DeclarationAnchorUnavailable,
                );
            };
            let Some(wire_location) = workspace_index.semantic_anchor_wire_location(decl_anchor)
            else {
                return SourceBackedReferenceAttempt::Declined(
                    SourceBackedReferenceDecline::DeclarationLocationUnavailable,
                );
            };
            let Ok(decl_line) = usize::try_from(wire_location.range.start.line) else {
                return SourceBackedReferenceAttempt::Declined(
                    SourceBackedReferenceDecline::DeclarationLocationUnavailable,
                );
            };
            let Some(line) = source.lines().nth(decl_line) else {
                return SourceBackedReferenceAttempt::Declined(
                    SourceBackedReferenceDecline::DeclarationLocationUnavailable,
                );
            };
            if !line_has_initialized_lexical_declaration(line, sigil, symbol) {
                return SourceBackedReferenceAttempt::Declined(
                    SourceBackedReferenceDecline::InitializedLexicalGateRejected,
                );
            }
        }

        // #17247: one batched pass resolves every occurrence's wire location;
        // the per-occurrence single-anchor lookup scanned the whole shard map
        // per result and made references latency quadratic in workspace size.
        let occurrence_anchor_ids: Vec<AnchorId> =
            occurrences.iter().map(|occurrence| occurrence.anchor_id).collect();
        let wire_locations = workspace_index.semantic_anchor_wire_locations(&occurrence_anchor_ids);

        let mut locations = Vec::with_capacity(occurrences.len() + 1);
        for occurrence in occurrences {
            let Some(wire_location) = wire_locations.get(&occurrence.anchor_id).cloned().flatten()
            else {
                return SourceBackedReferenceAttempt::Declined(
                    SourceBackedReferenceDecline::OccurrenceLocationUnavailable,
                );
            };
            let Ok(location) = lsp_types::Location::try_from(wire_location) else {
                return SourceBackedReferenceAttempt::Declined(
                    SourceBackedReferenceDecline::OccurrenceLocationUriInvalid,
                );
            };
            let Ok(location) = serde_json::to_value(location) else {
                return SourceBackedReferenceAttempt::Declined(
                    SourceBackedReferenceDecline::OccurrenceSerializationFailed,
                );
            };
            locations.push(location);
        }

        // Include the declaration location when requested, deduped against the
        // reference set already collected above.
        if include_declaration
            && let Some(anchor_id) = decl_anchor
            && let Some(wire_location) = workspace_index.semantic_anchor_wire_location(anchor_id)
        {
            let Ok(decl_location) = lsp_types::Location::try_from(wire_location) else {
                return SourceBackedReferenceAttempt::Declined(
                    SourceBackedReferenceDecline::DeclarationLocationUriInvalid,
                );
            };
            let Ok(decl_value) = serde_json::to_value(&decl_location) else {
                return SourceBackedReferenceAttempt::Declined(
                    SourceBackedReferenceDecline::DeclarationSerializationFailed,
                );
            };
            let already_present = locations.iter().any(|loc| loc == &decl_value);
            if !already_present {
                locations.push(decl_value);
            }
        }

        if locations.is_empty() {
            SourceBackedReferenceAttempt::Declined(SourceBackedReferenceDecline::EmptyExactResult)
        } else {
            SourceBackedReferenceAttempt::Exact(locations)
        }
    }

    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    pub(crate) fn references_runtime_quality_receipt(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        let live_provider_result = self.handle_references(params.clone())?;
        let live_provider_count = lsp_location_count(live_provider_result.as_ref());

        #[cfg(not(all(feature = "workspace", not(target_arch = "wasm32"))))]
        {
            Ok(Some(json!({
                "provider": "references",
                "live_provider_result": live_provider_result,
                "live_provider_count": live_provider_count,
                "source_backed_receipt": null,
                "no_live_behavior_change": true,
                "note": "references runtime proof unavailable without workspace semantic queries"
            })))
        }

        #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
        {
            let Some(params) = params else {
                return Ok(Some(json!({
                    "provider": "references",
                    "live_provider_result": live_provider_result,
                    "live_provider_count": live_provider_count,
                    "source_backed_receipt": null,
                    "no_live_behavior_change": true,
                    "note": "references runtime proof missing request params"
                })));
            };

            let uri = req_uri(&params)?;
            let (line, character) = req_position(&params)?;
            let include_declaration = if let Some(context) = params.get("context") {
                context["includeDeclaration"].as_bool().unwrap_or(true)
            } else {
                true
            };
            let Some((symbol, byte_offset)) = self.references_runtime_symbol(uri, line, character)
            else {
                return Ok(Some(json!({
                    "provider": "references",
                    "live_provider_result": live_provider_result,
                    "live_provider_count": live_provider_count,
                    "source_backed_receipt": null,
                    "no_live_behavior_change": true,
                    "note": "references runtime proof found no symbol at request position"
                })));
            };

            let _ = self.check_index_readiness(IndexReadinessPolicy::WaitBriefly);
            let source_backed_receipt_and_cutover = if self
                .workspace_index_stale_for_any_open_document()
            {
                None
            } else {
                match route_index_access(self.coordinator()) {
                    IndexAccessMode::Full(coordinator) => {
                        let index = coordinator.index();
                        // Resolve the legacy locations BEFORE entering the
                        // callback: the cutover path must not re-enter
                        // `WorkspaceIndex` while `with_semantic_queries_for_uri`
                        // holds its read guards (#15644).
                        let legacy_locations = index.find_references(&symbol);
                        index
                        .with_semantic_queries_for_uri(uri, |file_id, queries| {
                            let ctx = QueryContext::new(file_id, None, Some(byte_offset));
                            let entity_id = queries
                                .symbol_at(file_id, byte_offset)
                                .and_then(|(_, occurrence)| occurrence.entity_id)
                                .or_else(|| {
                                    queries
                                        .definitions(&symbol, &ctx)
                                        .first()
                                        .map(|candidate| candidate.entity_id)
                                })?;
                            let outcome = find_references_live_source_backed(
                                legacy_locations,
                                &queries,
                                &symbol,
                                entity_id,
                            );
                            let live_cutover =
                                matches!(outcome.result, ReferencesCutoverResult::Exact(_));
                            let mut receipt = outcome.receipt;
                            let source_backed_result_count = receipt.new_result.match_count;
                            let behavior_note = if live_cutover && include_declaration {
                                "partial live exact/imported references cutover (includeDeclaration=true)"
                            } else if live_cutover {
                                "partial live exact/imported references cutover"
                            } else {
                                "legacy fallback"
                            };
                            receipt.notes.push(format!(
                                "references runtime proof: live_provider_results={live_provider_count}; source_backed_candidates={}; source_backed_result_count={}; {behavior_note}",
                                source_backed_result_count, source_backed_result_count,
                            ));
                            Some((receipt, live_cutover))
                        })
                        .flatten()
                    }
                    IndexAccessMode::Partial(_) | IndexAccessMode::None => None,
                }
            };
            let (source_backed_receipt, live_cutover) = match source_backed_receipt_and_cutover {
                Some((receipt, live_cutover)) => (Some(receipt), live_cutover),
                None => (None, false),
            };

            Ok(Some(json!({
                "provider": "references",
                "symbol": symbol,
                "live_provider_result": live_provider_result,
                "live_provider_count": live_provider_count,
                "source_backed_receipt": source_backed_receipt,
                "no_live_behavior_change": !live_cutover,
                "live_cutover": if live_cutover {
                    Some("partial_exact_imported")
                } else {
                    None
                }
            })))
        }
    }

    #[cfg(all(feature = "workspace", any(test, feature = "expose_lsp_test_api")))]
    fn references_runtime_symbol(
        &self,
        uri: &str,
        line: u32,
        character: u32,
    ) -> Option<(String, u32)> {
        let documents = self.documents_guard();
        let doc = self.get_document(&documents, uri)?;
        let offset = self.pos16_to_offset(doc, line, character);
        let symbol = token_under_cursor(&doc.text, line as usize, character as usize)?;
        if symbol.is_empty() {
            return None;
        }
        let byte_offset = u32::try_from(offset).ok()?;
        Some((symbol, byte_offset))
    }

    /// Handle textDocument/documentHighlight request
    pub(crate) fn handle_document_highlight(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        // Gate unadvertised feature
        if !self.advertised_features.lock().document_highlight {
            return Err(crate::protocol::method_not_advertised());
        }

        if let Some(params) = params {
            let uri = req_uri(&params)?;
            let (line, character) = req_position(&params)?;

            // Grab an owned `DocumentState` clone under a brief documents-map
            // lock, then drop the guard before doing any analysis (#3396
            // off-lock provider consumption).
            let doc_owned = {
                let documents = self.documents_guard();
                self.get_document(&documents, uri).cloned()
            };
            if let Some(doc) = doc_owned.as_ref() {
                let parsed = doc.current_parsed();
                if let Some(ast) = parsed.as_ref().and_then(|p| p.ast()) {
                    let offset = self.pos16_to_offset(doc, line, character);

                    // Guard: if the resolved offset doesn't map back to the
                    // requested line, the character position overflowed the
                    // line boundary (e.g. cursor on an empty line). Return
                    // empty highlights instead of highlighting the wrong line.
                    let (actual_line, _) = self.offset_to_pos16(doc, offset);
                    if actual_line != line {
                        return Ok(Some(json!([])));
                    }

                    // Create document highlight provider
                    let provider = DocumentHighlightProvider::new();

                    // Find all highlights at the position
                    #[allow(unused_mut)]
                    let mut highlights = provider.find_highlights(ast, &doc.text, offset);

                    // A file-local `my`/`state` highlights only its own binding:
                    // the provider matches by name, so drop same-named variables
                    // of other subs, nested blocks and closures, and add uses the
                    // binding owns that the provider missed (#18175).
                    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
                    if let Some(scope) = self.file_local_lexical_scope(&params) {
                        highlights.retain(|highlight| scope.owns(uri, highlight.location.start));
                        for (start, end) in &scope.own {
                            let covered = highlights.iter().any(|highlight| {
                                highlight.location.start >= *start
                                    && highlight.location.start < *end
                            });
                            if !covered {
                                highlights.push(scope_highlight(
                                    *start,
                                    *end,
                                    *start == scope.start,
                                ));
                            }
                        }
                        highlights.sort_by_key(|highlight| highlight.location.start);
                    }

                    if !highlights.is_empty() {
                        let lsp_highlights: Vec<Value> = highlights
                            .iter()
                            .map(|highlight| {
                                let (start_line, start_char) =
                                    self.offset_to_pos16(doc, highlight.location.start);
                                let (end_line, end_char) =
                                    self.offset_to_pos16(doc, highlight.location.end);

                                json!({
                                    "range": {
                                        "start": {
                                            "line": start_line,
                                            "character": start_char,
                                        },
                                        "end": {
                                            "line": end_line,
                                            "character": end_char,
                                        },
                                    },
                                    "kind": highlight.kind as u32,
                                })
                            })
                            .collect();

                        return Ok(Some(json!(lsp_highlights)));
                    }
                }
            }
        }

        Ok(Some(json!([])))
    }

    /// Test-only references fallback provider. With the outer dispatch
    /// fallback removed (#5108), no production caller remains: dispatch is an
    /// adapter, not a fallback planner. Compiled out of production builds,
    /// mirroring `on_definition` (#5108) and `on_folding_range` (#13981).
    #[cfg(any(test, feature = "test-fallbacks"))]
    pub(crate) fn on_references(
        &self,
        params: serde_json::Value,
        request_id: Option<&Value>,
    ) -> Result<serde_json::Value, JsonRpcError> {
        let uri = params.pointer("/textDocument/uri").and_then(|v| v.as_str()).unwrap_or("");
        let line = params.pointer("/position/line").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let ch =
            params.pointer("/position/character").and_then(|v| v.as_u64()).unwrap_or(0) as usize;

        let text = self.buffer_text(uri).unwrap_or_default();
        let needle = token_under_cursor(&text, line, ch).unwrap_or_default();
        if needle.is_empty() {
            return Ok(serde_json::json!([]));
        }

        let start = Instant::now();
        let budget = ReferenceTextFallbackBudget {
            max_documents: REFERENCE_TEXT_FALLBACK_MAX_DOCUMENTS,
            max_bytes: REFERENCE_TEXT_FALLBACK_MAX_BYTES,
            deadline: start + reference_search_deadline(),
        };
        let typed_request_id = request_id.and_then(JsonRpcId::try_from_value);
        let mut receipt = ReferenceTextFallbackReceipt::default();
        let docs_snapshot = self.bounded_open_document_snapshot(
            uri,
            &text,
            &budget,
            &mut receipt,
            typed_request_id.as_ref(),
        )?;
        let out = self.search_open_document_references(
            &docs_snapshot,
            TextReferenceQuery {
                needle: &needle,
                sigil: None,
                include_declaration: true,
                package: None,
            },
            references_cap(),
        );

        Ok(serde_json::Value::Array(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::CONTENT_MODIFIED;
    use std::error::Error;

    // ── ReferencesAnsweringTier unit tests ─────────────────────────────────

    #[test]
    fn answering_tier_as_str_all_variants() -> Result<(), Box<dyn Error>> {
        assert_eq!(
            ReferencesAnsweringTier::SemanticSourceBacked.as_str(),
            "semantic_source_backed"
        );
        assert_eq!(ReferencesAnsweringTier::WorkspaceExact.as_str(), "workspace_exact");
        assert_eq!(ReferencesAnsweringTier::WorkspaceMixed.as_str(), "workspace_mixed");
        assert_eq!(ReferencesAnsweringTier::WorkspaceText.as_str(), "workspace_text");
        assert_eq!(ReferencesAnsweringTier::PartialIndex.as_str(), "partial_index");
        assert_eq!(ReferencesAnsweringTier::OpenDocumentText.as_str(), "open_document_text");
        assert_eq!(ReferencesAnsweringTier::SemanticAnalyzer.as_str(), "semantic_analyzer");
        assert_eq!(ReferencesAnsweringTier::Empty.as_str(), "empty");
        Ok(())
    }

    #[test]
    fn answering_tier_is_source_backed_only_for_semantic_source_backed()
    -> Result<(), Box<dyn Error>> {
        assert!(ReferencesAnsweringTier::SemanticSourceBacked.is_source_backed());
        assert!(!ReferencesAnsweringTier::WorkspaceExact.is_source_backed());
        assert!(!ReferencesAnsweringTier::WorkspaceMixed.is_source_backed());
        assert!(!ReferencesAnsweringTier::WorkspaceText.is_source_backed());
        assert!(!ReferencesAnsweringTier::PartialIndex.is_source_backed());
        assert!(!ReferencesAnsweringTier::OpenDocumentText.is_source_backed());
        assert!(!ReferencesAnsweringTier::SemanticAnalyzer.is_source_backed());
        assert!(!ReferencesAnsweringTier::Empty.is_source_backed());
        Ok(())
    }

    /// Exhaustive oracle for the derived receipt freshness (#14156).
    ///
    /// Every tier is listed explicitly rather than looped, so a new tier variant
    /// forces an author to state its freshness instead of inheriting a default.
    #[test]
    fn answering_tier_freshness_is_derived_from_tier_and_index_state() -> Result<(), Box<dyn Error>>
    {
        use ReferencesAnsweringTier as Tier;

        // Live-source tiers read the live open buffer and the live parsed AST, so
        // they stay fresh even when the workspace index is stale or missing.
        // `SemanticSourceBacked` is deliberately NOT in this group: it resolves its
        // facts through `workspace_index.with_semantic_queries_for_uri`, so they are
        // index-derived and must fail closed with the index.
        for index_state in ["full", "partial", "none"] {
            assert_eq!(
                Tier::OpenDocumentText.freshness(index_state),
                "fresh",
                "open-document text search reads the live buffer ({index_state})"
            );
            assert_eq!(
                Tier::SemanticAnalyzer.freshness(index_state),
                "fresh",
                "same-file semantic analysis reads the live buffer ({index_state})"
            );
        }

        // Index-backed tiers are only as current as the index behind them.
        // `SemanticSourceBacked` is included: its compiler facts are resolved
        // through the workspace index, so an index the receipt boundary has
        // revalidated away must not leave it claiming currency.
        for tier in [
            Tier::SemanticSourceBacked,
            Tier::WorkspaceExact,
            Tier::WorkspaceMixed,
            Tier::WorkspaceText,
            Tier::PartialIndex,
        ] {
            assert_eq!(
                tier.freshness("full"),
                "fresh",
                "{tier:?} over a full index is current for the request"
            );
            assert_eq!(
                tier.freshness("partial"),
                "unknown",
                "{tier:?} cannot claim currency over a partial index"
            );
            assert_eq!(
                tier.freshness("none"),
                "unknown",
                "{tier:?} cannot claim currency over a stale or absent index"
            );
        }

        // The load-bearing row: an empty answer's completeness rests on index
        // coverage, so a stale index must not be reported as a fresh "no results".
        assert_eq!(Tier::Empty.freshness("full"), "fresh");
        assert_eq!(Tier::Empty.freshness("partial"), "unknown");
        assert_eq!(
            Tier::Empty.freshness("none"),
            "unknown",
            "an empty result over a stale index must not claim freshness"
        );

        Ok(())
    }

    /// Counter-assertion for the freshness field, which is what
    /// `docs/reference/SCOREBOARD_DOCTRINE.md` asks for under "Pitfalls"
    /// ("Integrity is a discipline, not a system... one counter-assertion per
    /// scoreboard — a fixture that must yield the opposite value, so a hardcode
    /// fails"): the same tier must yield opposite values across index states,
    /// and different tiers must disagree under one index state. A hardcode of
    /// either polarity fails this test.
    #[test]
    fn answering_tier_freshness_is_not_a_constant() -> Result<(), Box<dyn Error>> {
        use ReferencesAnsweringTier as Tier;

        assert_ne!(
            Tier::WorkspaceExact.freshness("full"),
            Tier::WorkspaceExact.freshness("none"),
            "freshness must vary with index state for an index-backed tier"
        );
        assert_ne!(
            Tier::SemanticAnalyzer.freshness("none"),
            Tier::WorkspaceExact.freshness("none"),
            "freshness must vary by tier under one index state"
        );

        // Both canonical values this derivation can emit are actually reachable,
        // so neither branch is dead.
        assert_eq!(Tier::SemanticAnalyzer.freshness("none"), "fresh");
        assert_eq!(Tier::WorkspaceText.freshness("none"), "unknown");

        Ok(())
    }

    /// Every emitted value must belong to the canonical `ProviderDecisionFreshness`
    /// vocabulary (`perl-lsp-rs-core::providers::provider_decision`), so the receipt
    /// cannot drift into a private spelling.
    ///
    /// The permitted set is serialized from the real enum rather than restated
    /// here: a hand-copied list would keep passing if the canonical serde
    /// spelling were renamed, which is exactly the drift this test exists to
    /// catch.
    #[test]
    fn answering_tier_freshness_stays_in_the_canonical_vocabulary() -> Result<(), Box<dyn Error>> {
        use ReferencesAnsweringTier as Tier;
        use perl_lsp_rs_core::providers::provider_decision::ProviderDecisionFreshness;

        let canonical: Vec<String> = [
            ProviderDecisionFreshness::Fresh,
            ProviderDecisionFreshness::Stale,
            ProviderDecisionFreshness::Unknown,
            ProviderDecisionFreshness::NotApplicable,
        ]
        .iter()
        .map(|variant| {
            serde_json::to_value(variant)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .ok_or_else(|| format!("{variant:?} did not serialize to a JSON string"))
        })
        .collect::<Result<_, _>>()?;
        let canonical: Vec<&str> = canonical.iter().map(String::as_str).collect();
        let canonical = canonical.as_slice();

        for tier in [
            Tier::SemanticSourceBacked,
            Tier::WorkspaceExact,
            Tier::WorkspaceMixed,
            Tier::WorkspaceText,
            Tier::PartialIndex,
            Tier::OpenDocumentText,
            Tier::SemanticAnalyzer,
            Tier::Empty,
        ] {
            for index_state in ["full", "partial", "none"] {
                let value = tier.freshness(index_state);
                assert!(
                    canonical.contains(&value),
                    "{tier:?}/{index_state} emitted {value:?}, outside ProviderDecisionFreshness"
                );
            }
        }

        Ok(())
    }

    #[test]
    fn answering_tier_receipt_fact_source_is_tier_accurate() -> Result<(), Box<dyn Error>> {
        assert_eq!(ReferencesAnsweringTier::SemanticSourceBacked.fact_source(), "semantic_fact");
        assert_eq!(
            ReferencesAnsweringTier::SemanticSourceBacked.source_backed_state(),
            "semantic_source_backed_ast_index"
        );
        assert_eq!(
            ReferencesAnsweringTier::SemanticSourceBacked.fallback_state(1),
            "live_provider"
        );
        assert_eq!(ReferencesAnsweringTier::SemanticSourceBacked.fallback_state(0), "no_result");

        for tier in [
            ReferencesAnsweringTier::WorkspaceExact,
            ReferencesAnsweringTier::WorkspaceMixed,
            ReferencesAnsweringTier::WorkspaceText,
            ReferencesAnsweringTier::PartialIndex,
            ReferencesAnsweringTier::OpenDocumentText,
            ReferencesAnsweringTier::SemanticAnalyzer,
            ReferencesAnsweringTier::Empty,
        ] {
            assert_eq!(tier.fact_source(), "fallback", "{tier:?} must not claim semantic facts");
            assert!(
                tier.source_backed_state().ends_with("_fallback")
                    || tier.source_backed_state() == "no_references_result",
                "{tier:?} source-backed state must stay fallback-shaped"
            );
            assert_eq!(tier.fallback_state(1), "legacy_provider");
            assert_eq!(tier.fallback_state(0), "no_result");
        }
        Ok(())
    }

    #[test]
    fn source_backed_attempt_receipt_preserves_named_decline_stage() -> Result<(), Box<dyn Error>> {
        let cases = [
            (SourceBackedReferenceDecline::ByteOffsetOutOfRange, "byte_offset", false, 0, None),
            (
                SourceBackedReferenceDecline::WorkspaceIndexUnavailable,
                "workspace_index",
                false,
                0,
                None,
            ),
            (
                SourceBackedReferenceDecline::WorkspaceIndexStale,
                "workspace_index_stale",
                false,
                0,
                None,
            ),
            (
                SourceBackedReferenceDecline::SemanticQueriesUnavailableForUri,
                "semantic_queries",
                false,
                0,
                None,
            ),
            (
                SourceBackedReferenceDecline::EntityUnresolved {
                    symbol_at_found: true,
                    exact_candidate_count: 2,
                },
                "entity_resolution",
                true,
                2,
                None,
            ),
            (
                SourceBackedReferenceDecline::CutoverNotExact { result_class: "partial" },
                "cutover",
                false,
                0,
                Some("partial"),
            ),
            (
                SourceBackedReferenceDecline::DeclarationAnchorUnavailable,
                "declaration_anchor",
                false,
                0,
                None,
            ),
            (
                SourceBackedReferenceDecline::DeclarationLocationUnavailable,
                "declaration_location",
                false,
                0,
                None,
            ),
            (
                SourceBackedReferenceDecline::DeclarationLocationUriInvalid,
                "declaration_location_uri",
                false,
                0,
                None,
            ),
            (
                SourceBackedReferenceDecline::DeclarationSerializationFailed,
                "declaration_serialization",
                false,
                0,
                None,
            ),
            (
                SourceBackedReferenceDecline::InitializedLexicalGateRejected,
                "initialized_lexical_gate",
                false,
                0,
                None,
            ),
            (
                SourceBackedReferenceDecline::LexicalBindingScopeRejected,
                "lexical_binding_scope",
                false,
                0,
                None,
            ),
            (
                SourceBackedReferenceDecline::OccurrenceLocationUnavailable,
                "occurrence_location",
                false,
                0,
                None,
            ),
            (
                SourceBackedReferenceDecline::OccurrenceLocationUriInvalid,
                "occurrence_location_uri",
                false,
                0,
                None,
            ),
            (
                SourceBackedReferenceDecline::OccurrenceSerializationFailed,
                "occurrence_serialization",
                false,
                0,
                None,
            ),
            (SourceBackedReferenceDecline::EmptyExactResult, "empty_exact_result", false, 0, None),
        ];
        for (decline, stage, symbol_at_found, exact_candidate_count, cutover_result) in cases {
            let fields = SourceBackedReferenceAttempt::Declined(decline).receipt_fields();
            assert!(fields.attempted);
            assert_eq!(fields.outcome, "declined");
            assert_eq!(fields.decline_stage, Some(stage));
            assert_eq!(fields.symbol_at_found, symbol_at_found);
            assert_eq!(fields.exact_candidate_count, exact_candidate_count);
            assert_eq!(fields.cutover_result, cutover_result);
        }

        let fields = SourceBackedReferenceAttempt::Exact(Vec::new()).receipt_fields();
        assert!(fields.attempted);
        assert_eq!(fields.outcome, "exact");
        assert_eq!(fields.decline_stage, None);
        assert_eq!(fields.cutover_result, Some("exact"));
        Ok(())
    }

    #[test]
    fn classify_combined_tier_by_counts() -> Result<(), Box<dyn Error>> {
        // Both index and text contributed → WorkspaceMixed (heuristic augmentation visible)
        assert_eq!(classify_combined_tier(3, 2), ReferencesAnsweringTier::WorkspaceMixed);
        // Index only → WorkspaceExact (pure index answer)
        assert_eq!(classify_combined_tier(5, 0), ReferencesAnsweringTier::WorkspaceExact);
        // Text only → WorkspaceText (pure text-search answer)
        assert_eq!(classify_combined_tier(0, 4), ReferencesAnsweringTier::WorkspaceText);
        // Neither (degenerate empty call) → WorkspaceText
        assert_eq!(classify_combined_tier(0, 0), ReferencesAnsweringTier::WorkspaceText);
        Ok(())
    }

    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    #[test]
    fn source_backed_references_gate_only_opens_declaration_excluding_variables()
    -> Result<(), Box<dyn Error>> {
        assert!(
            may_use_source_backed_references(false, true),
            "subroutine references keep the existing includeDeclaration=true source-backed path"
        );
        assert!(
            may_use_source_backed_references(true, false),
            "P8 lexical references promotion is limited to includeDeclaration=false"
        );
        assert!(
            !may_use_source_backed_references(true, true),
            "declaration-including lexical references must keep the fallback cascade"
        );
        Ok(())
    }

    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    #[test]
    fn initialized_lexical_gate_requires_assignment_on_declaration_line()
    -> Result<(), Box<dyn Error>> {
        assert!(line_has_initialized_lexical_declaration("my $value = 1;", '$', "value"));
        assert!(line_has_initialized_lexical_declaration("state $value = 1;", '$', "value"));
        assert!(
            !line_has_initialized_lexical_declaration("my $value;", '$', "value"),
            "bare lexical declarations stay outside the selected P8 slice"
        );
        assert!(
            !line_has_initialized_lexical_declaration("my $other = $value;", '$', "value"),
            "RHS usages do not make the target variable's declaration initialized"
        );
        Ok(())
    }

    #[cfg(feature = "workspace")]
    fn make_document_index_stale(
        server: &crate::runtime::LspServer,
        uri: &str,
        text: &str,
    ) -> Result<(), Box<dyn Error>> {
        server.test_apply_did_open(uri, text, 1)?;
        server.test_index_file_in_building_state(uri, text).map_err(std::io::Error::other)?;
        server.test_simulate_indexing_complete();
        server.test_replace_document_without_index(uri, text, 2).map_err(std::io::Error::other)?;

        assert!(
            server.workspace_index_stale_for_document(uri),
            "test setup must leave the open document newer than the workspace index"
        );

        Ok(())
    }

    /// Regression (#5016 item 2): cross-file references must not use the
    /// workspace semantic tier while an unrelated open document is ahead of
    /// the indexed snapshot.
    #[cfg(feature = "workspace")]
    #[test]
    fn references_skip_semantic_tier_when_unrelated_open_document_is_stale()
    -> Result<(), Box<dyn Error>> {
        let server = crate::runtime::LspServer::default();
        let source_uri = "file:///workspace/reference-source.pl";
        let unrelated_uri = "file:///workspace/reference-unrelated.pl";
        let source_text = "package ReferenceSource;\nsub target { return 1; }\ntarget();\n";
        let unrelated_v1 = "package ReferenceUnrelated;\nsub helper {}\n";
        let unrelated_v2 = "package ReferenceUnrelated;\nsub renamed {}\n";

        server.test_apply_did_open(source_uri, source_text, 1)?;
        server.test_apply_did_open(unrelated_uri, unrelated_v1, 1)?;
        server
            .test_index_file_in_building_state(source_uri, source_text)
            .map_err(std::io::Error::other)?;
        server
            .test_index_file_in_building_state(unrelated_uri, unrelated_v1)
            .map_err(std::io::Error::other)?;
        server.test_simulate_indexing_complete();

        let params = || {
            json!({
                "textDocument": { "uri": source_uri, "version": 1 },
                "position": { "line": 2, "character": 1 },
                "context": { "includeDeclaration": false }
            })
        };
        server.test_handle_references(Some(params()))?;
        let fresh = server
            .handle_execute_command(Some(json!({
                "command": "perl.explainProviderDecision",
                "arguments": [{"provider": "references"}]
            })))?
            .ok_or("missing fresh references receipt")?;
        assert_eq!(
            fresh
                .get("request_receipt")
                .and_then(|receipt| receipt.get("index_state"))
                .and_then(Value::as_str),
            Some("full"),
            "fresh references request should observe the full index: {fresh:?}"
        );

        server
            .test_replace_document_without_index(unrelated_uri, unrelated_v2, 2)
            .map_err(std::io::Error::other)?;
        assert!(server.workspace_index_stale_for_any_open_document());

        server.test_handle_references(Some(params()))?;
        let stale = server
            .handle_execute_command(Some(json!({
                "command": "perl.explainProviderDecision",
                "arguments": [{"provider": "references"}]
            })))?
            .ok_or("missing stale references receipt")?;
        assert_eq!(
            stale
                .get("request_receipt")
                .and_then(|receipt| receipt.get("index_state"))
                .and_then(Value::as_str),
            Some("none"),
            "unrelated stale open document must disable cross-file index access: {stale:?}"
        );

        Ok(())
    }

    #[test]
    fn reference_text_declaration_authority_requires_current_matching_clean_parse()
    -> Result<(), Box<dyn Error>> {
        let output = std::sync::Arc::new(parking_lot::Mutex::new(
            Box::new(std::io::sink()) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);
        let uri = "file:///C:/declaration-authority.pl";
        let source = "package Outer;\nsub mark {}\n";
        server.test_apply_did_open(uri, source, 1)?;
        let query = TextReferenceQuery {
            needle: "mark",
            sigil: None,
            package: Some("Outer"),
            include_declaration: false,
        };
        let clean = vec![(uri.to_owned(), source.to_owned())];
        assert!(server.search_open_document_references(&clean, query, 10).is_empty());
        // A different source must not borrow the open buffer's old byte anchors.
        let different = vec![(uri.to_owned(), format!("\n{source}"))];
        assert_eq!(server.search_open_document_references(&different, query, 10).len(), 1);
        let broken_uri = "file:///broken-declaration.pl";
        let broken = "package Outer;\nsub mark {\n";
        server.test_apply_did_open(broken_uri, broken, 1)?;
        {
            let documents = server.documents_guard();
            let parsed = documents
                .get(broken_uri)
                .and_then(|doc| doc.current_parsed())
                .ok_or("missing current parse")?;
            assert!(!parsed.parse_errors().is_empty());
        }
        let broken_docs = vec![(broken_uri.to_owned(), broken.to_owned())];
        assert_eq!(server.search_open_document_references(&broken_docs, query, 10).len(), 1);
        Ok(())
    }

    // ── Handler trace tests (--lib reachable) ────────────────────────────

    #[cfg(feature = "workspace")]
    #[test]
    fn partial_index_result_marks_zero_deadline_before_success() -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;
        use perl_workspace::workspace_index::{
            IndexCoordinator, SourceCommit, SourceCommitOutcome,
        };
        use std::num::NonZeroU32;
        use std::sync::Arc;
        use std::time::Duration;

        let mut server = LspServer::default();
        let uri = "file:///partial-index-deadline.pl";
        let text = "my $target = 1;\n$target++;\nprint $target;\n";
        server.test_apply_did_open(uri, text, 1)?;

        // didOpen promotes the normal coordinator to Ready in this unit-test
        // environment. Replace it after open with a seeded Building coordinator
        // so the partial index has real matches and passes the stale-index gate.
        let coordinator = Arc::new(IndexCoordinator::new());
        let generation = {
            let documents = server.documents.lock();
            documents
                .values()
                .next()
                .and_then(|doc| NonZeroU32::new(doc.current_generation()))
                .ok_or("opened document has no accepted generation")?
        };
        let commit = coordinator.index().index_live_file(
            url::Url::parse(uri)?,
            text.to_owned(),
            SourceCommit::new(generation),
        );
        assert_eq!(commit, SourceCommitOutcome::Accepted);
        server.index_coordinator = Some(coordinator);
        assert!(matches!(route_index_access(server.coordinator()), IndexAccessMode::Partial(_)));

        let outcome = server.handle_references_inner(
            Some(json!({
                "textDocument": {"uri": uri},
                "position": {"line": 0, "character": 5},
                "context": {"includeDeclaration": true}
            })),
            None,
            Duration::ZERO,
        )?;
        assert_eq!(outcome.1, ReferencesAnsweringTier::PartialIndex);
        assert_eq!(outcome.2, "partial");
        assert!(outcome.3 > 0, "seeded partial index must have candidate references");
        assert!(outcome.7.deadline_exhausted);
        assert_eq!(
            outcome.7.fallback_reason.as_deref(),
            Some("reference_scan_deadline_before_partial_index_result")
        );
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn bounded_reference_snapshot_marks_deadline_before_scan() -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);
        let current_uri = "file:///deadline-before-snapshot.pl";
        server.test_apply_did_open(current_uri, "my $target = 1;", 1)?;
        let budget = ReferenceTextFallbackBudget {
            max_documents: 128,
            max_bytes: REFERENCE_TEXT_FALLBACK_MAX_BYTES,
            deadline: Instant::now(),
        };
        let mut receipt = ReferenceTextFallbackReceipt::default();
        let snapshot = server.bounded_open_document_snapshot(
            current_uri,
            "my $target = 1;",
            &budget,
            &mut receipt,
            None,
        )?;
        if !snapshot.is_empty()
            || !receipt.deadline_exhausted
            || receipt.budget_exhausted
            || receipt.fallback_completeness != "partial"
        {
            return Err(format!("deadline-only snapshot was not recorded: {receipt:?}").into());
        }
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn bounded_reference_snapshot_marks_deadline_during_scan() -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;
        use std::time::Duration;

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);
        let current_uri = "file:///deadline-during-snapshot.pl";
        server.test_apply_did_open(current_uri, "my $target = 1;", 1)?;
        server.test_apply_did_open("file:///other-deadline.pl", "$target++;", 1)?;
        let budget = ReferenceTextFallbackBudget {
            max_documents: 128,
            max_bytes: REFERENCE_TEXT_FALLBACK_MAX_BYTES,
            deadline: Instant::now() + Duration::from_secs(1),
        };
        let mut checks = 0;
        let mut receipt = ReferenceTextFallbackReceipt::default();
        let snapshot = server.bounded_open_document_snapshot_with_deadline_check(
            current_uri,
            "my $target = 1;",
            &budget,
            &mut receipt,
            None,
            &mut || {
                checks += 1;
                checks > 1
            },
        )?;
        if snapshot.len() != 1
            || checks != 2
            || !receipt.deadline_exhausted
            || receipt.budget_exhausted
            || receipt.scanned_documents != 1
            || receipt.fallback_reason.as_deref() != Some("reference_scan_deadline_during_snapshot")
        {
            return Err(format!("mid-snapshot deadline was not recorded: {receipt:?}").into());
        }
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn bounded_reference_snapshot_is_deterministic_and_respects_budgets()
    -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;
        use std::time::Duration;

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);
        let current_uri = "file:///current.pl";
        server.test_apply_did_open(current_uri, "cur", 1)?;
        server.test_apply_did_open("file:///b.pl", "bb", 1)?;
        server.test_apply_did_open("file:///a.pl", "a", 1)?;

        let budget = ReferenceTextFallbackBudget {
            max_documents: 2,
            max_bytes: 4,
            deadline: Instant::now() + Duration::from_secs(1),
        };
        let mut receipt = ReferenceTextFallbackReceipt::default();
        let snapshot = server.bounded_open_document_snapshot(
            current_uri,
            "cur",
            &budget,
            &mut receipt,
            None,
        )?;

        let uris = snapshot.iter().map(|(uri, _)| uri.as_str()).collect::<Vec<_>>();
        if uris != [current_uri, "file:///a.pl"] {
            return Err(format!("unexpected deterministic snapshot order: {uris:?}").into());
        }
        if receipt.scanned_documents != 2 || receipt.scanned_bytes != 4 {
            return Err(format!(
                "unexpected scan accounting: documents={}, bytes={}",
                receipt.scanned_documents, receipt.scanned_bytes
            )
            .into());
        }
        if receipt.scan_budget_documents != budget.max_documents
            || receipt.scan_budget_bytes != budget.max_bytes
        {
            return Err(format!(
                "receipt budget did not match enforcement: documents={}, bytes={}",
                receipt.scan_budget_documents, receipt.scan_budget_bytes
            )
            .into());
        }
        if !receipt.budget_exhausted || receipt.fallback_completeness != "partial" {
            return Err(format!(
                "budget exhaustion was not recorded: exhausted={}, completeness={}",
                receipt.budget_exhausted, receipt.fallback_completeness
            )
            .into());
        }

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn bounded_reference_snapshot_accumulates_across_fallback_passes() -> Result<(), Box<dyn Error>>
    {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;
        use std::time::Duration;

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);
        let current_uri = "file:///current-accumulated.pl";
        server.test_apply_did_open(current_uri, "cur", 1)?;
        server.test_apply_did_open("file:///a-accumulated.pl", "a", 1)?;

        let budget = ReferenceTextFallbackBudget {
            max_documents: 3,
            max_bytes: 8,
            deadline: Instant::now() + Duration::from_secs(1),
        };
        let mut receipt = ReferenceTextFallbackReceipt::default();
        server.bounded_open_document_snapshot(current_uri, "cur", &budget, &mut receipt, None)?;
        server.bounded_open_document_snapshot(current_uri, "cur", &budget, &mut receipt, None)?;

        if receipt.scanned_documents != 3 || receipt.scanned_bytes != 7 {
            return Err(format!(
                "repeated fallback pass exceeded or reset accounting: documents={}, bytes={}",
                receipt.scanned_documents, receipt.scanned_bytes
            )
            .into());
        }
        if receipt.scan_budget_documents != budget.max_documents
            || receipt.scan_budget_bytes != budget.max_bytes
            || !receipt.budget_exhausted
            || receipt.fallback_completeness != "partial"
        {
            return Err(format!(
                "repeated fallback budget receipt was incomplete: documents={}, bytes={}, exhausted={}, completeness={}",
                receipt.scan_budget_documents,
                receipt.scan_budget_bytes,
                receipt.budget_exhausted,
                receipt.fallback_completeness
            )
            .into());
        }

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn bounded_reference_snapshot_accounts_for_live_document_length() -> Result<(), Box<dyn Error>>
    {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;
        use std::time::Duration;

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);
        let current_uri = "file:///current-live-length.pl";
        server.test_apply_did_open(current_uri, "cur", 1)?;
        server.test_apply_did_open("file:///b-live-length.pl", "b", 1)?;
        server.test_apply_did_change("file:///b-live-length.pl", "bbbb", 2)?;
        server.test_apply_did_open("file:///a-live-length.pl", "a", 1)?;

        let budget = ReferenceTextFallbackBudget {
            max_documents: 3,
            max_bytes: 4,
            deadline: Instant::now() + Duration::from_secs(1),
        };
        let mut receipt = ReferenceTextFallbackReceipt::default();
        let snapshot = server.bounded_open_document_snapshot(
            current_uri,
            "cur",
            &budget,
            &mut receipt,
            None,
        )?;

        let uris = snapshot.iter().map(|(uri, _)| uri.as_str()).collect::<Vec<_>>();
        if uris != [current_uri, "file:///a-live-length.pl"] {
            return Err(format!("snapshot ignored the live document length: {uris:?}").into());
        }
        if receipt.scanned_documents != 2
            || receipt.scanned_bytes != 4
            || !receipt.budget_exhausted
            || receipt.fallback_completeness != "partial"
        {
            return Err(format!(
                "live-length budget accounting was incomplete: documents={}, bytes={}, exhausted={}, completeness={}",
                receipt.scanned_documents,
                receipt.scanned_bytes,
                receipt.budget_exhausted,
                receipt.fallback_completeness
            )
            .into());
        }

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn bounded_reference_snapshot_stops_on_cancellation() -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;
        use std::time::Duration;

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);
        let current_uri = "file:///cancelled.pl";
        server.test_apply_did_open(current_uri, "cur", 1)?;
        let request_id = JsonRpcId::Integer(4046);
        server.cancel_mark(&request_id);

        let budget = ReferenceTextFallbackBudget {
            max_documents: 128,
            max_bytes: REFERENCE_TEXT_FALLBACK_MAX_BYTES,
            deadline: Instant::now() + Duration::from_secs(1),
        };
        let mut receipt = ReferenceTextFallbackReceipt::default();
        let error = server
            .bounded_open_document_snapshot(
                current_uri,
                "cur",
                &budget,
                &mut receipt,
                Some(&request_id),
            )
            .err()
            .ok_or("cancelled snapshot unexpectedly succeeded")?;

        if error.code != REQUEST_CANCELLED
            || !receipt.cancellation_observed
            || receipt.fallback_completeness != "cancelled"
        {
            return Err(format!(
                "cancellation receipt was incomplete: code={}, observed={}, completeness={}",
                error.code, receipt.cancellation_observed, receipt.fallback_completeness
            )
            .into());
        }

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn legacy_reference_fallback_respects_document_cap() -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);
        let current_uri = "file:///current-legacy-fallback.pl";
        server.test_apply_did_open(current_uri, "target\n", 1)?;
        for index in 0..127 {
            server.test_apply_did_open(
                &format!("file:///{index:03}-legacy-filler.pl"),
                "other\n",
                1,
            )?;
        }
        let late_uri = "file:///999-legacy-late.pl";
        server.test_apply_did_open(late_uri, "target\n", 1)?;

        let result = server.on_references(
            json!({
                "textDocument": {"uri": current_uri},
                "position": {"line": 0, "character": 2}
            }),
            None,
        )?;
        let locations = result.as_array().ok_or("legacy fallback did not return an array")?;
        if locations.iter().any(|location| location["uri"] == late_uri) {
            return Err("legacy fallback scanned beyond the bounded document set".into());
        }
        if locations.iter().all(|location| location["uri"] != current_uri) {
            return Err("legacy fallback did not retain the current document".into());
        }
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn handle_references_records_none_index_state_when_open_document_index_is_stale()
    -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);
        let uri = "file:///test/stale-references.pl";
        let text = "my $value = 1;\nmy $other = $value;\n";

        make_document_index_stale(&server, uri, text)?;

        server.test_handle_references(Some(serde_json::json!({
            "textDocument": {"uri": uri, "version": 2},
            "position": {"line": 0, "character": 3},
            "context": {"includeDeclaration": true}
        })))?;

        let explanation = server
            .handle_execute_command(Some(serde_json::json!({
                "command": "perl.explainProviderDecision",
                "arguments": [{"provider": "references"}]
            })))?
            .ok_or("missing explain-provider-decision response")?;
        let receipt = explanation
            .get("request_receipt")
            .and_then(serde_json::Value::as_object)
            .ok_or("missing request_receipt")?;

        assert_eq!(
            receipt.get("index_state").and_then(serde_json::Value::as_str),
            Some("none"),
            "stale current-document index must downgrade references index access"
        );

        Ok(())
    }

    /// A full index that produces no references must survive to the receipt as
    /// `full`/`fresh`, not be reported as an absent index (#14156).
    ///
    /// The terminal no-result return previously hard-coded `index_state` to
    /// `"none"`, so an empty answer looked identical whether the workspace index
    /// was complete or missing. Both requests here run against the same server
    /// and the same healthy index: one resolves references, one does not, and the
    /// index state must be `"full"` for both. This is also what makes the
    /// `Empty`/`"full"` row of the freshness oracle production-reachable rather
    /// than a rule that no request can exercise.
    #[cfg(feature = "workspace")]
    #[test]
    fn handle_references_preserves_full_index_state_through_the_empty_tier()
    -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);
        let uri = "file:///test/full-index-empty.pl";
        let text = "my $value = 1;\nmy $other = $value;\n";

        server.test_handle_did_open(Some(serde_json::json!({
            "textDocument": {"uri": uri, "languageId": "perl", "version": 1, "text": text}
        })))?;

        let receipt_for = |character: u32| -> Result<serde_json::Value, Box<dyn Error>> {
            server.test_handle_references(Some(serde_json::json!({
                "textDocument": {"uri": uri, "version": 1},
                "position": {"line": 0, "character": character},
                "context": {"includeDeclaration": true}
            })))?;
            let explanation = server
                .handle_execute_command(Some(serde_json::json!({
                    "command": "perl.explainProviderDecision",
                    "arguments": [{"provider": "references"}]
                })))?
                .ok_or("missing explain-provider-decision response")?;
            explanation
                .get("request_receipt")
                .cloned()
                .ok_or_else(|| "missing request_receipt".into())
        };

        // Establishes that this server really does have a full workspace index:
        // an index-backed tier answers and reports it.
        let answered = receipt_for(5)?;
        assert_eq!(
            answered.get("index_state").and_then(serde_json::Value::as_str),
            Some("full"),
            "the fixture server has a full workspace index"
        );
        assert_eq!(answered.get("freshness").and_then(serde_json::Value::as_str), Some("fresh"));

        // Same server, same index, a position that resolves nothing. The empty
        // answer must not claim the index was absent.
        let empty = receipt_for(0)?;
        assert_eq!(empty.get("answering_tier").and_then(serde_json::Value::as_str), Some("empty"));
        assert_eq!(empty.get("result_count").and_then(serde_json::Value::as_u64), Some(0));
        assert_eq!(
            empty.get("index_state").and_then(serde_json::Value::as_str),
            Some("full"),
            "an empty answer must report the index state actually observed"
        );
        assert_eq!(
            empty.get("freshness").and_then(serde_json::Value::as_str),
            Some("fresh"),
            "an empty answer over a complete index is a current, trustworthy negative"
        );

        Ok(())
    }

    /// A document edit after index routing must invalidate a captured full state
    /// before the decision receipt is written. The two cases exercise both
    /// index-backed results and the terminal empty tier; neither relies on a
    /// timing race because the edit is inserted between the inner route and the
    /// production receipt writer (#14163).
    #[cfg(feature = "workspace")]
    #[test]
    fn handle_references_revalidates_index_state_after_open_document_edit()
    -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;

        fn run_after_edit(
            server: &LspServer,
            params: serde_json::Value,
            text: &str,
        ) -> Result<serde_json::Value, Box<dyn Error>> {
            let trace_context = LspServer::references_decision_trace_context(Some(&params))?;
            let (
                result,
                tier,
                index_state,
                index_result_count,
                text_result_count,
                latency_us,
                source_backed_attempt,
                fallback_receipt,
            ) = server.handle_references_inner(Some(params), None, reference_search_deadline())?;

            assert_eq!(index_state, "full", "the request must route through the full index first");
            server
                .test_replace_document_without_index(
                    "file:///test/edit-after-reference-routing.pl",
                    text,
                    2,
                )
                .map_err(std::io::Error::other)?;
            assert!(server.workspace_index_stale_for_any_open_document());

            server.record_references_provider_decision_trace(
                trace_context.as_ref(),
                None,
                result.as_ref(),
                tier,
                index_state,
                index_result_count,
                text_result_count,
                latency_us,
                source_backed_attempt.as_ref(),
                &fallback_receipt,
            );

            server
                .handle_execute_command(Some(serde_json::json!({
                    "command": "perl.explainProviderDecision",
                    "arguments": [{"provider": "references"}]
                })))?
                .ok_or_else(|| "missing explain-provider-decision response".into())
        }

        let text = "my $value = 1;\nmy $other = $value;\n";
        let uri = "file:///test/edit-after-reference-routing.pl";

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);
        server.test_apply_did_open(uri, text, 1)?;
        let indexed = server.handle_references_inner(
            Some(serde_json::json!({
                "textDocument": {"uri": uri, "version": 1},
                "position": {"line": 0, "character": 5},
                "context": {"includeDeclaration": true}
            })),
            None,
            reference_search_deadline(),
        )?;
        assert_eq!(indexed.2, "full");
        assert!(
            matches!(
                indexed.1,
                ReferencesAnsweringTier::WorkspaceExact
                    | ReferencesAnsweringTier::WorkspaceMixed
                    | ReferencesAnsweringTier::WorkspaceText
            ),
            "expected an index-backed answer before the edit, got {:?}",
            indexed.1
        );

        let indexed_receipt = run_after_edit(
            &server,
            serde_json::json!({
                "textDocument": {"uri": uri, "version": 1},
                "position": {"line": 0, "character": 5},
                "context": {"includeDeclaration": true}
            }),
            text,
        )?;
        let indexed_receipt = indexed_receipt
            .get("request_receipt")
            .and_then(serde_json::Value::as_object)
            .ok_or("missing index-backed request receipt")?;
        assert_eq!(
            indexed_receipt.get("index_state").and_then(serde_json::Value::as_str),
            Some("none"),
            "an edit after routing must invalidate the captured full index state"
        );
        assert_eq!(
            indexed_receipt.get("freshness").and_then(serde_json::Value::as_str),
            Some("unknown"),
            "an index-backed receipt must fail closed after a concurrent edit"
        );

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);
        server.test_apply_did_open(uri, text, 1)?;
        let empty_receipt = run_after_edit(
            &server,
            serde_json::json!({
                "textDocument": {"uri": uri, "version": 1},
                "position": {"line": 0, "character": 0},
                "context": {"includeDeclaration": true}
            }),
            text,
        )?;
        let empty_receipt = empty_receipt
            .get("request_receipt")
            .and_then(serde_json::Value::as_object)
            .ok_or("missing empty request receipt")?;
        assert_eq!(
            empty_receipt.get("answering_tier").and_then(serde_json::Value::as_str),
            Some("empty")
        );
        assert_eq!(
            empty_receipt.get("index_state").and_then(serde_json::Value::as_str),
            Some("none"),
            "an edit after routing must invalidate the empty receipt's full state"
        );
        assert_eq!(
            empty_receipt.get("freshness").and_then(serde_json::Value::as_str),
            Some("unknown"),
            "an empty receipt must fail closed after a concurrent edit"
        );

        Ok(())
    }

    /// End-to-end counter-assertion that the receipt's `freshness` is wired to the
    /// derivation rather than emitted as a literal (#14156).
    ///
    /// Both requests run against the *same* server with the *same* stale index, so
    /// `index_state` is `"none"` for both and the only thing that differs is which
    /// tier answered. A hardcoded `"fresh"` fails the empty case; a hardcoded
    /// `"unknown"`, or a derivation keyed on `index_state` alone, fails the
    /// semantic-analyzer case.
    #[cfg(feature = "workspace")]
    #[test]
    fn handle_references_derives_receipt_freshness_from_the_answering_tier()
    -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);
        let uri = "file:///test/freshness-references.pl";
        let text = "my $value = 1;\nmy $other = $value;\n";

        make_document_index_stale(&server, uri, text)?;

        let receipt_for = |character: u32| -> Result<serde_json::Value, Box<dyn Error>> {
            server.test_handle_references(Some(serde_json::json!({
                "textDocument": {"uri": uri, "version": 2},
                "position": {"line": 0, "character": character},
                "context": {"includeDeclaration": true}
            })))?;
            let explanation = server
                .handle_execute_command(Some(serde_json::json!({
                    "command": "perl.explainProviderDecision",
                    "arguments": [{"provider": "references"}]
                })))?
                .ok_or("missing explain-provider-decision response")?;
            explanation
                .get("request_receipt")
                .cloned()
                .ok_or_else(|| "missing request_receipt".into())
        };

        // Cursor on `$value`: the same-file semantic analyzer answers from the live
        // open buffer, so the answer really is current despite the stale index.
        let live = receipt_for(5)?;
        assert_eq!(
            live.get("index_state").and_then(serde_json::Value::as_str),
            Some("none"),
            "the index is stale for this document"
        );
        assert_eq!(
            live.get("answering_tier").and_then(serde_json::Value::as_str),
            Some("semantic_analyzer")
        );
        assert_eq!(
            live.get("freshness").and_then(serde_json::Value::as_str),
            Some("fresh"),
            "an answer read from the live buffer is current for the request"
        );

        // Cursor on the `my` keyword: no tier resolves a symbol, so the receipt
        // reports an empty result. That "no references" claim is only as complete
        // as the workspace index behind it, which is stale here — so it must not be
        // reported as fresh. This is the row that was previously a lie.
        let empty = receipt_for(0)?;
        assert_eq!(
            empty.get("index_state").and_then(serde_json::Value::as_str),
            Some("none"),
            "the same stale index backs both requests"
        );
        assert_eq!(empty.get("answering_tier").and_then(serde_json::Value::as_str), Some("empty"));
        assert_eq!(
            empty.get("result_count").and_then(serde_json::Value::as_u64),
            Some(0),
            "the empty tier returned no locations"
        );
        assert_eq!(
            empty.get("freshness").and_then(serde_json::Value::as_str),
            Some("unknown"),
            "an empty answer over a stale index must not claim freshness"
        );

        assert_ne!(
            live.get("freshness"),
            empty.get("freshness"),
            "freshness must discriminate between the two tiers under one index state"
        );

        Ok(())
    }

    #[test]
    fn handle_references_inner_call_presence_observer_rejects_stale_request_version()
    -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;

        let server = LspServer::new();
        let uri = "file:///test/references-version.pl";
        let text = "my $value = 1;\nmy $other = $value;\n";

        server.test_apply_did_open(uri, text, 3)?;

        let err = match server.test_handle_references(Some(serde_json::json!({
            "textDocument": {"uri": uri, "version": 2},
            "position": {"line": 0, "character": 3},
            "context": {"includeDeclaration": true}
        }))) {
            Ok(value) => return Err(format!("expected stale-version error, got {value:?}").into()),
            Err(err) => err,
        };

        assert_eq!(
            err.code, CONTENT_MODIFIED,
            "references request with stale textDocument.version must hit ensure_latest"
        );
        assert_eq!(
            err.message, "Document changed before request executed",
            "references stale-version rejection must preserve the ContentModified payload"
        );

        Ok(())
    }

    #[test]
    fn handle_references_workspace_variable_answering_tier_in_trace() -> Result<(), Box<dyn Error>>
    {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);

        // Open a document with a known local scalar variable; after didOpen the
        // workspace index contains the file so the cascade uses a workspace tier.
        let uri = "file:///test/scalar.pl";
        let text = "my $value = 1;\nmy $other = $value;\n";
        server.test_apply_did_open(uri, text, 1)?;

        // Position cursor on the `$` sigil of `$value` on line 0
        let params = serde_json::json!({
            "textDocument": {"uri": uri},
            "position": {"line": 0, "character": 3},
            "context": {"includeDeclaration": true}
        });
        server.test_handle_references(Some(params))?;

        // Read back the trace via explain_provider_decision
        let explanation = server
            .handle_execute_command(Some(serde_json::json!({
                "command": "perl.explainProviderDecision",
                "arguments": [{"provider": "references"}]
            })))?
            .ok_or("missing explain-provider-decision response")?;
        let receipt = explanation
            .get("request_receipt")
            .and_then(serde_json::Value::as_object)
            .ok_or("missing request_receipt")?;

        // `answering_tier` must be present in the trace (the exact tier depends
        // on workspace index state; what matters is the field is emitted and
        // `source_backed` is accurate — `$value` is not compiler-source-backed).
        let tier = receipt
            .get("answering_tier")
            .and_then(serde_json::Value::as_str)
            .ok_or("answering_tier field missing from references trace")?;
        assert!(!tier.is_empty(), "answering_tier must be a non-empty string; got {tier:?}");
        assert_eq!(
            receipt.get("source_backed").and_then(serde_json::Value::as_bool),
            Some(false),
            "lexical $value must not be source_backed"
        );
        // index_state and latency_us must be present (new fields from CORRECTION v2)
        let index_state = receipt
            .get("index_state")
            .and_then(serde_json::Value::as_str)
            .ok_or("index_state field missing from references trace")?;
        assert!(
            ["full", "partial", "none"].contains(&index_state),
            "index_state must be full|partial|none; got {index_state:?}"
        );
        assert!(
            receipt.get("latency_us").and_then(serde_json::Value::as_u64).is_some(),
            "latency_us field must be present and numeric"
        );
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn handle_references_lexical_variable_without_declaration_uses_source_backed_tier()
    -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);

        let uri = "file:///test/scalar-no-decl.pl";
        let text = "my $value = 1;\nmy $other = $value;\n";
        server.test_apply_did_open(uri, text, 1)?;

        let params = serde_json::json!({
            "textDocument": {"uri": uri},
            "position": {"line": 1, "character": 12},
            "context": {"includeDeclaration": false}
        });
        let result = server.test_handle_references(Some(params))?;

        let explanation = server
            .handle_execute_command(Some(serde_json::json!({
                "command": "perl.explainProviderDecision",
                "arguments": [{"provider": "references"}]
            })))?
            .ok_or("missing explain-provider-decision response")?;
        let receipt = explanation
            .get("request_receipt")
            .and_then(serde_json::Value::as_object)
            .ok_or("missing request_receipt")?;

        assert_eq!(
            receipt.get("answering_tier").and_then(serde_json::Value::as_str),
            Some("semantic_source_backed"),
            "includeDeclaration=false lexical references must use the P8 source-backed tier"
        );
        assert_eq!(
            receipt.get("source_backed").and_then(serde_json::Value::as_bool),
            Some(true),
            "P8 lexical references result must be recorded as source-backed"
        );
        assert_eq!(
            receipt.get("source_backed_attempted").and_then(serde_json::Value::as_bool),
            Some(true),
            "source-backed lexical references must record an attempted semantic path"
        );
        assert_eq!(
            receipt.get("source_backed_outcome").and_then(serde_json::Value::as_str),
            Some("exact"),
            "source-backed lexical references must record the exact attempt outcome"
        );
        assert_eq!(
            receipt.get("scanned_documents").and_then(serde_json::Value::as_u64),
            Some(0),
            "source-backed exact references must not scan open documents"
        );
        assert_eq!(
            receipt.get("scanned_bytes").and_then(serde_json::Value::as_u64),
            Some(0),
            "source-backed exact references must not clone fallback text"
        );
        assert_eq!(
            receipt.get("fallback_completeness").and_then(serde_json::Value::as_str),
            Some("not_attempted"),
            "source-backed exact references must identify fallback as unused"
        );
        assert_eq!(
            receipt.get("source_backed_decline_stage"),
            Some(&serde_json::Value::Null),
            "exact source-backed references must not report a decline stage"
        );
        assert_eq!(
            receipt.get("include_declaration").and_then(serde_json::Value::as_bool),
            Some(false),
            "provider trace must record includeDeclaration=false"
        );

        let locations = result
            .as_ref()
            .and_then(serde_json::Value::as_array)
            .ok_or("textDocument/references must return an array")?;
        if locations.is_empty() {
            return Err("P8 lexical references cutover must return at least one usage".into());
        }
        for location in locations {
            let line = location
                .pointer("/range/start/line")
                .and_then(serde_json::Value::as_u64)
                .ok_or("missing location start line")?;
            if line == 0 {
                return Err(format!(
                    "includeDeclaration=false must not return declaration location: {locations:?}"
                )
                .into());
            }
        }

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn handle_references_bare_lexical_without_initializer_keeps_fallback_tier()
    -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);

        let uri = "file:///test/scalar-bare-decl.pl";
        let text = "my $value;\n$value = 1;\n";
        server.test_apply_did_open(uri, text, 1)?;

        let params = serde_json::json!({
            "textDocument": {"uri": uri},
            "position": {"line": 1, "character": 1},
            "context": {"includeDeclaration": false}
        });
        server.test_handle_references(Some(params))?;

        let explanation = server
            .handle_execute_command(Some(serde_json::json!({
                "command": "perl.explainProviderDecision",
                "arguments": [{"provider": "references"}]
            })))?
            .ok_or("missing explain-provider-decision response")?;
        let receipt = explanation
            .get("request_receipt")
            .and_then(serde_json::Value::as_object)
            .ok_or("missing request_receipt")?;

        assert_ne!(
            receipt.get("answering_tier").and_then(serde_json::Value::as_str),
            Some("semantic_source_backed"),
            "bare lexical declarations are not in the selected initialized P8 slice"
        );
        assert_eq!(
            receipt.get("source_backed").and_then(serde_json::Value::as_bool),
            Some(false),
            "bare lexical fallback must not be recorded as source-backed"
        );
        assert_eq!(
            receipt.get("source_backed_attempted").and_then(serde_json::Value::as_bool),
            Some(true),
            "eligible bare lexical requests must record the attempted semantic path"
        );
        assert_eq!(
            receipt.get("source_backed_outcome").and_then(serde_json::Value::as_str),
            Some("declined"),
            "bare lexical requests must expose the semantic decline rather than generic None"
        );
        assert_eq!(
            receipt.get("source_backed_decline_stage").and_then(serde_json::Value::as_str),
            Some("initialized_lexical_gate"),
            "bare lexical requests must identify the initialized lexical gate as first failure"
        );

        Ok(())
    }

    #[test]
    fn handle_references_empty_tier_when_cursor_on_whitespace() -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);

        let uri = "file:///test/whitespace.pl";
        // A blank line — cursor on it yields no token so no workspace lookup and
        // no semantic references → Empty tier.
        let text = "my $x = 1;\n\nmy $y = $x;\n";
        server.test_apply_did_open(uri, text, 1)?;

        // Position cursor on the blank line (line 1, character 0)
        let params = serde_json::json!({
            "textDocument": {"uri": uri},
            "position": {"line": 1, "character": 0},
            "context": {"includeDeclaration": true}
        });
        server.test_handle_references(Some(params))?;

        let explanation = server
            .handle_execute_command(Some(serde_json::json!({
                "command": "perl.explainProviderDecision",
                "arguments": [{"provider": "references"}]
            })))?
            .ok_or("missing explain-provider-decision response")?;
        let receipt = explanation
            .get("request_receipt")
            .and_then(serde_json::Value::as_object)
            .ok_or("missing request_receipt")?;

        // Cursor on a blank line: no token → workspace finds nothing → semantic
        // analyzer finds nothing → Empty tier.
        assert_eq!(
            receipt.get("answering_tier").and_then(serde_json::Value::as_str),
            Some("empty"),
            "blank-line cursor must report empty tier"
        );
        assert_eq!(
            receipt.get("source_backed").and_then(serde_json::Value::as_bool),
            Some(false),
            "empty tier must not be source_backed"
        );
        // index_state and latency_us must be present for empty tier too
        assert!(
            receipt.get("index_state").and_then(serde_json::Value::as_str).is_some(),
            "index_state field must be present even for empty tier"
        );
        assert!(
            receipt.get("latency_us").and_then(serde_json::Value::as_u64).is_some(),
            "latency_us field must be present and numeric"
        );
        Ok(())
    }

    /// #1849: a cursor on a package-prefix component of a fully-qualified name
    /// answers on the `empty` tier, not on a tier derived from the final
    /// component's symbol key.
    ///
    /// This pins the seam the integration regression in
    /// `tests/navigation_regression_tests.rs` observes from the outside: before
    /// the fix the same cursor answered on `workspace_exact` (or another
    /// symbol-key-driven tier) with the sub's references.
    #[test]
    fn handle_references_empty_tier_when_cursor_on_qualified_name_prefix()
    -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;

        let uri = "file:///test/qualified_prefix.pl";
        //         0         1
        //         0123456789012345678
        // line 4: my $r = Foo::bar();
        let text = concat!(
            "package Foo;\n",        // 0
            "sub bar { 1 }\n",       // 1
            "package main;\n",       // 2
            "\n",                    // 3
            "my $r = Foo::bar();\n", // 4
        );

        // `character` 8 is `F` of the `Foo` prefix; 13 is `b` of the final
        // component `bar`. The final-component case is the negative control: it
        // must NOT report the empty tier, otherwise the prefix assertion would
        // pass for the trivial reason that this fixture resolves nothing at all.
        let receipt_at = |character: u64| -> Result<(String, String), Box<dyn Error>> {
            let output = Arc::new(Mutex::new(
                Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
            ));
            let server = LspServer::with_output(output);
            server.test_apply_did_open(uri, text, 1)?;
            server.test_handle_references(Some(serde_json::json!({
                "textDocument": {"uri": uri},
                "position": {"line": 4, "character": character},
                "context": {"includeDeclaration": true}
            })))?;

            let explanation = server
                .handle_execute_command(Some(serde_json::json!({
                    "command": "perl.explainProviderDecision",
                    "arguments": [{"provider": "references"}]
                })))?
                .ok_or("missing explain-provider-decision response")?;
            let receipt = explanation
                .get("request_receipt")
                .and_then(serde_json::Value::as_object)
                .ok_or("missing request_receipt")?;
            let field = |key: &str| -> Result<String, Box<dyn Error>> {
                Ok(receipt
                    .get(key)
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| format!("missing {key}"))?
                    .to_owned())
            };
            Ok((field("answering_tier")?, field("index_state")?))
        };

        let (final_component_tier, final_component_index_state) = receipt_at(13)?;
        assert_ne!(
            final_component_tier, "empty",
            "negative control failed: cursor on the final component `bar` must be \
             answered by a real tier, got `{final_component_tier}`"
        );

        let (prefix_tier, prefix_index_state) = receipt_at(8)?;
        assert_eq!(
            prefix_tier, "empty",
            "cursor on the `Foo` prefix of `Foo::bar` must answer on the empty tier, \
             got `{prefix_tier}` -- the prefix component does not name the sub `bar`"
        );

        // The prefix path returns early, but it must still report the index access
        // mode it actually observed. Both requests run against the same server and
        // document, so a divergence here means the early return is inventing an
        // index state rather than reporting one -- which would make
        // `perl.explainProviderDecision` misdescribe the workspace on exactly the
        // path this change added.
        assert_eq!(
            prefix_index_state, final_component_index_state,
            "the prefix early return reported index_state `{prefix_index_state}` while \
             the same document and server reported `{final_component_index_state}` for a \
             final-component cursor; the receipt must not falsify the observed index state"
        );

        Ok(())
    }

    fn location_identity_key(
        location: &Value,
    ) -> Result<(String, u64, u64, u64, u64), Box<dyn Error>> {
        Ok((
            location["uri"].as_str().ok_or("missing uri")?.to_string(),
            location["range"]["start"]["line"].as_u64().ok_or("missing start line")?,
            location["range"]["start"]["character"].as_u64().ok_or("missing start character")?,
            location["range"]["end"]["line"].as_u64().ok_or("missing end line")?,
            location["range"]["end"]["character"].as_u64().ok_or("missing end character")?,
        ))
    }

    fn line_text_at<'a>(
        docs: &'a [(&'a str, &'a str)],
        location: &Value,
    ) -> Result<&'a str, Box<dyn Error>> {
        let uri = location["uri"].as_str().ok_or("missing uri")?;
        let line = location["range"]["start"]["line"].as_u64().ok_or("missing line")? as usize;
        let text = docs
            .iter()
            .find(|(doc_uri, _)| *doc_uri == uri)
            .map(|(_, text)| *text)
            .ok_or("missing document for location")?;
        Ok(text.lines().nth(line).ok_or("missing line text")?)
    }

    /// Production-path contract for #16638: `textDocument/references` on `sub name`
    /// must retain method/declaration sites, drop hash-key literals, and not
    /// repeat identical `(uri, range)` pairs.
    #[test]
    fn handle_references_filters_hash_keys_and_dedupes_identical_locations()
    -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);

        let classic_uri = "file:///test/Classic.pm";
        let consumer_uri = "file:///test/consumer_classic.pl";
        let classic = concat!(
            "package Classic;\n",
            "\n",
            "sub new {\n",
            "    my ($class, %args) = @_;\n",
            "    my $self = { name => $args{name} // 'anon' };\n",
            "    bless $self, $class;\n",
            "    return $self;\n",
            "}\n",
            "\n",
            "sub name {\n",
            "    my ($self) = @_;\n",
            "    return $self->{name};\n",
            "}\n",
            "\n",
            "sub describe {\n",
            "    my ($self) = @_;\n",
            "    return \"Classic: \" . $self->name;\n",
            "}\n",
        );
        let consumer = concat!(
            "use Classic;\n",
            "my $obj = Classic->new(name => 'x');\n",
            "my $n = $obj->name;\n",
        );
        server.test_apply_did_open(classic_uri, classic, 1)?;
        server.test_apply_did_open(consumer_uri, consumer, 1)?;

        let result = server
            .test_handle_references(Some(serde_json::json!({
                "textDocument": {"uri": classic_uri},
                "position": {"line": 9, "character": 4},
                "context": {"includeDeclaration": true}
            })))?
            .ok_or("missing references result")?;
        let locations = result.as_array().ok_or("references must return an array")?;
        if locations.is_empty() {
            return Err("sub name must have references".into());
        }

        let docs = [(classic_uri, classic), (consumer_uri, consumer)];
        let mut identities = Vec::new();
        let mut saw_declaration = false;
        let mut saw_method_call = false;
        for location in locations {
            let identity = location_identity_key(location)?;
            let line = line_text_at(&docs, location)?;
            if line.contains("name =>") || line.contains("{name}") {
                return Err(format!("hash-key line leaked into sub-name references: {line}").into());
            }
            if line.contains("sub name") {
                saw_declaration = true;
            }
            if line.contains("->name") {
                saw_method_call = true;
            }
            identities.push(identity);
        }
        if !saw_declaration {
            return Err("sub name declaration was dropped".into());
        }
        if !saw_method_call {
            return Err("method-call sites were dropped by the hash-key filter".into());
        }
        let mut sorted = identities.clone();
        sorted.sort();
        sorted.dedup();
        if sorted.len() != identities.len() {
            return Err(format!(
                "identical (uri, range) locations were published twice: {identities:?}"
            )
            .into());
        }
        Ok(())
    }

    #[test]
    fn handle_references_variable_query_does_not_absorb_same_named_sub()
    -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);

        let uri = "file:///test/Auto.pm";
        let text = concat!(
            "package Dyn::Auto;\n",
            "our $AUTOLOAD;\n",
            "sub AUTOLOAD {\n",
            "    my $method = $AUTOLOAD;\n",
            "    return $method;\n",
            "}\n",
        );
        server.test_apply_did_open(uri, text, 1)?;

        let result = server
            .test_handle_references(Some(serde_json::json!({
                "textDocument": {"uri": uri},
                "position": {"line": 1, "character": 6},
                "context": {"includeDeclaration": true}
            })))?
            .ok_or("missing references result")?;
        let locations = result.as_array().ok_or("references must return an array")?;
        let docs = [(uri, text)];
        for location in locations {
            let line = line_text_at(&docs, location)?;
            if line.contains("sub AUTOLOAD") {
                return Err(format!(
                    "$AUTOLOAD references absorbed the same-named sub declaration: {line}"
                )
                .into());
            }
        }
        if !locations.iter().any(|location| {
            line_text_at(&docs, location).is_ok_and(|line| line.contains("$AUTOLOAD"))
        }) {
            return Err("$AUTOLOAD usages were dropped".into());
        }
        Ok(())
    }

    // ── includeDeclaration=true call-observation test (ripr+ gate) ──────────

    /// Drive `live_source_backed_reference_locations` (lines 862–863) through the
    /// real `textDocument/references` handler with `includeDeclaration=true`.
    ///
    /// Before #2673 the source-backed path bailed early with `return None` when
    /// `include_declaration==true`, causing every such request to fall through to
    /// the workspace-index tier and leaving the declaration off the result.
    ///
    /// This test proves the fix is live end-to-end:
    /// - The `answering_tier` in the provider-decision trace must be
    ///   `semantic_source_backed` (proving the early bail was removed).
    /// - The result returned to the client must contain the declaration site
    ///   (the `sub target` definition line), proving the append logic runs.
    ///
    /// The test would FAIL if the fix were reverted: the early bail would cause
    /// `live_source_backed_reference_locations` to return `None`, the provider
    /// would fall through to the workspace-index tier, `answering_tier` would be
    /// `workspace_exact` or `workspace_text` rather than `semantic_source_backed`,
    /// and the declaration-line assertion would be unreliable under both tiers.
    #[test]
    fn handle_references_include_declaration_true_reaches_source_backed_tier_and_appends_declaration()
    -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);

        // A package with a named sub definition followed by a call site.
        // This is the minimal fixture that triggers the semantic-source-backed tier
        // because the workspace index resolves `target` to the `sub target`
        // definition via semantic queries.
        let uri = "file:///test/incl_decl.pl";
        let text = concat!(
            "package InclDecl;\n",
            "\n",
            "sub target {\n", // line 2  — declaration site
            "    return 1;\n",
            "}\n",
            "\n",
            "sub caller {\n",
            "    target();\n",           // line 7  — first call site
            "    InclDecl::target();\n", // line 8  — second call site
            "}\n",
            "\n",
            "1;\n",
        );
        server.test_apply_did_open(uri, text, 1)?;

        // Position cursor on the bare `target` inside `caller` (line 7, col 4).
        // `includeDeclaration: true` is the VS Code default.
        let params = serde_json::json!({
            "textDocument": {"uri": uri},
            "position": {"line": 7, "character": 4},
            "context": {"includeDeclaration": true}
        });

        let result = server.test_handle_references(Some(params))?;

        // ── Tier assertion ────────────────────────────────────────────────────
        // Read the provider-decision trace; the answering tier must be
        // `semantic_source_backed`.  If the early bail (pre-fix) were present
        // `live_source_backed_reference_locations` would return `None` and the
        // provider would fall through to `workspace_exact` / `workspace_text`.
        let explanation = server
            .handle_execute_command(Some(serde_json::json!({
                "command": "perl.explainProviderDecision",
                "arguments": [{"provider": "references"}]
            })))?
            .ok_or("missing explain-provider-decision response")?;
        let receipt = explanation
            .get("request_receipt")
            .and_then(serde_json::Value::as_object)
            .ok_or("missing request_receipt")?;

        assert_eq!(
            receipt.get("answering_tier").and_then(serde_json::Value::as_str),
            Some("semantic_source_backed"),
            "includeDeclaration=true must reach the semantic_source_backed tier, \
             not fall through to a lower-fidelity workspace tier (pre-fix bail would produce workspace_exact)"
        );
        assert_eq!(
            receipt.get("include_declaration").and_then(serde_json::Value::as_bool),
            Some(true),
            "provider trace must record include_declaration=true"
        );

        // ── Declaration-append assertion ──────────────────────────────────────
        // The result must contain the `sub target` declaration line (line 2).
        // This proves that lines 940–953 (the dedup-append block) executed.
        let locations = result
            .as_ref()
            .and_then(serde_json::Value::as_array)
            .ok_or("textDocument/references must return a non-null array")?;

        let decl_line: u64 = 2; // `sub target {` is at line index 2 (0-based)
        let contains_decl = locations.iter().any(|loc| {
            loc.pointer("/range/start/line").and_then(serde_json::Value::as_u64) == Some(decl_line)
        });
        assert!(
            contains_decl,
            "includeDeclaration=true result must contain the declaration line ({decl_line}); \
             got locations: {locations:?}"
        );

        Ok(())
    }

    /// Prove that `live_source_backed_reference_locations` returns `None` when
    /// the cursor is on an identifier that has no definition in the semantic
    /// model.
    ///
    /// This exercises two branches that are not reachable when a definition IS
    /// found:
    ///
    /// - The `_ => None` arm of the `match exact_candidates.as_slice()` block
    ///   (0 candidates because `definitions("undefined_fn")` returns nothing).
    /// - The `?` propagation that exits the outer closure with `None`, causing
    ///   `live_source_backed_reference_locations` to return `None` and the
    ///   provider to fall back to the workspace-index tier.
    ///
    /// The test verifies that the request completes without error — the
    /// semantic tier gracefully yields to the lower-fidelity fallback.
    #[test]
    fn handle_references_undefined_symbol_falls_back_gracefully() -> Result<(), Box<dyn Error>> {
        use crate::runtime::LspServer;
        use parking_lot::Mutex;
        use std::io::Cursor;
        use std::sync::Arc;

        let output = Arc::new(Mutex::new(
            Box::new(Cursor::new(Vec::new())) as Box<dyn std::io::Write + Send>
        ));
        let server = LspServer::with_output(output);

        // A minimal fixture where `undefined_fn()` is called but never defined.
        // When the cursor lands on `undefined_fn`, the semantic model has no
        // entity for it: `definitions("undefined_fn")` returns 0 candidates,
        // so `exact_candidates` is empty, `_ => None` is matched, and
        // `entity_id` is `None`.  The `?` on that `None` exits the closure,
        // `with_semantic_queries_for_uri` returns `Some(None)` which `.flatten()`
        // resolves to `None`, and `live_source_backed_reference_locations`
        // returns `None` — falling back to the workspace-index tier.
        let uri = "file:///test/no_decl.pl";
        let text = concat!(
            "package NoDecl;\n",
            "\n",
            "sub caller {\n",
            "    undefined_fn();\n", // line 3  — call with no local definition
            "}\n",
            "\n",
            "1;\n",
        );
        server.test_apply_did_open(uri, text, 1)?;

        // Position cursor on `undefined_fn` (line 3, character 4).
        let params = serde_json::json!({
            "textDocument": {"uri": uri},
            "position": {"line": 3, "character": 4},
            "context": {"includeDeclaration": true}
        });

        // The request must complete without error.  Coverage proof: the semantic
        // tier returns `None` here, exercising the `_ => None` arm (line 957)
        // and the `?` propagation path (line 960) in
        // `live_source_backed_reference_locations`.
        let _result = server.test_handle_references(Some(params))?;

        Ok(())
    }

    /// #17157: references anchored at a `package` declaration must resolve the
    /// same symbol identity as a usage-anchored query and return the full
    /// cross-file usage set, not only the declaration.
    ///
    /// The declaration cursor previously resolved to no workspace symbol key
    /// at all (`symbol_at_cursor` had no `Package` arm), so every workspace
    /// tier was skipped and the same-file analyzer answered with the single
    /// declaration location. The same symbol queried from `use Animal` in any
    /// open consumer returns the whole set — position-asymmetric by anchor.
    #[cfg(feature = "workspace")]
    #[test]
    fn references_at_a_package_declaration_return_the_usage_anchored_set()
    -> Result<(), Box<dyn Error>> {
        let server = crate::runtime::LspServer::default();
        let animal_uri = "file:///F:/nav17157/lib/Animal.pm";
        let dog_uri = "file:///F:/nav17157/lib/Dog.pm";
        let main_uri = "file:///F:/nav17157/main.pl";
        let animal_text =
            "package Animal;\nsub new { bless {}, $_[0] }\nsub name { 'animal' }\n1;\n";
        let dog_text = "package Dog;\nuse strict; use warnings;\nuse Animal;\n\nsub fetch {\n    my $self = Animal->new();\n    return $self;\n}\n\n1;\n";
        let main_text = "use lib 'lib';\nuse Animal;\nuse Dog;\n\nmy $generic = Animal->new();\nprint Animal::name(), \"\\n\";\n";

        server.test_apply_did_open(animal_uri, animal_text, 1)?;
        server.test_apply_did_open(dog_uri, dog_text, 1)?;
        server.test_apply_did_open(main_uri, main_text, 1)?;
        for (uri, text) in [(animal_uri, animal_text), (dog_uri, dog_text), (main_uri, main_text)] {
            server.test_index_file_in_building_state(uri, text).map_err(std::io::Error::other)?;
        }
        server.test_simulate_indexing_complete();

        let locations_for = |uri: &str,
                             line: u32,
                             character: u32|
         -> Result<Vec<(String, u64, u64, u64, u64)>, Box<dyn Error>> {
            let (result, ..) = server.handle_references_inner(
                Some(json!({
                    "textDocument": {"uri": uri},
                    "position": {"line": line, "character": character},
                    "context": {"includeDeclaration": true}
                })),
                None,
                reference_search_deadline(),
            )?;
            let locations = result
                .ok_or("missing references result")?
                .as_array()
                .ok_or("references result is not an array")?
                .iter()
                .map(|location| {
                    Ok((
                        perl_uri::uri_key(location["uri"].as_str().ok_or("missing uri")?),
                        location["range"]["start"]["line"].as_u64().ok_or("start line")?,
                        location["range"]["start"]["character"]
                            .as_u64()
                            .ok_or("start character")?,
                        location["range"]["end"]["line"].as_u64().ok_or("end line")?,
                        location["range"]["end"]["character"].as_u64().ok_or("end character")?,
                    ))
                })
                .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
            Ok(locations)
        };

        // Cursor on the package name in `package Animal;` (line 0, char 8).
        let from_declaration = locations_for(animal_uri, 0, 8)?;
        assert!(
            !from_declaration.is_empty(),
            "a declaration-anchored package query must not answer empty"
        );
        // The same symbol from a usage cursor: `use Animal;` in main.pl (line
        // 1, char 4).
        let from_usage = locations_for(main_uri, 1, 4)?;
        assert!(
            !from_usage.is_empty(),
            "the usage anchor must resolve the package on this fixture"
        );

        let mut sorted_declaration = from_declaration.clone();
        sorted_declaration.sort();
        let mut sorted_usage = from_usage.clone();
        sorted_usage.sort();
        assert_eq!(
            sorted_declaration, sorted_usage,
            "declaration- and usage-anchored queries must answer with the same location set"
        );

        // Recall: the set spans the declaration and consumers in at least two
        // other files.
        let declaring = perl_uri::uri_key(animal_uri);
        let cross_file_files: std::collections::BTreeSet<String> = from_declaration
            .iter()
            .filter(|(uri, ..)| *uri != declaring)
            .map(|(uri, ..)| uri.clone())
            .collect();
        assert!(
            cross_file_files.len() >= 2,
            "declaration-anchored references must reach every consumer file; got {from_declaration:?}"
        );
        let includes_declaration =
            from_declaration.iter().any(|(uri, line, ..)| *uri == declaring && *line == 0);
        assert!(
            includes_declaration,
            "includeDeclaration=true must keep the declaration itself; got {from_declaration:?}"
        );

        Ok(())
    }

    /// #17242: references must not duplicate locations across tiers.
    ///
    /// Two residual shapes after #16638 (whose repro was same-file): a
    /// cross-file defined sub answered each call twice (the index's
    /// call-expression span plus the text scan's name token) and carried the
    /// declaration twice (the whole defining span plus the name token, under
    /// two URI spellings); an unresolved sub answered each call site three
    /// times. One occurrence must answer once.
    #[cfg(feature = "workspace")]
    #[test]
    fn references_collapse_cross_file_and_unresolved_occurrence_duplicates()
    -> Result<(), Box<dyn Error>> {
        let server = crate::runtime::LspServer::default();
        let xlib_uri = "file:///F:/nav17242/xlib.pl";
        let xmain_uri = "file:///F:/nav17242/xmain.pl";
        let ghost_uri = "file:///F:/nav17242/ghost.pl";
        let xlib_text = "#!/usr/bin/perl\nuse strict;\nuse warnings;\n\nsub cross_target {\n    my ($x) = @_;\n    return $x + 1;\n}\n\n1;\n";
        let xmain_text = "#!/usr/bin/perl\nuse strict;\nuse warnings;\n\nmy $a = cross_target(1);\nmy $b = cross_target(2);\nmy $c = cross_target(3);\nmy $d = cross_target(4);\nmy $e = cross_target(5);\nmy $f = cross_target(6);\n\nprint \"done\\n\";\n";
        let ghost_text = "#!/usr/bin/perl\nuse strict;\nuse warnings;\n\nmy $a = ghost_call(1);\nmy $b = ghost_call(2);\nmy $c = ghost_call(3);\nmy $d = ghost_call(4);\nmy $e = ghost_call(5);\nmy $f = ghost_call(6);\n\nprint \"done\\n\";\n";

        server.test_apply_did_open(xlib_uri, xlib_text, 1)?;
        server.test_apply_did_open(xmain_uri, xmain_text, 1)?;
        server.test_apply_did_open(ghost_uri, ghost_text, 1)?;
        for (uri, text) in [(xlib_uri, xlib_text), (xmain_uri, xmain_text), (ghost_uri, ghost_text)]
        {
            server.test_index_file_in_building_state(uri, text).map_err(std::io::Error::other)?;
        }
        server.test_simulate_indexing_complete();

        let canonical_locations =
            |result: Option<Value>| -> Result<Vec<(String, u64, u64, u64, u64)>, Box<dyn Error>> {
                result
                    .ok_or("missing references result")?
                    .as_array()
                    .ok_or("references result is not an array")?
                    .iter()
                    .map(|location| {
                        Ok((
                            perl_uri::uri_key(location["uri"].as_str().ok_or("missing uri")?),
                            location["range"]["start"]["line"].as_u64().ok_or("start line")?,
                            location["range"]["start"]["character"]
                                .as_u64()
                                .ok_or("start character")?,
                            location["range"]["end"]["line"].as_u64().ok_or("end line")?,
                            location["range"]["end"]["character"]
                                .as_u64()
                                .ok_or("end character")?,
                        ))
                    })
                    .collect::<Result<Vec<_>, Box<dyn Error>>>()
            };

        // Case 1: cross-file defined sub — 1 definition + 6 calls in another
        // open file, queried from a call site.
        let (result, ..) = server.handle_references_inner(
            Some(json!({
                "textDocument": {"uri": xmain_uri},
                "position": {"line": 4, "character": 9},
                "context": {"includeDeclaration": true}
            })),
            None,
            reference_search_deadline(),
        )?;
        let cross = canonical_locations(result)?;
        assert_eq!(cross.len(), 7, "1 definition + 6 calls must answer 7 locations; got {cross:?}");
        let mut unique = cross.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), cross.len(), "no duplicated (uri, range): {cross:?}");
        let mut per_call_line_counts: std::collections::BTreeMap<u64, usize> =
            std::collections::BTreeMap::new();
        for (uri, line, ..) in &cross {
            if uri.ends_with("xmain.pl") {
                *per_call_line_counts.entry(*line).or_default() += 1;
            }
        }
        for (line, count) in per_call_line_counts {
            assert_eq!(count, 1, "call line {line} must answer one location, not name+call spans");
        }
        let declaration_entries: Vec<_> =
            cross.iter().filter(|(uri, ..)| uri.ends_with("xlib.pl")).collect();
        assert_eq!(
            declaration_entries.len(),
            1,
            "the declaration must answer once, not as span+name under two URI spellings: {declaration_entries:?}"
        );

        // Case 2: unresolved sub — 6 call sites, no declaration anywhere.
        let (result, ..) = server.handle_references_inner(
            Some(json!({
                "textDocument": {"uri": ghost_uri},
                "position": {"line": 4, "character": 9},
                "context": {"includeDeclaration": true}
            })),
            None,
            reference_search_deadline(),
        )?;
        let ghost = canonical_locations(result)?;
        assert_eq!(
            ghost.len(),
            6,
            "6 unresolved call sites must answer 6 locations, not 18; got {ghost:?}"
        );
        let mut unique = ghost.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), ghost.len(), "no duplicated (uri, range): {ghost:?}");

        Ok(())
    }

    /// #9825: one call site is one identifier-only reference.
    ///
    /// Aggregation across producers must not surface the call expression, the
    /// qualified name, and the identifier as three results, and a lone
    /// `work()` range must not swallow `()`. Nested `outer(inner())` stays two
    /// occurrences.
    #[cfg(feature = "workspace")]
    #[test]
    fn references_return_one_narrowed_range_per_occurrence() -> Result<(), Box<dyn Error>> {
        let server = crate::runtime::LspServer::default();
        let greeter_uri = "file:///F:/nav9825/Greeter.pm";
        let caller_uri = "file:///F:/nav9825/caller.pl";
        let work_uri = "file:///F:/nav9825/work.pl";
        let nested_uri = "file:///F:/nav9825/nested.pl";
        let greeter = "package Greeter;\nsub greet {\n    return 'hi';\n}\n1;\n";
        let caller = "use Greeter;\nmy $a = Greeter::greet($obj);\nmy $b = $obj->greet();\n";
        let work = "sub work {\n    return 1;\n}\n\nmy $one = work();\nmy $two = work();\n";
        let nested = "sub greet { return 1; }\ngreet(greet());\n";

        server.test_apply_did_open(greeter_uri, greeter, 1)?;
        server.test_apply_did_open(caller_uri, caller, 1)?;
        server.test_apply_did_open(work_uri, work, 1)?;
        server.test_apply_did_open(nested_uri, nested, 1)?;
        for (uri, text) in
            [(greeter_uri, greeter), (caller_uri, caller), (work_uri, work), (nested_uri, nested)]
        {
            server.test_index_file_in_building_state(uri, text).map_err(std::io::Error::other)?;
        }
        server.test_simulate_indexing_complete();

        let locations =
            |result: Option<Value>| -> Result<Vec<(String, u64, u64, u64)>, Box<dyn Error>> {
                result
                    .ok_or("missing references result")?
                    .as_array()
                    .ok_or("references result is not an array")?
                    .iter()
                    .map(|location| {
                        Ok((
                            perl_uri::uri_key(location["uri"].as_str().ok_or("missing uri")?),
                            location["range"]["start"]["line"].as_u64().ok_or("start line")?,
                            location["range"]["start"]["character"]
                                .as_u64()
                                .ok_or("start character")?,
                            location["range"]["end"]["character"]
                                .as_u64()
                                .ok_or("end character")?,
                        ))
                    })
                    .collect::<Result<Vec<_>, Box<dyn Error>>>()
            };

        let (greeter_refs, ..) = server.handle_references_inner(
            Some(json!({
                "textDocument": {"uri": greeter_uri},
                "position": {"line": 1, "character": 5},
                "context": {"includeDeclaration": true}
            })),
            None,
            reference_search_deadline(),
        )?;
        let greeter_refs = locations(greeter_refs)?;
        let caller_line_1: Vec<_> = greeter_refs
            .iter()
            .filter(|(uri, line, ..)| uri.ends_with("caller.pl") && *line == 1)
            .collect();
        assert_eq!(
            caller_line_1.len(),
            1,
            "one Greeter::greet($obj) occurrence must yield one reference, got: {caller_line_1:?}"
        );
        assert_eq!(
            (caller_line_1[0].2, caller_line_1[0].3),
            (17, 22),
            "reference range must cover `greet`, not the surrounding call: {caller_line_1:?}"
        );

        let greeter_decl: Vec<_> = greeter_refs
            .iter()
            .filter(|(uri, line, ..)| uri.ends_with("Greeter.pm") && *line == 1)
            .collect();
        assert_eq!(
            greeter_decl.len(),
            1,
            "declaration must answer once, with no one-character `sub` range: {greeter_decl:?}"
        );
        assert_eq!(
            (greeter_decl[0].2, greeter_decl[0].3),
            (4, 9),
            "declaration range must cover `greet`, not `sub`: {greeter_decl:?}"
        );

        let (work_refs, ..) = server.handle_references_inner(
            Some(json!({
                "textDocument": {"uri": work_uri},
                "position": {"line": 0, "character": 5},
                "context": {"includeDeclaration": true}
            })),
            None,
            reference_search_deadline(),
        )?;
        let work_refs = locations(work_refs)?;
        for expected_line in [4_u64, 5] {
            let sites: Vec<_> =
                work_refs.iter().filter(|(_, line, ..)| *line == expected_line).collect();
            assert_eq!(
                sites.len(),
                1,
                "work() on line {expected_line} must be one reference, got {sites:?}"
            );
            assert_eq!(
                (sites[0].2, sites[0].3),
                (10, 14),
                "work() range must cover `work`, excluding `()`: {sites:?}"
            );
        }

        let (nested_refs, ..) = server.handle_references_inner(
            Some(json!({
                "textDocument": {"uri": nested_uri},
                "position": {"line": 0, "character": 5},
                "context": {"includeDeclaration": true}
            })),
            None,
            reference_search_deadline(),
        )?;
        let nested_refs = locations(nested_refs)?;
        let nested_calls: Vec<_> = nested_refs
            .iter()
            .filter(|(uri, line, ..)| uri.ends_with("nested.pl") && *line == 1)
            .cloned()
            .collect();
        assert_eq!(
            nested_calls.len(),
            2,
            "outer(inner()) must keep two occurrences, got {nested_calls:?}"
        );

        for refs in [&greeter_refs, &work_refs, &nested_refs] {
            for (index, a) in refs.iter().enumerate() {
                for (other, b) in refs.iter().enumerate() {
                    if index == other || a.0 != b.0 || a.1 != b.1 {
                        continue;
                    }
                    let a_contained = a.2 >= b.2 && a.3 <= b.3 && (a.2 != b.2 || a.3 != b.3);
                    assert!(!a_contained, "reference {a:?} is strictly contained in {b:?}");
                }
            }
        }

        Ok(())
    }

    /// #18369: package-variable reference queries must not admit a false-exact
    /// P8 lexical slice when a same-name lexical exists in the file.
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    #[test]
    fn p8_package_variable_queries_retain_cross_file_uses_without_false_exact()
    -> Result<(), Box<dyn Error>> {
        let main_uri = "file:///workspace/p8-binding-18369/main.pl";
        let noise_uri = "file:///workspace/p8-binding-18369/lib/Noise.pm";
        let noise_text = "package main;\nour $x;\nmy $alien = $x + 2;\n1;\n";

        let cases: [(&str, u32, u32, u32, u32); 3] = [
            ("$x = 3;\nmy $x = 1;\nmy $y = $x + 1;\n", 0, 1, 2, 9),
            ("my $x = $x + 1;\nmy $y = $x + 1;\n", 0, 9, 1, 9),
            ("{ my $x = 1; my $y = $x + 1; }\nmy $z = $x + 1;\n", 1, 9, 0, 22),
        ];

        for (case_idx, (main_text, package_line, package_char, lexical_line, lexical_char)) in
            cases.into_iter().enumerate()
        {
            let server = crate::runtime::LspServer::default();
            let version = i32::try_from(case_idx + 1).map_err(|_| "case index overflow")?;
            server.test_apply_did_open(main_uri, main_text, version)?;
            server.test_apply_did_open(noise_uri, noise_text, version)?;
            for (uri, text) in [(main_uri, main_text), (noise_uri, noise_text)] {
                server
                    .test_index_file_in_building_state(uri, text)
                    .map_err(std::io::Error::other)?;
            }
            server.test_simulate_indexing_complete();

            let receipt_for = |line: u32, character: u32, include_declaration: bool| {
                server.test_handle_references(Some(json!({
                    "textDocument": {"uri": main_uri, "version": version},
                    "position": {"line": line, "character": character},
                    "context": {"includeDeclaration": include_declaration}
                })))?;
                server
                    .handle_execute_command(Some(json!({
                        "command": "perl.explainProviderDecision",
                        "arguments": [{"provider": "references"}]
                    })))?
                    .and_then(|value| value.get("request_receipt").cloned())
                    .ok_or_else(|| -> Box<dyn Error> {
                        "missing references provider receipt".into()
                    })
            };

            let locations_for = |line: u32,
                                 character: u32,
                                 include_declaration: bool|
             -> Result<Vec<Value>, Box<dyn Error>> {
                let (result, ..) = server.handle_references_inner(
                    Some(json!({
                        "textDocument": {"uri": main_uri, "version": version},
                        "position": {"line": line, "character": character},
                        "context": {"includeDeclaration": include_declaration}
                    })),
                    None,
                    reference_search_deadline(),
                )?;
                Ok(result.and_then(|value| value.as_array().cloned()).unwrap_or_default())
            };

            let package_locations = locations_for(package_line, package_char, false)?;
            let noise_use = json!({
                "uri": noise_uri,
                "range": {
                    "start": {"line": 2, "character": 12},
                    "end": {"line": 2, "character": 14}
                }
            });
            assert!(
                package_locations.iter().any(|location| location == &noise_use),
                "package query must retain the cross-file package use; got {package_locations:?}"
            );
            let package_receipt = receipt_for(package_line, package_char, false)?;
            let claims_exact = package_receipt.get("answering_tier").and_then(Value::as_str)
                == Some("semantic_source_backed")
                && package_receipt.get("source_backed_outcome").and_then(Value::as_str)
                    == Some("exact");
            assert!(
                !claims_exact,
                "package query must not claim false-exact P8: {package_receipt:?}"
            );

            let lexical_locations = locations_for(lexical_line, lexical_char, false)?;
            let lexical_receipt = receipt_for(lexical_line, lexical_char, false)?;
            if lexical_receipt.get("answering_tier").and_then(Value::as_str)
                == Some("semantic_source_backed")
                && lexical_receipt.get("source_backed_outcome").and_then(Value::as_str)
                    == Some("exact")
            {
                assert_eq!(
                    lexical_locations.len(),
                    1,
                    "lexical exact answer must exclude inactive/package occurrences: {lexical_locations:?}"
                );
            }
        }

        let server = crate::runtime::LspServer::default();
        let positive_main = "my $x = 1;\nmy $y = $x + 1;\n";
        server.test_apply_did_open(main_uri, positive_main, 10)?;
        server
            .test_index_file_in_building_state(main_uri, positive_main)
            .map_err(std::io::Error::other)?;
        server.test_simulate_indexing_complete();
        server.test_handle_references(Some(json!({
            "textDocument": {"uri": main_uri, "version": 10},
            "position": {"line": 1, "character": 9},
            "context": {"includeDeclaration": false}
        })))?;
        let positive_receipt = server
            .handle_execute_command(Some(json!({
                "command": "perl.explainProviderDecision",
                "arguments": [{"provider": "references"}]
            })))?
            .and_then(|value| value.get("request_receipt").cloned())
            .ok_or("missing positive P8 receipt")?;
        assert_eq!(
            positive_receipt.get("answering_tier").and_then(Value::as_str),
            Some("semantic_source_backed"),
            "simple initialized lexical must keep P8: {positive_receipt:?}"
        );
        assert_eq!(
            positive_receipt.get("source_backed_outcome").and_then(Value::as_str),
            Some("exact"),
            "simple initialized lexical must stay exact: {positive_receipt:?}"
        );

        // A package variable with no same-name lexical is not a lexical-scope
        // mismatch: this gate must not be what declines the package cohort.
        // (On current main the earlier initialized-lexical gate already keeps
        // package variables out of the P8 exact tier.)
        let server = crate::runtime::LspServer::default();
        let package_main = "our $x = 1;\nprint $x;\n";
        server.test_apply_did_open(main_uri, package_main, 11)?;
        server
            .test_index_file_in_building_state(main_uri, package_main)
            .map_err(std::io::Error::other)?;
        server.test_simulate_indexing_complete();
        server.test_handle_references(Some(json!({
            "textDocument": {"uri": main_uri, "version": 11},
            "position": {"line": 1, "character": 7},
            "context": {"includeDeclaration": false}
        })))?;
        let package_receipt = server
            .handle_execute_command(Some(json!({
                "command": "perl.explainProviderDecision",
                "arguments": [{"provider": "references"}]
            })))?
            .and_then(|value| value.get("request_receipt").cloned())
            .ok_or("missing package P8 receipt")?;
        assert_ne!(
            package_receipt.get("source_backed_decline_stage").and_then(Value::as_str),
            Some("lexical_binding_scope"),
            "a package variable without a same-name lexical must not hit the lexical scope gate: {package_receipt:?}"
        );

        Ok(())
    }

    /// #18369: a foreign member of a package-variable exact set must be proved
    /// against its own file, not skipped.
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    #[test]
    fn p8_foreign_occurrences_must_prove_they_are_not_file_local_lexicals()
    -> Result<(), Box<dyn Error>> {
        let main_uri = "file:///workspace/p8-foreign-18369/main.pl";
        let package_uri = "file:///workspace/p8-foreign-18369/lib/Pkg.pm";
        let lexical_uri = "file:///workspace/p8-foreign-18369/lib/Lex.pm";
        let closed_uri = "file:///workspace/p8-foreign-18369/lib/Closed.pm";
        let main_text = "our $x = 1;\n";
        let package_text = "our $x;\nprint $x;\n";
        let lexical_text = "my $x = 1;\nprint $x;\n";

        let server = crate::runtime::LspServer::default();
        server.test_apply_did_open(main_uri, main_text, 1)?;
        server.test_apply_did_open(package_uri, package_text, 1)?;
        server.test_apply_did_open(lexical_uri, lexical_text, 1)?;

        let use_byte = |text: &str| text.rfind("$x").map(|offset| offset + 1);
        let package_use = P8ForeignOccurrence {
            uri: package_uri.to_owned(),
            start_byte: use_byte(package_text).ok_or("no package use")?,
        };
        let lexical_use = P8ForeignOccurrence {
            uri: lexical_uri.to_owned(),
            start_byte: use_byte(lexical_text).ok_or("no lexical use")?,
        };
        let closed_use = P8ForeignOccurrence { uri: closed_uri.to_owned(), start_byte: 0 };

        assert!(server.p8_foreign_occurrences_are_not_lexical(
            main_uri,
            main_text,
            '$',
            "x",
            std::slice::from_ref(&package_use),
        ));
        assert!(
            !server.p8_foreign_occurrences_are_not_lexical(
                main_uri,
                main_text,
                '$',
                "x",
                &[package_use.clone(), lexical_use],
            ),
            "a foreign file-local lexical must decline the exact set"
        );
        assert!(
            !server.p8_foreign_occurrences_are_not_lexical(
                main_uri,
                main_text,
                '$',
                "x",
                &[package_use, closed_use],
            ),
            "a foreign member with no text to prove against must decline"
        );
        Ok(())
    }

    /// Run one references request and return `(file name, line, character)`
    /// for each location, sorted, so assertions name occurrences, not spans.
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    fn lexical_reference_points(
        server: &crate::runtime::LspServer,
        uri: &str,
        line: u32,
        character: u32,
        include_declaration: bool,
    ) -> Result<Vec<(String, u64, u64)>, Box<dyn Error>> {
        let (result, ..) = server.handle_references_inner(
            Some(json!({
                "textDocument": {"uri": uri},
                "position": {"line": line, "character": character},
                "context": {"includeDeclaration": include_declaration}
            })),
            None,
            reference_search_deadline(),
        )?;
        let mut points = result
            .ok_or("missing references result")?
            .as_array()
            .ok_or("references result is not an array")?
            .iter()
            .map(|location| {
                let uri = location["uri"].as_str().ok_or("missing uri")?;
                let file = uri.rsplit('/').next().unwrap_or(uri).to_owned();
                Ok((
                    file,
                    location["range"]["start"]["line"].as_u64().ok_or("start line")?,
                    location["range"]["start"]["character"].as_u64().ok_or("start character")?,
                ))
            })
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
        points.sort();
        points.dedup();
        Ok(points)
    }

    /// #18368: a file-local `my $x` never gains another file's unrelated
    /// `my $x`, whether that file is open or only indexed, and whether or not
    /// the two files share a package name.
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    #[test]
    fn references_on_file_local_lexical_exclude_same_named_lexicals_in_other_files()
    -> Result<(), Box<dyn Error>> {
        let main_text = "use strict;\nuse warnings;\nmy $x = 1;\nmy $y = $x + 1;\n";
        let noise_text =
            "package Noise;\nuse strict;\nuse warnings;\nmy $x = 2;\nmy $alien = $x + 2;\n1;\n";
        // Same package name in both files: package filtering alone cannot pass.
        let twin_main = "package Twin;\nmy $x = 1;\nmy $y = $x + 1;\n1;\n";
        let twin_other = "package Twin;\nmy $x = 2;\nmy $z = $x + 2;\n1;\n";

        for noise_open in [true, false] {
            let server = crate::runtime::LspServer::default();
            let main_uri = "file:///F:/refs18368/main.pl";
            let noise_uri = "file:///F:/refs18368/lib/Noise.pm";
            server.test_apply_did_open(main_uri, main_text, 1)?;
            if noise_open {
                server.test_apply_did_open(noise_uri, noise_text, 1)?;
            }
            for (uri, text) in [(main_uri, main_text), (noise_uri, noise_text)] {
                server
                    .test_index_file_in_building_state(uri, text)
                    .map_err(std::io::Error::other)?;
            }
            server.test_simulate_indexing_complete();

            let with_decl = lexical_reference_points(&server, main_uri, 2, 4, true)?;
            assert_eq!(
                with_decl,
                vec![("main.pl".to_owned(), 2, 3), ("main.pl".to_owned(), 3, 8)],
                "includeDeclaration:true must answer main.pl's declaration and use only \
                 (Noise.pm open: {noise_open})"
            );
            let without_decl = lexical_reference_points(&server, main_uri, 3, 9, false)?;
            assert_eq!(
                without_decl,
                vec![("main.pl".to_owned(), 3, 8)],
                "includeDeclaration:false must answer main.pl's one use only \
                 (Noise.pm open: {noise_open})"
            );

            let twin_main_uri = "file:///F:/refs18368/twin_main.pl";
            let twin_other_uri = "file:///F:/refs18368/lib/Twin.pm";
            server.test_apply_did_open(twin_main_uri, twin_main, 1)?;
            if noise_open {
                server.test_apply_did_open(twin_other_uri, twin_other, 1)?;
            }
            for (uri, text) in [(twin_main_uri, twin_main), (twin_other_uri, twin_other)] {
                server
                    .test_index_file_in_building_state(uri, text)
                    .map_err(std::io::Error::other)?;
            }
            server.test_simulate_indexing_complete();
            let twin = lexical_reference_points(&server, twin_main_uri, 1, 4, true)?;
            assert!(
                twin.iter().all(|(file, ..)| file == "twin_main.pl"),
                "a same-package lexical in another file must not join: {twin:?}"
            );
            assert!(
                twin.contains(&("twin_main.pl".to_owned(), 2, 8)),
                "the same-file use must stay: {twin:?}"
            );
        }
        Ok(())
    }

    /// #18368: within one file, a same-named `my` in another sub is a
    /// different binding and must not join the answer.
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    #[test]
    fn references_on_file_local_lexical_exclude_other_subs_same_named_lexical()
    -> Result<(), Box<dyn Error>> {
        let server = crate::runtime::LspServer::default();
        let uri = "file:///F:/refs18368/subs.pl";
        let text = "sub first {\n    my $data = 1;\n    return $data + 1;\n}\nsub second {\n    my $data = 2;\n    return $data * 2;\n}\n";
        server.test_apply_did_open(uri, text, 1)?;
        server.test_index_file_in_building_state(uri, text).map_err(std::io::Error::other)?;
        server.test_simulate_indexing_complete();

        let first = lexical_reference_points(&server, uri, 1, 8, true)?;
        assert!(
            first.iter().all(|(_, line, _)| *line == 1 || *line == 2),
            "first's $data must not include second's $data: {first:?}"
        );
        assert!(first.contains(&("subs.pl".to_owned(), 2, 11)), "first's use must stay: {first:?}");
        let second = lexical_reference_points(&server, uri, 6, 12, true)?;
        assert!(
            second.iter().all(|(_, line, _)| *line == 5 || *line == 6),
            "second's $data must not include first's $data: {second:?}"
        );
        assert!(
            second.contains(&("subs.pl".to_owned(), 6, 11)),
            "second's use must stay: {second:?}"
        );
        Ok(())
    }

    /// #18368: uses that carry no lexical fact of their own (`++`, `.=`,
    /// interpolation, call arguments, `@{...}`) still stay with their own sub,
    /// and a cursor on a `++` use still resolves its binding.
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    #[test]
    fn references_on_file_local_lexical_scope_unanchored_uses_by_sub() -> Result<(), Box<dyn Error>>
    {
        let server = crate::runtime::LspServer::default();
        let uri = "file:///F:/refs18368/unanchored.pl";
        let other_uri = "file:///F:/refs18368/lib/Other.pm";
        let text = concat!(
            "sub first {\n",                             // 0
            "    my ($self, $c) = @_;\n",                // 1
            "    $c++;\n",                               // 2
            "    print \"got $c\\n\";\n",                // 3
            "}\n",                                       // 4
            "sub second {\n",                            // 5
            "    my ($self, $c) = @_;\n",                // 6
            "    $c .= 'x';\n",                          // 7
            "    print \"$c\";\n",                       // 8
            "    return $self->run($c, @{$c->args});\n", // 9
            "}\n",
        );
        let other = "package Other;\nmy $c = 1;\n$c++;\n1;\n";
        for (uri, text) in [(uri, text), (other_uri, other)] {
            server.test_apply_did_open(uri, text, 1)?;
            server.test_index_file_in_building_state(uri, text).map_err(std::io::Error::other)?;
        }
        server.test_simulate_indexing_complete();

        let from_decl = lexical_reference_points(&server, uri, 1, 15, true)?;
        assert!(
            from_decl.iter().all(|(file, line, _)| file == "unanchored.pl" && *line <= 4),
            "first's $c must not include second's or Other.pm's $c: {from_decl:?}"
        );
        assert!(
            from_decl.contains(&("unanchored.pl".to_owned(), 2, 4)),
            "first's `$c++` must stay: {from_decl:?}"
        );
        let from_use = lexical_reference_points(&server, uri, 2, 5, true)?;
        assert!(
            from_use.iter().all(|(file, line, _)| file == "unanchored.pl" && *line <= 4),
            "a cursor on `$c++` must resolve to first's $c, not leak: {from_use:?}"
        );
        let second = lexical_reference_points(&server, uri, 6, 15, true)?;
        assert!(
            second.iter().all(|(file, line, _)| file == "unanchored.pl" && (5..=10).contains(line)),
            "second's $c must stay inside second: {second:?}"
        );
        assert!(
            second.iter().filter(|(_, line, _)| *line == 9).count() >= 2,
            "both $c uses on the return line must stay: {second:?}"
        );
        assert!(
            second.contains(&("unanchored.pl".to_owned(), 7, 4)),
            "second's `$c .=` must stay: {second:?}"
        );

        Ok(())
    }

    /// #18368: HIR records a condition or C-style `for` declaration in the
    /// enclosing scope. The filter must still keep a later use of the outer
    /// variable, which Perl resolves to the outer binding.
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    #[test]
    fn references_on_file_local_lexical_keep_uses_after_condition_declarations()
    -> Result<(), Box<dyn Error>> {
        let server = crate::runtime::LspServer::default();
        let uri = "file:///F:/refs18368/conditions.pl";
        let text = concat!(
            "my $i = 10;\n",                       // 0
            "for (my $i = 0; $i < 3; $i++) { }\n", // 1
            "print $i;\n",                         // 2
            "my $x = 1;\n",                        // 3
            "if (my $x = shift) { print $x; }\n",  // 4
            "print $x;\n",                         // 5
        );
        server.test_apply_did_open(uri, text, 1)?;
        server.test_index_file_in_building_state(uri, text).map_err(std::io::Error::other)?;
        server.test_simulate_indexing_complete();

        let outer_i = lexical_reference_points(&server, uri, 0, 4, true)?;
        assert!(
            outer_i.contains(&("conditions.pl".to_owned(), 2, 6)),
            "the outer $i's use after the C-style for must stay: {outer_i:?}"
        );
        let outer_x = lexical_reference_points(&server, uri, 3, 4, true)?;
        assert!(
            outer_x.contains(&("conditions.pl".to_owned(), 5, 6)),
            "the outer $x's use after the if must stay: {outer_x:?}"
        );

        // A cursor on the later use resolves to the outer binding too, so the
        // outer declaration stays and the loop's own `$i` does not decide it.
        let from_later_i = lexical_reference_points(&server, uri, 2, 7, true)?;
        assert!(
            from_later_i.contains(&("conditions.pl".to_owned(), 0, 3)),
            "a cursor after the C-style for must keep the outer declaration: {from_later_i:?}"
        );
        let from_later_x = lexical_reference_points(&server, uri, 5, 7, true)?;
        assert!(
            from_later_x.contains(&("conditions.pl".to_owned(), 3, 3)),
            "a cursor after the if must keep the outer declaration: {from_later_x:?}"
        );

        // After a loop-header `my` goes out of reach, an `our` of the same
        // spelling is what the later use names: it must not be filtered.
        let our_uri = "file:///F:/refs18368/our_after_loop.pl";
        let our_text = "our $count;\nfor (my $count = 0; $count < 3; $count++) {}\nprint $count;\n";
        server.test_apply_did_open(our_uri, our_text, 1)?;
        let params = json!({
            "textDocument": {"uri": our_uri},
            "position": {"line": 2, "character": 7},
            "context": {"includeDeclaration": true}
        });
        assert!(
            server.file_local_lexical_scope(&params).is_none(),
            "a use after the loop names the `our`, not the loop's `my`"
        );
        Ok(())
    }

    /// #18368: the cursor keeps HIR's binding where HIR is right: a
    /// `foreach` list names the outer variable, `$h{k}` names `%h`, and a
    /// `my` inside a block within an `if` header ends with that block.
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    #[test]
    fn references_on_file_local_lexical_resolve_matches_perl_binding() -> Result<(), Box<dyn Error>>
    {
        let server = crate::runtime::LspServer::default();
        let cases: [(&str, &str, u32, u32, &str); 4] = [
            (
                "foreach_list.pl",
                "my $node = root();\nfor my $node ($node->children) { }\n",
                1,
                15,
                "my $node = root",
            ),
            ("hash_only.pl", "my %h = (k => 1);\nprint $h{k};\n", 1, 7, "my %h"),
            ("hash_and_scalar.pl", "my %seen;\nmy $seen = 0;\n$seen{x}++;\n", 2, 1, "my %seen"),
            (
                "block_in_header.pl",
                "my $t = 1;\nif (grep { my $t = $_; $t } @list) {\n    print $t;\n}\n",
                2,
                11,
                "my $t = 1",
            ),
        ];
        for (file, text, line, character, declaration) in cases {
            let uri = format!("file:///F:/refs18368/{file}");
            server.test_apply_did_open(&uri, text, 1)?;
            let params = json!({
                "textDocument": {"uri": uri},
                "position": {"line": line, "character": character},
                "context": {"includeDeclaration": true}
            });
            let scope = server
                .file_local_lexical_scope(&params)
                .ok_or_else(|| format!("{file}: cursor must resolve to a file-local lexical"))?;
            let expected = text.find(declaration).ok_or("fixture declaration")? + 3;
            assert_eq!(
                scope.start, expected,
                "{file}: cursor must resolve to the binding Perl uses ({declaration})"
            );
        }
        Ok(())
    }

    /// #18368 positive control: a package (`our`) variable is shared across
    /// files, so it never resolves to a file-local scope and its cross-file
    /// references keep the cascade's answer.
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    #[test]
    fn references_on_package_variable_keep_cross_file_uses() -> Result<(), Box<dyn Error>> {
        let server = crate::runtime::LspServer::default();
        let lib_uri = "file:///F:/refs18368/lib/Shared.pm";
        let main_uri = "file:///F:/refs18368/uses_shared.pl";
        let lib_text = "package Shared;\nour $count = 0;\nsub bump { $count++ }\n1;\n";
        let main_text = "package Shared;\nour $count;\nprint $count;\n";
        for (uri, text) in [(lib_uri, lib_text), (main_uri, main_text)] {
            server.test_apply_did_open(uri, text, 1)?;
            server.test_index_file_in_building_state(uri, text).map_err(std::io::Error::other)?;
        }
        server.test_simulate_indexing_complete();
        let params = json!({
            "textDocument": {"uri": lib_uri},
            "position": {"line": 1, "character": 5},
            "context": {"includeDeclaration": true}
        });
        assert!(
            server.file_local_lexical_scope(&params).is_none(),
            "an `our` variable must not resolve to a file-local lexical scope"
        );
        let refs = lexical_reference_points(&server, lib_uri, 1, 5, true)?;
        assert!(
            refs.iter().any(|(file, ..)| file == "uses_shared.pl"),
            "a package variable's uses in another file must stay: {refs:?}"
        );
        Ok(())
    }

    /// One file with same-named lexicals in nested blocks, closures, separate
    /// subs and two packages, plus a package variable (#18175).
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    const SAME_NAMED_LEXICALS: &str = concat!(
        "use strict;\n",
        "package Alpha;\n",
        "sub one {\n",
        "    my $count = 1;\n",
        "    print $count;\n",
        "    {\n",
        "        my $count = 2;\n",
        "        print $count;\n",
        "    }\n",
        "    print $count;\n",
        "    my $cb = sub { my $count = 3; return $count; };\n",
        "    my $cl = sub { return $count + 1; };\n",
        "    return $count;\n",
        "}\n",
        "sub two {\n",
        "    my $count = 10;\n",
        "    return $count * 2;\n",
        "}\n",
        "package Beta;\n",
        "my $count = 99;\n",
        "sub three { return $count; }\n",
        "for my $count (1..3) { print $count; }\n",
        "print $count;\n",
        "our $total = 1;\n",
        "print $total;\n",
    );

    /// Interpolation, `my $x = $x`, header declarations and block packages.
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    const SHADOWED_INTERPOLATION: &str = concat!(
        "use strict;\n",
        "my %h = (a => 1);\n",
        "my @list = (1, 2);\n",
        "sub uses { my %h; $h{x} = 1; return scalar keys %h; }\n",
        "print $h{a}, $list[0], scalar(@list);\n",
        "my $x = 5;\n",
        "{ my $x = $x + 1; print \"inner $x\\n\"; }\n",
        "print \"outer $x\\n\";\n",
        "if ((my $n = 3) > 1) { print $n; }\n",
        "my $n = 7;\n",
        "print $n;\n",
        "package Gamma {\n",
        "    my $x = 'g';\n",
        "    sub g { my $f = sub { my $g = sub { return $x; }; return $g->(); }; return $f->(); }\n",
        "}\n",
        "sub counter { state $calls = 0; $calls++; return $calls; }\n",
        "print $x;\n",
    );

    /// `(cursor line, cursor character, expected start points)` for both
    /// rename and highlight on [`SAME_NAMED_LEXICALS`].
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    const SAME_NAMED_LEXICAL_CASES: &[(u32, u32, &[(u64, u64)])] = &[
        // sub one's outer `my $count`, from its declaration and from a closure use
        (3, 9, &[(3, 7), (4, 10), (9, 10), (11, 26), (12, 11)]),
        (11, 26, &[(3, 7), (4, 10), (9, 10), (11, 26), (12, 11)]),
        // the nested block's own `my $count`
        (6, 13, &[(6, 11), (7, 14)]),
        // a closure's own `my $count`
        (10, 22, &[(10, 22), (10, 41)]),
        // another sub's `my $count`
        (15, 7, &[(15, 7), (16, 11)]),
        // package Beta's file-level `my $count`, from its declaration and uses
        (19, 4, &[(19, 3), (20, 19), (22, 6)]),
        (20, 19, &[(19, 3), (20, 19), (22, 6)]),
        (22, 7, &[(19, 3), (20, 19), (22, 6)]),
        // a `foreach` loop variable
        (21, 8, &[(21, 7), (21, 29)]),
        // a package variable keeps its existing answer
        (23, 5, &[(23, 4), (24, 6)]),
    ];

    /// The same cases on [`SHADOWED_INTERPOLATION`].
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    const SHADOWED_INTERPOLATION_CASES: &[(u32, u32, &[(u64, u64)])] = &[
        // the outer `$x` owns the right-hand `$x` of `my $x = $x + 1` and its
        // own interpolation, not the inner block's `"inner $x"`
        (16, 8, &[(5, 3), (6, 10), (7, 13), (16, 6)]),
        (6, 6, &[(6, 5), (6, 31)]),
        // a header declaration and a later same-named `my`
        (8, 9, &[(8, 8), (8, 29)]),
        (9, 4, &[(9, 3), (10, 6)]),
        // a block package's `my $x`, used from a nested closure
        (12, 7, &[(12, 7), (13, 47)]),
        // a file `my %h` against a sub's own `my %h`
        (1, 4, &[(1, 3), (4, 6)]),
    ];

    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    fn rename_points(
        server: &crate::runtime::LspServer,
        uri: &str,
        line: u32,
        character: u32,
    ) -> Result<Result<Vec<(u64, u64)>, JsonRpcError>, Box<dyn Error>> {
        let outcome = server.handle_rename_workspace(Some(json!({
            "textDocument": {"uri": uri},
            "position": {"line": line, "character": character},
            "newName": "renamed"
        })));
        let edit = match outcome {
            Ok(edit) => edit.ok_or("missing rename result")?,
            Err(error) => return Ok(Err(error)),
        };
        let mut points = Vec::new();
        let mut push = |file_uri: &str, edits: &Value| -> Result<(), Box<dyn Error>> {
            if file_uri != uri {
                return Err(format!("rename edited another file: {file_uri}").into());
            }
            for text_edit in edits.as_array().ok_or("edits is not an array")? {
                points.push((
                    text_edit["range"]["start"]["line"].as_u64().ok_or("start line")?,
                    text_edit["range"]["start"]["character"].as_u64().ok_or("start character")?,
                ));
            }
            Ok(())
        };
        if let Some(changes) = edit.get("changes").and_then(Value::as_object) {
            for (file_uri, edits) in changes {
                push(file_uri, edits)?;
            }
        }
        if let Some(document_changes) = edit.get("documentChanges").and_then(Value::as_array) {
            for change in document_changes {
                let file_uri = change["textDocument"]["uri"].as_str().ok_or("change uri")?;
                push(file_uri, &change["edits"])?;
            }
        }
        points.sort();
        Ok(Ok(points))
    }

    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    fn highlight_points(
        server: &crate::runtime::LspServer,
        uri: &str,
        line: u32,
        character: u32,
    ) -> Result<Vec<(u64, u64)>, Box<dyn Error>> {
        let result = server
            .handle_document_highlight(Some(json!({
                "textDocument": {"uri": uri},
                "position": {"line": line, "character": character}
            })))?
            .ok_or("missing highlight result")?;
        let mut points = result
            .as_array()
            .ok_or("highlight result is not an array")?
            .iter()
            .map(|highlight| {
                Ok((
                    highlight["range"]["start"]["line"].as_u64().ok_or("start line")?,
                    highlight["range"]["start"]["character"].as_u64().ok_or("start character")?,
                ))
            })
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
        points.sort();
        Ok(points)
    }

    /// #18175: renaming a file-local `my`/`state` edits only that binding's
    /// occurrences, never a same-named variable of another sub, nested block,
    /// closure or package, in either an open neighbour file or this one. A
    /// rename that would leave an occurrence HIR binds to the variable
    /// unrenamed is refused. Occurrences HIR does not record are not checked.
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    #[test]
    fn rename_on_file_local_lexical_edits_only_its_binding() -> Result<(), Box<dyn Error>> {
        let server = crate::runtime::LspServer::new();
        let uri = "file:///workspace/same_named.pl";
        let neighbour = "file:///workspace/neighbour.pl";
        server.test_apply_did_open(uri, SAME_NAMED_LEXICALS, 1)?;
        server.test_apply_did_open(neighbour, "my $count = 0;\nprint $count;\n", 1)?;
        let interpolation_uri = "file:///workspace/interpolation.pl";
        server.test_apply_did_open(interpolation_uri, SHADOWED_INTERPOLATION, 1)?;
        for (case_uri, cases) in
            [(uri, SAME_NAMED_LEXICAL_CASES), (interpolation_uri, SHADOWED_INTERPOLATION_CASES)]
        {
            for (line, character, expected) in cases {
                match rename_points(&server, case_uri, *line, *character)? {
                    Ok(points) => assert_eq!(
                        points, *expected,
                        "rename at {line}:{character} in {case_uri} must edit exactly its binding"
                    ),
                    Err(error) => {
                        return Err(format!(
                            "rename at {line}:{character} in {case_uri} was refused: {error:?}"
                        )
                        .into());
                    }
                }
            }
        }

        // From the outer `my $x` declaration the rename tier misses the
        // right-hand `$x` in `my $x = $x + 1`. Renaming without it would bind
        // that use to the inner `$x`, so the rename must be refused unless it
        // is complete.
        match rename_points(&server, interpolation_uri, 5, 4)? {
            Ok(points) => assert_eq!(points, vec![(5, 3), (6, 10), (7, 13), (16, 6)]),
            Err(error) => assert_eq!(error.code, crate::protocol::REQUEST_FAILED),
        }
        Ok(())
    }

    /// #18175: document highlight on a file-local `my`/`state` marks exactly
    /// that binding's occurrences.
    #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
    #[test]
    fn document_highlight_on_file_local_lexical_marks_only_its_binding()
    -> Result<(), Box<dyn Error>> {
        let server = crate::runtime::LspServer::new();
        let uri = "file:///workspace/same_named_highlight.pl";
        let interpolation_uri = "file:///workspace/interpolation_highlight.pl";
        server.test_apply_did_open(uri, SAME_NAMED_LEXICALS, 1)?;
        server.test_apply_did_open(interpolation_uri, SHADOWED_INTERPOLATION, 1)?;
        let outer_from_declaration: &[(u64, u64)] = &[(5, 3), (6, 10), (7, 13), (16, 6)];
        for (case_uri, cases) in [
            (uri, SAME_NAMED_LEXICAL_CASES),
            (interpolation_uri, SHADOWED_INTERPOLATION_CASES),
            (interpolation_uri, &[(5, 4, outer_from_declaration)][..]),
        ] {
            for (line, character, expected) in cases {
                assert_eq!(
                    highlight_points(&server, case_uri, *line, *character)?,
                    *expected,
                    "highlight at {line}:{character} in {case_uri} must mark exactly its binding"
                );
            }
        }
        Ok(())
    }
}
