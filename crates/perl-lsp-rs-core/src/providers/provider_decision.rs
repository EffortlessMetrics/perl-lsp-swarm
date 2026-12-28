//! Provider decision explanation model.
//!
//! This module defines the internal, serializable shape that later LSP UX can
//! expose when a user asks why a provider acted, fell back, shadowed a result,
//! or blocked an unsafe edit. It does not change live provider behavior.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use perl_semantic_facts::{
    Confidence, Provenance, ProviderFactFreshness, ProviderFactSourceKind, ProviderFactTrace,
    ProviderSurface,
};

/// Current additive provider-decision explanation schema version.
pub const PROVIDER_DECISION_SCHEMA_VERSION: &str = "provider_decision.v1";

/// Copyable provider-decision bug-report payload schema version.
pub const PROVIDER_DECISION_COPYABLE_PAYLOAD_VERSION: &str = "provider_decision_bug_report.v1";

/// Editor surface that made or considered a provider decision.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderDecisionProvider {
    /// Completion provider.
    Completion,
    /// Goto-definition provider.
    GotoDefinition,
    /// Type-definition provider.
    TypeDefinition,
    /// References provider.
    References,
    /// Hover provider.
    Hover,
    /// Diagnostics provider.
    Diagnostics,
    /// Rename provider.
    Rename,
    /// Safe-delete provider.
    SafeDelete,
    /// Workspace-symbol provider.
    WorkspaceSymbols,
    /// Document-symbol provider.
    DocumentSymbols,
    /// Semantic-token provider.
    SemanticTokens,
    /// Module-resolution or `@INC` provider surface.
    ModuleResolution,
    /// DAP module-path surface.
    DapModulePaths,
    /// Perl or Perl-adjacent subprocess seam.
    PerlSubprocess,
    /// Workspace trust report surface (report-only boundary).
    WorkspaceTrustReport,
    /// Surface is not known to this schema version.
    Unknown,
}

impl From<ProviderSurface> for ProviderDecisionProvider {
    fn from(surface: ProviderSurface) -> Self {
        match surface {
            ProviderSurface::Diagnostics => Self::Diagnostics,
            ProviderSurface::Completion => Self::Completion,
            ProviderSurface::Hover => Self::Hover,
            ProviderSurface::Definition => Self::GotoDefinition,
            ProviderSurface::References => Self::References,
            ProviderSurface::Rename => Self::Rename,
            ProviderSurface::SafeDelete => Self::SafeDelete,
            ProviderSurface::WorkspaceSymbols => Self::WorkspaceSymbols,
            ProviderSurface::DocumentSymbols => Self::DocumentSymbols,
            ProviderSurface::SemanticTokens => Self::SemanticTokens,
            _ => Self::Unknown,
        }
    }
}

/// High-level decision a provider made for a request.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderDecisionOutcome {
    /// Provider returned a live result.
    Acted,
    /// Provider used a conservative fallback.
    Fallback,
    /// Provider refused an unsafe or unsupported action.
    Blocked,
    /// Provider recorded proof without driving live behavior.
    Shadowed,
}

/// Machine-readable reason for a provider decision.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderDecisionReason {
    /// Fresh, high-confidence, source-backed fact was sufficient.
    SourceBackedHighConfidence,
    /// Multiple low-confidence candidates made the exact answer unsafe.
    AmbiguousLowConfidenceCandidates,
    /// Fact existed but was stale relative to the request.
    StaleFact,
    /// Fact existed but did not meet the confidence threshold.
    LowConfidenceFact,
    /// Candidate came from generated or no-source information.
    GeneratedNoSource,
    /// Dynamic Perl boundary prevented static certainty.
    DynamicBoundary,
    /// Provider surface is unsupported for this request.
    Unsupported,
    /// No usable fact existed.
    MissingFact,
    /// Provider only emitted a shadow receipt.
    ShadowOnly,
    /// Edit-producing provider blocked a potentially unsafe edit.
    UnsafeEditBlocked,
    /// Provider policy selected a fallback path.
    FallbackPolicy,
    /// Reason is unknown to this schema version.
    Unknown,
}

/// Coarse fact source serialized for explain-provider responses.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderDecisionFactSource {
    /// Parser syntax, token, or AST source.
    ParserSyntax,
    /// Legacy workspace index or provider-local data.
    LegacyWorkspace,
    /// Canonical semantic fact graph.
    SemanticFact,
    /// Compiler substrate fact.
    CompilerFact,
    /// Framework adapter projection.
    FrameworkAdapter,
    /// Dynamic-boundary fact.
    DynamicBoundary,
    /// Fallback path.
    Fallback,
    /// Unknown source.
    Unknown,
}

impl ProviderDecisionFactSource {
    /// Whether this source is allowed to drive a high-confidence live action.
    pub fn is_source_backed(self) -> bool {
        matches!(
            self,
            Self::ParserSyntax | Self::LegacyWorkspace | Self::SemanticFact | Self::CompilerFact
        )
    }
}

impl From<ProviderFactSourceKind> for ProviderDecisionFactSource {
    fn from(source: ProviderFactSourceKind) -> Self {
        match source {
            ProviderFactSourceKind::ParserSyntax => Self::ParserSyntax,
            ProviderFactSourceKind::LegacyWorkspace => Self::LegacyWorkspace,
            ProviderFactSourceKind::SemanticFact => Self::SemanticFact,
            ProviderFactSourceKind::CompilerFact => Self::CompilerFact,
            ProviderFactSourceKind::FrameworkAdapter => Self::FrameworkAdapter,
            ProviderFactSourceKind::DynamicBoundary => Self::DynamicBoundary,
            ProviderFactSourceKind::Fallback => Self::Fallback,
            ProviderFactSourceKind::Unknown => Self::Unknown,
            _ => Self::Unknown,
        }
    }
}

/// Confidence vocabulary for provider explanations.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderDecisionConfidence {
    /// High confidence.
    High,
    /// Medium confidence.
    Medium,
    /// Low confidence.
    Low,
}

impl From<Confidence> for ProviderDecisionConfidence {
    fn from(confidence: Confidence) -> Self {
        match confidence {
            Confidence::High => Self::High,
            Confidence::Medium => Self::Medium,
            Confidence::Low => Self::Low,
        }
    }
}

/// Freshness vocabulary for provider explanations.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderDecisionFreshness {
    /// Fact is fresh for this request.
    Fresh,
    /// Fact exists but is stale.
    Stale,
    /// Freshness is unknown.
    Unknown,
    /// Freshness does not apply to this source.
    NotApplicable,
}

impl From<ProviderFactFreshness> for ProviderDecisionFreshness {
    fn from(freshness: ProviderFactFreshness) -> Self {
        match freshness {
            ProviderFactFreshness::Fresh => Self::Fresh,
            ProviderFactFreshness::Stale => Self::Stale,
            ProviderFactFreshness::Unknown => Self::Unknown,
            ProviderFactFreshness::NotApplicable => Self::NotApplicable,
            _ => Self::Unknown,
        }
    }
}

/// Fallback or refusal path selected by a provider.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderDecisionFallback {
    /// No fallback was needed.
    None,
    /// Existing provider implementation handled the request.
    LegacyProvider,
    /// Provider returned no result.
    NoResult,
    /// Provider refused to edit.
    NoEdit,
    /// User confirmation is required before acting.
    RequireConfirmation,
    /// Workspace facts must be refreshed before acting.
    RefreshWorkspaceFacts,
    /// Provider emitted only a shadow receipt.
    ShadowReceiptOnly,
}

/// Granular blocker recorded when a provider refuses or falls back.
///
/// Optional companion to [`ProviderDecisionReason`]: where `reason` explains the
/// decision class, `blocker` names the specific guard that fired. The vocabulary
/// matches the `blocker` enum in `schemas/provider_decision.v1.schema.json` and
/// PLSP-SPEC-0016. It must not contradict the normalized `decision`, `reason`,
/// `fact_source`, `confidence`, or `freshness` fields.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderDecisionBlocker {
    /// Candidate came from generated or no-source information.
    GeneratedNoSource,
    /// Dynamic Perl boundary prevented static certainty.
    DynamicBoundary,
    /// Fact existed but was stale relative to the request.
    StaleFact,
    /// Fact did not meet the confidence threshold.
    LowConfidence,
    /// Multiple candidates left the identity ambiguous.
    AmbiguousIdentity,
    /// Symbol is imported or re-exported across module boundaries.
    ImportedExported,
    /// Symbol is reached through a typeglob alias.
    TypeglobAlias,
    /// Symbol is provided by an AUTOLOAD path.
    Autoload,
    /// Reference is resolved through a symbolic reference.
    SymbolicRef,
    /// Module is loaded through a dynamic `require`.
    DynamicRequire,
    /// Rollback proof was missing for an edit-producing action.
    RollbackMissing,
    /// Only a current-source reference was available.
    CurrentSourceReference,
    /// Only a workspace-level reference was available.
    WorkspaceReference,
    /// Fact class is not supported for this request.
    UnsupportedFactClass,
    /// An unsafe edit was blocked.
    UnsafeEditBlocked,
    /// No usable fact existed.
    MissingFact,
    /// Provider policy selected a fallback path.
    FallbackPolicy,
    /// Blocker is unknown to this schema version.
    Unknown,
}

