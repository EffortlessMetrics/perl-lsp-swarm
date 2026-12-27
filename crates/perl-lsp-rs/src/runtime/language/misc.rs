//! Miscellaneous language feature handlers
//!
//! Handles various LSP features including:
//! - Inlay hints
//! - Document links
//! - Selection ranges
//! - Code lens
//! - Inline completion and values
//! - Linked editing ranges
//! - Test discovery
//! - Execute command

use super::super::{
    CodeLensProvider, INVALID_PARAMS, INVALID_REQUEST, JsonRpcError, LspServer, METHOD_NOT_FOUND,
    Value, get_shebang_lens, json, position_to_offset, resolve_code_lens,
};
#[cfg(feature = "legacy-runner")]
use super::super::{TestKind, TestRunner};
use crate::protocol::{JsonRpcId, invalid_params, req_position, req_uri};
#[cfg(feature = "workspace")]
use crate::runtime::readiness::IndexReadinessPolicy;
#[cfg(feature = "workspace")]
use crate::runtime::routing::{IndexAccessMode, route_index_access};
use crate::runtime::window::RequestProgressGuard;
use crate::state::{code_lens_cap, code_lens_resolve_deadline, inlay_hints_cap};
use perl_lsp_rs_core::protocol::resolve_envelope::{
    ResolveCurrentnessKind, ResolveCurrentnessRef, ResolveEnvelopeCodec, ResolveEnvelopeHeaderV1,
    ResolveEnvelopeToken, ResolveIdentityRef, ResolveReplayDisposition,
};
use perl_lsp_rs_core::providers::completion::collect_module_names_from_roots_with_cache;
use perl_lsp_rs_core::providers::inlay_hints::InlayHintResolveSubjectV1;
use perl_lsp_rs_core::providers::inline_completion::{
    BackendError, EvaluatedInlineCompletionItem, InlineCompletionEnvironment,
    InlineCompletionProvider, InlineCompletionSnapshotIdentity, InlinePackageMethodFact,
    PreparedInvocationContext,
};
use perl_lsp_rs_core::providers::normalize_provider_decision_receipt;
use perl_parser_core::source_file::is_perl_source_uri;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Serialize a slice of typed values to a JSON array (#4995).
#[cfg(feature = "legacy-runner")]
fn to_json_array<T: serde::Serialize>(values: &[T]) -> Value {
    serde_json::to_value(values).unwrap_or(Value::Array(Vec::new()))
}

/// `data` key carrying an inlay hint's authenticated resolve envelope (#14672).
const INLAY_HINT_RESOLVE_ENVELOPE_KEY: &str = "resolveEnvelope";

/// Per-response issuer for authenticated inlay-hint resolve envelopes (#14672).
///
/// One instance covers a single `textDocument/inlayHint` response, so every hint
/// in that response shares an operation/result correlation and the same
/// currentness references, while each hint gets its own issue sequence.
struct InlayHintEnvelopeIssuer<'a> {
    uri: &'a str,
    incarnation: u64,
    generation: u32,
    content_hash: u64,
    originating_operation: ResolveIdentityRef,
    originating_result: ResolveIdentityRef,
    effective_profile: ResolveIdentityRef,
    currentness: Vec<ResolveCurrentnessRef>,
}

impl<'a> InlayHintEnvelopeIssuer<'a> {
    /// Build the per-response issuing context, or `None` when any identity the
    /// envelope requires cannot be constructed.
    ///
    /// The operation and result references are session-local correlation only.
    /// #7106/#7219 own real operation/result identity; when they land, these two
    /// references become the exact ones rather than a derived sequence.
    fn new(
        authenticator: &perl_lsp_rs_core::protocol::resolve_envelope::SessionResolveAuthenticator,
        uri: &'a str,
        incarnation: u64,
        parsed: &crate::state::ParsedSnapshot,
        effective_profile: &str,
    ) -> Option<Self> {
        let sequence = authenticator.next_issue_sequence().ok()?;
        let generation = parsed.generation();
        let content_hash = parsed.content_hash();

        Some(Self {
            uri,
            incarnation,
            generation,
            content_hash,
            originating_operation: ResolveIdentityRef::new(format!(
                "operation:inlayhint:{sequence:016x}"
            ))
            .ok()?,
            originating_result: ResolveIdentityRef::new(format!(
                "result:inlayhint:{sequence:016x}"
            ))
            .ok()?,
            effective_profile: ResolveIdentityRef::new(effective_profile).ok()?,
            currentness: vec![
                ResolveCurrentnessRef::new(
                    ResolveCurrentnessKind::Document,
                    ResolveIdentityRef::new(format!("document:generation:{generation}")).ok()?,
                ),
                ResolveCurrentnessRef::new(
                    ResolveCurrentnessKind::Source,
                    ResolveIdentityRef::new(format!("source:content:{content_hash:016x}")).ok()?,
                ),
            ],
        })
    }

    /// Issue one envelope for a hint, or `None` when the hint records no
    /// callable name and therefore has no resolvable label location.
    fn issue_for(
        &self,
        hint: &Value,
        authenticator: &perl_lsp_rs_core::protocol::resolve_envelope::SessionResolveAuthenticator,
    ) -> Option<ResolveEnvelopeToken> {
        let function_name = hint
            .pointer("/data/functionName")
            .and_then(Value::as_str)
            .or_else(|| hint.pointer("/data/function").and_then(Value::as_str))?;
        let position = hint.get("position")?;
        let line = u32::try_from(position.get("line").and_then(Value::as_u64)?).ok()?;
        let character = u32::try_from(position.get("character").and_then(Value::as_u64)?).ok()?;

        let header = ResolveEnvelopeHeaderV1::for_subject::<InlayHintResolveSubjectV1>(
            authenticator.session_identity().clone(),
            self.originating_operation.clone(),
            self.originating_result.clone(),
            self.effective_profile.clone(),
            self.currentness.clone(),
            ResolveReplayDisposition::CurrentSubjectBound,
            authenticator.next_issue_sequence().ok()?,
        )
        .ok()?;

        ResolveEnvelopeCodec::default()
            .issue(
                header,
                InlayHintResolveSubjectV1 {
                    uri: self.uri.to_string(),
                    incarnation: self.incarnation,
                    generation: self.generation,
                    content_hash: self.content_hash,
                    line,
                    character,
                    function_name: function_name.to_string(),
                },
                authenticator,
            )
            .ok()
    }
}

mod debug_launch;
mod inlay_hint_declaration;
mod inline_values;
mod live_provider_trace;
#[cfg(not(target_arch = "wasm32"))]
use debug_launch::debug_command_from_oracle;
use inline_values::{inline_value_regex, is_comment_line, is_pod_directive, update_pod_state};
pub(super) use live_provider_trace::{
    DIAGNOSTIC_EXPLANATION_SCHEMA_VERSION, diagnostic_explanation_payload_from_diagnostics,
};
use live_provider_trace::{
    diagnostic_explanation_payload, live_provider_result_shape, live_provider_trace_key,
};

fn truncate_inlay_hint_label(hint: &mut Value, max_chars: usize) {
    let Some(label) = hint.get_mut("label") else {
        return;
    };
    match label {
        Value::String(text) if text.chars().count() > max_chars => {
            *text = text.chars().take(max_chars).collect();
        }
        Value::Array(parts) => {
            // Spend the budget across the parts in order; parts past the budget
            // are dropped rather than left empty.
            let mut remaining = max_chars;
            parts.retain_mut(|part| {
                let Some(text) = part.get("value").and_then(Value::as_str).map(str::to_owned)
                else {
                    return true;
                };
                if remaining == 0 {
                    return false;
                }
                let count = text.chars().count();
                if count > remaining {
                    part["value"] = Value::String(text.chars().take(remaining).collect());
                    remaining = 0;
                } else {
                    remaining -= count;
                }
                true
            });
        }
        _ => {}
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SelectedInlineCompletionInfo {
    range: lsp_types::Range,
    text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InlineCompletionTriggerKind {
    Invoked,
    Automatic,
    LegacyNoContext,
}

#[cfg(feature = "workspace")]
fn is_inline_workspace_module_symbol(symbol: &crate::workspace_index::WorkspaceSymbol) -> bool {
    matches!(
        symbol.kind,
        crate::workspace_index::SymbolKind::Package
            | crate::workspace_index::SymbolKind::Class
            | crate::workspace_index::SymbolKind::Role
    )
}

#[cfg(feature = "workspace")]
fn inline_workspace_module_name(symbol: &crate::workspace_index::WorkspaceSymbol) -> String {
    symbol
        .qualified_name
        .clone()
        .or_else(|| {
            symbol.container_name.as_ref().map(|container| format!("{container}::{}", symbol.name))
        })
        .unwrap_or_else(|| symbol.name.clone())
}

#[cfg(feature = "workspace")]
fn is_inline_workspace_method_symbol(symbol: &crate::workspace_index::WorkspaceSymbol) -> bool {
    symbol.has_body
        && matches!(
            symbol.kind,
            crate::workspace_index::SymbolKind::Subroutine
                | crate::workspace_index::SymbolKind::Method
        )
        && is_inline_package_method_name(symbol.name.as_str())
}

#[cfg(feature = "workspace")]
fn inline_workspace_package_method_fact(
    package: &str,
    symbol: &crate::workspace_index::WorkspaceSymbol,
) -> Option<InlinePackageMethodFact> {
    if symbol.container_name.as_deref() != Some(package) {
        let qualified_name = symbol.qualified_name.as_deref()?;
        if qualified_name != format!("{package}::{}", symbol.name) {
            return None;
        }
    }

    Some(InlinePackageMethodFact { package: package.to_string(), name: symbol.name.clone() })
}

fn inline_package_receiver_method_fragment(prefix: &str) -> Option<(&str, &str)> {
    let arrow_index = prefix.rfind("->")?;
    let fragment = &prefix[arrow_index + 2..];
    if !fragment.chars().all(is_inline_package_method_fragment_char) {
        return None;
    }

    let receiver_prefix = prefix[..arrow_index].trim_end();
    let receiver_start = receiver_prefix
        .char_indices()
        .rev()
        .find_map(|(idx, ch)| {
            (!is_inline_package_receiver_fragment_char(ch)).then_some(idx + ch.len_utf8())
        })
        .unwrap_or(0);
    let receiver = receiver_prefix[receiver_start..].trim();
    is_inline_package_receiver(receiver).then_some((receiver, fragment))
}

fn is_inline_package_receiver(receiver: &str) -> bool {
    let Some(first) = receiver.chars().next() else {
        return false;
    };
    receiver.chars().all(is_inline_package_receiver_fragment_char)
        && (receiver.contains("::") || first.is_ascii_uppercase())
}

fn is_inline_package_receiver_fragment_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | ':')
}

fn is_inline_package_method_name(name: &str) -> bool {
    let Some(first) = name.chars().next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && name.chars().all(is_inline_package_method_fragment_char)
}

fn is_inline_package_method_fragment_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

pub(crate) fn inline_completion_trigger_kind(
    params: &Value,
) -> Result<InlineCompletionTriggerKind, JsonRpcError> {
    match params.pointer("/context/triggerKind").and_then(Value::as_u64) {
        Some(1) => Ok(InlineCompletionTriggerKind::Invoked),
        Some(2) => Ok(InlineCompletionTriggerKind::Automatic),
        Some(_) => Err(invalid_params("Invalid inlineCompletion.context.triggerKind")),
        None => Ok(InlineCompletionTriggerKind::LegacyNoContext),
    }
}

pub(crate) fn selected_inline_completion_info(
    params: &Value,
) -> Result<Option<SelectedInlineCompletionInfo>, JsonRpcError> {
    let Some(selected) = params.pointer("/context/selectedCompletionInfo") else {
        return Ok(None);
    };

    let text = selected
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_params("Missing selectedCompletionInfo.text"))?
        .to_string();
    let range = selected
        .get("range")
        .ok_or_else(|| invalid_params("Missing selectedCompletionInfo.range"))
        .and_then(|range| {
            serde_json::from_value(range.clone())
                .map_err(|_| invalid_params("Invalid selectedCompletionInfo.range"))
        })?;

    Ok(Some(SelectedInlineCompletionInfo { range, text }))
}

fn constrain_inline_completions_to_selected_info(
    candidates: Vec<EvaluatedInlineCompletionItem>,
    selected: Option<&SelectedInlineCompletionInfo>,
    line: u32,
    character: u32,
) -> Vec<EvaluatedInlineCompletionItem> {
    let Some(selected) = selected else {
        return candidates;
    };

    if selected.range.start.line != selected.range.end.line {
        return Vec::new();
    }

    let implicit_range = lsp_types::Range {
        start: lsp_types::Position::new(line, character),
        end: lsp_types::Position::new(line, character),
    };

    candidates
        .into_iter()
        .filter_map(|mut candidate| {
            if !candidate.item.insert_text.starts_with(&selected.text) {
                return None;
            }

            match &candidate.item.range {
                Some(range) if range == &selected.range => Some(candidate),
                Some(_) => None,
                None if selected.range == implicit_range => {
                    candidate.item.range = Some(selected.range);
                    Some(candidate)
                }
                None => None,
            }
        })
        .collect()
}

/// Apply the shared selected-completion and trigger contracts to evaluated
/// candidates from either the deterministic or the external backend path.
///
/// Automatic ghost text is decided by the candidate's evidence rather than by
/// the shape of its text, so an ordinary Perl continuation backed by a proven
/// fact can appear while a scaffold or guess stays invoked-only.
pub(crate) fn finalize_inline_completions(
    provider: &InlineCompletionProvider,
    candidates: Vec<EvaluatedInlineCompletionItem>,
    selected: Option<&SelectedInlineCompletionInfo>,
    trigger_kind: InlineCompletionTriggerKind,
    line: u32,
    character: u32,
) -> perl_lsp_rs_core::providers::inline_completion::InlineCompletionList {
    let constrained =
        constrain_inline_completions_to_selected_info(candidates, selected, line, character);

    if trigger_kind == InlineCompletionTriggerKind::Automatic {
        return provider.select_automatic_item(constrained);
    }

    perl_lsp_rs_core::providers::inline_completion::InlineCompletionList {
        items: constrained.into_iter().map(|candidate| candidate.item).collect(),
    }
}

/// Attach external-backend evidence to AI-produced items.
///
/// AI text carries no local supporting fact, so it enters finalization as
/// low-confidence external evidence and is never shown as automatic ghost text.
pub(crate) fn evaluate_external_backend_items(
    list: perl_lsp_rs_core::providers::inline_completion::InlineCompletionList,
) -> Vec<EvaluatedInlineCompletionItem> {
    list.items.into_iter().map(EvaluatedInlineCompletionItem::from_external_backend).collect()
}

