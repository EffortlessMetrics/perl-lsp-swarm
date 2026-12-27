//! Rename handlers for symbol renaming
//!
//! Handles textDocument/prepareRename and textDocument/rename requests.
//! Supports both single-file and workspace-wide renaming.
//!
//! # Lifecycle-Aware Behavior
//!
//! Uses the routing module for state-aware dispatch:
//! - **Ready state**: Full workspace rename across all indexed files
//! - **Building/Degraded state**: Local renames can still use same-file proof;
//!   package-scoped workspace renames fail closed instead of editing from stale facts

use super::super::{
    GLOBAL_CANCELLATION_REGISTRY, JsonRpcError, JsonRpcId, LspServer, PerlLspCancellationToken,
    Value, best_workspace_folder_for_doc, json, workspace_folder_path,
};
use crate::cancellation::RequestCleanupGuard;
use crate::protocol::{REQUEST_CANCELLED, REQUEST_FAILED, req_position, req_uri};
#[cfg(feature = "workspace")]
use crate::runtime::readiness::{IndexReadinessOutcome, IndexReadinessPolicy};
#[cfg(feature = "workspace")]
use crate::runtime::routing::{IndexAccessMode, route_index_access};
use perl_lexer::is_rename_keyword;
#[cfg(feature = "workspace")]
use perl_lsp_rs_core::providers::navigation::rename_shadow::{
    RenamePackagePilotIneligibleReason, RenamePackagePilotResult, rename_package_pilot_proof,
};
use perl_lsp_rs_core::providers::rename::{RenameOptions, RenameProvider, TextEdit as RenameEdit};
#[cfg(feature = "workspace")]
use perl_module::is_module_identifier_char;
use perl_parser_core::syntax::source_context::{
    RangeClassification, SourceRegionIndex, SourceRegionKind,
};
#[cfg(feature = "workspace")]
use perl_semantic_facts::{EntityId, FileId, PlannedEdit};
#[cfg(feature = "workspace")]
use perl_workspace::semantic::queries::{QueryContext, SemanticQueries};
#[cfg(feature = "workspace")]
use std::collections::{BTreeMap, BTreeSet};

/// Returns true if `c` is a Perl variable sigil (`$`, `@`, or `%`).
fn is_perl_sigil(c: char) -> bool {
    matches!(c, '$' | '@' | '%')
}

fn strip_perl_sigil(name: &str) -> &str {
    match name.chars().next() {
        Some(c) if is_perl_sigil(c) => &name[c.len_utf8()..],
        _ => name,
    }
}

fn perl_word_split_boundary(c: char) -> bool {
    !c.is_alphanumeric() && c != '_'
}

/// A pilot-ineligible package rename together with the plan blockers that made
/// it ineligible (#18762). The LSP handler maps this to a structured JSON-RPC
/// error so a refused rename names its blocker instead of evaporating as a
/// bare `null` result after `prepareRename` already offered the gesture.
#[cfg(feature = "workspace")]
struct PackageRenamePilotBlocker {
    reason: RenamePackagePilotIneligibleReason,
    blocker_descriptions: Vec<String>,
}

fn lexical_declaration_keyword_before(source: &str, symbol_start: usize) -> bool {
    let line_start =
        if symbol_start == 0 { 0 } else { source[..symbol_start].rfind('\n').map_or(0, |p| p + 1) };
    let prefix = source[line_start..symbol_start].trim_end();
    let previous_word = prefix.split(perl_word_split_boundary).rfind(|word| !word.is_empty());
    matches!(previous_word, Some("my" | "state"))
}

fn sub_declaration_keyword_before(source: &str, symbol_start: usize) -> bool {
    let line_start =
        if symbol_start == 0 { 0 } else { source[..symbol_start].rfind('\n').map_or(0, |p| p + 1) };
    let prefix = source[line_start..symbol_start].trim_end();
    let previous_word = prefix.split(perl_word_split_boundary).rfind(|word| !word.is_empty());
    matches!(previous_word, Some("sub"))
}

fn lexical_sub_declaration_keyword_before(source: &str, symbol_start: usize) -> bool {
    if !sub_declaration_keyword_before(source, symbol_start) {
        return false;
    }

    let line_start =
        if symbol_start == 0 { 0 } else { source[..symbol_start].rfind('\n').map_or(0, |p| p + 1) };
    let prefix = source[line_start..symbol_start].trim_end();
    let sub_start = prefix.rfind("sub").unwrap_or_default();
    let before_sub = prefix[..sub_start].trim_end();
    let previous_word = before_sub.split(perl_word_split_boundary).rfind(|word| !word.is_empty());
    matches!(previous_word, Some("my" | "state"))
}

fn range_starts_with_sub_declaration_name(
    source_range: &str,
    absolute_start: usize,
    symbol: &str,
) -> Option<(usize, usize)> {
    let leading_ws = source_range.len().saturating_sub(source_range.trim_start().len());
    let after_ws = source_range.get(leading_ws..)?;
    let after_sub = after_ws.strip_prefix("sub")?;
    if after_sub.chars().next().is_some_and(|ch| ch.is_alphanumeric() || ch == '_') {
        return None;
    }

    let name_prefix_len = after_sub.len().saturating_sub(after_sub.trim_start().len());
    let name_start = leading_ws + "sub".len() + name_prefix_len;
    let name_end = name_start + symbol.len();
    if source_range.get(name_start..name_end)? != symbol {
        return None;
    }
    if source_range
        .get(name_end..)
        .and_then(|tail| tail.chars().next())
        .is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
    {
        return None;
    }

    Some((absolute_start + name_start, absolute_start + name_end))
}

fn range_contains_single_bare_function_call_name(
    source_range: &str,
    absolute_start: usize,
    symbol: &str,
) -> Option<(usize, usize)> {
    let mut match_span = None;

    for (relative_start, _) in source_range.match_indices(symbol) {
        let relative_end = relative_start + symbol.len();
        let before_ok = source_range
            .get(..relative_start)
            .and_then(|prefix| prefix.chars().next_back())
            .is_none_or(|ch| !ch.is_alphanumeric() && ch != '_');
        let after = source_range.get(relative_end..)?;
        let after_ok = after.chars().next().is_none_or(|ch| !ch.is_alphanumeric() && ch != '_');
        if !before_ok || !after_ok || !after.trim_start().starts_with('(') {
            continue;
        }
        if match_span.is_some() {
            return None;
        }
        match_span = Some((absolute_start + relative_start, absolute_start + relative_end));
    }

    match_span
}

fn same_file_rename_span(
    source: &str,
    start: usize,
    end: usize,
    current_symbol: &str,
    current_symbol_bare: &str,
) -> Option<(usize, usize)> {
    let source_range = source.get(start..end)?;
    if source_range == current_symbol
        || (current_symbol_bare != current_symbol && source_range == current_symbol_bare)
    {
        return Some((start, end));
    }
    if current_symbol_bare != current_symbol {
        return None;
    }
    range_starts_with_sub_declaration_name(source_range, start, current_symbol).or_else(|| {
        range_contains_single_bare_function_call_name(source_range, start, current_symbol)
    })
}

fn workspace_edit_uri_key(uri: &str) -> String {
    #[cfg(windows)]
    {
        let mut bytes = uri.as_bytes().to_vec();
        if bytes.len() > "file:///c:".len()
            && uri.starts_with("file:///")
            && bytes[8].is_ascii_lowercase()
            && bytes[9] == b':'
        {
            bytes[8] = bytes[8].to_ascii_uppercase();
            return String::from_utf8(bytes).unwrap_or_else(|_| uri.to_string());
        }
    }
    uri.to_string()
}

#[cfg(feature = "workspace")]
// This edit collector has several independent range inputs so callers can use it for live and indexed documents.
#[allow(clippy::too_many_arguments)]
fn add_qualified_document_rename_edits<F>(
    grouped: &mut BTreeMap<String, Vec<Value>>,
    seen: &mut BTreeSet<String>,
    edit_uri: &str,
    source: &str,
    qualified_name: &str,
    package_len: usize,
    symbol_len: usize,
    new_name_bare: &str,
    offset_to_pos16: F,
) where
    F: Fn(usize) -> (u32, u32),
{
    if !source.contains(qualified_name) {
        return;
    }

    // Generation-bound lexical evidence built from the same immutable source
    // string this scan reads (#5003/#4964): classification and text can never
    // come from different generations, for live, indexed, and disk documents
    // alike.
    let region_index = SourceRegionIndex::build(source);

    let mut skipped_unproven_region = 0_usize;
    let mut skipped_boundary = 0_usize;

    for (match_start, _) in source.match_indices(qualified_name) {
        let name_start = match_start + package_len + "::".len();
        let name_end = name_start + symbol_len;
        if name_end > source.len() {
            continue;
        }

        // Whole candidate range — package, separator, and symbol — must be
        // proven `Code`. Ambiguous spans, recovery input, comments, POD,
        // literals, quote-likes, regex bodies, heredocs, and `__DATA__` all
        // fail closed: a textual `Pkg::name` shape is not evidence that it
        // refers to the renamed entity (#4964).
        if !matches!(
            region_index.classify_range(match_start, name_end),
            RangeClassification::Proven { kind: SourceRegionKind::Code }
        ) {
            skipped_unproven_region += 1;
            continue;
        }

        // Decode adjacent scalar values before applying the canonical Perl
        // identifier class. A raw UTF-8 continuation byte is not a character
        // boundary: it may be the tail of a Unicode package/identifier that
        // contains this ASCII-looking substring.
        //
        // A preceding `$`/`@`/`%` makes the match a sigiled *package variable*
        // that shares the sub's name (`$My::Pkg::target`, cf.
        // `$File::Find::name`) — a different entity, so the edit would rebind
        // a variable reference on textual coincidence alone. `&` is excluded
        // deliberately: `&My::Pkg::target` is a real call of the renamed sub.
        let before_ok = source[..match_start].chars().next_back().is_none_or(|ch| {
            !is_module_identifier_char(ch) && ch != ':' && ch != '\'' && !is_perl_sigil(ch)
        });
        let after_ok = source[name_end..]
            .chars()
            .next()
            .is_none_or(|ch| !is_module_identifier_char(ch) && ch != ':' && ch != '\'');
        if !before_ok || !after_ok {
            skipped_boundary += 1;
            continue;
        }

        let (start_line, start_char) = offset_to_pos16(name_start);
        let (end_line, end_char) = offset_to_pos16(name_end);
        let edit_key = format!("{edit_uri}:{start_line}:{start_char}:{end_line}:{end_char}");
        if !seen.insert(edit_key) {
            continue;
        }

        grouped.entry(edit_uri.to_string()).or_default().push(json!({
            "range": {
                "start": { "line": start_line, "character": start_char },
                "end": { "line": end_line, "character": end_char }
            },
            "newText": new_name_bare
        }));
    }

    if skipped_unproven_region > 0 {
        tracing::debug!(
            uri = %edit_uri,
            skipped_unproven_region,
            "qualified rename fallback skipped candidates whose region is not proven code (#4964)"
        );
    }
    if skipped_boundary > 0 {
        tracing::debug!(
            uri = %edit_uri,
            skipped_boundary,
            "qualified rename fallback skipped candidates failing boundary validation (#4964)"
        );
    }
}

impl LspServer {
    #[cfg(feature = "workspace")]
    fn package_rename_pilot_entity_id<Q: SemanticQueries>(
        queries: &Q,
        file_id: FileId,
        byte_offset: u32,
        symbol: &str,
    ) -> Option<EntityId> {
        queries
            .symbol_at(file_id, byte_offset)
            .and_then(|(_, occurrence)| occurrence.entity_id)
            .or_else(|| {
                let context = QueryContext::new(file_id, None, Some(byte_offset));
                queries.definitions(symbol, &context).first().map(|candidate| candidate.entity_id)
            })
    }

    #[cfg(feature = "workspace")]
    fn package_rename_pilot_edits_to_workspace_edit(
        workspace_index: &crate::workspace_index::WorkspaceIndex,
        edits: Vec<PlannedEdit>,
    ) -> Option<(Value, usize)> {
        if edits.is_empty() {
            return None;
        }

        let mut grouped: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        let mut edit_count = 0_usize;

        for edit in edits {
            // GA promotion (#1386): all PlannedEditCategory variants (Definition,
            // Reference, ImportList, ExportList, and any future #[non_exhaustive]
            // additions) are accepted here.  The anchor byte-range guard below
            // (start >= end || old_text mismatch) is the correctness safety valve
            // for every category — if the anchor resolves to the wrong text the
            // whole workspace edit is aborted rather than emitting a corrupt edit.
            let location = workspace_index
                .semantic_anchor_wire_location_for_file(edit.file_id, edit.anchor_id)?;
            let doc = workspace_index.document_store().get(&location.uri)?;
            let start = location.range.start.to_byte_offset(doc.text());
            let end = location.range.end.to_byte_offset(doc.text());
            if start >= end || doc.text().get(start..end)? != edit.old_text {
                return None;
            }

            grouped.entry(location.uri).or_default().push(json!({
                "range": {
                    "start": {
                        "line": location.range.start.line,
                        "character": location.range.start.character
                    },
                    "end": {
                        "line": location.range.end.line,
                        "character": location.range.end.character
                    }
                },
                "newText": edit.new_text
            }));
            edit_count += 1;
        }

        Some((json!({ "changes": grouped }), edit_count))
    }

    #[cfg(feature = "workspace")]
    fn package_rename_open_document_qualified_workspace_edit(
        &self,
        workspace_index: Option<&crate::workspace_index::WorkspaceIndex>,
        request_uri: &str,
        key: &crate::workspace_index::SymbolKey,
        new_name_bare: &str,
    ) -> Option<(Value, usize, &'static str)> {
        let mut grouped: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        let mut seen = BTreeSet::new();
        let qualified_name = format!("{}::{}", key.pkg, key.name);
        let package_len = key.pkg.as_ref().len();
        let symbol_len = key.name.as_ref().len();
        let documents = self.documents_guard();
        let request_doc = self.get_document(&documents, request_uri)?;
        let request_parsed = request_doc.current_parsed();
        let request_ast = request_parsed.as_ref().and_then(|p| p.ast())?;
        let request_edit_uri = workspace_edit_uri_key(request_uri);
        let mut live_document_keys = BTreeSet::new();
        let mut indexed_document_keys = BTreeSet::new();

        // Lexical evidence for the request document, derived from the same
        // text generation this scan reads (#4964).
        let request_region_index = SourceRegionIndex::build(&request_doc.text);

        let mut line_start = 0_usize;
        for line in request_doc.text.split_inclusive('\n') {
            if let Some((name_start, name_end)) =
                range_starts_with_sub_declaration_name(line, line_start, key.name.as_ref())
                && crate::declaration::current_package_at(request_ast, name_start)
                    == key.pkg.as_ref()
                && matches!(
                    request_region_index.classify_range(name_start, name_end),
                    RangeClassification::Proven { kind: SourceRegionKind::Code }
                )
            {
                let (start_line, start_char) = self.offset_to_pos16(request_doc, name_start);
                let (end_line, end_char) = self.offset_to_pos16(request_doc, name_end);
                let edit_key =
                    format!("{request_edit_uri}:{start_line}:{start_char}:{end_line}:{end_char}");
                seen.insert(edit_key);
                grouped.entry(request_edit_uri.clone()).or_default().push(json!({
                    "range": {
                        "start": { "line": start_line, "character": start_char },
                        "end": { "line": end_line, "character": end_char }
                    },
                    "newText": new_name_bare
                }));
                break;
            }
            line_start += line.len();
        }

        if grouped.is_empty() {
            return None;
        }

        for (uri, doc) in documents.iter() {
            live_document_keys.insert(self.normalize_uri_key(uri));
            let edit_uri = if self.normalize_uri_key(uri) == self.normalize_uri_key(request_uri) {
                request_edit_uri.clone()
            } else {
                workspace_edit_uri_key(uri)
            };
            add_qualified_document_rename_edits(
                &mut grouped,
                &mut seen,
                &edit_uri,
                &doc.text,
                &qualified_name,
                package_len,
                symbol_len,
                new_name_bare,
                |offset| self.offset_to_pos16(doc, offset),
            );
        }
        drop(documents);

        let mut used_indexed_document = false;
        if let Some(workspace_index) = workspace_index {
            for doc in workspace_index.document_store().all_documents() {
                let normalized_uri = self.normalize_uri_key(&doc.uri);
                indexed_document_keys.insert(normalized_uri.clone());
                if live_document_keys.contains(&normalized_uri) {
                    continue;
                }
                let edit_uri = workspace_edit_uri_key(&doc.uri);
                let edit_count_before: usize = grouped.values().map(Vec::len).sum();
                add_qualified_document_rename_edits(
                    &mut grouped,
                    &mut seen,
                    &edit_uri,
                    doc.text(),
                    &qualified_name,
                    package_len,
                    symbol_len,
                    new_name_bare,
                    |offset| doc.line_index.offset_to_position(offset),
                );
                let edit_count_after: usize = grouped.values().map(Vec::len).sum();
                if edit_count_after > edit_count_before {
                    used_indexed_document = true;
                }
            }
        }

        let mut used_disk_document = false;
        let scanned_document_count = live_document_keys.len() + indexed_document_keys.len();
        if grouped.values().map(Vec::len).sum::<usize>() <= 1 && scanned_document_count <= 8 {
            for root in self.package_rename_disk_scan_roots(request_uri) {
                let discovered_files =
                    super::super::file_discovery::discover_perl_files(&root).files;
                if discovered_files.len() > 512 {
                    continue;
                }
                for path in discovered_files {
                    let Ok(uri) = perl_uri::fs_path_to_uri(&path) else {
                        continue;
                    };
                    let normalized_uri = self.normalize_uri_key(&uri);
                    if live_document_keys.contains(&normalized_uri)
                        || indexed_document_keys.contains(&normalized_uri)
                    {
                        continue;
                    }
                    let Ok(text) = crate::util::read_text_file_with_encoding(&path) else {
                        continue;
                    };
                    let edit_uri = workspace_edit_uri_key(&uri);
                    let edit_count_before: usize = grouped.values().map(Vec::len).sum();
                    add_qualified_document_rename_edits(
                        &mut grouped,
                        &mut seen,
                        &edit_uri,
                        &text,
                        &qualified_name,
                        package_len,
                        symbol_len,
                        new_name_bare,
                        |offset| perl_position_tracking::offset_to_utf16_line_col(&text, offset),
                    );
                    let edit_count_after: usize = grouped.values().map(Vec::len).sum();
                    if edit_count_after > edit_count_before {
                        used_disk_document = true;
                    }
                }
            }
        }

        let edit_count: usize = grouped.values().map(Vec::len).sum();
        if edit_count <= 1 {
            return None;
        }

        let fallback_state = if used_disk_document {
            "workspace_disk"
        } else if used_indexed_document {
            "workspace_index"
        } else {
            "current_source"
        };
        Some((json!({ "changes": grouped }), edit_count, fallback_state))
    }