/// Request position summary safe to include in copyable bug reports.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDecisionRequestPosition {
    /// URI scheme only, not the full workspace path.
    #[serde(default)]
    pub uri_scheme: Option<String>,
    /// Zero-based request line when the caller can provide it.
    #[serde(default)]
    pub line: Option<u32>,
    /// Zero-based request character when the caller can provide it.
    #[serde(default)]
    pub character: Option<u32>,
}

impl ProviderDecisionRequestPosition {
    /// Construct a request position summary.
    pub fn new(uri_scheme: Option<String>, line: Option<u32>, character: Option<u32>) -> Self {
        Self { uri_scheme, line, character }
    }
}

/// Copyable provider-decision payload for local bug reports.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDecisionCopyablePayload {
    /// Additive payload schema version.
    pub schema_version: String,
    /// `perl-lsp` package version that produced the payload.
    pub perl_lsp_version: String,
    /// Workspace root class, such as `none`, `single_root`, or `multi_root`.
    pub workspace_root_class: String,
    /// Redacted workspace root identity. Raw paths are intentionally omitted.
    pub workspace_root_hash: Option<String>,
    /// Request position summary when available.
    pub request_position: Option<ProviderDecisionRequestPosition>,
    /// Provider surface that made the decision.
    pub provider: ProviderDecisionProvider,
    /// Live, fallback, blocked, or shadowed outcome.
    pub decision: ProviderDecisionOutcome,
    /// Machine-readable reason for the decision.
    pub reason: ProviderDecisionReason,
    /// Coarse fact source used for the decision.
    pub fact_source: ProviderDecisionFactSource,
    /// Confidence in the fact or fallback.
    pub confidence: ProviderDecisionConfidence,
    /// Freshness of the fact relative to the request.
    pub freshness: ProviderDecisionFreshness,
    /// Fallback or refusal path.
    pub fallback: ProviderDecisionFallback,
    /// Whether the decision crossed a dynamic Perl boundary.
    pub dynamic_boundary: bool,
    /// Optional receipt identifier for support triage.
    pub receipt_id: Option<String>,
    /// Optional real-workspace or UX scenario identifier.
    pub scenario: Option<String>,
    /// Support-tier claim map link for this provider family.
    pub support_tier_link: String,
    /// Human-readable explanation paired with the structured payload.
    pub user_message: Option<String>,
    /// Optional normalized provider-local receipt supplied by the caller or runtime.
    pub request_receipt: Option<Value>,
}

impl ProviderDecisionCopyablePayload {
    /// Construct a copyable bug-report payload from a provider explanation.
    pub fn from_explanation(
        explanation: &ProviderDecisionExplanation,
        perl_lsp_version: impl Into<String>,
        workspace_root_class: impl Into<String>,
        workspace_root_hash: Option<String>,
        request_position: Option<ProviderDecisionRequestPosition>,
        support_tier_link: impl Into<String>,
    ) -> Self {
        Self {
            schema_version: PROVIDER_DECISION_COPYABLE_PAYLOAD_VERSION.to_string(),
            perl_lsp_version: perl_lsp_version.into(),
            workspace_root_class: workspace_root_class.into(),
            workspace_root_hash,
            request_position,
            provider: explanation.provider,
            decision: explanation.decision,
            reason: explanation.reason,
            fact_source: explanation.fact_source,
            confidence: explanation.confidence,
            freshness: explanation.freshness,
            fallback: explanation.fallback,
            dynamic_boundary: explanation.dynamic_boundary,
            receipt_id: explanation.receipt_id.clone(),
            scenario: explanation.scenario.clone(),
            support_tier_link: support_tier_link.into(),
            user_message: explanation.user_message.clone(),
            request_receipt: explanation.request_receipt.clone(),
        }
    }
}

/// Serializable explanation for one provider decision.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDecisionExplanation {
    /// Additive schema version for command consumers and bug-report payloads.
    #[serde(default = "provider_decision_schema_version")]
    pub schema_version: String,
    /// Provider surface that made the decision.
    pub provider: ProviderDecisionProvider,
    /// Live, fallback, blocked, or shadowed outcome.
    pub decision: ProviderDecisionOutcome,
    /// Machine-readable reason for the decision.
    pub reason: ProviderDecisionReason,
    /// Coarse fact source used for the decision.
    pub fact_source: ProviderDecisionFactSource,
    /// Confidence in the fact or fallback.
    pub confidence: ProviderDecisionConfidence,
    /// Freshness of the fact relative to the request.
    pub freshness: ProviderDecisionFreshness,
    /// Whether the decision crossed a dynamic Perl boundary.
    pub dynamic_boundary: bool,
    /// Fallback or refusal path.
    pub fallback: ProviderDecisionFallback,
    /// Optional receipt identifier for bug reports and support triage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt_id: Option<String>,
    /// Optional real-workspace or UX scenario identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scenario: Option<String>,
    /// Optional request-local provider receipt supplied by the caller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_receipt: Option<Value>,
    /// Optional human-readable explanation for command palettes, output
    /// channels, and copyable bug reports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_message: Option<String>,
    /// Optional local bug-report payload that users can copy explicitly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copyable_payload: Option<ProviderDecisionCopyablePayload>,
    /// Optional granular blocker naming the specific guard that fired.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocker: Option<ProviderDecisionBlocker>,
    /// Optional spec claim boundary that scopes what this decision may claim.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_boundary: Option<String>,
}

impl ProviderDecisionExplanation {
    /// Construct a provider decision explanation from explicit fields.
    // Justification: the model mirrors the stable explain-provider payload fields.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        provider: ProviderDecisionProvider,
        decision: ProviderDecisionOutcome,
        reason: ProviderDecisionReason,
        fact_source: ProviderDecisionFactSource,
        confidence: ProviderDecisionConfidence,
        freshness: ProviderDecisionFreshness,
        dynamic_boundary: bool,
        fallback: ProviderDecisionFallback,
    ) -> Self {
        Self {
            schema_version: provider_decision_schema_version(),
            provider,
            decision,
            reason,
            fact_source,
            confidence,
            freshness,
            dynamic_boundary,
            fallback,
            receipt_id: None,
            scenario: None,
            request_receipt: None,
            user_message: None,
            copyable_payload: None,
            blocker: None,
            claim_boundary: None,
        }
    }

    /// Construct a provider decision explanation from a provider fact trace.
    pub fn from_trace(
        decision: ProviderDecisionOutcome,
        reason: ProviderDecisionReason,
        fallback: ProviderDecisionFallback,
        trace: &ProviderFactTrace,
    ) -> Self {
        Self::new(
            trace.surface.into(),
            decision,
            reason,
            trace.source.into(),
            trace.confidence.into(),
            trace.freshness.into(),
            trace_is_dynamic_boundary(trace),
            fallback,
        )
    }

    /// Attach a stable receipt identifier.
    pub fn with_receipt_id(mut self, receipt_id: impl Into<String>) -> Self {
        self.receipt_id = Some(receipt_id.into());
        self
    }

    /// Attach a real-workspace or UX scenario identifier.
    pub fn with_scenario(mut self, scenario: impl Into<String>) -> Self {
        self.scenario = Some(scenario.into());
        self
    }

    /// Attach a request-local provider receipt.
    pub fn with_request_receipt(mut self, receipt: Value) -> Self {
        self.request_receipt = Some(normalize_provider_decision_receipt(receipt));
        self
    }

    /// Attach a human-readable explanation.
    pub fn with_user_message(mut self, message: impl Into<String>) -> Self {
        self.user_message = Some(message.into());
        self
    }

    /// Attach a local copyable bug-report payload.
    pub fn with_copyable_payload(mut self, payload: ProviderDecisionCopyablePayload) -> Self {
        self.copyable_payload = Some(payload);
        self
    }

    /// Attach a granular blocker naming the specific guard that fired.
    pub fn with_blocker(mut self, blocker: ProviderDecisionBlocker) -> Self {
        self.blocker = Some(blocker);
        self
    }

    /// Attach a spec claim boundary that scopes what this decision may claim.
    pub fn with_claim_boundary(mut self, claim_boundary: impl Into<String>) -> Self {
        self.claim_boundary = Some(claim_boundary.into());
        self
    }

    /// Whether this decision may safely drive a live provider action.
    ///
    /// Edit-producing providers still need their own narrower safety checks. This
    /// method only captures the shared trust baseline: acted, fresh, high
    /// confidence, source-backed, no dynamic boundary, and no fallback.
    pub fn is_safe_to_act(&self) -> bool {
        self.decision == ProviderDecisionOutcome::Acted
            && self.fact_source.is_source_backed()
            && self.confidence == ProviderDecisionConfidence::High
            && self.freshness == ProviderDecisionFreshness::Fresh
            && !self.dynamic_boundary
            && self.fallback == ProviderDecisionFallback::None
    }

    /// Whether this explanation records a provider refusal that protects edits.
    pub fn blocks_user_edit(&self) -> bool {
        self.decision == ProviderDecisionOutcome::Blocked
            && matches!(
                self.fallback,
                ProviderDecisionFallback::NoEdit | ProviderDecisionFallback::RequireConfirmation
            )
    }
}