/// Typed outcome of one external (AI) inline-completion evaluation through the
/// shared policy seam.
///
/// The buffered route and the custom streaming route must reach the same
/// verdict for the same candidate, so both consume this single helper; a
/// filtered result is a typed decision (#10005's terminal owner), never an
/// implicit empty list.
#[derive(Debug)]
pub(crate) enum ExternalCompletionOutcome {
    /// At least one evaluated external candidate survived range, parse-safety,
    /// selected-completion, and trigger policy.
    Accepted(perl_lsp_rs_core::providers::inline_completion::InlineCompletionList),
    /// Nothing survived and the configured fallback asks for the deterministic
    /// route.
    FallbackRequired,
    /// Nothing survived and no fallback is configured; the result is final and
    /// empty.
    FinalEmpty,
}

/// Whether an external (AI) backend may be consulted for this trigger.
///
/// Automatic ghost-text requests never make remote calls: external candidates
/// enter as low-confidence evidence and cannot qualify for automatic display,
/// so dispatching would only add latency and cost. An automatic custom-stream
/// request is delegated to the standard route before any backend dispatch.
pub(crate) fn external_completion_permitted(trigger_kind: InlineCompletionTriggerKind) -> bool {
    trigger_kind != InlineCompletionTriggerKind::Automatic
}

/// Evaluate external backend items through the one shared finalization seam:
/// exact replacement ranges, parse-damage filter, external-evidence wrap,
/// selected-completion constraint, and trigger policy.
#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_external_candidates(
    provider: &InlineCompletionProvider,
    items: Vec<perl_lsp_rs_core::providers::inline_completion::InlineCompletionItem>,
    text: &str,
    context: &perl_lsp_rs_core::providers::inline_completion::PreparedInlineCompletionContext,
    selected: Option<&SelectedInlineCompletionInfo>,
    trigger_kind: InlineCompletionTriggerKind,
    line: u32,
    character: u32,
    fallback: bool,
) -> ExternalCompletionOutcome {
    let list = perl_lsp_rs_core::providers::inline_completion::InlineCompletionList { items };
    let list = provider.apply_replacement_ranges_for_context(list, context, line, character);
    let list = provider.filter_parse_safe_items(list, text, line, character);
    let finalized = finalize_inline_completions(
        provider,
        evaluate_external_backend_items(list),
        selected,
        trigger_kind,
        line,
        character,
    );
    if finalized.items.is_empty() {
        if fallback {
            ExternalCompletionOutcome::FallbackRequired
        } else {
            ExternalCompletionOutcome::FinalEmpty
        }
    } else {
        ExternalCompletionOutcome::Accepted(finalized)
    }
}

fn inline_use_module_fragment(prefix: &str) -> Option<&str> {
    let current_line = prefix.rsplit(['\n', '\r']).next()?;
    let use_index = current_line.rfind("use ")?;
    let fragment = &current_line[use_index + 4..];
    fragment
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, ':' | '_'))
        .then_some(fragment)
}

fn should_collect_inline_modules(fragment: &str) -> bool {
    !fragment.is_empty()
        && (fragment.contains("::")
            || fragment.chars().next().is_some_and(|ch| ch.is_ascii_uppercase()))
}

impl LspServer {
    pub(crate) fn record_provider_decision_trace(&self, provider: &str, receipt: &Value) {
        if receipt.is_object() {
            self.provider_decision_traces
                .lock()
                .insert(provider.to_string(), normalize_provider_decision_receipt(receipt.clone()));
        }
    }

    pub(crate) fn record_live_provider_decision_trace(
        &self,
        method: &str,
        result: &Result<Option<Value>, JsonRpcError>,
    ) {
        let Some(provider) = live_provider_trace_key(method) else {
            return;
        };
        if method == "textDocument/semanticTokens/full" && result.is_ok() {
            // The semantic-token full handler records a provider-specific trace that
            // distinguishes the source-backed compiler-token live slice from the
            // parser/HIR fallback. Do not replace it with the generic dispatcher
            // shape after the handler returns.
            return;
        }

        let shape = live_provider_result_shape(result);
        let mut receipt = serde_json::Map::new();
        receipt.insert("provider".to_string(), json!(provider));
        receipt.insert("provider_action".to_string(), json!(method));
        receipt.insert("decision".to_string(), json!(shape.decision));
        receipt.insert("reason".to_string(), json!(shape.reason));
        receipt.insert("fact_source".to_string(), json!("provider_runtime"));
        receipt.insert("confidence".to_string(), json!("low"));
        // Result shape does not establish accepted-state freshness. Let the
        // receipt normalizer retain its unknown default for this generic trace.
        receipt.insert("source_backed".to_string(), json!(false));
        receipt.insert("source_backed_state".to_string(), json!("not_proven_by_dispatch_trace"));
        receipt.insert("dynamic_boundary".to_string(), json!(false));
        receipt.insert("fallback_state".to_string(), json!(shape.fallback_state));
        receipt.insert("live_provider_result_kind".to_string(), json!(shape.result_kind));
        receipt.insert(
            "live_provider_result_count".to_string(),
            json!(u64::try_from(shape.result_count).unwrap_or(u64::MAX)),
        );
        receipt.insert("trace_only_no_live_behavior_change".to_string(), json!(true));
        if provider == "hover" {
            // Request-scoped: the hover handler that just ran set this on this
            // same thread inside the dispatcher's blocking task (#5003 PR1).
            if let Some(kind) = super::hover::take_hover_trace_source_region_kind() {
                receipt.insert("source_region_kind".to_string(), json!(kind));
            }
        }
        receipt.insert(
            "claim_boundary".to_string(),
            json!(
                "records live provider request shape only; compiler-fact trust remains gated by surface receipts"
            ),
        );
        if let Some((diagnostic_payload, user_message, has_dynamic_boundary)) =
            diagnostic_explanation_payload(method, result)
        {
            receipt.insert(
                "diagnostic_explanation_schema".to_string(),
                json!(DIAGNOSTIC_EXPLANATION_SCHEMA_VERSION),
            );
            receipt.insert("diagnostic_explanation".to_string(), diagnostic_payload);
            receipt.insert("user_message".to_string(), json!(user_message));
            if has_dynamic_boundary {
                receipt.insert("dynamic_boundary".to_string(), json!(true));
            }
            receipt.insert(
                "claim_boundary".to_string(),
                json!(
                    "records live diagnostic explanation payload only; no new suppression, severity, or support-tier promotion"
                ),
            );
        }
        if let Some(error) = shape.error {
            receipt.insert("provider_error".to_string(), error);
        }

        self.record_provider_decision_trace(provider, &Value::Object(receipt));
    }

    fn provider_decision_trace(&self, provider: &str) -> Option<Value> {
        self.provider_decision_traces.lock().get(provider).cloned()
    }

    fn attach_provider_decision_trace(&self, arguments: &mut [Value]) {
        let Some(request) = arguments.first_mut().and_then(Value::as_object_mut) else {
            return;
        };
        if request.contains_key("request_receipt") {
            return;
        }
        let Some(provider) = request.get("provider").and_then(Value::as_str).map(str::to_string)
        else {
            return;
        };
        let Some(trace) = self.provider_decision_trace(&provider) else {
            return;
        };
        let Some(request_id) = request.get("request_id") else {
            request.insert("request_receipt".to_string(), trace);
            return;
        };
        if let Some(typed_request_id) = JsonRpcId::try_from_value(request_id)
            && trace.get("request_id") == Some(&typed_request_id.to_value())
        {
            // The selector has been consumed by the server-side attachment;
            // keeping it in the provider arguments would look like a caller
            // selector combined with an explicit request_receipt.
            request.remove("request_id");
            request.insert("request_receipt".to_string(), trace);
        }
    }

    /// Handle textDocument/inlayHint request
    pub(crate) fn handle_inlay_hints(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        // Gate unadvertised feature
        if !self.advertised_features.lock().inlay_hints {
            return Err(crate::protocol::method_not_advertised());
        }

        use crate::protocol::req_range;

        // Return empty if client does not support inlay hints.
        if !self.client_capabilities.lock().inlay_hint_support {
            return Ok(Some(json!([])));
        }

        // Snapshot config once to avoid holding the lock across the hint generation.
        let (hints_enabled, param_hints, type_hints, max_label_length) = {
            let cfg = self.config.lock();
            (
                cfg.inlay_hints_enabled,
                cfg.inlay_hints_parameter_hints,
                cfg.inlay_hints_type_hints,
                cfg.inlay_hints_max_length,
            )
        };

        if !hints_enabled {
            return Ok(Some(json!([])));
        }

        let cap = inlay_hints_cap();

        if let Some(p) = params {
            let uri = req_uri(&p)?;

            // Extract the range parameter (required by LSP spec)
            // InlayHint range is required per spec, but we allow graceful degradation to full doc
            let range = if let Ok(((sl, sc), (el, ec))) = req_range(&p) {
                Some(perl_position_tracking::WireRange::new(
                    perl_position_tracking::WirePosition::new(sl, sc),
                    perl_position_tracking::WirePosition::new(el, ec),
                ))
            } else {
                None
            };

            // Clone the current document snapshot and release the mutex before
            // parameter-hint resolution can query the workspace index.
            let doc = {
                let documents = self.documents_guard();
                self.get_document(&documents, uri).cloned().ok_or_else(|| JsonRpcError {
                    code: INVALID_REQUEST,
                    message: format!("Document not open: {}", uri),
                    data: None,
                })?
            };
            let parsed = doc.current_parsed();
            if let Some(ast) = parsed.as_ref().and_then(|p| p.ast()) {
                let mut hints = Vec::new();
                if param_hints {
                    // Build a workspace method resolver that is called for every
                    // MethodCall node whose method is not defined in the current file.
                    // The resolver calls resolve_method_in_workspace (added by #1301)
                    // and extracts the parameter name list from the returned LSP
                    // SignatureInformation JSON, including the leading self/class param.
                    // The inlay-hints provider skips param[0] automatically, so the
                    // hints align correctly with the call-site argument positions.
                    // LCOV_EXCL_START — workspace resolver body requires a running LspServer;
                    // unreachable under `--lib` coverage (same class as #1301 false-low, #1282).
                    #[cfg(feature = "workspace")]
                    let ws_resolver = |method: &str| -> Option<Vec<String>> {
                        let sig = self.resolve_method_in_workspace(method)?;
                        let params = sig.get("parameters")?.as_array()?;
                        let names: Vec<String> = params
                            .iter()
                            .filter_map(|p| p.get("label")?.as_str())
                            .map(|label| {
                                // Strip leading sigil ($, @, %) to get bare name
                                label.trim_start_matches(['$', '@', '%']).to_string()
                            })
                            .collect();
                        if names.is_empty() { None } else { Some(names) }
                    };
                    // LCOV_EXCL_STOP
                    #[cfg(not(feature = "workspace"))]
                    let ws_resolver = |_method: &str| -> Option<Vec<String>> { None };

                    hints.extend(crate::inlay_hints::parameter_hints_with_resolver(
                        ast,
                        &|off| self.offset_to_pos16(&doc, off),
                        range,
                        Some(&ws_resolver),
                    ));
                }
                if type_hints {
                    hints.extend(crate::inlay_hints::trivial_type_hints(
                        ast,
                        &|off| self.offset_to_pos16(&doc, off),
                        range,
                    ));
                }

                let mut result = hints;
                for hint in &mut result {
                    truncate_inlay_hint_label(hint, max_label_length);
                }

                // Apply cap to inlay hints.
                if result.len() > cap {
                    tracing::debug!(from = result.len(), to = cap, "InlayHints: capping");
                    result.truncate(cap);
                }

                // Attach one authenticated #8342 subject per resolvable hint
                // (#14672), after the cap so no envelope is minted for a hint
                // that is about to be dropped. This replaces the previous
                // `data.uri` enrichment: `inlayHint/resolve` recovers the
                // document, the producing snapshot and the callable from the
                // envelope, never from the client's copy of `data`. Hints keep
                // their existing presentation data (docSummary / functionName /
                // paramIndex) — that is display text, not identity.
                let result = self.attach_inlay_hint_resolve_envelopes(
                    uri,
                    doc.incarnation,
                    parsed.as_deref(),
                    &result,
                );
                return Ok(Some(json!(result)));
            }
        }
        Ok(Some(json!([])))
    }

    /// Attach one authenticated #8342 resolve envelope to each resolvable hint
    /// (#14672).
    ///
    /// A hint is resolvable only when the client advertised the `label.location`
    /// resolve property, the producer recorded a callable name for the hint, and
    /// the connection still owns a session authenticator. Every other hint is
    /// returned unchanged: it stays a valid hint and keeps its presentation
    /// data, it simply carries no lazily resolvable label location. Failing to
    /// issue is therefore fail-closed for the location and harmless for the hint
    /// itself.
    ///
    /// Gating on the client property matters for response size as well as
    /// honesty. A token measures ~1.5 KB on the wire — the signed envelope is
    /// roughly 750 bytes of JSON, which the substrate's hex encoding then
    /// doubles — and a capped response holds up to [`inlay_hints_cap`] hints, so
    /// a full response for a `label.location` client can carry on the order of
    /// 750 KB of tokens. Minting them for a client that can never redeem one
    /// would be pure waste, so only advertised support pays that cost.
    /// `an_issued_envelope_stays_within_its_documented_wire_budget` pins the
    /// per-token size so it cannot drift silently.
    fn attach_inlay_hint_resolve_envelopes(
        &self,
        uri: &str,
        incarnation: u64,
        parsed: Option<&crate::state::ParsedSnapshot>,
        hints: &[Value],
    ) -> Vec<Value> {
        let mut enriched = hints.to_vec();

        let Some(parsed) = parsed else {
            return enriched;
        };

        // Read client capabilities before taking the authenticator, so this
        // path never holds the authenticator while acquiring another lock.
        let (supports_label_location, profile) = {
            let capabilities = self.client_capabilities.lock();
            let supports = capabilities
                .inlay_hint_resolve_support
                .as_ref()
                .is_some_and(|properties| properties.contains("label.location"));
            // The accepted text-sync session is the sole position-encoding
            // authority. Its contract is fail-closed to UTF-16, so this
            // profile must not read the removed client-capability field.
            let profile = "profile:inlayhint:utf16";
            (supports, profile)
        };
        if !supports_label_location {
            return enriched;
        }

        let guard = self.resolve_session_authenticator.lock();
        let Some(authenticator) = guard.as_ref() else {
            return enriched;
        };
        let Some(issuer) =
            InlayHintEnvelopeIssuer::new(authenticator, uri, incarnation, parsed, profile)
        else {
            return enriched;
        };

        for hint in &mut enriched {
            let Some(token) = issuer.issue_for(hint, authenticator) else {
                continue;
            };
            if let Some(object) = hint.as_object_mut() {
                let data = object.entry("data".to_string()).or_insert_with(|| json!({}));
                if let Some(data_object) = data.as_object_mut() {
                    data_object
                        .insert(INLAY_HINT_RESOLVE_ENVELOPE_KEY.to_string(), json!(token.as_str()));
                }
            }
        }

        enriched
    }