    #[cfg(feature = "workspace")]
    fn package_rename_disk_scan_roots(&self, request_uri: &str) -> Vec<std::path::PathBuf> {
        let mut roots = Vec::new();
        {
            let folders = self.workspace_folders.lock();
            if let Some(folder) = best_workspace_folder_for_doc(&folders, request_uri)
                && let Some(path) = workspace_folder_path(folder)
            {
                roots.push(path);
            }
        }
        if roots.is_empty()
            && let Some(path) = self.root_path.lock().clone()
        {
            roots.push(path);
        }
        roots
    }

    #[cfg(feature = "workspace")]
    fn package_rename_live_pilot_workspace_edit(
        &self,
        workspace_index: &crate::workspace_index::WorkspaceIndex,
        uri: &str,
        byte_offset: usize,
        symbol: &str,
        new_name_bare: &str,
    ) -> Option<Result<(Value, usize), PackageRenamePilotBlocker>> {
        // Sample after the rename readiness wait and before semantic queries; do
        // not call while holding `documents_guard()` (#5016 / #6199 deadlock lesson).
        if self.workspace_index_stale_for_document(uri) {
            return None;
        }
        let byte_offset = u32::try_from(byte_offset).ok()?;
        workspace_index
            .with_semantic_queries_for_uri(uri, |file_id, queries| {
                let entity_id =
                    Self::package_rename_pilot_entity_id(&queries, file_id, byte_offset, symbol)?;
                let outcome = rename_package_pilot_proof(true, &queries, entity_id, new_name_bare);
                match outcome.result {
                    RenamePackagePilotResult::Eligible { edits } => {
                        Self::package_rename_pilot_edits_to_workspace_edit(workspace_index, edits)
                            .map(Ok)
                    }
                    RenamePackagePilotResult::Ineligible {
                        reason: RenamePackagePilotIneligibleReason::EmptyPlan,
                        ..
                    } => None,
                    // #18762: carry the blockers out with the reason so the
                    // handler can surface them; the bare reason alone names
                    // nothing the user can act on.
                    RenamePackagePilotResult::Ineligible { reason, blockers, .. } => {
                        Some(Err(PackageRenamePilotBlocker {
                            reason,
                            blocker_descriptions: blockers
                                .iter()
                                .map(|blocker| blocker.description.clone())
                                .collect(),
                        }))
                    }
                    _ => None,
                }
            })
            .flatten()
    }

    fn record_rename_provider_decision_trace(
        &self,
        uri: Option<&str>,
        symbol: Option<&str>,
        reason: &'static str,
        edit_count: usize,
        fallback_state: &'static str,
    ) {
        self.record_provider_decision_trace(
            "rename",
            &json!({
                "provider": "rename",
                "provider_action": "textDocument/rename",
                "decision": if edit_count > 0 { "acted" } else { "fallback" },
                "reason": reason,
                "uri": uri,
                "symbol": symbol,
                "live_provider_edit_count": edit_count,
                "fallback_state": fallback_state,
                "claim_boundary": "package-local compiler facts require exact live guardrails; broader compiler-backed refactor facts remain gated by receipt proof"
            }),
        );
    }

    /// Refuse `prepareRename` and record why, so an explanation asked for
    /// afterwards gives this refusal instead of the previous rename's outcome.
    fn prepare_rename_refused(&self, uri: &str, reason: &'static str) -> Option<Value> {
        self.record_provider_decision_trace(
            "rename",
            &json!({
                "provider": "rename",
                "provider_action": "textDocument/prepareRename",
                "decision": "fallback",
                "reason": reason,
                "uri": uri,
                "live_provider_edit_count": 0,
                "fallback_state": "no_edit",
                "claim_boundary": "records a rename refused before a new name was requested"
            }),
        );
        Some(Value::Null)
    }

    /// Record a rename whose path left no trace of its own.
    fn record_untraced_rename_outcome(
        &self,
        uri: Option<&str>,
        result: &Result<Option<Value>, JsonRpcError>,
    ) {
        if self.provider_decision_traces.lock().contains_key("rename") {
            return;
        }
        match result {
            Ok(None | Some(Value::Null)) => {
                self.record_rename_provider_decision_trace(uri, None, "no_safe_edit", 0, "no_edit");
            }
            Ok(Some(_)) => {}
            Err(error) => self.record_provider_decision_trace(
                "rename",
                &json!({
                    "provider": "rename",
                    "provider_action": "textDocument/rename",
                    "decision": "fallback",
                    "reason": "provider_error",
                    "uri": uri,
                    "live_provider_edit_count": 0,
                    "fallback_state": "provider_error",
                    "provider_error": { "code": error.code, "message": error.message },
                    "claim_boundary": "records a failed rename request; no edit was returned"
                }),
            ),
        }
    }

    /// Record a rename refused for its new name, so an explanation asked for
    /// afterwards gives that reason instead of the previous rename's outcome.
    fn record_invalid_rename_target_trace(&self, uri: &str, error: &JsonRpcError) {
        self.record_provider_decision_trace(
            "rename",
            &json!({
                "provider": "rename",
                "provider_action": "textDocument/rename",
                "decision": "blocked",
                "reason": "invalid_new_name",
                "uri": uri,
                "live_provider_edit_count": 0,
                "fallback_state": "no_edit",
                "provider_error": { "code": error.code, "message": error.message },
                "claim_boundary": "records a rename refused before any edit was planned"
            }),
        );
    }

    fn token_byte_span_in_line(line: &str, offset: usize) -> Option<(usize, usize)> {
        let is_ident_char = |ch: char| ch.is_alphanumeric() || ch == '_';
        let clamped_offset = offset.min(line.len());

        let mut probe = None;
        let mut previous = None;
        for (idx, ch) in line.char_indices() {
            let end = idx + ch.len_utf8();
            if idx <= clamped_offset && clamped_offset < end {
                probe = Some((idx, ch));
                break;
            }
            if idx >= clamped_offset {
                break;
            }
            previous = Some((idx, ch));
        }

        if probe.is_none()
            && let Some((idx, ch)) = previous
            && idx + ch.len_utf8() == clamped_offset
        {
            probe = Some((idx, ch));
        }

        let (probe_idx, probe_char) = probe?;
        if !is_ident_char(probe_char) {
            return None;
        }

        let mut start = probe_idx;
        while start > 0 {
            let prefix = &line[..start];
            let Some((prev_idx, prev_char)) = prefix.char_indices().next_back() else {
                break;
            };
            if !is_ident_char(prev_char) {
                break;
            }
            start = prev_idx;
        }

        let mut end = probe_idx + probe_char.len_utf8();
        while end < line.len() {
            let suffix = &line[end..];
            let Some(next_char) = suffix.chars().next() else {
                break;
            };
            if !is_ident_char(next_char) {
                break;
            }
            end += next_char.len_utf8();
        }

        Some((start, end))
    }

    fn generated_accessor_prefix_matches(prefix: &str) -> bool {
        let mut rest = prefix.trim_start();

        if let Some(after_paren) = rest.strip_prefix('(') {
            rest = after_paren.trim_start();
        }

        if let Some(after_quote) = rest.strip_prefix(['\'', '"']) {
            rest = after_quote.trim_start();
        }

        if let Some(after_plus) = rest.strip_prefix('+') {
            rest = after_plus.trim_start();
        }

        if let Some(after_quote) = rest.strip_prefix(['\'', '"']) {
            rest = after_quote.trim_start();
        }

        rest.is_empty()
    }

    fn generated_accessor_arrow_follows(suffix: &str) -> bool {
        let mut rest = suffix.trim_start();
        if let Some(quote) = rest.chars().next().filter(|ch| matches!(ch, '\'' | '"')) {
            rest = rest[quote.len_utf8()..].trim_start();
        }
        if let Some(after_paren) = rest.strip_prefix(')') {
            rest = after_paren.trim_start();
        }
        rest.starts_with("=>")
    }

    fn has_generated_accessor_marker_before(line: &str, token_start: usize) -> bool {
        let mut search_from = 0;

        while let Some(relative_idx) = line[search_from..token_start].find("has") {
            let idx = search_from + relative_idx;
            let after_idx = idx + "has".len();
            let before_is_boundary = idx == 0
                || line[..idx]
                    .chars()
                    .next_back()
                    .is_none_or(|ch| !ch.is_alphanumeric() && ch != '_');
            if before_is_boundary
                && Self::generated_accessor_prefix_matches(&line[after_idx..token_start])
            {
                return true;
            }
            search_from = after_idx;
        }

        false
    }

    fn offset_is_generated_accessor_declaration(source: &str, offset: usize) -> bool {
        let clamped_offset = offset.min(source.len());
        let line_start = if clamped_offset == 0 {
            0
        } else {
            source[..clamped_offset].rfind('\n').map_or(0, |p| p + 1)
        };
        let line_end =
            source[clamped_offset..].find('\n').map_or(source.len(), |p| clamped_offset + p);
        let Some(line) = source.get(line_start..line_end) else {
            return false;
        };
        let relative_offset = clamped_offset.saturating_sub(line_start);
        let Some((token_start, token_end)) = Self::token_byte_span_in_line(line, relative_offset)
        else {
            return false;
        };

        if !Self::has_generated_accessor_marker_before(line, token_start) {
            return false;
        }

        Self::generated_accessor_arrow_follows(&line[token_end..])
    }

    fn rename_blocked_at(doc: &crate::state::DocumentState, offset: usize) -> bool {
        Self::offset_is_generated_accessor_declaration(&doc.text, offset)
            || Self::offset_is_inside_quoted_string(&doc.text, offset)
            || {
                let regions = SourceRegionIndex::build(&doc.text);
                let is_comment_region = |probe| {
                    matches!(
                        regions.classify_offset(probe).proven_kind(),
                        Some(
                            SourceRegionKind::LineComment
                                | SourceRegionKind::Pod
                                | SourceRegionKind::DataSection
                        )
                    )
                };
                // Token selection also accepts a cursor just after the word,
                // including EOF, where there is no source byte to classify.
                is_comment_region(offset)
                    || Self::token_span_at(&doc.text, offset)
                        .is_some_and(|(start, _)| is_comment_region(start))
            }
    }

    /// True when the cursor is not on a symbol this provider will rename.
    ///
    /// Two distinct reasons land here, and both must refuse:
    ///
    /// * **It names a package.** Package rename is not implemented —
    ///   [`build_rename_edit`] declines every non-[`SymKind::Sub`] key, and no
    ///   same-file path produces an edit for a `package` declaration.
    /// * **It names a token other than the symbol that would be edited.** For a
    ///   qualified name the resolver answers with the *callable*, whatever the
    ///   cursor is on, so renaming from any other component silently edits a
    ///   symbol the user never pointed at.
    ///
    /// The second is the more dangerous: it is a wrong-symbol edit reported as
    /// success, which is worse than the empty edit #9827 is about — the empty
    /// one at least leaves the source intact. `prepareRename` refuses these
    /// positions up front, and the rename handler asks the same question so a
    /// client that skips `prepareRename` cannot get the wrong edit either.
    ///
    /// [`build_rename_edit`]: crate::features::workspace_rename
    /// [`SymKind::Sub`]: perl_parser::index::SymKind::Sub
    fn rename_must_refuse_at(doc: &crate::state::DocumentState, offset: usize) -> bool {
        let parsed = doc.current_parsed();
        let Some(ast) = parsed.as_ref().and_then(|p| p.ast()) else {
            return false;
        };

        // A `package Foo;` / `package Foo { ... }` / `class Foo { ... }`
        // declaration name. The cursor
        // classifier below does not resolve a declaration name to a symbol, so
        // this reads the declaration's own `name_span`, which the AST carries
        // precisely for cursor-accurate LSP navigation.
        if Self::offset_is_in_package_name_span(ast, offset) {
            return true;
        }

        let current_pkg = crate::declaration::current_package_at(ast, offset);
        let resolved =
            crate::declaration::symbol_at_cursor_with_source(ast, offset, current_pkg, &doc.text);

        // A module name that does resolve to a package key — `use Foo::Bar;`.
        if resolved
            .as_ref()
            .is_some_and(|key| matches!(key.kind, perl_parser::index::SymKind::Pack))
        {
            return true;
        }

        // Otherwise ask the question `references.rs` asks, through the predicate
        // the two now share (#14757): is the cursor on the token that names the
        // symbol we are about to act on? A package prefix and an arrow receiver
        // both resolve to a callable the cursor is not on, and renaming from
        // either would edit a symbol the user never pointed at.
        super::navigation::cursor_is_off_named_symbol(
            &doc.text,
            offset,
            resolved.as_ref().map(|key| &*key.name),
        )
    }

    /// True when `offset` falls inside the name of a `package` or `class`
    /// declaration.
    ///
    /// A native `class Foo { ... }` name is a package name for rename
    /// purposes: class rename is no more implemented than package rename,
    /// so it must refuse at `prepareRename` exactly as `package Foo;` does
    /// instead of offering a rename box that `rename` then answers `null`.
    ///
    /// Descends only into subtrees that actually span `offset`, matching
    /// `current_package_at` and `find_node_at_offset`. Without that bound this
    /// would walk every node in the document on every `prepareRename`, where
    /// the cursor is usually nowhere near a `package` declaration.
    fn offset_is_in_package_name_span(ast: &perl_parser_core::Node, offset: usize) -> bool {
        if offset < ast.location.start || offset > ast.location.end {
            return false;
        }
        if let perl_parser_core::NodeKind::Package { name_span, .. } = &ast.kind
            && name_span.start <= offset
            && offset <= name_span.end
        {
            return true;
        }
        if let perl_parser_core::NodeKind::Class { name_span: Some(name_span), .. } = &ast.kind
            && name_span.start <= offset
            && offset <= name_span.end
        {
            return true;
        }
        crate::declaration::get_node_children(ast)
            .into_iter()
            .any(|child| Self::offset_is_in_package_name_span(child, offset))
    }

    /// The `textDocument/rename` response for a position the server will not edit.
    ///
    /// `rename` is a request, so every path owes the client exactly one response,
    /// and only `result: null` means "unavailable":
    ///
    /// - `Ok(None)` sends *no response at all* — `dispatch/response.rs` treats it
    ///   as a notification, so a client that sent an id waits until it times out.
    /// - An empty `WorkspaceEdit` (`{"changes": {}}`, or `{"documentChanges": []}`
    ///   once `to_workspace_edit_format` converts it) is a *successful* refactor
    ///   that changed nothing. Editors show no error and no diagnostic; the
    ///   interaction silently evaporates.
    ///
    /// Blocker paths must therefore route here rather than fabricating an empty
    /// successful edit. See #9827.
    fn rename_unavailable() -> Result<Option<Value>, JsonRpcError> {
        Ok(Some(Value::Null))
    }

    fn scoped_lexical_rename_edits(
        &self,
        doc: &crate::state::DocumentState,
        ast: &perl_parser_core::Node,
        offset: usize,
        normalized_name: &str,
    ) -> Option<Vec<Value>> {
        if normalized_name.chars().next().is_none_or(|c| !is_perl_sigil(c)) {
            return None;
        }

        let provider = RenameProvider::new(ast, doc.text_arc.to_string());
        let result = provider.scoped_rename(
            offset,
            strip_perl_sigil(normalized_name),
            &RenameOptions::default(),
        );
        if !result.is_valid || result.edits.is_empty() {
            return None;
        }
        let lexical_declaration_edit_count =
            result.edits.iter().filter(|edit| self.is_lexical_declaration_edit(doc, edit)).count();
        if lexical_declaration_edit_count != 1 {
            return None;
        }

        Some(
            result
                .edits
                .iter()
                .map(|edit| self.rename_edit_to_lsp_text_edit(doc, edit, normalized_name))
                .collect(),
        )
    }

    fn scoped_main_sub_rename_edits(
        &self,
        doc: &crate::state::DocumentState,
        ast: &perl_parser_core::Node,
        offset: usize,
        current_symbol: &str,
        normalized_name: &str,
    ) -> Option<Vec<Value>> {
        if normalized_name.chars().next().is_some_and(is_perl_sigil) {
            return None;
        }
        if crate::declaration::current_package_at(ast, offset) != "main" {
            return None;
        }

        let provider = RenameProvider::new(ast, doc.text_arc.to_string());
        let result = provider.scoped_rename(
            offset,
            strip_perl_sigil(normalized_name),
            &RenameOptions::default(),
        );
        if !result.is_valid || result.edits.is_empty() {
            return None;
        }

        let mut edits = Vec::new();
        let mut has_sub_declaration_edit = false;
        for edit in &result.edits {
            if crate::declaration::current_package_at(ast, edit.location.start) != "main" {
                return None;
            }
            let (start, end) = same_file_rename_span(
                &doc.text,
                edit.location.start,
                edit.location.end,
                current_symbol,
                current_symbol,
            )?;
            let narrowed = RenameEdit {
                location: perl_parser_core::SourceLocation { start, end },
                new_text: edit.new_text.clone(),
            };
            if sub_declaration_keyword_before(&doc.text, start) {
                has_sub_declaration_edit = true;
            }
            edits.push(self.rename_edit_to_lsp_text_edit(doc, &narrowed, normalized_name));
        }

        has_sub_declaration_edit.then_some(edits)
    }