/// Format a provider decision explanation as a compact user-facing message.
///
/// The structured fields remain the source of truth. This formatter gives
/// command-palette and output-channel consumers a readable summary without
/// requiring every client to understand the provider receipt schema.
pub fn format_provider_decision_explanation(explanation: &ProviderDecisionExplanation) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "{} {}.",
        provider_label(explanation.provider),
        decision_label(explanation.decision)
    ));
    lines.push(reason_sentence(explanation.reason).to_string());
    lines.push(format!("Fact source: {}.", fact_source_label(explanation.fact_source)));
    lines.push(format!(
        "Confidence: {}. Freshness: {}.",
        confidence_label(explanation.confidence),
        freshness_label(explanation.freshness)
    ));
    lines.push(dynamic_boundary_sentence(explanation.dynamic_boundary).to_string());

    if explanation.fallback != ProviderDecisionFallback::None {
        lines.push(format!("Fallback: {}.", fallback_label(explanation.fallback)));
    }

    if let Some(request_message) = explanation
        .request_receipt
        .as_ref()
        .and_then(|receipt| receipt.get("user_message"))
        .and_then(Value::as_str)
    {
        lines.push(format!("Request detail: {request_message}"));
    }

    // Receipt identity and scenario remain in the structured response and raw
    // output. Installed clients need a summary that does not depend on a checkout.
    lines.join("\n")
}

/// Describe what one recorded request did, from its normalized receipt.
///
/// [`format_provider_decision_explanation`] describes a provider's default
/// policy. This describes one request, and claims only what the receipt
/// records: an empty, incomplete, fallback, refused, or failed request never
/// reads as a confident answer.
pub fn format_provider_request_outcome(
    provider: ProviderDecisionProvider,
    receipt: &Value,
) -> String {
    let label = provider_label(provider);
    let text = |key: &str| receipt.get(key).and_then(Value::as_str);
    let decision = text("decision").unwrap_or_default();
    let reason = text("reason").unwrap_or_default();
    let error = receipt.pointer("/provider_error/message").and_then(Value::as_str);
    let count = recorded_result_count(receipt);
    let index_reason = incomplete_index_reason(receipt);
    let mut lines = Vec::new();
    let mut answered = false;

    if decision == "blocked" {
        lines.push(format!("{label} blocked."));
        lines.extend(request_reason_line(reason));
        lines.extend(error.map(|message| format!("Details: {message}")));
    } else if error.is_some() || reason == "provider_error" {
        lines.push(format!("{label} failed, so this request has no answer."));
        lines.extend(error.map(|message| format!("Details: {message}")));
    } else if count == Some(0) || (count.is_none() && reason == "no_result") {
        if provider == ProviderDecisionProvider::Rename {
            lines.push(format!("{label} made no edits."));
            lines.extend(request_reason_line(reason));
        } else if let Some(index_reason) = index_reason {
            lines
                .push(format!("{label} found no result, but the workspace index is not complete."));
            lines.push("A match may still exist in files that are not indexed.".to_string());
            lines.push(format!("Index state: {index_reason}."));
        } else if search_stopped_early(receipt) {
            lines.push(format!("{label} found no result, but the search stopped early."));
            lines.push("A match may still exist in files that were not searched.".to_string());
        } else {
            lines.push(format!("{label} found no result."));
            lines.extend(request_reason_line(reason));
            if text("freshness") != Some("fresh") {
                lines.push(
                    "The search was not confirmed against current source, so a match may exist."
                        .to_string(),
                );
            }
        }
    } else if let Some(count) = count {
        answered = true;
        let noun = match (provider, count) {
            (ProviderDecisionProvider::Rename, 1) => "edit",
            (ProviderDecisionProvider::Rename, _) => "edits",
            (_, 1) => "result",
            _ => "results",
        };
        lines.push(format!("{label} answered with {count} {noun}."));
        lines.push(answer_evidence_sentence(receipt, decision, reason).to_string());
        if let Some(index_reason) = index_reason {
            lines.push(format!(
                "The workspace index is not complete ({index_reason}), so there may be more."
            ));
        }
        if search_stopped_early(receipt) {
            lines.push("The search stopped early, so there may be more.".to_string());
        }
    } else {
        lines.push(match decision {
            "acted" => format!("{label} answered."),
            "shadowed" => format!("{label} stayed shadow-only."),
            _ => format!("{label} used fallback."),
        });
        lines.extend(request_reason_line(reason));
    }

    if receipt.get("dynamic_boundary").and_then(Value::as_bool) == Some(true) {
        lines.push(dynamic_boundary_sentence(true).to_string());
    }
    if answered {
        let confidence = match text("confidence") {
            Some("high") if !answer_is_proven(receipt, decision, reason) => "not established",
            Some(confidence @ ("high" | "medium" | "low")) => confidence,
            _ => "unknown",
        };
        lines.push(format!("Confidence: {confidence}."));
    }
    let freshness = match text("freshness") {
        Some("fresh") => "fresh",
        Some("stale") => "stale",
        Some("not_applicable") => "not applicable",
        _ => "unknown",
    };
    lines.push(format!("Attached request freshness: {freshness}."));
    if let Some(detail) = text("user_message") {
        lines.push(format!("Request detail: {detail}"));
    }
    lines.join("\n")
}

/// Number of results the request returned, under any provider's field name.
fn recorded_result_count(receipt: &Value) -> Option<u64> {
    ["result_count", "live_provider_result_count", "item_count", "live_provider_edit_count"]
        .iter()
        .find_map(|key| receipt.get(*key).and_then(Value::as_u64))
}

/// Why the workspace index did not cover the request, when the receipt says so.
fn incomplete_index_reason(receipt: &Value) -> Option<&str> {
    let text = |key: &str| receipt.get(key).and_then(Value::as_str);
    let partial = text("index_state") == Some("partial")
        || text("workspace_index_state") == Some("partial")
        || matches!(text("reason"), Some("workspace_index_not_ready" | "partial_index"));
    partial.then(|| {
        text("index_reason").or_else(|| text("workspace_index_reason")).unwrap_or("incomplete")
    })
}

/// Whether a budget, deadline, or cancellation cut the search short.
fn search_stopped_early(receipt: &Value) -> bool {
    ["budget_exhausted", "deadline_exhausted"]
        .iter()
        .any(|key| receipt.get(*key).and_then(Value::as_bool) == Some(true))
        || matches!(
            receipt.get("fallback_completeness").and_then(Value::as_str),
            Some("partial" | "cancelled")
        )
}

/// Number of returned results the receipt proves individually, for the providers
/// that count them.
fn recorded_proven_count(receipt: &Value) -> Option<u64> {
    let number = |value: &Value, key: &str| value.get(key).and_then(Value::as_u64);
    // Semantic tokens prove individual tokens, one trace per token class.
    if let Some(traces) = receipt.get("acted_class_traces").and_then(Value::as_array) {
        return Some(traces.iter().filter_map(|t| number(t, "live_token_match_count")).sum());
    }
    number(receipt, "live_token_match_count")
        .or_else(|| number(receipt, "compiler_fact_item_count"))
}

