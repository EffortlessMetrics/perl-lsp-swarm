//! Hover and signature help handlers
//!
//! Provides hover information and function signature help for Perl code.

use super::super::{
    GLOBAL_CANCELLATION_REGISTRY, JsonRpcError, JsonRpcId, LspServer, Node, NodeKind, Path,
    PerlLspCancellationToken, PodCacheEntry, REQUEST_CANCELLED, Value, byte_to_line_col, json,
};
use crate::cancellation::RequestCleanupGuard;
use crate::documentation_targets::PerlDocumentationTarget;
use crate::protocol::{req_position, req_uri};
#[cfg(feature = "workspace")]
use crate::runtime::readiness::IndexReadinessPolicy;
use crate::state::ParsedSnapshot;
use crate::util::escape_markdown_text;
use perl_parser_core::syntax::source_context::{
    RangeClassification, SourceRegionIndex, SourceRegionKind,
};
use std::sync::Arc;
mod closed_file_hover;
mod hover_cards;
mod hover_extracted;
#[cfg(test)]
mod hover_tests;
mod live_compiler_hover;
mod qualified_token;
mod regex_hover;
mod signature_help;

use hover_extracted::HoverExtracted;
#[cfg(feature = "workspace")]
use qualified_token::indexed_member_matches_qualified_callable;
use qualified_token::{QualifiedHoverKind, classify_qualified_hover_token};

/// How a computed hover answer may be published.
///
/// The open-document publication gates on the captured document generation so
/// a Full-sync invalidation that lands while the provider is off-lock cannot
/// present superseded source as current. The disk-snapshot publication
/// (#16647) has no open generation to gate on: the answer was computed from a
/// file that was not open, and is published only if it is still not open — a
/// `didOpen` racing the request supersedes disk text and fails closed to null.
#[derive(Debug, Clone, Copy)]
// The disk-snapshot arm only exists when the workspace index does; without the
// workspace feature every hover still flows through the open-document arm.
#[cfg_attr(not(feature = "workspace"), allow(dead_code))]
enum HoverPublication {
    /// Open document: publish only while this generation is still current.
    OpenGeneration(u32),
    /// Disk-index snapshot of a not-open workspace file (#16647).
    DiskSnapshot { index_matches_disk: bool },
}

impl HoverPublication {
    fn workspace_facts_are_current(self) -> bool {
        match self {
            Self::OpenGeneration(_) => true,
            Self::DiskSnapshot { index_matches_disk } => index_matches_disk,
        }
    }
}

thread_local! {
    /// Trace-only source-region kind for the hover request running on *this*
    /// thread (#5003 PR1).
    ///
    /// A read request runs start to finish inside one `spawn_blocking` closure
    /// (`scheduler::run_handler`), and `dispatch::routing::route_cancellable`
    /// records the dispatcher receipt on that same thread, synchronously, before
    /// returning. A thread-local slot is therefore request-scoped.
    ///
    /// The previous design — a single `Arc<Mutex<Option<String>>>` on the
    /// singleton `LspServer` — was not: the read dispatcher runs up to
    /// `scheduler::READ_WORKERS` handlers concurrently, so a second hover could
    /// overwrite or clear the first hover's value before the first read it back,
    /// making the recorded trace non-deterministic by construction.
    static HOVER_TRACE_SOURCE_REGION_KIND: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Record the trace-only source-region kind for the hover on this thread.
pub(crate) fn set_hover_trace_source_region_kind(kind: Option<String>) {
    HOVER_TRACE_SOURCE_REGION_KIND.with(|slot| *slot.borrow_mut() = kind);
}

/// Take this thread's hover source-region kind, clearing the slot.
///
/// Clearing on read keeps a value from leaking into a later request scheduled
/// onto the same worker thread that never sets the slot itself.
pub(crate) fn take_hover_trace_source_region_kind() -> Option<String> {
    HOVER_TRACE_SOURCE_REGION_KIND.with(|slot| slot.borrow_mut().take())
}

/// Strip markdown link syntax `[text](url)` → `text` without pulling in a
/// regex dependency. Handles simple inline links only (#1724).
fn regex_lite_strip_links(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' {
            // Find closing ]
            if let Some(close_bracket) = chars[i + 1..].iter().position(|&c| c == ']') {
                let text_end = i + 1 + close_bracket;
                // Check if followed by (
                if text_end + 1 < chars.len() && chars[text_end + 1] == '(' {
                    // Extract the link text
                    let link_text: String = chars[i + 1..text_end].iter().collect();
                    // Skip to the closing )
                    if let Some(close_paren) = chars[text_end + 2..].iter().position(|&c| c == ')')
                    {
                        result.push_str(&link_text);
                        i = text_end + 2 + close_paren + 1;
                        continue;
                    }
                }
            }
        }
        result.push(chars[i]);
        i += 1;
    }
    result
}

impl LspServer {
    /// Handle textDocument/hover request for symbol information display
    ///
    /// Provides rich hover information for Perl symbols including type information,
    /// documentation, and declaration context. Integrates with semantic analysis
    /// to show inferred types and cross-references.
    ///
    /// # LSP Protocol
    ///
    /// Request: `textDocument/hover`
    /// Response: `Hover | null`
    ///
    /// # Arguments
    ///
    /// * `params` - JSON-RPC parameters containing document URI and position
    ///
    /// # Returns
    ///
    /// Hover information with markdown content or null if no information available
    #[tracing::instrument(skip(self, params), name = "textDocument/hover")]
    pub(crate) fn handle_hover(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        // Range injection happens inside handle_hover_core using the same
        // locked snapshot, eliminating the TOCTOU race. (#5085)
        let result = self.handle_hover_core(params)?;

        // If the client does not support markdown, convert MarkupContent to
        // plaintext (#1724). This is a single post-processing pass rather than
        // threading the capability through all 22 hover construction sites.
        if !self.client_capabilities.lock().markdown_support {
            Ok(result.map(Self::convert_hover_to_plaintext))
        } else {
            Ok(result)
        }
    }

    /// Convert a hover response's MarkupContent from markdown to plaintext
    /// when the client does not advertise markdown support (#1724).
    fn convert_hover_to_plaintext(mut value: Value) -> Value {
        if let Some(obj) = value.as_object_mut()
            && let Some(content) = obj.get_mut("contents")
            && let Some(content_obj) = content.as_object_mut()
            && content_obj.get("kind").and_then(|k| k.as_str()) == Some("markdown")
            && let Some(msg) = content_obj.get("value").and_then(|v| v.as_str())
        {
            let plain = Self::markdown_to_plaintext(msg);
            content_obj["kind"] = Value::String("plaintext".to_string());
            content_obj["value"] = Value::String(plain);
        }
        value
    }