    /// Handle inlayHint/resolve request
    ///
    /// Resolves deferred properties of an inlay hint, such as:
    /// - tooltip: detailed explanation of the hint
    /// - label.location: source location for the hint label
    /// - command: executable command associated with the hint
    ///
    /// This allows the initial inlayHint response to be fast and defer
    /// expensive computations until the user actually views the hint.
    pub(crate) fn handle_inlay_hint_resolve(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        if let Some(mut hint) = params {
            // `labelDetails` is client-round-tripped presentation data. Never
            // trust it merely because it is present: a client can fabricate a
            // complete-looking hint without a server-issued resolve envelope.
            // Drop it before resolving so the only location we can add below
            // comes from an authenticated, current subject.
            if let Some(object) = hint.as_object_mut() {
                object.remove("labelDetails");
                // The same applies to a `location` the client attached to a
                // label part: the only part location we emit is the one the
                // authenticated subject selects below (#14679 shape, #14672
                // authority).
                if let Some(Value::Array(parts)) = object.get_mut("label") {
                    for part in parts.iter_mut() {
                        if let Some(part) = part.as_object_mut() {
                            part.remove("location");
                        }
                    }
                }
            }

            // Extract hint properties for tooltip and label location generation
            let label =
                crate::inlay_hints::inlay_hint_label_str(&hint).unwrap_or_default().to_string();
            let kind = hint.get("kind").and_then(|k| k.as_u64()).unwrap_or(0);

            // Add tooltip if not already present.
            // Prefer documentation summary from hint data (Phase 3);
            // fall back to generic tooltip generation.
            if hint.get("tooltip").is_none() {
                let tooltip = hint
                    .pointer("/data/docSummary")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .or_else(|| {
                        // Check for deferred tooltip embedded in data
                        hint.pointer("/data/tooltip").and_then(|v| v.as_str()).map(String::from)
                    })
                    .unwrap_or_else(|| match kind {
                        1 => {
                            // Type hint
                            if label.contains("Str") {
                                "String value".to_string()
                            } else if label.contains("Num") {
                                "Numeric value".to_string()
                            } else if label.contains("Array") || label.contains("ARRAY") {
                                "Array reference".to_string()
                            } else if label.contains("Hash") || label.contains("HASH") {
                                "Hash reference".to_string()
                            } else if label.contains("Regex") {
                                "Regular expression".to_string()
                            } else if label.contains("CodeRef") {
                                "Code reference (anonymous subroutine)".to_string()
                            } else {
                                "Type annotation".to_string()
                            }
                        }
                        2 => {
                            let param_name = label.trim_end_matches(':').trim();
                            // Include the function name in the tooltip when available
                            let func = hint
                                .pointer("/data/functionName")
                                .and_then(|v| v.as_str())
                                .or_else(|| hint.pointer("/data/function").and_then(|v| v.as_str()))
                                .unwrap_or("unknown");
                            format!("{}() — parameter: {}", func, param_name)
                        }
                        _ => "Inlay hint".to_string(),
                    });
                if let Some(obj) = hint.as_object_mut() {
                    obj.insert("tooltip".to_string(), json!(tooltip));
                }
            }

            // Fill `InlayHintLabelPart.location` for parameter hints (kind=2), but only when
            // the client declared "label.location" in resolveSupport.properties and the hint
            // carries an authenticated currentness-bound subject (#14672). The label's
            // representation is preserved: the provider already emits parameter labels as
            // parts, and resolve only populates the advertised nested property (#14679). A
            // string label is left untouched rather than rewritten into parts.
            let client_supports_label_location = self
                .client_capabilities
                .lock()
                .inlay_hint_resolve_support
                .as_ref()
                .map(|props| props.contains("label.location"))
                .unwrap_or(false);

            if kind == 2
                && client_supports_label_location
                && let Some(label_location) = self.resolve_hint_label_location(&hint)
                && let Some(obj) = hint.as_object_mut()
                && let Some(Value::Array(parts)) = obj.get_mut("label")
                && let Some(part) = parts
                    .iter_mut()
                    .find(|part| part.get("value").is_some() && part.get("location").is_none())
                && let Some(part) = part.as_object_mut()
            {
                part.insert("location".to_string(), label_location);
            }

            Ok(Some(hint))
        } else {
            Err(invalid_params("Missing inlay hint parameter"))
        }
    }

    /// Resolve the LSP Location for an inlay hint label, enabling click-to-definition.
    ///
    /// The subject comes from the authenticated #8342 envelope this server issued
    /// when it produced the hint, never from the client's copy of `data`
    /// (#14672). Before that migration the document and the callable were read
    /// straight out of the round-tripped item, so a fabricated hint — one never
    /// preceded by any `textDocument/inlayHint` request — resolved to a real
    /// source range, and a hint issued before an edit was silently reprojected
    /// against different source.
    /// The verified call-site position selects the last same-package definition,
    /// or the package named by an authenticated qualified callable.
    ///
    /// Returns `None`, leaving the label part without a `location`, when:
    ///
    /// - the item carries no envelope, or one this session cannot authenticate
    ///   (foreign session, tampered tag, wrong family or version, malformed);
    /// - the authenticated hint position does not match the item being resolved,
    ///   so a valid envelope cannot be moved onto a different hint;
    /// - the recorded document is no longer open, or the URI was closed and
    ///   reopened since issuance (a new open instance, even on identical text);
    /// - the document's parsed snapshot moved — generation or content hash
    ///   differs from the one that produced the hint;
    /// - the recorded callable has no declaration in that exact snapshot.
    fn resolve_hint_label_location(&self, hint: &Value) -> Option<Value> {
        let token = ResolveEnvelopeToken::parse(
            hint.pointer("/data/resolveEnvelope").and_then(Value::as_str)?,
        )
        .ok()?;

        let subject = {
            let guard = self.resolve_session_authenticator.lock();
            let authenticator = guard.as_ref()?;
            ResolveEnvelopeCodec::default()
                .validate::<InlayHintResolveSubjectV1, _>(
                    &token,
                    authenticator.session_identity(),
                    authenticator,
                )
                .ok()?
                .into_parts()
                .1
        };

        // The envelope authenticates one exact hint. Refuse a valid envelope
        // that has been reattached to a different hint in the same document.
        //
        // Kind needs no separate comparison here: only parameter hints carry a
        // `data.functionName`, so only `kind: 2` ever receives an envelope, and
        // the caller already gates this path on the item's `kind == 2`. Every
        // field the returned location derives from is authenticated, so an item
        // whose presentation the client altered still resolves to exactly the
        // location its authenticated position and callable select.
        let position = hint.get("position")?;
        if position.get("line").and_then(Value::as_u64) != Some(u64::from(subject.line))
            || position.get("character").and_then(Value::as_u64)
                != Some(u64::from(subject.character))
        {
            return None;
        }

        let documents = self.documents_guard();
        let doc = self.get_document(&documents, &subject.uri)?;
        let parsed = doc.current_parsed()?;

        // `CurrentSubjectBound` replay: the item is valid only while the exact
        // open instance and the exact snapshot that produced it are current.
        //
        // The incarnation check is load-bearing, not belt-and-braces: a
        // `didClose` + `didOpen` cycle installs a fresh `DocumentState` whose
        // generation restarts at `FIRST_ACCEPTED_DOCUMENT_GENERATION`, and
        // unchanged text reproduces the same content hash, so the generation
        // and hash pair repeats across a reopen. That is the same ABA hole
        // `text_sync::document_generation_still_current` closes with
        // `Arc::ptr_eq`; a wire subject cannot carry an `Arc`, so it carries
        // the process-unique instance identity instead.
        if doc.incarnation != subject.incarnation
            || parsed.generation() != subject.generation
            || parsed.content_hash() != subject.content_hash
        {
            return None;
        }

        let ast = parsed.ast()?;
        let function_name = subject.function_name.as_str();
        let call_site_offset = self.pos16_to_offset(doc, subject.line, subject.character);

        let sub_node = inlay_hint_declaration::effective_subroutine_declaration(
            ast,
            function_name,
            call_site_offset,
        )?;
        let (start_line, start_char) = self.offset_to_pos16(doc, sub_node.location.start);
        let (end_line, end_char) = self.offset_to_pos16(doc, sub_node.location.end);

        Some(json!({
            "uri": subject.uri,
            "range": {
                "start": { "line": start_line, "character": start_char },
                "end":   { "line": end_line,   "character": end_char   }
            }
        }))
    }

    /// Handle textDocument/selectionRange request
    pub(crate) fn handle_selection_range(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        // Gate unadvertised feature
        if !self.advertised_features.lock().selection_range {
            return Err(crate::protocol::method_not_advertised());
        }

        if let Some(p) = params {
            let uri = req_uri(&p)?;
            let positions = p["positions"]
                .as_array()
                .ok_or_else(|| invalid_params("Missing required parameter: positions"))?;

            let documents = self.documents_guard();
            let doc = self.get_document(&documents, uri).ok_or_else(|| JsonRpcError {
                code: INVALID_REQUEST,
                message: format!("Document not open: {}", uri),
                data: None,
            })?;

            // Use the text-based provider so selection expansion still works for
            // hash access, strings, and function signatures even when the AST
            // hierarchy does not expose those intermediate ranges directly.
            let requested_positions: Vec<lsp_types::Position> = positions
                .iter()
                .map(|pos| {
                    let line =
                        pos["line"].as_u64().and_then(|v| u32::try_from(v).ok()).unwrap_or(0);
                    let col =
                        pos["character"].as_u64().and_then(|v| u32::try_from(v).ok()).unwrap_or(0);
                    lsp_types::Position::new(line, col)
                })
                .collect();

            let out = crate::features::lsp_selection_range::selection_ranges(
                &doc.text,
                &requested_positions,
            );
            Ok(Some(json!(out)))
        } else {
            Ok(Some(json!([])))
        }
    }

    /// Handle textDocument/codeLens request
    pub(crate) fn handle_code_lens(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        // Gate unadvertised feature
        if !self.advertised_features.lock().code_lens {
            return Err(crate::protocol::method_not_advertised());
        }

        let _progress = RequestProgressGuard::new(self, "code-lens", "Resolving code lenses");
        self.handle_code_lens_inner(params)
    }

    fn handle_code_lens_inner(&self, params: Option<Value>) -> Result<Option<Value>, JsonRpcError> {
        if let Some(params) = params {
            let uri = req_uri(&params)?;
            let cap = code_lens_cap();
            let doc_snapshot = {
                let documents = self.documents_guard();
                self.get_document(&documents, uri).cloned()
            };

            if let Some(doc) = doc_snapshot {
                if doc.full_sync_required() {
                    return Ok(Some(json!([])));
                }
                let start = Instant::now();
                let deadline = code_lens_resolve_deadline();
                let parsed = doc.current_parsed();
                if let Some(ast) = parsed.as_ref().and_then(|p| p.ast()) {
                    let provider = CodeLensProvider::with_source(doc.text_arc.to_string())
                        .with_file_path(uri.to_string());
                    let mut lenses = provider.extract(ast);

                    // Add shebang lens if applicable
                    if let Some(mut shebang_lens) = get_shebang_lens(&doc.text) {
                        // `perl.runScript` refuses to run without a file.
                        if let Some(command) = shebang_lens.command.as_mut() {
                            command.arguments = Some(vec![json!(uri)]);
                        }
                        lenses.insert(0, shebang_lens);
                    }

                    // Apply cap to code lenses
                    if lenses.len() > cap {
                        tracing::debug!(from = lenses.len(), to = cap, "CodeLens: capping");
                        lenses.truncate(cap);
                    }

                    let lenses = self.prepare_code_lenses_for_client(lenses, start, deadline);
                    return Ok(Some(json!(lenses)));
                } else {
                    // Text-based fallback when AST is not available
                    let mut text_lenses = self.extract_text_based_code_lenses(&doc.text, uri);
                    // Add subtest lenses via text scanning (AST not available)
                    text_lenses.extend(CodeLensProvider::extract_subtest_lenses(&doc.text));
                    // Apply cap to text-based lenses
                    if text_lenses.len() > cap {
                        tracing::debug!(
                            from = text_lenses.len(),
                            to = cap,
                            "CodeLens (text): capping"
                        );
                        text_lenses.truncate(cap);
                    }
                    let text_lenses =
                        self.prepare_code_lenses_for_client(text_lenses, start, deadline);
                    return Ok(Some(json!(text_lenses)));
                }
            }
        }

        Ok(Some(json!([])))
    }

    fn client_supports_code_lens_command_resolve(&self) -> bool {
        self.client_capabilities
            .lock()
            .code_lens_resolve_support
            .as_ref()
            .is_some_and(|properties| properties.contains("command"))
    }

    fn prepare_code_lenses_for_client(
        &self,
        lenses: Vec<crate::code_lens_provider::CodeLens>,
        start: Instant,
        deadline: Duration,
    ) -> Vec<crate::code_lens_provider::CodeLens> {
        if self.client_supports_code_lens_command_resolve() {
            return lenses;
        }

        lenses
            .into_iter()
            .map(|lens| self.resolve_code_lens_for_client(lens, start, deadline))
            .collect()
    }

    fn resolve_code_lens_for_client(
        &self,
        lens: crate::code_lens_provider::CodeLens,
        start: Instant,
        deadline: Duration,
    ) -> crate::code_lens_provider::CodeLens {
        if lens.command.is_some() || lens.data.is_none() {
            return lens;
        }

        let symbol_name =
            lens.data.as_ref().and_then(|d| d.get("name")).and_then(|n| n.as_str()).unwrap_or("");
        let symbol_kind = lens
            .data
            .as_ref()
            .and_then(|d| d.get("kind"))
            .and_then(|k| k.as_str())
            .unwrap_or("unknown");
        let reference_count =
            self.count_code_lens_references(symbol_name, symbol_kind, start, deadline);
        resolve_code_lens(lens, reference_count)
    }

    /// Count references for a code lens. Uses three fallback tiers:
    /// 1. Workspace index `count_usages` (cross-file, deduped, authoritative when available)
    /// 2. Per-document AST `count_references` (single-file, NodeKind-aware)
    /// 3. Text-based `count_references_text_based` (regex fallback, may over/under-count)
    ///
    /// These tiers are NOT semantically equivalent and may produce different counts
    /// for the same symbol. This is a known limitation tracked in #5079.
    /// Unifying them requires refactoring the indexing pipeline to guarantee
    /// synchronous index availability before codeLens resolution.
    fn count_code_lens_references(
        &self,
        symbol_name: &str,
        symbol_kind: &str,
        start: Instant,
        deadline: Duration,
    ) -> usize {
        #[cfg(feature = "workspace")]
        let index_count = if self.workspace_index_stale_for_any_open_document() {
            None
        } else {
            self.coordinator().map(|coord| coord.index().count_usages(symbol_name))
        };
        #[cfg(not(feature = "workspace"))]
        let index_count: Option<usize> = None;

        if let Some(count) = index_count {
            return count;
        }

        let snapshot = self.documents_scan_snapshot();
        let mut count = 0;
        for (scanned_docs, view) in snapshot.iter().enumerate() {
            if scanned_docs % 10 == 0 && start.elapsed() >= deadline {
                tracing::debug!(
                    scanned = scanned_docs,
                    count,
                    "CodeLensResolve: deadline exceeded, returning partial"
                );
                break;
            }

            if let Some(ref ast) = view.ast {
                count += self.count_references(ast, symbol_name, symbol_kind);
            } else {
                count += self.count_references_text_based(&view.text, symbol_name, symbol_kind);
            }
        }
        count
    }

