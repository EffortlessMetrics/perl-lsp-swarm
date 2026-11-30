//! Shared runtime policy for every formatting request surface.
//!
//! The formatter libraries decide whether a result was applied, unchanged,
//! refused, or not proven. This module admits one current source/configuration
//! snapshot, binds cancellation, and projects that typed result onto LSP.
//! Multi-range plan geometry and live `textDocument/rangesFormatting`
//! wiring share this module; compose edge units cover empty-point and
//! same-line adjacent edit composition.

use super::super::{
    GLOBAL_CANCELLATION_REGISTRY, INVALID_REQUEST, JsonRpcError, JsonRpcId, LspServer,
    PerlLspCancellationToken, Value, json,
};
use crate::cancellation::RequestCleanupGuard;
use crate::convert::{WirePosition, WireRange};
use crate::features::formatting::{
    CodeFormatter, FormatContext, FormatTextEdit, FormattingDecision, FormattingError,
    FormattingOptions, PerlTidyConfig,
};
use crate::protocol::{CONTENT_MODIFIED, REQUEST_CANCELLED, invalid_params, req_position, req_uri};
use perl_lsp_rs_core::config::FormatterMode;
use perl_lsp_rs_core::features::ids::{
    LSP_FORMATTING, LSP_ON_TYPE_FORMATTING, LSP_RANGE_FORMATTING, LSP_RANGES_FORMATTING,
};
use perl_lsp_rs_core::tooling::perltidy::native::{FormatDisposition, FormatEngine};
use serde::Serialize;

const PROVIDER: &str = "formatting";
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

impl LspServer {
    fn canonical_uri(&self, raw: &str) -> String {
        let normalized = self.normalize_uri_key(raw);
        let bytes = normalized.as_bytes();
        let mut canonical = String::with_capacity(normalized.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%'
                && index + 2 < bytes.len()
                && let (Some(high), Some(low)) =
                    (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
                let decoded = (high << 4) | low;
                if is_uri_unreserved(decoded) {
                    canonical.push(decoded as char);
                    index += 3;
                    continue;
                }
            }
            canonical.push(bytes[index] as char);
            index += 1;
        }
        canonical
    }

    fn formatter_for(&self, config: PerlTidyConfig, mode: FormatterMode) -> CodeFormatter {
        #[cfg(any(test, feature = "expose_lsp_test_api"))]
        if let Some(runtime) = self.formatter_runtime_override.lock().clone() {
            return CodeFormatter::with_runtime_and_config_and_mode(runtime, config, mode);
        }

        CodeFormatter::with_config_and_mode(config, mode)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Surface {
    Document,
    Range,
    Ranges,
    OnType,
}

impl Surface {
    const fn method(self) -> &'static str {
        match self {
            Self::Document => "textDocument/formatting",
            Self::Range => "textDocument/rangeFormatting",
            Self::Ranges => "textDocument/rangesFormatting",
            Self::OnType => "textDocument/onTypeFormatting",
        }
    }

    const fn feature_id(self) -> &'static str {
        match self {
            Self::Document => LSP_FORMATTING,
            Self::Range => LSP_RANGE_FORMATTING,
            Self::Ranges => LSP_RANGES_FORMATTING,
            Self::OnType => LSP_ON_TYPE_FORMATTING,
        }
    }
}

#[derive(Debug, Clone)]
struct EffectiveConfig {
    configured_enabled: bool,
    configured_mode: FormatterMode,
    mode: FormatterMode,
    perltidy: PerlTidyConfig,
    fingerprint: String,
}

#[derive(Serialize)]
struct ConfigIdentity<'a> {
    configured_enabled: bool,
    configured_mode: FormatterMode,
    mode: FormatterMode,
    perltidy: &'a PerlTidyConfig,
}

#[derive(Debug, Clone)]
struct Snapshot {
    surface: Surface,
    uri: String,
    uri_hash: String,
    text: String,
    version: i32,
    generation: u64,
    options: FormattingOptions,
    config: EffectiveConfig,
}

fn digest(text: &str) -> String {
    let mut hash = FNV_OFFSET;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    format!("{hash:016x}")
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn is_uri_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
}

fn value<T: Serialize>(item: &T) -> Value {
    serde_json::to_value(item).unwrap_or_else(|error| {
        json!({
            "serialization_error": error.to_string(),
        })
    })
}

fn default_options() -> FormattingOptions {
    FormattingOptions {
        tab_size: 4,
        insert_spaces: true,
        trim_trailing_whitespace: None,
        insert_final_newline: None,
        trim_final_newlines: None,
    }
}

fn options(params: &Value) -> Result<FormattingOptions, JsonRpcError> {
    match params.get("options") {
        None => Ok(default_options()),
        Some(options) => serde_json::from_value(options.clone())
            .map_err(|_| invalid_params("Invalid formatting options")),
    }
}

fn request_version(params: &Value) -> Option<i32> {
    params["textDocument"]["version"].as_i64().and_then(|number| i32::try_from(number).ok())
}