    fn is_lexical_declaration_edit(
        &self,
        doc: &crate::state::DocumentState,
        edit: &RenameEdit,
    ) -> bool {
        if edit.location.start == 0 || edit.location.start > doc.text.len() {
            return false;
        }
        let Some(prefix) = doc.text.get(..edit.location.start) else {
            return false;
        };
        let Some(previous) = prefix.chars().next_back() else {
            return false;
        };
        if !is_perl_sigil(previous) {
            return false;
        }
        lexical_declaration_keyword_before(&doc.text, edit.location.start - previous.len_utf8())
    }

    fn rename_edit_to_lsp_text_edit(
        &self,
        doc: &crate::state::DocumentState,
        edit: &RenameEdit,
        normalized_name: &str,
    ) -> Value {
        let mut start = edit.location.start;
        let mut new_text = edit.new_text.clone();

        if start > 0
            && let Some(prefix) = doc.text.get(..start)
            && let Some(previous) = prefix.chars().next_back()
            && is_perl_sigil(previous)
        {
            start = start.saturating_sub(previous.len_utf8());
            // An aggregate's scalar element accesses retain their own `$`
            // sigil; using the declaration's `@` or `%` would create a slice.
            new_text = format!("{previous}{}", strip_perl_sigil(normalized_name));
        }

        let (start_line, start_char) = self.offset_to_pos16(doc, start);
        let (end_line, end_char) = self.offset_to_pos16(doc, edit.location.end);

        json!({
            "range": {
                "start": { "line": start_line, "character": start_char },
                "end": { "line": end_line, "character": end_char }
            },
            "newText": new_text
        })
    }

    fn token_span_at(content: &str, offset: usize) -> Option<(usize, usize)> {
        // Build (byte_offset, char) pairs so all index arithmetic stays in byte space.
        // Callers receive a byte offset from pos16_to_offset and the returned
        // (start, end) are passed to offset_to_pos16, which also expects byte offsets.
        let pairs: Vec<(usize, char)> = content.char_indices().collect();
        if pairs.is_empty() {
            return None;
        }

        let is_ident_char = |ch: char| ch.is_alphanumeric() || ch == '_';
        let is_sigil = |ch: char| ch == '$' || ch == '@' || ch == '%';

        // Map the byte offset to a char-index in pairs via binary search.
        // partition_point returns the first index where byte_offset >= offset.
        let ci = pairs.partition_point(|(b, _)| *b < offset);
        // Clamp to last valid index.
        let ci = ci.min(pairs.len().saturating_sub(1));

        // Allow cursor-at-end and cursor-next-to-token positions by probing the
        // previous character when needed.
        let mut probe = ci;
        let at_logical_end = offset >= content.len()
            || (ci == pairs.len().saturating_sub(1) && offset > pairs[ci].0);
        if at_logical_end
            || (!is_ident_char(pairs[probe].1)
                && !is_sigil(pairs[probe].1)
                && probe > 0
                && (is_ident_char(pairs[probe - 1].1) || is_sigil(pairs[probe - 1].1)))
        {
            probe = probe.saturating_sub(1);
        }

        if !is_ident_char(pairs[probe].1) && !is_sigil(pairs[probe].1) {
            return None;
        }

        // Skip from sigil to identifier body when the cursor is on sigil.
        let mut start = probe;
        if is_sigil(pairs[start].1) && start + 1 < pairs.len() && is_ident_char(pairs[start + 1].1)
        {
            start += 1;
        }

        while start > 0 && is_ident_char(pairs[start - 1].1) {
            start -= 1;
        }
        if start > 0 && is_sigil(pairs[start - 1].1) {
            start -= 1;
        }

        let mut end = start;
        if is_sigil(pairs[end].1) {
            end += 1;
        }
        while end < pairs.len() && is_ident_char(pairs[end].1) {
            end += 1;
        }

        // Require at least one identifier character so we don't rename standalone sigils.
        let body_start = if is_sigil(pairs[start].1) { start + 1 } else { start };
        if body_start >= end {
            return None;
        }

        // Convert char indices back to byte offsets for the return value.
        let start_byte = pairs[start].0;
        let end_byte = if end < pairs.len() { pairs[end].0 } else { content.len() };

        Some((start_byte, end_byte))
    }

    /// Extend a bare token span across `::` package separators.
    ///
    /// [`Self::token_span_at`] stops at the first non-identifier character, so a
    /// cursor on an identifier segment of `Foo::Bar` yields only that segment
    /// (`Foo` or `Bar`). The semantic definition lookup resolves full canonical
    /// package names by `ExactQualified` rank, so package previews must
    /// hand it the whole qualified span; a truncated segment resolves no entity
    /// and the receipt falls back to `compiler_missing` even though the
    /// compiler facts are present (#16644).
    ///
    /// A leading sigil stays part of the span (token behavior), and legacy
    /// `'` package separators are deliberately not followed by this helper.
    pub(crate) fn qualified_symbol_span_at(content: &str, offset: usize) -> Option<(usize, usize)> {
        let (mut start, mut end) = Self::token_span_at(content, offset)?;
        let is_ident_char = |ch: char| ch.is_alphanumeric() || ch == '_';

        // Forward: swallow `::` + segment repeatedly (`Foo::Bar::Baz`).
        while let Some(rest) = content.get(end..) {
            if !rest.starts_with("::") {
                break;
            }
            let Some(segment) = content.get(end + 2..) else { break };
            let Some(first) = segment.chars().next() else { break };
            if !is_ident_char(first) {
                break;
            }
            let mut segment_end = end + 2 + first.len_utf8();
            for ch in segment.chars().skip(1) {
                if !is_ident_char(ch) {
                    break;
                }
                segment_end += ch.len_utf8();
            }
            end = segment_end;
        }

        // Backward: swallow a preceding segment + `::` (`Bar` in `Foo::Bar`).
        while let Some(prefix) = content.get(..start) {
            if !prefix.ends_with("::") {
                break;
            }
            let Some(before) = prefix.get(..prefix.len() - 2) else { break };
            let mut segment_start = before.len();
            let mut saw_segment = false;
            for (idx, ch) in before.char_indices().rev() {
                if !is_ident_char(ch) {
                    break;
                }
                segment_start = idx;
                saw_segment = true;
            }
            if !saw_segment {
                break;
            }
            start = segment_start;
        }

        // Keep a directly attached sigil so a qualified variable reports like a
        // bare one (`$Foo::Bar::BAZ`, matching `$CONFIG`).
        if let Some(prefix) = content.get(..start)
            && let Some(last) = prefix.chars().next_back()
            && (last == '$' || last == '@' || last == '%')
        {
            start -= last.len_utf8();
        }

        Some((start, end))
    }

    fn offset_is_inside_quoted_string(content: &str, offset: usize) -> bool {
        let mut in_single = false;
        let mut in_double = false;
        let mut escaped = false;
        let mut in_comment = false;

        for (byte_offset, ch) in content.char_indices() {
            if byte_offset >= offset {
                break;
            }

            if in_comment {
                if ch == '\n' {
                    in_comment = false;
                }
                continue;
            }

            if escaped {
                escaped = false;
                continue;
            }

            if in_single {
                match ch {
                    '\\' => escaped = true,
                    '\'' => in_single = false,
                    _ => {}
                }
                continue;
            }

            if in_double {
                match ch {
                    '\\' => escaped = true,
                    '"' => in_double = false,
                    _ => {}
                }
                continue;
            }

            match ch {
                '#' => in_comment = true,
                '\'' => in_single = true,
                '"' => in_double = true,
                _ => {}
            }
        }

        in_single || in_double
    }

    /// Normalize a rename target against the current symbol, validating the sigil and identifier.
    ///
    /// If `current_symbol` starts with a sigil, the returned name is sigil-prefixed.
    /// If `requested_name` is missing its sigil, the current symbol's sigil is applied.
    /// If `requested_name` has a mismatching sigil, this returns an error.
    fn normalize_rename_target(
        &self,
        current_symbol: Option<&str>,
        requested_name: &str,
    ) -> Result<String, JsonRpcError> {
        if requested_name.is_empty() {
            return Err(JsonRpcError {
                code: -32602,
                message: "Invalid identifier: empty rename target".to_string(),
                data: None,
            });
        }

        let current_sigil =
            current_symbol.and_then(|symbol| symbol.chars().next()).filter(|c| is_perl_sigil(*c));

        match current_sigil {
            Some(sigil) => {
                let mut requested_chars = requested_name.chars();
                let requested_first = requested_chars.next();
                let bare_name = if let Some(first) = requested_first {
                    if is_perl_sigil(first) {
                        if first != sigil {
                            return Err(JsonRpcError {
                                code: -32602,
                                message: format!(
                                    "Invalid identifier: sigil '{}' does not match '{}'",
                                    first, sigil
                                ),
                                data: None,
                            });
                        }
                        requested_chars.collect::<String>()
                    } else {
                        requested_name.to_string()
                    }
                } else {
                    String::new()
                };

                if !self.is_valid_identifier(&bare_name) {
                    return Err(JsonRpcError {
                        code: -32602,
                        message: format!("Invalid identifier: {}", requested_name),
                        data: None,
                    });
                }

                Ok(format!("{}{}", sigil, bare_name))
            }
            None => {
                if !self.is_valid_identifier(requested_name) {
                    return Err(JsonRpcError {
                        code: -32602,
                        message: format!("Invalid identifier: {}", requested_name),
                        data: None,
                    });
                }
                // Non-sigiled targets are subroutine or package names.
                // Renaming them to a reserved keyword would create a syntax error (`sub if {}`).
                if is_rename_keyword(requested_name) {
                    return Err(JsonRpcError {
                        code: -32602,
                        message: format!(
                            "'{}' is a reserved Perl keyword; subroutine names cannot be keywords",
                            requested_name
                        ),
                        data: None,
                    });
                }
                Ok(requested_name.to_string())
            }
        }
    }