    /// Handle codeLens/resolve request
    ///
    /// This implementation uses the snapshot pattern to minimize lock hold time.
    /// The documents lock is held only during the snapshot creation, then released
    /// before the CPU-intensive reference counting work begins.
    ///
    /// Includes deadline enforcement to prevent blocking on large workspaces.
    pub(crate) fn handle_code_lens_resolve(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        let start = Instant::now();
        let deadline = code_lens_resolve_deadline();

        let params = params.ok_or_else(|| {
            invalid_params("codeLens/resolve: missing required parameter 'params'")
        })?;

        // Parse the code lens
        if let Ok(lens) = serde_json::from_value::<crate::code_lens_provider::CodeLens>(params) {
            // Extract the symbol name and kind from the lens data
            let symbol_name = lens
                .data
                .as_ref()
                .and_then(|d| d.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or("");

            let symbol_kind = lens
                .data
                .as_ref()
                .and_then(|d| d.get("kind"))
                .and_then(|k| k.as_str())
                .unwrap_or("unknown");

            let total_references =
                self.count_code_lens_references(symbol_name, symbol_kind, start, deadline);

            let resolved = resolve_code_lens(lens, total_references);
            return Ok(Some(json!(resolved)));
        }

        Err(invalid_params("codeLens/resolve: parameter 'params' must be a code lens object"))
    }

    /// Handle textDocument/inlineCompletion request.
    ///
    /// When an AI backend is registered and AI completion is enabled in config,
    /// the handler tries the backend first. On failure or empty results, it
    /// falls back to deterministic completions (controlled by the `fallback` config field).
    pub(crate) fn handle_inline_completion(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        use crate::inline_completions::InlineCompletionProvider;

        if !self.advertised_features.lock().inline_completion {
            return Err(crate::protocol::method_not_advertised());
        }

        if let Some(params) = params {
            let uri = req_uri(&params)?;
            let (line, character) = req_position(&params)?;
            let trigger_kind = inline_completion_trigger_kind(&params)?;
            let selected_completion = selected_inline_completion_info(&params)?;

            // Snapshot text plus its version/generation identity under the
            // document lock, then release before any slow work. The identity
            // binds the invoked AI context to one immutable snapshot.
            let (text, snapshot_identity) = {
                let documents = self.documents_guard();
                match self.get_document(&documents, uri) {
                    Some(doc) => match doc.text_for_user_answers() {
                        Some(text) => (
                            text.to_string(),
                            InlineCompletionSnapshotIdentity {
                                document_version: Some(i64::from(doc.version)),
                                source_generation: Some(u64::from(
                                    doc.generation.load(std::sync::atomic::Ordering::Acquire),
                                )),
                            },
                        ),
                        None => {
                            return Ok(Some(json!({ "items": [] })));
                        }
                    },
                    None => {
                        return Ok(Some(json!({ "items": [] })));
                    }
                }
            };

            let provider = InlineCompletionProvider::new();

            // Try AI backend if enabled
            let (ai_enabled, ai_fallback, ai_max_output_tokens, ai_timeout_ms) = {
                let cfg = self.config.lock();
                let a = &cfg.ai_completion;
                (a.enabled, a.fallback, a.max_output_tokens, a.timeout_ms)
            };
            // Automatic requests are deterministic-first: a keystroke-triggered
            // suggestion must not wait on — or pay for — a remote call, and no
            // external candidate can qualify for automatic display anyway. The
            // predicate is shared with the custom streaming route.
            let consult_backend = ai_enabled && external_completion_permitted(trigger_kind);
            if consult_backend {
                // Invoked AI preparation is snapshot-bound and fails closed:
                // a request version that no longer matches the snapshot, or a
                // cursor inside a hard-reject zone, makes zero backend calls.
                let request_document_version = params
                    .pointer("/context/selectedCompletionInfo/textDocumentVersion")
                    .and_then(Value::as_i64);
                if let PreparedInvocationContext::Ready(context) = provider.prepare_invoked_context(
                    &text,
                    line,
                    character,
                    snapshot_identity,
                    request_document_version,
                ) {
                    let backend_result = self.try_ai_inline_completion(
                        &context,
                        ai_max_output_tokens,
                        ai_timeout_ms,
                    );
                    match backend_result {
                        Ok(ref items) if !items.is_empty() => {
                            match evaluate_external_candidates(
                                &provider,
                                items.clone(),
                                &text,
                                &context,
                                selected_completion.as_ref(),
                                trigger_kind,
                                line,
                                character,
                                ai_fallback,
                            ) {
                                ExternalCompletionOutcome::Accepted(list) => {
                                    return Ok(Some(serde_json::to_value(list).map_err(|e| {
                                        crate::protocol::internal_error(&format!(
                                            "Failed to serialize inline completions: {}",
                                            e
                                        ))
                                    })?));
                                }
                                ExternalCompletionOutcome::FinalEmpty => {
                                    return Ok(Some(json!({ "items": [] })));
                                }
                                ExternalCompletionOutcome::FallbackRequired => {
                                    // Fall through to the deterministic route.
                                }
                            }
                        }
                        Err(ref e) => {
                            if matches!(e, BackendError::Auth(_)) {
                                self.notify_ai_auth_failure();
                            }
                            tracing::debug!("AI inline completion failed: {}", e);
                            if !ai_fallback {
                                return Ok(Some(json!({ "items": [] })));
                            }
                            // Fall through to deterministic
                        }
                        _ => {
                            // Ok(empty) — fall through to deterministic if fallback enabled
                            if !ai_fallback {
                                return Ok(Some(json!({ "items": [] })));
                            }
                        }
                    }
                }
            }

            // Deterministic fallback
            let environment = provider
                .prepare_context(&text, line, character)
                .map(|context| {
                    self.inline_completion_environment_for_context(
                        uri,
                        text.as_str(),
                        line,
                        character,
                        &context,
                    )
                })
                .unwrap_or_default();
            let completions = finalize_inline_completions(
                &provider,
                provider.evaluate_inline_completions(&text, line, character, &environment),
                selected_completion.as_ref(),
                trigger_kind,
                line,
                character,
            );
            return Ok(Some(serde_json::to_value(completions).map_err(|e| {
                crate::protocol::internal_error(&format!(
                    "Failed to serialize inline completions: {}",
                    e
                ))
            })?));
        }

        Ok(Some(json!({ "items": [] })))
    }

    /// Evaluate the deterministic inline-completion route for one request.
    ///
    /// Buffered responses, streaming terminal fallbacks, and filtered external
    /// finals all reach this one helper, so a streamed AI candidate and a
    /// buffered one receive the same range, safety, selection, and trigger
    /// verdicts.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn deterministic_inline_items(
        &self,
        provider: &InlineCompletionProvider,
        uri: &str,
        text: &str,
        line: u32,
        character: u32,
        selected: Option<&SelectedInlineCompletionInfo>,
        trigger_kind: InlineCompletionTriggerKind,
    ) -> Vec<perl_lsp_rs_core::providers::inline_completion::InlineCompletionItem> {
        let environment = provider
            .prepare_context(text, line, character)
            .map(|context| {
                self.inline_completion_environment_for_context(uri, text, line, character, &context)
            })
            .unwrap_or_default();
        finalize_inline_completions(
            provider,
            provider.evaluate_inline_completions(text, line, character, &environment),
            selected,
            trigger_kind,
            line,
            character,
        )
        .items
    }

    pub(crate) fn inline_completion_environment_for_context(
        &self,
        uri: &str,
        text: &str,
        line: u32,
        character: u32,
        context: &perl_lsp_rs_core::providers::inline_completion::PreparedInlineCompletionContext,
    ) -> InlineCompletionEnvironment {
        let mut environment = InlineCompletionEnvironment::default();

        if let Some(fragment) = inline_use_module_fragment(context.prefix.as_str())
            && should_collect_inline_modules(fragment)
            && let Some(cursor_offset) = position_to_offset(text, line, character)
        {
            let (include_paths, system_inc_paths, include_system_inc) =
                self.module_completion_roots_for_doc(uri, text, cursor_offset);
            let include_paths =
                self.inline_module_scan_roots(uri, text, cursor_offset, include_paths);
            let mut available_modules = collect_module_names_from_roots_with_cache(
                fragment,
                &include_paths,
                &system_inc_paths,
                include_system_inc,
                Some(&self.module_scan_cache),
                &|| false,
            );
            self.add_workspace_index_inline_modules(
                fragment,
                uri,
                text,
                cursor_offset,
                &mut available_modules,
            );
            available_modules.sort();
            available_modules.dedup();
            environment.available_modules = available_modules;
        }

        if let Some((package, _fragment)) =
            inline_package_receiver_method_fragment(context.prefix.as_str())
        {
            self.add_workspace_index_inline_package_methods(
                package,
                &mut environment.package_methods,
            );
        }

        environment
    }

    fn inline_module_scan_roots(
        &self,
        uri: &str,
        text: &str,
        cursor_offset: usize,
        include_paths: Vec<PathBuf>,
    ) -> Vec<PathBuf> {
        let Some(context) =
            self.effective_inc_context_for_doc(Some(uri), Some(text), Some(cursor_offset))
        else {
            return include_paths;
        };

        filter_workspace_root_from_inline_module_scan_roots(&context.root, include_paths)
    }

    fn add_workspace_index_inline_modules(
        &self,
        fragment: &str,
        uri: &str,
        text: &str,
        cursor_offset: usize,
        available_modules: &mut Vec<String>,
    ) {
        #[cfg(feature = "workspace")]
        {
            // Wait for the workspace index to finish building before querying it.
            // Without this, an inlineCompletion request while the index is in Building
            // state routes to Partial and fewer workspace module completions are returned.
            // Mirrors the pattern used by completion (#3069) and workspace/symbol (#1514).
            let _ = self.check_index_readiness(IndexReadinessPolicy::WaitBriefly);
            let IndexAccessMode::Full(coordinator) = route_index_access(self.coordinator()) else {
                return;
            };
            let inc_context =
                self.effective_inc_context_for_doc(Some(uri), Some(text), Some(cursor_offset));
            let mut seen: std::collections::HashSet<String> =
                available_modules.iter().cloned().collect();

            for symbol in coordinator.index().find_symbols(fragment) {
                if !is_inline_workspace_module_symbol(&symbol) {
                    continue;
                }
                if let Some(ref context) = inc_context
                    && !context.symbol_uri_reachable(&symbol.uri)
                {
                    continue;
                }

                let module_name = inline_workspace_module_name(&symbol);
                if !module_name.starts_with(fragment) {
                    continue;
                }
                if seen.insert(module_name.clone()) {
                    available_modules.push(module_name);
                }
            }
        }

        #[cfg(not(feature = "workspace"))]
        let _ = (fragment, uri, text, cursor_offset, available_modules);
    }

    fn add_workspace_index_inline_package_methods(
        &self,
        package: &str,
        package_methods: &mut Vec<InlinePackageMethodFact>,
    ) {
        #[cfg(feature = "workspace")]
        {
            let IndexAccessMode::Full(coordinator) = route_index_access(self.coordinator()) else {
                return;
            };

            for symbol in coordinator.index().get_package_members(package) {
                if !is_inline_workspace_method_symbol(&symbol) {
                    continue;
                }
                let Some(method) = inline_workspace_package_method_fact(package, &symbol) else {
                    continue;
                };
                package_methods.push(method);
            }

            package_methods.sort_by(|left, right| {
                left.package.cmp(&right.package).then_with(|| left.name.cmp(&right.name))
            });
            package_methods
                .dedup_by(|left, right| left.package == right.package && left.name == right.name);
        }

        #[cfg(not(feature = "workspace"))]
        let _ = (package, package_methods);
    }

    /// Attempt AI-backed inline completion.
    ///
    /// Returns `Ok(items)` on success, `Err` on any failure.
    fn try_ai_inline_completion(
        &self,
        context: &perl_lsp_rs_core::providers::inline_completion::PreparedInlineCompletionContext,
        max_output_tokens: u32,
        timeout_ms: u64,
    ) -> Result<
        Vec<perl_lsp_rs_core::providers::inline_completion::InlineCompletionItem>,
        perl_lsp_rs_core::providers::inline_completion::BackendError,
    > {
        // Get the backend from server state (if registered)
        let backend = self.ai_backend();
        let backend = match backend.as_ref() {
            Some(b) => b,
            None => return Ok(vec![]),
        };

        let req = perl_lsp_rs_core::providers::inline_completion::BackendRequest {
            context: context.clone(),
            max_output_tokens,
            timeout_ms,
        };

        let texts = backend.complete(&req)?;
        let items = texts
            .into_iter()
            .map(|text| perl_lsp_rs_core::providers::inline_completion::InlineCompletionItem {
                insert_text: text,
                filter_text: None,
                range: None,
                command: None,
            })
            .collect();

        Ok(items)
    }