fn parse_range(value: &Value, label: &str) -> Result<WireRange, JsonRpcError> {
    let field = |pointer: &str, name: &str| -> Result<u32, JsonRpcError> {
        let raw = value
            .pointer(pointer)
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_params(&format!("Missing {label}.{name}")))?;
        u32::try_from(raw).map_err(|_| invalid_params(&format!("{label}.{name} exceeds u32::MAX")))
    };

    Ok(WireRange::new(
        WirePosition::new(
            field("/start/line", "start.line")?,
            field("/start/character", "start.character")?,
        ),
        WirePosition::new(
            field("/end/line", "end.line")?,
            field("/end/character", "end.character")?,
        ),
    ))
}

fn document_not_open(uri: &str) -> JsonRpcError {
    JsonRpcError { code: INVALID_REQUEST, message: format!("Document not open: {uri}"), data: None }
}

fn formatting_error_reason(error: &FormattingError) -> Value {
    match error {
        FormattingError::NativeNotProven(reason) => value(reason),
        FormattingError::PerltidyNotFound(_) => json!("perltidy_not_found"),
        FormattingError::PerltidyError(_) => json!("perltidy_error"),
        FormattingError::InvalidOutputEncoding => json!("invalid_output_encoding"),
        FormattingError::IoError(_) => json!("io_error"),
    }
}

/// Resolve the engine a requested mode actually executes.
///
/// Every [`FormatterMode`] must map to a distinct engine here. A mode that
/// shares an engine with another mode is a bare alias — a public distinction
/// the formatter cannot defend — which is exactly what `compat` was before
/// #7129 retired it. `formatter_modes_resolve_to_distinct_engines` in
/// `tests.rs` enforces that as a recurrence check.
fn actual_engine_for_mode(mode: FormatterMode) -> &'static str {
    match mode {
        FormatterMode::Native => "native",
        FormatterMode::ExternalLegacy => "external_legacy",
        FormatterMode::Off => "disabled",
    }
}

fn actual_engine_for_decision(decision: &FormattingDecision) -> &'static str {
    match decision.outcome.identity.actual_engine {
        FormatEngine::Native => "native",
        FormatEngine::ExternalLegacy => "external_legacy",
        FormatEngine::Disabled => "disabled",
        FormatEngine::Unknown => "unknown",
    }
}

fn actual_engine_for_decisions(decisions: &[FormattingDecision]) -> Option<&'static str> {
    let mut iter = decisions.iter();
    let first = actual_engine_for_decision(iter.next()?);
    if iter.all(|decision| actual_engine_for_decision(decision) == first) {
        Some(first)
    } else {
        Some("unknown")
    }
}

fn cancellation_token(
    id: Option<&JsonRpcId>,
    surface: Surface,
) -> Option<PerlLspCancellationToken> {
    let id = id?;
    if let Some(token) = GLOBAL_CANCELLATION_REGISTRY.get_token(id) {
        return Some(token);
    }
    let token = PerlLspCancellationToken::new(id.clone(), surface.method().to_string());
    let _ = GLOBAL_CANCELLATION_REGISTRY.register_token(token.clone());
    Some(token)
}

fn sanitized_outcome(decision: &FormattingDecision) -> Value {
    let mut outcome = value(&decision.outcome);
    if let Some(identity) = outcome.get_mut("identity").and_then(Value::as_object_mut)
        && let Some(Value::String(source_id)) = identity.remove("source_id")
    {
        identity.insert("source_id_hash".to_string(), json!(digest(&source_id)));
    }
    outcome
}

impl LspServer {
    fn surface_advertised(&self, surface: Surface) -> bool {
        let ids = self.advertised_feature_ids.lock();
        if !ids.is_empty() {
            return ids.contains(&surface.feature_id());
        }
        drop(ids);

        let advertised = self.advertised_features.lock();
        match surface {
            Surface::Document => advertised.formatting,
            Surface::Range | Surface::Ranges => advertised.range_formatting,
            // On-type availability must never be inferred from whole-document
            // formatting (#11955); it has its own advertised bit.
            Surface::OnType => advertised.on_type_formatting,
        }
    }

    /// Fail closed with method-not-advertised before parameter validation.
    fn ensure_surface_advertised(&self, surface: Surface) -> Result<(), JsonRpcError> {
        if self.surface_advertised(surface) {
            return Ok(());
        }
        Err(crate::protocol::method_not_advertised())
    }

    /// The shared config includes the first folder's TOML. Only single-file
    /// mode uses that value directly. In folder mode, resolve this field from
    /// the accepted client override, the owning project, and the pre-project
    /// baseline. An unset preference lets the editor choose the indentation.
    fn native_project_tabs(&self, uri: &str, shared_tabs: Option<bool>) -> Option<bool> {
        let folders = self.workspace_folders.lock();
        if folders.is_empty() {
            return shared_tabs;
        }
        let project_tabs = super::super::best_workspace_folder_for_doc(&folders, uri)
            .and_then(|folder| folder.project_config.as_ref())
            .and_then(|project| project.formatting.perltidy_tabs);
        drop(folders);
        let client_tabs = self.last_client_settings.lock().formatting_tabs;
        client_tabs.or(project_tabs).or_else(|| {
            self.server_config_baseline
                .lock()
                .as_ref()
                .map_or(shared_tabs, |base| base.perltidy_tabs)
        })
    }