/// Whether some returned results lack the proof that others may have.
fn has_unproven_results(receipt: &Value) -> bool {
    receipt.get("fallback_candidate_count").and_then(Value::as_u64).is_some_and(|count| count > 0)
        || recorded_proven_count(receipt)
            .zip(recorded_result_count(receipt))
            .is_some_and(|(proven, returned)| proven < returned)
}

/// Whether the receipt records fresh, complete, source-backed proof for an answer.
fn answer_is_proven(receipt: &Value, decision: &str, reason: &str) -> bool {
    let text = |key: &str| receipt.get(key).and_then(Value::as_str);
    decision == "acted"
        && receipt.get("source_backed").and_then(Value::as_bool) == Some(true)
        && receipt.get("dynamic_boundary").and_then(Value::as_bool) != Some(true)
        && text("confidence") == Some("high")
        && text("freshness") == Some("fresh")
        && !matches!(reason, "fallback_policy" | "generated_no_source" | "dynamic_boundary")
        && incomplete_index_reason(receipt).is_none()
        && !search_stopped_early(receipt)
        && !has_unproven_results(receipt)
}

fn answer_evidence_sentence(receipt: &Value, decision: &str, reason: &str) -> &'static str {
    let text = |key: &str| receipt.get(key).and_then(Value::as_str);
    if answer_is_proven(receipt, decision, reason) {
        return "The answer is backed by current source facts.";
    }
    match text("answering_tier") {
        Some("open_document_text" | "workspace_text") => {
            return "The answer came from a text search, so it may miss uses or include unrelated text.";
        }
        Some("workspace_mixed") => {
            return "Part of the answer came from a text search, so it may miss uses or include unrelated text.";
        }
        _ => {}
    }
    if has_unproven_results(receipt) && recorded_proven_count(receipt) > Some(0) {
        return "Only part of the answer is backed by current source facts.";
    }
    if decision == "fallback" || text("fact_source") == Some("fallback") {
        "The answer came from a fallback search, so it may be incomplete."
    } else {
        "No proof was recorded that this answer is exact."
    }
}

/// Explain a machine reason code. Codes this version does not know stay
/// readable instead of being dropped or guessed at.
fn request_reason_line(reason: &str) -> Option<String> {
    match reason {
        ""
        | "unknown"
        | "no_result"
        | "missing_fact"
        | "live_provider_result"
        | "open_document_fallback"
        | "source_backed_high_confidence" => None,
        "blocked_context" => {
            Some("This position is inside a comment, string, or generated name.".to_string())
        }
        "no_rename_target" => Some("No symbol that can be renamed was found here.".to_string()),
        "no_safe_edit" => Some("No safe edit was found for this symbol.".to_string()),
        "unsupported_rename_target" => Some("This symbol cannot be renamed.".to_string()),
        "workspace_index_not_ready" => Some(
            "The workspace index is not complete, so a safe edit is not possible yet.".to_string(),
        ),
        "invalid_new_name" => Some("The new name is not valid.".to_string()),
        _ => Some(format!("Reason: {}.", reason.replace('_', " "))),
    }
}

fn provider_label(provider: ProviderDecisionProvider) -> &'static str {
    match provider {
        ProviderDecisionProvider::Completion => "Completion",
        ProviderDecisionProvider::GotoDefinition => "Goto definition",
        ProviderDecisionProvider::TypeDefinition => "Type definition",
        ProviderDecisionProvider::References => "References",
        ProviderDecisionProvider::Hover => "Hover",
        ProviderDecisionProvider::Diagnostics => "Diagnostics",
        ProviderDecisionProvider::Rename => "Rename",
        ProviderDecisionProvider::SafeDelete => "Safe delete",
        ProviderDecisionProvider::WorkspaceSymbols => "Workspace symbols",
        ProviderDecisionProvider::DocumentSymbols => "Document symbols",
        ProviderDecisionProvider::SemanticTokens => "Semantic tokens",
        ProviderDecisionProvider::ModuleResolution => "Module resolution",
        ProviderDecisionProvider::DapModulePaths => "DAP module paths",
        ProviderDecisionProvider::PerlSubprocess => "Perl subprocess",
        ProviderDecisionProvider::WorkspaceTrustReport => "Workspace trust report",
        ProviderDecisionProvider::Unknown => "Provider",
    }
}

fn decision_label(decision: ProviderDecisionOutcome) -> &'static str {
    match decision {
        ProviderDecisionOutcome::Acted => "answered",
        ProviderDecisionOutcome::Fallback => "used fallback",
        ProviderDecisionOutcome::Blocked => "blocked",
        ProviderDecisionOutcome::Shadowed => "stayed shadow-only",
    }
}

fn reason_sentence(reason: ProviderDecisionReason) -> &'static str {
    match reason {
        ProviderDecisionReason::SourceBackedHighConfidence => {
            "perl-lsp had a fresh, source-backed, high-confidence fact."
        }
        ProviderDecisionReason::AmbiguousLowConfidenceCandidates => {
            "The available candidates were ambiguous or low confidence."
        }
        ProviderDecisionReason::StaleFact => {
            "The available fact was stale and could not authorize this request."
        }
        ProviderDecisionReason::LowConfidenceFact => {
            "The available fact did not meet the confidence threshold."
        }
        ProviderDecisionReason::GeneratedNoSource => {
            "The candidate came from generated or no-source information."
        }
        ProviderDecisionReason::DynamicBoundary => {
            "Dynamic Perl behavior prevents static certainty for this request."
        }
        ProviderDecisionReason::Unsupported => "This provider surface is unsupported here.",
        ProviderDecisionReason::MissingFact => "No usable fact was available for this request.",
        ProviderDecisionReason::ShadowOnly => {
            "This path is recorded as proof but is not live behavior."
        }
        ProviderDecisionReason::UnsafeEditBlocked => {
            "The edit was refused because the available proof is not safe enough."
        }
        ProviderDecisionReason::FallbackPolicy => {
            "Provider policy selected a conservative fallback path."
        }
        ProviderDecisionReason::Unknown => "The provider did not report a more specific reason.",
    }
}

fn fact_source_label(source: ProviderDecisionFactSource) -> &'static str {
    match source {
        ProviderDecisionFactSource::ParserSyntax => "parser syntax",
        ProviderDecisionFactSource::LegacyWorkspace => "legacy workspace index",
        ProviderDecisionFactSource::SemanticFact => "semantic facts",
        ProviderDecisionFactSource::CompilerFact => "compiler facts",
        ProviderDecisionFactSource::FrameworkAdapter => "framework adapter",
        ProviderDecisionFactSource::DynamicBoundary => "dynamic boundary",
        ProviderDecisionFactSource::Fallback => "fallback",
        ProviderDecisionFactSource::Unknown => "unknown",
    }
}

fn confidence_label(confidence: ProviderDecisionConfidence) -> &'static str {
    match confidence {
        ProviderDecisionConfidence::High => "high",
        ProviderDecisionConfidence::Medium => "medium",
        ProviderDecisionConfidence::Low => "low",
    }
}

fn freshness_label(freshness: ProviderDecisionFreshness) -> &'static str {
    match freshness {
        ProviderDecisionFreshness::Fresh => "fresh",
        ProviderDecisionFreshness::Stale => "stale",
        ProviderDecisionFreshness::Unknown => "unknown",
        ProviderDecisionFreshness::NotApplicable => "not applicable",
    }
}

fn dynamic_boundary_sentence(dynamic_boundary: bool) -> &'static str {
    if dynamic_boundary {
        "Dynamic boundary: yes; static certainty is limited here."
    } else {
        "Dynamic boundary: no."
    }
}

fn fallback_label(fallback: ProviderDecisionFallback) -> &'static str {
    match fallback {
        ProviderDecisionFallback::None => "none",
        ProviderDecisionFallback::LegacyProvider => "legacy provider",
        ProviderDecisionFallback::NoResult => "no result",
        ProviderDecisionFallback::NoEdit => "no edit",
        ProviderDecisionFallback::RequireConfirmation => "requires confirmation",
        ProviderDecisionFallback::RefreshWorkspaceFacts => "refresh workspace facts",
        ProviderDecisionFallback::ShadowReceiptOnly => "shadow receipt only",
    }
}