    /// Handle textDocument/inlineValue request
    ///
    /// Returns `InlineValueVariableLookup` items so the debug client resolves
    /// actual variable values via DAP, rather than displaying placeholder text.
    /// Supports scalar ($), array (@), and hash (%) variables.
    pub(crate) fn handle_inline_value(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        use crate::protocol::req_range;
        if let Some(params) = params {
            let uri = req_uri(&params)?;
            let ((start_line, _start_char), (end_line, _end_char)) = req_range(&params)?;

            // Use stoppedLocation from debug context to limit scope when available
            let context = &params["context"];
            let effective_end = context
                .get("stoppedLocation")
                .and_then(|loc| loc.get("end"))
                .and_then(|end| end.get("line"))
                .and_then(|l| l.as_u64())
                .and_then(|v| u32::try_from(v).ok())
                .map(|stopped_line| stopped_line.min(end_line))
                .unwrap_or(end_line);

            let documents = self.documents_guard();
            if let Some(doc) = self.get_document(&documents, uri) {
                use super::super::byte_to_utf16_col;

                let mut inline_values = Vec::new();

                let source_text = doc.text.as_str();
                // Build the AST-aware source-region index once for the entire
                // document so we can classify each match's byte range and skip
                // matches inside string literals, quote-like bodies, and
                // heredocs (#4630).
                let region_index =
                    perl_parser_core::syntax::source_context::SourceRegionIndex::build(source_text);

                let lines: Vec<&str> = source_text.lines().collect();
                // True byte start of each line. `lines()` drops `\r\n`, so
                // summing `len() + 1` per line drifts one byte early per
                // CRLF line (#18096); scanning terminators once is exact
                // and O(n) instead of recomputed per line.
                let line_byte_starts: Vec<usize> = {
                    let mut starts = vec![0usize];
                    let mut pos = 0usize;
                    for chunk in source_text.split_inclusive('\n') {
                        pos += chunk.len();
                        starts.push(pos);
                    }
                    starts
                };
                let requested_line_count = effective_end
                    .checked_sub(start_line)
                    .map_or(0, |line_delta| line_delta.saturating_add(1) as usize);

                let Some(re) = inline_value_regex() else {
                    return Ok(Some(json!([])));
                };

                // Track POD block state. POD directives (`=pod`, `=head1`, …)
                // open a block until `=cut` or `=end`; `=for` is single-paragraph
                // only. We must scan from the top of the file because the
                // requested range may begin inside an already-open POD block.
                //
                // NOTE: This is a line-level heuristic, not an AST cross-check.
                // Variables inside double-quoted strings are still matched
                // because distinguishing interpolation from real code requires
                // AST context (see issue #4630).
                let mut in_pod = false;
                for (i, line) in lines.iter().copied().enumerate() {
                    if i >= start_line as usize {
                        break;
                    }
                    if is_pod_directive(line) {
                        update_pod_state(line, &mut in_pod);
                    }
                }

                for (line_num, line_text) in lines
                    .iter()
                    .copied()
                    .enumerate()
                    .skip(start_line as usize)
                    .take(requested_line_count)
                {
                    let line_num = line_num as u32;

                    // Update POD block state for the current line
                    if is_pod_directive(line_text) {
                        update_pod_state(line_text, &mut in_pod);
                        continue;
                    }
                    if in_pod {
                        continue;
                    }

                    // Skip comment lines to avoid false-positive inline values
                    // for variables mentioned in comments (e.g. `# $variable`).
                    if is_comment_line(line_text) {
                        continue;
                    }

                    // Find $scalar, @array, and %hash variables
                    // Compute the byte offset of this line's start in the
                    // full source so we can classify match ranges against the
                    // SourceRegionIndex.
                    let line_byte_start = line_byte_starts
                        .get(line_num as usize)
                        .copied()
                        .unwrap_or(source_text.len());
                    for cap in re.captures_iter(line_text) {
                        if let Some(m) = cap.get(0) {
                            let var_text = m.as_str();

                            // Classify this match against the source-region
                            // index. Skip matches inside string literals,
                            // quote-like bodies, and heredocs to prevent the
                            // DAP client from resolving inline values for
                            // variables embedded in strings (#4630).
                            let abs_start = line_byte_start + m.start();
                            let abs_end = line_byte_start + m.end();
                            use perl_parser_core::syntax::source_context::RangeClassification;
                            match region_index.classify_range(abs_start, abs_end) {
                                RangeClassification::Proven {
                                    kind: perl_parser_core::syntax::source_context::SourceRegionKind::StringLiteral
                                        | perl_parser_core::syntax::source_context::SourceRegionKind::QuoteLike
                                        | perl_parser_core::syntax::source_context::SourceRegionKind::Heredoc
                                        | perl_parser_core::syntax::source_context::SourceRegionKind::RegexLike,
                                } => {
                                    continue;
                                }
                                RangeClassification::Ambiguous | RangeClassification::OutOfBounds => {
                                    // Skip uncertain regions
                                    continue;
                                }
                                _ => {} // Code or other proven kinds: keep
                            }
                            // Convert byte positions to UTF-16 code units for LSP compliance
                            let start_utf16 = byte_to_utf16_col(line_text, m.start());
                            let end_utf16 = byte_to_utf16_col(line_text, m.end());

                            // Use InlineValueVariableLookup so the debug client resolves
                            // actual values via DAP rather than showing placeholder text
                            inline_values.push(json!({
                                "range": {
                                    "start": { "line": line_num, "character": start_utf16 as u32 },
                                    "end": { "line": line_num, "character": end_utf16 as u32 }
                                },
                                "variableName": var_text,
                                "caseSensitiveLookup": true
                            }));
                        }
                    }
                }

                return Ok(Some(json!(inline_values)));
            }
        }

        Ok(Some(json!([])))
    }

    /// Handle textDocument/documentColor request
    pub(crate) fn handle_document_color(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        // Gate unadvertised feature
        if !self.advertised_features.lock().document_color {
            return Err(crate::protocol::method_not_advertised());
        }

        let params = params.ok_or_else(|| invalid_params("Missing params"))?;
        let uri = req_uri(&params)?;

        let documents = self.documents_guard();
        let doc = self.get_document(&documents, uri).ok_or_else(|| JsonRpcError {
            code: -32602,
            message: format!("Document not found: {}", uri),
            data: None,
        })?;

        let Some(text) = doc.text_for_user_answers() else {
            return Ok(Some(json!([])));
        };

        // Detect colors in the document text
        let color_infos = super::colors::detect_colors(text);

        // Convert to LSP format
        let lsp_colors: Vec<Value> = color_infos
            .iter()
            .map(|info| {
                json!({
                    "range": {
                        "start": {
                            "line": info.range.start.line,
                            "character": info.range.start.character
                        },
                        "end": {
                            "line": info.range.end.line,
                            "character": info.range.end.character
                        }
                    },
                    "color": {
                        "red": info.color.red,
                        "green": info.color.green,
                        "blue": info.color.blue,
                        "alpha": info.color.alpha
                    }
                })
            })
            .collect();

        Ok(Some(json!(lsp_colors)))
    }