    /// Decode escapes written by `escape_table_token`: `\\` -> `\`,
    /// `\|` -> `|`, a lone `\` (or `\` before any other char) is kept.
    fn decode_regex_table_escapes(line: &str) -> String {
        let mut out = String::with_capacity(line.len());
        let mut chars = line.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.clone().next() {
                    Some('\\') => {
                        chars.next();
                        out.push('\\');
                    }
                    Some('|') => {
                        chars.next();
                        out.push('|');
                    }
                    _ => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        out
    }

    /// Minimal markdown-to-plaintext conversion for clients without markdown
    /// support. Strips common markdown formatting while preserving readability.
    fn markdown_to_plaintext(md: &str) -> String {
        let mut in_regex_card = false;
        let mut seen_table_row = false;
        md.lines()
            .map(|line| {
                if line.trim() == "**Regex Pattern**" {
                    in_regex_card = true;
                    seen_table_row = false;
                }
                let is_table_row = line.trim_start().starts_with('|');
                let decode_row = in_regex_card && is_table_row;
                if is_table_row {
                    seen_table_row = true;
                } else if in_regex_card && seen_table_row && !line.trim().is_empty() {
                    in_regex_card = false;
                }
                // Strip markdown headers (# ... ######)
                let line = line.trim_start_matches('#').trim_start();
                // Strip bold/italic markers
                let line = line.replace("**", "").replace("__", "");
                let line = line.replace(['*', '_'], "");
                // Strip inline code backticks
                let line = line.replace('`', "");
                // Undo table escapes only inside the Regex Pattern card;
                // unrelated content keeps its genuine backslashes.
                let line = if decode_row { Self::decode_regex_table_escapes(&line) } else { line };
                // Strip link syntax: [text](url) -> text
                regex_lite_strip_links(&line)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn handle_hover_core(&self, params: Option<Value>) -> Result<Option<Value>, JsonRpcError> {
        if let Some(params) = params {
            let uri = req_uri(&params)?;
            let (line, character) = req_position(&params)?;

            // Reject stale requests
            let req_version =
                params["textDocument"]["version"].as_i64().and_then(|n| i32::try_from(n).ok());
            self.ensure_latest(uri, req_version)?;

            // Phase 1: grab owned parse state (offset, snapshot, text) under a
            // brief documents-map lock, then drop the guard *before* doing any
            // analysis (#3396 off-lock provider consumption). `current_parsed()`
            // (from #3579) returns an owned `Arc<ParsedSnapshot>`, so the
            // analysis below can run entirely after the guard is released.
            let timing_on = crate::runtime::timing::is_enabled();
            let t_lock_start = std::time::Instant::now();
            let locked = {
                let documents = self.documents_guard();
                self.get_document(&documents, uri).map(|doc| {
                    let offset = self.pos16_to_offset(doc, line, character);

                    // Compute the token range for the `range` field from the
                    // SAME locked snapshot as the hover content — eliminates
                    // the TOCTOU race of a separate range computation. (#5085)
                    let (tb_start, tb_end) = Self::token_byte_bounds_of(&doc.text, offset);
                    let hover_range = if tb_end > tb_start && tb_end <= doc.text.len() {
                        let (sl, sc) = self.offset_to_pos16(doc, tb_start);
                        let (el, ec) = self.offset_to_pos16(doc, tb_end);
                        Some(json!({
                            "start": { "line": sl, "character": sc },
                            "end": { "line": el, "character": ec }
                        }))
                    } else {
                        None
                    };

                    (
                        offset,
                        doc.current_parsed(),
                        doc.text_arc.to_string(),
                        hover_range,
                        doc.full_sync_required(),
                        doc.current_generation(),
                    )
                })
            };
            // documents guard dropped here
            if timing_on {
                crate::runtime::timing::emit(crate::runtime::timing::TimingSpan::labeled(
                    "provider.hover.lock_hold",
                    crate::runtime::timing::elapsed_ms(t_lock_start),
                    crate::runtime::timing::uri_tail(uri),
                ));
            }

            let t_analyze_start = std::time::Instant::now();
            let (extracted, live_compiler_context, hover_range, publication) = match locked {
                Some((_, _, _, _, true, _)) => {
                    if timing_on {
                        crate::runtime::timing::emit(crate::runtime::timing::TimingSpan::labeled(
                            "provider.hover.analyze",
                            crate::runtime::timing::elapsed_ms(t_analyze_start),
                            crate::runtime::timing::uri_tail(uri),
                        ));
                    }
                    // Full-sync-required: the predecessor text is evidence only
                    // and must not answer the user.
                    return Ok(Some(json!(null)));
                }
                // Not open (#16647): the open-documents gate was the only
                // reason hover declined for a file the disk index already
                // holds while references, definition, and workspace/symbol
                // answered from it. Fall back to that indexed file; URIs the
                // index does not hold still fail closed to null.
                None => match self.closed_file_hover_parts(uri, line, character) {
                    Some(parts) => (
                        parts.extracted,
                        parts.live_compiler_context,
                        parts.hover_range,
                        HoverPublication::DiskSnapshot {
                            index_matches_disk: parts.index_matches_disk,
                        },
                    ),
                    None => {
                        if timing_on {
                            crate::runtime::timing::emit(
                                crate::runtime::timing::TimingSpan::labeled(
                                    "provider.hover.analyze",
                                    crate::runtime::timing::elapsed_ms(t_analyze_start),
                                    crate::runtime::timing::uri_tail(uri),
                                ),
                            );
                        }
                        return Ok(Some(json!(null)));
                    }
                },
                Some((offset, parsed, text, range, false, generation)) => {
                    // Generation-bound source-region evidence (#5003). Beyond the
                    // dispatcher trace, it now routes the generic fallback paths:
                    // semantic/index lookups and the token/builtin fallback only
                    // fire in proven code (#4967).
                    let source_region =
                        parsed.as_ref().map(|snapshot| snapshot.source_region_index());
                    let source_region_kind = source_region
                        .as_ref()
                        .map(|index| index.kind_at_offset(offset).as_str().to_string());
                    set_hover_trace_source_region_kind(source_region_kind.clone());
                    let live_compiler_context = Self::live_hover_compiler_context(
                        uri,
                        &text,
                        offset,
                        source_region_kind,
                        source_region.as_deref(),
                    );
                    if let Some(ast) = parsed.as_ref().and_then(|p| p.ast()) {
                        // Canonical Dancer2 hover (#8928): one selected
                        // authority. Under exact activation the canonical
                        // route/hook/keyword projection answers before the
                        // generic hover paths; without activation the
                        // generic paths run unchanged.
                        if let Some(snapshot) = parsed.as_ref()
                            && let Some((context, package)) = self.dancer2_package_at(
                                uri,
                                &text,
                                snapshot.content_hash(),
                                ast,
                                offset,
                            )
                            && let Some(projection) =
                                perl_lsp_rs_core::providers::dancer2::hover_projection_at(
                                    &context.activations,
                                    &context.facts,
                                    ast,
                                    &package,
                                    offset,
                                )
                        {
                            let content = match &projection {
                                perl_lsp_rs_core::providers::dancer2::RouteHoverProjection::Route {
                                    content,
                                    ..
                                }
                                | perl_lsp_rs_core::providers::dancer2::RouteHoverProjection::Keyword {
                                    content,
                                }
                                | perl_lsp_rs_core::providers::dancer2::RouteHoverProjection::Hook {
                                    content,
                                    ..
                                } => content.clone(),
                                _ => "Dancer2 framework projection".to_string(),
                            };
                            let value = serde_json::json!({
                                "contents": {
                                    "kind": "markdown",
                                    "value": content,
                                }
                            });
                            return Ok(Some(self.publish_user_answer_value(
                                uri,
                                generation,
                                Self::inject_hover_range_opt(value, &range).unwrap_or(json!(null)),
                                json!(null),
                            )));
                        }
                        // Check for `use Module` at this offset first
                        let extracted = if let Some(module_name) =
                            Self::find_use_module_at_offset(ast, offset)
                        {
                            // If the module is a known pragma, return pragma docs immediately
                            // without doing module file resolution.
                            if let Some(pragma_hover) = Self::build_pragma_hover(&module_name) {
                                HoverExtracted::Complete(pragma_hover)
                            } else {
                                HoverExtracted::UseModule(
                                    module_name,
                                    text.clone(),
                                    uri.to_string(),
                                    offset,
                                )
                            }
                        } else if let Some(module_name) =
                            Self::find_require_module_at_offset(&text, offset)
                        {
                            HoverExtracted::UseModule(
                                module_name,
                                text.clone(),
                                uri.to_string(),
                                offset,
                            )
                        } else if let Some(module_name) =
                            Self::find_with_module_at_offset(ast, offset)
                        {
                            // Check for `with 'Role'` / `extends 'Parent'` at this offset
                            HoverExtracted::UseModule(
                                module_name,
                                text.clone(),
                                uri.to_string(),
                                offset,
                            )
                        } else {
                            self.extract_symbol_hover(uri, ast, &text, offset, &parsed, true)
                        };
                        (
                            extracted,
                            live_compiler_context,
                            range,
                            HoverPublication::OpenGeneration(generation),
                        )
                    } else {
                        (
                            Self::extract_token_hover(uri, &text, offset, source_region.as_deref()),
                            live_compiler_context,
                            range,
                            HoverPublication::OpenGeneration(generation),
                        )
                    }
                }
            };
            if timing_on {
                crate::runtime::timing::emit(crate::runtime::timing::TimingSpan::labeled(
                    "provider.hover.analyze",
                    crate::runtime::timing::elapsed_ms(t_analyze_start),
                    crate::runtime::timing::uri_tail(uri),
                ));
            }

            // Phase 2: Resolve module or return pre-built hover
            match extracted {
                HoverExtracted::Complete(value) => {
                    if let Some(compiler_hover) =
                        self.try_live_compiler_hover(Some(&value), live_compiler_context.as_ref())
                    {
                        return self.publish_hover_answer(
                            uri,
                            publication,
                            Self::inject_hover_range_opt(compiler_hover, &hover_range),
                        );
                    }
                    return self.publish_hover_answer(
                        uri,
                        publication,
                        Self::inject_hover_range_opt(value, &hover_range),
                    );
                }
                HoverExtracted::UseModule(module_name, doc_text, doc_uri, doc_offset) => {
                    let hv = self.build_module_hover(
                        &module_name,
                        &doc_text,
                        &doc_uri,
                        Some(doc_offset),
                    );
                    return self.publish_hover_answer(
                        uri,
                        publication,
                        Self::inject_hover_range_opt(hv, &hover_range),
                    );
                }
                HoverExtracted::PossiblePackage(pkg_name, doc_text, doc_uri, doc_offset) => {
                    let hv =
                        self.build_module_hover(&pkg_name, &doc_text, &doc_uri, Some(doc_offset));
                    return self.publish_hover_answer(
                        uri,
                        publication,
                        Self::inject_hover_range_opt(hv, &hover_range),
                    );
                }
                HoverExtracted::QualifiedCallable(package, name, qualified) => {
                    #[cfg(feature = "workspace")]
                    {
                        // Cross-file callable lookup must fail closed when any
                        // open document is newer than the index, matching
                        // navigation. Caller-only freshness would present a
                        // stale defining-file symbol as current.
                        if publication.workspace_facts_are_current()
                            && !self.workspace_index_stale_for_any_open_document()
                        {
                            let _ = self.check_index_readiness(IndexReadinessPolicy::WaitBriefly);
                            if let Some(hover_value) =
                                self.build_qualified_callable_hover(&package, &name)
                            {
                                if let Some(compiler_hover) = self.try_live_compiler_hover(
                                    Some(&hover_value),
                                    live_compiler_context.as_ref(),
                                ) {
                                    return self.publish_hover_answer(
                                        uri,
                                        publication,
                                        Self::inject_hover_range_opt(compiler_hover, &hover_range),
                                    );
                                }
                                return self.publish_hover_answer(
                                    uri,
                                    publication,
                                    Self::inject_hover_range_opt(hover_value, &hover_range),
                                );
                            }
                        }
                    }
                    #[cfg(not(feature = "workspace"))]
                    {
                        let _ = (&package, &name);
                    }
                    // Index miss, stale snapshot, or no workspace feature: do not
                    // invent a proven sub and do not reuse the missing-module card.
                    let generic = hover_cards::unresolved_qualified_token_hover(&qualified);
                    if let Some(compiler_hover) =
                        self.try_live_compiler_hover(Some(&generic), live_compiler_context.as_ref())
                    {
                        return self.publish_hover_answer(
                            uri,
                            publication,
                            Self::inject_hover_range_opt(compiler_hover, &hover_range),
                        );
                    }
                    return self.publish_hover_answer(
                        uri,
                        publication,
                        Self::inject_hover_range_opt(generic, &hover_range),
                    );
                }
                #[cfg(feature = "workspace")]
                HoverExtracted::InheritedMethod(
                    receiver_pkg,
                    method_name,
                    doc_uri,
                    dynamic_fallback,
                ) => {
                    if publication.workspace_facts_are_current()
                        && !self.workspace_index_stale_for_document(&doc_uri)
                    {
                        let _ = self.check_index_readiness(IndexReadinessPolicy::WaitBriefly);
                        if let Some(hover_value) =
                            self.build_inherited_method_hover(&receiver_pkg, &method_name, &doc_uri)
                        {
                            return self.publish_hover_answer(
                                uri,
                                publication,
                                Self::inject_hover_range_opt(hover_value, &hover_range),
                            );
                        }
                    }
                    // The workspace lookup found nothing (or the index is stale).
                    // Fall back to the carried card: the same-file
                    // dynamic-boundary card, or the token card for a receiver
                    // typed only through its binding.
                    //
                    // This card reaches here from a path that previously returned
                    // `Complete`, so it must still be offered to the live-compiler
                    // cutover exactly as that arm does. Otherwise routing AUTOLOAD
                    // through phase 2 would silently disable compiler-backed
                    // provenance for the one case most likely to carry it.
                    if let Some(hover_value) = dynamic_fallback {
                        if let Some(compiler_hover) = self.try_live_compiler_hover(
                            Some(&hover_value),
                            live_compiler_context.as_ref(),
                        ) {
                            return self.publish_hover_answer(
                                uri,
                                publication,
                                Self::inject_hover_range_opt(compiler_hover, &hover_range),
                            );
                        }
                        return self.publish_hover_answer(
                            uri,
                            publication,
                            Self::inject_hover_range_opt(hover_value, &hover_range),
                        );
                    }
                }
                #[cfg(not(feature = "workspace"))]
                HoverExtracted::InheritedMethod(..) => {}
                HoverExtracted::None => {
                    if let Some(compiler_hover) =
                        self.try_live_compiler_hover(None, live_compiler_context.as_ref())
                    {
                        return self.publish_hover_answer(
                            uri,
                            publication,
                            Self::inject_hover_range_opt(compiler_hover, &hover_range),
                        );
                    }
                }
            }
            self.publish_hover_answer(uri, publication, Some(json!(null)))
        } else {
            Ok(Some(json!(null)))
        }
    }

    fn publish_hover_answer(
        &self,
        uri: &str,
        publication: HoverPublication,
        value: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        let value = match publication {
            HoverPublication::OpenGeneration(generation) => self.publish_user_answer_value(
                uri,
                generation,
                value.unwrap_or(json!(null)),
                json!(null),
            ),
            HoverPublication::DiskSnapshot { .. } => {
                if self.document_generation(uri).is_some() {
                    // The file was opened while the disk answer was being
                    // computed; the open buffer supersedes disk text, so fail
                    // closed instead of answering over a live document (#16647).
                    json!(null)
                } else {
                    value.unwrap_or(json!(null))
                }
            }
        };
        Ok(Some(value))
    }

    fn inject_hover_range_opt(mut value: Value, range: &Option<Value>) -> Option<Value> {
        if let Some(range_val) = range
            && value.is_object()
            && value.get("contents").is_some()
            && value.get("range").is_none()
        // don't overwrite an existing range
            && let Some(obj) = value.as_object_mut()
        {
            obj.insert("range".to_string(), range_val.clone());
        }
        Some(value)
    }

    /// Extract hover information from semantic analysis (called off-lock, after
    /// the documents-map guard has already been dropped).
    ///
    /// Reads `parsed.semantic_analyzer()` / `parsed.type_environment()` so repeated
    /// hovers on the same generation share a single lazily-built `SemanticAnalyzer`
    /// / `TypeInferenceEngine` (via `ParsedSnapshot`'s `OnceLock` cells) rather than
    /// re-traversing the AST per request. Both cells are generation-owned: they are
    /// derived from `parsed`'s own AST and source, so a superseded snapshot's cells
    /// are never observed here (see #3765/#3760).
    fn extract_symbol_hover(
        &self,
        uri: &str,
        ast: &Node,
        text: &str,
        offset: usize,
        parsed: &Option<Arc<ParsedSnapshot>>,
        allow_workspace_facts: bool,
    ) -> HoverExtracted {
        let source_region = parsed.as_ref().map(|snapshot| snapshot.source_region_index());
        let source_region = source_region.as_deref();

        // XS API names are claimed by raw token scan, so the claim is only
        // allowed in proven code (#4967).
        if Self::token_fallback_is_proven_code(source_region, text, offset)
            && let Some(xs_hover) = Self::extract_xs_api_hover(uri, text, offset)
        {
            return HoverExtracted::Complete(xs_hover);
        }

        // Phase block hover: BEGIN/END/INIT/CHECK/UNITCHECK get phase-specific timing
        // semantics.  Check BEFORE find_definition because the semantic analyzer
        // classifies phase block names as Subroutine symbols, which would otherwise
        // produce the misleading "**Subroutine** `sub BEGIN`" card.
        if let Some(phase_name) = Self::find_phase_block_at_offset(ast, offset)
            && let Some(phase_hover) = hover_cards::phase_block_hover(&phase_name)
        {
            return HoverExtracted::Complete(phase_hover);
        }

        // `parsed.semantic_analyzer()` is generation-owned (#3760/#3765): it is
        // lazily built from *this* snapshot's own AST and source via a `OnceLock`,
        // shared by `Arc` across all hovers on this generation, and never carries
        // facts from a superseded generation. It returns `None` only when the
        // snapshot has no AST -- which cannot happen here, since `ast` above was
        // already extracted from this same `parsed.ast()`. The `.and_then` is
        // defensive plumbing against a future change to that guard, not a
        // reachable `None` today; degrade to no hover rather than panic if it ever is.
        let Some(analyzer) = parsed.as_ref().and_then(|p| p.semantic_analyzer()) else {
            return HoverExtracted::None;
        };

        // Analyzer claims are gated on proven code (#4967): `symbol_at` and
        // `find_definition`'s `symbol_at` fallback return the smallest
        // declaration *containing* the offset, so a `sub` symbol also contains
        // the comments, strings, and heredocs inside its body. Answering from
        // containment in non-code leaked the enclosing sub's generic card
        // (review 5062479350). The inherited-method path below is text-scanned
        // (`extract_arrow_receiver` has no region awareness), so it is gated on
        // the same predicate. Span-exact islands above are reachable regardless.
        let token_candidate_is_proven =
            Self::token_fallback_is_proven_code(source_region, text, offset);

        // Method-modifier target island (#15425). The synthetic modifier
        // symbol spans the whole `before 'save' => sub { … };` statement, and
        // its target name is a quoted string, so the proven-Code gate can
        // never see a cursor on the target — the region index proves
        // StringLiteral there (#4967). The declaration head is still precise
        // evidence: allow the modifier card when the whole token range is
        // proven StringLiteral and the hovered token text matches the
        // symbol's target name (multi-target disambiguation). Body strings,
        // comments, POD, and heredocs keep failing closed because their
        // text won't match any modifier target name.
        let modifier_target_island = !token_candidate_is_proven
            && Self::token_range_is_proven_kind(
                source_region,
                text,
                offset,
                SourceRegionKind::StringLiteral,
            );

        if (token_candidate_is_proven || modifier_target_island)
            && let Some(symbol_info) =
                analyzer.symbol_at(crate::SourceLocation { start: offset, end: offset })
            && let Some(modifier_kind) =
                symbol_info.attributes.iter().find_map(|a| a.strip_prefix("modifier="))
        {
            // Multi-target disambiguation (#15425 review): when several
            // modifier symbols share the same statement span, `symbol_at` may
            // return any of them. Verify the hovered token text matches this
            // symbol's name (the modifier target). Non-target tokens (body
            // strings, comments) don't match any modifier name and fail
            // closed naturally.
            let token_text = Self::get_token_at_position_static(text, offset);
            let target_matches = token_text == symbol_info.name;
            let _ = modifier_target_island; // island gate already applied above
            if target_matches || token_candidate_is_proven {
                let method_name = &symbol_info.name;
                let doc = symbol_info.documentation.as_deref().unwrap_or("");
                return HoverExtracted::Complete(hover_cards::method_modifier_hover(
                    modifier_kind,
                    method_name,
                    doc,
                ));
            }
        }

        // Detect early when the cursor is on a `->method` call: defer to the
        // inherited-method path so class-model metadata (including modifiers)
        // is surfaced at call sites instead of the generic subroutine card.
        // Only discard when find_definition returned the enclosing sub (token
        // mismatch) or when the class model has modifier metadata for the callee.
        let symbol_at_cursor = if token_candidate_is_proven {
            analyzer.find_definition(offset).filter(|sym| {
                let token = Self::get_token_at_position_static(text, offset);
                // A containment-based Subroutine/Method answer may only stand
                // when the cursor is on the symbol's own name (or on bare
                // punctuation). `find_definition`'s containment fallback
                // returns the smallest declaration *containing* the offset, so
                // every identifier inside a sub body resolves to the enclosing
                // sub; answering with that card while the hover range covers a
                // built-in (`keys`), a call-site package name (`WidgetGarden`
                // in `WidgetGarden->new`), or a keyword (`my`) describes symbol
                // X over token Y (#17296). Special variables keep their
                // dedicated card even where the token scanner reads an empty
                // token (cursor on the pipe of `$|`), so they are checked
                // before the empty-token keep (#2831).
                // A token that is an arrow receiver (`WidgetGarden->new`)
                // is a call-site package name even when a same-named sub
                // encloses it: the receiver is not the sub's declaration
                // name, so the enclosing sub's card must not answer (#17312).
                let token_is_arrow_receiver = {
                    let token_end = offset
                        + text[offset..]
                            .chars()
                            .take_while(|c| c.is_alphanumeric() || matches!(c, '_' | ':'))
                            .map(char::len_utf8)
                            .sum::<usize>();
                    text[token_end..].trim_start().starts_with("->")
                };
                if matches!(
                    sym.kind,
                    crate::symbol::SymbolKind::Subroutine | crate::symbol::SymbolKind::Method
                ) && ((token != sym.name
                    && token != sym.name.rsplit("::").next().unwrap_or(&sym.name))
                    || token_is_arrow_receiver)
                {
                    let special = Self::extract_special_variable(text, offset)
                        .unwrap_or_else(|| token.clone());
                    if Self::get_special_variable_hover(&special).is_some() {
                        return false;
                    }
                    if !token.is_empty() {
                        // Discard and let the token fallback answer instead —
                        // it already renders builtins, `::`-qualified package
                        // names, and keywords, and fails closed otherwise.
                        return false;
                    }
                }
                #[cfg(feature = "workspace")]
                {
                    // A method name that really is the hovered symbol's own name
                    // (`$pkg->method` with the cursor on `method`) may still be
                    // better described by the class model: when the inherited
                    // hover carries modifier metadata, defer to it.
                    if matches!(
                        sym.kind,
                        crate::symbol::SymbolKind::Subroutine | crate::symbol::SymbolKind::Method
                    ) && Self::extract_arrow_receiver(text, offset).is_some()
                        && sym.declaration.as_deref() != Some("has")
                        && token == sym.name
                        && let Some(raw_receiver) = Self::extract_arrow_receiver(text, offset)
                    {
                        let receiver_pkg =
                            Self::resolve_receiver_package_name(ast, offset, &raw_receiver);
                        if !receiver_pkg.is_empty()
                            && analyzer
                                .resolve_inherited_method_hover(&receiver_pkg, &sym.name)
                                .is_some_and(|hover| {
                                    hover
                                        .details
                                        .iter()
                                        .any(|detail| detail.starts_with("Decorated with:"))
                                })
                        {
                            return false;
                        }
                    }
                }
                // #17296: `find_definition` falls back to the enclosing sub for
                // tokens it cannot resolve (built-ins, call-site package names).
                // Presenting that sub as the hovered entity is confidently wrong:
                // drop it so the generic token/builtin fallback can answer (or
                // decline) for the actual token. A qualified symbol still matches
                // through its last `::` segment (`Foo::bar` hovered as `bar`).
                if matches!(
                    sym.kind,
                    crate::symbol::SymbolKind::Subroutine | crate::symbol::SymbolKind::Method
                ) && sym.name.rsplit("::").next() != Some(token.as_str())
                {
                    return false;
                }
                // The token matches the symbol name (or is empty): this IS a
                // direct hover on that symbol (e.g. hovering on `sub run` where
                // cursor is on `run`).
                true
            })
        } else {
            // Not proven code: the containment-based fallback fails closed
            // (#4967); the generic token fallback below applies its own gate.
            None
        };
        if let Some(symbol_info) = symbol_at_cursor {
            // Detect Moo/Moose attribute accessors (declaration == "has") early and
            // render a dedicated card that shows the attribute metadata clearly,
            // instead of the generic "Subroutine" label which is misleading for accessors.
            if symbol_info.declaration.as_deref() == Some("has") {
                let accessor_name = &symbol_info.name;
                let doc = Self::format_moo_accessor_hover(accessor_name, &symbol_info.attributes);
                return HoverExtracted::Complete(json!({
                    "contents": {
                        "kind": "markdown",
                        "value": doc,
                    },
                }));
            }

            // Detect method modifier symbols (before/after/around/override/augment) early and render
            // a dedicated card instead of the generic "Subroutine" label.
            if let Some(modifier_kind) =
                symbol_info.attributes.iter().find_map(|a| a.strip_prefix("modifier="))
            {
                let method_name = &symbol_info.name;
                let doc = symbol_info.documentation.as_deref().unwrap_or("");
                return HoverExtracted::Complete(hover_cards::method_modifier_hover(
                    modifier_kind,
                    method_name,
                    doc,
                ));
            }

            use crate::symbol::VarKind;
            let kind_str = match symbol_info.kind {
                crate::symbol::SymbolKind::Variable(VarKind::Scalar) => "Scalar Variable",
                crate::symbol::SymbolKind::Variable(VarKind::Array) => "Array Variable",
                crate::symbol::SymbolKind::Variable(VarKind::Hash) => "Hash Variable",
                crate::symbol::SymbolKind::Subroutine => "Subroutine",
                crate::symbol::SymbolKind::Method => "Method",
                crate::symbol::SymbolKind::Package => "Package",
                crate::symbol::SymbolKind::Constant => "Constant",
                crate::symbol::SymbolKind::Label => "Label",
                crate::symbol::SymbolKind::Format => "Format",
                _ => "Symbol",
            };

            let (display_name, complexity_info) = if matches!(
                symbol_info.kind,
                crate::symbol::SymbolKind::Subroutine | crate::symbol::SymbolKind::Method
            ) {
                let is_method = symbol_info.kind == crate::symbol::SymbolKind::Method;
                let prefix = if is_method { "method" } else { "sub" };
                let mut params = Vec::new();
                let mut complexity = String::new();
                if let Some(sub_node) = self.find_subroutine_definition(ast, &symbol_info.name) {
                    if let NodeKind::Subroutine { signature: sub_sig, body, .. } = &sub_node.kind {
                        if let Some(sig) = sub_sig {
                            if let NodeKind::Signature { parameters } = &sig.kind {
                                for param in parameters {
                                    self.extract_signature_params(param, &mut params);
                                }
                            }
                        } else {
                            self.extract_params_from_body(body, &mut params);
                        }
                    } else if let NodeKind::Method { signature: method_sig, .. } = &sub_node.kind
                        && let Some(sig) = method_sig
                        && let NodeKind::Signature { parameters } = &sig.kind
                    {
                        for param in parameters {
                            self.extract_signature_params(param, &mut params);
                        }
                    }
                    complexity = Self::build_complexity_info(sub_node, text);
                }
                let name = if params.is_empty() {
                    format!("{} {}", prefix, symbol_info.name)
                } else {
                    format!("{} {}({})", prefix, symbol_info.name, params.join(", "))
                };
                (name, complexity)
            } else {
                let sigil = symbol_info.kind.sigil().unwrap_or("");
                (format!("{}{}", sigil, symbol_info.name), String::new())
            };

            let decl_info = symbol_info
                .declaration
                .as_ref()
                .map(|d| format!("\n**Declaration**: `{}`", d))
                .unwrap_or_default();

            // For variables, show declaration line and scope context.
            let (decl_line_info, scope_context_info) = if symbol_info.kind.is_variable() {
                let decl_offset = symbol_info.location.start;
                let (line_0based, _col) = byte_to_line_col(text, decl_offset);
                let decl_line = format!("\n**Declared at**: line {}", line_0based + 1);
                let scope_ctx = Self::build_variable_scope_context(&analyzer, symbol_info);
                (decl_line, scope_ctx)
            } else {
                (String::new(), String::new())
            };

            // Check if this variable is tied — scan AST for a matching Tie node.
            let tied_info = if symbol_info.kind.is_variable() {
                let sigil = symbol_info.kind.sigil().unwrap_or("");
                Self::find_tied_class(ast, sigil, &symbol_info.name)
                    .map(|cls| format!("\n**Tied to**: `{}`", cls))
                    .unwrap_or_default()
            } else {
                String::new()
            };

            // Infer type for variables using TypeInferenceEngine, generation-owned
            // via `parsed.type_environment()` (#3760/#3765) -- same lazy,
            // exactly-once, generation-scoped contract as `semantic_analyzer()`
            // above. `None` only when the snapshot has no AST, which the `ast`
            // guard above already rules out for this snapshot.
            let type_info = if symbol_info.kind.is_variable() {
                let var_name = &symbol_info.name; // already without sigil
                let type_engine = parsed.as_ref().and_then(|p| p.type_environment());
                type_engine
                    .as_ref()
                    .and_then(|engine| engine.hover_label_for(var_name))
                    .filter(|label| label != "Any")
                    .map(|label| format!("\n**Type**: `{}`", label))
                    .unwrap_or_default()
            } else {
                String::new()
            };

            let attrs_info = if symbol_info.attributes.is_empty() {
                String::new()
            } else {
                format!("\n**Attributes**: {}", symbol_info.attributes.join(", "))
            };

            let complexity_section = if complexity_info.is_empty() {
                String::new()
            } else {
                format!("\n\n{}", complexity_info)
            };

            // Prefer `analyzer.hover_at(location)` -- it is POD-aware (leading
            // `=head1..=cut` blocks and inline POD inside a sub body via
            // `extract_sub_documentation`/`find_pod_in_node_body`), whereas
            // `symbol_info.documentation` (from the symbol table) only
            // recognizes leading `#` comment lines. Both read the same real
            // source (`analyzer` here is the generation-owned
            // `parsed.semantic_analyzer()` built with `analyze_with_source`),
            // so this is purely "consult the richer of two existing facts",
            // not a fidelity fix from empty- to real-source.
            let doc_info = analyzer
                .hover_at(symbol_info.location)
                .and_then(|h| h.documentation.as_ref())
                .or(symbol_info.documentation.as_ref())
                .map(|d| format!("\n\n{}", escape_markdown_text(d)))
                .unwrap_or_default();

            return HoverExtracted::Complete(json!({
                "contents": {
                    "kind": "markdown",
                    "value": format!("**{}**\n\n`{}`{}{}{}{}{}{}{}{}",
                        kind_str,
                        display_name,
                        decl_info,
                        decl_line_info,
                        scope_context_info,
                        type_info,
                        tied_info,
                        attrs_info,
                        complexity_section,
                        doc_info
                    ),
                },
            }));
        }

        // Inherited method hover: cursor is on a `->method()` call but find_definition
        // found nothing in the current file.  Try the in-file class model first
        // (resolve_inherited_method_hover handles same-file parent/role chains), then
        // emit InheritedMethod for Phase 2 (workspace index BFS). This is an
        // analyzer/index claim, so it runs only in proven code (#4967): the arrow
        // receiver scan is text-based and would otherwise answer for `Pkg->method`
        // text inside comments and strings.
        #[cfg(feature = "workspace")]
        {
            use perl_semantic_facts::Provenance;

            if token_candidate_is_proven
                && let Some(raw_receiver) = Self::extract_arrow_receiver(text, offset)
            {
                // Extract the method name token at the cursor
                let method_name = Self::get_token_at_position_static(text, offset);
                if !method_name.is_empty() && !method_name.starts_with(['$', '@', '%']) {
                    // Resolve receiver to a package name.
                    // `$self`, `$this`, `$class` map to current_package; bare identifiers
                    // starting with uppercase are treated as package names.
                    let receiver_pkg =
                        Self::resolve_receiver_package_name(ast, offset, &raw_receiver);
                    // A receiver typed only through its binding
                    // (`my $ua = LWP::UserAgent->new; $ua->get`) used to reach
                    // the token hover below. Keep that card as the answer when
                    // neither the file nor the workspace knows the class, which
                    // is the usual case for an installed module.
                    let binding_typed = !receiver_pkg.is_empty()
                        && Self::text_receiver_package_name(ast, offset, &raw_receiver).is_empty();

                    if !receiver_pkg.is_empty() {
                        // Try in-file ancestors first (no workspace lock needed)
                        if let Some(hover_info) =
                            analyzer.resolve_inherited_method_hover(&receiver_pkg, &method_name)
                        {
                            let details = hover_info.details.join("\n");
                            // Branch on the typed provenance, not on `details`
                            // prose and not on confidence. PLSP-SPEC-0002 lists
                            // "Low confidence" and "Dynamic boundary" as separate
                            // states: a future heuristic hover could be Low
                            // without being a boundary, and keying the card off
                            // Low would then mislabel it. Only DynamicBoundary
                            // means the signature is a handler rather than an
                            // exact definition of the requested method.
                            let is_dynamic =
                                matches!(hover_info.provenance, Some(Provenance::DynamicBoundary));
                            let heading = if is_dynamic {
                                "**Method (dynamic dispatch)**"
                            } else {
                                "**Method**"
                            };
                            let card = json!({
                                "contents": {
                                    "kind": "markdown",
                                    "value": format!(
                                        "{}\n\n`{}`\n\n{}",
                                        heading,
                                        hover_info.signature,
                                        details
                                    ),
                                },
                            });
                            if is_dynamic {
                                // The same-file model only sees same-file classes,
                                // so its AUTOLOAD answer is not authoritative: an
                                // ancestor in another file may define the method
                                // exactly, and an exact method outranks AUTOLOAD.
                                // Defer to the workspace pass, carrying this card
                                // as the fallback if that finds nothing.
                                return HoverExtracted::InheritedMethod(
                                    receiver_pkg,
                                    method_name,
                                    uri.to_string(),
                                    Some(card),
                                );
                            }
                            return HoverExtracted::Complete(card);
                        }

                        let token_fallback = if binding_typed {
                            match Self::extract_token_hover(uri, text, offset, source_region) {
                                HoverExtracted::Complete(card) => Some(card),
                                _ => None,
                            }
                        } else {
                            None
                        };
                        if !allow_workspace_facts {
                            return token_fallback
                                .map_or(HoverExtracted::None, HoverExtracted::Complete);
                        }
                        // No in-file ancestor found — defer to Phase 2 workspace BFS
                        return HoverExtracted::InheritedMethod(
                            receiver_pkg,
                            method_name,
                            uri.to_string(),
                            token_fallback,
                        );
                    }
                }
            }
        }

        Self::extract_token_hover(uri, text, offset, source_region)
    }

    /// Whether the whole token candidate range at `offset` is proven
    /// executable code by the generation-bound source-region index
    /// (#5003/#4967).
    ///
    /// The whole candidate range — not just the cursor byte — must be proven:
    /// a broad enclosing literal is not permission for generic identifier
    /// fallback anywhere inside it. Missing evidence fails closed.
    fn token_fallback_is_proven_code(
        region_index: Option<&SourceRegionIndex>,
        text: &str,
        offset: usize,
    ) -> bool {
        let Some(index) = region_index else {
            return false;
        };
        let (start, end) = Self::token_byte_bounds_of(text, offset);
        matches!(
            index.classify_range(start, end),
            RangeClassification::Proven { kind: SourceRegionKind::Code }
        )
    }

    /// Whether the whole token range at `offset` is proven to be exactly
    /// `kind` by the generation-bound source-region index (#5003/#4967).
    ///
    /// Empty token ranges (cursor on punctuation) never qualify: there is no
    /// identifier evidence to prove. Missing evidence fails closed.
    fn token_range_is_proven_kind(
        region_index: Option<&SourceRegionIndex>,
        text: &str,
        offset: usize,
        kind: SourceRegionKind,
    ) -> bool {
        let Some(index) = region_index else {
            return false;
        };
        let (start, end) = Self::token_byte_bounds_of(text, offset);
        if start >= end {
            return false;
        }
        matches!(
            index.classify_range(start, end),
            RangeClassification::Proven { kind: proven } if proven == kind
        )
    }

    /// Whether the token candidate at `offset` is an unescaped `$`/`@` variable
    /// interpolated inside a double-quoted string literal (#14860).
    ///
    /// The region index records both `"…"` and `'…'` spans as
    /// [`SourceRegionKind::StringLiteral`] without interpolation awareness, so
    /// the opener byte decides: `'…'` never interpolates. Backticks and other
    /// quote-likes are separate region kinds and stay outside this island. `%`
    /// never interpolates, and an odd run of preceding backslashes escapes the
    /// sigil. Missing evidence fails closed.
    fn token_is_interpolated_string_variable(
        region_index: Option<&SourceRegionIndex>,
        text: &str,
        offset: usize,
    ) -> bool {
        let Some(index) = region_index else {
            return false;
        };
        // Punctuation variables (`$!`, `$^W`, `@+`) have no word-token bounds,
        // so the candidate span comes from the same extractor that names them;
        // sigiled identifiers fall back to word bounds.
        let (start, end) = Self::special_variable_byte_bounds_of(text, offset)
            .unwrap_or_else(|| Self::token_byte_bounds_of(text, offset));
        if start >= end || !matches!(text.as_bytes().get(start), Some(b'$' | b'@')) {
            return false;
        }
        let Some(region) = index.regions().iter().find(|region| {
            region.kind == SourceRegionKind::StringLiteral && region.contains_range(start, end)
        }) else {
            return false;
        };
        let bytes = text.as_bytes();
        let interpolating = matches!(bytes.get(region.start), Some(b'"'));
        if !interpolating || start <= region.start {
            return false;
        }
        let escaping_backslashes =
            bytes[region.start..start].iter().rev().take_while(|b| **b == b'\\').count();
        escaping_backslashes % 2 == 0
    }

    /// Byte span of the punctuation or caret special variable that
    /// [`Self::extract_special_variable`] names at `offset`, anchored at the
    /// sigil it found (cursor on the sigil or on the punctuation).
    fn special_variable_byte_bounds_of(text: &str, offset: usize) -> Option<(usize, usize)> {
        let name = Self::extract_special_variable(text, offset)?;
        let start = [Some(offset), offset.checked_sub(1), offset.checked_sub(2)]
            .into_iter()
            .flatten()
            .find(|pos| text.get(*pos..).is_some_and(|rest| rest.starts_with(name.as_str())))?;
        let end = start + name.len();
        // Preserve punctuation-boundary hover, but never claim identifier text
        // immediately following a punctuation variable inside the string.
        if offset >= end
            && text
                .get(offset..)
                .and_then(|rest| rest.chars().next())
                .is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
        {
            return None;
        }
        Some((start, end))
    }

    /// Extract hover information from the token fallback path.
    fn extract_token_hover(
        uri: &str,
        text: &str,
        offset: usize,
        region_index: Option<&SourceRegionIndex>,
    ) -> HoverExtracted {
        // Check if the cursor is inside a regex literal and provide explanation.
        //
        // Semantic island: regex construct documentation claims an exact
        // operator/pattern span and stays possible inside genuine regex
        // regions. The scan itself is a whole-line lexical heuristic, so the
        // claimed span must carry generation-bound `RegexLike` evidence to
        // answer; regex-shaped text in comments, strings, POD, heredocs, or
        // recovery input fails closed (#4967).
        if let Some(regex_hover) = Self::extract_regex_hover(text, offset, region_index) {
            return HoverExtracted::Complete(regex_hover);
        }

        // Generic symbol/token/builtin fallback: proven code only. Comments,
        // POD, literals, quote-likes, regex bodies, heredocs, `__DATA__`, and
        // recovery-ambiguous input fail closed to `None` (#4967).
        //
        // One island survives inside a string: an unescaped sigil variable in
        // a double-quoted literal is a live variable reference, so its
        // variable card stays answerable. Builtin, keyword,
        // and bare-token cards remain suppressed there (#14860).
        if !Self::token_fallback_is_proven_code(region_index, text, offset) {
            if Self::token_is_interpolated_string_variable(region_index, text, offset) {
                if let Some(special_var) = Self::extract_special_variable(text, offset)
                    && let Some(hover) = Self::get_special_variable_hover(&special_var)
                {
                    return HoverExtracted::Complete(hover);
                }
                let token = Self::get_token_at_position_static(text, offset);
                if token.starts_with(['$', '@'])
                    && let Some(hover) = Self::get_special_variable_hover(&token)
                {
                    return HoverExtracted::Complete(hover);
                }
            }
            return HoverExtracted::None;
        }

        // Check for special/punctuation variables (e.g. $!, $/, $$, $^W)
        // before falling back to the normal tokenizer which misses them.
        if let Some(special_var) = Self::extract_special_variable(text, offset)
            && let Some(hover) = Self::get_special_variable_hover(&special_var)
        {
            return HoverExtracted::Complete(hover);
        }

        // Handle file test operators (`-e`, `-f`, `-M`, etc.) before the
        // general token fallback, because the token scanner does not include
        // the leading `-`.
        if let Some(op) = Self::extract_file_test_operator(text, offset)
            && let Some(op_doc) = crate::semantic::get_operator_documentation(&op)
        {
            return HoverExtracted::Complete(json!({
                "contents": {
                    "kind": "markdown",
                    "value": format!(
                        "**File Test Operator**\n\n```\n{}\n```\n\n{}",
                        op_doc.signature,
                        op_doc.description
                    ),
                },
            }));
        }

        // Fall back to simple token display, with builtin docs.
        let hover_text = {
            // The normal tokenizer only captures `[$@%]` + alphanumeric/underscore,
            // so it misses punctuation variables handled above.
            Self::get_token_at_position_static(text, offset)
        };

        if !hover_text.is_empty() {
            // Check for special variable hover (handles $_, @_, @ISA, %ENV, etc.)
            if let Some(hover) = Self::get_special_variable_hover(&hover_text) {
                return HoverExtracted::Complete(hover);
            }

            // Preserve variable sigils: `$length` is not the `length` builtin.
            if let Some(builtin_doc) = crate::semantic::get_builtin_documentation(&hover_text) {
                return HoverExtracted::Complete(json!({
                    "contents": {
                        "kind": "markdown",
                        "value": format!(
                            "**Built-in Function**\n\n```\n{}\n```\n\n{}",
                            builtin_doc.signature,
                            builtin_doc.description
                        ),
                    },
                }));
            }

            if let Some(xs_hover) = Self::extract_xs_api_hover(uri, text, offset) {
                return HoverExtracted::Complete(xs_hover);
            }

            // Check Test::More/Test2 function hover when source imports a test framework
            let bare = hover_text.trim_start_matches(['$', '@', '%']);
            let is_test_source = text.contains("use Test::More") || text.contains("use Test2");
            if is_test_source
                && let Some((sig, desc)) = crate::completion::get_test_more_documentation(bare)
            {
                return HoverExtracted::Complete(json!({
                    "contents": {
                        "kind": "markdown",
                        "value": format!(
                            "**Test::More**\n\n```perl\n{}\n```\n\n{}",
                            sig, desc
                        ),
                    },
                }));
            }

            // Check DBI method hover: token preceded by -> in a DBI-importing file.
            // Guard on `use DBI` to avoid false positives for common method names like
            // `execute`, `fetch`, `rows`, `commit`, `rollback` in non-DBI code.
            let is_dbi_source = text.contains("use DBI") || text.contains("use DBIx");
            if is_dbi_source
                && !bare.is_empty()
                && !hover_text.starts_with(['$', '@', '%'])
                && let Some(receiver) = Self::extract_arrow_receiver(text, offset)
                && let Some((sig, desc)) =
                    crate::completion::get_dbi_method_documentation(&receiver, bare)
            {
                return HoverExtracted::Complete(json!({
                    "contents": {
                        "kind": "markdown",
                        "value": format!(
                            "**DBI Method**\n\n```perl\n{}\n```\n\n{}",
                            sig, desc
                        ),
                    },
                }));
            }

            // Before the bare-token fallback, classify a `::`-qualified token.
            // Package/module references defer to `build_module_hover`. Qualified
            // callables (`Pkg::sub`) must not take that path: a miss there is the
            // missing-module `cpanm` card (#16646). Defer workspace lookup to
            // Phase 2 so no workspace lock is held here.
            if let Some(kind) = classify_qualified_hover_token(text, offset) {
                let lookup_name = match &kind {
                    QualifiedHoverKind::Package(pkg_name) => pkg_name.as_str(),
                    QualifiedHoverKind::Callable { qualified, .. } => qualified.as_str(),
                };
                // Namespaced builtins (e.g. utf8::encode, utf8::decode) must take
                // priority over module and callable resolution: there is no
                // utf8/encode.pm to find, and the correct response is the builtin
                // hover card.
                if let Some(builtin_doc) = crate::semantic::get_builtin_documentation(lookup_name) {
                    return HoverExtracted::Complete(json!({
                        "contents": {
                            "kind": "markdown",
                            "value": format!(
                                "**Built-in Function**\n\n```\n{}\n```\n\n{}",
                                builtin_doc.signature,
                                builtin_doc.description
                            ),
                        },
                    }));
                }
                return match kind {
                    QualifiedHoverKind::Package(pkg_name) => HoverExtracted::PossiblePackage(
                        pkg_name,
                        text.to_string(),
                        uri.to_string(),
                        offset,
                    ),
                    QualifiedHoverKind::Callable { package, name, qualified } => {
                        HoverExtracted::QualifiedCallable(package, name, qualified)
                    }
                };
            }

            // Operator hover: show documentation for common Perl operators. (UX_GAP_06)
            if let Some(op_doc) = Self::get_operator_hover(&hover_text) {
                return HoverExtracted::Complete(json!({
                    "contents": {
                        "kind": "markdown",
                        "value": op_doc,
                    },
                }));
            }

            // Keyword hover: show documentation for Perl keywords. (UX_GAP_07)
            if let Some(kw_doc) = Self::get_keyword_hover(&hover_text) {
                return HoverExtracted::Complete(json!({
                    "contents": {
                        "kind": "markdown",
                        "value": kw_doc,
                    },
                }));
            }

            return HoverExtracted::Complete(json!({
                "contents": {
                    "kind": "markdown",
                    "value": format!("**Perl**: `{}`", hover_text),
                },
            }));
        }

        HoverExtracted::None
    }

    fn resolve_receiver_package_name(ast: &Node, offset: usize, raw_receiver: &str) -> String {
        // #18761: resolve through the same classification the definition
        // provider uses — constructor-bound variables and accessor-`isa`
        // chains — so hovering a call site agrees with navigating from it.
        if let Some(package) = crate::declaration::method_call_receiver_package_at(ast, offset) {
            return package;
        }
        // A chained receiver the class model cannot type is unknown: the text
        // scan below would read the previous method name as the receiver
        // (`$self->Order->total` → `Order`).
        if crate::declaration::method_call_receiver_is_chain(ast, offset) {
            return String::new();
        }

        Self::text_receiver_package_name(ast, offset, raw_receiver)
    }

    /// Text-level fallbacks for receivers the AST classification could not
    /// resolve: `$self` synonyms and bareword package-shaped names.
    fn text_receiver_package_name(ast: &Node, offset: usize, raw_receiver: &str) -> String {
        let bare_receiver = raw_receiver.trim_start_matches(['$', '@', '%']);
        if bare_receiver == "self" || bare_receiver == "this" || bare_receiver == "class" {
            return crate::declaration::current_package_at(ast, offset).to_string();
        }

        if bare_receiver.starts_with(|ch: char| ch.is_uppercase()) {
            return bare_receiver.to_string();
        }

        // Variable receiver whose type we cannot statically resolve here.
        // Phase 2 will not be called; fall through to token hover.
        String::new()
    }

    /// Build a scope context string for a variable hover card.
    ///
    /// Finds the innermost subroutine whose byte span contains the variable's
    /// declaration offset, and returns a formatted string like
    /// `\n**Scope**: lexical in subroutine `foo`` or `\n**Scope**: file scope`.
    fn build_variable_scope_context(
        analyzer: &crate::semantic::SemanticAnalyzer,
        symbol: &crate::symbol::Symbol,
    ) -> String {
        let decl_offset = symbol.location.start;
        let table = analyzer.symbol_table();

        // Find the innermost (smallest span) subroutine that contains decl_offset.
        let mut best_sub_name: Option<String> = None;
        let mut best_span = usize::MAX;

        for syms in table.symbols.values() {
            for sym in syms {
                if sym.kind == crate::symbol::SymbolKind::Subroutine
                    && sym.location.start < decl_offset
                    && sym.location.end > decl_offset
                {
                    let span = sym.location.end - sym.location.start;
                    if span < best_span {
                        best_sub_name = Some(sym.name.clone());
                        best_span = span;
                    }
                }
            }
        }

        if let Some(sub_name) = best_sub_name {
            format!("\n**Scope**: lexical in subroutine `{sub_name}`")
        } else {
            "\n**Scope**: file scope".to_string()
        }
    }

    fn format_moo_accessor_hover(name: &str, attributes: &[String]) -> String {
        let isa = Self::moo_attribute_value(attributes, "isa");
        let access = Self::moo_attribute_value(attributes, "is").map(Self::describe_access_mode);
        let required = Self::moo_attribute_value(attributes, "required").map(Self::describe_truthy);
        let predicate = Self::moo_accessor_method_name(name, attributes, "predicate", "has_");
        let builder = Self::moo_accessor_method_name(name, attributes, "builder", "_build_");
        let clearer = Self::moo_accessor_method_name(name, attributes, "clearer", "clear_");
        let reader = Self::moo_attribute_value(attributes, "reader");
        let writer = Self::moo_attribute_value(attributes, "writer");
        let accessor = Self::moo_attribute_value(attributes, "accessor");
        let lazy = Self::moo_attribute_value(attributes, "lazy").map(Self::describe_truthy);
        let default = Self::moo_attribute_value(attributes, "default");

        let mut lines = vec!["**Moo/Moose Attribute Accessor**".to_string(), String::new()];
        lines.push(format!("**Attribute**: `{name}`"));

        if let Some(isa) = isa {
            lines.push(format!("**Type**: `{isa}`"));
        }
        if let Some(access) = access {
            lines.push(format!("**Access**: {access}"));
        }
        if let Some(required) = required {
            lines.push(format!("**Required**: {required}"));
        }
        if let Some(predicate) = predicate {
            lines.push(format!("**Predicate**: `{predicate}`"));
        }
        if let Some(builder) = builder {
            lines.push(format!("**Builder**: `{builder}`"));
        }
        if let Some(clearer) = clearer {
            lines.push(format!("**Clearer**: `{clearer}`"));
        }
        if let Some(reader) = reader {
            lines.push(format!("**Reader**: `{reader}`"));
        }
        if let Some(writer) = writer {
            lines.push(format!("**Writer**: `{writer}`"));
        }
        if let Some(accessor) = accessor {
            lines.push(format!("**Accessor**: `{accessor}`"));
        }
        if let Some(lazy) = lazy {
            lines.push(format!("**Lazy**: {lazy}"));
        }
        if let Some(default) = default {
            lines.push(format!("**Default**: `{default}`"));
        }

        let extras: Vec<String> = attributes
            .iter()
            .filter_map(|attr| {
                let (key, _) = attr.split_once('=')?;
                if matches!(
                    key,
                    "isa"
                        | "is"
                        | "required"
                        | "predicate"
                        | "builder"
                        | "clearer"
                        | "reader"
                        | "writer"
                        | "accessor"
                        | "lazy"
                        | "default"
                ) {
                    None
                } else {
                    Some(attr.clone())
                }
            })
            .collect();
        if !extras.is_empty() {
            lines.push(format!("**Options**: {}", extras.join(", ")));
        }

        lines.join("\n")
    }

    fn moo_attribute_value<'a>(attributes: &'a [String], key: &str) -> Option<&'a str> {
        attributes.iter().find_map(|attr| {
            let (attr_key, value) = attr.split_once('=')?;
            if attr_key == key { Some(value) } else { None }
        })
    }

    fn describe_access_mode(value: &str) -> String {
        match value {
            "ro" => "read-only".to_string(),
            "rw" => "read-write".to_string(),
            "rwp" => "read-write private".to_string(),
            "lazy" => "lazy".to_string(),
            other => other.to_string(),
        }
    }

    fn describe_truthy(value: &str) -> String {
        match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" => "yes".to_string(),
            "0" | "false" | "no" => "no".to_string(),
            other => other.to_string(),
        }
    }

    fn moo_accessor_method_name(
        name: &str,
        attributes: &[String],
        key: &str,
        default_prefix: &str,
    ) -> Option<String> {
        let value = Self::moo_attribute_value(attributes, key)?;
        if Self::is_truthy(value) {
            Some(format!("{default_prefix}{name}"))
        } else {
            Some(value.to_string())
        }
    }

    fn is_truthy(value: &str) -> bool {
        matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
    }

    /// Get a token using the same simple fallback as rename, without requiring `&self`.
    ///
    /// Operates in byte space: `offset` is a byte offset into `content`, and the
    /// returned string slice is extracted via `content[start..end]` where both
    /// bounds are also byte offsets. This avoids the byte-as-char-index bug that
    /// occurs when indexing `Vec<char>` with a value from `pos16_to_offset`.
    /// Compute the byte bounds `(start, end)` of the token at `offset`, including
    /// a leading sigil if present.  Returns `(offset, offset)` if the cursor is
    /// not on a token character.  Used for the hover `range` field (#5085).
    fn token_byte_bounds_of(content: &str, offset: usize) -> (usize, usize) {
        if offset > content.len() {
            return (offset, offset);
        }
        let is_sigil = |ch: char| ch == '$' || ch == '@' || ch == '%';
        let is_ident = |ch: char| ch.is_alphanumeric() || ch == '_';
        let is_token_char = |ch: char| is_ident(ch) || is_sigil(ch);

        let pairs: Vec<(usize, char)> = content.char_indices().collect();
        if pairs.is_empty() {
            return (offset, offset);
        }
        let ci = pairs.partition_point(|(b, _)| *b < offset);
        let ci = ci.min(pairs.len().saturating_sub(1));
        if !is_token_char(pairs[ci].1) {
            return (offset, offset);
        }
        let mut start = ci;
        while start > 0 && is_token_char(pairs[start - 1].1) {
            start -= 1;
        }
        let mut end = ci;
        if is_sigil(pairs[end].1) {
            end += 1;
        }
        while end < pairs.len() && is_ident(pairs[end].1) {
            end += 1;
        }
        let start_byte = pairs[start].0;
        let end_byte = if end < pairs.len() { pairs[end].0 } else { content.len() };
        (start_byte, end_byte)
    }

    fn get_token_at_position_static(content: &str, offset: usize) -> String {
        if offset > content.len() {
            return String::new();
        }

        let is_sigil = |ch: char| ch == '$' || ch == '@' || ch == '%';
        let is_ident = |ch: char| ch.is_alphanumeric() || ch == '_';
        let is_token_char = |ch: char| is_ident(ch) || is_sigil(ch);

        // Build (byte_offset, char) pairs to navigate in byte space.
        let pairs: Vec<(usize, char)> = content.char_indices().collect();
        if pairs.is_empty() {
            return String::new();
        }

        // Find the char at or just before the byte offset.
        let ci = pairs.partition_point(|(b, _)| *b < offset);
        let ci = ci.min(pairs.len().saturating_sub(1));

        if !is_token_char(pairs[ci].1) {
            return String::new();
        }

        // Scan left for the start of the token (sigils included).
        let mut start = ci;
        while start > 0 && is_token_char(pairs[start - 1].1) {
            start -= 1;
        }

        // Scan right for the end (ident chars only; sigil at ci.1 is the token head).
        let mut end = ci;
        // Include sigil at head
        if is_sigil(pairs[end].1) {
            end += 1;
        }
        while end < pairs.len() && is_ident(pairs[end].1) {
            end += 1;
        }

        let start_byte = pairs[start].0;
        let end_byte = if end < pairs.len() { pairs[end].0 } else { content.len() };

        content[start_byte..end_byte].to_string()
    }

    /// Build hover for an indexed workspace-qualified callable (`Pkg::sub`).
    ///
    /// Returns `None` when the index has no matching subroutine, method, or
    /// constant. Callers must not treat that miss as a missing CPAN module.
    #[cfg(feature = "workspace")]
    fn build_qualified_callable_hover(&self, package: &str, name: &str) -> Option<Value> {
        use perl_symbol::SymbolKind;

        let coord = self.coordinator()?;
        let workspace_index = coord.index();
        let qualified = format!("{package}::{name}");
        let symbol = workspace_index.get_package_members(package).into_iter().find(|symbol| {
            indexed_member_matches_qualified_callable(
                package,
                name,
                &symbol.name,
                symbol.container_name.as_deref(),
                symbol.qualified_name.as_deref(),
            ) && (symbol.kind.is_callable() || matches!(symbol.kind, SymbolKind::Constant))
        })?;

        let (kind_str, signature) = match symbol.kind {
            SymbolKind::Method => ("Method", format!("method {qualified}")),
            SymbolKind::Constant => ("Constant", qualified.clone()),
            _ => ("Subroutine", format!("sub {qualified}")),
        };
        Some(hover_cards::qualified_callable_hover(
            kind_str,
            &signature,
            package,
            symbol.documentation.as_deref(),
        ))
    }

    fn extract_xs_api_hover(uri: &str, text: &str, offset: usize) -> Option<Value> {
        if !crate::completion::is_xs_source(text, Some(uri)) {
            return None;
        }

        let token = Self::get_token_at_position_static(text, offset);
        if token.is_empty() {
            return None;
        }

        let bare = token.trim_start_matches(['$', '@', '%']);
        let (sig, desc) = crate::completion::get_xs_api_documentation(bare)?;
        Some(json!({
            "contents": {
                "kind": "markdown",
                "value": format!(
                    "**XS / Perl C API**\n\n```c\n{}\n```\n\n{}",
                    sig, desc
                ),
            },
        }))
    }

    /// Extract the receiver token immediately before `->` at `offset`.
    ///
    /// Given `$dbh->prepare` with `offset` pointing anywhere in `prepare`,
    /// scans left to find `->` and returns the identifier/variable before it
    /// (e.g. `"$dbh"`). Returns `None` when there is no `->` before the token.
    ///
    /// Handles whitespace around `->`, e.g. `$dbh -> prepare`.
    ///
    /// `offset` is a **byte offset** into `text` (as produced by `pos16_to_offset`).
    /// The scan stays in byte coordinates throughout via `char_indices()`, avoiding
    /// the indexing error that occurs when multi-byte Unicode characters precede
    /// the cursor and the byte offset is used as a `Vec<char>` index.
    fn extract_arrow_receiver(text: &str, offset: usize) -> Option<String> {
        // Collect (byte_pos, char) pairs for everything strictly before `offset`.
        // Chars whose start byte is ≥ offset are excluded; this handles the case
        // where offset lands inside a multi-byte character.
        let pairs: Vec<(usize, char)> =
            text.char_indices().take_while(|(bp, _)| *bp < offset).collect();

        if pairs.is_empty() {
            return None;
        }

        // Walk to the start of the current token (scan backward past identifier chars)
        let mut tok_start = pairs.len();
        while tok_start > 0 {
            let c = pairs[tok_start - 1].1;
            if c.is_alphanumeric() || c == '_' {
                tok_start -= 1;
            } else {
                break;
            }
        }

        // Nothing before the identifier → no `->` is possible
        if tok_start == 0 {
            return None;
        }

        // Skip whitespace before the token
        let mut i = tok_start - 1;
        while i > 0 && pairs[i].1.is_whitespace() {
            i -= 1;
        }

        // Expect `>`
        if pairs[i].1 != '>' {
            return None;
        }
        // Expect `-` immediately before `>`
        if i == 0 || pairs[i - 1].1 != '-' {
            return None;
        }
        // Need at least two positions before `-` to hold any receiver
        if i < 2 {
            return None;
        }

        // Skip past `->` (both are single-byte ASCII, so index arithmetic is safe)
        i -= 2; // point to the char before '-'
        while i > 0 && pairs[i].1.is_whitespace() {
            i -= 1;
        }

        // Collect identifier/variable backwards (include sigil `$`, package sep `:`)
        let rec_end_byte = pairs[i].0 + pairs[i].1.len_utf8();
        while i > 0 {
            let c = pairs[i - 1].1;
            if c.is_alphanumeric() || c == '_' || c == '$' || c == ':' {
                i -= 1;
            } else {
                break;
            }
        }
        let rec = &text[pairs[i].0..rec_end_byte];
        if rec.is_empty() { None } else { Some(rec.to_owned()) }
    }

    /// Walk the AST to find a `use Module` node whose location spans `offset`.
    fn find_use_module_at_offset(node: &Node, offset: usize) -> Option<String> {
        if offset < node.location.start || offset > node.location.end {
            return None;
        }

        if let NodeKind::Use { module, .. } = &node.kind
            && !module.is_empty()
        {
            // The parser retains a version directive in the module field for
            // `use Foo 1.23`. Hover resolution must use only the module head;
            // the version remains parser/compiler data, not a filesystem name.
            let module_head = module.split_ascii_whitespace().next()?;
            return Self::lookup_safe_module_name(module_head);
        }

        // Recurse into container nodes
        match &node.kind {
            NodeKind::Program { statements } | NodeKind::Block { statements } => {
                for stmt in statements {
                    if let Some(m) = Self::find_use_module_at_offset(stmt, offset) {
                        return Some(m);
                    }
                }
            }
            NodeKind::Package { block, .. } => {
                if let Some(b) = block
                    && let Some(m) = Self::find_use_module_at_offset(b, offset)
                {
                    return Some(m);
                }
            }
            NodeKind::PhaseBlock { block, .. } => {
                if let Some(m) = Self::find_use_module_at_offset(block, offset) {
                    return Some(m);
                }
            }
            _ => {}
        }

        None
    }

    /// Walk the AST to find a `PhaseBlock` node whose phase keyword spans `offset`.
    ///
    /// Returns the phase name (e.g. `"BEGIN"`) when the cursor is positioned on the
    /// keyword token of a phase block, or `None` otherwise.
    fn find_phase_block_at_offset(node: &Node, offset: usize) -> Option<String> {
        if offset < node.location.start || offset > node.location.end {
            return None;
        }

        if let NodeKind::PhaseBlock { phase, phase_span, .. } = &node.kind {
            // If the parser recorded a precise span for the phase keyword, use it;
            // fall back to the whole node span so hover still works if phase_span
            // is absent (e.g. in hand-constructed test ASTs).
            let in_phase_span =
                phase_span.as_ref().map(|s| offset >= s.start && offset <= s.end).unwrap_or(true);
            if in_phase_span {
                return Some(phase.clone());
            }
        }

        // Recurse into container nodes
        match &node.kind {
            NodeKind::Program { statements } | NodeKind::Block { statements } => {
                for stmt in statements {
                    if let Some(p) = Self::find_phase_block_at_offset(stmt, offset) {
                        return Some(p);
                    }
                }
            }
            NodeKind::Package { block: Some(b), .. } => {
                return Self::find_phase_block_at_offset(b, offset);
            }
            NodeKind::PhaseBlock { block, .. } => {
                return Self::find_phase_block_at_offset(block, offset);
            }
            _ => {}
        }

        None
    }

    /// Find a static `require Module::Name` reference whose module token spans `offset`.
    fn find_require_module_at_offset(text: &str, offset: usize) -> Option<String> {
        let cursor = Self::normalize_hover_text_offset(text, offset);
        let line_start = text[..cursor].rfind('\n').map_or(0, |idx| idx + 1);
        let line_end = text[cursor..].find('\n').map_or(text.len(), |idx| cursor + idx);
        let line = &text[line_start..line_end];
        let cursor_in_line = cursor.saturating_sub(line_start);

        let head = perl_module::parse_module_import_head(line)?;
        if !Self::is_static_require_module(head.kind, head.require_form()) {
            return None;
        }
        if !Self::cursor_spans_module_token(cursor_in_line, head.token_start, head.token_end) {
            return None;
        }

        let span = perl_module::parse_module_token(line, head.token_start)?;
        if !Self::module_token_span_matches_head(span.end, head.token_end) {
            return None;
        }

        Self::lookup_safe_module_name(head.token)
    }

    /// Normalize and validate a module name before it can reach resolution or hover building.
    ///
    /// Token scanning intentionally accepts the parser's broader Unicode identifier surface,
    /// while filesystem/module lookup uses the stricter shared `perl_module` authority. Keeping
    /// this boundary in one helper prevents AST-backed `use` and text-backed `require` paths from
    /// silently diverging.
    fn lookup_safe_module_name(module_name: &str) -> Option<String> {
        let normalized = perl_module::normalize_package_separator(module_name);
        perl_module::is_lookup_safe_module_name(&normalized).then(|| normalized.into_owned())
    }

    fn is_static_require_module(
        kind: perl_module::ModuleImportKind,
        require_form: Option<perl_module::RequireForm>,
    ) -> bool {
        kind == perl_module::ModuleImportKind::Require
            && require_form == Some(perl_module::RequireForm::ModuleName)
    }

    fn cursor_spans_module_token(
        cursor_in_line: usize,
        token_start: usize,
        token_end: usize,
    ) -> bool {
        cursor_in_line >= token_start && cursor_in_line <= token_end
    }

    fn module_token_span_matches_head(span_end: usize, token_end: usize) -> bool {
        span_end == token_end
    }

    fn normalize_hover_text_offset(text: &str, offset: usize) -> usize {
        let mut normalized = offset.min(text.len());
        while normalized > 0 && !text.is_char_boundary(normalized) {
            normalized -= 1;
        }
        normalized
    }

    /// Walk the AST to find a `with 'Role'` or `extends 'Parent'` name at `offset`.
    ///
    /// Handles two AST forms produced by the parser:
    ///
    /// 1. **FunctionCall form**: `ExpressionStatement { FunctionCall { name: "with"/"extends", args } }`
    ///    where args contains `String { value }` or `ArrayLiteral { elements: [String, ...] }`.
    ///
    /// 2. **Two-statement form**: consecutive `ExpressionStatement { Identifier { name: "with"/"extends" } }`
    ///    followed by `ExpressionStatement { String/ArrayLiteral }` within the same `Block`.
    ///
    /// Returns the role/parent module name only when `offset` falls within the **name string node**,
    /// not when the cursor is on the `with`/`extends` keyword itself.
    fn find_with_module_at_offset(node: &Node, offset: usize) -> Option<String> {
        // Recurse into container nodes, and handle with/extends patterns at Block level.
        // NOTE: We do NOT use the ExpressionStatement's outer location to gate entry because
        // the parser captures only the keyword span (e.g. "with" at 30-34) for the
        // ExpressionStatement, not the full statement including its arguments. We instead
        // walk into each ExpressionStatement unconditionally when looking for with/extends calls.
        match &node.kind {
            NodeKind::Program { statements } | NodeKind::Block { statements } => {
                for (idx, stmt) in statements.iter().enumerate() {
                    // FunctionCall form: `with 'Role'` or `with 'A', 'B'` parsed as a call.
                    // Check the inner FunctionCall's args directly — do NOT gate on the outer
                    // ExpressionStatement's location which only spans the keyword.
                    if let NodeKind::ExpressionStatement { expression } = &stmt.kind
                        && let NodeKind::FunctionCall { name, args }
                        | NodeKind::AmperCall { name, args } = &expression.kind
                        && matches!(name.as_str(), "with" | "extends")
                    {
                        for arg in args {
                            if let Some(role) = Self::role_name_at_offset(arg, offset) {
                                return Some(role);
                            }
                        }
                    }

                    // Two-statement form: Identifier("with"/"extends") then String/ArrayLiteral
                    if let NodeKind::ExpressionStatement { expression } = &stmt.kind
                        && let NodeKind::Identifier { name } = &expression.kind
                        && matches!(name.as_str(), "with" | "extends")
                        && let Some(next) = statements.get(idx + 1)
                        && let NodeKind::ExpressionStatement { expression: next_expr } = &next.kind
                        && let Some(role) = Self::role_name_at_offset(next_expr, offset)
                    {
                        return Some(role);
                    }

                    // Recurse deeper for nested blocks/packages
                    if let Some(m) = Self::find_with_module_at_offset(stmt, offset) {
                        return Some(m);
                    }
                }
            }
            NodeKind::Package { block, .. } => {
                if let Some(b) = block
                    && let Some(m) = Self::find_with_module_at_offset(b, offset)
                {
                    return Some(m);
                }
            }
            NodeKind::PhaseBlock { block, .. } => {
                if let Some(m) = Self::find_with_module_at_offset(block, offset) {
                    return Some(m);
                }
            }
            _ => {}
        }

        None
    }

    /// Extract a role/module name from a node if `offset` falls within it.
    ///
    /// Handles `String { value }` (single role) and `ArrayLiteral { elements }`
    /// (multi-role `with 'A', 'B'`). Returns `None` if the offset is not within
    /// any string node in the argument.
    fn role_name_at_offset(node: &Node, offset: usize) -> Option<String> {
        match &node.kind {
            NodeKind::String { value, .. } => {
                if offset >= node.location.start && offset <= node.location.end {
                    let trimmed = value.trim().trim_matches('\'').trim_matches('"').trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_string());
                    }
                }
                None
            }
            NodeKind::ArrayLiteral { elements } => {
                for elem in elements {
                    if let Some(role) = Self::role_name_at_offset(elem, offset) {
                        return Some(role);
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Build a hover response for an inherited or role-composed method call.
    ///
    /// Called in Phase 2 (outside document lock) when Phase 1 detected a `->method()`
    /// call but the method was not found in the current file's class models. Performs
    /// a BFS over the workspace index following the same parent/role chains as
    /// `inherited_method_definition_location` in navigation.rs.
    ///
    /// Returns `None` when no ancestor defines the method (hover falls through to token
    /// display).
    #[cfg(feature = "workspace")]
    fn build_inherited_method_hover(
        &self,
        receiver_pkg: &str,
        method_name: &str,
        doc_uri: &str,
    ) -> Option<Value> {
        use std::collections::{HashMap, HashSet, VecDeque};

        let coord = self.coordinator()?;
        let workspace_index = coord.index();

        let mut visited = HashSet::from([receiver_pkg.to_string()]);
        let mut queue = VecDeque::new();
        let mut related_package_cache: HashMap<String, Vec<String>> = HashMap::new();

        // Perl searches the whole resolution order for an exact method before
        // consulting AUTOLOAD. Resolving per-package — exact-then-AUTOLOAD for each
        // package in turn — would let a subclass AUTOLOAD pre-empt an ancestor's
        // real method and report an exact call as a dynamic boundary. So the
        // traversal below collects the order first, then runs these two passes over
        // it in sequence. Mirrors `resolve_inherited_method_hover_ordered`.
        let build_exact_hover = |package_name: &str| -> Option<Value> {
            let members = workspace_index.get_package_members(package_name);
            if members.iter().any(|symbol| {
                indexed_member_matches_qualified_callable(
                    package_name,
                    method_name,
                    &symbol.name,
                    symbol.container_name.as_deref(),
                    symbol.qualified_name.as_deref(),
                )
            }) {
                let detail = if package_name == receiver_pkg {
                    format!("Defined in `{package_name}`")
                } else {
                    format!("Inherited from `{package_name}`")
                };
                return Some(json!({
                    "contents": {
                        "kind": "markdown",
                        "value": format!(
                            "**Method**\n\n`sub {}::{}`\n\n{}",
                            package_name, method_name, detail
                        ),
                    },
                }));
            }
            None
        };

        let build_autoload_hover = |package_name: &str| -> Option<Value> {
            let members = workspace_index.get_package_members(package_name);
            if members.iter().any(|symbol| {
                indexed_member_matches_qualified_callable(
                    package_name,
                    "AUTOLOAD",
                    &symbol.name,
                    symbol.container_name.as_deref(),
                    symbol.qualified_name.as_deref(),
                )
            }) {
                let detail = if package_name == receiver_pkg {
                    format!("Resolved via `AUTOLOAD` in `{package_name}`")
                } else {
                    format!("Resolved via inherited `AUTOLOAD` in `{package_name}`")
                };
                // Same DynamicBoundary rule as the in-file path: this workspace
                // hit is an AUTOLOAD handler, not an exact definition of
                // `method_name`, so the card must not read as a plain method.
                // The condition is the structural AUTOLOAD member match above,
                // not a string match on rendered prose.
                return Some(json!({
                    "contents": {
                        "kind": "markdown",
                        "value": format!(
                            "**Method (dynamic dispatch)**\n\n`sub {}::AUTOLOAD`\n\n{}\n\nRequested method: `{}`\n\n{}",
                            package_name,
                            detail,
                            method_name,
                            crate::semantic::AUTOLOAD_DYNAMIC_DISPATCH_DETAIL
                        ),
                    },
                }));
            }

            None
        };

        // Inner closure: enqueue parent and role packages not yet visited.
        // Mirrors the logic in `inherited_method_definition_location` (navigation.rs)
        // but also includes model.roles so that composed roles are traversed.
        let mut enqueue_related = |package_name: &str,
                                   queue: &mut VecDeque<String>,
                                   visited: &HashSet<String>| {
            let related = related_package_cache
                .entry(package_name.to_string())
                .or_insert_with(|| {
                    use crate::semantic::SemanticAnalyzer;
                    // Resolve the document text for this package. When the workspace
                    // index hasn't settled yet (async background indexer), `find_definition`
                    // returns None for the receiver package — but the file is already open
                    // in the document store because the user is hovering on it right now.
                    // Fall back to `doc_uri` so hover is deterministic even before the
                    // index is fully populated.
                    let text = if let Some(loc) = workspace_index.find_definition(package_name) {
                        match super::navigation::workspace_document_text(workspace_index, &loc.uri)
                        {
                            Some(t) => t,
                            None => return Vec::new(),
                        }
                    } else if package_name == receiver_pkg {
                        // Index hasn't settled; read the open document directly.
                        match super::navigation::workspace_document_text(workspace_index, doc_uri) {
                            Some(t) => t,
                            None => return Vec::new(),
                        }
                    } else {
                        return Vec::new();
                    };

                    let mut parser = crate::Parser::new(&text);
                    let Ok(ast) = parser.parse() else {
                        return Vec::new();
                    };

                    SemanticAnalyzer::analyze_with_source(&ast, &text)
                        .class_models
                        .into_iter()
                        .find(|model| model.name == package_name)
                        .map(|model| {
                            model
                                .parents
                                .iter()
                                .chain(model.roles.iter())
                                .cloned()
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default()
                })
                .clone();

            for pkg in related {
                if !visited.contains(&pkg) {
                    queue.push_back(pkg);
                }
            }
        };

        // Collect the full resolution order first, receiver included, so the exact
        // and AUTOLOAD passes below both see every package.
        let universal_pkg = "UNIVERSAL".to_string();
        let mut resolution_order = vec![receiver_pkg.to_string()];
        enqueue_related(receiver_pkg, &mut queue, &visited);

        while let Some(package_name) = queue.pop_front() {
            if !visited.insert(package_name.clone()) {
                continue;
            }

            enqueue_related(&package_name, &mut queue, &visited);
            resolution_order.push(package_name);
        }

        // Phase 1 — exact method anywhere in the order, then `UNIVERSAL`.
        //
        // Perl permits user-defined `UNIVERSAL::` methods beyond the four builtins
        // `is_universal_method` knows, and they outrank a class's AUTOLOAD. The
        // workspace index is the only place such a definition can be seen, so
        // `UNIVERSAL` is searched here — after the receiver's own ancestors, before
        // any AUTOLOAD.
        for package_name in resolution_order.iter().chain(std::iter::once(&universal_pkg)) {
            if let Some(hover) = build_exact_hover(package_name) {
                return Some(hover);
            }
        }

        // Phase 2 — AUTOLOAD fallback, same order. `UNIVERSAL` is deliberately
        // NOT included here, unlike the exact pass above.
        //
        // Perl does consult `UNIVERSAL::AUTOLOAD` last, so including it looks
        // symmetric — but the two lookups are not comparable. The exact pass is
        // name-matched: it fires only when someone defines `UNIVERSAL::<this exact
        // method>`. An AUTOLOAD lookup is name-independent, so adding `UNIVERSAL`
        // here would make *every* otherwise-unresolved method in any workspace that
        // happens to index a `UNIVERSAL::AUTOLOAD` render as dynamic dispatch
        // through it — including when that definition is never loaded, which Perl
        // requires before the handler can run. That is a false dynamic claim on a
        // huge population of calls, which is the over-claiming this whole seam
        // exists to prevent.
        //
        // Correctly admitting it needs the caller's effective load context, which
        // this resolver does not have. Left unhandled and recorded rather than
        // approximated.
        for package_name in &resolution_order {
            if let Some(hover) = build_autoload_hover(package_name) {
                return Some(hover);
            }
        }

        None
    }

    /// Build a hover response for a `use Module` statement.
    ///
    /// Tries URI-based resolution first, then filesystem-based resolution.
    /// When a module file is found, extracts POD documentation and includes
    /// it in the hover display. Results are cached per file path.
    fn build_module_hover(
        &self,
        module_name: &str,
        doc_text: &str,
        doc_uri: &str,
        doc_offset: Option<usize>,
    ) -> Value {
        // MetaCPAN link is included in every branch — compute once up front.
        let docs_links = PerlDocumentationTarget::new(module_name)
            .map(|target| {
                format!(
                    "{} \u{2022} {}",
                    target.metacpan_markdown_link("View on MetaCPAN"),
                    target.virtual_perldoc_markdown_link()
                )
            })
            .unwrap_or_default();

        // Try URI resolution (handles open docs + workspace folders)
        if let Some(uri) = self.resolve_module_to_path_with_doc_at_offset(
            module_name,
            Some(doc_text),
            Some(doc_uri),
            doc_offset,
        ) {
            let display_path = uri.strip_prefix("file://").unwrap_or(&uri);
            let fs_path = url::Url::parse(&uri).ok().and_then(|u| u.to_file_path().ok());
            let pod_section =
                fs_path.as_deref().map(|p| self.format_pod_for_hover(p)).unwrap_or_default();
            return json!({
                "contents": {
                    "kind": "markdown",
                    "value": format!(
                        "**{module_name}**\n\n`{display_path}`\n\n[Go to module]({uri}) \u{2022} {docs_links}{pod_section}"
                    ),
                },
            });
        }

        // Try filesystem resolution as a legacy fallback only when the caller
        // has no position. Position-aware callers must not bypass active
        // `@INC` state such as `no lib` cancellation.
        if doc_offset.is_none()
            && let Some(path) =
                self.resolve_module_path_with_uri(module_name, Some(doc_text), Some(doc_uri))
        {
            let pod_section = self.format_pod_for_hover(&path);
            let display = path.display().to_string();
            if let Ok(file_uri) = url::Url::from_file_path(&path) {
                return json!({
                    "contents": {
                        "kind": "markdown",
                        "value": format!(
                            "**{module_name}**\n\n`{display}`\n\n[Go to module]({file_uri}) \u{2022} {docs_links}{pod_section}"
                        ),
                    },
                });
            }
            return json!({
                "contents": {
                    "kind": "markdown",
                    "value": format!(
                        "**{module_name}**\n\n`{display}`\n\n{docs_links}{pod_section}"
                    ),
                },
            });
        }

        // Not found — explain exactly which configured roots were considered and
        // give the user a next step instead of a bare "not found" card.
        let config =
            self.config_for_doc(doc_uri).unwrap_or_else(|| self.workspace_config.lock().clone());
        let perl5lib_paths = perl_lsp_rs_core::config::WorkspaceConfig::env_perl_lib_paths();
        let include_paths = config.effective_include_paths(&perl5lib_paths);
        let searched_paths = Self::format_missing_module_search_paths(&include_paths);
        let system_inc_status = if config.use_system_inc { "enabled" } else { "disabled" };
        let declared_dependency_note = self
            .declared_dependency_for_doc(doc_uri, module_name)
            .map(|dependency| {
                let summary = Self::declared_dependency_summary(&dependency);
                format!(
                    "\n\n**Declared dependency**: `{module_name}` is {summary}, but it is not currently indexed."
                )
            })
            .unwrap_or_default();

        json!({
            "contents": {
                "kind": "markdown",
                "value": format!(
                    "**{module_name}**

Not found in workspace or configured include paths.

**Searched paths**:
{searched_paths}

**System `@INC`**: {system_inc_status}

{declared_dependency_note}

**Next steps**: install `{module_name}` (for example, `cpanm {module_name}`) or add the directory that contains it to `.perl-lsp.toml` `include_paths`.

{docs_links}"
                ),
            },
        })
    }

    fn format_missing_module_search_paths(include_paths: &[String]) -> String {
        if include_paths.is_empty() {
            return "- No include paths configured".to_string();
        }

        include_paths.iter().map(|path| format!("- `{path}`")).collect::<Vec<_>>().join("\n")
    }

    /// Build a hover response for a known Perl pragma (e.g. `strict`, `warnings`).
    ///
    /// Returns `Some(Value)` when `module_name` is a recognized pragma with inline
    /// documentation, or `None` when it should fall through to regular module resolution.
    fn build_pragma_hover(module_name: &str) -> Option<Value> {
        let doc = crate::semantic::get_pragma_documentation(module_name)?;
        let documentation_target = PerlDocumentationTarget::new(module_name)?;

        let version_line =
            doc.version_required.map(|v| format!("\n\n**Requires**: Perl {v}")).unwrap_or_default();

        let perldoc_links = format!(
            "{} | {}",
            documentation_target.perl_org_perldoc_markdown_link(),
            documentation_target.virtual_perldoc_markdown_link()
        );

        Some(json!({
            "contents": {
                "kind": "markdown",
                "value": format!(
                    "**Pragma: `{module_name}`**\n\n_{summary}_\n\n{description}{version_line}\n\n{perldoc_links}",
                    summary = doc.summary,
                    description = doc.description,
                ),
            },
        }))
    }

    /// Extract POD documentation from a module file and format it for hover display.
    ///
    /// Uses a per-path cache to avoid re-parsing on every hover request.
    /// Returns an empty string if no POD is found or the file cannot be read.
    fn format_pod_for_hover(&self, path: &Path) -> String {
        // Soft cap on pod_cache size. The cache is keyed by filesystem path
        // (not the open document), so it accumulates entries for every module
        // ever hovered during the session — the open/close lifecycle does not
        // shrink it. Without this cap a session that hovers many modules grows
        // unboundedly. When the cap is reached we drain to half capacity using
        // an arbitrary-victim policy (HashMap iteration order); precision is
        // unimportant — re-extracting POD is cheap.
        const POD_CACHE_SOFT_CAP: usize = 1024;
        const POD_CACHE_PRUNE_TARGET: usize = 512;

        let current_modified =
            std::fs::metadata(path).and_then(|metadata| metadata.modified()).ok();

        let pod = {
            let mut cache = self.pod_cache.lock();
            if let Some(cached) = cache.get(path)
                && (current_modified.is_none() || cached.modified == current_modified)
            {
                cached.doc.clone()
            } else {
                if cache.len() >= POD_CACHE_SOFT_CAP {
                    let drop_count = cache.len().saturating_sub(POD_CACHE_PRUNE_TARGET);
                    let mut dropped = 0usize;
                    cache.retain(|_, _| {
                        if dropped < drop_count {
                            dropped += 1;
                            false
                        } else {
                            true
                        }
                    });
                }
                let doc = perl_pod::extract_pod_from_file(path).unwrap_or_default();
                cache.insert(
                    path.to_path_buf(),
                    PodCacheEntry { modified: current_modified, doc: doc.clone() },
                );
                doc
            }
        };

        if pod.is_empty() {
            return String::new();
        }

        let mut parts = Vec::new();

        if let Some(ref synopsis) = pod.synopsis {
            parts.push(format!("## Synopsis\n\n```perl\n{synopsis}\n```"));
        }

        if let Some(ref description) = pod.description {
            parts.push(format!("## Description\n\n{description}"));
        }

        if parts.is_empty() {
            return String::new();
        }

        format!("\n\n---\n\n{}", parts.join("\n\n"))
    }

    /// Handle textDocument/hover request with cancellation support
    ///
    /// Provides hover information with request cancellation capability for
    /// responsive editing in large Perl codebases. Uses RAII cleanup guard
    /// to ensure proper resource cleanup on all exit paths.
    ///
    /// # Arguments
    ///
    /// * `params` - JSON-RPC parameters containing document URI and position
    /// * `request_id` - Optional request ID for cancellation tracking
    ///
    /// # Returns
    ///
    /// Hover information or cancellation error if request was cancelled
    pub(crate) fn handle_hover_cancellable(
        &self,
        params: Option<Value>,
        request_id: Option<&Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        // Gate unadvertised feature
        if !self.advertised_features.lock().hover {
            return Err(crate::protocol::method_not_advertised());
        }

        // Convert raw Value ID to typed ID at the boundary.
        let typed_id = request_id.and_then(JsonRpcId::try_from_value);
        // RAII guard ensures cleanup on all exit paths (early returns, errors, panics)
        let _cleanup_guard = RequestCleanupGuard::from_ref(typed_id.as_ref());

        if let Some(params) = params {
            // Create or get cancellation token for this request
            if let Some(ref tid) = typed_id {
                let token = GLOBAL_CANCELLATION_REGISTRY.get_token(tid).unwrap_or_else(|| {
                    let token = PerlLspCancellationToken::new(
                        tid.clone(),
                        "textDocument/hover".to_string(),
                    );
                    let _ = GLOBAL_CANCELLATION_REGISTRY.register_token(token.clone());
                    token
                });

                // Early cancellation check with relaxed read
                if token.is_cancelled_relaxed() {
                    return Err(JsonRpcError {
                        code: REQUEST_CANCELLED,
                        message: "Request cancelled - hover provider".to_string(),
                        data: None,
                    });
                }
            }

            // Delegate to original handler
            self.handle_hover(Some(params))
        } else {
            self.handle_hover(params)
        }
    }

    /// Extract a special/punctuation variable name at the given byte offset.
    ///
    /// The normal tokenizer (`get_token_at_position`) only captures `[$@%]` +
    /// alphanumeric/underscore, so it misses punctuation variables like `$!`,
    /// `$/`, `$$`, and caret variables like `$^W`.  This function handles those.
    fn extract_special_variable(text: &str, offset: usize) -> Option<String> {
        let bytes = text.as_bytes();
        let len = bytes.len();
        if offset >= len {
            return None;
        }

        // Find the sigil at the cursor, under the cursor, or immediately before
        // the token boundary after two-byte punctuation variables such as `@+;`.
        let sigil_pos = [Some(offset), offset.checked_sub(1), offset.checked_sub(2)]
            .into_iter()
            .flatten()
            .find(|pos| *pos < len && matches!(bytes[*pos], b'$' | b'@' | b'%'));
        let sigil_pos = sigil_pos?;
        let sigil = bytes[sigil_pos] as char;
        let next_pos = sigil_pos + 1;
        if next_pos >= len {
            return None;
        }
        let next_ch = bytes[next_pos];

        // $^X pattern (caret variables like $^W, $^O)
        if sigil == '$' && next_ch == b'^' && next_pos + 1 < len {
            let caret_ch = bytes[next_pos + 1];
            if caret_ch.is_ascii_alphabetic() {
                return Some(format!("$^{}", caret_ch as char));
            }
        }

        // Internal Perl values used by XS/C code, e.g. $PL_sv_yes.
        if sigil == '$' && bytes[next_pos..].starts_with(b"PL_sv_") {
            let mut end = next_pos + "PL_sv_".len();
            while end < len && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            return Some(text[sigil_pos..end].to_string());
        }

        // Single punctuation character after $ (e.g. $!, $?, $/, $\, $$, $;, etc.)
        if sigil == '$' && !next_ch.is_ascii_alphanumeric() && next_ch != b'_' {
            let punct = next_ch as char;
            if matches!(
                punct,
                '!' | '@' | '?' | '/' | '\\' | '$' | ';' | ',' | '.' | '&' | '\'' | '`' | '+' | '|'
            ) {
                return Some(format!("${}", punct));
            }
        }

        if sigil == '@' && matches!(next_ch, b'+' | b'-') {
            return Some(format!("@{}", next_ch as char));
        }

        if sigil == '%' && next_ch == b'!' {
            return Some("%!".to_string());
        }

        None
    }

    /// Get hover documentation for common Perl operators. (UX_GAP_06)
    fn get_operator_hover(op: &str) -> Option<String> {
        let doc = match op {
            "=>" => {
                "**Fat Comma Operator**\n\nAuto-quotes the bareword on its left. `key => value` is equivalent to `'key', value`."
            }
            "=~" => {
                "**Binding Operator**\n\nBinds a scalar expression to a pattern match: `$str =~ /pattern/` or `$str =~ s/old/new/`."
            }
            "!~" => {
                "**Negated Binding Operator**\n\nLike `=~` but returns the negation of the match result."
            }
            "->" => {
                "**Arrow (Dereference) Operator**\n\nDereferences a reference: `$arr->[0]`, `$hash->{key}`, `$obj->method()`."
            }
            ".." => {
                "**Range Operator**\n\nIn list context: `1..10` generates 1 through 10. In scalar context: boolean flip-flop."
            }
            "..." => {
                "**Yada Yada Operator**\n\nPlaceholder for unimplemented code. Always throws an exception when executed."
            }
            "**" => {
                "**Exponentiation Operator**\n\n`$base ** $exp` raises `$base` to the power of `$exp`."
            }
            "//" => {
                "**Defined-Or Operator**\n\n`$a // $b` returns `$a` if defined, otherwise `$b`."
            }
            "//=" => {
                "**Defined-Or Assignment**\n\n`$a //= $b` assigns `$b` to `$a` only if `$a` is undefined."
            }
            "||=" => {
                "**Logical-Or Assignment**\n\n`$a ||= $b` assigns `$b` to `$a` only if `$a` is false."
            }
            "&&=" => {
                "**Logical-And Assignment**\n\n`$a &&= $b` assigns `$b` to `$a` only if `$a` is true."
            }
            "<=>" => {
                "**Spaceship Operator**\n\nReturns -1, 0, or 1 depending on whether `$a` is less than, equal to, or greater than `$b`."
            }
            "cmp" => {
                "**String Comparison (cmp)**\n\nReturns -1, 0, or 1 for string comparison. `$a cmp $b`."
            }
            _ => return None,
        };
        Some(doc.to_string())
    }

    /// Get hover documentation for Perl keywords. (UX_GAP_07)
    fn get_keyword_hover(kw: &str) -> Option<String> {
        let doc = match kw {
            "sub" => {
                "**`sub`**\n\nDeclare a named or anonymous subroutine.\n\n```perl\nsub greet {\n    my ($name) = @_;\n    print \"Hello, $name!\\n\";\n}\n```"
            }
            "package" => {
                "**`package`**\n\nDeclare a namespace. All identifiers until the next `package` or end of scope belong to this package.\n\n```perl\npackage MyModule;\n```\nuse strict;\nuse warnings;\n```"
            }
            "use" => {
                "**`use`**\n\nLoad a module at compile time and import its functions.\n\n```perl\nuse List::Util qw(sum max);\n```"
            }
            "my" => {
                "**`my`**\n\nDeclare a lexically-scoped variable.\n\n```perl\nmy $scalar = 42;\nmy @array = (1, 2, 3);\n```"
            }
            "our" => {
                "**`our`**\n\nDeclare a package variable that is lexically accessible.\n\n```perl\nour $VERSION = '1.00';\n```"
            }
            "if" => {
                "**`if`**\n\nConditional statement.\n\n```perl\nif ($cond) { ... } elsif ($other) { ... } else { ... }\n```"
            }
            "while" => {
                "**`while`**\n\nLoop while a condition is true.\n\n```perl\nwhile (<$fh>) { print $_; }\n```"
            }
            "for" | "foreach" => {
                "**`for`/`foreach`**\n\nLoop over a list or range.\n\n```perl\nfor my $item (@list) { ... }\nforeach (1..10) { print $_; }\n```"
            }
            "return" => {
                "**`return`**\n\nReturn from a subroutine with an optional value.\n\n```perl\nsub add { return $_[0] + $_[1]; }\n```"
            }
            "eval" => {
                "**`eval`**\n\nCatch exceptions. Block form catches `die`; string form compiles and runs code.\n\n```perl\neval { risky_call() };\nif ($@) { warn \"Failed: $@\"; }\n```"
            }
            "do" => {
                "**`do`**\n\nExecute a block and return the last expression value, or load and run a file.\n\n```perl\nmy $result = do { calculation() };\n```"
            }
            _ => return None,
        };
        Some(doc.to_string())
    }

    /// Extract a file test operator at the given byte offset.
    ///
    /// Recognizes operators like `-e`, `-f`, and `-M` when the cursor is on
    /// either the `-` or the operator letter.
    fn extract_file_test_operator(text: &str, offset: usize) -> Option<String> {
        let bytes = text.as_bytes();
        if bytes.is_empty() || offset >= bytes.len() {
            return None;
        }

        for start in [offset, offset.saturating_sub(1)] {
            if bytes.get(start) != Some(&b'-') {
                continue;
            }

            if let Some(op_char) = bytes.get(start + 1) {
                let op = format!("-{}", *op_char as char);
                if crate::semantic::SemanticAnalyzer::is_file_test_operator(&op) {
                    return Some(op);
                }
            }
        }

        None
    }

    /// Return educational hover documentation for Perl special variables.
    ///
    /// Covers the common special variables every Perl developer encounters,
    /// plus a few internal `PL_sv_*` constants used by XS/C code. Returns a
    /// JSON hover response with markdown content, or `None` if the variable is
    /// not in the known set.
    fn get_internal_special_variable_hover(name: &str) -> Option<Value> {
        let (heading, description) = match name {
            "$PL_sv_yes" | "PL_sv_yes" => (
                "Internal Special Variable",
                "The canonical true scalar used by Perl internals and XS/C code. It is an immutable shared value, so extensions can return or compare against it without allocating a fresh true scalar.",
            ),
            "$PL_sv_no" | "PL_sv_no" => (
                "Internal Special Variable",
                "The canonical false scalar used by Perl internals and XS/C code. It is an immutable shared value representing Perl's shared false value.",
            ),
            "$PL_sv_undef" | "PL_sv_undef" => (
                "Internal Special Variable",
                "The canonical undefined scalar used by Perl internals and XS/C code. It represents Perl's shared `undef` value.",
            ),
            _ => return None,
        };

        Some(json!({
            "contents": {
                "kind": "markdown",
                "value": format!(
                    "**`{name}` \u{2014} {heading}**\n\n{description}\n\n```perl\n# XS/C internals typically treat this as a shared value\n```"
                ),
            },
        }))
    }

    fn get_special_variable_hover(name: &str) -> Option<Value> {
        if let Some(hover) = Self::get_internal_special_variable_hover(name) {
            return Some(hover);
        }

        // Handle $1-$9 capture group variables with dynamic content.
        if let Some(digit) = name
            .strip_prefix('$')
            .filter(|s| s.len() == 1 && matches!(s.as_bytes().first(), Some(b'1'..=b'9')))
        {
            let n: u8 = digit.as_bytes()[0] - b'0';
            let desc = format!(
                "**`${n}` \u{2014} Regex Capture Group {n}**\n\n\
                 Contains the text matched by the {n}{ord} set of parentheses in the \
                 last successful regex match.  Only valid until the next regex match \
                 or the end of the enclosing scope.\n\n\
                 ```perl\n\"2024-03-15\" =~ /(\\d{{4}})-(\\d{{2}})-(\\d{{2}})/;\
                 \nprint $1;  # \"2024\"  (capture group 1)\n```",
                ord = match n {
                    1 => "st",
                    2 => "nd",
                    3 => "rd",
                    _ => "th",
                }
            );
            return Some(json!({
                "contents": {
                    "kind": "markdown",
                    "value": desc,
                },
            }));
        }

        let text: &str = match name {
            "$_" => {
                "**`$_` \u{2014} The Default Variable**\n\n\
                 Used implicitly by many builtins: `foreach`, `map`, `grep`, \
                 `print`, `chomp`, and more.  The \"it\" of Perl.\n\n\
                 ```perl\nfor (@items) {\n    print;  # prints $_\n}\n```"
            }
            "@_" => {
                "**`@_` \u{2014} Subroutine Arguments**\n\n\
                 Contains all arguments passed to the current function. \
                 Use `shift`, `pop`, or list assignment to unpack.\n\n\
                 ```perl\nsub greet {\n    my ($name) = @_;\n\
                     print \"Hello, $name\\n\";\n}\n```"
            }
            "$!" => {
                "**`$!` \u{2014} OS Error (errno)**\n\n\
                 In numeric context returns the current `errno` value. \
                 In string context returns the corresponding system error \
                 message (like `strerror`).\n\n\
                 ```perl\nopen my $fh, '<', $file\n    or die \"Cannot open $file: $!\";\n```"
            }
            "$@" => {
                "**`$@` \u{2014} Eval Error**\n\n\
                 Set to the error message when `eval { }` or `eval EXPR` \
                 catches an exception. Empty string when no error occurred.\n\n\
                 ```perl\neval { risky_operation() };\nif ($@) {\n    warn \"Caught: $@\";\n}\n```"
            }
            "$/" => {
                "**`$/` \u{2014} Input Record Separator**\n\n\
                 Controls what constitutes a \"line\" when reading from a \
                 filehandle.  Defaults to `\\n`.  Set to `undef` to slurp \
                 an entire file at once.\n\n\
                 ```perl\nlocal $/;  # enable slurp mode\nmy $content = <$fh>;\n```"
            }
            "$\\" => {
                "**`$\\` \u{2014} Output Record Separator**\n\n\
                 Appended after every `print` statement.  Defaults to empty \
                 string (no separator).\n\n\
                 ```perl\nlocal $\\ = \"\\n\";\nprint \"first\";  # prints \"first\\n\"\n```"
            }
            "$$" => {
                "**`$$` \u{2014} Process ID**\n\n\
                 The PID of the currently running Perl process.  Read-only.\n\n\
                 ```perl\nprint \"PID: $$\\n\";\n```"
            }
            "$0" => {
                "**`$0` \u{2014} Program Name**\n\n\
                 Contains the name of the script being executed.  Assigning \
                 to it changes the process name visible in `ps`.\n\n\
                 ```perl\nprint \"Running: $0\\n\";\n$0 = \"my-daemon\";\n```"
            }
            "$;" => {
                "**`$;` \u{2014} Subscript Separator**\n\n\
                 Used in emulating multidimensional hashes: \
                 `$hash{$a,$b}` is really `$hash{join($;, $a, $b)}`. \
                 Defaults to `\\034` (SUBSEP).\n\n\
                 ```perl\n$h{\"x\",\"y\"} = 1;  # key is \"x\\034y\"\n```"
            }
            "$," => {
                "**`$,` \u{2014} Output Field Separator**\n\n\
                 Inserted between arguments in a `print` list.  Defaults \
                 to empty string.\n\n\
                 ```perl\nlocal $, = \", \";\nprint \"a\", \"b\", \"c\";  # a, b, c\n```"
            }
            "$." => {
                "**`$.` \u{2014} Current Line Number**\n\n\
                 The line number of the last line read from the most \
                 recently accessed filehandle.\n\n\
                 ```perl\nwhile (<$fh>) {\n    print \"Line $.: $_\";\n}\n```"
            }
            "$&" => {
                "**`$&` \u{2014} Matched String**\n\n\
                 Contains the text matched by the last successful pattern \
                 match.  Using it anywhere in a program imposes a performance \
                 penalty on all regexes (mitigated in Perl 5.20+).\n\n\
                 ```perl\n\"Hello World\" =~ /Wo\\w+/;\nprint $&;  # \"World\"\n```"
            }
            "$'" => {
                "**`$'` \u{2014} Postmatch String**\n\n\
                 Contains the string following the last successful pattern \
                 match.\n\n\
                 ```perl\n\"Hello World\" =~ /\\s/;\nprint $';  # \"World\"\n```"
            }
            "$`" => {
                "**`$\\`` \u{2014} Prematch String**\n\n\
                 Contains the string preceding the last successful pattern \
                 match.\n\n\
                 ```perl\n\"Hello World\" =~ /\\s/;\nprint $`;  # \"Hello\"\n```"
            }
            "$+" => {
                "**`$+` \u{2014} Last Bracket Matched**\n\n\
                 Contains the last bracket (capture group) that actually matched \
                 in the last successful regex. Useful when alternation makes it \
                 unknown which branch matched.\n\n\
                 ```perl\n\"1999-12-31\" =~ /(\\d{4})-(\\d{2})-(\\d{2})/;\nprint $+;  # \"31\" (last group)\n```"
            }
            "@+" => {
                "**`@+` \u{2014} Regex Match End Positions**\n\n\
                 Array containing the end positions of captures in the last \
                 successful regex match. `$+[0]` is the end of the overall match, \
                 `$+[1]` is the end of the first capture group, etc. Indexed from 0.\n\n\
                 ```perl\n\"foo123bar\" =~ /(\\d+)/; print $+[0];  # 6 (end of match)\n```"
            }
            "@-" => {
                "**`@-` \u{2014} Regex Match Start Positions**\n\n\
                 Array containing the start positions of captures in the last \
                 successful regex match. `$-[0]` is the start of the overall match, \
                 `$-[1]` is the start of the first capture group, etc. Indexed from 0.\n\n\
                 ```perl\n\"foo123bar\" =~ /(\\d+)/; print $-[0];  # 3 (start of match)\n```"
            }
            "@EXPORT" => {
                "**`@EXPORT` \u{2014} Default Export List**\n\n\
                 Array of symbol names exported by default when a module is \
                 imported without specific `qw(...)` arguments. Used with the \
                 `Exporter` pragma. Symbols are typically subroutine or variable names.\n\n\
                 ```perl\nour @EXPORT = qw(process_file clean_data);\n```"
            }
            "@EXPORT_OK" => {
                "**`@EXPORT_OK` \u{2014} Optional Exports**\n\n\
                 Array of symbol names that can be optionally imported from a module. \
                 These are not exported by default, but users can explicitly request \
                 them. Used with the `Exporter` pragma in conjunction with `use Module qw(:tag foo)`.\n\n\
                 ```perl\nour @EXPORT_OK = qw(advanced_function internal_util);\n```"
            }
            "@ISA" => {
                "**`@ISA` \u{2014} Inheritance List**\n\n\
                 Defines the parent classes for method resolution. Perl \
                 searches `@ISA` (depth-first by default, C3 with `use mro \
                 'c3'`) when a method is not found in the current package.\n\n\
                 ```perl\npackage Dog;\nour @ISA = ('Animal');\n```"
            }
            "%ENV" => {
                "**`%ENV` \u{2014} Environment Variables**\n\n\
                 Hash containing the current environment variables. Changes \
                 to `%ENV` are inherited by child processes.\n\n\
                 ```perl\nmy $home = $ENV{HOME};\n$ENV{PATH} .= \":/opt/bin\";\n```"
            }
            "@INC" => {
                "**`@INC` \u{2014} Module Search Paths**\n\n\
                 List of directories (and code refs) searched when loading \
                 modules via `use` or `require`.  Modify with `use lib` or \
                 `PERL5LIB`.  Note: `.` was removed from `@INC` in Perl 5.26.\n\n\
                 ```perl\nuse lib '/my/modules';\nprint join(\"\\n\", @INC);\n```"
            }
            "%INC" => {
                "**`%INC` \u{2014} Loaded Modules**\n\n\
                 Records every file loaded by `use`, `require`, or `do`. \
                 Keys are the module filenames (e.g. `Foo/Bar.pm`), values \
                 are the full paths.\n\n\
                 ```perl\nuse Data::Dumper;\nprint $INC{'Data/Dumper.pm'};\n```"
            }
            "$^W" => {
                "**`$^W` \u{2014} Warning Flag**\n\n\
                 Global flag that enables or disables warnings at runtime. \
                 Prefer `use warnings` for lexical scoping.\n\n\
                 ```perl\nlocal $^W = 1;  # enable warnings temporarily\n```"
            }
            "$^O" => {
                "**`$^O` \u{2014} Operating System Name**\n\n\
                 Contains the OS name the Perl binary was built for \
                 (e.g. `linux`, `darwin`, `MSWin32`).  Useful for \
                 platform-specific code paths.\n\n\
                 ```perl\nif ($^O eq 'MSWin32') {\n    # Windows-specific\n}\n```"
            }
            "$?" => {
                "**`$?` \u{2014} Child Process Status**\n\n\
                 Set after `system()`, backtick execution (`` ` ` ``), `wait()`, \
                 or `waitpid()`. The value is the raw wait status: the exit code \
                 is `$? >> 8` and the signal number (if any) is `$? & 127`.\n\n\
                 ```perl\nsystem('ls');\nif ($? == -1) {\n    warn \"fork failed: $!\";\n} elsif ($? >> 8) {\n    warn \"exit status: \", $? >> 8;\n}\n```"
            }
            "$^V" => {
                "**`$^V` \u{2014} Perl Version**\n\n\
                 The Perl interpreter version as a v-string (e.g. `v5.38.0`). \
                 Use `use v5.10;` syntax for version requirements or compare \
                 with `$^V ge v5.10.0`.\n\n\
                 ```perl\nprint \"Perl \", $^V, \"\\n\";  # e.g. Perl v5.38.0\n```"
            }
            "@ARGV" => {
                "**`@ARGV` \u{2014} Command-Line Arguments**\n\n\
                 Contains the command-line arguments passed to the script \
                 (not including the script name, which is in `$0`). \
                 `shift` without arguments removes and returns the first element.\n\n\
                 ```perl\nmy $file = shift @ARGV // die \"Usage: $0 <file>\\n\";\n```"
            }
            "%SIG" => {
                "**`%SIG` \u{2014} Signal Handlers**\n\n\
                 Hash mapping signal names to handler code refs (or `'IGNORE'` / \
                 `'DEFAULT'`). Use `local %SIG` to temporarily override handlers.\n\n\
                 ```perl\n$SIG{INT}  = sub { print \"Interrupted\\n\"; exit 1 };\n$SIG{TERM} = 'IGNORE';\n```"
            }
            "%!" => {
                "**`%!` \u{2014} OS Error Details Hash**\n\n\
                 Hash providing access to individual errno values on systems that \
                 support it (primarily Unix-like systems). Each key is an error name \
                 (like `ENOENT`, `EACCES`), and the value is the corresponding \
                 numeric errno. Similar to `$!` but organized as a hash for per-errno queries.\n\n\
                 ```perl\nif ($!{ENOENT}) { warn \"File not found\"; }\n```"
            }
            "%EXPORT_TAGS" => {
                "**`%EXPORT_TAGS` \u{2014} Export Tag Definitions**\n\n\
                 Hash mapping export tag names to array references of symbol lists. \
                 Used with the `Exporter` pragma to group related symbols for \
                 convenient bulk imports (e.g., `use Module qw(:all)`).\n\n\
                 ```perl\nour %EXPORT_TAGS = (\n    core   => [qw(foo bar)],\n    extra  => [qw(baz qux)],\n    all    => [@EXPORT, @EXPORT_OK],\n);\n```"
            }
            "$^A" => {
                "**`$^A` \u{2014} Accumulator for `format()`**\n\n\
                 The write accumulator for `format()` and `write()` output. \
                 Normally you do not access this directly; the `formline()` \
                 builtin writes into it and `write()` flushes it to the \
                 current output filehandle.\n\n\
                 ```perl\nformline(\"@<<<\", \"hi\");\nprint $^A;  # \"hi \"\n```"
            }
            "$^T" => {
                "**`$^T` \u{2014} Script Start Time**\n\n\
                 The time (in seconds since the epoch, like `time()`) at which \
                 the script began running. Used for age calculations relative to \
                 script startup and for the `-M`, `-A`, `-C` file-test operators.\n\n\
                 ```perl\nprint \"Running for \", time() - $^T, \" seconds\\n\";\n```"
            }
            "$|" => {
                "**`$|` \u{2014} Output Autoflush**\n\n\
                 If set to a non-zero value, Perl flushes the output buffer of the \
                 currently selected filehandle after every `print` or `write`. \
                 Set to `1` to enable autoflush (useful for real-time progress output \
                 or when writing to pipes).\n\n\
                 ```perl\n$| = 1;  # enable autoflush on STDOUT\nprint \"Progress: 50%\\n\";\n```"
            }
            "__FILE__" => {
                "**`__FILE__`** \u{2014} Compile-time constant: the current source file name"
            }
            "__LINE__" => "**`__LINE__`** \u{2014} Compile-time constant: the current line number",
            "__PACKAGE__" => {
                "**`__PACKAGE__`** \u{2014} Compile-time constant: the current package name \
                 (`\"main\"` at top level; `undef` inside `package BLOCK` with no name)"
            }
            "__SUB__" => {
                "**`__SUB__`** \u{2014} Compile-time constant: a reference to the current \
                 subroutine (Perl 5.16+, requires `use feature 'current_sub'`)"
            }
            _ => return None,
        };

        Some(json!({
            "contents": {
                "kind": "markdown",
                "value": text,
            },
        }))
    }
}

#[cfg(test)]
mod plaintext_tests {
    use super::LspServer;

    #[test]
    fn plaintext_hover_undoes_table_pipe_escapes() {
        // Rows inside the generated Regex Pattern card decode exactly the
        // encoder inverse: `\|` -> `|`, `\\` -> `\`.
        let md = "**Regex Pattern**\n\n| Token | Meaning |\n|-------|-------|\n| `\\| ` | Alternation (OR) |\n| `[a\\|b]` | Character class |\n| `[\\\\\\|]` | Character class |\n| `[\\\\\\\\\\|]` | Character class |\n| `\\\\d` | Any decimal digit (0-9) |";
        let plain = LspServer::markdown_to_plaintext(md);
        assert!(plain.contains("| |  | Alternation (OR) |"), "{plain}");
        assert!(plain.contains("[a|b]"), "{plain}");
        assert!(plain.contains(r"[\|]"), "{plain}");
        assert!(plain.contains(r"[\\|]"), "{plain}");
        assert!(plain.contains(r"\d"), "{plain}");
        assert!(!plain.contains(r"\\d"), "{plain}");
    }

    #[test]
    fn plaintext_hover_keeps_genuine_backslashes_outside_regex_card() {
        // Unrelated content (e.g. a POD synopsis fence) passes through
        // byte-identical for backslash-pipe sequences.
        let md = r"my $re = qr{[\|]}; also [a\|b] and \\| here";
        assert_eq!(LspServer::markdown_to_plaintext(md), md);
        let fenced = "```perl\nmy $re = qr{[\\|]};\n```";
        let plain = LspServer::markdown_to_plaintext(fenced);
        assert!(plain.contains(r"qr{[\|]}"), "{plain}");
        // A lone backslash inside a card row is kept, not dropped.
        let card = "**Regex Pattern**\n\n| Token | Meaning |\n|-------|-------|\n| `\\d` | digit |";
        let plain = LspServer::markdown_to_plaintext(card);
        assert!(plain.contains(r"\d"), "{plain}");
    }
}