    /// Handle textDocument/prepareRename request
    pub(crate) fn handle_prepare_rename(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        // Gate unadvertised feature
        if !self.advertised_features.lock().rename {
            return Err(crate::protocol::method_not_advertised());
        }

        // A request with no `params` is malformed, not a position that cannot be
        // renamed. `req_uri` and `req_position` below already answer `-32602` for
        // the fields they read; without this, an absent `params` object skipped
        // them and fell through to the `null` at the end of this function — the
        // same conflation `handle_rename_workspace_inner` rejects.
        let Some(params) = params else {
            return Err(crate::protocol::invalid_params("Missing required parameter: params"));
        };

        {
            let uri = req_uri(&params)?;
            let (line, character) = req_position(&params)?;

            let documents = self.documents_guard();
            if let Some(doc) = self.get_document(&documents, uri)
                && doc.current_parsed().is_some_and(|p| p.ast().is_some())
            {
                let offset = self.pos16_to_offset(doc, line, character);
                if Self::rename_blocked_at(doc, offset) {
                    return Ok(self.prepare_rename_refused(uri, "blocked_context"));
                }
                // `rename` cannot edit a package/module name, so do not present a
                // rename box the user's Enter will not act on (#9827).
                if Self::rename_must_refuse_at(doc, offset) {
                    return Ok(self.prepare_rename_refused(uri, "unsupported_rename_target"));
                }

                // Get the token at the current position
                let token = self.get_token_at_position(&doc.text, offset);
                if !token.is_empty()
                    && (token.starts_with('$')
                        || token.starts_with('@')
                        || token.starts_with('%')
                        || token.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_'))
                {
                    // When client declares PrepareSupportDefaultBehavior::Identifier (1),
                    // delegate word-selection to the client for plain identifiers.
                    // Sigiled tokens ($foo, @bar, %baz) always use {range, placeholder}
                    // so the client highlights the full sigil-inclusive token.
                    let is_sigiled =
                        token.starts_with('$') || token.starts_with('@') || token.starts_with('%');
                    if !is_sigiled && is_rename_keyword(&token) {
                        return Ok(self.prepare_rename_refused(uri, "unsupported_rename_target"));
                    }
                    let prefers_default_behavior =
                        self.client_capabilities.lock().prepare_support_default_behavior == 1;
                    if prefers_default_behavior && !is_sigiled {
                        return Ok(Some(json!({ "defaultBehavior": true })));
                    }

                    // Find the token bounds
                    let (start_offset, end_offset) = self.get_token_bounds(&doc.text, offset);
                    let (start_line, start_char) = self.offset_to_pos16(doc, start_offset);
                    let (end_line, end_char) = self.offset_to_pos16(doc, end_offset);

                    // Return the range and placeholder text
                    return Ok(Some(json!({
                        "range": {
                            "start": {
                                "line": start_line,
                                "character": start_char
                            },
                            "end": {
                                "line": end_line,
                                "character": end_char
                            }
                        },
                        "placeholder": token
                    })));
                }
            }

            // Return null if rename is not possible at this position
            Ok(self.prepare_rename_refused(uri, "no_rename_target"))
        }
    }

    /// Cancellation-aware wrapper for `textDocument/rename`.
    ///
    /// Polls the cancellation token before the multi-step workspace rename
    /// pipeline (symbol resolution, index access, cross-file edit planning)
    /// so a `$/cancelRequest` issued while the handler is waiting on the
    /// documents lock or the workspace index is observed promptly. Returns
    /// `REQUEST_CANCELLED` (code -32800) when cancelled.
    pub(crate) fn handle_rename_workspace_cancellable(
        &self,
        params: Option<Value>,
        request_id: Option<&Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        let typed_id = request_id.and_then(JsonRpcId::try_from_value);
        let _cleanup_guard = RequestCleanupGuard::from_ref(typed_id.as_ref());

        if let Some(ref tid) = typed_id {
            let token = GLOBAL_CANCELLATION_REGISTRY.get_token(tid).unwrap_or_else(|| {
                let token =
                    PerlLspCancellationToken::new(tid.clone(), "textDocument/rename".into());
                let _ = GLOBAL_CANCELLATION_REGISTRY.register_token(token.clone());
                token
            });
            if token.is_cancelled_relaxed() {
                return Err(JsonRpcError {
                    code: REQUEST_CANCELLED,
                    message: "Request cancelled - rename provider".to_string(),
                    data: None,
                });
            }
        }

        self.handle_rename_workspace(params)
    }

    /// Handle textDocument/rename and leave a trace of how it ended.
    pub(crate) fn handle_rename_workspace(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        // Drop the previous rename's trace first: some paths below return without
        // recording one, and an explanation must not describe an older request.
        self.provider_decision_traces.lock().remove("rename");
        let uri = params
            .as_ref()
            .and_then(|params| params.pointer("/textDocument/uri"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let result = self.rename_workspace_edit(params);
        self.record_untraced_rename_outcome(uri.as_deref(), &result);
        result
    }

    /// Plan the textDocument/rename edit with workspace support
    ///
    /// Uses routing helper for lifecycle-aware behavior:
    /// - **Ready state**: Full workspace rename across all indexed files
    /// - **Building/Degraded state**: Same-file rename only with warning log
    fn rename_workspace_edit(&self, params: Option<Value>) -> Result<Option<Value>, JsonRpcError> {
        // Gate unadvertised feature
        if !self.advertised_features.lock().rename {
            return Err(crate::protocol::method_not_advertised());
        }

        self.handle_rename_workspace_scoped(params, true)
    }

    pub(crate) fn handle_rename_workspace_for_receipt_noise(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        self.handle_rename_workspace_scoped(params, false)
    }

    /// Keep a file-local `my`/`state` rename to its own binding (#18175).
    ///
    /// The rename tiers match such a variable by name, so they also edit
    /// same-named variables in other subs, nested blocks and closures, but not
    /// those variables' declarations, which breaks the code. When the cursor
    /// names a file-local lexical, edits outside its binding's extent, in
    /// other files, or on an occurrence that a shadowing binding owns are
    /// dropped. If an occurrence the binding is known to own would then be
    /// left unrenamed, the rename is refused rather than applied partially.
    fn handle_rename_workspace_scoped(
        &self,
        params: Option<Value>,
        package_local_live_pilot_enabled: bool,
    ) -> Result<Option<Value>, JsonRpcError> {
        #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
        let lexical_scope =
            params.as_ref().and_then(|params| self.file_local_lexical_scope(params));
        #[allow(unused_mut)]
        let mut outcome =
            self.handle_rename_workspace_inner(params, package_local_live_pilot_enabled)?;
        #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
        if let Some(scope) = lexical_scope.as_ref()
            && let Some(edit) = outcome.as_mut()
            && edit.is_object()
        {
            let mut kept_starts = Vec::new();
            let mut keep = |uri: &str, text_edit: &Value| -> bool {
                let start_byte = (|| {
                    let start = text_edit.get("range")?.get("start")?;
                    let line = u32::try_from(start.get("line")?.as_u64()?).ok()?;
                    let character = u32::try_from(start.get("character")?.as_u64()?).ok()?;
                    Some(self.pos16_to_offset(&scope.doc, line, character))
                })();
                let Some(start_byte) = start_byte else { return false };
                let kept = scope.owns(uri, start_byte);
                if kept {
                    kept_starts.push(start_byte);
                }
                kept
            };
            if let Some(Value::Object(changes)) = edit.get_mut("changes") {
                for (uri, edits) in changes.iter_mut() {
                    if let Value::Array(edits) = edits {
                        edits.retain(|text_edit| keep(uri, text_edit));
                    }
                }
                changes.retain(|_, edits| edits.as_array().is_none_or(|edits| !edits.is_empty()));
            }
            if let Some(Value::Array(document_changes)) = edit.get_mut("documentChanges") {
                for change in document_changes.iter_mut() {
                    let Some(uri) = change
                        .get("textDocument")
                        .and_then(|document| document.get("uri"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                    else {
                        continue;
                    };
                    if let Some(Value::Array(edits)) = change.get_mut("edits") {
                        edits.retain(|text_edit| keep(&uri, text_edit));
                    }
                }
                document_changes.retain(|change| {
                    change
                        .get("edits")
                        .and_then(Value::as_array)
                        .is_none_or(|edits| !edits.is_empty())
                });
            }
            let complete = scope
                .own
                .iter()
                .all(|(start, end)| kept_starts.iter().any(|kept| kept >= start && kept < end));
            if !complete {
                return Err(JsonRpcError {
                    code: REQUEST_FAILED,
                    message: "Cannot rename this variable safely: some of its uses could not \
                              be matched to the rename"
                        .to_string(),
                    data: None,
                });
            }
        }
        Ok(outcome)
    }

    fn workspace_edit_change_count(workspace_edit: &Value) -> usize {
        workspace_edit
            .get("changes")
            .and_then(Value::as_object)
            .map(|changes| changes.values().filter_map(Value::as_array).map(Vec::len).sum())
            .unwrap_or(0)
    }

    /// Convert a `{ "changes": { uri: [edits] } }` WorkspaceEdit to the
    /// `{ "documentChanges": [...] }` format required by LSP clients that
    /// advertise `workspace.workspaceEdit.documentChanges: true`.
    ///
    /// If the input does not have a `changes` key the value is returned as-is.
    fn changes_to_document_changes(&self, ws_edit: Value) -> Value {
        let Some(changes) = ws_edit.get("changes").and_then(Value::as_object) else {
            return ws_edit;
        };
        let documents = self.documents_guard();
        let doc_changes: Vec<Value> = changes
            .iter()
            .map(|(uri, edits)| {
                let version = self
                    .get_document(&documents, uri)
                    .map_or(Value::Null, |document| json!(document.version));
                json!({
                    "textDocument": { "uri": uri, "version": version },
                    "edits": edits
                })
            })
            .collect();
        let mut workspace_edit = ws_edit.as_object().cloned().unwrap_or_default();
        workspace_edit.remove("changes");
        workspace_edit.insert("documentChanges".to_string(), Value::Array(doc_changes));
        Value::Object(workspace_edit)
    }

    /// Return the workspace edit in the format the client prefers.
    ///
    /// When the client advertised `workspace.workspaceEdit.documentChanges: true`
    /// during initialize, converts the internal `{ "changes" }` representation to
    /// the `{ "documentChanges" }` array format.  Otherwise returns the value
    /// unchanged.
    fn to_workspace_edit_format(&self, ws_edit: Value) -> Value {
        if self.client_capabilities.lock().workspace_edit_document_changes_support {
            self.changes_to_document_changes(ws_edit)
        } else {
            ws_edit
        }
    }

    #[cfg(feature = "workspace")]
    fn workspace_edit_change_keys(workspace_edit: &Value) -> BTreeSet<String> {
        let mut keys = BTreeSet::new();
        let Some(changes) = workspace_edit.get("changes").and_then(Value::as_object) else {
            return keys;
        };

        for (uri, edits) in changes {
            let Some(edits) = edits.as_array() else {
                continue;
            };
            for edit in edits {
                let Some(range) = edit.get("range") else {
                    continue;
                };
                let key = format!(
                    "{}:{}:{}:{}:{}:{}",
                    uri,
                    range
                        .get("start")
                        .and_then(|start| start.get("line"))
                        .and_then(Value::as_u64)
                        .unwrap_or_default(),
                    range
                        .get("start")
                        .and_then(|start| start.get("character"))
                        .and_then(Value::as_u64)
                        .unwrap_or_default(),
                    range
                        .get("end")
                        .and_then(|end| end.get("line"))
                        .and_then(Value::as_u64)
                        .unwrap_or_default(),
                    range
                        .get("end")
                        .and_then(|end| end.get("character"))
                        .and_then(Value::as_u64)
                        .unwrap_or_default(),
                    edit.get("newText").and_then(Value::as_str).unwrap_or_default(),
                );
                keys.insert(key);
            }
        }

        keys
    }

    #[cfg(feature = "workspace")]
    fn workspace_edit_covers_required_changes(candidate: &Value, required: &Value) -> bool {
        let required_keys = Self::workspace_edit_change_keys(required);
        if required_keys.is_empty() {
            return false;
        }
        let candidate_keys = Self::workspace_edit_change_keys(candidate);
        required_keys.is_subset(&candidate_keys)
    }

    fn package_rename_guard_accepts_workspace_edit(
        guard_workspace_edit: &Value,
        semantic_workspace_edit: &Value,
        semantic_edit_count: usize,
    ) -> bool {
        Self::workspace_edit_change_count(guard_workspace_edit) == semantic_edit_count
            && guard_workspace_edit == semantic_workspace_edit
    }

    #[cfg(feature = "workspace")]
    pub(super) fn wait_for_rename_index_ready(&self) {
        use perl_workspace::workspace_index::IndexState;
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};

        let indexing_scan_in_progress = self.indexing_in_progress.load(Ordering::Acquire);
        let pending_index_tasks = self.pending_index_task_count.load(Ordering::Acquire);
        if !indexing_scan_in_progress && pending_index_tasks == 0 {
            return;
        }

        let Some(coordinator) = self.coordinator() else {
            return;
        };

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let pending_index_tasks = self.pending_index_task_count.load(Ordering::Acquire);
            match coordinator.state() {
                IndexState::Ready { .. } if pending_index_tasks == 0 => break,
                IndexState::Degraded { .. } => break,
                _ if Instant::now() >= deadline => break,
                _ => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    }

    #[cfg(feature = "workspace")]
    fn package_scoped_rename_requires_ready_index(
        symbol_key: Option<&perl_parser::index::SymbolKey>,
        rename_is_package_scoped: bool,
        lexical_sub_declaration: bool,
    ) -> bool {
        if !rename_is_package_scoped {
            return false;
        }

        symbol_key.is_some_and(|key| match key.kind {
            perl_parser::index::SymKind::Pack => true,
            perl_parser::index::SymKind::Sub => !lexical_sub_declaration,
            _ => false,
        })
    }

    #[cfg(feature = "workspace")]
    fn rename_readiness_error(outcome: &IndexReadinessOutcome) -> JsonRpcError {
        JsonRpcError {
            code: REQUEST_FAILED,
            message: format!("Rename requires a ready workspace index: {}", outcome.reason()),
            data: Some(json!({
                "indexReadiness": outcome.reason(),
            })),
        }
    }

    fn handle_rename_workspace_inner(
        &self,
        params: Option<Value>,
        package_local_live_pilot_enabled: bool,
    ) -> Result<Option<Value>, JsonRpcError> {
        // A malformed request is invalid params, not an unrenameable position.
        // The destructuring below is permissive, so a missing `newName` or a
        // non-numeric `position.line` would fall through to the refusal at the
        // end and answer `null` — telling the client "this position cannot be
        // renamed" about a request that never named a position.
        // `handle_prepare_rename` already answers `-32602` here, through these
        // same two helpers; this makes `rename` agree with its sibling.
        let Some(validated) = params.as_ref() else {
            return Err(crate::protocol::invalid_params("Missing required parameter: params"));
        };
        let _ = req_uri(validated)?;
        let _ = req_position(validated)?;
        if validated.get("newName").and_then(Value::as_str).is_none() {
            return Err(crate::protocol::invalid_params("Missing required parameter: newName"));
        }

        if let Some(p) = params
            && let (Some(uri), Some(line), Some(ch), Some(new_name)) = (
                p.get("textDocument").and_then(|t| t.get("uri")).and_then(|s| s.as_str()),
                p.get("position").and_then(|p| p.get("line")).and_then(|n| n.as_u64()),
                p.get("position").and_then(|p| p.get("character")).and_then(|n| n.as_u64()),
                p.get("newName").and_then(|s| s.as_str()),
            )
        {
            let (rename_starts_in_blocked_context, rename_target_refused) = {
                let documents = self.documents_guard();
                self.get_document(&documents, uri)
                    .map(|doc| {
                        let offset = self.pos16_to_offset(doc, line as u32, ch as u32);
                        (
                            Self::rename_blocked_at(doc, offset),
                            Self::rename_must_refuse_at(doc, offset),
                        )
                    })
                    .unwrap_or((false, false))
            };
            if rename_starts_in_blocked_context {
                self.record_rename_provider_decision_trace(
                    Some(uri),
                    None,
                    "blocked_context",
                    0,
                    "no_edit",
                );
                return Self::rename_unavailable();
            }

            // The cursor is not on a symbol this provider renames — a package
            // name, or a qualified-name component that is not the callable the
            // resolver would actually edit. `prepareRename` already refuses
            // these positions, so a conforming client will not reach this; a
            // client that skips `prepareRename` still must not get an edit to a
            // symbol it never pointed at.
            if rename_target_refused {
                self.record_rename_provider_decision_trace(
                    Some(uri),
                    None,
                    "unsupported_rename_target",
                    0,
                    "no_edit",
                );
                return Self::rename_unavailable();
            }

            // Check index access mode using routing helper
            #[cfg(feature = "workspace")]
            {
                self.wait_for_rename_index_ready();
                let (
                    symbol_key,
                    rename_byte_offset,
                    rename_is_package_scoped,
                    lexical_sub_declaration,
                ) = {
                    let documents = self.documents_guard();
                    self.get_document(&documents, uri).and_then(|doc| {
                        let parsed = doc.current_parsed();
                        parsed.as_ref().and_then(|p| p.ast()).and_then(|ast| {
                            let offset = self.pos16_to_offset(doc, line as u32, ch as u32);
                            let current_pkg = crate::declaration::current_package_at(ast, offset);
                            crate::declaration::symbol_at_cursor_with_source(
                                ast,
                                offset,
                                current_pkg,
                                &doc.text,
                            )
                            .map(|key| {
                                let (symbol_start, _) = self.get_token_bounds(&doc.text, offset);
                                let lexical_sub_declaration =
                                    matches!(key.kind, perl_parser::index::SymKind::Sub)
                                        && lexical_sub_declaration_keyword_before(
                                            &doc.text,
                                            symbol_start,
                                        );
                                (key, offset, current_pkg != "main", lexical_sub_declaration)
                            })
                        })
                    })
                }
                .map_or(
                    (None, None, false, false),
                    |(key, offset, package_scoped, lexical_sub_declaration)| {
                        (Some(key), Some(offset), package_scoped, lexical_sub_declaration)
                    },
                );
                let current_symbol = {
                    let documents = self.documents_guard();
                    self.get_document(&documents, uri).map(|doc| {
                        let offset = self.pos16_to_offset(doc, line as u32, ch as u32);
                        self.get_token_at_position(&doc.text, offset)
                    })
                };
                let normalized_name = self
                    .normalize_rename_target(current_symbol.as_deref(), new_name)
                    .inspect_err(|error| self.record_invalid_rename_target_trace(uri, error))?;
                let normalized_bare = strip_perl_sigil(&normalized_name);
                let workspace_symbol_key = symbol_key.as_ref().map(super::to_workspace_symbol_key);
                if Self::package_scoped_rename_requires_ready_index(
                    symbol_key.as_ref(),
                    rename_is_package_scoped,
                    lexical_sub_declaration,
                ) {
                    let pending_index_tasks =
                        self.pending_index_task_count.load(std::sync::atomic::Ordering::Acquire);
                    if pending_index_tasks > 0 {
                        let readiness = IndexReadinessOutcome::Stale("pending index tasks");
                        self.record_rename_provider_decision_trace(
                            Some(uri),
                            current_symbol.as_deref(),
                            "workspace_index_not_ready",
                            0,
                            readiness.reason(),
                        );
                        return Err(Self::rename_readiness_error(&readiness));
                    }
                    let readiness = self.check_index_readiness(IndexReadinessPolicy::FailClosed);
                    if readiness.is_unsafe_rejected() {
                        self.record_rename_provider_decision_trace(
                            Some(uri),
                            current_symbol.as_deref(),
                            "workspace_index_not_ready",
                            0,
                            readiness.reason(),
                        );
                        return Err(Self::rename_readiness_error(&readiness));
                    }
                }

                let access_mode = route_index_access(self.coordinator());

                match access_mode {
                    IndexAccessMode::Partial(reason) => {
                        tracing::debug!(
                            reason,
                            "Rename: partial-index workspace facts cannot authorize package-local live edits, using same-file only"
                        );
                        if rename_is_package_scoped
                            && current_symbol.as_deref().is_some_and(|symbol| {
                                !symbol.is_empty()
                                    && symbol.chars().next().is_some_and(|c| !is_perl_sigil(c))
                            })
                            && let Some(key) = workspace_symbol_key.as_ref()
                            && let Some((
                                open_doc_ws_edit,
                                open_doc_edit_count,
                                open_doc_fallback_state,
                            )) = self.package_rename_open_document_qualified_workspace_edit(
                                None,
                                uri,
                                key,
                                normalized_bare,
                            )
                        {
                            self.record_rename_provider_decision_trace(
                                Some(uri),
                                current_symbol.as_deref(),
                                "open_document_qualified_workspace_edit",
                                open_doc_edit_count,
                                open_doc_fallback_state,
                            );
                            return Ok(Some(self.to_workspace_edit_format(open_doc_ws_edit)));
                        }
                        self.record_rename_provider_decision_trace(
                            Some(uri),
                            current_symbol.as_deref(),
                            "partial_index_package_local_live_pilot_blocked",
                            0,
                            "same_file",
                        );
                        // Fall through to same-file rename
                    }
                    IndexAccessMode::None => {
                        tracing::debug!("Rename: no workspace feature, using same-file only");
                        if rename_is_package_scoped
                            && current_symbol.as_deref().is_some_and(|symbol| {
                                !symbol.is_empty()
                                    && symbol.chars().next().is_some_and(|c| !is_perl_sigil(c))
                            })
                            && let Some(key) = workspace_symbol_key.as_ref()
                            && let Some((
                                open_doc_ws_edit,
                                open_doc_edit_count,
                                open_doc_fallback_state,
                            )) = self.package_rename_open_document_qualified_workspace_edit(
                                None,
                                uri,
                                key,
                                normalized_bare,
                            )
                        {
                            self.record_rename_provider_decision_trace(
                                Some(uri),
                                current_symbol.as_deref(),
                                "open_document_qualified_workspace_edit",
                                open_doc_edit_count,
                                open_doc_fallback_state,
                            );
                            return Ok(Some(self.to_workspace_edit_format(open_doc_ws_edit)));
                        }
                        // Fall through to same-file rename
                    }
                    IndexAccessMode::Full(coordinator) => {
                        let idx = coordinator.index();
                        let workspace_index_matches_request_doc = {
                            let documents = self.documents_guard();
                            self.get_document(&documents, uri).is_none_or(|doc| {
                                idx.document_store()
                                    .get(uri)
                                    .is_some_and(|indexed| indexed.text() == doc.text)
                            })
                        };
                        if package_local_live_pilot_enabled
                            && let (Some(offset), Some(symbol)) =
                                (rename_byte_offset, current_symbol.as_deref())
                            && !symbol.is_empty()
                            && symbol.chars().next().is_some_and(|c| !is_perl_sigil(c))
                            && rename_is_package_scoped
                        {
                            match self.package_rename_live_pilot_workspace_edit(
                                idx.as_ref(),
                                uri,
                                offset,
                                symbol,
                                normalized_bare,
                            ) {
                                Some(Ok((semantic_ws_edit, semantic_edit_count))) => {
                                    let Some(key) = workspace_symbol_key.as_ref() else {
                                        self.record_rename_provider_decision_trace(
                                            Some(uri),
                                            Some(symbol),
                                            "package_local_live_pilot_blocked",
                                            0,
                                            "no_edit",
                                        );
                                        return Self::rename_unavailable();
                                    };

                                    let guard_edits =
                                        crate::features::workspace_rename::build_rename_edit(
                                            idx.as_ref(),
                                            key,
                                            normalized_bare,
                                        )
                                        .map_err(
                                            |refusal| {
                                                self.record_rename_provider_decision_trace(
                                                    Some(uri),
                                                    Some(symbol),
                                                    "package_local_live_pilot_ambiguous",
                                                    0,
                                                    "ambiguous_identity",
                                                );
                                                JsonRpcError {
                                                    code: -32602,
                                                    message: refusal.to_string(),
                                                    data: None,
                                                }
                                            },
                                        )?;

                                    if !guard_edits.is_empty() {
                                        let guard_ws_edit =
                                            crate::features::workspace_rename::to_workspace_edit(
                                                guard_edits,
                                            );
                                        if let Some((
                                            open_doc_ws_edit,
                                            open_doc_edit_count,
                                            open_doc_fallback_state,
                                        )) = self
                                            .package_rename_open_document_qualified_workspace_edit(
                                                Some(idx.as_ref()),
                                                uri,
                                                key,
                                                normalized_bare,
                                            )
                                            && Self::workspace_edit_covers_required_changes(
                                                &open_doc_ws_edit,
                                                &guard_ws_edit,
                                            )
                                        {
                                            self.record_rename_provider_decision_trace(
                                                Some(uri),
                                                Some(symbol),
                                                "open_document_qualified_workspace_edit",
                                                open_doc_edit_count,
                                                open_doc_fallback_state,
                                            );
                                            return Ok(Some(
                                                self.to_workspace_edit_format(open_doc_ws_edit),
                                            ));
                                        }

                                        if Self::package_rename_guard_accepts_workspace_edit(
                                            &guard_ws_edit,
                                            &semantic_ws_edit,
                                            semantic_edit_count,
                                        ) {
                                            self.record_rename_provider_decision_trace(
                                                Some(uri),
                                                Some(symbol),
                                                "package_local_live_pilot",
                                                semantic_edit_count,
                                                "none",
                                            );
                                            return Ok(Some(
                                                self.to_workspace_edit_format(semantic_ws_edit),
                                            ));
                                        }

                                        let guard_edit_count =
                                            Self::workspace_edit_change_count(&guard_ws_edit);
                                        self.record_rename_provider_decision_trace(
                                            Some(uri),
                                            Some(symbol),
                                            "full_index_workspace_edit",
                                            guard_edit_count,
                                            "workspace_index",
                                        );
                                        return Ok(Some(
                                            self.to_workspace_edit_format(guard_ws_edit),
                                        ));
                                    }

                                    self.record_rename_provider_decision_trace(
                                        Some(uri),
                                        Some(symbol),
                                        "package_local_live_pilot_guard_mismatch",
                                        0,
                                        "no_edit",
                                    );
                                    return Self::rename_unavailable();
                                }
                                Some(Err(blocked)) => {
                                    self.record_rename_provider_decision_trace(
                                        Some(uri),
                                        Some(symbol),
                                        "package_local_live_pilot_blocked",
                                        0,
                                        "no_edit",
                                    );
                                    // #18762: a blocked pilot is a refusal the
                                    // editor must see. `result: null` is the
                                    // protocol's "unavailable", but after
                                    // `prepareRename` already offered the
                                    // gesture it reads as a silent no-op, so
                                    // the blocker text travels as a structured
                                    // -32602 error instead.
                                    let pilot_reason = match blocked.reason {
                                        RenamePackagePilotIneligibleReason::EmptyPlan => {
                                            "empty_plan"
                                        }
                                        // Forward-compatible fallback: the enum
                                        // is `#[non_exhaustive]`; every
                                        // non-empty-plan reason is a block.
                                        _ => "blocked",
                                    };
                                    // Deduplicate while preserving first-seen
                                    // order: the same blocker can anchor
                                    // several non-adjacent plan rows, and
                                    // repeating it in the message buries the
                                    // actionable text (#18762 review).
                                    let mut seen_blockers = BTreeSet::new();
                                    let blockers: Vec<String> = blocked
                                        .blocker_descriptions
                                        .into_iter()
                                        .filter(|description| {
                                            seen_blockers.insert(description.clone())
                                        })
                                        .collect();
                                    let message = if blockers.is_empty() {
                                        format!("Workspace rename blocked ({pilot_reason})")
                                    } else {
                                        format!("Workspace rename blocked: {}", blockers.join("; "))
                                    };
                                    return Err(JsonRpcError {
                                        code: -32602,
                                        message,
                                        data: Some(json!({
                                            "pilot_reason": pilot_reason,
                                            "blockers": blockers,
                                        })),
                                    });
                                }
                                None => {}
                            }
                        }

                        if let Some(key) = workspace_symbol_key.as_ref() {
                            if package_local_live_pilot_enabled
                                && !workspace_index_matches_request_doc
                            {
                                self.record_rename_provider_decision_trace(
                                    Some(uri),
                                    current_symbol.as_deref(),
                                    "workspace_index_stale",
                                    0,
                                    "same_file",
                                );
                            } else {
                                let edits = crate::features::workspace_rename::build_rename_edit(
                                    idx.as_ref(),
                                    key,
                                    normalized_bare,
                                )
                                .map_err(|refusal| {
                                    JsonRpcError {
                                        code: -32602,
                                        message: refusal.to_string(),
                                        data: None,
                                    }
                                })?;
                                if edits.is_empty() {
                                    // Fall through to same-file rename.
                                } else {
                                    let edit_count = edits.len();
                                    let ws_edit =
                                        crate::features::workspace_rename::to_workspace_edit(edits);
                                    if let Some((
                                        open_doc_ws_edit,
                                        open_doc_edit_count,
                                        open_doc_fallback_state,
                                    )) = self
                                        .package_rename_open_document_qualified_workspace_edit(
                                            Some(idx.as_ref()),
                                            uri,
                                            key,
                                            normalized_bare,
                                        )
                                        && Self::workspace_edit_covers_required_changes(
                                            &open_doc_ws_edit,
                                            &ws_edit,
                                        )
                                    {
                                        self.record_rename_provider_decision_trace(
                                            Some(uri),
                                            current_symbol.as_deref(),
                                            "open_document_qualified_workspace_edit",
                                            open_doc_edit_count,
                                            open_doc_fallback_state,
                                        );
                                        return Ok(Some(
                                            self.to_workspace_edit_format(open_doc_ws_edit),
                                        ));
                                    }
                                    self.record_rename_provider_decision_trace(
                                        Some(uri),
                                        current_symbol.as_deref(),
                                        "full_index_workspace_edit",
                                        edit_count,
                                        "workspace_index",
                                    );
                                    return Ok(Some(self.to_workspace_edit_format(ws_edit)));
                                }
                            }
                        }
                    }
                }
            }

            // Same-file fallback for degraded/partial modes
            let documents = self.documents_guard();
            if let Some(doc) = self.get_document(&documents, uri) {
                let parsed = doc.current_parsed();
                if let Some(ast) = parsed.as_ref().and_then(|p| p.ast()) {
                    let offset = self.pos16_to_offset(doc, line as u32, ch as u32);
                    let current_symbol = self.get_token_at_position(&doc.text, offset);
                    let normalized_name = self
                        .normalize_rename_target(Some(current_symbol.as_str()), new_name)
                        .inspect_err(|error| self.record_invalid_rename_target_trace(uri, error))?;
                    let current_symbol_bare = strip_perl_sigil(&current_symbol);

                    if let Some(edits) =
                        self.scoped_lexical_rename_edits(doc, ast, offset, &normalized_name)
                    {
                        let edit_count = edits.len();
                        self.record_rename_provider_decision_trace(
                            Some(uri),
                            Some(current_symbol.as_str()),
                            "same_file_lexical",
                            edit_count,
                            "none",
                        );
                        drop(documents);
                        return Ok(Some(self.to_workspace_edit_format(json!({
                            "changes": { uri: edits }
                        }))));
                    }

                    if let Some(edits) = self.scoped_main_sub_rename_edits(
                        doc,
                        ast,
                        offset,
                        &current_symbol,
                        &normalized_name,
                    ) {
                        let edit_count = edits.len();
                        self.record_rename_provider_decision_trace(
                            Some(uri),
                            Some(current_symbol.as_str()),
                            "same_file_main_sub",
                            edit_count,
                            "none",
                        );
                        drop(documents);
                        return Ok(Some(self.to_workspace_edit_format(json!({
                            "changes": { uri: edits }
                        }))));
                    }

                    // Create semantic analyzer for same-file rename
                    let analyzer = crate::semantic::SemanticAnalyzer::analyze(ast);

                    // Find all references (including definition)
                    let references = analyzer.find_all_references(offset, true);

                    if !references.is_empty() {
                        let edit_count = references.len();
                        // Create text edits for all references
                        let mut edits = Vec::new();
                        let mut has_sub_declaration_edit = current_symbol_bare != current_symbol;
                        for location in references {
                            let Some((edit_start, edit_end)) = same_file_rename_span(
                                &doc.text,
                                location.start,
                                location.end,
                                &current_symbol,
                                current_symbol_bare,
                            ) else {
                                self.record_rename_provider_decision_trace(
                                    Some(uri),
                                    Some(current_symbol.as_str()),
                                    "same_file_semantic_range_mismatch",
                                    0,
                                    "no_edit",
                                );
                                drop(documents);
                                return Self::rename_unavailable();
                            };
                            if current_symbol_bare == current_symbol
                                && sub_declaration_keyword_before(&doc.text, edit_start)
                            {
                                has_sub_declaration_edit = true;
                            }

                            let narrowed = RenameEdit {
                                location: perl_parser_core::SourceLocation {
                                    start: edit_start,
                                    end: edit_end,
                                },
                                new_text: normalized_name.to_string(),
                            };
                            edits.push(self.rename_edit_to_lsp_text_edit(
                                doc,
                                &narrowed,
                                &normalized_name,
                            ));
                        }

                        if !has_sub_declaration_edit {
                            self.record_rename_provider_decision_trace(
                                Some(uri),
                                Some(current_symbol.as_str()),
                                "same_file_semantic_range_mismatch",
                                0,
                                "no_edit",
                            );
                            drop(documents);
                            return Self::rename_unavailable();
                        }

                        // Return WorkspaceEdit with same-file changes only
                        self.record_rename_provider_decision_trace(
                            Some(uri),
                            Some(current_symbol.as_str()),
                            "same_file_semantic",
                            edit_count,
                            "none",
                        );
                        drop(documents);
                        return Ok(Some(self.to_workspace_edit_format(json!({
                            "changes": { uri: edits }
                        }))));
                    }
                }
            }
        }
        // Every blocker path above routes through `rename_unavailable`. If no safe
        // edit path resolved, answer with the same `result: null` so clients treat
        // this as unavailable rather than as an empty successful refactor — and so
        // the request is actually answered instead of left to time out.
        Self::rename_unavailable()
    }

    /// Validate if a string is a valid Perl identifier
    pub(crate) fn is_valid_identifier(&self, name: &str) -> bool {
        if name.is_empty() {
            return false;
        }

        let chars: Vec<char> = name.chars().collect();

        // First character must be letter or underscore
        let first_char = match chars.first() {
            Some(c) => c,
            None => return false, // Empty string is not a valid identifier
        };
        if !first_char.is_alphabetic() && *first_char != '_' {
            return false;
        }

        // Rest must be alphanumeric or underscore
        for ch in &chars[1..] {
            if !ch.is_alphanumeric() && *ch != '_' {
                return false;
            }
        }

        true
    }

    /// Get token at position (simple implementation)
    pub(crate) fn get_token_at_position(&self, content: &str, offset: usize) -> String {
        if content.is_empty() || offset > content.len() {
            return String::new();
        }
        match Self::token_span_at(content, offset) {
            Some((start, end)) => content[start..end].to_string(),
            None => String::new(),
        }
    }

    /// Get the bounds of the token at the given position.
    ///
    /// Returns byte offsets `(start, end)` into `content`, suitable for
    /// passing directly to `offset_to_pos16`.
    pub(crate) fn get_token_bounds(&self, content: &str, offset: usize) -> (usize, usize) {
        if content.is_empty() || offset > content.len() {
            return (offset, offset);
        }
        Self::token_span_at(content, offset).unwrap_or((offset, offset))
    }
}

#[cfg(test)]
mod tests {
    // Tests are permitted to use `.expect()` on Result/Option per the repo's
    // coding standards (unlike production code, where it is banned).
    #![allow(clippy::expect_used)]

    use super::*;

    fn position_of(text: &str, needle: &str) -> Result<(u32, u32), Box<dyn std::error::Error>> {
        for (line_idx, line) in text.lines().enumerate() {
            if let Some(byte_offset) = line.find(needle) {
                let line_number = u32::try_from(line_idx)?;
                let character = line[..byte_offset].chars().map(char::len_utf16).sum::<usize>();
                let character = u32::try_from(character)?;
                return Ok((line_number, character));
            }
        }

        Err(format!("needle `{needle}` not found").into())
    }

    fn rename_params(uri: &str, line: u32, character: u32, new_name: &str) -> Value {
        serde_json::json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character },
            "newName": new_name
        })
    }

    #[test]
    fn document_changes_preserve_versions_and_workspace_edit_metadata()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let open_uri = "file:///workspace/lib/Open.pm";
        let closed_uri = "file:///workspace/lib/Closed.pm";
        server.test_apply_did_open(open_uri, "package Open;\n1;\n", 7)?;

        let converted = server.changes_to_document_changes(serde_json::json!({
            "changes": {
                open_uri: [{ "range": {}, "newText": "renamed" }],
                closed_uri: [{ "range": {}, "newText": "renamed" }]
            },
            "changeAnnotations": {
                "rename": { "label": "Rename symbol" }
            }
        }));

        assert!(converted.get("changes").is_none());
        assert_eq!(converted["changeAnnotations"]["rename"]["label"], "Rename symbol");
        let document_changes =
            converted["documentChanges"].as_array().ok_or("missing documentChanges array")?;
        assert_eq!(document_changes.len(), 2);
        assert_eq!(
            document_changes
                .iter()
                .find(|entry| entry["textDocument"]["uri"] == open_uri)
                .ok_or("missing open document change")?["textDocument"]["version"],
            7
        );
        assert_eq!(
            document_changes
                .iter()
                .find(|entry| entry["textDocument"]["uri"] == closed_uri)
                .ok_or("missing closed document change")?["textDocument"]["version"],
            Value::Null
        );

        Ok(())
    }

    #[test]
    fn token_helpers_support_cursor_on_sigil() -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let text = "my $value = 1;";
        let offset = text.find('$').ok_or("missing sigil")?;

        let token = server.get_token_at_position(text, offset);
        let (start, end) = server.get_token_bounds(text, offset);

        assert_eq!(token, "$value");
        // bounds are byte offsets; slice with &text[start..end]
        assert_eq!(&text[start..end], "$value");
        Ok(())
    }