    /// Handle textDocument/colorPresentation request
    pub(crate) fn handle_color_presentation(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        // Gate unadvertised feature
        if !self.advertised_features.lock().document_color {
            return Err(crate::protocol::method_not_advertised());
        }

        let params = params.ok_or_else(|| invalid_params("Missing params"))?;

        // Extract color from params
        let color_obj = params.get("color").ok_or_else(|| invalid_params("Missing color field"))?;

        let red = color_obj
            .get("red")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| invalid_params("Invalid red value"))?;
        let green = color_obj
            .get("green")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| invalid_params("Invalid green value"))?;
        let blue = color_obj
            .get("blue")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| invalid_params("Invalid blue value"))?;
        let alpha = color_obj.get("alpha").and_then(|v| v.as_f64()).unwrap_or(1.0);

        let color = super::colors::Color { red, green, blue, alpha };

        // Generate color presentations
        let presentations = super::colors::color_to_presentations(&color);

        Ok(Some(json!(presentations)))
    }

    /// Handle textDocument/linkedEditingRange request
    pub(crate) fn handle_linked_editing_range(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        // Gate unadvertised feature
        if !self.advertised_features.lock().linked_editing {
            return Err(crate::protocol::method_not_advertised());
        }

        if let Some(params) = params {
            let uri = req_uri(&params)?;
            let (line, character) = req_position(&params)?;

            let documents = self.documents_guard();
            if let Some(doc) = self.get_document(&documents, uri) {
                let Some(text) = doc.text_for_user_answers() else {
                    return Ok(Some(Value::Null));
                };
                let result = crate::linked_editing::handle_linked_editing(text, line, character);
                return Ok(Some(serde_json::to_value(result).map_err(|e| {
                    crate::protocol::internal_error(&format!(
                        "Failed to serialize linked editing ranges: {}",
                        e
                    ))
                })?));
            }
        }

        Ok(Some(Value::Null))
    }

    /// Handle test discovery request
    ///
    /// Slim build: the same empty result as the full build's no-AST fallback.
    #[cfg(not(feature = "legacy-runner"))]
    pub(crate) fn handle_test_discovery(
        &self,
        _params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        Ok(Some(json!([])))
    }

    /// Handle test discovery request
    #[cfg(feature = "legacy-runner")]
    pub(crate) fn handle_test_discovery(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        if let Some(params) = params {
            let uri = req_uri(&params)?;

            tracing::debug!(uri, "Discovering tests");

            let documents = self.documents_guard();
            if let Some(doc) = self.get_document(&documents, uri) {
                let parsed = doc.current_parsed();
                if let Some(ast) = parsed.as_ref().and_then(|p| p.ast()) {
                    let runner = TestRunner::new(doc.text_arc.to_string(), uri.to_string());
                    let tests = runner.discover_tests(ast);

                    // Convert test items to JSON
                    let test_items: Vec<Value> = tests
                        .into_iter()
                        .map(|test| {
                            json!({
                                "id": test.id,
                                "label": test.label,
                                "uri": test.uri,
                                "range": {
                                    "start": {
                                        "line": test.range.start_line,
                                        "character": test.range.start_character
                                    },
                                    "end": {
                                        "line": test.range.end_line,
                                        "character": test.range.end_character
                                    }
                                },
                                "kind": match test.kind {
                                    TestKind::File => "file",
                                    TestKind::Suite => "suite",
                                    TestKind::Test => "test"
                                },
                                "children": test.children.into_iter()
                                    .map(|child| json!({
                                        "id": child.id,
                                        "label": child.label,
                                        "uri": child.uri,
                                        "range": {
                                            "start": {
                                                "line": child.range.start_line,
                                                "character": child.range.start_character
                                            },
                                            "end": {
                                                "line": child.range.end_line,
                                                "character": child.range.end_character
                                            }
                                        },
                                        "kind": match child.kind {
                                            TestKind::File => "file",
                                            TestKind::Suite => "suite",
                                            TestKind::Test => "test"
                                        },
                                        "children": []
                                    }))
                                    .collect::<Vec<_>>()
                            })
                        })
                        .collect();

                    tracing::debug!(count = test_items.len(), "Found test items");

                    return Ok(Some(to_json_array(&test_items)));
                }
            }
        }

        Ok(Some(json!([])))
    }

    /// Report the #16550 builtin-fallback fact for one `perl.runCritic` result.
    ///
    /// Under an explicitly legacy (`external`) critic engine, a result labeled
    /// `analyzerUsed: "builtin"` can only mean the external `perlcritic` binary
    /// was unavailable: a present-but-failing binary now surfaces its own
    /// bounded error instead of degrading silently. The user-facing warning is
    /// deduped per session via the bounded Critic warning family.
    pub(crate) fn note_critic_command_fallback(
        &self,
        result: &Value,
        engine: perl_lsp_rs_core::config::CriticEngine,
    ) {
        if matches!(engine, perl_lsp_rs_core::config::CriticEngine::Legacy)
            && result.get("analyzerUsed").and_then(Value::as_str) == Some("builtin")
        {
            self.notify_critic_external_unavailable();
        }
    }

    /// Run `perl.runCritic` for an open document through
    /// [`NativeCriticService::analyze`] (#6969).
    ///
    /// Returns `None` when the target is not an open document, so the caller
    /// keeps the existing provider (disk) path for unopened files. For an
    /// open document the native run is taken from the pull-diagnostics
    /// composition itself ([`PullDiagnosticsProvider::critic_outcome_for_document`])
    /// over the in-memory text, its current-generation parse snapshot and the
    /// same pull context, so the command and `textDocument/diagnostic` return
    /// the same findings for one buffer generation. A run that is not
    /// publishable, or whose document or accepted policy moved while rules
    /// evaluated, yields an explicit non-success `status` with no violations
    /// rather than stale findings.
    ///
    /// [`PullDiagnosticsProvider::critic_outcome_for_document`]: crate::features::diagnostics::PullDiagnosticsProvider::critic_outcome_for_document
    fn run_critic_for_open_document(
        &self,
        arguments: &[Value],
    ) -> Option<Result<Option<Value>, JsonRpcError>> {
        use crate::features::diagnostics::PullCriticOutcome;

        let raw_target = arguments.first()?.as_str()?;
        // Same argument-length rejection as the provider disk path
        // (`resolve_path_from_args`), applied before any open-document match.
        const MAX_ARG_LENGTH: usize = 4096;
        if raw_target.len() > MAX_ARG_LENGTH {
            let original = format!(
                "Path resolution failed: Argument too long ({} bytes, max {})",
                raw_target.len(),
                MAX_ARG_LENGTH
            );
            return Some(Err(JsonRpcError {
                code: -32603,
                message: format!("Execute command failed: {original}"),
                data: Some(json!({
                    "command": "perl.runCritic",
                    "errorType": "executeCommand",
                    "originalError": original
                })),
            }));
        }

        // Workspace roots, collected the same way `handle_execute_command`
        // collects them for the provider.
        let mut workspace_roots: Vec<PathBuf> = Vec::new();
        if let Some(root_path) = self.root_path.lock().clone() {
            workspace_roots.push(root_path);
        }
        {
            let folders = self.workspace_folders.lock();
            for folder in folders.iter() {
                if let Ok(parsed) = url::Url::parse(&folder.uri)
                    && let Ok(path) = parsed.to_file_path()
                    && !workspace_roots.contains(&path)
                {
                    workspace_roots.push(path);
                }
            }
        }

        // Candidate URIs for open-document matching. Relative targets are
        // normalized against the current directory and each workspace root
        // (the provider canonicalizes relative paths), so dirty buffers
        // addressed by a relative path are found instead of falling through
        // to disk.
        let candidate_uris: Vec<String> = if raw_target.starts_with("file://") {
            vec![raw_target.to_string()]
        } else {
            let raw_path = PathBuf::from(raw_target);
            let bases: Vec<PathBuf> = if raw_path.is_absolute() {
                vec![raw_path]
            } else {
                let mut bases = Vec::new();
                if let Ok(cwd) = std::env::current_dir() {
                    bases.push(cwd.join(&raw_path));
                }
                for root in &workspace_roots {
                    bases.push(root.join(&raw_path));
                }
                bases.push(raw_path);
                bases
            };
            let mut uris = Vec::new();
            for base in bases {
                let resolved = base.canonicalize().unwrap_or(base);
                if let Ok(url) = url::Url::from_file_path(&resolved)
                    && !uris.contains(&url.to_string())
                {
                    uris.push(url.to_string());
                }
            }
            uris
        };
        if candidate_uris.is_empty() {
            return None;
        }

        // Clone the document snapshot under a brief lock; rule evaluation
        // below runs with no document lock held (#9062).
        let (doc_uri, doc) = {
            let documents = self.documents.lock();
            let mut found = None;
            'outer: for candidate_uri in &candidate_uris {
                for key in Self::uri_key_variants(candidate_uri) {
                    if let Some(doc) = documents.get(&key) {
                        found = Some((key, doc.clone()));
                        break 'outer;
                    }
                }
            }
            found?
        };

        // Filesystem-path form for this document, matching the provider disk
        // path's `file` field (canonical path, not a URI), plus the workspace
        // containment check the provider enforces.
        let doc_fs_path: PathBuf = url::Url::parse(&doc_uri)
            .ok()
            .and_then(|url| url.to_file_path().ok())
            .or_else(|| crate::workspace_index::uri_to_fs_path(&doc_uri))?;
        let canonical_doc_path = doc_fs_path.canonicalize().unwrap_or_else(|_| doc_fs_path.clone());
        let display_file = canonical_doc_path.to_string_lossy().into_owned();
        let effective_roots: Vec<PathBuf> = if workspace_roots.is_empty() {
            match std::env::current_dir() {
                Ok(cwd) => vec![cwd],
                Err(_) => Vec::new(),
            }
        } else {
            workspace_roots.clone()
        };
        // Compare with extended-length (`\\?\`) prefixes stripped so an
        // unsaved dirty buffer (whose path cannot canonicalize) inside a
        // workspace root is not spuriously rejected.
        let strip_extended = |path: &Path| -> PathBuf {
            let text = path.to_string_lossy();
            let stripped = text
                .strip_prefix(r"\\?\UNC\")
                .map(|rest| format!(r"\\{rest}"))
                .or_else(|| text.strip_prefix(r"\\?\").map(ToOwned::to_owned));
            stripped.map(PathBuf::from).unwrap_or_else(|| path.to_path_buf())
        };
        let comparable_doc = strip_extended(&canonical_doc_path);
        let inside_workspace = effective_roots.iter().any(|root| {
            let canonical_root = root.canonicalize().unwrap_or_else(|_| root.clone());
            comparable_doc.starts_with(strip_extended(&canonical_root))
                || doc_fs_path.starts_with(root)
        });
        if !inside_workspace {
            let original = format!(
                "Path resolution failed: Path traversal detected: {display_file} is outside workspace boundaries"
            );
            return Some(Err(JsonRpcError {
                code: -32603,
                message: format!("Execute command failed: {original}"),
                data: Some(json!({
                    "command": "perl.runCritic",
                    "errorType": "executeCommand",
                    "originalError": original
                })),
            }));
        }

        let stale_result = |status: &str, reason: &str| {
            Some(Ok(Some(json!({
                "status": status,
                "error": reason,
                "violations": [],
                "violationCount": 0,
                "analyzerUsed": "native"
            }))))
        };

        let Some(parsed) = doc.current_parsed() else {
            return stale_result("stale", "open document has no current-generation parse snapshot");
        };
        if parsed.ast().is_none() {
            // No AST: the disk provider path reports a Syntax::ParseError
            // violation for this case; emit the equivalent here.
            if parsed.parse_errors().is_empty() {
                return stale_result("stale", "open document parse produced no AST");
            }
            let violations: Vec<Value> = parsed
                .parse_errors()
                .iter()
                .map(|error| {
                    json!({
                        "policy": "Syntax::ParseError",
                        "description": format!("Syntax error: {error}"),
                        "explanation": "This code contains a syntax error that prevents parsing. Fix the syntax error before running additional checks.",
                        "severity": 1,
                        "line": 1,
                        "column": 1,
                        "file": display_file
                    })
                })
                .collect();
            let violation_count = violations.len();
            return Some(Ok(Some(json!({
                "status": "success",
                "violations": violations,
                "violationCount": violation_count,
                "analyzerUsed": "native"
            }))));
        }
        // A rejected ranged change leaves last-good text that no longer claims
        // currentness; pull diagnostics refuse it too (#17752).
        if doc.full_sync_required() {
            return stale_result("stale", "open document requires a full resync before analysis");
        }
        let generation = doc.current_generation();
        let document_instance = std::sync::Arc::clone(&doc.generation);
        let document_is_current = || {
            let documents = self.documents.lock();
            documents.get(&doc_uri).is_some_and(|live| {
                std::sync::Arc::ptr_eq(&live.generation, &document_instance)
                    && live.current_generation() == generation
            })
        };

        // One Critic answer per buffer generation (#6969): build the same
        // pull-diagnostics context (owning folder, accepted Critic snapshot and
        // its live currentness authority, include paths, project facts) and
        // take the native run from the pull composition itself, rather than
        // assembling a second subject here.
        let context = match self.pull_diagnostics_orchestrator.build_context(self, &doc_uri) {
            Ok(context) => context,
            Err(error) => return Some(Err(error)),
        };
        let Ok(lsp_uri) = doc_uri.parse::<lsp_types::Uri>() else {
            return stale_result("stale", "open document URI cannot be analyzed");
        };
        let outcome = crate::features::diagnostics::PullDiagnosticsProvider::new()
            .critic_outcome_for_document(&lsp_uri, &doc.text, &context, Some(&doc));

        let findings = match outcome {
            PullCriticOutcome::Current(findings) if document_is_current() => findings,
            PullCriticOutcome::Withheld { cancelled: true } => {
                return stale_result(
                    "cancelled",
                    "native critic run is not publishable for current text",
                );
            }
            PullCriticOutcome::NotEvaluated => {
                return stale_result("stale", "open document parse produced no AST");
            }
            PullCriticOutcome::Current(_) | PullCriticOutcome::Withheld { cancelled: false } => {
                return stale_result(
                    "stale",
                    "native critic run is not publishable for current text",
                );
            }
        };

        // Each row is exactly the one the pull report shows for the finding
        // (code, message, position); severity and explanation stay the
        // finding's native Critic values.
        let violations: Vec<Value> = findings
            .iter()
            .map(|row| {
                let policy = match &row.shown.code {
                    Some(lsp_types::NumberOrString::String(code)) => code.clone(),
                    Some(lsp_types::NumberOrString::Number(code)) => code.to_string(),
                    None => row.finding.public_code().to_string(),
                };
                json!({
                    "policy": policy,
                    "description": row.shown.message,
                    "explanation": row.finding.explanation().unwrap_or_default(),
                    "severity": row.finding.severity() as u8,
                    "line": row.shown.range.start.line as usize + 1,
                    "column": row.shown.range.start.character as usize + 1,
                    "file": display_file
                })
            })
            .collect();

        let violation_count = violations.len();
        Some(Ok(Some(json!({
            "status": "success",
            "violations": violations,
            "violationCount": violation_count,
            "analyzerUsed": "native"
        }))))
    }

    /// Handle execute command request
    pub(crate) fn handle_execute_command(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        use crate::execute_command::ExecuteCommandProvider;

        if let Some(params) = params {
            let command = params
                .get("command")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_params("Missing required parameter: command"))?;

            // LSP ExecuteCommandParams.arguments is optional. Normalize an omitted
            // field to an empty list and reject malformed present values before
            // command-specific validation runs.
            let mut arguments = match params.get("arguments") {
                None => Vec::new(),
                Some(value) => value
                    .as_array()
                    .cloned()
                    .ok_or_else(|| invalid_params("'arguments' must be an array when present"))?,
            };
            if command == "perl.explainProviderDecision" {
                self.attach_provider_decision_trace(&mut arguments);
            }

            tracing::debug!(command, "Executing command");

            // #6969: an open document is analyzed from its in-memory text
            // through the native critic service (the pull-diagnostics
            // entrypoint), never from disk. Unopened targets fall through to
            // the provider path unchanged.
            if command == "perl.runCritic"
                && let Some(result) = self.run_critic_for_open_document(&arguments)
            {
                return result;
            }

            // Use the new execute command provider for new commands
            // Collect workspace roots, deduplicating to avoid redundant security checks
            let mut workspace_roots = Vec::new();

            // Add legacy root path if available
            if let Some(root_path) = self.root_path.lock().clone() {
                workspace_roots.push(root_path);
            }

            // Add workspace folders (deduplicate against already added paths)
            {
                let folders = self.workspace_folders.lock();
                for folder in folders.iter() {
                    if let Ok(parsed) = url::Url::parse(&folder.uri)
                        && let Ok(path) = parsed.to_file_path()
                        && !workspace_roots.contains(&path)
                    {
                        workspace_roots.push(path);
                    }
                }
            }

            // Snapshot the critic config under a short-lived lock (not held across
            // the workspace_config lock below) so `perl.runCritic` (engine Native)
            // reports the same rule set as the editor's on-type native pull
            // diagnostics.
            let (critic_engine, native_profile, native_include, native_exclude, native_severity) = {
                let config = self.config.lock();
                (
                    config.critic_engine,
                    config.native_critic_profile.clone(),
                    config.native_critic_include.clone(),
                    config.native_critic_exclude.clone(),
                    config.perlcritic_severity,
                )
            };
            // The file's own folder may set include paths in its `.perl-lsp.toml`.
            let target_config = arguments
                .first()
                .and_then(Value::as_str)
                .and_then(|target| command_target_uri(command, target))
                .and_then(|uri| self.config_for_doc(&uri));
            let workspace_config =
                target_config.unwrap_or_else(|| self.workspace_config.lock().clone());
            let provider = ExecuteCommandProvider::with_workspace_roots(workspace_roots)
                .with_workspace_config(workspace_config)
                .with_critic_engine(critic_engine)
                .with_native_critic_config(
                    native_profile,
                    native_include,
                    native_exclude,
                    native_severity,
                );

            match command {
                // Keep existing test commands for backward compatibility
                "perl.runTest" => {
                    let test_id = arguments.first().and_then(Value::as_str).ok_or_else(|| {
                        invalid_params("perl.runTest: arguments[0] must be a test ID string; retry with arguments: [\"file:///path/to/test.t::test name\"].")
                    })?;
                    let uri = command_target_uri(command, test_id).unwrap_or_default();
                    return self.run_test(test_id, provider.project_include_dirs_for_uri(&uri));
                }
                "perl.runTestFile" => {
                    let file_uri = arguments.first().and_then(Value::as_str).ok_or_else(|| {
                        invalid_params("perl.runTestFile: arguments[0] must be a file URI string; retry with arguments: [\"file:///path/to/test.t\"].")
                    })?;
                    return self
                        .run_test_file(file_uri, provider.project_include_dirs_for_uri(file_uri));
                }
                "perl.runSubtest" => {
                    // Two argument forms:
                    //   [file, subtest_name] -> run the whole file through the
                    //       runner and focus TAP output on the named subtest
                    //       (we never execute the anonymous block in isolation).
                    //   [subtest_name]       -> legacy echo (no file to run).
                    if arguments.len() >= 2 {
                        match provider.execute_command(command, arguments) {
                            Ok(result) => return Ok(Some(result)),
                            Err(e) => {
                                let error_code = if e.contains("Missing") || e.contains("argument")
                                {
                                    -32602
                                } else {
                                    -32603
                                };
                                return Err(JsonRpcError {
                                    code: error_code,
                                    message: format!("Execute command failed: {}", e),
                                    data: Some(json!({
                                        "command": command,
                                        "errorType": "executeCommand",
                                        "originalError": e
                                    })),
                                });
                            }
                        }
                    }
                    let subtest_name = arguments
                        .first()
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| invalid_params("Missing subtest name argument"))?;
                    return self.run_subtest(subtest_name);
                }
                "perl.workspaceTrustReport" => {
                    return self.workspace_trust_report(arguments.first());
                }
                "perl.agentContext" => {
                    return self.agent_context(arguments.first());
                }
                "perl.previewSafeDelete" => {
                    let request = arguments
                        .first()
                        .cloned()
                        .ok_or_else(|| invalid_params("Missing safe-delete preview argument"))?;
                    return self.safe_delete_symbol_preview(Some(request));
                }
                "perl.safeDeleteSymbol" => {
                    let request = arguments
                        .first()
                        .cloned()
                        .ok_or_else(|| invalid_params("Missing safe-delete symbol argument"))?;
                    return self.safe_delete_symbol_live_pilot(Some(request));
                }
                "perl.previewPackageRename" => {
                    let request = arguments
                        .first()
                        .cloned()
                        .ok_or_else(|| invalid_params("Missing package rename preview argument"))?;
                    return self.package_rename_preview(Some(request));
                }
                "perl.explainMissingModuleLookup" => {
                    let request = arguments
                        .first()
                        .cloned()
                        .ok_or_else(|| invalid_params("Missing missing-module lookup argument"))?;
                    return self.explain_missing_module_lookup(Some(request));
                }
                "perl.debugTest" => {
                    let test_id = arguments
                        .first()
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| invalid_params("Missing test ID argument"))?;
                    return self.debug_test(test_id);
                }
                // Commands handled by ExecuteCommandProvider
                "perl.runTests"
                | "perl.runFile"
                | "perl.runScript"
                | "perl.runTestSub"
                | "perl.runCritic"
                | "perl.goToTest"
                | "perl.goToImplementation"
                | "perl.debugTests"
                | "perl.debugTestFile"
                | "perl.explainProviderDecision" => {
                    match provider.execute_command(command, arguments) {
                        Ok(result) => {
                            if command == "perl.runCritic" {
                                self.note_critic_command_fallback(&result, critic_engine);
                            }
                            return Ok(Some(result));
                        }
                        Err(e) => {
                            // Return proper JSON-RPC error according to LSP 3.17 specification
                            let error_code = if e.contains("Missing") || e.contains("argument") {
                                -32602 // InvalidParams
                            } else if e.contains("Unknown command") {
                                -32601 // MethodNotFound
                            } else if e.contains("Path traversal") || e.contains("security") {
                                -32603 // InternalError (security)
                            } else {
                                -32603 // InternalError (general)
                            };

                            return Err(JsonRpcError {
                                code: error_code,
                                message: format!("Execute command failed: {}", e),
                                data: Some(json!({
                                    "command": command,
                                    "errorType": "executeCommand",
                                    "originalError": e
                                })),
                            });
                        }
                    }
                }
                // Debug file: validate path and launch perl -d
                "perl.debugFile" => {
                    let file_path =
                        arguments.first().and_then(|v| v.as_str()).ok_or_else(|| {
                            invalid_params("Missing file path argument for perl.debugFile")
                        })?;

                    // Validate file extension
                    if !is_perl_source_uri(file_path) {
                        return Err(JsonRpcError {
                            code: -32602,
                            message: "File must have a Perl extension (.pl, .pm, .t, .psgi)"
                                .to_string(),
                            data: Some(json!({"file": file_path})),
                        });
                    }

                    // Security: use the same workspace-rooted path resolution
                    let resolved =
                        provider.resolve_debug_file_path(file_path).map_err(|e| JsonRpcError {
                            code: -32603,
                            message: format!("Path validation failed: {}", e),
                            data: Some(json!({"file": file_path})),
                        })?;

                    // Strip \\?\ extended-length prefix so perl.exe can accept the path.
                    // resolve_debug_file_path calls canonicalize() which on Windows returns
                    // paths with the \\?\ prefix that external programs cannot handle.
                    let ext_resolved =
                        crate::execute_command::normalize_path_for_external_command(&resolved);

                    // Launch perl -d as a detached child process.
                    // PerlOracleEnv enforces a deny-all-ambient policy: PERL5OPT and
                    // local::lib are stripped; PERL5LIB passes through only when the
                    // user has explicitly opted in via `usePerl5lib` config.
                    #[cfg(not(target_arch = "wasm32"))]
                    let mut debug_cmd = {
                        use perl_lsp_rs_core::config::PerlOracleEnv;
                        let debug_cwd = resolved
                            .parent()
                            .map(std::path::Path::to_path_buf)
                            .unwrap_or_else(|| {
                                std::env::current_dir()
                                    .unwrap_or_else(|_| std::path::PathBuf::from("."))
                            });
                        let debug_config = self.workspace_config.lock().clone();
                        debug_command_from_oracle(
                            PerlOracleEnv::for_language_probe(&debug_config, debug_cwd),
                            &resolved,
                        )?
                    };
                    #[cfg(target_arch = "wasm32")]
                    return Err(debug_launch::unresolved_debug_perl_error(&resolved));
                    match debug_cmd
                        .arg("-d")
                        .arg("--")
                        .arg(&ext_resolved)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                    {
                        Ok(child) => {
                            let pid = child.id();
                            tracing::info!(file = %resolved.display(), pid, "Debug session started");
                            return Ok(Some(json!({
                                "status": "started",
                                "pid": pid,
                                "file": resolved.display().to_string()
                            })));
                        }
                        Err(e) => {
                            return Err(JsonRpcError {
                                code: -32603,
                                message: format!(
                                    "Cannot start Perl debugger for '{}': {}. \
                                     Check that 'perl' is on your PATH and that the file exists.",
                                    resolved.display(),
                                    e
                                ),
                                data: Some(json!({"file": resolved.display().to_string()})),
                            });
                        }
                    }
                }
                _ => {
                    return Err(JsonRpcError {
                        code: METHOD_NOT_FOUND,
                        message: format!("Unknown command: {}", command),
                        data: None,
                    });
                }
            }
        }

        // Missing params entirely
        Err(JsonRpcError {
            code: INVALID_PARAMS,
            message: "workspace/executeCommand: missing required parameter 'params'".to_string(),
            data: Some(json!({
                "errorType": "executeCommand",
                "originalError": "workspace/executeCommand: missing required parameter 'params'"
            })),
        })
    }

    /// Count references to a symbol using text-based search
    pub(crate) fn count_references_text_based(
        &self,
        text: &str,
        symbol_name: &str,
        symbol_kind: &str,
    ) -> usize {
        let mut count = 0;

        match symbol_kind {
            "package" => {
                // Count package usage (use statements, new() calls, etc.)
                use regex::Regex;

                // Count "use PackageName" statements
                if let Ok(use_regex) =
                    Regex::new(&format!(r"\buse\s+{}\b", regex::escape(symbol_name)))
                {
                    count += use_regex.find_iter(text).count();
                }

                // Count "PackageName->new()" or "PackageName->method()" calls
                if let Ok(call_regex) = Regex::new(&format!(r"\b{}->", regex::escape(symbol_name)))
                {
                    count += call_regex.find_iter(text).count();
                }

                // Count "bless ... PackageName" statements
                if let Ok(bless_regex) =
                    Regex::new(&format!(r"bless\s+.*?,\s*{}", regex::escape(symbol_name)))
                {
                    count += bless_regex.find_iter(text).count();
                }
            }
            "subroutine" => {
                // Count function calls
                use regex::Regex;

                // Count "function_name(" calls
                if let Ok(call_regex) =
                    Regex::new(&format!(r"\b{}\s*\(", regex::escape(symbol_name)))
                {
                    count += call_regex.find_iter(text).count();
                }

                // Count "&function_name" references
                if let Ok(ref_regex) = Regex::new(&format!(r"&{}\b", regex::escape(symbol_name))) {
                    count += ref_regex.find_iter(text).count();
                }
            }
            _ => {
                // Generic search
                use regex::Regex;
                if let Ok(re) = Regex::new(&format!(r"\b{}\b", regex::escape(symbol_name))) {
                    count += re.find_iter(text).count();
                }
            }
        }

        count
    }

    /// Get workspace roots from initialization
    pub(crate) fn workspace_roots(&self) -> Vec<url::Url> {
        let mut results = Vec::new();

        if let Some(ref path) = *self.root_path.lock()
            && let Ok(url) = url::Url::from_file_path(path)
        {
            results.push(url);
        }

        {
            let folders = self.workspace_folders.lock();
            for folder in folders.iter() {
                if let Ok(parsed) = url::Url::parse(&folder.uri)
                    && !results.contains(&parsed)
                {
                    results.push(parsed);
                }
            }
        }

        results
    }
}