fn provider_decision_schema_version() -> String {
    PROVIDER_DECISION_SCHEMA_VERSION.to_string()
}

/// Normalize provider-local request receipts into the shared explanation schema.
///
/// This preserves provider-specific fields while adding stable shared keys that
/// consumers can use without knowing each provider's receipt dialect.
pub fn normalize_provider_decision_receipt(mut receipt: Value) -> Value {
    let Some(object) = receipt.as_object_mut() else {
        return receipt;
    };

    normalize_provider_decision_receipt_object(object);
    receipt
}

fn normalize_provider_decision_receipt_object(object: &mut Map<String, Value>) {
    insert_string_if_missing(object, "schema_version", PROVIDER_DECISION_SCHEMA_VERSION);
    insert_string_if_missing(object, "decision", "fallback");
    insert_string_if_missing(object, "reason", "unknown");
    insert_string_if_missing(object, "fact_source", "provider_runtime");
    insert_string_if_missing(object, "confidence", "low");
    insert_string_if_missing(object, "freshness", "unknown");

    if !object.contains_key("fallback") {
        let fallback = object
            .get("fallback_state")
            .and_then(Value::as_str)
            .map(normalize_fallback_state)
            .unwrap_or_else(|| fallback_for_decision(string_field(object, "decision")));
        object.insert("fallback".to_string(), Value::String(fallback.to_string()));
    }

    if !object.contains_key("source_backed") {
        let source_backed =
            string_field(object, "fact_source").is_some_and(provider_fact_source_is_source_backed);
        object.insert("source_backed".to_string(), Value::Bool(source_backed));
    }

    if !object.contains_key("dynamic_boundary") {
        let dynamic_boundary = string_field(object, "fact_source") == Some("dynamic_boundary")
            || string_field(object, "reason") == Some("dynamic_boundary");
        object.insert("dynamic_boundary".to_string(), Value::Bool(dynamic_boundary));
    }
}

fn insert_string_if_missing(object: &mut Map<String, Value>, key: &str, value: &str) {
    if !object.contains_key(key) {
        object.insert(key.to_string(), Value::String(value.to_string()));
    }
}

fn string_field<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

fn provider_fact_source_is_source_backed(source: &str) -> bool {
    matches!(source, "parser_syntax" | "legacy_workspace" | "semantic_fact" | "compiler_fact")
}

fn fallback_for_decision(decision: Option<&str>) -> &'static str {
    match decision {
        Some("acted") => "none",
        Some("blocked") => "no_edit",
        Some("shadowed") => "shadow_receipt_only",
        _ => "no_result",
    }
}

fn normalize_fallback_state(fallback_state: &str) -> &'static str {
    match fallback_state {
        "none" | "compiler_allowed" | "live_provider" => "none",
        "legacy_provider" => "legacy_provider",
        "no_edit" | "compiler_blocked" => "no_edit",
        "require_confirmation" => "require_confirmation",
        "refresh_workspace_facts" => "refresh_workspace_facts",
        "shadow_receipt_only" | "shadow_only" => "shadow_receipt_only",
        _ => "no_result",
    }
}

fn trace_is_dynamic_boundary(trace: &ProviderFactTrace) -> bool {
    trace.source == ProviderFactSourceKind::DynamicBoundary
        || trace.provenance == Provenance::DynamicBoundary
}

#[cfg(test)]
mod tests {
    use super::*;
    use perl_semantic_facts::{AnchorId, ProviderFallbackState};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn provider_trace(
        surface: ProviderSurface,
        source: ProviderFactSourceKind,
        provenance: Provenance,
        confidence: Confidence,
        freshness: ProviderFactFreshness,
    ) -> ProviderFactTrace {
        ProviderFactTrace::new(
            surface,
            source,
            provenance,
            confidence,
            freshness,
            ProviderFallbackState::Primary,
            Some("source-hash".to_string()),
            Some(AnchorId(7)),
            Some(1),
        )
    }

    #[test]
    fn provider_decision_serializes_snake_case_payload() -> TestResult {
        let decision = ProviderDecisionExplanation::new(
            ProviderDecisionProvider::GotoDefinition,
            ProviderDecisionOutcome::Fallback,
            ProviderDecisionReason::AmbiguousLowConfidenceCandidates,
            ProviderDecisionFactSource::CompilerFact,
            ProviderDecisionConfidence::Low,
            ProviderDecisionFreshness::Fresh,
            false,
            ProviderDecisionFallback::LegacyProvider,
        )
        .with_receipt_id("semantic-shadow-compare")
        .with_scenario("mojolicious-navigation");

        let value = serde_json::to_value(&decision)?;

        assert_eq!(
            value.get("schema_version").and_then(serde_json::Value::as_str),
            Some(PROVIDER_DECISION_SCHEMA_VERSION)
        );
        assert_eq!(
            value.get("provider").and_then(serde_json::Value::as_str),
            Some("goto_definition")
        );
        assert_eq!(value.get("decision").and_then(serde_json::Value::as_str), Some("fallback"));
        assert_eq!(
            value.get("reason").and_then(serde_json::Value::as_str),
            Some("ambiguous_low_confidence_candidates")
        );
        assert_eq!(
            value.get("fact_source").and_then(serde_json::Value::as_str),
            Some("compiler_fact")
        );
        assert_eq!(value.get("confidence").and_then(serde_json::Value::as_str), Some("low"));
        assert_eq!(value.get("freshness").and_then(serde_json::Value::as_str), Some("fresh"));
        assert_eq!(
            value.get("fallback").and_then(serde_json::Value::as_str),
            Some("legacy_provider")
        );
        assert_eq!(
            value.get("receipt_id").and_then(serde_json::Value::as_str),
            Some("semantic-shadow-compare")
        );
        assert_eq!(
            value.get("scenario").and_then(serde_json::Value::as_str),
            Some("mojolicious-navigation")
        );
        assert!(value.get("request_receipt").is_none());
        assert_eq!(value.get("dynamic_boundary").and_then(serde_json::Value::as_bool), Some(false));
        Ok(())
    }

    #[test]
    fn provider_decision_attaches_request_local_receipt() -> TestResult {
        let decision = ProviderDecisionExplanation::new(
            ProviderDecisionProvider::Rename,
            ProviderDecisionOutcome::Fallback,
            ProviderDecisionReason::FallbackPolicy,
            ProviderDecisionFactSource::Fallback,
            ProviderDecisionConfidence::Low,
            ProviderDecisionFreshness::NotApplicable,
            false,
            ProviderDecisionFallback::LegacyProvider,
        )
        .with_request_receipt(serde_json::json!({
            "provider": "rename",
            "decision": "fallback",
            "reason": "ambiguous_symbol_identity",
            "fallback_state": "compiler_empty"
        }));

        let value = serde_json::to_value(&decision)?;
        let request_receipt = value
            .get("request_receipt")
            .and_then(serde_json::Value::as_object)
            .ok_or("missing request_receipt object")?;

        assert_eq!(
            request_receipt.get("schema_version").and_then(serde_json::Value::as_str),
            Some(PROVIDER_DECISION_SCHEMA_VERSION)
        );
        assert_eq!(
            request_receipt.get("provider").and_then(serde_json::Value::as_str),
            Some("rename")
        );
        assert_eq!(
            request_receipt.get("fallback").and_then(serde_json::Value::as_str),
            Some("no_result")
        );
        assert_eq!(
            request_receipt.get("fallback_state").and_then(serde_json::Value::as_str),
            Some("compiler_empty")
        );
        assert_eq!(
            request_receipt.get("fact_source").and_then(serde_json::Value::as_str),
            Some("provider_runtime")
        );
        assert_eq!(
            request_receipt.get("source_backed").and_then(serde_json::Value::as_bool),
            Some(false)
        );
        Ok(())
    }

    #[test]
    fn provider_decision_normalizes_request_receipt_without_overwriting_fields() -> TestResult {
        let receipt = normalize_provider_decision_receipt(serde_json::json!({
            "provider": "safe_delete",
            "decision": "blocked",
            "reason": "stale_fact",
            "fallback_state": "refresh_workspace_facts",
            "fact_source": "compiler_fact",
            "confidence": "low",
            "freshness": "stale",
            "custom_provider_field": "kept"
        }));

        assert_eq!(
            receipt.get("schema_version").and_then(serde_json::Value::as_str),
            Some(PROVIDER_DECISION_SCHEMA_VERSION)
        );
        assert_eq!(
            receipt.get("fallback").and_then(serde_json::Value::as_str),
            Some("refresh_workspace_facts")
        );
        assert_eq!(receipt.get("source_backed").and_then(serde_json::Value::as_bool), Some(true));
        assert_eq!(
            receipt.get("dynamic_boundary").and_then(serde_json::Value::as_bool),
            Some(false)
        );
        assert_eq!(
            receipt.get("custom_provider_field").and_then(serde_json::Value::as_str),
            Some("kept")
        );
        Ok(())
    }