    #[test]
    fn token_helpers_support_cursor_after_identifier() -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let text = "my $value = 1;";
        let offset = text.find("$value").ok_or("missing variable")? + "$value".len();

        let token = server.get_token_at_position(text, offset);
        let (start, end) = server.get_token_bounds(text, offset);

        assert_eq!(token, "$value");
        // bounds are byte offsets; slice with &text[start..end]
        assert_eq!(&text[start..end], "$value");
        Ok(())
    }

    fn qualified_span_at(text: &str, needle: &str) -> String {
        let offset = text.find(needle).ok_or("missing needle").expect("test needle");
        let (start, end) =
            LspServer::qualified_symbol_span_at(text, offset).expect("span at needle");
        text[start..end].to_string()
    }

    #[test]
    fn qualified_symbol_span_covers_full_package_name_from_any_segment() {
        let text = "package Foo::Bar;";
        assert_eq!(qualified_span_at(text, "Foo::Bar;"), "Foo::Bar");
        assert_eq!(qualified_span_at(text, "Bar;"), "Foo::Bar");
    }

    #[test]
    fn qualified_symbol_span_covers_multi_segment_and_class_use() {
        assert_eq!(qualified_span_at("Foo::Bar::Baz->method();", "Bar::Baz"), "Foo::Bar::Baz");
        assert_eq!(qualified_span_at("my $obj = Foo::Bar->new();", "Foo::Bar->new"), "Foo::Bar");
    }

    #[test]
    fn qualified_symbol_span_keeps_sigil_and_unqualified_tokens_unchanged() {
        // Bare tokens keep the pinned `$value` behavior.
        assert_eq!(qualified_span_at("my $value = 1;", "$value"), "$value");
        // Fully-qualified variables report with their sigil from any cursor.
        assert_eq!(
            qualified_span_at("my $x = $Foo::Bar::BAZ;", "$Foo::Bar::BAZ;"),
            "$Foo::Bar::BAZ"
        );
        assert_eq!(qualified_span_at("my $x = $Foo::Bar::BAZ;", "BAZ;"), "$Foo::Bar::BAZ");
    }

    #[test]
    fn qualified_symbol_span_stops_before_incomplete_or_legacy_separator() {
        // Trailing `::` has no following segment; do not swallow it.
        assert_eq!(qualified_span_at("Foo::;", "Foo::;"), "Foo");
        // Legacy `'` package separators are not followed by this helper.
        assert_eq!(qualified_span_at("Foo'Bar;", "Foo'"), "Foo");
    }

    #[test]
    fn perl_word_split_boundary_discriminator_c_eq_underscore() {
        assert!(!perl_word_split_boundary('_'), "input that hits the boundary: c == '_'");
    }

    #[test]
    fn perl_word_split_boundary_discriminator_c_ne_underscore() {
        assert!(perl_word_split_boundary(' '), "input that hits the boundary: c != '_'");
        assert!(
            !perl_word_split_boundary('a'),
            "input that hits the boundary: c.is_alphanumeric()"
        );
    }

    #[test]
    fn sub_declaration_keyword_before_boundary_discriminator_symbol_start_zero()
    -> Result<(), Box<dyn std::error::Error>> {
        let boundary_source = "target();\nsub target { 1 }\n";
        assert!(
            !sub_declaration_keyword_before(boundary_source, 0),
            "symbol_start == 0 must not slice before the document start"
        );

        let sub_name_offset = boundary_source.find("target {").ok_or("missing sub target")?;
        assert!(
            sub_declaration_keyword_before(boundary_source, sub_name_offset),
            "normal sub declaration names should still detect the preceding sub keyword"
        );

        Ok(())
    }

    #[test]
    fn sub_declaration_keyword_before_boundary_discriminator_c_ne_underscore()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = "sub_ target { 1 }\nsub target { 2 }\n";
        let invalid_offset = source.find("target { 1 }").ok_or("missing invalid sub target")?;
        let valid_offset = source.find("target { 2 }").ok_or("missing valid sub target")?;

        assert!(
            !sub_declaration_keyword_before(source, invalid_offset),
            "input that hits the boundary: c != '_'"
        );
        assert!(
            sub_declaration_keyword_before(source, valid_offset),
            "plain sub declarations should still detect the sub keyword"
        );

        Ok(())
    }

    #[test]
    fn sub_declaration_keyword_before_boundary_discriminator_not_c_is_alphanumeric_and_c_ne_underscore()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = "sub\t target { 1 }\nmethod target { 2 }\n";
        let tab_offset = source.find("target { 1 }").ok_or("missing tab-separated sub target")?;
        let method_offset = source.find("target { 2 }").ok_or("missing method target")?;

        assert!(
            sub_declaration_keyword_before(source, tab_offset),
            "input that hits the boundary: !c.is_alphanumeric() && c != '_'"
        );
        assert!(
            !sub_declaration_keyword_before(source, method_offset),
            "other declaration-like keywords must not be treated as sub declarations"
        );

        Ok(())
    }

    #[test]
    fn lexical_sub_declaration_keyword_before_detects_my_and_state_subs()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = "my sub lexical { 1 }\nstate sub sticky { 2 }\nsub package_sub { 3 }\n";
        let my_sub_offset = source.find("lexical").ok_or("missing my sub name")?;
        let state_sub_offset = source.find("sticky").ok_or("missing state sub name")?;
        let package_sub_offset = source.find("package_sub").ok_or("missing package sub name")?;

        assert!(lexical_sub_declaration_keyword_before(source, my_sub_offset));
        assert!(lexical_sub_declaration_keyword_before(source, state_sub_offset));
        assert!(!lexical_sub_declaration_keyword_before(source, package_sub_offset));

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn package_scoped_rename_requires_ready_index_classifies_workspace_symbols() {
        let package_key = perl_parser::index::SymbolKey {
            pkg: "Readiness::Pkg".into(),
            name: "Readiness::Pkg".into(),
            sigil: None,
            kind: perl_parser::index::SymKind::Pack,
        };
        let sub_key = perl_parser::index::SymbolKey {
            pkg: "Readiness::Pkg".into(),
            name: "target".into(),
            sigil: None,
            kind: perl_parser::index::SymKind::Sub,
        };
        let lexical_key = perl_parser::index::SymbolKey {
            pkg: "Readiness::Pkg".into(),
            name: "target".into(),
            sigil: None,
            kind: perl_parser::index::SymKind::Sub,
        };
        let lexical_variable_key = perl_parser::index::SymbolKey {
            pkg: "Readiness::Pkg".into(),
            name: "value".into(),
            sigil: Some('$'),
            kind: perl_parser::index::SymKind::Var,
        };

        assert!(LspServer::package_scoped_rename_requires_ready_index(
            Some(&package_key),
            true,
            false
        ));
        assert!(LspServer::package_scoped_rename_requires_ready_index(Some(&sub_key), true, false));
        assert!(
            !LspServer::package_scoped_rename_requires_ready_index(Some(&lexical_key), true, true),
            "lexical sub declarations are same-file scoped and must not fail closed on workspace index readiness"
        );
        assert!(
            !LspServer::package_scoped_rename_requires_ready_index(
                Some(&lexical_variable_key),
                true,
                false
            ),
            "lexical variables do not require workspace index readiness"
        );
        assert!(!LspServer::package_scoped_rename_requires_ready_index(
            Some(&package_key),
            false,
            false
        ));
        assert!(!LspServer::package_scoped_rename_requires_ready_index(None, true, false));
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn wait_for_rename_index_ready_observes_ready_transition()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = std::sync::Arc::new(LspServer::default());
        let uri = "file:///workspace/lib/WaitReady.pm";
        let source = "package WaitReady;\nsub target { 1 }\n1;\n";
        server.test_index_file_in_building_state(uri, source).map_err(std::io::Error::other)?;
        server.test_simulate_indexing_start();

        let worker = std::sync::Arc::clone(&server);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(5));
            worker.test_simulate_indexing_complete();
        });

        server.wait_for_rename_index_ready();
        handle.join().map_err(|_| std::io::Error::other("index-ready worker panicked"))?;

        Ok(())
    }

    #[test]
    fn range_starts_with_sub_declaration_name_boundary_discriminator_call_observation()
    -> Result<(), Box<dyn std::error::Error>> {
        let absolute_start = 19;
        let source_range = "  sub target { 1 }";
        let relative_name_start = source_range.find("target").ok_or("missing target")?;
        let expected_start = absolute_start + relative_name_start;
        let expected_end = expected_start + "target".len();

        assert_eq!(
            range_starts_with_sub_declaration_name(source_range, absolute_start, "target"),
            Some((expected_start, expected_end)),
            "input that observes the range_starts_with_sub_declaration_name call"
        );
        Ok(())
    }

    #[test]
    fn range_starts_with_sub_declaration_name_boundary_discriminator_ch_is_alphanumeric_or_ch_eq_underscore()
    -> Result<(), Box<dyn std::error::Error>> {
        let absolute_start = 19;

        assert_eq!(
            range_starts_with_sub_declaration_name("subtarget { 1 }", absolute_start, "target"),
            None,
            "input that hits the boundary: ch.is_alphanumeric() || ch == '_'"
        );
        assert_eq!(
            range_starts_with_sub_declaration_name("sub_target { 1 }", absolute_start, "target"),
            None,
            "input that hits the boundary: ch == '_'"
        );

        Ok(())
    }

    #[test]
    fn range_starts_with_sub_declaration_name_boundary_discriminator_source_range_get_name_start_name_end_ne_symbol()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            range_starts_with_sub_declaration_name("sub target { 1 }", 19, "other"),
            None,
            "input that hits the boundary: source_range.get(name_start..name_end)? != symbol"
        );

        Ok(())
    }

    #[test]
    fn range_starts_with_sub_declaration_name_boundary_discriminator_tail_ch_is_alphanumeric_or_ch_eq_underscore()
    -> Result<(), Box<dyn std::error::Error>> {
        let absolute_start = 19;

        assert_eq!(
            range_starts_with_sub_declaration_name(
                "sub targetSuffix { 1 }",
                absolute_start,
                "target"
            ),
            None,
            "input that hits the boundary: source_range.get(name_end..).and_then(|tail| tail.chars().next()).is_some_and(|ch| ch.is_alphanumeric() || ch == '_')"
        );
        assert_eq!(
            range_starts_with_sub_declaration_name(
                "sub target_suffix { 1 }",
                absolute_start,
                "target"
            ),
            None,
            "input that hits the boundary: ch == '_'"
        );

        Ok(())
    }

    #[test]
    fn range_contains_single_bare_function_call_name_rejects_non_calls_and_duplicates()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            range_contains_single_bare_function_call_name("target + 1", 7, "target"),
            None,
            "bare symbol ranges that are not call sites must not become rename edits"
        );
        assert_eq!(
            range_contains_single_bare_function_call_name("target() + target()", 7, "target"),
            None,
            "ambiguous duplicate call names inside one provider range must be rejected"
        );
        assert_eq!(
            range_contains_single_bare_function_call_name("target()", 7, "target"),
            Some((7, 13)),
            "single bare call names should still narrow to the token span"
        );

        Ok(())
    }

    #[test]
    fn same_file_rename_span_rejects_sigiled_symbol_range_mismatch()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = "my $value_suffix = $value;";
        let bare_start = source.find("value;").ok_or("missing bare value")?;
        let bare_end = bare_start + "value".len();
        let mismatch_start = source.find("value_suffix").ok_or("missing value_suffix")?;
        let mismatch_end = mismatch_start + "value_suffix".len();

        assert_eq!(
            same_file_rename_span(source, bare_start, bare_end, "$value", "value"),
            Some((bare_start, bare_end)),
            "sigiled rename plans may target the bare identifier span"
        );
        assert_eq!(
            same_file_rename_span(source, mismatch_start, mismatch_end, "$value", "value"),
            None,
            "sigiled rename plans must reject coarse ranges that do not match the current token"
        );

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn handle_rename_partial_index_package_scope_fails_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let request_uri = "file:///workspace/lib/Partial/Pkg.pm";
        let caller_uri = "file:///workspace/lib/Partial/Caller.pm";
        let request_source = "package Partial::Pkg;\nsub target { 1 }\n1;\n";
        let caller_source = "package Partial::Caller;\nsub run { Partial::Pkg::target(); }\n1;\n";
        server.test_apply_did_open(request_uri, request_source, 1)?;
        server.test_apply_did_open(caller_uri, caller_source, 1)?;
        server
            .test_index_file_in_building_state(request_uri, request_source)
            .map_err(std::io::Error::other)?;

        let (line, character) = position_of(request_source, "target {")?;
        let error = server
            .handle_rename_workspace(Some(rename_params(request_uri, line, character, "renamed")))
            .expect_err("partial-index package rename must fail closed");

        assert_eq!(error.code, REQUEST_FAILED);
        assert!(
            error.message.contains("ready workspace index"),
            "error should explain readiness requirement: {error:?}"
        );

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn handle_rename_partial_index_package_scope_without_callers_fails_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let request_uri = "file:///workspace/lib/PartialSolo/Pkg.pm";
        let request_source = "package PartialSolo::Pkg;\nsub target { 1 }\n1;\n";
        server.test_apply_did_open(request_uri, request_source, 1)?;
        server
            .test_index_file_in_building_state(request_uri, request_source)
            .map_err(std::io::Error::other)?;

        let (line, character) = position_of(request_source, "target {")?;
        let error = server
            .handle_rename_workspace(Some(rename_params(request_uri, line, character, "renamed")))
            .expect_err("partial-index package rename must fail closed");

        assert_eq!(error.code, REQUEST_FAILED);
        assert!(
            error.message.contains("ready workspace index"),
            "error should explain readiness requirement: {error:?}"
        );

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn handle_rename_partial_index_lexical_variable_stays_same_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let request_uri = "file:///workspace/lib/PartialLexical/Pkg.pm";
        let request_source = "package PartialLexical::Pkg;\nsub run { my $value = $value; }\n1;\n";
        server.test_apply_did_open(request_uri, request_source, 1)?;
        server
            .test_index_file_in_building_state(request_uri, request_source)
            .map_err(std::io::Error::other)?;

        let (line, character) = position_of(request_source, "$value =")?;
        let rename_result = server
            .handle_rename_workspace(Some(rename_params(request_uri, line, character, "renamed")))?
            .ok_or("missing lexical rename result")?;

        let changes = rename_result
            .get("changes")
            .and_then(Value::as_object)
            .ok_or("missing lexical rename changes")?;
        let edits = changes
            .get(request_uri)
            .and_then(Value::as_array)
            .ok_or("missing same-file lexical edits")?;
        assert_eq!(changes.len(), 1, "lexical rename must stay same-file: {rename_result}");
        assert_eq!(edits.len(), 2, "lexical rename should edit declaration and use");

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn handle_rename_partial_index_lexical_sub_declaration_does_not_fail_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let request_uri = "file:///workspace/lib/PartialLexicalSub/Pkg.pm";
        let request_source =
            "package PartialLexicalSub::Pkg;\nsub run { my sub target { 1 }; target(); }\n1;\n";
        server.test_apply_did_open(request_uri, request_source, 1)?;
        server
            .test_index_file_in_building_state(request_uri, request_source)
            .map_err(std::io::Error::other)?;

        let (line, character) = position_of(request_source, "target {")?;
        let rename_result = server
            .handle_rename_workspace(Some(rename_params(request_uri, line, character, "renamed")))?
            .ok_or("missing lexical sub rename result")?;

        // Three claims, none of them conditional.
        //
        // The request is answered rather than failing closed on a not-ready
        // index — carried by the `?` above, which would propagate the readiness
        // error the package-scoped sibling test asserts.
        //
        // No edit may be sourced from the not-ready index, whatever shape the
        // answer takes. Counted over any edit map present, so a refusal scores
        // zero rather than skipping the check.
        let foreign_file_edits = rename_result
            .get("changes")
            .and_then(Value::as_object)
            .map_or(0, |changes| changes.keys().filter(|uri| uri.as_str() != request_uri).count());
        assert_eq!(
            foreign_file_edits, 0,
            "lexical sub rename must not use workspace facts from a not-ready index: {rename_result}"
        );

        // And the answer today is a refusal, pinned exactly. This position
        // produced `{"changes": {}}` before #9827 and produces `null` now;
        // neither is an edit. If it ever does start producing the same-file
        // edit, that is a deliberate improvement and this assertion is the
        // place it has to be acknowledged — not a shape change that slips
        // through a tolerant branch.
        assert_eq!(
            rename_result,
            Value::Null,
            "lexical sub rename under a not-ready index must report the position \
             as unavailable: {rename_result}"
        );

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn handle_rename_ready_index_with_pending_task_fails_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let request_uri = "file:///workspace/lib/Pending/Pkg.pm";
        let caller_uri = "file:///workspace/lib/Pending/Caller.pm";
        let request_source = "package Pending::Pkg;\nsub target { 1 }\n1;\n";
        let caller_source = "package Pending::Caller;\nsub run { Pending::Pkg::target(); }\n1;\n";
        server.test_apply_did_open(request_uri, request_source, 1)?;
        server.test_apply_did_open(caller_uri, caller_source, 1)?;

        let coordinator = server.coordinator().ok_or("missing workspace index coordinator")?;
        coordinator
            .index()
            .index_file(url::Url::parse(request_uri)?, request_source.to_string())
            .map_err(std::io::Error::other)?;
        coordinator
            .index()
            .index_file(url::Url::parse(caller_uri)?, caller_source.to_string())
            .map_err(std::io::Error::other)?;
        coordinator.transition_to_ready(
            coordinator.index().file_count(),
            coordinator.index().symbol_count(),
        );
        server.pending_index_task_count.store(1, std::sync::atomic::Ordering::Release);

        let (line, character) = position_of(request_source, "target {")?;
        let error = server
            .handle_rename_workspace(Some(rename_params(request_uri, line, character, "renamed")))
            .expect_err("package rename must fail closed while index update task is pending");

        assert_eq!(error.code, REQUEST_FAILED);
        assert_eq!(
            error.data.as_ref().and_then(|data| data.get("indexReadiness")),
            Some(&json!("pending index tasks"))
        );

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn handle_rename_without_coordinator_package_scope_fails_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut server = LspServer::default();
        server.index_coordinator = None;
        server.test_simulate_indexing_start();

        let request_uri = "file:///workspace/lib/NoCoord/Pkg.pm";
        let caller_uri = "file:///workspace/lib/NoCoord/Caller.pm";
        let request_source = "package NoCoord::Pkg;\nsub target { 1 }\n1;\n";
        let caller_source = "package NoCoord::Caller;\nsub run { NoCoord::Pkg::target(); }\n1;\n";
        server.test_apply_did_open(request_uri, request_source, 1)?;
        server.test_apply_did_open(caller_uri, caller_source, 1)?;

        let (line, character) = position_of(request_source, "target {")?;
        let error = server
            .handle_rename_workspace(Some(rename_params(request_uri, line, character, "renamed")))
            .expect_err("missing-index package rename must fail closed");

        assert_eq!(error.code, REQUEST_FAILED);
        assert!(
            error.message.contains("ready workspace index"),
            "error should explain readiness requirement: {error:?}"
        );

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn handle_rename_full_index_uses_indexed_open_document_guard()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let request_uri = "file:///workspace/lib/Full/Pkg.pm";
        let caller_uri = "file:///workspace/lib/Full/Caller.pm";
        let request_source = "package Full::Pkg;\nsub target { 1 }\n1;\n";
        let caller_source = "package Full::Caller;\nsub run { Full::Pkg::target(); }\n1;\n";
        server.test_apply_did_open(request_uri, request_source, 1)?;

        let coordinator = server.coordinator().ok_or("missing workspace index coordinator")?;
        coordinator
            .index()
            .index_file(url::Url::parse(request_uri)?, request_source.to_string())
            .map_err(std::io::Error::other)?;
        coordinator
            .index()
            .index_file(url::Url::parse(caller_uri)?, caller_source.to_string())
            .map_err(std::io::Error::other)?;
        coordinator.transition_to_ready(
            coordinator.index().file_count(),
            coordinator.index().symbol_count(),
        );

        let (line, character) = position_of(request_source, "target {")?;
        let rename_result = server
            .handle_rename_workspace_for_receipt_noise(Some(rename_params(
                request_uri,
                line,
                character,
                "renamed",
            )))?
            .ok_or("missing full-index package rename result")?;

        let changes = rename_result
            .get("changes")
            .and_then(Value::as_object)
            .ok_or("missing full-index workspace edit changes")?;
        let edit_count: usize = changes.values().filter_map(Value::as_array).map(Vec::len).sum();
        assert_eq!(edit_count, 2);
        assert!(
            changes.contains_key(request_uri),
            "request declaration edit should be present: {rename_result}"
        );
        assert!(
            changes.contains_key(caller_uri),
            "indexed caller qualified call edit should be present: {rename_result}"
        );

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn handle_rename_full_index_stale_request_falls_back_to_same_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let request_uri = "file:///workspace/lib/Stale/Pkg.pm";
        let stale_index_source = "package Stale::Pkg;\nsub other { 1 }\n1;\n";
        let live_source = "package Stale::Pkg;\nsub target { 1 }\ntarget();\n1;\n";
        server.test_apply_did_open(request_uri, live_source, 1)?;

        let coordinator = server.coordinator().ok_or("missing workspace index coordinator")?;
        coordinator
            .index()
            .index_file(url::Url::parse(request_uri)?, stale_index_source.to_string())
            .map_err(std::io::Error::other)?;
        coordinator.transition_to_ready(
            coordinator.index().file_count(),
            coordinator.index().symbol_count(),
        );

        let (line, character) = position_of(live_source, "target {")?;
        let rename_result = server
            .handle_rename_workspace(Some(rename_params(request_uri, line, character, "renamed")))?
            .ok_or("missing stale-index same-file fallback rename result")?;

        let changes = rename_result
            .get("changes")
            .and_then(Value::as_object)
            .ok_or("missing stale-index workspace edit changes")?;
        let edits = changes
            .get(request_uri)
            .and_then(Value::as_array)
            .ok_or("missing stale-index same-file edits")?;
        assert!(
            edits.len() >= 2,
            "stale workspace index should fall back to same-file edits: {rename_result}"
        );

        Ok(())
    }

    /// #18762: renaming a symbol whose semantic plan is blocked — exported via
    /// `@EXPORT_OK` and imported by another file (`CrossModuleExport`) — must
    /// surface a structured `-32602` error naming the blocker, not a bare
    /// `null` result. `prepareRename` offers the gesture first, so a silent
    /// `null` reads as a no-op with nothing for the user to act on.
    #[cfg(feature = "workspace")]
    #[test]
    fn handle_rename_pilot_blocker_returns_structured_error_not_null()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let util_uri = "file:///workspace/lib/Block/Util.pm";
        let caller_uri = "file:///workspace/lib/Block/Caller.pm";
        let util_source = concat!(
            "package Block::Util;\n",
            "use Exporter 'import';\n",
            "our @EXPORT_OK = qw(format_money);\n",
            "sub format_money { return 1 }\n",
            "1;\n",
        );
        let caller_source = concat!(
            "package Block::Caller;\n",
            "use Block::Util qw(format_money);\n",
            "sub run { return format_money(5); }\n",
            "1;\n",
        );
        server.test_apply_did_open(util_uri, util_source, 1)?;
        server.test_apply_did_open(caller_uri, caller_source, 1)?;

        let coordinator = server.coordinator().ok_or("missing workspace index coordinator")?;
        // Canonical initial-API seeds (#11301 ledger): keep the compatibility
        // baseline at 697 by burndown instead of growing `index_file` callers.
        coordinator
            .index()
            .index_initial_file(url::Url::parse(util_uri)?, util_source.to_string())
            .map_err(std::io::Error::other)?;
        coordinator
            .index()
            .index_initial_file(url::Url::parse(caller_uri)?, caller_source.to_string())
            .map_err(std::io::Error::other)?;
        coordinator.transition_to_ready(
            coordinator.index().file_count(),
            coordinator.index().symbol_count(),
        );

        let (line, character) = position_of(util_source, "format_money {")?;
        let rename_result = server.handle_rename_workspace(Some(rename_params(
            util_uri,
            line,
            character,
            "render_money",
        )));

        let Err(refusal) = rename_result else {
            return Err(format!(
                "blocked pilot rename must produce a structured error, got: {rename_result:?}"
            )
            .into());
        };
        assert_eq!(refusal.code, -32602, "blocker refusal code: {refusal:?}");
        assert!(
            refusal.message.contains("format_money")
                && refusal.message.contains("exported by module 'Block::Util'"),
            "refusal message must name the blocker: {refusal:?}"
        );
        let Some(data) = refusal.data.as_ref() else {
            return Err(format!("refusal must carry structured blocker data: {refusal:?}").into());
        };
        let blockers = data
            .get("blockers")
            .and_then(Value::as_array)
            .ok_or("refusal data must carry a blockers array")?;
        assert!(
            !blockers.is_empty(),
            "at least one blocker description must travel with the refusal: {data}"
        );

        Ok(())
    }

    /// Regression (#5016 item 2): generation N+1 open document must not drive
    /// `package_rename_live_pilot_workspace_edit` from an indexed generation N
    /// workspace snapshot.
    #[cfg(feature = "workspace")]
    #[test]
    fn package_rename_live_pilot_skips_generation_stale_workspace_index()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let request_uri = "file:///workspace/lib/Pilot/Pkg.pm";
        let caller_uri = "file:///workspace/lib/Pilot/Caller.pm";
        let request_source = "package Pilot::Pkg;\nsub target { 1 }\n1;\n";
        let caller_source = "package Pilot::Caller;\nsub run { Pilot::Pkg::target(); }\n1;\n";
        let request_source_v2 = "package Pilot::Pkg;\nsub target { 1 }\n# stale\n1;\n";
        server.test_apply_did_open(request_uri, request_source, 1)?;
        server.test_apply_did_open(caller_uri, caller_source, 1)?;

        let coordinator = server.coordinator().ok_or("missing workspace index coordinator")?;
        coordinator
            .index()
            .index_file(url::Url::parse(request_uri)?, request_source.to_string())
            .map_err(std::io::Error::other)?;
        coordinator
            .index()
            .index_file(url::Url::parse(caller_uri)?, caller_source.to_string())
            .map_err(std::io::Error::other)?;
        coordinator.transition_to_ready(
            coordinator.index().file_count(),
            coordinator.index().symbol_count(),
        );

        server
            .test_replace_document_without_index(request_uri, request_source_v2, 2)
            .map_err(std::io::Error::other)?;
        assert!(
            server.workspace_index_stale_for_document(request_uri),
            "test setup must leave the request document newer than the workspace index"
        );

        let (line, character) = position_of(request_source_v2, "target {")?;
        let rename_result = server
            .handle_rename_workspace(Some(rename_params(request_uri, line, character, "renamed")))?
            .ok_or("missing generation-stale package rename result")?;

        let changes = rename_result
            .get("changes")
            .and_then(Value::as_object)
            .ok_or("missing generation-stale workspace edit changes")?;
        assert!(
            !changes.contains_key(caller_uri),
            "stale workspace index must not drive cross-file package pilot edits: {rename_result}"
        );
        let request_edits = changes
            .get(request_uri)
            .and_then(Value::as_array)
            .ok_or("missing generation-stale same-file edits")?;
        assert!(
            !request_edits.is_empty(),
            "generation-stale package rename should still fall back to same-file edits: {rename_result}"
        );

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn add_qualified_document_rename_edits_filters_contexts_and_deduplicates()
    -> Result<(), Box<dyn std::error::Error>> {
        let uri = "file:///workspace/lib/Caller.pm";
        let source = concat!(
            "My::Pkg::target();\n",
            "My::Pkg::target();\n",
            "&My::Pkg::target();\n",
            "Other::My::Pkg::target();\n",
            "λMy::Pkg::target();\n",
            "My::Pkg::targetλ();\n",
            "My::Pkg::target_suffix();\n",
            "My::Pkg::target::child();\n",
            "Other'My::Pkg::target();\n",
            "My::Pkg::target'child();\n",
            "my $My::Pkg::target;\n",
            "local $My::Pkg::target;\n",
            "@My::Pkg::target = ();\n",
            "%My::Pkg::target = ();\n",
            "# My::Pkg::target();\n",
            "my $s = \"My::Pkg::target()\";\n",
        );
        let mut grouped: std::collections::BTreeMap<String, Vec<serde_json::Value>> =
            std::collections::BTreeMap::new();
        let mut seen = std::collections::BTreeSet::new();

        add_qualified_document_rename_edits(
            &mut grouped,
            &mut seen,
            uri,
            source,
            "My::Pkg::target",
            "My::Pkg".len(),
            "target".len(),
            "renamed",
            |offset| perl_position_tracking::offset_to_utf16_line_col(source, offset),
        );

        let edits = grouped.get(uri).ok_or("missing qualified call edits")?;
        assert_eq!(
            edits.len(),
            3,
            "only standalone qualified calls (including the `&` call form) outside comments, \
             strings, and sigiled variable references should be edited"
        );
        assert!(
            edits.iter().all(|edit| edit.get("newText").and_then(Value::as_str) == Some("renamed")),
            "all accepted qualified call edits should use the requested bare replacement"
        );

        add_qualified_document_rename_edits(
            &mut grouped,
            &mut seen,
            uri,
            source,
            "My::Pkg::target",
            "My::Pkg".len(),
            "target".len(),
            "renamed",
            |offset| perl_position_tracking::offset_to_utf16_line_col(source, offset),
        );

        let deduped_edits = grouped.get(uri).ok_or("missing deduped qualified call edits")?;
        assert_eq!(
            deduped_edits.len(),
            3,
            "re-scanning the same document must not produce duplicate edits"
        );

        Ok(())
    }

    #[test]
    fn rename_edit_to_lsp_text_edit_expands_sigil_for_bare_span()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let uri = "file:///workspace/lib/Sigil.pm";
        let source = "my $value = $value;\n";
        server.test_apply_did_open(uri, source, 1)?;
        let bare_start = source.rfind("value").ok_or("missing bare variable reference")?;
        let bare_end = bare_start + "value".len();
        let edit = RenameEdit {
            location: perl_parser_core::SourceLocation { start: bare_start, end: bare_end },
            new_text: "$renamed".to_string(),
        };
        let documents = server.documents_guard();
        let doc = server.get_document(&documents, uri).ok_or("missing opened document")?;

        let lsp_edit = server.rename_edit_to_lsp_text_edit(doc, &edit, "$renamed");
        assert_eq!(lsp_edit.get("newText").and_then(Value::as_str), Some("$renamed"));
        assert_eq!(lsp_edit["range"]["start"]["character"], serde_json::json!(12));
        assert_eq!(lsp_edit["range"]["end"]["character"], serde_json::json!(18));

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn workspace_edit_covers_required_changes_requires_superset()
    -> Result<(), Box<dyn std::error::Error>> {
        let required = serde_json::json!({
            "changes": {
                "file:///workspace/lib/Pkg.pm": [{
                    "range": {
                        "start": { "line": 1, "character": 4 },
                        "end": { "line": 1, "character": 10 }
                    },
                    "newText": "renamed"
                }]
            }
        });
        let candidate = serde_json::json!({
            "changes": {
                "file:///workspace/lib/Pkg.pm": [{
                    "range": {
                        "start": { "line": 1, "character": 4 },
                        "end": { "line": 1, "character": 10 }
                    },
                    "newText": "renamed"
                }],
                "file:///workspace/lib/Caller.pm": [{
                    "range": {
                        "start": { "line": 2, "character": 20 },
                        "end": { "line": 2, "character": 26 }
                    },
                    "newText": "renamed"
                }]
            }
        });
        let missing = serde_json::json!({
            "changes": {
                "file:///workspace/lib/Caller.pm": [{
                    "range": {
                        "start": { "line": 2, "character": 20 },
                        "end": { "line": 2, "character": 26 }
                    },
                    "newText": "renamed"
                }]
            }
        });
        let wrong_text = serde_json::json!({
            "changes": {
                "file:///workspace/lib/Pkg.pm": [{
                    "range": {
                        "start": { "line": 1, "character": 4 },
                        "end": { "line": 1, "character": 10 }
                    },
                    "newText": "other"
                }]
            }
        });

        assert!(LspServer::workspace_edit_covers_required_changes(&candidate, &required));
        assert!(!LspServer::workspace_edit_covers_required_changes(&missing, &required));
        assert!(!LspServer::workspace_edit_covers_required_changes(&wrong_text, &required));

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn package_rename_open_document_qualified_workspace_edit_uses_indexed_non_live_docs()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let request_uri = "file:///workspace/lib/Indexed/Pkg.pm";
        let caller_uri = "file:///workspace/lib/Indexed/Caller.pm";
        let request_source = "package Indexed::Pkg;\nsub target { 1 }\n1;\n";
        let caller_source = "package Indexed::Caller;\nsub run { Indexed::Pkg::target(); }\n1;\n";

        server.test_handle_did_open(Some(serde_json::json!({
            "textDocument": {
                "uri": request_uri,
                "text": request_source,
                "languageId": "perl",
                "version": 1
            }
        })))?;

        let index = crate::workspace_index::WorkspaceIndex::new();
        index.index_file_str(request_uri, request_source)?;
        index.index_file_str(caller_uri, caller_source)?;
        let key = crate::workspace_index::SymbolKey {
            pkg: "Indexed::Pkg".into(),
            name: "target".into(),
            sigil: None,
            kind: crate::workspace_index::SymKind::Sub,
        };

        let (workspace_edit, edit_count, fallback_state) = server
            .package_rename_open_document_qualified_workspace_edit(
                Some(&index),
                request_uri,
                &key,
                "renamed",
            )
            .ok_or("missing indexed qualified workspace edit")?;

        assert_eq!(edit_count, 2);
        assert_eq!(fallback_state, "workspace_index");
        let changes = workspace_edit
            .get("changes")
            .and_then(Value::as_object)
            .ok_or("missing workspace edit changes")?;
        assert!(
            changes.contains_key(request_uri),
            "request document declaration edit should be preserved: {workspace_edit}"
        );
        assert!(
            changes.contains_key(caller_uri),
            "indexed non-live caller edit should be included: {workspace_edit}"
        );

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn package_rename_open_document_qualified_workspace_edit_rejects_comment_string_anchors()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let request_uri = "file:///workspace/lib/Comment/Pkg.pm";
        let caller_uri = "file:///workspace/lib/Comment/Caller.pm";
        let request_source = concat!(
            "package Comment::Pkg;\n",
            "# sub target { 1 }\n",
            "my $s = 'sub target { 1 }';\n",
            "1;\n",
        );
        let caller_source = "package Comment::Caller;\nsub run { Comment::Pkg::target(); }\n1;\n";
        server.test_apply_did_open(request_uri, request_source, 1)?;
        server.test_apply_did_open(caller_uri, caller_source, 1)?;

        let key = crate::workspace_index::SymbolKey {
            pkg: "Comment::Pkg".into(),
            name: "target".into(),
            sigil: None,
            kind: crate::workspace_index::SymKind::Sub,
        };

        assert!(
            server
                .package_rename_open_document_qualified_workspace_edit(
                    None,
                    request_uri,
                    &key,
                    "renamed",
                )
                .is_none(),
            "comment or string text must not seed package rename declaration anchors"
        );

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn package_rename_open_document_qualified_workspace_edit_rejects_block_scoped_package_mismatch()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let request_uri = "file:///workspace/lib/Block/Pkg.pm";
        let caller_uri = "file:///workspace/lib/Block/Caller.pm";
        let request_source = concat!(
            "package Block::Outer;\n",
            "{\n",
            "    package Block::Inner;\n",
            "}\n",
            "sub target { 1 }\n",
            "1;\n",
        );
        let caller_source = "package Block::Caller;\nsub run { Block::Inner::target(); }\n1;\n";
        server.test_handle_did_open(Some(serde_json::json!({
            "textDocument": {
                "uri": request_uri,
                "text": request_source,
                "languageId": "perl",
                "version": 1
            }
        })))?;
        server.test_apply_did_open(caller_uri, caller_source, 1)?;

        let key = crate::workspace_index::SymbolKey {
            pkg: "Block::Inner".into(),
            name: "target".into(),
            sigil: None,
            kind: crate::workspace_index::SymKind::Sub,
        };

        assert!(
            server
                .package_rename_open_document_qualified_workspace_edit(
                    None,
                    request_uri,
                    &key,
                    "renamed",
                )
                .is_none(),
            "a block-scoped package declaration must not claim later outer-scope sub declarations"
        );

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn package_rename_open_document_qualified_workspace_edit_uses_disk_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let request_path = temp.path().join("lib").join("Disk").join("Pkg.pm");
        let caller_path = temp.path().join("lib").join("Disk").join("Caller.pm");
        let request_parent = request_path.parent().ok_or("missing request parent")?;
        let caller_parent = caller_path.parent().ok_or("missing caller parent")?;
        std::fs::create_dir_all(request_parent)?;
        std::fs::create_dir_all(caller_parent)?;

        let request_source = "package Disk::Pkg;\nsub target { 1 }\n1;\n";
        let caller_source = "package Disk::Caller;\nsub run { Disk::Pkg::target(); }\n1;\n";
        std::fs::write(&request_path, request_source)?;
        std::fs::write(&caller_path, caller_source)?;

        let server = LspServer::default();
        let root_uri = perl_uri::fs_path_to_uri(temp.path())?;
        let request_uri = perl_uri::fs_path_to_uri(&request_path)?;
        let caller_uri = perl_uri::fs_path_to_uri(&caller_path)?;
        server.test_set_workspace_folder_uris(&[root_uri.as_str()]);
        server.test_handle_did_open(Some(serde_json::json!({
            "textDocument": {
                "uri": request_uri,
                "text": request_source,
                "languageId": "perl",
                "version": 1
            }
        })))?;

        let key = crate::workspace_index::SymbolKey {
            pkg: "Disk::Pkg".into(),
            name: "target".into(),
            sigil: None,
            kind: crate::workspace_index::SymKind::Sub,
        };

        let (workspace_edit, edit_count, fallback_state) = server
            .package_rename_open_document_qualified_workspace_edit(
                None,
                &request_uri,
                &key,
                "renamed",
            )
            .ok_or("missing disk qualified workspace edit")?;

        assert_eq!(edit_count, 2);
        assert_eq!(fallback_state, "workspace_disk");
        let changes = workspace_edit
            .get("changes")
            .and_then(Value::as_object)
            .ok_or("missing workspace edit changes")?;
        assert!(
            changes.contains_key(&workspace_edit_uri_key(&request_uri)),
            "request document declaration edit should be preserved: {workspace_edit}"
        );
        assert!(
            changes.contains_key(&workspace_edit_uri_key(&caller_uri)),
            "disk-discovered caller edit should be included: {workspace_edit}"
        );

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn package_rename_open_document_qualified_workspace_edit_skips_truncated_disk_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let request_path = temp.path().join("lib").join("DiskCap").join("Pkg.pm");
        let caller_dir = temp.path().join("lib").join("DiskCap").join("callers");
        let request_parent = request_path.parent().ok_or("missing request parent")?;
        std::fs::create_dir_all(request_parent)?;
        std::fs::create_dir_all(&caller_dir)?;

        let request_source = "package DiskCap::Pkg;\nsub target { 1 }\n1;\n";
        std::fs::write(&request_path, request_source)?;
        for idx in 0..513 {
            let caller_path = caller_dir.join(format!("Caller{idx}.pm"));
            std::fs::write(
                caller_path,
                format!(
                    "package DiskCap::Caller{idx};\nsub run {{ DiskCap::Pkg::target(); }}\n1;\n"
                ),
            )?;
        }

        let server = LspServer::default();
        let root_uri = perl_uri::fs_path_to_uri(temp.path())?;
        let request_uri = perl_uri::fs_path_to_uri(&request_path)?;
        server.test_set_workspace_folder_uris(&[root_uri.as_str()]);
        server.test_handle_did_open(Some(serde_json::json!({
            "textDocument": {
                "uri": request_uri,
                "text": request_source,
                "languageId": "perl",
                "version": 1
            }
        })))?;

        let key = crate::workspace_index::SymbolKey {
            pkg: "DiskCap::Pkg".into(),
            name: "target".into(),
            sigil: None,
            kind: crate::workspace_index::SymKind::Sub,
        };

        assert!(
            server
                .package_rename_open_document_qualified_workspace_edit(
                    None,
                    &request_uri,
                    &key,
                    "renamed",
                )
                .is_none(),
            "disk fallback must refuse rather than emit edits from a truncated file set"
        );

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn package_rename_disk_scan_roots_use_workspace_folder_or_root_path()
    -> Result<(), Box<dyn std::error::Error>> {
        let workspace_temp = tempfile::tempdir()?;
        let root_temp = tempfile::tempdir()?;
        let workspace_doc = workspace_temp.path().join("lib").join("Folder").join("Doc.pm");
        let workspace_doc_parent = workspace_doc.parent().ok_or("missing workspace doc parent")?;
        std::fs::create_dir_all(workspace_doc_parent)?;

        let server = LspServer::default();
        let workspace_root_uri = perl_uri::fs_path_to_uri(workspace_temp.path())?;
        let workspace_doc_uri = perl_uri::fs_path_to_uri(&workspace_doc)?;
        server.test_set_workspace_folder_uris(&[workspace_root_uri.as_str()]);
        assert_eq!(
            server.package_rename_disk_scan_roots(&workspace_doc_uri),
            vec![workspace_temp.path().to_path_buf()],
            "workspace folder provenance should win when the request URI belongs to it"
        );

        let server = LspServer::default();
        server.test_set_root_path(root_temp.path().to_path_buf());
        assert_eq!(
            server.package_rename_disk_scan_roots("file:///outside/Doc.pm"),
            vec![root_temp.path().to_path_buf()],
            "root_path should be the disk-scan fallback when no workspace folder matches"
        );

        Ok(())
    }

    #[test]
    fn normalize_rename_target_rejects_invalid_targets() -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();

        assert_eq!(server.normalize_rename_target(Some("$value"), "renamed")?, "$renamed");
        assert_eq!(server.normalize_rename_target(Some("$value"), "$renamed")?, "$renamed");
        assert_eq!(server.normalize_rename_target(Some("target"), "renamed")?, "renamed");

        // Non-sigiled (subroutine/package) targets renamed to a reserved keyword are rejected
        // by the handler guard — `sub if {}` / `package for` are Perl syntax errors.
        assert!(
            server.normalize_rename_target(Some("greet"), "if").is_err(),
            "renaming a subroutine to a reserved keyword must be rejected"
        );
        assert!(
            server.normalize_rename_target(Some("helper"), "while").is_err(),
            "renaming a subroutine to a control-flow keyword must be rejected"
        );
        // Sigiled (variable) targets may take keyword names — the sigil disambiguates (`$if`).
        assert_eq!(server.normalize_rename_target(Some("$flag"), "$if")?, "$if");
        assert_eq!(server.normalize_rename_target(Some("$flag"), "if")?, "$if");

        assert!(
            server.normalize_rename_target(Some("$value"), "").is_err(),
            "empty requested names must be rejected"
        );
        assert!(
            server.normalize_rename_target(Some("$value"), "@renamed").is_err(),
            "sigiled renames must preserve the current symbol sigil"
        );
        assert!(
            server.normalize_rename_target(Some("$value"), "bad-name").is_err(),
            "sigiled symbols still require valid Perl identifier bodies"
        );
        assert!(
            server.normalize_rename_target(Some("target"), "bad-name").is_err(),
            "bare symbols still require valid Perl identifiers"
        );

        Ok(())
    }

    /// Perl's reserved-word check is case-sensitive: only the exact lowercase
    /// spellings in `RENAME_KEYWORDS` are reserved. `If`, `WHILE`, and `For` are
    /// ordinary, unreserved subroutine names.
    #[test]
    fn normalize_rename_target_keyword_check_is_case_sensitive()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();

        assert_eq!(server.normalize_rename_target(Some("greet"), "If")?, "If");
        assert_eq!(server.normalize_rename_target(Some("greet"), "WHILE")?, "WHILE");
        assert_eq!(server.normalize_rename_target(Some("greet"), "For")?, "For");

        // The lowercase spellings remain rejected.
        assert!(server.normalize_rename_target(Some("greet"), "if").is_err());
        assert!(server.normalize_rename_target(Some("greet"), "while").is_err());

        Ok(())
    }

    /// A bare (non-sigiled) current symbol is a subroutine/package target — a
    /// sigil-prefixed requested name for it is not a valid bareword identifier
    /// and must be rejected as an invalid identifier, regardless of whether the
    /// bare name underneath happens to be a keyword.
    #[test]
    fn normalize_rename_target_rejects_sigil_prefixed_name_for_bare_symbol() {
        let server = LspServer::default();

        assert!(
            server.normalize_rename_target(Some("greet"), "$if").is_err(),
            "a subroutine rename target must not carry a sigil"
        );
        assert!(
            server.normalize_rename_target(Some("greet"), "$helper").is_err(),
            "a subroutine rename target must not carry a sigil, even for a non-keyword name"
        );
    }

    /// Fully qualified names (`Package::name`) are not valid bare identifiers
    /// under the current `is_valid_identifier` character rules (`::` is not
    /// alphanumeric or `_`), so they are rejected as invalid identifiers —
    /// independent of whether the trailing segment is a reserved keyword.
    #[test]
    fn normalize_rename_target_rejects_fully_qualified_name() {
        let server = LspServer::default();

        assert!(
            server.normalize_rename_target(Some("greet"), "Foo::if").is_err(),
            "fully qualified names are rejected as invalid identifiers"
        );
        assert!(
            server.normalize_rename_target(Some("greet"), "Foo::helper").is_err(),
            "fully qualified names are rejected even when the tail is not a keyword"
        );
    }

    #[test]
    fn is_valid_identifier_rejects_invalid_edges() {
        let server = LspServer::default();

        assert!(!server.is_valid_identifier(""));
        assert!(!server.is_valid_identifier("1bad"));
        assert!(!server.is_valid_identifier("bad-name"));
        assert!(server.is_valid_identifier("_good1"));
    }

    #[test]
    fn token_helpers_reject_empty_standalone_sigil_and_non_identifier_offsets()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();

        assert_eq!(server.get_token_at_position("", 0), "");
        assert_eq!(server.get_token_bounds("", 4), (4, 4));
        assert_eq!(server.get_token_at_position("$", 0), "");
        assert_eq!(server.get_token_bounds("$", 0), (0, 0));
        assert_eq!(server.get_token_at_position(";", 0), "");
        assert_eq!(server.get_token_bounds(";", 0), (0, 0));
        assert_eq!(server.get_token_at_position("target;", "target".len()), "target");
        assert_eq!(server.get_token_bounds("target;", "target".len()), (0, "target".len()));

        assert_eq!(LspServer::token_byte_span_in_line("", 0), None);
        assert_eq!(LspServer::token_byte_span_in_line("   ", 1), None);
        assert_eq!(
            LspServer::token_byte_span_in_line("prefix target", "prefix target".len()),
            Some(("prefix ".len(), "prefix target".len())),
            "line-local token spans should support cursor-at-line-end token offsets"
        );

        Ok(())
    }

    #[test]
    fn rename_guard_tracks_escaped_quotes_and_comment_boundaries()
    -> Result<(), Box<dyn std::error::Error>> {
        let single = r#"my $s = 'don\'t stop'; my $x = 1;"#;
        let single_inside = single.find("stop").ok_or("missing single quoted text")?;
        let single_after = single.find("my $x").ok_or("missing code after single string")?;
        assert!(LspServer::offset_is_inside_quoted_string(single, single_inside));
        assert!(!LspServer::offset_is_inside_quoted_string(single, single_after));

        let double = r#"my $s = "he said \"ok\""; my $x = 1;"#;
        let double_inside = double.find("ok").ok_or("missing escaped double quoted text")?;
        let double_after = double.find("my $x").ok_or("missing code after double string")?;
        assert!(LspServer::offset_is_inside_quoted_string(double, double_inside));
        assert!(!LspServer::offset_is_inside_quoted_string(double, double_after));

        let comment = "# \"commented\"\nmy $x = 1;";
        let code_after_comment = comment.find("my $x").ok_or("missing code after comment")?;
        assert!(!LspServer::offset_is_inside_quoted_string(comment, code_after_comment));

        Ok(())
    }

    /// `prepareRename` refuses package names and nothing else (#9827).
    ///
    /// The refusal has to be narrow: a blanket null would "fix" the silent no-op
    /// by removing rename from the editor entirely. Each package position below
    /// is therefore paired with an ordinary identifier — in the same file, and
    /// for the block form inside the very same declaration — that must still
    /// prepare normally.
    #[test]
    fn prepare_rename_refuses_package_names_without_refusing_ordinary_symbols()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let uri = "file:///workspace/lib/Greeter.pm";
        let source = "package Greeter;\nuse Helper::Util;\nmy $note = 1;\nsub greet { return $note; }\npackage Inner { sub ping { return 2; } }\n";
        server.test_apply_did_open(uri, source, 1)?;

        let prepare_at =
            |needle: &str, delta: usize| -> Result<Value, Box<dyn std::error::Error>> {
                let offset = source.find(needle).ok_or("fixture position missing")? + delta;
                let (line, character) = {
                    let before = &source[..offset];
                    let line = before.matches('\n').count();
                    let line_start = before.rfind('\n').map_or(0, |idx| idx + 1);
                    (line, source[line_start..offset].chars().map(char::len_utf16).sum::<usize>())
                };
                Ok(server
                    .handle_prepare_rename(Some(serde_json::json!({
                        "textDocument": { "uri": uri },
                        "position": { "line": line, "character": character }
                    })))?
                    .ok_or("prepareRename produced no response")?)
            };

        for (needle, delta, what) in [
            ("Greeter;", 2, "a statement-form package declaration name"),
            ("Helper::Util", 2, "a module name in a use statement"),
            ("Inner {", 2, "a block-form package declaration name"),
        ] {
            assert_eq!(
                prepare_at(needle, delta)?,
                serde_json::json!(null),
                "prepareRename must not offer a rename box on {what}"
            );
        }

        for (needle, delta, what) in [
            ("greet {", 2, "a subroutine declared inside a package"),
            ("$note = 1", 2, "a lexical variable"),
            ("ping {", 2, "a subroutine inside a package block"),
        ] {
            let prepared = prepare_at(needle, delta)?;
            assert_ne!(
                prepared,
                serde_json::json!(null),
                "the package refusal must not reach {what}; got null"
            );
        }

        Ok(())
    }

    #[test]
    fn prepare_rename_refuses_comment_regions_and_preserves_code()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let uri = "file:///workspace/CommentRegions.pl";
        let source = "my $note = 1;\nsub wave { return $note; }\nwave(); # wave $note\n# 😀 wave $note\n=pod\nwave $note\n=cut\nwave();\n__DATA__\nwave $note\n";
        server.test_apply_did_open(uri, source, 1)?;

        for (line, character) in [(2, 10), (2, 15), (3, 5), (3, 10), (5, 0), (5, 5), (9, 0), (9, 5)]
        {
            let prepared = server.handle_prepare_rename(Some(serde_json::json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character }
            })))?;
            assert_eq!(
                prepared,
                Some(serde_json::Value::Null),
                "non-code position {line}:{character}"
            );
        }

        for (line, start, end, placeholder) in
            [(0, 3, 8, "$note"), (1, 4, 8, "wave"), (7, 0, 4, "wave")]
        {
            let prepared = server.handle_prepare_rename(Some(serde_json::json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": start }
            })))?;
            assert_eq!(
                prepared,
                Some(serde_json::json!({
                    "range": {
                        "start": { "line": line, "character": start },
                        "end": { "line": line, "character": end }
                    },
                    "placeholder": placeholder
                }))
            );
        }
        Ok(())
    }

    #[test]
    fn prepare_rename_returns_null_for_blocked_or_missing_symbols()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        let uri = "file:///workspace/lib/Blocked.pm";
        let source = "use Moo;\nhas name => (is => 'ro');\nsub run { 1 }\n";
        server.test_apply_did_open(uri, source, 1)?;

        let blocked = server.handle_prepare_rename(Some(serde_json::json!({
            "textDocument": { "uri": uri },
            "position": { "line": 1, "character": 5 }
        })))?;
        assert_eq!(blocked, Some(serde_json::json!(null)));

        let punctuation = server.handle_prepare_rename(Some(serde_json::json!({
            "textDocument": { "uri": uri },
            "position": { "line": 2, "character": 10 }
        })))?;
        assert_eq!(punctuation, Some(serde_json::json!(null)));

        let missing_document = server.handle_prepare_rename(Some(serde_json::json!({
            "textDocument": { "uri": "file:///workspace/lib/Missing.pm" },
            "position": { "line": 0, "character": 0 }
        })))?;
        assert_eq!(missing_document, Some(serde_json::json!(null)));

        Ok(())
    }

    #[test]
    fn token_helpers_work_with_non_ascii_prefix() -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        // "# café\n" — 'é' (U+00E9) is 2 UTF-8 bytes; the line is 9 bytes, 8 chars.
        // Byte offset of '$' on line 2 = 9 + 3 = 12 (after "# café\nmy ").
        let text = "# café\nmy $foo = 1;";
        let dollar_offset = text.find('$').ok_or("missing sigil")?; // byte 12

        let token = server.get_token_at_position(text, dollar_offset);
        assert_eq!(token, "$foo", "byte offset must not be treated as char index");

        let (start, end) = server.get_token_bounds(text, dollar_offset);
        assert_eq!(&text[start..end], "$foo");
        Ok(())
    }

    #[test]
    fn rename_guard_detects_dynamic_typeglob_string_positions()
    -> Result<(), Box<dyn std::error::Error>> {
        let text = r#"*{"Mojolicious::Routes::Route::$name"} = sub { $cb->(@_) };"#;
        let string_offset = text.find("Routes::Route").ok_or("missing dynamic package")? + 2;
        let code_offset = text.find("$cb").ok_or("missing callback")? + 1;

        assert!(LspServer::offset_is_inside_quoted_string(text, string_offset));
        assert!(!LspServer::offset_is_inside_quoted_string(text, code_offset));
        Ok(())
    }

    #[test]
    fn rename_guard_uses_byte_offsets_with_unicode_prefix() -> Result<(), Box<dyn std::error::Error>>
    {
        let text = "my $emoji = \"🚀🚀🚀🚀🚀🚀🚀🚀🚀🚀\";\n*{\"Mojolicious::Routes::Route::$name\"} = sub { $cb->(@_) };";
        let string_offset = text.find("Routes::Route").ok_or("missing dynamic package")? + 2;
        let code_offset = text.find("$cb").ok_or("missing callback")? + 1;

        assert!(LspServer::offset_is_inside_quoted_string(text, string_offset));
        assert!(!LspServer::offset_is_inside_quoted_string(text, code_offset));
        Ok(())
    }

    #[test]
    fn rename_guard_detects_unquoted_generated_accessors() -> Result<(), Box<dyn std::error::Error>>
    {
        let text = "use Moo;\nhas routes      => (is => 'ro');\nhas title => 1; has slug => 1;\nsub routes { 1 }\n";
        let accessor_offset = text.find("routes      =>").ok_or("missing has accessor")? + 2;
        let same_line_accessor_offset =
            text.find("slug =>").ok_or("missing same-line has accessor")? + 2;
        let sub_offset = text.rfind("routes").ok_or("missing sub name")? + 2;

        assert!(LspServer::offset_is_generated_accessor_declaration(text, accessor_offset));
        assert!(LspServer::offset_is_generated_accessor_declaration(
            text,
            same_line_accessor_offset
        ));
        assert!(!LspServer::offset_is_generated_accessor_declaration(text, sub_offset));
        Ok(())
    }

    #[test]
    fn rename_guard_detects_quoted_generated_accessors() -> Result<(), Box<dyn std::error::Error>> {
        let text = "use Moose;\nhas 'name' => (is => 'rw');\nhas'compact' => 1;\nhas '+extended' => 1;\nhas + 'spaced' => 1;\nhas ('wrapped') => 1;\nhash name => 1;\n";
        let accessor_offset = text.find("name' =>").ok_or("missing quoted accessor")? + 1;
        let compact_accessor_offset =
            text.find("compact' =>").ok_or("missing compact accessor")? + 1;
        let extended_accessor_offset =
            text.find("extended' =>").ok_or("missing extended accessor")? + 1;
        let spaced_accessor_offset = text.find("spaced' =>").ok_or("missing spaced accessor")? + 1;
        let wrapped_accessor_offset =
            text.find("wrapped') =>").ok_or("missing wrapped accessor")? + 1;
        let hash_offset = text.rfind("name").ok_or("missing hash key")? + 1;

        assert!(LspServer::offset_is_generated_accessor_declaration(text, accessor_offset));
        assert!(LspServer::offset_is_generated_accessor_declaration(text, compact_accessor_offset));
        assert!(LspServer::offset_is_generated_accessor_declaration(
            text,
            extended_accessor_offset
        ));
        assert!(LspServer::offset_is_generated_accessor_declaration(text, spaced_accessor_offset));
        assert!(LspServer::offset_is_generated_accessor_declaration(text, wrapped_accessor_offset));
        assert!(!LspServer::offset_is_generated_accessor_declaration(text, hash_offset));
        Ok(())
    }
}