    fn effective_formatting_config(&self, uri: &str) -> Result<EffectiveConfig, JsonRpcError> {
        let discovered_profile = self.discovered_perltidy_profile.lock().clone();
        let config = self.config.lock();
        let configured_enabled = config.perltidy_enabled;
        let configured_mode = config.formatting_engine;
        let mode = if configured_enabled { configured_mode } else { FormatterMode::Off };
        let mut perltidy = PerlTidyConfig {
            maximum_line_length: config.perltidy_maximum_line_length,
            indent_columns: config.perltidy_indent_columns,
            tabs: config.perltidy_tabs,
            opening_brace_on_new_line: config.perltidy_opening_brace_on_new_line,
            cuddled_else: config.perltidy_cuddled_else,
            space_after_keyword: config.perltidy_space_after_keyword,
            add_trailing_commas: config.perltidy_add_trailing_commas,
            vertical_alignment: config.perltidy_vertical_alignment,
            block_comment_indentation: config.perltidy_block_comment_indentation,
            profile: config.perltidy_profile.clone().or(discovered_profile),
            extra_args: config.perltidy_extra_args.clone(),
            timeout_secs: config.perltidy_timeout_secs,
        };
        drop(config);
        if mode == FormatterMode::Native {
            perltidy.tabs = self.native_project_tabs(uri, perltidy.tabs);
        }
        let identity = serde_json::to_string(&ConfigIdentity {
            configured_enabled,
            configured_mode,
            mode,
            perltidy: &perltidy,
        })
        .map_err(|error| JsonRpcError {
            code: -32603,
            message: format!("Failed to capture formatting configuration: {error}"),
            data: Some(json!({
                "error_kind": "invalid_configuration",
                "reason": "invalid_configuration",
            })),
        })?;

        Ok(EffectiveConfig {
            configured_enabled,
            configured_mode,
            mode,
            perltidy,
            fingerprint: digest(&identity),
        })
    }

    fn admit(&self, surface: Surface, params: &Value) -> Result<Snapshot, JsonRpcError> {
        self.ensure_surface_advertised(surface)?;

        let uri = self.normalize_uri_key(req_uri(params)?);
        let (text, version, generation) = {
            let documents = self.documents_guard();
            let document =
                self.get_document(&documents, &uri).ok_or_else(|| document_not_open(&uri))?;
            (
                document.text_for_user_answers().map(str::to_string),
                document.version,
                u64::from(document.current_generation()),
            )
        };
        let config = self.effective_formatting_config(&uri)?;
        let Some(text) = text else {
            let snapshot = Snapshot {
                surface,
                uri_hash: digest(&uri),
                uri,
                text: String::new(),
                version,
                generation,
                options: options(params)?,
                config,
            };
            return Err(self.stale_error(
                &snapshot,
                "full_sync_required",
                "Document requires a full-document resync before formatting.",
            ));
        };
        let snapshot = Snapshot {
            surface,
            uri_hash: digest(&self.canonical_uri(&uri)),
            uri,
            text,
            version,
            generation,
            options: options(params)?,
            config,
        };

        if request_version(params).is_some_and(|requested| requested != snapshot.version) {
            return Err(self.stale_error(
                &snapshot,
                "stale_source",
                "Formatting request version is stale.",
            ));
        }
        Ok(snapshot)
    }

    fn ensure_current(&self, snapshot: &Snapshot) -> Result<(), JsonRpcError> {
        self.ensure_current_with_engine(snapshot, None)
    }

    fn ensure_current_with_engine(
        &self,
        snapshot: &Snapshot,
        actual_engine: Option<&str>,
    ) -> Result<(), JsonRpcError> {
        let current = {
            let documents = self.documents_guard();
            self.get_document(&documents, &snapshot.uri).is_some_and(|document| {
                document.version == snapshot.version
                    && u64::from(document.current_generation()) == snapshot.generation
            })
        };
        if !current {
            return Err(self.stale_error_with_engine(
                snapshot,
                "stale_source",
                "Document changed while formatting was running; no edits were returned.",
                actual_engine,
            ));
        }
        if self.effective_formatting_config(&snapshot.uri)?.fingerprint
            != snapshot.config.fingerprint
        {
            return Err(self.stale_error_with_engine(
                snapshot,
                "stale_configuration",
                "Formatting configuration changed while the request was running; no edits were returned.",
                actual_engine,
            ));
        }
        Ok(())
    }
}

mod handlers;
mod presentation;
mod receipt;

#[cfg(test)]
mod lib_vs_test;
#[cfg(test)]
mod tests;