    #[test]
    fn provider_decision_from_dynamic_trace_blocks_user_edit() {
        let trace = provider_trace(
            ProviderSurface::SafeDelete,
            ProviderFactSourceKind::DynamicBoundary,
            Provenance::DynamicBoundary,
            Confidence::Low,
            ProviderFactFreshness::Fresh,
        );

        let decision = ProviderDecisionExplanation::from_trace(
            ProviderDecisionOutcome::Blocked,
            ProviderDecisionReason::DynamicBoundary,
            ProviderDecisionFallback::NoEdit,
            &trace,
        );

        assert_eq!(decision.provider, ProviderDecisionProvider::SafeDelete);
        assert!(decision.dynamic_boundary);
        assert!(decision.blocks_user_edit());
        assert!(!decision.is_safe_to_act());
    }

    #[test]
    fn provider_decision_safe_to_act_requires_fresh_high_source_backed_fact() {
        let trace = provider_trace(
            ProviderSurface::Definition,
            ProviderFactSourceKind::CompilerFact,
            Provenance::ExactAst,
            Confidence::High,
            ProviderFactFreshness::Fresh,
        );

        let safe = ProviderDecisionExplanation::from_trace(
            ProviderDecisionOutcome::Acted,
            ProviderDecisionReason::SourceBackedHighConfidence,
            ProviderDecisionFallback::None,
            &trace,
        );
        assert!(safe.is_safe_to_act());

        let stale = ProviderDecisionExplanation {
            freshness: ProviderDecisionFreshness::Stale,
            ..safe.clone()
        };
        assert!(!stale.is_safe_to_act());

        let low_confidence = ProviderDecisionExplanation {
            confidence: ProviderDecisionConfidence::Low,
            ..safe.clone()
        };
        assert!(!low_confidence.is_safe_to_act());

        let generated = ProviderDecisionExplanation {
            fact_source: ProviderDecisionFactSource::FrameworkAdapter,
            reason: ProviderDecisionReason::GeneratedNoSource,
            ..safe
        };
        assert!(!generated.is_safe_to_act());
    }

    fn request_outcome(provider: ProviderDecisionProvider, receipt: Value) -> String {
        format_provider_request_outcome(provider, &normalize_provider_decision_receipt(receipt))
    }

    #[test]
    fn request_outcome_distinguishes_every_result_state() {
        use ProviderDecisionProvider::{GotoDefinition, References, Rename};
        let states = [
            (
                "exact",
                request_outcome(
                    References,
                    serde_json::json!({
                        "decision": "acted", "reason": "live_provider_result", "result_count": 2,
                        "fact_source": "semantic_fact", "source_backed": true,
                        "confidence": "high", "freshness": "fresh", "index_state": "full",
                        "answering_tier": "semantic_source_backed"
                    }),
                ),
                "backed by current source facts",
            ),
            (
                "unproven",
                request_outcome(
                    GotoDefinition,
                    serde_json::json!({
                        "decision": "acted", "reason": "live_provider_result", "result_count": 1,
                        "fact_source": "navigation_provider", "confidence": "low",
                        "freshness": "fresh"
                    }),
                ),
                "No proof was recorded",
            ),
            (
                "empty",
                request_outcome(
                    GotoDefinition,
                    serde_json::json!({
                        "decision": "fallback", "reason": "no_result", "result_count": 0,
                        "freshness": "fresh"
                    }),
                ),
                "Goto definition found no result.",
            ),
            (
                "not ready",
                request_outcome(
                    GotoDefinition,
                    serde_json::json!({
                        "decision": "fallback", "reason": "no_result", "result_count": 0,
                        "index_state": "partial", "index_reason": "index building"
                    }),
                ),
                "the workspace index is not complete",
            ),
            (
                "text search",
                request_outcome(
                    References,
                    serde_json::json!({
                        "decision": "acted", "reason": "live_provider_result", "result_count": 1,
                        "fact_source": "fallback", "confidence": "low", "freshness": "fresh",
                        "answering_tier": "open_document_text", "index_state": "full"
                    }),
                ),
                "came from a text search",
            ),
            (
                "unsupported",
                request_outcome(
                    Rename,
                    serde_json::json!({
                        "decision": "fallback", "reason": "unsupported_rename_target",
                        "live_provider_edit_count": 0
                    }),
                ),
                "cannot be renamed",
            ),
            (
                "refused",
                request_outcome(
                    Rename,
                    serde_json::json!({
                        "decision": "blocked", "reason": "invalid_new_name",
                        "live_provider_edit_count": 0,
                        "provider_error": {"message": "Invalid identifier: 1 bad"}
                    }),
                ),
                "Invalid identifier: 1 bad",
            ),
            (
                "failed",
                request_outcome(
                    GotoDefinition,
                    serde_json::json!({
                        "decision": "fallback", "reason": "provider_error",
                        "provider_error": {"message": "Content modified"}
                    }),
                ),
                "failed, so this request has no answer",
            ),
        ];

        let mut seen = std::collections::BTreeSet::new();
        for (state, message, expected) in &states {
            assert!(message.contains(expected), "{state}: {message}");
            assert_eq!(
                message.contains("Confidence: high") || message.contains("source facts"),
                *state == "exact",
                "only a proven answer may claim proof: {state}: {message}"
            );
            assert!(seen.insert(message.as_str()), "{state} repeats another state: {message}");
        }
    }

    #[test]
    fn request_outcome_withholds_high_confidence_from_an_incomplete_index() {
        let receipt = |index_state: &str, reason: &str| {
            serde_json::json!({
                "decision": "acted", "reason": reason, "item_count": 3,
                "fact_source": "compiler_fact", "confidence": "high", "freshness": "fresh",
                "workspace_index_state": index_state
            })
        };
        let completion = |value| request_outcome(ProviderDecisionProvider::Completion, value);

        let complete = completion(receipt("full", "source_backed_high_confidence"));
        assert!(complete.contains("Confidence: high."), "{complete}");
        let partial = completion(receipt("partial", "source_backed_high_confidence"));
        assert!(partial.contains("Confidence: not established."), "{partial}");
        assert!(partial.contains("there may be more"), "{partial}");
        let fallback = completion(receipt("full", "fallback_policy"));
        assert!(fallback.contains("Confidence: not established."), "{fallback}");
    }

    #[test]
    fn request_outcome_does_not_treat_an_unconfirmed_empty_answer_as_final() {
        let empty = |freshness: &str| {
            request_outcome(
                ProviderDecisionProvider::References,
                serde_json::json!({
                    "decision": "fallback", "reason": "no_result", "result_count": 0,
                    "index_state": "none", "freshness": freshness
                }),
            )
        };
        assert!(empty("unknown").contains("a match may exist"), "{}", empty("unknown"));
        assert!(empty("stale").contains("a match may exist"), "{}", empty("stale"));
        assert!(!empty("fresh").contains("a match may exist"), "{}", empty("fresh"));
    }

    #[test]
    fn request_outcome_claims_proof_only_when_every_result_has_it() {
        let outcome = |provider, extra: Value| {
            let mut receipt = serde_json::json!({
                "decision": "acted", "reason": "source_backed_high_confidence",
                "fact_source": "compiler_fact", "source_backed": true,
                "confidence": "high", "freshness": "fresh", "live_provider_result_count": 3
            });
            if let (Some(receipt), Some(extra)) = (receipt.as_object_mut(), extra.as_object()) {
                receipt.extend(extra.clone());
            }
            request_outcome(provider, receipt)
        };
        let class = |count: u64| serde_json::json!({"live_token_match_count": count});
        let completion = |proven: u64, unproven: u64| {
            (
                ProviderDecisionProvider::Completion,
                serde_json::json!({
                    "compiler_fact_item_count": proven, "fallback_candidate_count": unproven
                }),
            )
        };
        let tokens = |extra| (ProviderDecisionProvider::SemanticTokens, extra);
        const PART: &str = "Only part of the answer is backed by current source facts.";
        const NONE: &str = "No proof was recorded that this answer is exact.";
        const WHOLE: &str = "The answer is backed by current source facts.";
        for ((provider, extra), expected) in [
            (tokens(class(0)), NONE),
            (tokens(class(1)), PART),
            (
                tokens(serde_json::json!({
                    "live_token_match_count": 1, "acted_class_traces": [class(1), class(1)]
                })),
                PART,
            ),
            (
                tokens(serde_json::json!({
                    "live_token_match_count": 1, "acted_class_traces": [class(1), class(2)]
                })),
                WHOLE,
            ),
            (completion(0, 3), NONE),
            (completion(1, 2), PART),
            (completion(3, 0), WHOLE),
        ] {
            let message = outcome(provider, extra);
            assert!(message.contains(expected), "{expected}: {message}");
            assert_eq!(message.contains("Confidence: high."), expected == WHOLE, "{message}");
        }
    }