/// The URI of the file a command's first argument names: a URI, a path, or for
/// `perl.runTest` a test ID that starts with the URI.
fn command_target_uri(command: &str, target: &str) -> Option<String> {
    if !target.starts_with("file:") {
        return url::Url::from_file_path(target).ok().map(String::from);
    }
    match target.split_once("::") {
        Some((uri, _)) if command == "perl.runTest" => Some(uri.to_string()),
        _ => Some(target.to_string()),
    }
}

fn filter_workspace_root_from_inline_module_scan_roots(
    workspace_root: &Path,
    include_paths: Vec<PathBuf>,
) -> Vec<PathBuf> {
    include_paths
        .into_iter()
        .filter(|path| {
            // The default workspace `.` root is valid for resolution, but
            // inline import ghost text should not scan the whole project as
            // if every root-level package path were deliberately reachable.
            lexical_path_key(&workspace_root.join(path)) != lexical_path_key(workspace_root)
        })
        .collect()
}

fn lexical_path_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .replace("/./", "/")
        .trim_end_matches("/.")
        .trim_end_matches('/')
        .to_string()
}

#[cfg(test)]
mod tests {
    // Tests are permitted to use `.expect()` on Result/Option per the repo's
    // coding standards (unlike production code, where it is banned).
    #![allow(clippy::expect_used)]

    use super::{filter_workspace_root_from_inline_module_scan_roots, lexical_path_key};
    use crate::LspServer;
    use crate::state::ClientCapabilities;
    use serde_json::json;
    use std::collections::HashSet;
    use std::io::Cursor;
    use std::path::PathBuf;

    /// Build a minimal test server with custom capabilities applied.
    fn make_server_with_caps(caps: ClientCapabilities) -> LspServer {
        let server =
            LspServer::with_io(Box::new(Cursor::new(Vec::<u8>::new())), Box::new(Vec::<u8>::new()));
        *server.client_capabilities.lock() = caps;
        server
    }

    #[test]
    fn code_lens_resolve_invalid_params_name_method_and_shape() {
        let err = LspServer::new()
            .handle_code_lens_resolve(None)
            .expect_err("missing code lens params must be rejected");

        assert_eq!(err.code, crate::protocol::INVALID_PARAMS);
        assert_eq!(err.message, "codeLens/resolve: missing required parameter 'params'");

        let err = LspServer::new()
            .handle_code_lens_resolve(Some(json!({})))
            .expect_err("malformed code lens params must be rejected");

        assert_eq!(err.code, crate::protocol::INVALID_PARAMS);
        assert_eq!(err.message, "codeLens/resolve: parameter 'params' must be a code lens object");
    }

    #[test]
    fn command_target_is_the_file_the_first_argument_names() {
        let uri = "file:///work/t/a.t";
        let target = |command, argument| super::command_target_uri(command, argument);

        assert_eq!(target("perl.runTestFile", uri).as_deref(), Some(uri));
        assert_eq!(target("perl.runTest", "file:///work/t/a.t::test_x").as_deref(), Some(uri));
        assert_eq!(target("perl.runSubtest", "adds an item"), None);
        #[cfg(not(windows))]
        assert_eq!(target("perl.runFile", "/work/t/a.t").as_deref(), Some(uri));
    }

    /// Every command that runs a test finds the modules in the include paths of
    /// the folder the test is in, not in those of the whole session.
    #[cfg(feature = "legacy-runner")]
    #[test]
    fn test_commands_use_the_include_paths_of_the_folder() -> Result<(), Box<dyn std::error::Error>>
    {
        if !crate::execute_command::command_exists("prove") {
            return Ok(());
        }
        let temp_dir = tempfile::tempdir()?;
        let root = temp_dir.path().canonicalize()?.join("my project");
        std::fs::create_dir_all(root.join("inc/My"))?;
        std::fs::create_dir_all(root.join("t"))?;
        std::fs::write(root.join("inc/My/Mod.pm"), "package My::Mod;\nsub answer { 42 }\n1;\n")?;
        let source = "use Test::More;\nuse My::Mod;\n\
            subtest 'answer' => sub { is(My::Mod::answer(), 42) };\ndone_testing;\n";
        std::fs::write(root.join("t/mod.t"), source)?;
        let root_uri = url::Url::from_directory_path(&root).map_err(|()| "root")?.to_string();
        let uri = format!("{root_uri}t/mod.t");

        let server = LspServer::new();
        let mut folder =
            crate::runtime::workspace_folder::WorkspaceFolderState::new(root_uri).with_path(root);
        folder.effective_workspace_config.include_paths = vec!["inc".to_string()];
        server.workspace_folders.lock().push(folder);
        server.test_apply_did_open(&uri, source, 1)?;

        for (command, arguments) in [
            ("perl.runTest", json!([format!("{uri}::test_answer")])),
            ("perl.runTestFile", json!([uri])),
            ("perl.runSubtest", json!([uri, "answer"])),
            ("perl.runTests", json!([uri])),
        ] {
            let result = server
                .handle_execute_command(Some(json!({ "command": command, "arguments": arguments })))
                .map_err(|error| format!("{command}: {}", error.message))?
                .ok_or("no result")?;
            let passed = match result["results"].as_array() {
                Some(tests) => {
                    !tests.is_empty() && tests.iter().all(|test| test["status"] == "passed")
                }
                None => result["success"] == true,
            };
            assert!(passed, "{command} must find My::Mod: {result}");
        }
        Ok(())
    }

    #[test]
    fn execute_command_missing_params_name_method_and_field() {
        let err = LspServer::new()
            .handle_execute_command(None)
            .expect_err("missing execute command params must be rejected");

        assert_eq!(err.code, crate::protocol::INVALID_PARAMS);
        assert_eq!(err.message, "workspace/executeCommand: missing required parameter 'params'");
        assert_eq!(
            err.data,
            Some(json!({
                "errorType": "executeCommand",
                "originalError": "workspace/executeCommand: missing required parameter 'params'"
            }))
        );
    }

    #[test]
    fn lexical_path_key_normalizes_current_dir_components() {
        assert_eq!(
            lexical_path_key(std::path::Path::new("workspace/./lib")),
            lexical_path_key(std::path::Path::new("workspace/lib")),
            "current-directory components should not change lexical path keys"
        );
        assert_ne!(
            lexical_path_key(std::path::Path::new("workspace/./lib")),
            lexical_path_key(std::path::Path::new("workspace/t/lib")),
            "different lexical paths must stay different after current-directory normalization"
        );
    }

    #[test]
    fn inline_module_scan_roots_excludes_workspace_root() {
        let workspace = PathBuf::from("/workspace");
        let lib = workspace.join("lib");
        let local_lib = workspace.join("local").join("lib").join("perl5");
        let external = PathBuf::from("/opt/perl5/lib");

        let filtered = filter_workspace_root_from_inline_module_scan_roots(
            &workspace,
            vec![
                workspace.clone(),
                workspace.join("."),
                lib.clone(),
                local_lib.clone(),
                external.clone(),
            ],
        );

        assert_eq!(
            filtered,
            vec![lib, local_lib, external],
            "inline module scan roots must drop workspace-root wildcards while preserving explicit include roots"
        );
    }

    #[test]
    fn inline_module_scan_roots_preserves_paths_without_context() {
        let server = LspServer::default();
        let include_paths = vec![PathBuf::from("/workspace"), PathBuf::from("/workspace/lib")];

        let filtered = server.inline_module_scan_roots(
            "file:///outside.pl",
            "use My::",
            "use My::".len(),
            include_paths.clone(),
        );

        assert_eq!(
            filtered, include_paths,
            "without a document include context, inline scan roots should remain unchanged"
        );
    }