    #[test]
    fn request_outcome_says_when_a_search_stopped_early() {
        let references = |count: u64, extra: &str, value: Value| {
            let mut receipt = serde_json::json!({
                "decision": "fallback", "reason": "no_result", "result_count": count,
                "index_state": "full", "freshness": "fresh"
            });
            receipt[extra] = value;
            request_outcome(ProviderDecisionProvider::References, receipt)
        };
        for (key, value) in [
            ("budget_exhausted", serde_json::json!(true)),
            ("deadline_exhausted", serde_json::json!(true)),
            ("fallback_completeness", serde_json::json!("partial")),
        ] {
            let empty = references(0, key, value.clone());
            assert!(empty.contains("but the search stopped early"), "{key}: {empty}");
            let some = references(2, key, value);
            assert!(some.contains("so there may be more"), "{key}: {some}");
        }
        let complete = references(0, "fallback_completeness", serde_json::json!("complete"));
        assert!(!complete.contains("stopped early"), "{complete}");
    }

    #[test]
    fn request_outcome_says_why_a_rename_waits_for_the_index() {
        let message = request_outcome(
            ProviderDecisionProvider::Rename,
            serde_json::json!({
                "decision": "fallback", "reason": "workspace_index_not_ready",
                "live_provider_edit_count": 0
            }),
        );
        assert!(message.starts_with("Rename made no edits."), "{message}");
        assert!(message.contains("a safe edit is not possible yet"), "{message}");
    }

    #[test]
    fn request_outcome_keeps_unknown_reason_codes_readable() {
        let message = request_outcome(
            ProviderDecisionProvider::Rename,
            serde_json::json!({"decision": "fallback", "reason": "some_future_code"}),
        );
        assert!(message.starts_with("Rename used fallback."), "{message}");
        assert!(message.contains("Reason: some future code."), "{message}");
        assert!(!message.contains("Confidence"), "{message}");
    }

    #[test]
    fn provider_decision_format_explains_blocked_safe_delete() {
        let decision = ProviderDecisionExplanation::new(
            ProviderDecisionProvider::SafeDelete,
            ProviderDecisionOutcome::Blocked,
            ProviderDecisionReason::UnsafeEditBlocked,
            ProviderDecisionFactSource::CompilerFact,
            ProviderDecisionConfidence::High,
            ProviderDecisionFreshness::Fresh,
            false,
            ProviderDecisionFallback::NoEdit,
        )
        .with_request_receipt(serde_json::json!({
            "provider": "safe_delete",
            "decision": "blocked",
            "reason": "references_exist",
            "user_message": "Safe delete refused for `helper`: imported by another file. No edits were applied."
        }));

        let message = format_provider_decision_explanation(&decision);

        assert!(message.contains("Safe delete blocked."), "{message}");
        assert!(
            message
                .contains("The edit was refused because the available proof is not safe enough."),
            "{message}"
        );
        assert!(message.contains("Fact source: compiler facts."), "{message}");
        assert!(message.contains("Confidence: high. Freshness: fresh."), "{message}");
        assert!(message.contains("Fallback: no edit."), "{message}");
        assert!(message.contains("Request detail: Safe delete refused for `helper`"), "{message}");
    }

    #[test]
    fn provider_decision_format_explains_dynamic_fallback() {
        let decision = ProviderDecisionExplanation::new(
            ProviderDecisionProvider::GotoDefinition,
            ProviderDecisionOutcome::Fallback,
            ProviderDecisionReason::DynamicBoundary,
            ProviderDecisionFactSource::DynamicBoundary,
            ProviderDecisionConfidence::Low,
            ProviderDecisionFreshness::Fresh,
            true,
            ProviderDecisionFallback::LegacyProvider,
        )
        .with_receipt_id("docs/project/status/provider_confidence_matrix.md#goto-definition")
        .with_scenario("dynamic-boundary-navigation");

        let message = format_provider_decision_explanation(&decision);

        assert!(message.contains("Goto definition used fallback."), "{message}");
        assert!(message.contains("Dynamic Perl behavior prevents static certainty"), "{message}");
        assert!(
            message.contains("Dynamic boundary: yes; static certainty is limited here."),
            "{message}"
        );
        assert!(message.contains("Fallback: legacy provider."), "{message}");
        assert!(!message.contains("docs/project/status"), "{message}");
        assert!(!message.contains("dynamic-boundary-navigation"), "{message}");
        assert_eq!(
            decision.receipt_id.as_deref(),
            Some("docs/project/status/provider_confidence_matrix.md#goto-definition")
        );
        assert_eq!(decision.scenario.as_deref(), Some("dynamic-boundary-navigation"));
    }

    #[test]
    fn provider_decision_copyable_payload_includes_bug_report_fields() -> TestResult {
        let explanation = ProviderDecisionExplanation::new(
            ProviderDecisionProvider::SafeDelete,
            ProviderDecisionOutcome::Blocked,
            ProviderDecisionReason::UnsafeEditBlocked,
            ProviderDecisionFactSource::CompilerFact,
            ProviderDecisionConfidence::High,
            ProviderDecisionFreshness::Fresh,
            false,
            ProviderDecisionFallback::NoEdit,
        )
        .with_receipt_id("safe-delete-runtime")
        .with_scenario("realbaseline-safe-delete")
        .with_request_receipt(serde_json::json!({
            "provider": "safe_delete",
            "decision": "blocked",
            "reason": "references_exist",
            "fallback_state": "compiler_blocked"
        }))
        .with_user_message("Safe delete blocked.\nFallback: no edit.");
        let payload = ProviderDecisionCopyablePayload::from_explanation(
            &explanation,
            "0.14.0",
            "single_root",
            Some("workspace-root-hash".to_string()),
            Some(ProviderDecisionRequestPosition::new(Some("file".to_string()), Some(12), Some(4))),
            "docs/project/status/SUPPORT_TIERS.md#claim-rows",
        );
        let explanation = explanation.with_copyable_payload(payload);

        let value = serde_json::to_value(&explanation)?;
        let payload = value
            .get("copyable_payload")
            .and_then(serde_json::Value::as_object)
            .ok_or("missing copyable_payload")?;
        let request_position = payload
            .get("request_position")
            .and_then(serde_json::Value::as_object)
            .ok_or("missing request_position")?;
        let request_receipt = payload
            .get("request_receipt")
            .and_then(serde_json::Value::as_object)
            .ok_or("missing request_receipt")?;

        assert_eq!(
            payload.get("schema_version").and_then(serde_json::Value::as_str),
            Some(PROVIDER_DECISION_COPYABLE_PAYLOAD_VERSION)
        );
        assert_eq!(
            payload.get("perl_lsp_version").and_then(serde_json::Value::as_str),
            Some("0.14.0")
        );
        assert_eq!(
            payload.get("workspace_root_class").and_then(serde_json::Value::as_str),
            Some("single_root")
        );
        assert_eq!(
            payload.get("workspace_root_hash").and_then(serde_json::Value::as_str),
            Some("workspace-root-hash")
        );
        assert_eq!(
            request_position.get("uri_scheme").and_then(serde_json::Value::as_str),
            Some("file")
        );
        assert_eq!(request_position.get("line").and_then(serde_json::Value::as_u64), Some(12));
        assert_eq!(request_position.get("character").and_then(serde_json::Value::as_u64), Some(4));
        assert_eq!(
            payload.get("provider").and_then(serde_json::Value::as_str),
            Some("safe_delete")
        );
        assert_eq!(payload.get("decision").and_then(serde_json::Value::as_str), Some("blocked"));
        assert_eq!(
            payload.get("support_tier_link").and_then(serde_json::Value::as_str),
            Some("docs/project/status/SUPPORT_TIERS.md#claim-rows")
        );
        assert_eq!(
            payload.get("user_message").and_then(serde_json::Value::as_str),
            Some("Safe delete blocked.\nFallback: no edit.")
        );
        assert_eq!(
            request_receipt.get("fallback").and_then(serde_json::Value::as_str),
            Some("no_edit")
        );
        Ok(())
    }

    #[test]
    fn provider_decision_serializes_workspace_trust_report_provider() -> TestResult {
        // PLSP-SPEC-0016 provider vocabulary includes `workspace_trust_report`,
        // and the v1 schema lists it. The Rust enum must round-trip it.
        let decision = ProviderDecisionExplanation::new(
            ProviderDecisionProvider::WorkspaceTrustReport,
            ProviderDecisionOutcome::Shadowed,
            ProviderDecisionReason::ShadowOnly,
            ProviderDecisionFactSource::LegacyWorkspace,
            ProviderDecisionConfidence::Low,
            ProviderDecisionFreshness::NotApplicable,
            false,
            ProviderDecisionFallback::ShadowReceiptOnly,
        );

        let value = serde_json::to_value(&decision)?;
        assert_eq!(
            value.get("provider").and_then(serde_json::Value::as_str),
            Some("workspace_trust_report")
        );

        let round_tripped: ProviderDecisionExplanation = serde_json::from_value(value)?;
        assert_eq!(round_tripped.provider, ProviderDecisionProvider::WorkspaceTrustReport);
        assert_eq!(provider_label(round_tripped.provider), "Workspace trust report");
        Ok(())
    }

    #[test]
    fn provider_decision_exposes_blocker_and_claim_boundary() -> TestResult {
        // PLSP-SPEC-0016 lists `blocker` and `claim_boundary` as SHOULD-expose
        // top-level fields; the v1 schema declares both at the top level.
        let decision = ProviderDecisionExplanation::new(
            ProviderDecisionProvider::Rename,
            ProviderDecisionOutcome::Blocked,
            ProviderDecisionReason::UnsafeEditBlocked,
            ProviderDecisionFactSource::DynamicBoundary,
            ProviderDecisionConfidence::Low,
            ProviderDecisionFreshness::Stale,
            true,
            ProviderDecisionFallback::NoEdit,
        )
        .with_blocker(ProviderDecisionBlocker::DynamicRequire)
        .with_claim_boundary("rename is shadowed for dynamic boundaries");

        let value = serde_json::to_value(&decision)?;
        assert_eq!(
            value.get("blocker").and_then(serde_json::Value::as_str),
            Some("dynamic_require")
        );
        assert_eq!(
            value.get("claim_boundary").and_then(serde_json::Value::as_str),
            Some("rename is shadowed for dynamic boundaries")
        );

        let round_tripped: ProviderDecisionExplanation = serde_json::from_value(value)?;
        assert_eq!(round_tripped.blocker, Some(ProviderDecisionBlocker::DynamicRequire));
        Ok(())
    }

    #[test]
    fn provider_decision_omits_blocker_and_claim_boundary_when_absent() -> TestResult {
        // Both fields are optional; absence must not emit null or empty keys.
        let decision = ProviderDecisionExplanation::new(
            ProviderDecisionProvider::Hover,
            ProviderDecisionOutcome::Acted,
            ProviderDecisionReason::SourceBackedHighConfidence,
            ProviderDecisionFactSource::SemanticFact,
            ProviderDecisionConfidence::High,
            ProviderDecisionFreshness::Fresh,
            false,
            ProviderDecisionFallback::None,
        );

        let value = serde_json::to_value(&decision)?;
        assert!(value.get("blocker").is_none(), "blocker must be omitted when absent");
        assert!(
            value.get("claim_boundary").is_none(),
            "claim_boundary must be omitted when absent"
        );
        Ok(())
    }

    #[test]
    fn provider_decision_copyable_payload_redacts_workspace_identity() -> TestResult {
        // PLSP-SPEC-0016: copyable payloads must not include raw workspace roots,
        // launch paths, secrets, or ambient environment values. Workspace identity
        // is represented only by class + hash. This guards against future fields
        // leaking raw paths into the serialized payload.
        let explanation = ProviderDecisionExplanation::new(
            ProviderDecisionProvider::SafeDelete,
            ProviderDecisionOutcome::Blocked,
            ProviderDecisionReason::UnsafeEditBlocked,
            ProviderDecisionFactSource::CompilerFact,
            ProviderDecisionConfidence::High,
            ProviderDecisionFreshness::Fresh,
            false,
            ProviderDecisionFallback::NoEdit,
        )
        .with_user_message("Safe delete blocked. No edits were applied.");
        let payload = ProviderDecisionCopyablePayload::from_explanation(
            &explanation,
            "0.16.0",
            "single_root",
            Some("9f86d081884c7d659a2feaa0c55ad015".to_string()),
            Some(ProviderDecisionRequestPosition::new(Some("file".to_string()), Some(3), Some(0))),
            "docs/project/status/SUPPORT_TIERS.md#claim-rows",
        );
        let explanation = explanation.with_copyable_payload(payload);

        let serialized = serde_json::to_string(&explanation)?;
        for marker in ["/home/", "/Users/", "/root/", "C:\\", "PERL5LIB", "$ENV{"] {
            assert!(
                !serialized.contains(marker),
                "copyable payload leaked raw identity marker `{marker}`: {serialized}"
            );
        }

        let value = serde_json::to_value(&explanation)?;
        let payload = value
            .get("copyable_payload")
            .and_then(serde_json::Value::as_object)
            .ok_or("missing copyable_payload")?;
        assert_eq!(
            payload.get("workspace_root_class").and_then(serde_json::Value::as_str),
            Some("single_root")
        );
        assert!(
            payload.get("workspace_root_hash").and_then(serde_json::Value::as_str).is_some(),
            "workspace identity must be represented by a hash"
        );
        // PLSP-SPEC-0016: `blocker` and `claim_boundary` are explanation-level fields only;
        // they are absent from the copyable_payload schema and must not appear there.
        assert!(
            payload.get("blocker").is_none(),
            "blocker must not appear in copyable_payload — it is explanation-level only"
        );
        assert!(
            payload.get("claim_boundary").is_none(),
            "claim_boundary must not appear in copyable_payload — it is explanation-level only"
        );
        Ok(())
    }

    #[test]
    fn provider_decision_blocker_not_leaked_into_copyable_payload() -> TestResult {
        // Regression guard: when an explanation carries a blocker and claim_boundary,
        // from_explanation must NOT copy them into the copyable payload.
        // The copyable_payload schema does not define these fields, so they must
        // remain absent even when the parent explanation has them set.
        let explanation = ProviderDecisionExplanation::new(
            ProviderDecisionProvider::Rename,
            ProviderDecisionOutcome::Blocked,
            ProviderDecisionReason::DynamicBoundary,
            ProviderDecisionFactSource::DynamicBoundary,
            ProviderDecisionConfidence::Low,
            ProviderDecisionFreshness::Unknown,
            true,
            ProviderDecisionFallback::NoEdit,
        )
        .with_blocker(ProviderDecisionBlocker::TypeglobAlias)
        .with_claim_boundary("rename is blocked at typeglob alias boundaries");

        // Confirm the explanation itself carries the fields.
        assert_eq!(explanation.blocker, Some(ProviderDecisionBlocker::TypeglobAlias));
        assert!(explanation.claim_boundary.is_some());

        let payload = ProviderDecisionCopyablePayload::from_explanation(
            &explanation,
            "0.16.0",
            "single_root",
            None,
            None,
            "docs/project/status/SUPPORT_TIERS.md#claim-rows",
        );
        let payload_value = serde_json::to_value(&payload)?;

        assert!(
            payload_value.get("blocker").is_none(),
            "blocker must not be copied into copyable_payload by from_explanation"
        );
        assert!(
            payload_value.get("claim_boundary").is_none(),
            "claim_boundary must not be copied into copyable_payload by from_explanation"
        );
        // Core fields must still be present and correct.
        assert_eq!(
            payload_value.get("provider").and_then(serde_json::Value::as_str),
            Some("rename")
        );
        assert_eq!(
            payload_value.get("decision").and_then(serde_json::Value::as_str),
            Some("blocked")
        );
        Ok(())
    }
}