    #[test]
    fn inline_value_empty_document_returns_empty_array() -> Result<(), Box<dyn std::error::Error>> {
        let server = make_server_with_caps(ClientCapabilities::default());
        let uri = "file:///inline_value_empty_lib.pl";
        server.test_apply_did_open(uri, "", 1)?;

        let result = server.handle_inline_value(Some(json!({
            "textDocument": { "uri": uri },
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 0 }
            },
            "context": {}
        })))?;

        assert_eq!(
            result,
            Some(json!([])),
            "empty documents should return an empty inline value array"
        );
        Ok(())
    }

    /// CRLF line starts must be exact: a `$var` in code after CRLF lines
    /// is returned, while a `$var` inside a string stays suppressed
    /// (#18096). With the old `len() + 1` cursor the string's absolute
    /// range drifted one byte early per CRLF line, so classification
    /// against the region index misclassified both.
    #[test]
    fn inline_value_crlf_document_classifies_code_and_string_vars()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = make_server_with_caps(ClientCapabilities::default());
        let uri = "file:///inline_value_crlf_lib.pl";
        // A multi-line string occupies the first 11 CRLF lines, so the old
        // `len() + 1` cursor placed `$shown`'s absolute range 11 bytes
        // early — uniformly inside the string region — and dropped it.
        let source = concat!(
            "# \u{1F600} comment\r\n",
            "my $s = \"aaa\r\n",
            "bbb\r\nbbb\r\nbbb\r\nbbb\r\nbbb\r\nbbb\r\nbbb\r\nbbb\r\nbbb\r\n",
            "ccc\";\r\n",
            "$shown = 1;\r\n",
            "my $t = \"$hidden\";\r\n",
        );
        server.test_apply_did_open(uri, source, 1)?;

        let result = server.handle_inline_value(Some(json!({
            "textDocument": { "uri": uri },
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 13, "character": 0 }
            },
            "context": {}
        })))?;
        let values = result.ok_or("inline value response missing")?;
        let names: Vec<&str> = values
            .as_array()
            .ok_or("inline values must be an array")?
            .iter()
            .filter_map(|value| value["variableName"].as_str())
            .collect();
        assert!(names.contains(&"$shown"), "code var must be returned: {values}");
        assert!(!names.contains(&"$hidden"), "string var must stay suppressed: {values}");
        Ok(())
    }

    #[test]
    fn is_comment_line_detects_hash_comments() {
        assert!(super::is_comment_line("# my $var = 1;"), "bare comment");
        assert!(super::is_comment_line("  # $var"), "indented comment");
        assert!(super::is_comment_line("#"), "bare hash");
        assert!(!super::is_comment_line("my $var = 1;"), "code is not a comment");
        assert!(
            !super::is_comment_line("print '# not a comment';"),
            "hash inside string is not a comment"
        );
        assert!(!super::is_comment_line(""), "empty line is not a comment");
    }

    #[test]
    fn is_pod_directive_detects_pod_blocks() {
        assert!(super::is_pod_directive("=pod"), "=pod");
        assert!(super::is_pod_directive("=head1 NAME"), "=head1");
        assert!(super::is_pod_directive("=cut"), "=cut");
        assert!(super::is_pod_directive("=over 4"), "=over");
        assert!(!super::is_pod_directive("my $var = 1;"), "code is not POD");
        assert!(!super::is_pod_directive(" # =pod"), "commented POD directive is not POD");
        assert!(!super::is_pod_directive("==pod"), "double equals is not POD");
        assert!(!super::is_pod_directive(""), "empty line is not POD");
    }

    #[test]
    fn update_pod_state_closes_begin_end_and_for_paragraphs() {
        let mut in_pod = false;

        super::update_pod_state("=begin html", &mut in_pod);
        assert!(in_pod, "=begin should open a POD block");
        super::update_pod_state("<p>$html_var</p>", &mut in_pod);
        assert!(in_pod, "non-directive lines stay inside =begin blocks");
        super::update_pod_state("=end html", &mut in_pod);
        assert!(!in_pod, "=end should close a =begin block");

        super::update_pod_state("=for html $for_var", &mut in_pod);
        assert!(!in_pod, "=for is single-paragraph and must not leave POD open");
    }

    #[test]
    fn inline_completion_environment_filters_workspace_root_scan_candidates()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::runtime::workspace_folder::WorkspaceFolderState;
        use perl_lsp_rs_core::providers::inline_completion::InlineCompletionProvider;
        use tempfile::TempDir;
        use url::Url;

        let temp = TempDir::new()?;
        let workspace = temp.path().join("workspace");
        let lib_module = workspace.join("lib").join("My").join("App.pm");
        let root_only_module = workspace.join("My").join("RootOnly.pm");
        std::fs::create_dir_all(lib_module.parent().ok_or("missing lib parent")?)?;
        std::fs::create_dir_all(root_only_module.parent().ok_or("missing root parent")?)?;
        std::fs::write(&lib_module, "package My::App;\n1;\n")?;
        std::fs::write(&root_only_module, "package My::RootOnly;\n1;\n")?;

        let doc_path = workspace.join("script.pl");
        let doc_text = "use lib 'lib';\nuse My::";
        std::fs::write(&doc_path, doc_text)?;

        let workspace_uri =
            Url::from_file_path(&workspace).map_err(|()| "failed workspace URI")?.to_string();
        let doc_uri =
            Url::from_file_path(&doc_path).map_err(|()| "failed document URI")?.to_string();

        let server = LspServer::default();
        let folder = WorkspaceFolderState::new(workspace_uri).with_path(workspace.clone());
        server.workspace_folders.lock().push(folder);
        assert_eq!(
            server.workspace_folders.lock().len(),
            1,
            "test setup should register one workspace folder"
        );

        let provider = InlineCompletionProvider::new();
        let context = provider.prepare_context(doc_text, 1, 8).ok_or("expected inline context")?;
        let environment =
            server.inline_completion_environment_for_context(&doc_uri, doc_text, 1, 8, &context);

        assert!(
            environment.available_modules.contains(&"My::App".to_string()),
            "explicit use lib module should be available; got {:?}",
            environment.available_modules
        );
        assert!(
            !environment.available_modules.contains(&"My::RootOnly".to_string()),
            "workspace-root-only module must not leak through scan roots; got {:?}",
            environment.available_modules
        );
        Ok(())
    }

    #[test]
    fn inline_completion_environment_honors_no_lib_for_default_local_lib()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::runtime::workspace_folder::WorkspaceFolderState;
        use perl_lsp_rs_core::providers::inline_completion::InlineCompletionProvider;
        use tempfile::TempDir;
        use url::Url;

        let temp = TempDir::new()?;
        let workspace = temp.path().join("workspace");
        let local_module =
            workspace.join("local").join("lib").join("perl5").join("Local").join("Thing.pm");
        std::fs::create_dir_all(local_module.parent().ok_or("missing local module parent")?)?;
        std::fs::write(&local_module, "package Local::Thing;\n1;\n")?;

        let doc_path = workspace.join("script.pl");
        let doc_text = "no lib 'local/lib/perl5';\nuse Local::";
        std::fs::write(&doc_path, doc_text)?;

        let workspace_uri =
            Url::from_file_path(&workspace).map_err(|()| "failed workspace URI")?.to_string();
        let doc_uri =
            Url::from_file_path(&doc_path).map_err(|()| "failed document URI")?.to_string();

        let server = LspServer::default();
        let folder = WorkspaceFolderState::new(workspace_uri).with_path(workspace.clone());
        server.workspace_folders.lock().push(folder);
        *server.root_path.lock() = Some(workspace);

        let provider = InlineCompletionProvider::new();
        let context = provider.prepare_context(doc_text, 1, 11).ok_or("expected inline context")?;
        let environment =
            server.inline_completion_environment_for_context(&doc_uri, doc_text, 1, 11, &context);

        assert!(
            !environment.available_modules.contains(&"Local::Thing".to_string()),
            "no lib cancellation must suppress default local/lib/perl5 modules; got {:?}",
            environment.available_modules
        );
        Ok(())
    }

    #[test]
    fn inline_completion_environment_collects_indexed_package_methods()
    -> Result<(), Box<dyn std::error::Error>> {
        use perl_lsp_rs_core::providers::inline_completion::{
            InlineCompletionProvider, InlinePackageMethodFact,
        };
        use url::Url;

        let server = LspServer::default();
        let coordinator = server.coordinator().ok_or("missing workspace index coordinator")?;
        coordinator.index().index_file(
            Url::parse("file:///workspace/lib/My/Service.pm")?,
            "package My::Service;\nsub save { 1 }\nsub search { 1 }\npackage My::Service::Nested;\nsub salvage { 1 }\n1;\n".to_string(),
        )?;
        coordinator.transition_to_ready(1, 1);

        let provider = InlineCompletionProvider::new();
        let doc_text = "My::Service->sa";
        let character = doc_text.encode_utf16().count() as u32;
        let context =
            provider.prepare_context(doc_text, 0, character).ok_or("expected inline context")?;
        let environment = server.inline_completion_environment_for_context(
            "file:///workspace/script.pl",
            doc_text,
            0,
            character,
            &context,
        );

        assert_eq!(
            environment.package_methods,
            vec![
                InlinePackageMethodFact {
                    package: "My::Service".to_string(),
                    name: "save".to_string(),
                },
                InlinePackageMethodFact {
                    package: "My::Service".to_string(),
                    name: "search".to_string(),
                }
            ],
            "only matching source-backed methods from the explicit receiver package should be collected"
        );
        assert!(
            environment.available_modules.is_empty(),
            "receiver contexts should not trigger module scanning"
        );

        let dynamic_text = "my $service = My::Service->new;\n$service->sa";
        let dynamic_character = "$service->sa".encode_utf16().count() as u32;
        let dynamic_context = provider
            .prepare_context(dynamic_text, 1, dynamic_character)
            .ok_or("expected dynamic receiver context")?;
        let dynamic_environment = server.inline_completion_environment_for_context(
            "file:///workspace/script.pl",
            dynamic_text,
            1,
            dynamic_character,
            &dynamic_context,
        );
        assert!(
            dynamic_environment.package_methods.is_empty(),
            "dynamic variable receivers require type inference and must stay quiet"
        );

        Ok(())
    }

    /// When the client declares "label.location" in resolveSupport.properties,
    /// handle_inlay_hint_resolve must include a label part location in the response for
    /// a parameter hint (kind=2) that has no function data to resolve.
    ///
    /// In this test the hint has no `data.functionName` so `resolve_hint_label_location`
    /// returns None — but the important thing is that the code path is entered
    /// (i.e. no label part location is injected when there is nothing to look up, and
    /// no panic occurs).
    #[test]
    fn inlay_hint_resolve_label_location_requires_client_capability() {
        // Hint without client capability: a label part location must NOT be added
        let server_no_cap = make_server_with_caps(ClientCapabilities {
            inlay_hint_resolve_support: None,
            ..ClientCapabilities::default()
        });
        let hint = json!({
            "label": "$self:",
            "kind": 2,
            "position": { "line": 0, "character": 0 },
            "data": { "uri": "file:///fake.pl" }
        });
        let result = server_no_cap
            .handle_inlay_hint_resolve(Some(hint.clone()))
            .expect("resolve must not error");
        let resolved = result.expect("must return Some");
        assert!(
            resolved.get("labelDetails").is_none(),
            "legacy labelDetails must be absent when client did not declare resolve support"
        );

        // Hint with client capability for a different property: a label part location must NOT be added
        let mut other_props = HashSet::new();
        other_props.insert("tooltip".to_string());
        let server_other_prop = make_server_with_caps(ClientCapabilities {
            inlay_hint_resolve_support: Some(other_props),
            ..ClientCapabilities::default()
        });
        let result2 = server_other_prop
            .handle_inlay_hint_resolve(Some(hint.clone()))
            .expect("resolve must not error");
        let resolved2 = result2.expect("must return Some");
        assert!(
            resolved2.get("labelDetails").is_none(),
            "legacy labelDetails must be absent when client only declared 'tooltip' resolve support"
        );

        // Hint with client capability declaring "label.location": the resolver attempts
        // label location lookup.  With no open document the lookup returns None so
        // The label part location is still absent — but no panic or error must occur.
        let mut location_props = HashSet::new();
        location_props.insert("label.location".to_string());
        let server_with_cap = make_server_with_caps(ClientCapabilities {
            inlay_hint_resolve_support: Some(location_props),
            ..ClientCapabilities::default()
        });
        let result3 = server_with_cap
            .handle_inlay_hint_resolve(Some(hint))
            .expect("resolve must not error when client declares label.location");
        let resolved3 = result3.expect("must return Some");
        // Document is not open so resolve_hint_label_location returns None — no label location
        assert!(
            resolved3.get("labelDetails").is_none(),
            "legacy labelDetails must be absent when document is not open (no sub found)"
        );
        // Tooltip must still be filled in regardless of label.location capability
        assert!(
            resolved3.get("tooltip").is_some(),
            "tooltip must be resolved regardless of label.location capability"
        );
    }

    /// Verify that the initialize handler parses resolveSupport.properties correctly.
    #[test]
    fn initialize_parses_inlay_hint_resolve_support_properties() {
        let server =
            LspServer::with_io(Box::new(Cursor::new(Vec::<u8>::new())), Box::new(Vec::<u8>::new()));

        let params = json!({
            "capabilities": {
                "textDocument": {
                    "inlayHint": {
                        "resolveSupport": {
                            "properties": ["label.location", "tooltip"]
                        }
                    }
                }
            }
        });

        server.handle_initialize(Some(params)).expect("initialize must not error");

        let caps = server.client_capabilities.lock();
        let props = caps
            .inlay_hint_resolve_support
            .as_ref()
            .expect("inlay_hint_resolve_support must be Some after initialize with resolveSupport");
        assert!(props.contains("label.location"), "must contain 'label.location'");
        assert!(props.contains("tooltip"), "must contain 'tooltip'");
    }

    /// When the client sends no resolveSupport entry, inlay_hint_resolve_support is None.
    #[test]
    fn initialize_no_resolve_support_leaves_field_none() {
        let server =
            LspServer::with_io(Box::new(Cursor::new(Vec::<u8>::new())), Box::new(Vec::<u8>::new()));

        let params = json!({
            "capabilities": {
                "textDocument": {
                    "inlayHint": {}
                }
            }
        });

        server.handle_initialize(Some(params)).expect("initialize must not error");

        let caps = server.client_capabilities.lock();
        assert!(
            caps.inlay_hint_resolve_support.is_none(),
            "inlay_hint_resolve_support must remain None when client sends no resolveSupport"
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn debug_command_from_oracle_rejects_missing_oracle() -> Result<(), Box<dyn std::error::Error>>
    {
        let resolved = std::path::PathBuf::from("script.pl");
        let err = super::debug_command_from_oracle(None, &resolved).err().ok_or_else(|| {
            std::io::Error::other("expected missing Perl oracle to reject debug launch")
        })?;

        assert_eq!(err.code, -32603);
        assert!(
            err.message.contains("refusing ambient fallback"),
            "debugFile should fail closed instead of falling back to ambient perl: {}",
            err.message
        );
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn code_lens_skips_workspace_index_tier_when_open_document_index_is_stale()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let source_uri = "file:///workspace/stale_code_lens_source.pl";
        let caller_uri = "file:///workspace/stale_code_lens_caller.pl";
        let source_text = "package StaleCount::Source;\nsub count_me { return 1; }\n1;\n";
        let caller_v1 = "package StaleCount::Caller;\nsub a { count_me(); count_me(); }\n1;\n";
        let caller_v2 =
            "package StaleCount::Caller;\nsub a { count_me(); count_me(); count_me(); }\n1;\n";

        server.test_apply_did_open(source_uri, source_text, 1)?;
        server.test_apply_did_open(caller_uri, caller_v1, 1)?;
        server
            .test_index_file_in_building_state(source_uri, source_text)
            .map_err(std::io::Error::other)?;
        server
            .test_index_file_in_building_state(caller_uri, caller_v1)
            .map_err(std::io::Error::other)?;
        server.test_simulate_indexing_complete();

        let fresh_title = resolve_code_lens_reference_title(&server, source_uri, "count_me")?;
        assert_eq!(
            fresh_title, "2 references",
            "fresh workspace index should supply tier-1 count_usages before the edit: {fresh_title}"
        );

        server
            .test_replace_document_without_index(caller_uri, caller_v2, 2)
            .map_err(std::io::Error::other)?;

        assert!(
            server.workspace_index_stale_for_any_open_document(),
            "test setup must leave the workspace index stale relative to open documents"
        );

        let stale_title = resolve_code_lens_reference_title(&server, source_uri, "count_me")?;
        assert_ne!(
            stale_title, "2 references",
            "stale workspace index must not supply tier-1 count_usages; got stale index count: \
             {stale_title}"
        );

        Ok(())
    }

    #[cfg(feature = "workspace")]
    fn resolve_code_lens_reference_title(
        server: &LspServer,
        uri: &str,
        symbol_name: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let lenses = server
            .handle_code_lens(Some(json!({
                "textDocument": { "uri": uri }
            })))?
            .ok_or("expected code lens response")?;
        let lenses = lenses.as_array().ok_or("expected code lens array")?;
        let lens = lenses
            .iter()
            .find(|lens| {
                lens.get("data").and_then(|d| d.get("name")).and_then(|n| n.as_str())
                    == Some(symbol_name)
            })
            .ok_or_else(|| format!("expected {symbol_name} code lens"))?;

        let resolved = if lens.get("command").is_some() {
            lens.clone()
        } else {
            server
                .handle_code_lens_resolve(Some(lens.clone()))?
                .ok_or("expected resolved code lens")?
        };

        resolved
            .get("command")
            .and_then(|c| c.get("title"))
            .and_then(|t| t.as_str())
            .map(str::to_string)
            .ok_or_else(|| "expected resolved command title".into())
    }
}
