//! Workspace-level operations
//!
//! Handles workspace symbols, configuration, file watching, and edits.
//!
//! # Lifecycle-Aware Behavior
//!
//! Uses the routing module for state-aware dispatch:
//! - **Ready state**: Full workspace index search with cooperative yielding
//! - **Building/Degraded state**: Open document search only (partial results)

use super::{
    AtomicBool, AtomicI32, BackingFileTransition, DocumentState, GLOBAL_CANCELLATION_REGISTRY,
    IndexCoordinator, JsonRpcError, JsonRpcId, LspServer, LspWorkspaceSymbol, Mutex, Ordering,
    PendingWorkspaceConfigurationRequest, PerlLspCancellationToken, ServerRequestId, Value,
    WorkspaceFolderState, best_workspace_folder_for_doc, json, outbound, uri_to_fs_path,
};
#[cfg(feature = "workspace")]
use crate::runtime::readiness::{
    IndexReadinessOutcome, IndexReadinessPolicy, ReadinessMilestone, check_readiness,
};
#[cfg(feature = "workspace")]
use crate::runtime::routing::{IndexAccessMode, route_index_access};
use crate::runtime::window::RequestProgressGuard;
use crate::runtime::workspace_progress::{
    WORKSPACE_INDEX_PROGRESS_TOKEN, send_index_budget_exceeded_notification,
    send_index_ready_notification, send_progress_begin, send_progress_create, send_progress_end,
    send_progress_report,
};
use crate::state::workspace_symbol_cap;
use perl_lsp_rs_core::config::{
    ExternalIncludePathAuthority, Perl5LibPrecedence, UnauthorizedExternalIncludePathSource,
    WorkspaceConfigUpdateContext,
};
use perl_module::file_path_to_module_name;
use perl_module::plan_module_rename_edits;
#[cfg(feature = "workspace")]
use perl_parser_core::source_file::is_perl_source_path;
#[cfg(any(test, feature = "expose_lsp_test_api"))]
use perl_semantic_facts::{
    Confidence, Provenance, ProviderFactFreshness, ProviderFactSourceKind, ProviderFallbackState,
};
use perl_workspace::folder::extract_workspace_folder_change;
#[cfg(feature = "workspace")]
use perl_workspace::ignore::is_skipped_dir_name;
#[cfg(feature = "workspace")]
use perl_workspace::workspace_index::{
    DegradationReason, EarlyExitReason, IndexState, ResourceKind, SymbolKind,
};
use std::collections::{BTreeSet, HashMap, HashSet};
#[cfg(feature = "workspace")]
use std::io::Read;

/// Serialize a slice of typed values to a JSON array (#4995).
fn to_json_array<T: serde::Serialize>(values: &[T]) -> Value {
    serde_json::to_value(values).unwrap_or(Value::Array(Vec::new()))
}
#[cfg(feature = "workspace")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
#[cfg(feature = "workspace")]
use std::time::Instant;
#[cfg(feature = "workspace")]
use url::Url;

#[cfg(feature = "workspace")]
mod configuration_response;
#[cfg(feature = "workspace")]
mod folder_reindex;

const WORKSPACE_CONFIGURATION_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

// Note: WalkDir logic has been extracted to super::file_discovery.
// These helper functions are retained for potential future use by
// other workspace operations (e.g., file watcher filtering).
#[cfg(feature = "workspace")]
#[allow(dead_code)]
fn is_perl_source_file(path: &Path) -> bool {
    is_perl_source_path(path)
}

// Production classification goes through `read_perl_source_file`'s
// same-object byte classification; this URI-shaped wrapper is retained for
// the test suite that pins the URI-to-disk classification contract.
#[cfg(all(feature = "workspace", test))]
fn is_perl_source_uri_on_disk(uri: &str) -> bool {
    uri_to_fs_path(uri).is_some_and(|path| is_perl_source_path(&path))
}

#[cfg(feature = "workspace")]
#[allow(dead_code)]
fn should_skip_dir(entry: &walkdir::DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return false;
    }
    is_skipped_dir_name(&entry.file_name().to_string_lossy())
}

/// Returns `true` when an I/O error represents a permission-denied condition.
///
/// Covers both the portable `ErrorKind::PermissionDenied` and the Windows
/// `ERROR_ACCESS_DENIED` code (os error 5), which may surface as
/// `ErrorKind::Uncategorized` on older Rust toolchains.
#[cfg(feature = "workspace")]
fn is_permission_denied_error(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        return true;
    }
    // Windows ERROR_ACCESS_DENIED = os error 5
    #[cfg(windows)]
    if e.raw_os_error() == Some(5) {
        return true;
    }
    false
}

#[cfg(feature = "workspace")]
use crate::util::decode_text_bytes;
#[cfg(feature = "workspace")]
use perl_workspace::monitoring::{IndexingPhase, WorkspaceIndexingReceipt};

/// Read a discovered object's raw bytes for indexing without blocking on
/// non-regular objects (#14074 review).
///
/// Discovery snapshots regular files, but an object can be replaced before
/// the scan's read: opening a FIFO (or device/socket) for reading blocks
/// forever on Unix and would wedge the indexing slot, blocking every future
/// scan. The regular-file screen therefore runs on BOTH sides of the open:
/// before it, so a standing non-regular object is never opened at all, and
/// again on the opened handle, so an object swapped into the stat-to-open
/// window fails closed instead of feeding same-object byte classification
/// from a non-regular object. `Ok(None)` means the object is not a regular
/// file; `Err` is a transient read failure.
#[cfg(feature = "workspace")]
fn read_regular_file_bytes(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    if let Ok(metadata) = std::fs::metadata(path)
        && !metadata.is_file()
    {
        return Ok(None);
    }
    let mut file = std::fs::File::open(path)?;
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

/// Classify and read a workspace source file under one admission policy.
///
/// `admission` is the single Perl admission authority (#14186): recognized
/// extensions and discovery-admitted formats (`.xs`, `.i`, normalized
/// configured extras) admit by path; extensionless candidates classify from
/// the shebang window of the bytes actually read. `Ok(None)` means the
/// object was read but is not admitted Perl source, so callers must treat
/// prior facts for it as stale.
#[cfg(feature = "workspace")]
pub(crate) fn read_perl_source_file(
    path: &Path,
    admission: &super::file_discovery::DiscoveryConfig,
) -> std::io::Result<Option<String>> {
    // Screen non-regular objects before opening: opening a FIFO for reading
    // can block on Unix, and watcher/discovery threads call this helper
    // directly. Classification still decides from actual bytes below, so an
    // object swapped into this screen window stays fail-closed.
    if let Ok(metadata) = std::fs::metadata(path)
        && !metadata.is_file()
    {
        return Ok(None);
    }
    let mut file = std::fs::File::open(path)?;
    // Re-check the OPENED handle (#14074 review): an object swapped into the
    // stat-to-open window fails closed here instead of feeding classification
    // from a non-regular object, and on platforms whose non-regular opens do
    // not block this is the rejection point.
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    // Classify from a bounded prefix before paying for an unbounded read of a
    // large extensionless non-Perl artifact. The admission authority inspects
    // only the shebang window for extensionless paths, so the prefix is
    // sufficient for every path it can classify, and extension admission
    // short-circuits on the path.
    const CLASSIFICATION_PROBE_BYTES: u64 = 4096;
    let mut prefix = Vec::new();
    (&mut file).take(CLASSIFICATION_PROBE_BYTES).read_to_end(&mut prefix)?;
    if !admission.admits_bytes(path, &prefix) {
        return Ok(None);
    }
    let mut bytes = prefix;
    file.read_to_end(&mut bytes)?;
    Ok(Some(decode_text_bytes(&bytes)))
}

/// Most-specific containing root's admission policy for `path` (#14186).
///
/// Overlapping (nested) roots resolve to the folder whose root contains the
/// path with the most components, so a looser parent policy can never admit
/// a file inside a stricter nested root. Paths outside every current root
/// admit built-ins only.
#[cfg(feature = "workspace")]
fn most_specific_admission(
    admission_roots: &[(std::path::PathBuf, super::file_discovery::DiscoveryConfig)],
    path: &Path,
) -> super::file_discovery::DiscoveryConfig {
    admission_roots
        .iter()
        .filter(|(root, _)| path.starts_with(root))
        .max_by_key(|(root, _)| root.components().count())
        .map(|(_, admission)| admission.clone())
        .unwrap_or_default()
}

/// Remap a descendant path under a renamed directory root onto the new
/// root's URI (#14074 review). Component-wise, so a descendant like
/// `<old>/sub/a.pm` lands at `<new>/sub/a.pm` and sibling names never
/// participate.
#[cfg(feature = "workspace")]
fn remap_descendant_uri(
    old_root_path: &Path,
    document_path: &Path,
    new_root_uri: &str,
) -> Option<String> {
    let relative = document_path.strip_prefix(old_root_path).ok()?;
    let new_root_path = uri_to_fs_path(new_root_uri)?;
    let new_path = new_root_path.join(relative);
    url::Url::from_file_path(&new_path).ok().map(|url| url.to_string())
}

/// Final-seam admission decision for the startup scan (#13308, #14186).
///
/// One admission authority: the seam consults the same `DiscoveryConfig`
/// policy that discovered the path — recognized Perl extensions, built-in
/// `.xs`/`.i`, normalized configured extras, and extensionless shebang
/// classification from the bytes actually read — so discovery admission and
/// final-seam admission can no longer disagree.
#[cfg(feature = "workspace")]
fn indexing_seam_admits_perl_source(
    path: &Path,
    bytes: &[u8],
    admission: &super::file_discovery::DiscoveryConfig,
) -> bool {
    admission.admits_bytes(path, bytes)
}

/// RAII guard that clears the `indexing_in_progress` flag on drop.
///
/// Ensures the flag is always cleared, even if the indexing thread panics.
#[cfg(feature = "workspace")]
struct IndexingGuard {
    indexing_in_progress: Arc<AtomicBool>,
    indexing_rescan_pending: Arc<AtomicBool>,
    indexing_transition_lock: Arc<Mutex<()>>,
    restart: Option<Box<dyn FnOnce() + Send>>,
}

#[cfg(feature = "workspace")]
impl Drop for IndexingGuard {
    fn drop(&mut self) {
        let should_restart = release_indexing_slot(
            &self.indexing_in_progress,
            &self.indexing_rescan_pending,
            &self.indexing_transition_lock,
        );
        if should_restart && let Some(restart) = self.restart.take() {
            restart();
        }
    }
}

/// Leave the index degraded, and tell the client, when its thread cannot start.
///
/// Dropping the unspawned scan has already released the slot and may have
/// started a queued rescan. That scan then owns the state, so it is left alone.
#[cfg(feature = "workspace")]
fn report_indexing_start_failure(
    error: &std::io::Error,
    coordinator: &IndexCoordinator,
    indexing_in_progress: &AtomicBool,
    indexing_transition_lock: &Mutex<()>,
    outbound: &outbound::OutboundSender,
) {
    tracing::error!(%error, "Could not start the workspace indexing thread");
    {
        let _transition = indexing_transition_lock.lock();
        if indexing_in_progress.load(Ordering::Acquire) {
            return;
        }
        coordinator.transition_to_degraded(DegradationReason::IoError {
            message: format!("could not start the workspace indexing thread: {error}"),
        });
    }
    send_index_ready_notification(outbound, &coordinator.state());
}

/// Sendable projection of the server's open-document map for the indexing
/// thread (#14186).
///
/// # SAFETY
/// The `Sync` obligation: this handle's only operation, [`Self::is_open`],
/// reaches `DocumentState` solely through
/// [`LspServer::documents_open_in`], which checks key membership via
/// `HashMap::contains_key` and never reads or exposes a map value -- so it
/// never dereferences the `*const Node` pointers reachable through a
/// `DocumentState`'s `parsed: Option<Arc<ParsedSnapshot>>`. Sharing
/// `&OpenDocumentsHandle` across threads therefore only ever lets each
/// thread perform this read-only membership check, never a value read, so
/// it creates no path to concurrent pointer dereference *through this
/// type*. The wrapping mutex does **not** generally prevent those pointers
/// from being aliased across threads -- `navigation.rs` clones a
/// `DocumentState` under the documents lock, drops the guard, and then reads
/// `ParsedSnapshot::parent_map` off-lock (the #3396 pattern, at
/// `navigation.rs:1219-1220`); `completion.rs` clones and analyses off-lock
/// the same way, though it reads `parsed.ast()` rather than `parent_map`.
/// Either way that aliasing is out of scope for this type, because
/// `OpenDocumentsHandle` never touches the pointers at all.
///
/// The `Send` obligation covers this handle's own destructor too: dropping
/// the last live `Arc<Mutex<HashMap<String, DocumentState>>>` reference
/// (shared with `LspServer`'s own field) tears down every `DocumentState`,
/// including its `Arc<ParsedSnapshot>` and, if that is also the last
/// reference, `ParsedSnapshot`'s `parent_map: Arc<ParentMap>`
/// (`FxHashMap<*const Node, *const Node>`, whose raw-pointer entries own no
/// memory and have a no-op `Drop`) and its `Arc<perl_parser::ast::Node>`
/// tree (`Node`'s `Drop` is an explicit iterative, stack-based destructor
/// with no thread-local or otherwise thread-affine state). If that final
/// drop runs on the indexing thread -- possible during shutdown ordering,
/// since this handle's clone can outlive `LspServer`'s own field -- it is
/// sound to run there because nothing in this destructor chain is
/// thread-affine.
#[cfg(feature = "workspace")]
#[derive(Clone)]
pub(super) struct OpenDocumentsHandle {
    pub(super) documents: Arc<Mutex<HashMap<String, DocumentState>>>,
}

#[cfg(feature = "workspace")]
impl OpenDocumentsHandle {
    /// Whether any URI spelling variant of `uri` is currently open.
    pub(super) fn is_open(&self, uri: &str) -> bool {
        LspServer::documents_open_in(&self.documents.lock(), uri)
    }
}

#[cfg(feature = "workspace")]
#[allow(unsafe_code)]
// SAFETY: see the type's `# SAFETY` section. The read side is discharged by
// `is_open`/`documents_open_in` never dereferencing a map value. The drop
// side is discharged because, if this is the last surviving `Arc` when it
// is dropped on the indexing thread, the resulting destructor chain
// (`ParentMap`'s raw-pointer entries, `perl_parser::ast::Node`'s explicit
// iterative destructor) holds no thread-local or thread-affine state, so
// running it there is sound.
unsafe impl Send for OpenDocumentsHandle {}

#[cfg(feature = "workspace")]
#[allow(unsafe_code)]
// SAFETY: see the type's `# SAFETY` section. `&OpenDocumentsHandle` exposes
// only `is_open`, which never dereferences a map value, so sharing this
// handle across threads gives every thread a read-only key-membership check
// and no path to concurrent pointer access *through this type*. This does
// not rely on the mutex serialising raw-pointer aliasing more broadly --
// it does not (see the off-lock `parent_map` read at `navigation.rs:1220`)
// -- because this type never reaches the pointers at all.
unsafe impl Sync for OpenDocumentsHandle {}

#[cfg(feature = "workspace")]
#[derive(Clone)]
struct IndexingResources {
    coordinator: Arc<IndexCoordinator>,
    workspace_folders: Arc<Mutex<Vec<WorkspaceFolderState>>>,
    /// Open-document handle for the seam's open-buffer authority: the
    /// indexing thread has no `LspServer`, so reclassification clears share
    /// the exact openness denominator via [`LspServer::documents_open_in`]
    /// (#14186).
    documents: OpenDocumentsHandle,
    indexing_in_progress: Arc<AtomicBool>,
    indexing_rescan_pending: Arc<AtomicBool>,
    indexing_transition_lock: Arc<Mutex<()>>,
    #[cfg(all(feature = "workspace", any(test, feature = "expose_lsp_test_api")))]
    indexing_commit_gate:
        Arc<std::sync::Mutex<Option<super::readiness::WorkspaceIndexingStartGate>>>,
    #[cfg(test)]
    indexing_scan_observation:
        Arc<Mutex<Option<super::scan_gate_observation::ScanObservationRegistration>>>,
    invocation_count: Arc<std::sync::atomic::AtomicUsize>,
    outbound: outbound::OutboundSender,
    work_done_progress: bool,
    progress_tokens: Arc<Mutex<HashSet<String>>>,
    progress_token_to_request: Arc<Mutex<HashMap<String, JsonRpcId>>>,
    next_request_id: Arc<AtomicI32>,
    permission_denied_shown: Arc<AtomicBool>,
    readiness_receipt: Arc<Mutex<crate::runtime::readiness::WorkspaceReadinessReceipt>>,
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    readiness_start_gate:
        Arc<std::sync::Mutex<Option<crate::runtime::readiness::WorkspaceIndexingStartGate>>>,
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    readiness_observer_id: u64,
}

#[cfg(feature = "workspace")]
struct WorkspaceIndexCancellationGuard {
    progress_tokens: Arc<Mutex<HashSet<String>>>,
    progress_token_to_request: Arc<Mutex<HashMap<String, JsonRpcId>>>,
    request_id: JsonRpcId,
}

#[cfg(feature = "workspace")]
impl Drop for WorkspaceIndexCancellationGuard {
    fn drop(&mut self) {
        self.progress_tokens.lock().remove(WORKSPACE_INDEX_PROGRESS_TOKEN);
        self.progress_token_to_request.lock().remove(WORKSPACE_INDEX_PROGRESS_TOKEN);
        GLOBAL_CANCELLATION_REGISTRY.remove_request(&self.request_id);
    }
}

#[cfg(feature = "workspace")]
fn next_indexing_progress_request_id(next_request_id: &AtomicI32) -> ServerRequestId {
    loop {
        let current = next_request_id.load(Ordering::Relaxed);
        let next = if current == i32::MAX { 1 } else { current + 1 };
        if next_request_id
            .compare_exchange(current, next, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
            && let Some(id) = ServerRequestId::new(current.max(1))
        {
            return id;
        }
    }
}

#[cfg(feature = "workspace")]
fn indexing_cancellation_request_id() -> JsonRpcId {
    // The registry is process-wide, while wire request IDs belong to one server.
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    JsonRpcId::String(format!("workspace-indexing:{}", NEXT_ID.fetch_add(1, Ordering::Relaxed)))
}

#[cfg(feature = "workspace")]
fn indexing_cancellation_is_requested(registered: bool, request_id: &JsonRpcId) -> bool {
    registered && GLOBAL_CANCELLATION_REGISTRY.is_cancelled(request_id)
}

#[cfg(feature = "workspace")]
fn claim_indexing_slot(
    indexing_in_progress: &AtomicBool,
    indexing_rescan_pending: &AtomicBool,
    indexing_transition_lock: &Mutex<()>,
) -> bool {
    let _transition = indexing_transition_lock.lock();
    if indexing_in_progress
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        indexing_rescan_pending.store(true, Ordering::Release);
        false
    } else {
        true
    }
}

#[cfg(feature = "workspace")]
fn release_indexing_slot(
    indexing_in_progress: &AtomicBool,
    indexing_rescan_pending: &AtomicBool,
    indexing_transition_lock: &Mutex<()>,
) -> bool {
    let _transition = indexing_transition_lock.lock();
    indexing_in_progress.store(false, Ordering::Release);
    indexing_rescan_pending.swap(false, Ordering::AcqRel)
}

#[cfg(feature = "workspace")]
pub(super) fn path_is_in_current_workspace(
    path: &Path,
    workspace_folders: &[WorkspaceFolderState],
) -> bool {
    workspace_folders.iter().any(|folder| {
        let Some(root) = folder.path.clone().or_else(|| uri_to_fs_path(&folder.uri)) else {
            return false;
        };
        if path.starts_with(&root) {
            return true;
        }

        folder.effective_workspace_config.include_paths.iter().any(|include_path| {
            let include_root = Path::new(include_path);
            let resolved = if include_root.is_absolute() {
                include_root.to_path_buf()
            } else {
                root.join(include_root)
            };
            path.starts_with(resolved)
        })
    })
}

fn parse_configuration_response_id(value: &Value) -> Option<ServerRequestId> {
    if let Some(id) = value.as_i64() {
        return i32::try_from(id).ok().and_then(ServerRequestId::new);
    }

    value.as_str().and_then(|raw| raw.parse::<i32>().ok()).and_then(ServerRequestId::new)
}

impl LspServer {
    /// Request `workspace/configuration` for each workspace folder (if supported).
    pub(crate) fn request_workspace_configuration_for_folders(&self) {
        if !self.client_capabilities.lock().workspace_configuration_support {
            tracing::debug!("Client does not support workspace/configuration; using local config");
            return;
        }

        let now = std::time::Instant::now();

        let folder_uris: Vec<String> =
            self.workspace_folders.lock().iter().map(|folder| folder.uri.clone()).collect();
        if folder_uris.is_empty() {
            return;
        }

        let mut items: Vec<Value> = vec![json!({ "section": "perl" })];
        items.extend(folder_uris.iter().map(|uri| json!({ "scopeUri": uri, "section": "perl" })));
        let request_id =
            match self.send_request("workspace/configuration", json!({ "items": items })) {
                Ok(request_id) => request_id,
                Err(error) => {
                    tracing::warn!(%error, "Failed to send workspace/configuration request");
                    return;
                }
            };

        let mut pending = self.pending_workspace_configuration_requests.lock();

        // Count cap backstop: keep at most 10 pending requests to prevent unbounded growth
        // even if client responses are slow or missing.
        if pending.len() >= 10 {
            let to_remove = pending.len() - 9;
            let mut entries: Vec<_> =
                pending.iter().map(|(id, req)| (*id, req.created_at)).collect();
            entries.sort_by_key(|(_, created_at)| *created_at);
            for (id, _) in entries.iter().take(to_remove) {
                tracing::debug!(
                    request_id = id.as_i32(),
                    "Dropping excess workspace/configuration request (count cap)"
                );
                pending.remove(id);
            }
        }

        if !pending.is_empty() {
            tracing::debug!(
                superseded_requests = pending.len(),
                "Dropping older workspace/configuration requests in favor of latest snapshot"
            );
            pending.clear();
        }
        pending.insert(
            request_id,
            PendingWorkspaceConfigurationRequest {
                folder_uris,
                includes_global_item: true,
                created_at: now,
            },
        );
    }

    /// Apply a `workspace/configuration` response for a previously sent request.
    pub(crate) fn handle_client_response(&self, params: Option<Value>) {
        let Some(params) = params else {
            return;
        };
        let Some(id) = params.get("id").and_then(parse_configuration_response_id) else {
            return;
        };

        let maybe_pending = self.pending_workspace_configuration_requests.lock().remove(&id);
        let Some(pending) = maybe_pending else {
            return;
        };
        let response_age = std::time::Instant::now().saturating_duration_since(pending.created_at);
        if response_age > WORKSPACE_CONFIGURATION_REQUEST_TIMEOUT {
            tracing::warn!(
                request_id = id.as_i32(),
                age_ms = response_age.as_millis(),
                "Ignoring stale workspace/configuration response"
            );
            return;
        }

        if params.get("error").is_some() {
            tracing::debug!(
                request_id = id.as_i32(),
                "workspace/configuration request failed; keeping TOML/default config"
            );
            return;
        }

        let Some(results) = params.get("result").and_then(Value::as_array) else {
            tracing::warn!(
                request_id = id.as_i32(),
                "workspace/configuration response was not an array; keeping TOML/default config"
            );
            return;
        };
        let mut folders = self.workspace_folders.lock();
        // Snapshot every resolution-relevant effective setting a pulled
        // payload can change, not just include paths: `useSystemInc`,
        // `usePerl5lib`, `perl5libPrecedence`, and `resolutionTimeout`
        // also change what the resolver probes or how long it may run,
        // so a flip in any of them must refresh diagnostics exactly like
        // an include-path change (#17444).
        // `perlPath`/`perlArgs` are deliberately not honoured from
        // workspace-supplied settings, so they cannot change here.
        let previous_resolution_settings: HashMap<
            String,
            (Vec<String>, bool, bool, Perl5LibPrecedence, u64),
        > = folders
            .iter()
            .map(|folder| {
                let config = &folder.effective_workspace_config;
                (
                    folder.uri.clone(),
                    (
                        config.include_paths.clone(),
                        config.use_system_inc,
                        config.use_perl5lib,
                        config.perl5lib_precedence.clone(),
                        config.resolution_timeout_ms,
                    ),
                )
            })
            .collect();
        let init_options_perl = self.initialization_options_perl_settings.lock();
        let metadata_roots = configuration_response::apply_workspace_configuration_results(
            &mut folders,
            &pending.folder_uris,
            pending.includes_global_item,
            results,
            i64::from(id.as_i32()),
            init_options_perl.as_ref(),
            &|rejected| self.warn_rejected_client_include_paths(rejected),
        );
        let resolution_settings_changed = folders.iter().any(|folder| {
            let config = &folder.effective_workspace_config;
            previous_resolution_settings.get(&folder.uri)
                != Some(&(
                    config.include_paths.clone(),
                    config.use_system_inc,
                    config.use_perl5lib,
                    config.perl5lib_precedence.clone(),
                    config.resolution_timeout_ms,
                ))
        });
        drop(init_options_perl);
        drop(folders);
        self.refresh_project_metadata_facts(&metadata_roots);

        // A null didChangeConfiguration only invalidates the scoped pull; it
        // intentionally leaves each folder's current config intact. Once the
        // response changes any resolution-relevant setting, refresh all open
        // documents: every folder's paths can contribute fallback module
        // roots to another, and resolver toggles change resolution for all.
        if resolution_settings_changed {
            self.invalidate_workspace_identity();
            if self.client_supports_pull_diags.load(Ordering::Relaxed) {
                // Pull diagnostics do not use the push publication path. Ask
                // after every accepted change; a leading-edge debounce can
                // lose a second change while the client still has old reports.
                if let Err(error) = self.request_diagnostic_refresh() {
                    tracing::warn!(%error, "Failed to refresh pull diagnostics after resolution settings changed");
                }
            } else {
                let open_uris: Vec<String> = self.documents.lock().keys().cloned().collect();
                for open_uri in open_uris {
                    self.publish_diagnostics_debounced(&open_uri);
                }
            }
        }
    }

    /// Handle workspace/symbol request (v2 implementation with lifecycle-aware dispatch)
    ///
    /// Uses routing helper for state-aware behavior:
    /// - **Ready state**: Full workspace index search with cooperative yielding
    /// - **Building state**: Wait briefly for index readiness, then serve from
    ///   the ready index when it completes (fix for issue #1514 race condition)
    /// - **Degraded state**: Query partial index first; fall through to open-doc
    ///   search only when the partial index is also empty (Gap 2 fix, issue #4152)
    pub(super) fn handle_workspace_symbols_v2(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        // Gate unadvertised feature
        if !self.advertised_features.lock().workspace_symbol {
            return Err(crate::protocol::method_not_advertised());
        }

        let _progress =
            RequestProgressGuard::new(self, "workspace-symbol", "Searching workspace symbols");

        let query = params
            .as_ref()
            .and_then(|p| p.get("query"))
            .and_then(|q| q.as_str())
            .unwrap_or("")
            .trim();
        let cap = workspace_symbol_cap();

        // One compiled query profile per logical request (#10794): every index
        // tier of this request consumes this instance and its digest.
        let query_profile =
            perl_workspace::workspace_symbol_query::WorkspaceSymbolQueryProfile::compile(query);

        // Bounded query-profile observability (#10794): the canonical index
        // request emits its compiled profile identity. Per-request compile
        // counts stay `not_proven` until receipt wiring lands (#10645/#10642).
        tracing::debug!(
            query,
            cap,
            query_profile_version = query_profile.version(),
            query_profile_digest = query_profile.digest(),
            "Workspace symbol search v2"
        );

        #[cfg(feature = "workspace")]
        let mut index_gap;

        // Use routing helper for lifecycle-aware dispatch
        #[cfg(feature = "workspace")]
        {
            // If the workspace is currently being indexed (Building state), wait
            // briefly for readiness before serving, bounded by INDEX_READY_WAIT_MS.
            // This eliminates the ~60% intermittent-empty race
            // that occurs when workspace/symbol arrives right after `initialized`.
            let _ = self.check_index_readiness(IndexReadinessPolicy::WaitBriefly);
            // Sampled before the search, and again when the answer is recorded:
            // an index that finishes midway did not cover the whole search.
            index_gap = self.workspace_index_incomplete_reason();

            if self.workspace_index_stale_for_any_open_document() {
                tracing::debug!(
                    "Workspace symbol: skipping stale workspace index tier, using open-doc fallback"
                );
                // The canonical Dancer2 entries are computed from open
                // documents' current snapshots, so they stay available on
                // the stale-index fallback path (#8928).
                let dancer2_entries = self.dancer2_workspace_symbols_typed(query, cap);
                index_gap = index_gap.or(Some("index out of date for an open document"));
                let fallback = self.search_open_documents_for_symbols(query, cap, index_gap)?;
                return Ok(merge_dancer2_workspace_entries(fallback, &dancer2_entries, cap));
            }

            // Canonical Dancer2 entries (#8928) are computed BEFORE the
            // index coordinator guard is taken: the computation re-enters
            // module resolution and readiness state internally.
            let dancer2_entries = self.dancer2_workspace_symbols_typed(query, cap);
            let access_mode = route_index_access(self.coordinator());

            match access_mode {
                IndexAccessMode::Full(coordinator) => {
                    // Full query path: use workspace index.
                    // Pass the cap into the search so results are bounded before
                    // allocation — early exit at the search boundary, not after collecting.
                    let mut symbols = coordinator
                        .index()
                        .search_source_symbols_with_profile(&query_profile, Some(cap));
                    symbols.extend(
                        coordinator.index().search_generated_workspace_symbols_with_profile(
                            &query_profile,
                            Some(cap),
                        ),
                    );
                    // Whether to search open documents is decided by the
                    // index's own symbols: a Dancer2 match must not hide the
                    // open-document results (other frameworks' routes) that
                    // an empty index falls through to (#19942).
                    let index_found_nothing = symbols.is_empty();
                    // Canonical Dancer2 route entries (#8928): labeled
                    // framework projections from open-document canonical
                    // facts, bounded by the same cap.
                    symbols.extend(dancer2_entries.iter().cloned());
                    symbols.truncate(cap);

                    // Convert to LSP format with cooperative yielding.
                    // No .take(cap) needed — the search functions already apply the cap.
                    let lsp_symbols: Vec<LspWorkspaceSymbol> = symbols
                        .iter()
                        .enumerate()
                        .map(|(i, sym)| {
                            // Cooperative yield every 64 symbols
                            if i & 0x3f == 0 {
                                std::thread::yield_now();
                            }
                            sym.into()
                        })
                        .collect();
                    let generated_pilot_count = lsp_symbols
                        .iter()
                        .filter(|symbol| {
                            workspace_symbol_has_generated_label(
                                &symbol.name,
                                symbol.container_name.as_deref(),
                            )
                        })
                        .count();

                    if !index_found_nothing {
                        tracing::debug!(
                            count = lsp_symbols.len(),
                            "Workspace symbol: returned results from index (Ready state)"
                        );
                        self.record_workspace_symbols_provider_decision_trace(
                            query,
                            lsp_symbols.len(),
                            WorkspaceSymbolsTraceKind::SourceBackedReadyIndex,
                            generated_pilot_count,
                            index_gap,
                        );
                        return Ok(Some(to_json_array(&lsp_symbols)));
                    }
                    // If index is empty, fall through to open-doc search
                }
                IndexAccessMode::Partial(reason) => {
                    // Building/Degraded: still query the partial index so users get
                    // results from files already scanned.  Fall through to the
                    // open-doc path only when the partial index is also empty.
                    tracing::debug!(reason, "Workspace symbol: querying partial index");
                    if let Some(coordinator) = self.coordinator() {
                        let mut symbols = coordinator
                            .index()
                            .search_source_symbols_with_profile(&query_profile, Some(cap));
                        let index_found_nothing = symbols.is_empty();
                        // Routes stay findable while the index is building (#19942).
                        symbols.extend(dancer2_entries.iter().cloned());
                        symbols.truncate(cap);
                        let lsp_symbols: Vec<LspWorkspaceSymbol> = symbols
                            .iter()
                            .enumerate()
                            .map(|(i, sym)| {
                                if i & 0x3f == 0 {
                                    std::thread::yield_now();
                                }
                                sym.into()
                            })
                            .collect();
                        if !index_found_nothing {
                            tracing::debug!(
                                count = lsp_symbols.len(),
                                "Workspace symbol: returned results from partial index"
                            );
                            self.record_workspace_symbols_provider_decision_trace(
                                query,
                                lsp_symbols.len(),
                                WorkspaceSymbolsTraceKind::PartialIndexFallback,
                                0,
                                index_gap.or(Some(reason)),
                            );
                            return Ok(Some(to_json_array(&lsp_symbols)));
                        }
                    }
                    tracing::debug!(
                        reason,
                        "Workspace symbol: partial index empty, falling back to open-docs"
                    );
                }
                IndexAccessMode::None => {
                    tracing::debug!(
                        "Workspace symbol: no workspace feature, using open-doc fallback"
                    );
                }
            }

            // Fallback/degraded path: search open documents, keeping the
            // Dancer2 route entries, which the open-document search does not
            // list (#19942).
            let fallback = self.search_open_documents_for_symbols(query, cap, index_gap)?;
            Ok(merge_dancer2_workspace_entries(fallback, &dancer2_entries, cap))
        }

        // Fallback/degraded path: search open documents only
        #[cfg(not(feature = "workspace"))]
        {
            self.search_open_documents_for_symbols(query, cap)
        }
    }

    /// Apply the shared provider-readiness policy before consulting the index.
    #[cfg(feature = "workspace")]
    pub(in crate::runtime) fn check_index_readiness(
        &self,
        policy: IndexReadinessPolicy,
    ) -> IndexReadinessOutcome {
        let outcome = check_readiness(self.coordinator(), &self.indexing_in_progress, policy);
        let index_readiness = outcome.reason();
        let index_ready = outcome.is_ready();
        let fallback_safe = outcome.is_fallback_safe();
        let unsafe_rejected = outcome.is_unsafe_rejected();
        tracing::trace!(
            index_readiness,
            index_ready,
            fallback_safe,
            unsafe_rejected,
            "index readiness evaluated"
        );
        outcome
    }

    /// Resolve the best-matching workspace folder URI for a given file URI.
    ///
    /// Used by the open-document fallback path to populate `workspaceFolderUri`
    /// on symbols so that multi-root workspace disambiguation works even before
    /// the workspace index is ready (fix for issue #1514 bug 2).
    ///
    /// Returns `None` when no workspace folder matches the file URI.
    ///
    /// Delegates to the same path-aware best-folder helper used by module
    /// resolution and completion, so nested workspaces and Windows path casing
    /// follow the existing runtime ownership rule.
    #[cfg(feature = "workspace")]
    pub(crate) fn resolve_folder_uri_for_file(&self, file_uri: &str) -> Option<String> {
        let folders = self.workspace_folders.lock();
        best_workspace_folder_for_doc(&folders, file_uri).map(|folder| folder.uri.clone())
    }

    #[cfg(feature = "workspace")]
    fn populate_workspace_folder_uri_for_symbols(&self, all_symbols: &mut [Value]) {
        // Populate workspaceFolderUri on each symbol for multi-root disambiguation.
        // The open-doc fallback path does not go through WorkspaceIndex, so
        // workspace_folder_uri is never set by the provider - inject it here
        // by matching the symbol's location URI against the server's workspace folders
        // (fix for issue #1514 bug 2).
        for sym in all_symbols {
            if let Some(obj) = sym.as_object_mut() {
                // Skip symbols that already carry a workspaceFolderUri.
                if obj.contains_key("workspaceFolderUri") {
                    continue;
                }
                // Resolve from location.uri (standard LSP WorkspaceSymbol shape).
                let file_uri = obj
                    .get("location")
                    .and_then(|loc| loc.get("uri"))
                    .and_then(|u| u.as_str())
                    .unwrap_or("")
                    .to_string();
                if !file_uri.is_empty()
                    && let Some(folder_uri) = self.resolve_folder_uri_for_file(&file_uri)
                {
                    obj.insert("workspaceFolderUri".to_string(), Value::String(folder_uri));
                }
            }
        }
    }

    #[cfg(all(feature = "workspace", any(test, feature = "expose_lsp_test_api")))]
    /// Test-only helper for exercising workspace-folder URI injection branches.
    pub fn test_populate_workspace_folder_uri_for_symbols(&self, all_symbols: &mut [Value]) {
        self.populate_workspace_folder_uri_for_symbols(all_symbols);
    }

    /// Search only open documents for symbols (degraded/fallback path)
    #[cfg(feature = "workspace")]
    fn search_open_documents_for_symbols(
        &self,
        query: &str,
        cap: usize,
        index_gap: Option<&'static str>,
    ) -> Result<Option<Value>, JsonRpcError> {
        let docs_snapshot: Vec<(String, String, Option<Arc<perl_parser::ast::Node>>)> = {
            let documents = self.documents.lock();
            documents
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.text_arc.to_string(),
                        v.current_parsed().and_then(|p| p.ast().cloned()),
                    )
                })
                .collect()
        };

        let mut provider =
            perl_lsp_rs_core::providers::workspace_symbols::WorkspaceSymbolsProvider::new();
        let mut source_map = std::collections::HashMap::new();
        let mut text_fallback_symbols = Vec::new();

        for (i, (uri, text, ast)) in docs_snapshot.iter().enumerate() {
            if i & 0x7 == 0 {
                std::thread::yield_now();
            }
            source_map.insert(uri.clone(), text.clone());
            if let Some(ast) = ast {
                provider.index_document(uri, ast, text);
            } else {
                text_fallback_symbols.extend(self.extract_text_based_symbols(text, uri, query));
            }
        }

        let candidates = self.name_index_measurement_candidates(query);
        let provider_results = provider.search(query, &source_map);
        let canonical_matched_count = provider_results.len();
        let canonical_names_missing_from_candidates =
            count_canonical_names_missing_from(&provider_results, &candidates);
        tracing::debug!(
            candidate_count = candidates.len(),
            canonical_matched_count,
            canonical_names_missing_from_candidates,
            candidate_acceleration = WORKSPACE_SYMBOL_CANDIDATE_UNPROVEN,
            "Workspace symbol: canonical full search over open documents"
        );
        let mut all_symbols: Vec<Value> = provider_results
            .into_iter()
            .filter_map(|symbol| serde_json::to_value(symbol).ok())
            .collect();
        all_symbols.extend(
            text_fallback_symbols
                .into_iter()
                .filter_map(|symbol| serde_json::to_value(symbol).ok()),
        );
        all_symbols.truncate(cap);

        self.populate_workspace_folder_uri_for_symbols(&mut all_symbols);

        tracing::debug!(
            count = all_symbols.len(),
            "Workspace symbol: returned results from open documents"
        );
        self.record_workspace_symbols_provider_decision_trace(
            query,
            all_symbols.len(),
            WorkspaceSymbolsTraceKind::OpenDocumentFallback {
                name_index_candidate_count: candidates.len(),
                canonical_matched_count,
                canonical_names_missing_from_candidates,
            },
            0,
            index_gap,
        );
        Ok(Some(to_json_array(&all_symbols)))
    }

    /// Workspace symbol runtime quality receipt for staged trust proof.
    ///
    /// Calls the live `workspace/symbol` handler and wraps the result in a typed
    /// receipt for staged cutover proof. Ready-index, non-empty queries can be
    /// classified as the narrow source-backed live slice; fallback and unproven
    /// shapes remain gated.
    ///
    /// Promotes only labeled source-backed generated/framework members in the
    /// full ready index. Stale, dynamic, ambiguous, partial-index,
    /// generated/no-source, and open-document fallback candidates remain gated.
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    pub(crate) fn workspace_symbols_runtime_quality_receipt(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        let query = params
            .as_ref()
            .and_then(|p| p.get("query"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();

        let live_provider_result = self.handle_workspace_symbols_v2(params)?;
        let live_provider_count = match live_provider_result.as_ref() {
            Some(Value::Array(items)) => items.len(),
            _ => 0,
        };
        let source_backed_count = self.workspace_symbols_source_backed_count(&query);
        let generated_pilot_count =
            workspace_symbols_labeled_generated_count(live_provider_result.as_ref());
        let no_live_behavior_change = source_backed_count == 0 && generated_pilot_count == 0;
        let shadow_state = match (source_backed_count > 0, generated_pilot_count > 0) {
            (true, true) => "partial_live_source_backed_generated_pilot",
            (true, false) => "partial_live_source_backed",
            (false, true) => "partial_live_generated_labeled_pilot",
            (false, false) => "shadowed",
        };
        let source_backed_receipt = if no_live_behavior_change {
            Value::Null
        } else {
            let (source, provenance, confidence) =
                match (source_backed_count > 0, generated_pilot_count > 0) {
                    (true, true) => {
                        ("CompilerFact+FrameworkAdapter", "MixedExactAstFrameworkAnchor", "Medium")
                    }
                    (true, false) => ("CompilerFact", "ExactAst", "High"),
                    (false, true) => ("FrameworkAdapter", "FrameworkAnchor", "Medium"),
                    (false, false) => ("None", "None", "None"),
                };
            json!({
                "source": source,
                "provenance": provenance,
                "confidence": confidence,
                "freshness": "Fresh",
                "fallback_state": "Primary",
                "source_backed_count": source_backed_count,
                "source_backed_provenance": if source_backed_count > 0 { "ExactAst" } else { "None" },
                "generated_pilot_count": generated_pilot_count,
                "generated_pilot_provenance": if generated_pilot_count > 0 { "FrameworkAnchor" } else { "None" },
                "generated_pilot_confidence": if generated_pilot_count > 0 { "Medium" } else { "None" },
                "generated_pilot_location_semantics": if generated_pilot_count > 0 { "source_anchor_not_exact_generated_body" } else { "None" },
                "claim_boundary": "ready workspace index source-backed symbols plus labeled source-backed generated/framework pilot symbols only; dynamic, stale, ambiguous, fallback/noise, and partial-index candidates remain gated"
            })
        };
        let (gated_expansion_receipt, gated_expansion_candidate_count) =
            workspace_symbols_generated_dynamic_noise_receipt(&query);

        Ok(Some(json!({
            "provider": "workspace_symbols",
            "query": query,
            "live_provider_result": live_provider_result,
            "live_provider_count": live_provider_count,
            "shadow_state": shadow_state,
            "source_backed_receipt": source_backed_receipt,
            "gated_expansion_receipt": gated_expansion_receipt,
            "no_live_behavior_change": no_live_behavior_change,
            "notes": [
                format!(
                    "workspace-symbol runtime quality receipt: query={:?}; live_provider_count={}; \
                     source_backed_candidates={}; \
                     labeled_generated_pilot_symbols={}; \
                     generated_dynamic_noise_candidates={}; \
                     fresh ready-state workspace index symbols and labeled source-backed generated/framework pilot symbols are live for non-empty queries; \
                     empty, partial-index, stale, dynamic, generated/no-source, ambiguous, and fallback/noise cases keep fallback or gated behavior",
                    query,
                    live_provider_count,
                    source_backed_count,
                    generated_pilot_count,
                    gated_expansion_candidate_count
                )
            ]
        })))
    }
}

#[cfg(any(test, feature = "expose_lsp_test_api"))]
fn workspace_symbols_generated_dynamic_noise_receipt(query: &str) -> (Value, usize) {
    let candidates = vec![
        perl_lsp_rs_core::providers::workspace_symbols::WorkspaceSymbolShadowCandidate::shadow(
            "generated:source-anchor:workspace-symbol:framework_accessor:virtual",
            ProviderFactSourceKind::FrameworkAdapter,
            Provenance::FrameworkSynthesis,
            Confidence::Medium,
            ProviderFactFreshness::Fresh,
        ),
        perl_lsp_rs_core::providers::workspace_symbols::WorkspaceSymbolShadowCandidate::blocked(
            "generated:no-source:workspace-symbol:runtime_installed_method:unanchored",
            ProviderFactSourceKind::FrameworkAdapter,
            Provenance::FrameworkSynthesis,
            Confidence::Medium,
            ProviderFactFreshness::Fresh,
        ),
        perl_lsp_rs_core::providers::workspace_symbols::WorkspaceSymbolShadowCandidate::blocked(
            "generated:no-source:workspace-symbol:role_composed_method:unanchored",
            ProviderFactSourceKind::FrameworkAdapter,
            Provenance::FrameworkSynthesis,
            Confidence::Medium,
            ProviderFactFreshness::Fresh,
        ),
        perl_lsp_rs_core::providers::workspace_symbols::WorkspaceSymbolShadowCandidate::blocked(
            "blocker:workspace-symbol:dynamic_symbolic_reference",
            ProviderFactSourceKind::DynamicBoundary,
            Provenance::DynamicBoundary,
            Confidence::High,
            ProviderFactFreshness::Fresh,
        ),
        perl_lsp_rs_core::providers::workspace_symbols::WorkspaceSymbolShadowCandidate::blocked(
            "stale:workspace-symbol:removed_symbol",
            ProviderFactSourceKind::CompilerFact,
            Provenance::SemanticAnalyzer,
            Confidence::Low,
            ProviderFactFreshness::Stale,
        ),
        perl_lsp_rs_core::providers::workspace_symbols::WorkspaceSymbolShadowCandidate::fallback(
            "fallback:workspace-symbol:low_confidence_text_match",
            ProviderFactSourceKind::Fallback,
            Provenance::SearchFallback,
            Confidence::Low,
            ProviderFactFreshness::Unknown,
        ),
    ];
    let candidate_count = candidates.len();

    let generated_candidate_count = candidates
        .iter()
        .filter(|candidate| {
            candidate.source == ProviderFactSourceKind::FrameworkAdapter
                && candidate.fallback_state != ProviderFallbackState::Blocked
        })
        .count();
    let generated_no_source_blocker_count = candidates
        .iter()
        .filter(|candidate| {
            candidate.source == ProviderFactSourceKind::FrameworkAdapter
                && candidate.fallback_state == ProviderFallbackState::Blocked
                && candidate.identity.contains(":no-source:")
        })
        .count();
    let generated_no_source_candidate_identities = candidates
        .iter()
        .filter(|candidate| {
            candidate.source == ProviderFactSourceKind::FrameworkAdapter
                && candidate.fallback_state == ProviderFallbackState::Blocked
                && candidate.identity.contains(":no-source:")
        })
        .map(|candidate| candidate.identity.clone())
        .collect::<Vec<_>>();
    let dynamic_boundary_blocker_count = candidates
        .iter()
        .filter(|candidate| {
            candidate.fallback_state == ProviderFallbackState::Blocked
                && candidate.source == ProviderFactSourceKind::DynamicBoundary
        })
        .count();
    let stale_fact_blocker_count = candidates
        .iter()
        .filter(|candidate| {
            candidate.fallback_state == ProviderFallbackState::Blocked
                && candidate.freshness == ProviderFactFreshness::Stale
        })
        .count();
    let fallback_noise_candidate_count = candidates
        .iter()
        .filter(|candidate| {
            candidate.fallback_state == ProviderFallbackState::Fallback
                || candidate.confidence == Confidence::Low
                || candidate.freshness != ProviderFactFreshness::Fresh
        })
        .count();

    let shadow = perl_lsp_rs_core::providers::workspace_symbols::workspace_symbol_source_shadow(
        Vec::new(),
        candidates,
        query,
    );

    (
        json!({
            "schema_version": 1,
            "receipt_kind": "generated_dynamic_noise_expansion",
            "generated_candidate_count": generated_candidate_count,
            "generated_false_exact_candidate_count": generated_candidate_count,
            "generated_no_source_candidate_count": generated_no_source_blocker_count,
            "generated_no_source_blocker_count": generated_no_source_blocker_count,
            "generated_no_source_candidate_identities": generated_no_source_candidate_identities,
            "generated_location_semantics": "source_anchor_not_exact_generated_body",
            "dynamic_boundary_blocker_count": dynamic_boundary_blocker_count,
            "dynamic_false_exact_blocker_count": dynamic_boundary_blocker_count,
            "stale_fact_blocker_count": stale_fact_blocker_count,
            "fallback_noise_candidate_count": fallback_noise_candidate_count,
            "no_live_behavior_change": true,
            "edit_freshness_policy": "labeled generated workspace-symbol queries must recompute from fresh document state after didChange; stale compiler-fact shadow candidates remain blocked by the gated-expansion receipt",
            "claim_boundary": "workspace-symbol generated/dynamic/noise expansion receipt only; generated/no-source false-exact candidates, dynamic-boundary candidates, stale compiler-fact shadow candidates, and fallback/noise candidates remain gated outside the labeled source-backed generated pilot",
            "shadow_receipt": shadow.receipt,
        }),
        candidate_count,
    )
}

#[cfg(any(test, feature = "expose_lsp_test_api"))]
fn workspace_symbols_labeled_generated_count(result: Option<&Value>) -> usize {
    match result {
        Some(Value::Array(items)) => items
            .iter()
            .filter(|item| {
                workspace_symbol_has_generated_label(
                    item.get("name").and_then(Value::as_str).unwrap_or_default(),
                    item.get("containerName").and_then(Value::as_str),
                )
            })
            .count(),
        _ => 0,
    }
}

/// Append Dancer2 route entries to an open-document search result, up to
/// `cap`, in the same LSP shape as the index results (#19942).
#[cfg(feature = "workspace")]
fn merge_dancer2_workspace_entries(
    fallback: Option<Value>,
    entries: &[perl_workspace::workspace_index::WorkspaceSymbol],
    cap: usize,
) -> Option<Value> {
    if entries.is_empty() {
        return fallback;
    }
    let mut items = match fallback {
        Some(Value::Array(items)) => items,
        None => Vec::new(),
        other => return other,
    };
    for entry in entries {
        if items.len() >= cap {
            break;
        }
        if let Ok(value) = serde_json::to_value(LspWorkspaceSymbol::from(entry)) {
            items.push(value);
        }
    }
    Some(Value::Array(items))
}

fn workspace_symbol_has_generated_label(name: &str, container_name: Option<&str>) -> bool {
    name.contains("[generated/framework]")
        || container_name.is_some_and(|container| container.contains("[generated/framework]"))
}

/// The name index is a candidate accelerator only: until a candidate set proves
/// it is a superset of every canonical match tier (#8262), workspace-symbol
/// search runs the canonical full matcher and records the name-index profile as
/// measurement only.
const WORKSPACE_SYMBOL_CANDIDATE_UNPROVEN: &str = "unproven_superset_full_search";

fn count_canonical_names_missing_from(
    results: &[perl_lsp_rs_core::providers::workspace_symbols::WorkspaceSymbol],
    candidates: &[String],
) -> usize {
    let candidates: HashSet<&str> = candidates.iter().map(String::as_str).collect();
    let result_names: HashSet<&str> = results.iter().map(|symbol| symbol.name.as_str()).collect();
    result_names.iter().filter(|name| !candidates.contains(**name)).count()
}

impl LspServer {
    /// Name-index candidate profile for measurement only.
    ///
    /// Mirrors the historical candidate composition (case-sensitive prefix,
    /// falling back to exact-token fuzzy when empty) so traces can quantify what
    /// the accelerator would have contributed. The result never restricts the
    /// canonical workspace-symbol search: a non-empty candidate set is not
    /// completeness evidence (#8262).
    ///
    /// Live measurements are best-effort across transient `didChange` windows:
    /// `symbol_index` reflects the prior generation until post-parse side
    /// effects run, so counts recorded during a pending parse may compare
    /// canonical results and candidates from different generations. Discriminating
    /// accelerator validation happens through the pinned differential tests, not
    /// through live-window receipts.
    fn name_index_measurement_candidates(&self, query: &str) -> Vec<String> {
        let mut candidates = self.symbol_index.lock().search_prefix(query);
        if candidates.is_empty() && !query.is_empty() {
            candidates = self.symbol_index.lock().search_fuzzy(query);
        }
        let mut seen = HashSet::new();
        candidates.retain(|candidate| seen.insert(candidate.clone()));
        candidates
    }

    /// Canonical Dancer2 workspace-symbol entries (#8928).
    ///
    /// Labeled `[Dancer2 route]` entries computed from the canonical facts
    /// of each open document's current snapshot. This is the read-only
    /// slice: index-side publication of canonical framework entities belongs
    /// to the canonical shard seam, not to a provider-local second index.
    /// Empty query returns no framework entries (browse behavior stays with
    /// the source index).
    #[cfg(feature = "workspace")]
    fn dancer2_workspace_symbols_typed(
        &self,
        query: &str,
        cap: usize,
    ) -> Vec<perl_workspace::workspace_index::WorkspaceSymbol> {
        use perl_lsp_rs_core::providers::dancer2::{
            DANCER2_HOOK_LABEL, DANCER2_ROUTE_LABEL, dancer2_source_route_workspace_entities,
            dancer2_workspace_entities,
        };
        use perl_parser_core::position::{Position, Range as ByteRange};
        use perl_symbol::SymbolKind;

        if query.is_empty() || cap == 0 {
            return Vec::new();
        }
        let lower_query = query.to_ascii_lowercase();
        let docs: Vec<(String, std::sync::Arc<crate::state::ParsedSnapshot>, String)> = {
            let documents = self.documents_guard();
            documents
                .iter()
                .filter_map(|(uri, doc)| {
                    doc.current_parsed()
                        .map(|snapshot| (uri.clone(), snapshot, doc.text_arc.to_string()))
                })
                .collect()
        };

        let mut entries = Vec::new();
        for (doc_uri, snapshot, text) in docs {
            let Some(ast) = snapshot.ast() else { continue };
            let context =
                self.dancer2_request_context(&doc_uri, &text, snapshot.content_hash(), ast);
            // Without an exact activation the extractor has still retired the
            // plain route symbols, so search the routes from source instead of
            // skipping the document (#19942).
            let from_source = !context.activations.has_exact();
            let entities = if from_source {
                dancer2_source_route_workspace_entities(ast)
            } else {
                dancer2_workspace_entities(&context.facts)
            };
            for entity in entities {
                if !entity.bare_name.to_ascii_lowercase().contains(&lower_query) {
                    continue;
                }
                let ((sl, sc), (el, ec)) = {
                    let documents = self.documents_guard();
                    self.get_document(&documents, &doc_uri)
                        .map(|doc| {
                            (
                                self.offset_to_pos16(
                                    doc,
                                    usize::try_from(entity.start).unwrap_or(0),
                                ),
                                self.offset_to_pos16(doc, usize::try_from(entity.end).unwrap_or(0)),
                            )
                        })
                        .unwrap_or(((0, 0), (0, 0)))
                };
                let package = entity
                    .canonical_name
                    .rsplit_once("::")
                    .map(|(container, _)| container.to_string())
                    .unwrap_or_else(|| "main".to_string());
                let label = if entity.is_route { DANCER2_ROUTE_LABEL } else { DANCER2_HOOK_LABEL };
                entries.push(perl_workspace::workspace_index::WorkspaceSymbol {
                    name: format!("{} {label}", entity.bare_name),
                    kind: SymbolKind::Subroutine,
                    uri: doc_uri.clone(),
                    range: ByteRange::new(
                        Position::new(usize::try_from(entity.start).unwrap_or(0), sl, sc),
                        Position::new(usize::try_from(entity.end).unwrap_or(0), el, ec),
                    ),
                    qualified_name: Some(entity.canonical_name.clone()),
                    documentation: Some(
                        if from_source {
                            "Dancer2 route read from source; virtual entry, no generated body"
                        } else {
                            "Canonical Dancer2 framework projection anchored to the source declaration; virtual entry, no generated body"
                        }
                        .to_string(),
                    ),
                    container_name: Some(package),
                    has_body: false,
                    workspace_folder_uri: None,
                    is_lexical: false,
                });
                if entries.len() >= cap {
                    return entries;
                }
            }
        }
        entries
    }

    /// Search open documents for symbols (non-workspace stub)
    #[cfg(not(feature = "workspace"))]
    fn search_open_documents_for_symbols(
        &self,
        query: &str,
        _cap: usize,
    ) -> Result<Option<Value>, JsonRpcError> {
        tracing::debug!(query, "Workspace symbol: no workspace feature, returning empty");
        Ok(Some(json!([])))
    }

    /// Handle workspace/symbol request (legacy implementation)
    #[cfg(not(feature = "workspace"))]
    pub(super) fn handle_workspace_symbols(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        // Gate unadvertised feature
        if !self.advertised_features.lock().workspace_symbol {
            return Err(crate::protocol::method_not_advertised());
        }

        let query = params
            .as_ref()
            .and_then(|p| p.get("query"))
            .and_then(|q| q.as_str())
            .unwrap_or("")
            .trim();

        tracing::debug!(query, "Workspace symbol search");

        // Try the prebuilt workspace index first to avoid re-indexing every
        // open document on each workspace/symbol request (#4999 claim 1).
        // Only fall back to the expensive per-document re-index when the
        // index is genuinely unavailable or returned no results.
        #[cfg(feature = "workspace")]
        {
            let _ = self.check_index_readiness(IndexReadinessPolicy::NoWait);
            if !self.workspace_index_stale_for_any_open_document() {
                let access_mode = route_index_access(self.coordinator());
                if let IndexAccessMode::Full(coordinator) = access_mode {
                    let cap = workspace_symbol_cap();
                    let mut symbols = coordinator.index().search_source_symbols(query, Some(cap));
                    symbols.extend(
                        coordinator.index().search_generated_workspace_symbols(query, Some(cap)),
                    );
                    if !symbols.is_empty() {
                        let lsp_symbols: Vec<Value> = symbols
                            .iter()
                            .map(|sym| serde_json::to_value(sym).unwrap_or_else(|_| json!({})))
                            .collect();
                        tracing::debug!(
                            count = lsp_symbols.len(),
                            "Workspace symbol: served from prebuilt index (v1 fast path)"
                        );
                        return Ok(Some(to_json_array(&lsp_symbols)));
                    }
                    // Index returned empty — fall through to re-index fallback.
                }
            }
        }

        // Fallback: re-index open documents (expensive, O(docs × size)).
        // Lightweight snapshot: only clone fields needed for symbol extraction,
        // avoiding expensive Rope, ParentMap, LineStartsCache, and parse_errors clones.
        let docs_snapshot: Vec<(String, String, Option<Arc<perl_parser::ast::Node>>)> = {
            let documents = self.documents.lock();
            documents
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.text_arc.to_string(),
                        v.current_parsed().and_then(|p| p.ast().cloned()),
                    )
                })
                .collect()
        };

        // Build source map and index documents with WorkspaceSymbolsProvider.
        let cap = workspace_symbol_cap();
        let mut provider =
            perl_lsp_rs_core::providers::workspace_symbols::WorkspaceSymbolsProvider::new();
        let mut source_map = std::collections::HashMap::new();
        for (uri, text, ast) in docs_snapshot.iter() {
            if let Some(ast) = ast {
                provider.index_document(uri, ast, text);
            }
            source_map.insert(uri.clone(), text.clone());
        }

        let candidates = self.name_index_measurement_candidates(query);
        let mut symbols = provider.search(query, &source_map);
        tracing::debug!(
            count = symbols.len(),
            cap,
            candidate_count = candidates.len(),
            canonical_matched_count = symbols.len(),
            canonical_names_missing_from_candidates =
                count_canonical_names_missing_from(&symbols, &candidates),
            candidate_acceleration = WORKSPACE_SYMBOL_CANDIDATE_UNPROVEN,
            "Found symbols total"
        );
        symbols.truncate(cap);

        let result = serde_json::to_value(&symbols).unwrap_or_else(|_| json!([]));

        Ok(Some(result))
    }

    /// Handle workspaceSymbol/resolve request
    pub(super) fn handle_workspace_symbol_resolve(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        // Gate unadvertised feature (#18464): resolve only enriches items
        // returned by the parent workspace/symbol request, so it must refuse
        // with the same method-not-advertised error whenever the parent
        // workspaceSymbolProvider is not advertised (e.g. after
        // `disabledFeatures: ["lsp.workspace_symbol"]`).
        if !self.advertised_features.lock().workspace_symbol {
            return Err(crate::protocol::method_not_advertised());
        }

        let params = params.ok_or_else(|| {
            crate::protocol::invalid_params(
                "workspace/symbol/resolve: missing required parameter 'params'",
            )
        })?;

        // Extract the symbol to resolve
        let symbol = params.as_object().ok_or_else(|| {
            crate::protocol::invalid_params(
                "workspace/symbol/resolve: parameter 'params' must be an object",
            )
        })?;

        // Get the URI and name from the symbol
        let uri = symbol
            .get("location")
            .and_then(|l| l.get("uri"))
            .and_then(|u| u.as_str())
            .unwrap_or("");

        let name = symbol.get("name").and_then(|n| n.as_str()).unwrap_or("");

        // Normalize the URI for lookup
        let uri_key = self.normalize_uri_key(uri);

        // Look up the symbol in our index to get more details
        let documents = self.documents.lock();
        let doc_opt = documents.get(&uri_key).or_else(|| documents.get(uri)); // try raw as a fallback

        if let Some(doc) = doc_opt {
            let parsed = doc.current_parsed();
            if let Some(ast) = parsed.as_ref().and_then(|p| p.ast()) {
                // Find the symbol in the AST to get more accurate information
                let extractor = crate::symbol::SymbolExtractor::new_with_source(&doc.text);
                let symbol_table = extractor.extract(ast);

                // Find matching symbol. Prefer the declaration whose start
                // matches the requested location, so duplicate names in one
                // file resolve to the declaration the client asked about.
                let requested_start = symbol
                    .get("location")
                    .and_then(|location| location.get("range"))
                    .and_then(|range| range.get("start"))
                    .and_then(|start| {
                        Some((start.get("line")?.as_u64()?, start.get("character")?.as_u64()?))
                    });
                let mut first_match = None;
                let mut chosen = None;
                for symbols in symbol_table.symbols.values() {
                    for sym in symbols {
                        if sym.name == name {
                            if first_match.is_none() {
                                first_match = Some(sym);
                            }
                            if let Some(want) = requested_start {
                                let pos = doc
                                    .line_starts
                                    .offset_to_position(&doc.text, sym.location.start);
                                if (u64::from(pos.0), u64::from(pos.1)) == want {
                                    chosen = Some(sym);
                                }
                            }
                        }
                    }
                }
                if let Some(sym) = chosen.or(first_match) {
                    // Return enhanced symbol with detail and accurate range
                    let start_pos =
                        doc.line_starts.offset_to_position(&doc.text, sym.location.start);
                    let end_pos = doc.line_starts.offset_to_position(&doc.text, sym.location.end);

                    // Start with the provided symbol JSON so we can add
                    // additional details without panicking if fields are missing
                    let mut resolved = json!(symbol);

                    use crate::symbol::VarKind;
                    // Add detail based on symbol kind
                    let detail = match sym.kind {
                        crate::symbol::SymbolKind::Subroutine => {
                            format!("sub {}", name)
                        }
                        crate::symbol::SymbolKind::Method => {
                            format!("method {}", name)
                        }
                        crate::symbol::SymbolKind::Variable(VarKind::Scalar) => {
                            format!("${}", name)
                        }
                        crate::symbol::SymbolKind::Variable(VarKind::Array) => {
                            format!("@{}", name)
                        }
                        crate::symbol::SymbolKind::Variable(VarKind::Hash) => {
                            format!("%{}", name)
                        }
                        crate::symbol::SymbolKind::Package => {
                            format!("package {}", name)
                        }
                        crate::symbol::SymbolKind::Constant => {
                            format!("constant {}", name)
                        }
                        _ => name.to_string(),
                    };
                    resolved["detail"] = json!(detail);
                    if let Some(doc) = &sym.documentation {
                        resolved["documentation"] = json!(doc);
                    }

                    // Update location with accurate range
                    resolved["location"]["range"] = json!({
                        "start": {
                            "line": start_pos.0,
                            "character": start_pos.1,
                        },
                        "end": {
                            "line": end_pos.0,
                            "character": end_pos.1,
                        }
                    });

                    // Add container name derived from qualified symbol name
                    if let Some(container) =
                        perl_parser_core::qualified_name::container_name(&sym.qualified_name)
                    {
                        resolved["containerName"] =
                            json!(perl_module::normalize_package_separator(container));
                    }

                    return Ok(Some(json!(resolved)));
                }
            }
        }

        // Return the original symbol if we couldn't enhance it
        Ok(Some(json!(symbol)))
    }
}

/// Extract the perl-specific settings object from a configuration payload.
///
/// Accepts both the standard wrapped form `{"perl": {...}}` and the unwrapped form `{...}` used
/// by clients such as Sublime Text's LSP package that omit the outer `"perl"` key.
pub(crate) fn extract_perl_settings(settings: &Value) -> Option<&Value> {
    if let Some(perl) = settings.get("perl")
        && perl.is_object()
    {
        return Some(perl);
    }
    // Unwrapped: the settings object itself contains perl config keys directly.
    if settings.is_object() { Some(settings) } else { None }
}

/// Deep-merge a tier-3 patch into the accumulated client overlay: objects
/// merge recursively so fields absent from a later notification retain
/// earlier accepted values; anything else (scalars, arrays, type changes)
/// replaces, matching patch application order (#15715).
fn merge_client_settings_patch(base: &mut Value, patch: &Value) {
    match (base, patch) {
        (Value::Object(base_map), Value::Object(patch_map)) => {
            for (key, patch_value) in patch_map {
                match base_map.get_mut(key) {
                    Some(base_value) => merge_client_settings_patch(base_value, patch_value),
                    None => {
                        base_map.insert(key.clone(), patch_value.clone());
                    }
                }
            }
        }
        (base_slot, patch_value) => {
            *base_slot = patch_value.clone();
        }
    }
}

/// Record one tier-3 notification patch in the replay cache, accumulating
/// across notifications so a later patch cannot erase earlier accepted
/// fields (#15715).
fn record_client_settings(cache: &Arc<Mutex<Option<Value>>>, perl: &Value) {
    let mut guard = cache.lock();
    match guard.as_mut() {
        Some(existing) => merge_client_settings_patch(existing, perl),
        None => *guard = Some(perl.clone()),
    }
}

/// Snapshot the critic-relevant `ServerConfig` fields for before/after
/// comparison. Shared by `handle_did_change_configuration` and
/// `load_and_apply_project_config` so both stay in lockstep with the
/// parser's folding of the legacy `perlcritic.*` and native `critic.*`
/// keys into the same fields (#15715).
pub(super) type CriticConfigSnapshot =
    (bool, u8, Option<String>, Option<String>, String, Vec<String>, Vec<String>);

pub(super) fn critic_config_snapshot(
    config: &perl_lsp_rs_core::config::ServerConfig,
) -> CriticConfigSnapshot {
    (
        config.perlcritic_enabled,
        config.perlcritic_severity,
        config.perlcritic_profile.clone(),
        config.perlcritic_theme.clone(),
        config.native_critic_profile.clone(),
        config.native_critic_include.clone(),
        config.native_critic_exclude.clone(),
    )
}

impl LspServer {
    /// Surface invalid enum values from editor-provided settings without changing
    /// the fail-safe configuration update behavior.
    ///
    /// Suppression identity lives in the bounded session-warning dedup store
    /// (#9769): setting tag + value type + normalized value fingerprint, so
    /// the raw editor-provided value is never retained. Wording and the
    /// warn-once-per-setting/value policy are unchanged.
    fn warn_invalid_client_settings(&self, settings: &Value) {
        for invalid in
            perl_lsp_rs_core::config::ServerConfig::invalid_client_setting_values(settings)
        {
            let normalized_value = if invalid.setting == "formatting.engine" {
                perl_lsp_rs_core::config::normalize_formatter_mode_value(&invalid.value)
            } else {
                invalid.value.trim().to_ascii_lowercase()
            };
            if matches!(
                self.session_warning_dedup.note_client_setting(
                    invalid.setting,
                    invalid.value_type,
                    &normalized_value
                ),
                super::session_warning_dedup::SessionWarningDecision::Suppress
            ) {
                continue;
            }

            let message = format!(
                "Perl LSP ignored invalid `{}` value {:?}; keeping the current setting. Valid values: {}.",
                invalid.setting, invalid.value, invalid.valid_options
            );
            if let Err(error) =
                self.show_message(crate::runtime::window::MessageType::Warning, &message)
            {
                tracing::warn!(
                    setting = invalid.setting,
                    error = %error,
                    "failed to show invalid client setting warning"
                );
            }
        }
    }

    /// Surface rejected client `includePaths` entries to the editor user
    /// (#17164), mirroring the invalid-enum `show_message` path above.
    ///
    /// Suppression identity lives in the bounded session-warning dedup store,
    /// keyed per entry plus bounded reason kind and fingerprinted, so the raw
    /// path is never retained: the same rejected entry warns once per session
    /// across every channel that re-validates it, while a different entry or
    /// reason still warns. The `tracing::warn!` log copy at each validation
    /// site is unchanged; this adds the editor-visible surface only.
    pub(crate) fn warn_rejected_client_include_paths(
        &self,
        rejected: &[perl_lsp_rs_core::config::RejectedClientIncludePath],
    ) {
        for entry in rejected {
            let message = format!(
                "Perl LSP rejected a `perl.workspace.includePaths` entry: {}",
                entry.render()
            );
            let decision = self.session_warning_dedup.emit_client_include_path_warning(
                &entry.entry,
                entry.reason.dedup_key(),
                || {
                    self.show_message(crate::runtime::window::MessageType::Warning, &message)
                        .is_ok()
                },
            );
            if !matches!(decision, super::session_warning_dedup::SessionWarningDecision::Suppress) {
                tracing::debug!(?decision, "rejected includePaths warning emission decided");
            }
        }
    }

    /// Handle workspace/didChangeConfiguration notification
    ///
    /// Updates both ServerConfig and WorkspaceConfig when the client
    /// notifies of configuration changes.
    pub(super) fn handle_did_change_configuration(&self, params: Option<Value>) {
        // A null payload is only a request to re-pull scoped settings. It has
        // not changed accepted configuration, so in-flight diagnostics remain
        // current until the response installs a changed include-path layer.
        if !params.as_ref().and_then(|params| params.get("settings")).is_some_and(Value::is_null) {
            self.invalidate_workspace_identity();
        }
        if let Some(params) = params
            && let Some(settings) = params.get("settings")
        {
            tracing::debug!("Configuration changed, updating server settings");

            // Read perl settings once and update both configs.
            // Some clients (e.g. Sublime Text's LSP package) send settings without
            // wrapping them under a top-level "perl" key. Accept both shapes:
            //   - Wrapped:   {"perl": { "workspace": { "includePaths": [...] } }}
            //   - Unwrapped: { "workspace": { "includePaths": [...] } }
            if let Some(perl) = extract_perl_settings(settings) {
                self.warn_invalid_client_settings(perl);
                // Snapshot the critic-relevant config fields before applying the
                // update so we can decide whether to reset the shared
                // CriticAnalyzer (config-bound on severity/profile/enabled). We
                // compare before/after `update_from_value` rather than re-parsing
                // the payload here so this stays in lockstep with the parser — in
                // particular it detects severity/enabled changes that arrive via
                // either the legacy `perlcritic.*` keys or the native `critic.*`
                // keys, which the parser folds into the same fields.
                #[cfg(not(target_arch = "wasm32"))]
                let critic_snapshot_before = {
                    let cfg = self.config.lock();
                    critic_config_snapshot(&cfg)
                };

                // Update server-owned LSP configuration.
                {
                    let mut config = self.config.lock();
                    config.update_from_value(perl);
                    tracing::debug!("Updated server config from perl settings");
                }

                // Accumulate tier-3 (client) perl settings so a later
                // `load_and_apply_project_config` triggered by
                // `workspace/didChangeWorkspaceFolders` can replay them on
                // top of the merged TOML after resetting project-owned
                // fields (issue #15715). Without this, server-global fields
                // touched only by `didChangeConfiguration` would be erased
                // every time the merged TOML layer is rebuilt. Each
                // notification is a patch, so the cache merges: fields
                // absent from a later payload retain earlier accepted
                // values instead of being forgotten.
                record_client_settings(&self.last_client_settings, perl);

                // Update the post-tier-1 baseline with the same tier-3
                // payload so the next `load_and_apply_project_config` reset
                // preserves tier-3 contributions to fields that no remaining
                // folder's TOML touches. The baseline started as
                // `defaults + tier-1` (captured in `handle_initialize`); we
                // advance it in lockstep with tier-3 so it represents
                // `defaults + tier-1 + tier-3` and never includes any tier-2
                // contribution from a (now removed) folder (#15715).
                //
                // Single-guard mutation: the scrutinee guard of
                // `lock().clone()` lives through the whole `if let`, so
                // re-locking the same non-reentrant mutex in the body hangs
                // the mutation scheduler on every notification (#15715).
                if let Some(baseline) = self.server_config_baseline.lock().as_mut() {
                    baseline.update_from_value(perl);
                }

                #[cfg(not(target_arch = "wasm32"))]
                let critic_config_changed = {
                    let cfg = self.config.lock();
                    critic_snapshot_before != critic_config_snapshot(&cfg)
                };

                // Reset the shared CriticAnalyzer when any critic-related setting
                // changed so the next diagnostic cycle rebuilds it with the new config.
                #[cfg(not(target_arch = "wasm32"))]
                if critic_config_changed {
                    self.session_warning_dedup
                        .clear_family(super::session_warning_dedup::SessionWarningFamily::Critic);
                }

                // Update workspace config (include paths, @INC)
                {
                    let mut workspace_config = self.workspace_config.lock();
                    let root_path = self.root_path.lock().clone();
                    let rejected = workspace_config.update_from_value_with_context(
                        perl,
                        WorkspaceConfigUpdateContext {
                            workspace_root: root_path.as_deref(),
                            external_include_paths: ExternalIncludePathAuthority::Untrusted(
                                UnauthorizedExternalIncludePathSource::DidChangeConfiguration,
                            ),
                        },
                    );
                    self.warn_rejected_client_include_paths(&rejected);
                    for entry in rejected {
                        tracing::warn!(
                            target: "perl_lsp::config",
                            entry = %entry.entry,
                            reason = %entry.render(),
                            "rejected client includePaths entry"
                        );
                    }
                    tracing::debug!("Updated workspace config from perl settings");
                }

                // Update global limits from the same perl settings layer.
                if let Ok(mut limits) = perl_lsp_rs_core::runtime::limits::LSP_LIMITS.write() {
                    limits.update_from_value(perl);
                }

                // Only a workspace patch may rebuild folder config here. A session-only
                // Critic/AI push still triggers a scoped pull below, but must leave the
                // current folder include paths intact until its response arrives.
                if perl.get("workspace").is_some() {
                    // Notifications are patches. Rebuild with the accumulated
                    // client layer so omitted fields keep earlier client values,
                    // just as the global config's in-place update does. Clone
                    // before taking folder locks; the replay cache is already
                    // advanced above.
                    let client_settings = self.last_client_settings.lock().clone();
                    // Apply global client settings to each folder's effective config immediately.
                    // The async workspace/configuration pull that follows will refine per-folder
                    // settings once the client responds, but we update now so the window between
                    // didChangeConfiguration arrival and the pull response doesn't leave folders
                    // with stale settings.
                    let metadata_roots: BTreeSet<PathBuf> = self
                        .workspace_folders
                        .lock()
                        .iter()
                        .filter_map(|folder| {
                            folder.path.clone().or_else(|| uri_to_fs_path(&folder.uri))
                        })
                        .collect();
                    {
                        let mut folders = self.workspace_folders.lock();
                        let init_options_perl = self.initialization_options_perl_settings.lock();
                        for folder in folders.iter_mut() {
                            let mut effective_config =
                                perl_lsp_rs_core::config::WorkspaceConfig::default();
                            if let Some(init_opts) = init_options_perl.as_ref() {
                                let rejected = effective_config.update_from_value_with_context(
                                    init_opts,
                                    WorkspaceConfigUpdateContext {
                                        workspace_root: folder.path.as_deref(),
                                        external_include_paths: ExternalIncludePathAuthority::Untrusted(
                                            UnauthorizedExternalIncludePathSource::InitializationOptions,
                                        ),
                                    },
                                );
                                self.warn_rejected_client_include_paths(&rejected);
                                for entry in rejected {
                                    tracing::warn!(
                                        target: "perl_lsp::config",
                                        folder_uri = %folder.uri,
                                        entry = %entry.entry,
                                        reason = %entry.render(),
                                        "rejected initializationOptions includePaths entry"
                                    );
                                }
                            }
                            if let Some(project_config) = &folder.project_config {
                                // Re-applying an already-loaded, already-warned-about
                                // project_config; discard the rejection list rather than
                                // re-warning on every reconfiguration.
                                if let Some(folder_path) = folder.path.as_deref() {
                                    let _ = project_config.apply_to_workspace_config(
                                        &mut effective_config,
                                        folder_path,
                                    );
                                }
                            }
                            let rejected = effective_config.update_from_value_with_context(
                                client_settings.as_ref().unwrap_or(perl),
                                WorkspaceConfigUpdateContext {
                                    workspace_root: folder.path.as_deref(),
                                    external_include_paths: ExternalIncludePathAuthority::Untrusted(
                                        UnauthorizedExternalIncludePathSource::DidChangeConfiguration,
                                    ),
                                },
                            );
                            self.warn_rejected_client_include_paths(&rejected);
                            for entry in rejected {
                                tracing::warn!(
                                    target: "perl_lsp::config",
                                    folder_uri = %folder.uri,
                                    entry = %entry.entry,
                                    reason = %entry.render(),
                                    "rejected client includePaths entry"
                                );
                            }
                            folder.replace_effective_workspace_config(effective_config);
                        }
                    }

                    // Configuration settings and metadata facts have separate
                    // owners. Refresh after releasing the folder lock so the
                    // current open-buffer snapshot can be captured safely (#15088).
                    self.refresh_project_metadata_facts(&metadata_roots);
                }

                // A configuration notification starts a new user-visible
                // configuration session; do not let an old auth failure
                // suppress feedback after settings are changed or removed.
                self.session_warning_dedup
                    .clear_family(super::session_warning_dedup::SessionWarningFamily::AiBackend);

                // Refresh AI backend when config changes (constructs or clears provider)
                self.refresh_ai_backend();

                // Trigger client refresh for configuration-dependent features
                if let Err(e) = self.refresh_controller.refresh_all(self) {
                    tracing::warn!(error = %e, "Failed to refresh client after config change");
                }

                self.invalidate_workspace_identity();

                self.republish_open_document_diagnostics();
            }
        }

        // Invalidate client-provided workspace/configuration values and re-fetch.
        self.pending_workspace_configuration_requests.lock().clear();
        self.request_workspace_configuration_for_folders();
    }

    /// Handle workspace/didChangeWatchedFiles notification
    ///
    /// Deterministic state transitions:
    /// - DELETED events are processed immediately (low frequency, state cleanup)
    /// - CREATED/CHANGED events are debounced to avoid blocking I/O storms during
    ///   bulk operations (e.g., `git checkout`, formatter rewrites)
    /// - State recovery is handled by coordinator's internal logic
    pub(super) fn handle_did_change_watched_files(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        use lsp_types::{DidChangeWatchedFilesParams, FileChangeType};

        let Some(params) = params else {
            return Ok(None);
        };

        let Ok(params) = serde_json::from_value::<DidChangeWatchedFilesParams>(params) else {
            tracing::warn!("Failed to parse didChangeWatchedFiles params");
            return Ok(None);
        };

        // Project-metadata roots affected by events this call handles
        // synchronously (#13640). Debounced CREATED/CHANGED events are
        // collected instead by `handle_watched_file_batch`, so each event
        // contributes to exactly one coalesced refresh.
        let mut metadata_roots: std::collections::BTreeSet<std::path::PathBuf> =
            std::collections::BTreeSet::new();

        // Whether this notification carried a DELETED change; the all-open
        // republish runs once, after the metadata refresh below (#17332).
        let mut watched_delete = false;

        // Whether a CREATED/CHANGED event was processed immediately (not
        // queued for the debounced batch); those change the facts open
        // consumers resolved through just as a delete does, so they earn
        // the same republish tail (#17332).
        let mut watched_create_or_change = false;

        // Whether the queue refused a created or changed folder.
        #[cfg(feature = "workspace")]
        let mut refused_folder = false;

        for change in params.changes {
            let uri = change.uri.to_string();
            let change_type = change.typ;

            tracing::debug!(uri, change_type = ?change_type, "File change detected");

            match change_type {
                FileChangeType::DELETED => {
                    // A deleted metadata file must downgrade its facts now, on
                    // the same immediate path as index cleanup (#13640).
                    metadata_roots.extend(self.project_metadata_roots_for_uri(&uri));

                    // DELETED must be processed immediately — the file is gone and
                    // stale index data should not linger.
                    #[cfg(feature = "workspace")]
                    if let Some(coordinator) = self.coordinator() {
                        coordinator.notify_change(&uri);
                    }

                    self.evict_deleted_file_state(&uri);

                    self.invalidate_module_resolution_negative_cache_for_uri(&uri);

                    tracing::debug!(uri, "Removed deleted file from index");

                    #[cfg(feature = "workspace")]
                    if let Some(coordinator) = self.coordinator() {
                        coordinator.notify_parse_complete(&uri);
                    }

                    watched_delete = true;
                }
                FileChangeType::CREATED | FileChangeType::CHANGED
                    // CREATED and CHANGED are debounced so that bulk operations
                    // (git checkout, formatter rewrites, etc.) coalesce into a
                    // single batch rather than triggering many sequential file reads.
                    if !self.schedule_file_watcher_uri(&uri) =>
                {
                    // `false` means the event was NOT queued: no debouncer
                    // is installed (unit-test path), or the coalescer
                    // reported Overflowed/Unavailable/ShuttingDown (#8064).
                    // Either way, fall through to immediate synchronous
                    // processing so degraded modes never lose events.
                    metadata_roots.extend(self.project_metadata_roots_for_uri(&uri));
                    watched_create_or_change = true;
                    // Looking inside a folder can take long, and this is the
                    // thread that applies edits.
                    #[cfg(feature = "workspace")]
                    if folder_reindex::folder_path_from_uri(&uri).is_some() {
                        refused_folder = true;
                        continue;
                    }
                    self.process_file_watcher_uri_immediate(&uri);
                }
                _ => {}
            }
        }

        // One background scan finds the files of every refused folder.
        #[cfg(feature = "workspace")]
        if refused_folder {
            self.clear_module_resolution_negative_cache();
            self.start_workspace_indexing();
        }

        // One refresh per affected folder for the whole notification (#13640).
        self.refresh_project_metadata_facts(&metadata_roots);

        // Eviction above dropped indexed facts open buffers may have resolved
        // dependencies through, and no buffer edit is coming to republish for
        // them (#17332). One sweep after the refresh, so immediate-path
        // publications (e2e mode, or a missing/unavailable debouncer) use the
        // refreshed facts — a deleted metadata file retires its include root
        // here — and a bulk delete costs one sweep instead of one per change.
        // Matches the `handle_did_delete_files` seam order. A create or
        // change processed immediately earns the same tail: restoring or
        // editing a dependency must clear (or introduce) findings in open
        // consumers with no buffer edit (#17332).
        if watched_delete || watched_create_or_change {
            self.refresh_diagnostics_after_watched_change();
        }

        // This is a notification, no response needed
        Ok(None)
    }

    /// Process a debounced batch of file URIs.
    ///
    /// Called by the [`FileWatcherDebouncer`] background thread after the quiet
    /// period expires.  Re-reads and re-indexes each URI.  Files that no longer
    /// exist on disk are silently skipped — they should have arrived as DELETED
    /// events and been handled immediately. A URI that names a folder stands for
    /// every file below it.
    pub(crate) fn handle_watched_file_batch(&self, uris: Vec<String>) {
        tracing::debug!("Processing debounced file watcher batch: {} URIs", uris.len());
        #[cfg(feature = "workspace")]
        let mut folders = std::collections::BTreeMap::new();
        for uri in &uris {
            #[cfg(feature = "workspace")]
            if let Some(path) = folder_reindex::folder_path_from_uri(uri) {
                folders.insert(path, uri.clone());
                continue;
            }
            self.process_file_watcher_uri_immediate(uri);
        }
        #[cfg(feature = "workspace")]
        if !folders.is_empty() {
            self.reindex_folders(&folders);
        }

        // The debouncer already coalesced this burst; refresh each affected
        // folder once for the whole batch (#13640).
        let metadata_roots = self.project_metadata_roots_for_batch(uris.iter().map(String::as_str));
        self.refresh_project_metadata_facts(&metadata_roots);

        // The batch only ever carries CREATED/CHANGED events, and the
        // re-index above changed facts open consumers may have resolved
        // through: republish (or ask pull clients to re-pull) once for the
        // whole batch, mirroring the DELETED tail (#17332).
        if !uris.is_empty() {
            self.refresh_diagnostics_after_watched_change();
        }
    }

    /// Republish diagnostics for open consumers after watched-file facts
    /// changed, or ask a pull-diagnostics client to re-pull (#17332).
    ///
    /// The push republish is a no-op for a pull-diagnostics client, so its
    /// open consumers would keep stale findings after a dependency delete,
    /// restore, or edit. Ask it to re-pull instead, mirroring the
    /// include-path seam.
    pub(crate) fn refresh_diagnostics_after_watched_change(&self) {
        if self.client_supports_pull_diags.load(Ordering::Relaxed) {
            if let Err(error) = self.request_diagnostic_refresh() {
                tracing::warn!(%error, "Failed to refresh pull diagnostics after watched file change");
            }
        } else {
            self.republish_open_document_diagnostics();
        }
    }

    /// Evict every indexed URI whose filesystem path is a descendant of
    /// `uri`'s path (#14186 review).
    ///
    /// The catch-all watcher/file-operation contract (#13308) delivers
    /// directory delete and rename events; the exact-URI eviction cannot
    /// reach indexed descendants under the old prefix, so they would stay
    /// searchable after the directory moved or vanished. Component-wise
    /// prefix matching keeps sibling names like `dir2` safe.
    ///
    /// Open-buffer authority (#8041, #14074 review): an open descendant is
    /// the buffer-backed subject, so it must observe the same handoff
    /// contract as the exact-URI seam — its backing-file-derived index
    /// facts are removed, and the caller's transition (deleted, or renamed
    /// to the remapped destination URI) is recorded so didSave/didClose can
    /// complete the handoff instead of the backing file vanishing silently.
    /// `renamed_to` carries the new directory URI for rename events and
    /// stays `None` for deletions.
    #[cfg(feature = "workspace")]
    pub(crate) fn evict_index_descendants(&self, uri: &str, renamed_to: Option<&str>) {
        let Some(deleted_path) = uri_to_fs_path(uri) else {
            return;
        };
        let Some(coordinator) = self.coordinator() else {
            return;
        };
        let mut descendants = Vec::new();
        for document in coordinator.index().document_store().all_documents() {
            let Some(document_path) = uri_to_fs_path(&document.uri) else {
                continue;
            };
            if document_path != deleted_path && document_path.starts_with(&deleted_path) {
                if self.document_is_open(&document.uri) {
                    let transition = match renamed_to {
                        None => BackingFileTransition::Deleted,
                        Some(new_root_uri) => {
                            let Some(new_uri) =
                                remap_descendant_uri(&deleted_path, &document_path, new_root_uri)
                            else {
                                tracing::debug!(
                                    uri = %document.uri,
                                    parent = %uri,
                                    "Could not remap open descendant under renamed directory; \
                                     leaving handoff to a later lifecycle event"
                                );
                                descendants.push(document.uri);
                                continue;
                            };
                            BackingFileTransition::RenamedOrMoved { new_uri }
                        }
                    };
                    self.record_backing_file_transition(&document.uri, transition);
                    tracing::debug!(
                        uri = %document.uri,
                        parent = %uri,
                        "Recorded backing transition for open descendant of deleted or \
                         renamed directory (#8041)"
                    );
                }
                tracing::debug!(
                    uri = %document.uri,
                    parent = %uri,
                    "Evicting indexed descendant of deleted or renamed directory"
                );
                descendants.push(document.uri);
            }
        }
        // One removal for all of them: this runs on the thread that applies
        // edits, and removing a large folder file by file takes seconds.
        coordinator.index().remove_files(&descendants);
        self.clear_module_resolution_negative_cache();
    }

    /// Discovery admission policy for a filesystem path (#14186).    ///
    /// The containing workspace folder's configured extras (normalized by
    /// [`super::file_discovery::DiscoveryConfig::new`]) layered over the
    /// built-in admission set, resolved against the most specific containing
    /// root; paths outside every folder admit built-ins only, so runtime
    /// seams can never admit a file through another folder's policy.
    #[cfg(feature = "workspace")]
    pub(crate) fn discovery_admission_config(
        &self,
        path: &Path,
    ) -> super::file_discovery::DiscoveryConfig {
        let folders = self.workspace_folders.lock();
        let admission_roots = folders
            .iter()
            .filter_map(|folder| {
                let root = folder.path.clone().or_else(|| uri_to_fs_path(&folder.uri))?;
                let admission = super::file_discovery::DiscoveryConfig::new(
                    folder.effective_workspace_config.discovery_extra_extensions.clone(),
                    Vec::new(),
                );
                Some((root, admission))
            })
            .collect::<Vec<_>>();
        most_specific_admission(&admission_roots, path)
    }

    /// Re-index a single URI from the file system.
    ///
    /// Shared implementation used by both the debounced batch path and the
    /// immediate fall-through path when no debouncer is installed.
    ///
    /// Open-buffer authority (#8041): the source-authority decision happens
    /// BEFORE any index or cache mutation. When a document is open for `uri`,
    /// its editor buffer is the only authoritative input — disk bytes are
    /// neither read nor indexed, so cross-file facts can never derive from a
    /// snapshot that contradicts the open buffer. The divergence is recorded
    /// so save/close complete the handoff deterministically.
    ///
    /// The check is repeated after the disk read: the debouncer thread can
    /// race a concurrent `didOpen`, and an openness snapshot taken before a
    /// blocking file read is stale by the time the mutation would run. A
    /// false "closed" verdict here would index disk bytes behind a freshly
    /// installed buffer; skipping instead loses at most one disk refresh for
    /// a genuinely closed file, which the next watcher event or scan
    /// recovers.
    fn process_file_watcher_uri_immediate(&self, uri: &str) {
        self.invalidate_module_resolution_negative_cache_for_uri(uri);
        if self.document_is_open(uri) {
            self.record_backing_file_transition(uri, BackingFileTransition::Changed);
            tracing::debug!(
                "File watcher event for open document {} — buffer remains authoritative; \
                 disk re-index skipped (#8041)",
                uri
            );
            return;
        }

        // Notify coordinator of pending change
        #[cfg(feature = "workspace")]
        if let Some(coordinator) = self.coordinator() {
            coordinator.notify_change(uri);
        }

        let mut loaded_content: Option<String> = None;

        // Clear any prior disk-backed facts before classifying the current
        // path. This is required when an indexed extensionless Perl script
        // loses its shebang: it is no longer a Perl source, but its old
        // symbols must not remain searchable. Open documents returned above
        // and therefore retain buffer authority.
        #[cfg(feature = "workspace")]
        if let Some(coordinator) = self.coordinator() {
            let disk_classification: Option<bool> = if let Some(path) = uri_to_fs_path(uri) {
                // One admission authority (#14186): classify under the
                // containing folder's discovery policy so discovery-only
                // formats (.xs/.i/configured extras) keep their index facts
                // on watched changes instead of being cleared.
                let admission = self.discovery_admission_config(&path);
                match read_perl_source_file(&path, &admission) {
                    Ok(content) => {
                        loaded_content = content;
                        Some(loaded_content.is_some())
                    }
                    Err(e) => {
                        tracing::debug!(
                            "Failed to read file for re-indexing ({}): {}",
                            path.display(),
                            e
                        );
                        if e.kind() == std::io::ErrorKind::NotFound {
                            let _transition = self.indexing_transition_lock.lock();
                            if !self.document_is_open(uri) {
                                coordinator.index().clear_file(uri);
                            }
                        }
                        // A transient read failure (save/replace window,
                        // permission change, sharing violation) must not evict
                        // existing facts: keep prior index state until a later
                        // event confirms the disk content, mirroring the
                        // rename destination branch.
                        None
                    }
                }
            } else {
                Some(false)
            };

            // Re-check after the disk read/classification. If didOpen raced
            // this watcher event, do not clear its prior disk facts here;
            // the open buffer remains authoritative and its own lifecycle
            // will reconcile the index.
            let _transition = self.indexing_transition_lock.lock();
            if self.document_is_open(uri) {
                self.record_backing_file_transition(uri, BackingFileTransition::Changed);
                tracing::debug!(
                    "Document {} opened while watcher content was in flight — \
                     buffer remains authoritative; disk re-index skipped (#8041)",
                    uri
                );
                coordinator.notify_parse_complete(uri);
                return;
            }

            let workspace_index = coordinator.index();
            // An unknown disk state (transient read failure above) keeps the
            // existing facts instead of clearing them.
            if let Some(is_perl_source) = disk_classification {
                workspace_index.clear_file(uri);

                // Re-index the file if it is a Perl source file.
                if is_perl_source
                    && let Ok(url) = url::Url::parse(uri)
                    && let Some(content) = loaded_content.as_ref()
                {
                    match workspace_index.index_file(url, content.clone()) {
                        Ok(()) => tracing::debug!("Re-indexed file: {}", uri),
                        Err(e) => {
                            tracing::warn!("Failed to re-index file {}: {}", uri, e);
                        }
                    }
                }
            }
        }

        // Open documents never reach this point: both authority checks above
        // return early, so everything below runs only for closed (disk-backed)
        // files.

        // Notify coordinator that file processing is complete
        #[cfg(feature = "workspace")]
        if let Some(coordinator) = self.coordinator() {
            coordinator.notify_parse_complete(uri);
        }

        tracing::debug!("Processed file watcher change: {}", uri);
    }

    /// Handle workspace/didDeleteFiles notification
    pub(super) fn handle_did_delete_files(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        if let Some(params) = params
            && let Some(files) = params["files"].as_array()
        {
            // Client file-operation authority is a second delivery path for
            // metadata changes (#13640). A client may send these without a
            // matching watched-file event, so route them too; a client that
            // sends both simply refreshes twice, which is idempotent.
            let mut metadata_roots: std::collections::BTreeSet<std::path::PathBuf> =
                std::collections::BTreeSet::new();

            for file in files {
                let Some(uri) = file["uri"].as_str() else {
                    continue;
                };

                metadata_roots.extend(self.project_metadata_roots_for_uri(uri));

                tracing::debug!(uri, "File deleted");

                #[cfg(feature = "workspace")]
                if let Some(coordinator) = self.coordinator() {
                    coordinator.notify_change(uri);
                }
                self.evict_deleted_file_state(uri);
                #[cfg(feature = "workspace")]
                if let Some(coordinator) = self.coordinator() {
                    coordinator.notify_parse_complete(uri);
                }
            }

            self.refresh_project_metadata_facts(&metadata_roots);

            // Same repair as the watched-DELETED seam (#17332): eviction above
            // dropped index facts open consumers may have resolved through, and
            // a buffer edit is not coming to republish for them.
            self.republish_open_document_diagnostics();

            // Trigger client refresh after file deletions
            if let Err(e) = self.refresh_controller.refresh_all(self) {
                tracing::warn!(error = %e, "Failed to refresh client after file deletions");
            }
        }

        // This is a notification, no response needed
        Ok(None)
    }

    /// Handle workspace/willDeleteFiles request
    pub(super) fn handle_will_delete_files(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        if let Some(params) = params
            && let Some(files) = params["files"].as_array()
        {
            #[cfg(feature = "workspace")]
            if let Some(coordinator) = self.coordinator() {
                let idx = coordinator.index();
                let open_documents: Vec<(String, String)> = {
                    let documents = self.documents.lock();
                    documents
                        .iter()
                        .map(|(uri, doc)| (uri.clone(), doc.text_arc.to_string()))
                        .collect()
                };
                let deleting_uris: std::collections::HashSet<String> = files
                    .iter()
                    .filter_map(|file| file["uri"].as_str().map(|uri| self.normalize_uri_key(uri)))
                    .collect();
                let mut unsafe_deletes: Vec<(String, usize, Vec<String>)> = Vec::new();

                for file in files {
                    let Some(uri) = file["uri"].as_str() else {
                        continue;
                    };

                    tracing::debug!(uri, "File will be deleted");
                    let mut dependents: std::collections::BTreeSet<String> =
                        collect_cross_file_delete_dependents(idx, uri, &deleting_uris);
                    dependents.extend(collect_open_document_delete_dependents(
                        idx,
                        uri,
                        &deleting_uris,
                        &open_documents,
                    ));
                    dependents.extend(collect_symbol_reference_delete_dependents(
                        idx,
                        uri,
                        &deleting_uris,
                    ));
                    let dependents: Vec<String> = dependents.into_iter().collect();

                    if !dependents.is_empty() {
                        let examples: Vec<String> =
                            dependents.iter().take(3).map(|uri| short_uri(uri)).collect();
                        tracing::warn!(
                            uri,
                            dependent_file_count = dependents.len(),
                            "Safe delete detected dependent workspace files"
                        );
                        unsafe_deletes.push((short_uri(uri), dependents.len(), examples));
                    }
                }

                if !unsafe_deletes.is_empty() {
                    let msg = if unsafe_deletes.len() == 1 {
                        let (uri, dependent_count, examples) = &unsafe_deletes[0];
                        let example_suffix = if examples.is_empty() {
                            String::new()
                        } else {
                            format!(" Example dependents: {}.", examples.join(", "))
                        };
                        format!(
                            "Safe delete warning: '{}' has {} dependent workspace file(s). \
                                 Delete may break callers.{}",
                            uri, dependent_count, example_suffix
                        )
                    } else {
                        format!(
                            "Safe delete warning: {} files have dependent workspace files. \
                                 Delete may break callers.",
                            unsafe_deletes.len()
                        )
                    };
                    if let Err(e) =
                        self.show_message(crate::runtime::window::MessageType::Warning, &msg)
                    {
                        tracing::debug!("Failed to send safe-delete warning: {}", e);
                    }
                }
            }
        }

        // Return empty edit - no cleanup edits needed for now
        Ok(Some(json!({"changes": {}})))
    }

    /// Handle workspace/willCreateFiles request
    pub(super) fn handle_will_create_files(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        if let Some(params) = params
            && let Some(files) = params["files"].as_array()
        {
            for file in files {
                let Some(uri) = file["uri"].as_str() else {
                    continue;
                };

                tracing::debug!("File will be created: {}", uri);
            }
        }

        // Return empty edit - no setup edits needed for now
        Ok(Some(json!({"changes": {}})))
    }

    /// Handle workspace/didCreateFiles notification
    pub(super) fn handle_did_create_files(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        if let Some(params) = params
            && let Some(files) = params["files"].as_array()
        {
            // Second delivery path for metadata changes (#13640); see
            // `handle_did_delete_files`.
            let mut metadata_roots: std::collections::BTreeSet<std::path::PathBuf> =
                std::collections::BTreeSet::new();

            let mut processed_any = false;
            for file in files {
                let Some(uri) = file["uri"].as_str() else {
                    continue;
                };
                processed_any = true;

                metadata_roots.extend(self.project_metadata_roots_for_uri(uri));

                tracing::debug!("File created: {}", uri);

                // A created folder may already hold files, which get no event.
                #[cfg(feature = "workspace")]
                if folder_reindex::folder_path_from_uri(uri).is_some() {
                    self.queue_folder_reindex(uri);
                    continue;
                }

                // Open-buffer authority (#8041): `didCreateFiles` is client
                // FILE-operation authority, not document lifecycle authority.
                // When a created path collides with an open document, the
                // editor buffer stays authoritative; indexing disk bytes here
                // would silently replace it as the source of workspace facts.
                // Mirrors the watcher guard in
                // `process_file_watcher_uri_immediate`: skipping loses at most
                // one disk refresh for a genuinely closed file, which the next
                // event or scan recovers.
                if self.document_is_open(uri) {
                    self.record_backing_file_transition(uri, BackingFileTransition::Changed);
                    self.invalidate_module_resolution_negative_cache_for_uri(uri);
                    tracing::debug!(
                        uri,
                        "Explicit create for open document — buffer remains \
                         authoritative; disk re-index skipped (#8041)"
                    );
                    continue;
                }

                // Explicit creates use the same filesystem-byte classifier as
                // watched changes. This keeps extensionless shebang scripts
                // live and evicts their facts when the shebang is removed.
                self.process_file_watcher_uri_immediate(uri);
            }

            self.refresh_project_metadata_facts(&metadata_roots);

            // Trigger client refresh after file creations
            if let Err(e) = self.refresh_controller.refresh_non_diagnostic_providers(self) {
                tracing::warn!("Failed to refresh client after file creations: {}", e);
            }

            // Each usable event invalidates consumer diagnostics. The pull
            // request must not be lost in the controller's leading-edge debounce.
            if processed_any {
                self.refresh_diagnostics_after_watched_change();
            }
        }

        // This is a notification, no response needed
        Ok(None)
    }

    /// Handle workspace/didRenameFiles notification
    pub(super) fn handle_did_rename_files(
        &self,
        params: Option<Value>,
    ) -> Result<Option<Value>, JsonRpcError> {
        if let Some(params) = params
            && let Some(files) = params["files"].as_array()
        {
            // Second delivery path for metadata changes (#13640); see
            // `handle_did_delete_files`.
            let mut metadata_roots: std::collections::BTreeSet<std::path::PathBuf> =
                std::collections::BTreeSet::new();

            let mut processed_any = false;
            for file in files {
                let Some(old_uri) = file["oldUri"].as_str() else {
                    continue;
                };
                let Some(new_uri) = file["newUri"].as_str() else {
                    continue;
                };
                processed_any = true;

                self.invalidate_module_resolution_negative_cache_for_uri(old_uri);
                self.invalidate_module_resolution_negative_cache_for_uri(new_uri);

                // Normalize URIs so the index and pinned_doc_map_for
                // lookups (which use normalize_uri_key / uri_key) match
                // regardless of percent-encoding or case differences in
                // the client-supplied URIs (#3665).
                let old_uri = self.normalize_uri_key(old_uri);
                let new_uri = self.normalize_uri_key(new_uri);

                // Both ends matter (#13640): renaming `cpanfile` away retires
                // its declarations, and renaming a file onto `cpanfile`
                // establishes them.
                metadata_roots.extend(self.project_metadata_roots_for_uri(&old_uri));
                metadata_roots.extend(self.project_metadata_roots_for_uri(&new_uri));

                tracing::debug!("File renamed: {} -> {}", old_uri, new_uri);

                // Open-buffer authority (#8041): `didRenameFiles` is client
                // FILE-operation authority, not document lifecycle authority.
                // An open document instance stays bound to its original URI;
                // only the backing-path handoff is recorded here, and it is
                // resolved by the client's own didSave/didClose/didOpen
                // lifecycle. Silently retargeting the buffer would change its
                // identity without that authority.
                // Update the index for the renamed file
                // Note: Mutation operation - use coordinator with lifecycle tracking
                #[cfg(feature = "workspace")]
                if let Some(coordinator) = self.coordinator() {
                    let _transition = self.indexing_transition_lock.lock();
                    let old_document_open = self.document_is_open(&old_uri);
                    if old_document_open {
                        self.record_backing_file_transition(
                            &old_uri,
                            BackingFileTransition::RenamedOrMoved { new_uri: new_uri.clone() },
                        );
                    }

                    coordinator.notify_change(&old_uri);
                    coordinator.notify_change(&new_uri);

                    // Remove old file from index so old/new identities never
                    // coexist as current workspace facts.
                    coordinator.index().remove_file(&old_uri);
                    // A renamed directory URI must carry its indexed
                    // descendants away with it (#14186 review). No per-file
                    // events follow; the folder is queued below, and its files
                    // are indexed again at their new paths.
                    // Open descendants record the same RenamedOrMoved
                    // backing handoff as the exact-URI seam (#14074
                    // review).
                    self.evict_index_descendants(&old_uri, Some(&new_uri));

                    // Index new file if it's a Perl file. When a document is
                    // open at the new URI, its buffer — not disk bytes — is
                    // authoritative for that subject, so skip disk indexing.
                    if let Some(path) = uri_to_fs_path(&new_uri) {
                        // One admission authority (#14186): the rename
                        // destination classifies under the containing
                        // folder's discovery policy, matching the watcher
                        // and startup seams.
                        let admission = self.discovery_admission_config(&path);
                        match read_perl_source_file(&path, &admission) {
                            Ok(Some(content)) => {
                                // Match the create/watcher authority rule:
                                // disk I/O can race didOpen, so the decision
                                // must be made again after the read completes.
                                if self.document_is_open(&new_uri) {
                                    tracing::debug!(
                                        new_uri,
                                        "File opened while rename read was in flight — indexing skipped"
                                    );
                                } else if let Ok(url) = url::Url::parse(&new_uri) {
                                    coordinator.index().clear_file(&new_uri);
                                    match coordinator.index().index_file(url, content) {
                                        Ok(()) => {
                                            tracing::debug!("Indexed renamed file: {}", new_uri)
                                        }
                                        Err(e) => tracing::warn!(
                                            "Failed to index renamed file {}: {}",
                                            new_uri,
                                            e
                                        ),
                                    }
                                }
                            }
                            Ok(None) => {
                                if !self.document_is_open(&new_uri) {
                                    coordinator.index().clear_file(&new_uri);
                                }
                            }
                            Err(e) => {
                                tracing::debug!(
                                    "Failed to read renamed file for indexing ({}): {}",
                                    path.display(),
                                    e
                                );
                                if e.kind() == std::io::ErrorKind::NotFound
                                    && !self.document_is_open(&new_uri)
                                {
                                    coordinator.index().clear_file(&new_uri);
                                }
                            }
                        }
                    }

                    coordinator.notify_parse_complete(&old_uri);
                    coordinator.notify_parse_complete(&new_uri);
                }

                #[cfg(feature = "workspace")]
                if folder_reindex::folder_path_from_uri(&new_uri).is_some() {
                    self.queue_folder_reindex(&new_uri);
                }

                // No document-store mutation here (#8041): the open buffer
                // keeps its URI and instance until the client's own document
                // lifecycle (didOpen/didClose) resolves the rename handoff.
            }

            self.refresh_project_metadata_facts(&metadata_roots);

            // Trigger client refresh after file renames
            if let Err(e) = self.refresh_controller.refresh_non_diagnostic_providers(self) {
                tracing::warn!(error = %e, "Failed to refresh client after file renames");
            }

            // Pair push republish with a capability-aware pull refresh for
            // every usable event, including successive operations (#18116).
            if processed_any {
                self.refresh_diagnostics_after_watched_change();
            }
        }

        // This is a notification, no response needed
        Ok(None)
    }

    /// Handle workspace/didChangeWorkspaceFolders notification
    pub(super) fn handle_did_change_workspace_folders(
        &self,
        params: Option<Value>,
    ) -> Result<(), JsonRpcError> {
        if let Some(params) = params
            && let Some(event) = params.get("event")
        {
            let change = extract_workspace_folder_change(event);
            if change.added.is_empty() && change.removed.is_empty() {
                tracing::debug!("Ignoring empty workspace folder change notification");
                return Ok(());
            }

            self.clear_module_resolution_negative_cache();

            let _indexing_transition = self.indexing_transition_lock.lock();

            // Publish the unavailable phase under the same identity authority
            // used by diagnostic sinks, then release it before folder/index
            // work. Readers cannot observe a stable topology during the
            // membership/configuration transition.
            {
                let _identity_guard = self.workspace_identity_lock.lock();
                self.workspace_topology_stable.store(false, std::sync::atomic::Ordering::SeqCst);
                self.workspace_topology_generation
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }

            // Membership and the configuration loaded for that membership are
            // one publication unit.  Readers may continue, but the sink must
            // reject subjects until both authorities are installed.
            if !change.added.is_empty() {
                let mut workspace_folders = self.workspace_folders.lock();
                // Invalidate subjects while the topology guard is held so an
                // added root cannot race a reader with the old generation.
                for uri in &change.added {
                    tracing::debug!(uri, "Added workspace folder");
                    let mut folder_state =
                        super::workspace_folder::WorkspaceFolderState::new(uri.clone());

                    // Resolve the folder path
                    if let Some(path) = super::source_path_from_uri(uri) {
                        folder_state = folder_state.with_path(path);
                    }

                    workspace_folders.push(folder_state);
                }
            }

            if !change.removed.is_empty() {
                let removed_uris: std::collections::HashSet<String> =
                    change.removed.iter().cloned().collect();

                // Apply the topology transition while holding only the
                // workspace-folder authority.  Eviction acquires `documents`
                // (and subordinate caches), so calling it while this guard is
                // live would invert the established publication order
                // (`documents` -> `workspace_folders`) and can deadlock a
                // concurrent diagnostic commit.  Capture the exact removed
                // identities, release the topology guard, then retire their
                // document/index state in a second phase.
                self.apply_workspace_folder_removal(&removed_uris);

                for uri in &change.removed {
                    tracing::debug!(uri, "Removed workspace folder");
                    self.evict_workspace_folder_state(uri);
                }
            }

            // Workspace folder membership changed, so any in-flight reverse
            // request now has stale per-folder scoping. Drop pending entries
            // before issuing a fresh `workspace/configuration` pull.
            self.pending_workspace_configuration_requests.lock().clear();

            // Update workspace index with new folder list
            #[cfg(feature = "workspace")]
            {
                if let Some(coordinator) = self.coordinator() {
                    coordinator.index().set_workspace_folders(self.workspace_folder_uris());

                    // Removed folders were evicted above before folder
                    // membership was updated.
                }
            }

            #[cfg(any(test, feature = "expose_lsp_test_api"))]
            if let Some(gate) =
                self.workspace_transition_test_gate.lock().ok().and_then(|mut gate| gate.take())
            {
                let _ = gate.started.send(());
                if gate.release.recv_timeout(Duration::from_secs(10)).is_err() {
                    return Err(crate::protocol::internal_error(
                        "workspace transition test gate was not released",
                    ));
                }
            }

            // Load config only after the index has accepted the same folder
            // membership, so new topology cannot observe the old policy.
            let config_complete = self.load_and_apply_project_config();
            if config_complete {
                let _identity_guard = self.workspace_identity_lock.lock();
                // Invalidate pre-transition and in-transition aggregate snapshots
                // before any reader can observe the new authority as stable.
                self.workspace_identity_generation
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.workspace_topology_stable.store(true, std::sync::atomic::Ordering::SeqCst);
            }

            drop(_indexing_transition);

            // The old reverse request was discarded with the old topology.
            // Pull the new folder set only after its local config is published.
            if config_complete {
                self.request_workspace_configuration_for_folders();
            }

            // Pull-capable clients will receive the refresh request below. A
            // push-only client has no refresh protocol, so retry diagnostics
            // for documents that survived the topology transition after the
            // new folder/configuration authorities are installed. The publish
            // path still performs its sink currentness check; this is only a
            // recomputation trigger for candidates rejected during the move.
            if !self.client_supports_pull_diags.load(std::sync::atomic::Ordering::Relaxed) {
                let open_uris = self.documents.lock().keys().cloned().collect::<Vec<_>>();
                for uri in open_uris {
                    self.publish_diagnostics(&uri);
                }
            }

            // Trigger client refresh after workspace folder changes
            if let Err(e) = self.refresh_controller.refresh_all(self) {
                tracing::warn!(error = %e, "Failed to refresh client after workspace folder changes");
            }

            // Rebuild workspace index after folder changes
            #[cfg(feature = "workspace")]
            self.start_workspace_indexing();
        }

        Ok(())
    }

    /// Apply the topology half of a workspace-folder removal.
    ///
    /// This helper deliberately touches only the workspace-folder authority.
    /// Document and cache retirement belongs to the subsequent phase after the
    /// guard returned here has been dropped; keeping that separation prevents
    /// a `workspace_folders -> documents` lock inversion with diagnostic
    /// publication.
    fn apply_workspace_folder_removal(&self, removed_uris: &std::collections::HashSet<String>) {
        let mut workspace_folders = self.workspace_folders.lock();
        workspace_folders.retain(|f| !removed_uris.contains(&f.uri));
        // Advance the topology identity while the membership mutation is
        // still protected.  Any diagnostic or virtual-content reader that
        // captured the previous generation must now fail its final
        // currentness check, even before document eviction completes.
        self.workspace_topology_generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Start a background workspace indexing scan
    ///
    /// Uses a compare-exchange guard on `indexing_in_progress` to ensure only
    /// one scan runs at a time.  If a scan is already running the call is
    /// coalesced into one follow-up scan.
    #[cfg(feature = "workspace")]
    pub(super) fn start_workspace_indexing(&self) {
        let Some(coordinator) = self.coordinator().map(Arc::clone) else {
            self.workspace_indexing_invocation_count.fetch_add(1, Ordering::SeqCst);
            return;
        };

        Self::start_workspace_indexing_with_resources(IndexingResources {
            coordinator,
            workspace_folders: Arc::clone(&self.workspace_folders),
            documents: OpenDocumentsHandle { documents: Arc::clone(&self.documents) },
            indexing_in_progress: Arc::clone(&self.indexing_in_progress),
            indexing_rescan_pending: Arc::clone(&self.indexing_rescan_pending),
            indexing_transition_lock: Arc::clone(&self.indexing_transition_lock),
            #[cfg(all(feature = "workspace", any(test, feature = "expose_lsp_test_api")))]
            indexing_commit_gate: Arc::clone(&self.indexing_commit_gate),
            #[cfg(test)]
            indexing_scan_observation: Arc::clone(&self.indexing_scan_observation),
            invocation_count: Arc::clone(&self.workspace_indexing_invocation_count),
            outbound: self.outbound.clone(),
            work_done_progress: self.client_capabilities.lock().work_done_progress_support,
            progress_tokens: Arc::clone(&self.progress_tokens),
            progress_token_to_request: Arc::clone(&self.progress_token_to_request),
            next_request_id: Arc::clone(&self.next_request_id),
            permission_denied_shown: Arc::clone(&self.permission_denied_shown),
            readiness_receipt: Arc::clone(&self.workspace_readiness_receipt),
            #[cfg(any(test, feature = "expose_lsp_test_api"))]
            readiness_start_gate: Arc::clone(&self.workspace_indexing_start_gate),
            #[cfg(any(test, feature = "expose_lsp_test_api"))]
            readiness_observer_id: self
                .readiness_receipt_observer_id
                .load(std::sync::atomic::Ordering::Relaxed),
        });
    }

    #[cfg(all(test, feature = "workspace"))]
    fn test_observe_indexing_scan(
        &self,
    ) -> Result<super::scan_gate_observation::ScanGateObservation, &'static str> {
        let mut slot = self.indexing_scan_observation.lock();
        if slot.is_some() {
            return Err("a scan observation is already waiting for admission on this server");
        }
        let (registration, observation) = super::scan_gate_observation::observe_scan();
        *slot = Some(registration);
        Ok(observation)
    }

    #[cfg(feature = "workspace")]
    fn start_workspace_indexing_with_resources(resources: IndexingResources) {
        resources.invocation_count.fetch_add(1, Ordering::SeqCst);

        if !claim_indexing_slot(
            &resources.indexing_in_progress,
            &resources.indexing_rescan_pending,
            &resources.indexing_transition_lock,
        ) {
            tracing::debug!("Workspace indexing already in progress, queued a follow-up scan");
            return;
        }

        // Take this registration only after admission. A queued follow-up or a
        // different server must not complete the current scan's observation.
        #[cfg(test)]
        let scan_observation = resources
            .indexing_scan_observation
            .lock()
            .take()
            .map(super::scan_gate_observation::ScanObservationRegistration::admitted);

        let restart_resources = resources.clone();
        let indexing_guard = IndexingGuard {
            indexing_in_progress: Arc::clone(&resources.indexing_in_progress),
            indexing_rescan_pending: Arc::clone(&resources.indexing_rescan_pending),
            indexing_transition_lock: Arc::clone(&resources.indexing_transition_lock),
            restart: Some(Box::new(move || {
                Self::start_workspace_indexing_with_resources(restart_resources);
            })),
        };

        let current_workspace_folders = Arc::clone(&resources.workspace_folders);
        let indexing_transition_lock = Arc::clone(&resources.indexing_transition_lock);
        let open_documents = resources.documents;
        let coordinator = resources.coordinator;

        // Ensure workspace folders are set in the index before indexing starts
        let workspace_folders = {
            let _transition = indexing_transition_lock.lock();
            let workspace_folders = resources.workspace_folders.lock().clone();
            let workspace_folder_uris =
                workspace_folders.iter().map(|folder| folder.uri.clone()).collect();
            coordinator.index().set_workspace_folders(workspace_folder_uris);
            workspace_folders
        };

        if workspace_folders.is_empty() {
            return;
        }

        let limits = coordinator.limits().clone();
        let caps = coordinator.performance_caps().clone();
        // Generate a request ID for the workDoneProgress/create call. Atomically
        // increment so it doesn't collide with IDs from other server-to-client requests.
        let progress_create_id = next_indexing_progress_request_id(&resources.next_request_id);
        let outbound = resources.outbound;
        let work_done_progress = resources.work_done_progress;
        // Keep the cancellation registry identity in a string namespace. The
        // progress-create request ID is server-generated, while the registry
        // also contains client request IDs; sharing numeric IDs would allow a
        // progress registration to overwrite an unrelated client request.
        let progress_request_id = indexing_cancellation_request_id();
        let progress_tokens = resources.progress_tokens;
        let progress_token_to_request = resources.progress_token_to_request;
        let cancellation_registered = if work_done_progress {
            let cancellation_token = PerlLspCancellationToken::new(
                progress_request_id.clone(),
                "workspace-indexing".to_string(),
            );
            if let Err(error) = GLOBAL_CANCELLATION_REGISTRY.register_token(cancellation_token) {
                tracing::warn!(%error, "Failed to register workspace indexing cancellation token");
                false
            } else {
                progress_tokens.lock().insert(WORKSPACE_INDEX_PROGRESS_TOKEN.to_string());
                progress_token_to_request.lock().insert(
                    WORKSPACE_INDEX_PROGRESS_TOKEN.to_string(),
                    progress_request_id.clone(),
                );
                true
            }
        } else {
            false
        };
        let permission_denied_shown = resources.permission_denied_shown;
        let readiness_receipt = resources.readiness_receipt;
        #[cfg(all(feature = "workspace", any(test, feature = "expose_lsp_test_api")))]
        let indexing_commit_gate = resources.indexing_commit_gate;
        #[cfg(any(test, feature = "expose_lsp_test_api"))]
        let readiness_start_gate = resources.readiness_start_gate;
        #[cfg(any(test, feature = "expose_lsp_test_api"))]
        let readiness_observer_id = resources.readiness_observer_id;

        let failure_coordinator = Arc::clone(&coordinator);
        let failure_in_progress = Arc::clone(&resources.indexing_in_progress);
        let failure_transition_lock = Arc::clone(&indexing_transition_lock);
        let failure_outbound = outbound.clone();

        let index_workspace = move || {
            // Declare first so exit is observed after the indexing/cancellation
            // guards have completed their cleanup, including early returns.
            #[cfg(test)]
            let mut scan_observation = scan_observation;
            let _guard = indexing_guard; // moved into closure, drops when closure exits
            let _cancellation_guard =
                cancellation_registered.then(|| WorkspaceIndexCancellationGuard {
                    progress_tokens,
                    progress_token_to_request,
                    request_id: progress_request_id.clone(),
                });
            #[cfg(test)]
            if let Some(observation) = &scan_observation {
                observation.worker_started();
            }
            let budget_start = Instant::now();
            {
                let mut receipt = readiness_receipt.lock();
                receipt.begin_workspace(budget_start);
                #[cfg(any(test, feature = "expose_lsp_test_api"))]
                receipt.set_test_observer_id(readiness_observer_id);
            }
            coordinator.transition_to_scanning();
            #[cfg(any(test, feature = "expose_lsp_test_api"))]
            crate::runtime::readiness::notify_workspace_indexing_started(&readiness_start_gate);

            // Send progress begin if client supports work done progress.
            if work_done_progress {
                send_progress_create(&outbound, progress_create_id);
                send_progress_begin(&outbound);
            }

            // One admission authority (#14186): each folder's configured
            // extras are normalized through `DiscoveryConfig::new` and paired
            // with its root. The final seam resolves every path against the
            // most-specific containing root, so nested roots are never
            // over-admitted by a looser parent policy and raw config
            // spellings (".FOO", " BAR ") admit exactly what discovery's
            // authority admits.
            let admission_roots: Vec<(std::path::PathBuf, super::file_discovery::DiscoveryConfig)> =
                workspace_folders
                    .iter()
                    .filter_map(|folder| {
                        let root = folder.path.clone().or_else(|| uri_to_fs_path(&folder.uri))?;
                        let admission = super::file_discovery::DiscoveryConfig::new(
                            folder.effective_workspace_config.discovery_extra_extensions.clone(),
                            Vec::new(),
                        );
                        Some((root, admission))
                    })
                    .collect();

            let mut files: Vec<std::path::PathBuf> = Vec::new();
            let mut early_exit: Option<(EarlyExitReason, u64, usize, usize)> = None;
            // #17245: the initial scan budget no longer stops the scan. When the
            // budget trips, the scan reports the partial-index window once
            // (ready_limited) — during discovery if discovery alone overruns
            // the budget, otherwise at the indexing loop's first check — and
            // keeps indexing the remaining files, so coverage completes instead
            // of freezing at a permanent partial index.
            // `initial_budget_reported` makes that report fire exactly once;
            // `discovery_budget_warned` de-duplicates the discovery-phase warn
            // log.
            let mut initial_budget_reported = false;
            let mut discovery_budget_warned = false;
            let mut indexing_receipt = WorkspaceIndexingReceipt::default();
            let discovery_started = Instant::now();

            'scan: for folder_state in workspace_folders {
                if indexing_cancellation_is_requested(cancellation_registered, &progress_request_id)
                {
                    let elapsed_ms = budget_start.elapsed().as_millis() as u64;
                    early_exit = Some((EarlyExitReason::Cancelled, elapsed_ms, 0, files.len()));
                    break 'scan;
                }
                let Some(root) =
                    folder_state.path.clone().or_else(|| uri_to_fs_path(&folder_state.uri))
                else {
                    tracing::debug!(
                        uri = %folder_state.uri,
                        "Skipping non-filesystem workspace folder during indexing scan"
                    );
                    continue;
                };

                let workspace_config = &folder_state.effective_workspace_config;
                let discovery_config = super::file_discovery::DiscoveryConfig::new(
                    workspace_config.discovery_extra_extensions.clone(),
                    workspace_config.discovery_extra_skipped_dirs.clone(),
                );
                let discovery = super::file_discovery::discover_perl_files_with_config_and_cancel(
                    &root,
                    &workspace_config.include_paths,
                    &discovery_config,
                    || {
                        indexing_cancellation_is_requested(
                            cancellation_registered,
                            &progress_request_id,
                        )
                    },
                );

                if discovery.cancelled {
                    let elapsed_ms = budget_start.elapsed().as_millis() as u64;
                    early_exit = Some((EarlyExitReason::Cancelled, elapsed_ms, 0, files.len()));
                    break 'scan;
                }

                for path in discovery.files {
                    if indexing_cancellation_is_requested(
                        cancellation_registered,
                        &progress_request_id,
                    ) {
                        let elapsed_ms = budget_start.elapsed().as_millis() as u64;
                        early_exit = Some((EarlyExitReason::Cancelled, elapsed_ms, 0, files.len()));
                        break 'scan;
                    }
                    files.push(path);
                    let total_files = files.len();

                    if total_files.is_multiple_of(64) {
                        coordinator.update_scan_progress(total_files);
                    }

                    let elapsed_ms = budget_start.elapsed().as_millis() as u64;
                    if total_files >= limits.max_files {
                        early_exit = Some((EarlyExitReason::FileLimit, elapsed_ms, 0, total_files));
                        break 'scan;
                    }

                    if elapsed_ms > caps.initial_scan_budget_ms && !discovery_budget_warned {
                        // #17245: discovery past the budget no longer abandons
                        // the scan, and the partial-index window is reported
                        // HERE rather than waiting for the indexing loop: on a
                        // workspace whose discovery alone outlasts the budget,
                        // the client would otherwise stay on an unqualified
                        // building report well past the configured budget
                        // (review on PR #17274). The index is empty-but-partial
                        // at this moment, so the ready_limited payload is
                        // honest. Setting `initial_budget_reported` keeps the
                        // indexing loop from reporting a second time; discovery
                        // continues toward the max_files limit.
                        discovery_budget_warned = true;
                        initial_budget_reported = true;
                        send_index_budget_exceeded_notification(&outbound, elapsed_ms);
                        tracing::warn!(
                            elapsed_ms,
                            discovered = total_files,
                            budget_ms = caps.initial_scan_budget_ms,
                            "Initial scan budget exhausted during discovery; \
                             discovery continues (#17245)"
                        );
                    }
                }
            }

            coordinator.update_scan_progress(files.len());
            readiness_receipt.lock().record_peak_queued_work(files.len());
            indexing_receipt.record_phase(IndexingPhase::Discovery, discovery_started.elapsed());
            indexing_receipt.record_discovery(files.len(), budget_start.elapsed());
            coordinator.transition_to_indexing(files.len());

            let mut indexed_files = 0usize;
            let total_files = files.len();
            // Track the last file count at which a progress report was sent so we
            // can batch updates every 50 files (avoid flooding small workspaces).
            let mut last_reported = 0usize;

            for path in files {
                if indexing_cancellation_is_requested(cancellation_registered, &progress_request_id)
                {
                    let elapsed_ms = budget_start.elapsed().as_millis() as u64;
                    early_exit =
                        Some((EarlyExitReason::Cancelled, elapsed_ms, indexed_files, total_files));
                    break;
                }
                let elapsed_ms = budget_start.elapsed().as_millis() as u64;
                if elapsed_ms > caps.initial_scan_budget_ms && !initial_budget_reported {
                    // #17245: the initial scan budget degrades readiness
                    // reporting, not coverage. The index IS partial at this
                    // moment, so report the ready_limited window once, right
                    // away, and keep indexing the remaining files instead of
                    // freezing the workspace at a permanent partial index that
                    // no pass ever catches up. Completion below still runs the
                    // post-scan reconciliation and transitions to Ready, so
                    // the client sees ready_limited -> ready as coverage
                    // finishes.
                    //
                    // The coordinator deliberately stays in its live Building
                    // state: the scan is still running, `record_early_exit`
                    // must not count a scan that will complete as an early
                    // exit, and a mid-scan Degraded state would let generic
                    // parse-storm recovery mark the workspace Ready while
                    // unindexed files remain (review on PR #17274). The
                    // notification payload is exactly what a
                    // Degraded(ScanTimeout) state produces.
                    initial_budget_reported = true;
                    send_index_budget_exceeded_notification(&outbound, elapsed_ms);
                    tracing::warn!(
                        elapsed_ms,
                        indexed_files,
                        total_files,
                        budget_ms = caps.initial_scan_budget_ms,
                        "Initial scan budget exhausted; indexing continues in the \
                         background while readiness reports ready_limited (#17245)"
                    );
                }

                let read_started = Instant::now();
                // #13308: read the raw bytes once and classify from the same
                // object that will be indexed. Discovery classified paths
                // earlier; an extensionless path rewritten or a symlink
                // retargeted between discovery and this final read must not
                // have its new non-Perl content indexed as Perl.
                // #14074 review: the regular-file screens in
                // `read_regular_file_bytes` keep a discovered path replaced
                // by a FIFO from blocking this read in
                // stat-to-open-swap windows — a blocked read would hold the
                // indexing slot forever and block every future scan.
                let source_bytes = match read_regular_file_bytes(&path) {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => {
                        indexing_receipt.record_phase(IndexingPhase::Read, read_started.elapsed());
                        tracing::debug!(
                            path = %path.display(),
                            "Startup scan skipped a discovered path replaced by a \
                             non-regular object"
                        );
                        continue;
                    }
                    Err(e) => {
                        indexing_receipt.record_phase(IndexingPhase::Read, read_started.elapsed());
                        indexing_receipt.record_read_error();
                        if is_permission_denied_error(&e) {
                            // ONE-TIME window/showMessage (AtomicBool guard)
                            if permission_denied_shown
                                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                                .is_ok()
                            {
                                let msg = "Perl LSP: some workspace files could not be read \
                                           due to permission denied. Features for those files \
                                           will be unavailable. Check file permissions.";
                                if let Err(send_err) = outbound.send_notification(
                                    "window/showMessage",
                                    json!({ "type": 2, "message": msg }),
                                ) {
                                    tracing::warn!(
                                        error = %send_err,
                                        "Failed to send permission-denied showMessage"
                                    );
                                }
                            }
                            // Per-file diagnostic (always fires for each affected file)
                            if let Ok(url) = Url::from_file_path(&path) {
                                let uri_str = url.as_str();
                                if let Err(send_err) = outbound.send_notification(
                                    "textDocument/publishDiagnostics",
                                    json!({
                                        "uri": uri_str,
                                        "diagnostics": [{
                                            "range": {
                                                "start": { "line": 0, "character": 0 },
                                                "end":   { "line": 0, "character": 0 }
                                            },
                                            "severity": 1,
                                            "source": "perl-lsp",
                                            "message": format!(
                                                "File cannot be read: permission denied ({})",
                                                path.display()
                                            )
                                        }]
                                    }),
                                ) {
                                    tracing::warn!(
                                        error = %send_err,
                                        "Failed to send permission-denied diagnostic"
                                    );
                                }
                            }
                        } else {
                            tracing::debug!(
                                "Skipping unreadable file during indexing ({}): {}",
                                path.display(),
                                e
                            );
                        }
                        continue;
                    }
                };
                indexing_receipt.record_phase(IndexingPhase::Read, read_started.elapsed());
                // The seam resolves the most-specific containing folder's
                // policy, so a discovered file can only be rejected when its
                // content changed after discovery (reclassification) or a
                // stricter nested root owns the path.
                let admission = most_specific_admission(&admission_roots, &path);
                if !indexing_seam_admits_perl_source(&path, &source_bytes, &admission) {
                    tracing::debug!(
                        path = %path.display(),
                        "Startup scan skipped non-Perl content reclassified at the \
                         final indexing seam"
                    );
                    // #14186: a previously indexed script that lost its Perl
                    // identity between scans must not keep stale searchable
                    // facts. Clear under the same transition/open-buffer
                    // authority the watcher reclassification path uses.
                    if let Ok(url) = Url::from_file_path(&path) {
                        let uri = url.to_string();
                        let _transition = indexing_transition_lock.lock();
                        // Method call on purpose: the closure must capture
                        // the whole `OpenDocumentsHandle` (whose unsafe
                        // Send/Sync carries the pointer-safety invariant),
                        // not the raw `Arc<Mutex<HashMap<..>>>` field that
                        // disjoint closure capture would otherwise select.
                        if !open_documents.is_open(&uri) {
                            coordinator.index().clear_file(&uri);
                            tracing::debug!(
                                uri,
                                "Cleared stale facts for file reclassified out of Perl \
                                 at the startup seam"
                            );
                        }
                    }
                    continue;
                }
                let content = crate::util::decode_source_bytes(&source_bytes).into_text();
                let Ok(url) = Url::from_file_path(&path) else {
                    indexing_receipt.record_index_error();
                    continue;
                };
                let read_elapsed = read_started.elapsed();
                let index_started = Instant::now();
                let indexed_uri = url.to_string();
                let index_result = {
                    let _transition = indexing_transition_lock.lock();
                    #[cfg(test)]
                    if let Some(observation) = &mut scan_observation {
                        observation.first_commit_gate();
                    }
                    #[cfg(all(feature = "workspace", any(test, feature = "expose_lsp_test_api")))]
                    crate::runtime::readiness::notify_indexing_commit_gate(&indexing_commit_gate);
                    // Scope the folder-membership recheck to its own guard
                    // (#16651): this mutex must NOT be held across
                    // `index_file` below. `index_file` blocks on the workspace
                    // index's semantic-map write locks (`fact_shards.write()`
                    // et al.) inside its commit, and a diagnostics publication
                    // that took those same maps as a combined read
                    // (`with_semantic_queries_for_uri`) resolves modules
                    // through `workspace_folders.lock()` from inside its
                    // callback — holding the folders lock here across the
                    // commit made that pair a permanent ABBA deadlock: the
                    // indexer waited on the semantic maps while the
                    // diagnostics publisher waited on this lock, freezing
                    // indexing mid-scan and wedging every subsequent request
                    // (completion included) behind them. The membership check
                    // is a point-in-time admission decision; it never needed
                    // the commit to be atomic with folder state, and
                    // open-buffer authority (#8041, #14186) is protected by
                    // the transition critical section and the `is_open`
                    // recheck below, not by this guard.
                    let path_in_current_workspace = {
                        let current_folders = current_workspace_folders.lock();
                        path_is_in_current_workspace(&path, &current_folders)
                    };
                    if !path_in_current_workspace {
                        tracing::debug!(
                            path = %path.display(),
                            "Skipping file from workspace folder removed during indexing"
                        );
                        None
                    } else if open_documents.is_open(&indexed_uri) {
                        // Open-buffer authority (#8041, #14186): didOpen can
                        // insert during the read-to-lock window above. The
                        // recheck and the commit share this critical section,
                        // so a buffer inserted before the commit is seen here
                        // and its disk re-index is skipped; a didOpen that
                        // waits on this lock commits the buffer afterwards.
                        // Either way the disk bytes read before the lock can
                        // never replace live buffer facts.
                        tracing::debug!(
                            uri = %indexed_uri,
                            "Open document inserted during startup scan — buffer \
                             remains authoritative; disk re-index skipped"
                        );
                        // The disk was not indexed, but the URI's workspace
                        // facts are current through buffer authority, so the
                        // readiness receipt observes it as ready (the
                        // buffer's own lifecycle owns those facts).
                        readiness_receipt.lock().record_indexed_uri(&indexed_uri, Instant::now());
                        None
                    } else {
                        Some(coordinator.index().index_file(url, content))
                    }
                };
                let Some(index_result) = index_result else {
                    continue;
                };
                let index_elapsed = index_started.elapsed();
                indexing_receipt.record_phase(IndexingPhase::IndexFileOperation, index_elapsed);
                if index_result.is_ok() {
                    indexing_receipt.record_indexed_file(
                        &path,
                        read_elapsed,
                        index_started.elapsed(),
                    );
                    readiness_receipt.lock().record_indexed_uri(&indexed_uri, Instant::now());
                    indexed_files += 1;
                    coordinator.update_building_progress(indexed_files);

                    // Send a progress report every 50 files.
                    if work_done_progress && indexed_files - last_reported >= 50 {
                        send_progress_report(&outbound, indexed_files, total_files);
                        last_reported = indexed_files;
                    }
                } else {
                    indexing_receipt.record_index_error();
                }
            }

            // Cross-scan declassification reconciliation (#14186 review):
            // discovery cannot re-return an extensionless path whose shebang
            // is already gone, so a script declassified between scans never
            // reaches the final seam and its earlier facts would survive.
            // Re-audit indexed extensionless URIs under the scanned roots and
            // evict exactly those the admission authority rejects on current
            // disk bytes — the same evidence a watcher CHANGED event applies.
            // Only a scan that ran to completion reconciles: a budget-limited
            // scan proves nothing about absence.
            if early_exit.is_none() {
                for indexed in coordinator.index().document_store().all_documents() {
                    let uri = indexed.uri.clone();
                    let Some(path) = uri_to_fs_path(&uri) else {
                        continue;
                    };
                    if path.extension().is_some() {
                        // Extension-bearing paths re-enter discovery by path
                        // alone; only extensionless scripts declassify without
                        // discovery noticing.
                        continue;
                    }
                    if !admission_roots.iter().any(|(root, _)| path.starts_with(root)) {
                        continue;
                    }
                    // Read and classify OUTSIDE the transition lock (#14074
                    // review): `read_perl_source_file` screens non-regular
                    // objects before opening, so a regular-file-to-FIFO
                    // replacement cannot block this read, and the lock never
                    // spans disk I/O — a blocked read holding the lock would
                    // wedge every didOpen transition behind it. `Ok(None)`
                    // means the object is not admitted Perl source on current
                    // disk bytes — the same evidence a watcher CHANGED event
                    // applies. Unreadable objects are transient; keep facts
                    // until a later event confirms disk content. Openness is
                    // snapshotted before the read and re-checked after it,
                    // matching the watcher seam's race discipline (#8041).
                    if open_documents.is_open(&uri) {
                        continue;
                    }
                    let admission = most_specific_admission(&admission_roots, &path);
                    let admitted = read_perl_source_file(&path, &admission)
                        .map(|content| content.is_some())
                        .unwrap_or(true);
                    let _transition = indexing_transition_lock.lock();
                    if open_documents.is_open(&uri) {
                        continue;
                    }
                    if !admitted {
                        coordinator.index().clear_file(&uri);
                        tracing::debug!(
                            uri,
                            "Rescan reconciliation cleared declassified extensionless \
                             script facts"
                        );
                    }
                }
            }

            if let Some((reason, elapsed_ms, indexed_files, total_files)) = early_exit {
                indexing_receipt.log(budget_start.elapsed(), Some(reason));
                coordinator.record_early_exit(reason, elapsed_ms, indexed_files, total_files);
                match reason {
                    EarlyExitReason::Cancelled => {
                        coordinator.transition_to_degraded(DegradationReason::Cancelled);
                    }
                    EarlyExitReason::FileLimit => {
                        coordinator.transition_to_degraded(DegradationReason::ResourceLimit {
                            kind: ResourceKind::MaxFiles,
                        });
                    }
                    // #17245: InitialTimeBudget cannot currently reach
                    // `early_exit` — a budget trip degrades readiness and
                    // continues the scan instead of exiting. The arm stays as a
                    // safety net so a future early exit on this reason still
                    // lands in the honest degraded state.
                    EarlyExitReason::InitialTimeBudget | EarlyExitReason::IncrementalTimeBudget => {
                        coordinator
                            .transition_to_degraded(DegradationReason::ScanTimeout { elapsed_ms });
                    }
                }
                if work_done_progress {
                    let message = if reason == EarlyExitReason::Cancelled {
                        "Indexing cancelled"
                    } else {
                        "Indexing stopped early"
                    };
                    send_progress_end(&outbound, message);
                }
                readiness_receipt.lock().log();
                send_index_ready_notification(&outbound, &coordinator.state());
            } else if indexing_cancellation_is_requested(
                cancellation_registered,
                &progress_request_id,
            ) {
                let elapsed_ms = budget_start.elapsed().as_millis() as u64;
                coordinator.transition_to_degraded(DegradationReason::Cancelled);
                coordinator.record_early_exit(
                    EarlyExitReason::Cancelled,
                    elapsed_ms,
                    indexed_files,
                    total_files,
                );
                send_progress_end(&outbound, "Indexing cancelled");
                readiness_receipt.lock().log();
                send_index_ready_notification(&outbound, &coordinator.state());
            } else {
                indexing_receipt.log(budget_start.elapsed(), None);
                let resource_limited = matches!(
                    coordinator.state(),
                    IndexState::Degraded { reason: DegradationReason::ResourceLimit { .. }, .. }
                );
                if resource_limited {
                    readiness_receipt.lock().log();
                    if work_done_progress {
                        send_progress_end(&outbound, "Indexing stopped at resource limit");
                    }
                    send_index_ready_notification(&outbound, &coordinator.state());
                } else {
                    let file_count = coordinator.index().file_count();
                    let symbol_count = coordinator.index().symbol_count();
                    coordinator.transition_to_ready(file_count, symbol_count);
                    let mut receipt = readiness_receipt.lock();
                    receipt
                        .record_milestone(ReadinessMilestone::WholeWorkspaceReady, Instant::now());
                    receipt.log();
                    if work_done_progress {
                        send_progress_end(&outbound, "Indexing complete");
                    }
                    send_index_ready_notification(&outbound, &coordinator.state());
                }
            }
        };
        let spawned = std::thread::Builder::new()
            .name("workspace-indexer".to_string())
            .stack_size(super::ANALYSIS_STACK_BYTES)
            .spawn(index_workspace);
        if let Err(error) = spawned {
            report_indexing_start_failure(
                &error,
                &failure_coordinator,
                &failure_in_progress,
                &failure_transition_lock,
                &failure_outbound,
            );
        }
    }
}

#[cfg(feature = "workspace")]
#[derive(Clone, Copy)]
enum WorkspaceSymbolsTraceKind {
    SourceBackedReadyIndex,
    PartialIndexFallback,
    OpenDocumentFallback {
        name_index_candidate_count: usize,
        canonical_matched_count: usize,
        canonical_names_missing_from_candidates: usize,
    },
}

#[cfg(feature = "workspace")]
impl LspServer {
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    fn workspace_symbols_source_backed_count(&self, query: &str) -> usize {
        if query.is_empty() {
            return 0;
        }
        let IndexAccessMode::Full(coordinator) = route_index_access(self.coordinator()) else {
            return 0;
        };
        coordinator.index().search_source_symbols(query, Some(workspace_symbol_cap())).len()
    }

    fn record_workspace_symbols_provider_decision_trace(
        &self,
        query: &str,
        result_count: usize,
        kind: WorkspaceSymbolsTraceKind,
        generated_pilot_count: usize,
        index_gap: Option<&'static str>,
    ) {
        let index_gap = index_gap.or_else(|| self.workspace_index_incomplete_reason());
        let (
            decision,
            reason,
            fact_source,
            confidence,
            source_backed,
            source_backed_state,
            fallback_state,
            claim_boundary,
        ) = match kind {
            WorkspaceSymbolsTraceKind::SourceBackedReadyIndex
                if !query.is_empty() && generated_pilot_count > 0 =>
            {
                (
                    "acted",
                    "source_backed_generated_label_pilot",
                    "framework_adapter",
                    "medium",
                    true,
                    "ready_workspace_index_generated_label_pilot",
                    "none",
                    "returns ready-state source-backed workspace index symbols plus labeled generated/framework pilot symbols; generated symbols point to source framework declarations, not exact generated method bodies; dynamic, stale, and ambiguous compiler candidates remain gated",
                )
            }
            WorkspaceSymbolsTraceKind::SourceBackedReadyIndex if !query.is_empty() => (
                "acted",
                "source_backed_high_confidence",
                "compiler_fact",
                "high",
                true,
                "ready_workspace_index",
                "none",
                "returns ready-state source-backed workspace index symbols only; generated, dynamic, stale, and ambiguous compiler candidates remain gated",
            ),
            WorkspaceSymbolsTraceKind::SourceBackedReadyIndex => (
                "fallback",
                "empty_query",
                "legacy_workspace",
                "low",
                false,
                "empty_query_not_promoted",
                "legacy_provider",
                "empty workspace-symbol queries keep existing broad provider behavior; no compiler-symbol promotion",
            ),
            WorkspaceSymbolsTraceKind::PartialIndexFallback => (
                "fallback",
                "partial_index",
                "legacy_workspace",
                "medium",
                false,
                "partial_index_not_full_workspace",
                "legacy_provider",
                "partial-index workspace symbols remain fallback behavior until the index is fresh and ready",
            ),
            WorkspaceSymbolsTraceKind::OpenDocumentFallback { .. } => (
                "fallback",
                "open_document_fallback",
                "fallback",
                "low",
                false,
                "not_proven_by_workspace_index",
                "legacy_provider",
                "open-document workspace-symbol fallback does not promote compiler-backed workspace symbols",
            ),
        };

        let mut receipt = json!({
            "provider": "workspace_symbols",
            "provider_action": "workspace/symbol",
            "decision": decision,
            "reason": reason,
            "fact_source": fact_source,
            "confidence": confidence,
            // An empty answer over an index that missed files proves nothing.
            "freshness": if result_count == 0 && index_gap.is_some() { "unknown" } else { "fresh" },
            "source_backed": source_backed,
            "source_backed_state": source_backed_state,
            "dynamic_boundary": false,
            "fallback_state": fallback_state,
            "live_provider_result_kind": "array",
            "live_provider_result_count": result_count,
            "generated_pilot_count": generated_pilot_count,
            "query_empty": query.is_empty(),
            "live_cutover": if source_backed {
                if generated_pilot_count > 0 {
                    "partial_live_source_backed_generated_pilot"
                } else {
                    "partial_live_source_backed"
                }
            } else {
                "fallback_only"
            },
            "claim_boundary": claim_boundary,
        });
        if let Some(index_gap) = index_gap {
            receipt["index_state"] = json!("partial");
            receipt["index_reason"] = json!(index_gap);
        }
        if let WorkspaceSymbolsTraceKind::OpenDocumentFallback {
            name_index_candidate_count,
            canonical_matched_count,
            canonical_names_missing_from_candidates,
        } = kind
        {
            receipt["name_index_candidate_count"] = json!(name_index_candidate_count);
            receipt["canonical_matched_count"] = json!(canonical_matched_count);
            receipt["canonical_names_missing_from_candidates"] =
                json!(canonical_names_missing_from_candidates);
            receipt["candidate_acceleration"] = json!(WORKSPACE_SYMBOL_CANDIDATE_UNPROVEN);
        }

        self.record_provider_decision_trace("workspace_symbols", &receipt);
    }
}

#[cfg(feature = "workspace")]
fn collect_delete_target_module_names(
    index: &perl_workspace::workspace_index::WorkspaceIndex,
    uri: &str,
) -> std::collections::BTreeSet<String> {
    let mut module_names = std::collections::BTreeSet::new();
    let path_module_name = path_to_module_name(uri);
    if !path_module_name.is_empty() {
        module_names.insert(path_module_name);
    }

    for symbol in index.file_symbols(uri) {
        if matches!(symbol.kind, SymbolKind::Package | SymbolKind::Class | SymbolKind::Role)
            && let Some(module_name) = symbol
                .qualified_name
                .clone()
                .or_else(|| (!symbol.name.is_empty()).then_some(symbol.name.clone()))
        {
            module_names.insert(module_name);
        }
    }

    module_names
}

#[cfg(feature = "workspace")]
fn collect_cross_file_delete_dependents(
    index: &perl_workspace::workspace_index::WorkspaceIndex,
    uri: &str,
    deleting_uris: &std::collections::HashSet<String>,
) -> std::collections::BTreeSet<String> {
    let normalized_uri = perl_workspace::workspace_index::uri_key(uri);
    let module_names = collect_delete_target_module_names(index, uri);
    let mut dependents = std::collections::BTreeSet::new();
    for module_name in module_names {
        for dependent_uri in index.find_dependents(&module_name) {
            if dependent_uri != normalized_uri && !deleting_uris.contains(&dependent_uri) {
                dependents.insert(dependent_uri);
            }
        }
    }

    dependents
}

#[cfg(feature = "workspace")]
fn collect_open_document_delete_dependents(
    index: &perl_workspace::workspace_index::WorkspaceIndex,
    uri: &str,
    deleting_uris: &std::collections::HashSet<String>,
    open_documents: &[(String, String)],
) -> std::collections::BTreeSet<String> {
    let normalized_uri = perl_workspace::workspace_index::uri_key(uri);
    let module_names = collect_delete_target_module_names(index, uri);
    let mut dependents = std::collections::BTreeSet::new();

    for (doc_uri, text) in open_documents {
        let normalized_doc_uri = perl_workspace::workspace_index::uri_key(doc_uri);
        if normalized_doc_uri == normalized_uri || deleting_uris.contains(&normalized_doc_uri) {
            continue;
        }

        if module_names.iter().any(|module_name| {
            !plan_module_rename_edits(text, module_name, "__PerlLspDeleteProbe__").is_empty()
        }) {
            dependents.insert(normalized_doc_uri);
        }
    }

    dependents
}

#[cfg(feature = "workspace")]
fn collect_symbol_reference_delete_dependents(
    index: &perl_workspace::workspace_index::WorkspaceIndex,
    uri: &str,
    deleting_uris: &std::collections::HashSet<String>,
) -> std::collections::BTreeSet<String> {
    let normalized_uri = perl_workspace::workspace_index::uri_key(uri);
    let mut dependents = std::collections::BTreeSet::new();

    for symbol in index.file_symbols(uri) {
        let mut names = std::collections::BTreeSet::new();
        if !symbol.name.is_empty() {
            names.insert(symbol.name.clone());
        }
        if let Some(qualified_name) = symbol.qualified_name
            && !qualified_name.is_empty()
        {
            names.insert(qualified_name);
        }

        for symbol_name in names {
            for reference in index.find_references(&symbol_name) {
                let reference_uri = perl_workspace::workspace_index::uri_key(&reference.uri);
                if reference_uri != normalized_uri && !deleting_uris.contains(&reference_uri) {
                    dependents.insert(reference_uri);
                }
            }
        }
    }

    dependents
}

fn short_uri(uri: &str) -> String {
    Url::parse(uri)
        .ok()
        .and_then(|parsed| {
            parsed.path_segments().and_then(|mut s| s.next_back().map(str::to_owned))
        })
        .filter(|tail| !tail.is_empty())
        .unwrap_or_else(|| uri.to_string())
}

/// Return `true` if `module_name` appears in `text` as a whole-identifier token.
///
/// This prevents false-positive rename warnings when a short module name (e.g. `"Base"`)
/// appears as a suffix of an unrelated longer identifier (e.g. `"Database"`).  The check
/// rejects any match that is immediately preceded or followed by a word character (`\w`)
/// or a colon (`:`), both of which extend a Perl identifier.
pub(super) fn module_name_appears_in_text(text: &str, module_name: &str) -> bool {
    if module_name.is_empty() {
        return false;
    }
    let name_len = module_name.len();
    let text_len = text.len();

    let mut start = 0usize;
    while start + name_len <= text_len {
        if let Some(pos) = text[start..].find(module_name) {
            let abs = start + pos;
            // Check character before the match
            let before_ok = abs == 0 || {
                let c = text[..abs].chars().next_back();
                c.is_none_or(|c| !is_perl_identifier_continue(c))
            };
            // Check character after the match
            let after_ok = abs + name_len >= text_len || {
                let c = text[abs + name_len..].chars().next();
                c.is_none_or(|c| !is_perl_identifier_continue(c))
            };
            if before_ok && after_ok {
                return true;
            }
            start = abs + 1;
        } else {
            break;
        }
    }
    false
}

fn is_perl_identifier_continue(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == ':'
}

/// Convert a file path to a Perl module name
pub(super) fn path_to_module_name(uri: &str) -> String {
    #[cfg(feature = "workspace")]
    let path =
        uri_to_fs_path(uri).and_then(|p| p.to_str().map(|s| s.to_string())).unwrap_or_else(|| {
            // Fallback to trim_start_matches for backward compatibility
            uri.trim_start_matches("file://").to_string()
        });
    #[cfg(not(feature = "workspace"))]
    let path = uri.trim_start_matches("file://").to_string();

    file_path_to_module_name(&path)
}

#[cfg(test)]
mod tests {
    // Test assertions favor `expect_err()` with a descriptive message over
    // silent unwraps; the workspace-wide deny is a production-code rule.
    #![allow(clippy::expect_used)]
    #[cfg(feature = "workspace")]
    use super::WORKSPACE_INDEX_PROGRESS_TOKEN;
    use super::{BackingFileTransition, LspServer, module_name_appears_in_text};
    #[cfg(feature = "workspace")]
    use crate::cancellation::{GLOBAL_CANCELLATION_REGISTRY, PerlLspCancellationToken};
    #[cfg(feature = "workspace")]
    use crate::protocol::JsonRpcId;
    #[cfg(feature = "workspace")]
    use crate::util::read_text_file_with_encoding;
    use parking_lot::Mutex;
    use perl_lsp_rs_core::transport::framing::ContentLengthFramer;
    #[cfg(feature = "workspace")]
    use perl_workspace::workspace_index::{
        DegradationReason, IndexCoordinator, IndexPerformanceCaps, IndexResourceLimits, IndexState,
    };
    use serde_json::{Value, json};
    use std::io::{self, Write};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    mod windows;

    #[test]
    fn workspace_symbol_resolve_missing_params_name_method_and_field() {
        let err = LspServer::new()
            .handle_workspace_symbol_resolve(None)
            .expect_err("missing workspace symbol params must be rejected");

        assert_eq!(err.code, crate::protocol::INVALID_PARAMS);
        assert_eq!(err.message, "workspace/symbol/resolve: missing required parameter 'params'");
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn filesystem_watcher_classifier_accepts_shebang_files_but_not_uri_only_names()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let perl_path = directory.path().join("tool");
        let shell_path = directory.path().join("shell-tool");
        std::fs::write(&perl_path, "#!/usr/bin/env perl\n1;\n")?;
        std::fs::write(&shell_path, "#!/bin/sh # perl\necho hi\n")?;
        let perl_uri = url::Url::from_file_path(&perl_path).map_err(|_| "invalid Perl URI")?;
        let shell_uri = url::Url::from_file_path(&shell_path).map_err(|_| "invalid shell URI")?;

        assert!(!perl_parser_core::source_file::is_perl_source_uri(perl_uri.as_str()));
        assert!(super::is_perl_source_uri_on_disk(perl_uri.as_str()));
        assert!(!super::is_perl_source_uri_on_disk(shell_uri.as_str()));
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn file_lifecycle_paths_index_extensionless_shebang_scripts()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let old_path = directory.path().join("tool");
        let new_path = directory.path().join("renamed-tool");
        std::fs::write(&old_path, "#!/usr/bin/env perl\nsub created_tool { 1 }\n1;\n")?;
        let old_uri = url::Url::from_file_path(&old_path).map_err(|_| "invalid old URI")?;
        let new_uri = url::Url::from_file_path(&new_path).map_err(|_| "invalid new URI")?;

        let mut server = LspServer::new();
        server.index_coordinator =
            Some(std::sync::Arc::new(IndexCoordinator::with_limits_and_caps(
                IndexResourceLimits::default(),
                IndexPerformanceCaps::default(),
            )));

        server.handle_did_create_files(Some(json!({
            "files": [{ "uri": old_uri.to_string() }]
        })))?;
        let created = server
            .coordinator()
            .ok_or("missing index coordinator")?
            .index()
            .find_symbols("created_tool");
        assert_eq!(created.len(), 1, "didCreateFiles must index an extensionless Perl script");

        std::fs::write(&old_path, "#!/usr/bin/env perl\nsub changed_tool { 1 }\n1;\n")?;
        server.handle_did_change_watched_files(Some(json!({
            "changes": [{ "uri": old_uri.to_string(), "type": 2 }]
        })))?;
        let changed = server
            .coordinator()
            .ok_or("missing index coordinator")?
            .index()
            .find_symbols("changed_tool");
        assert_eq!(changed.len(), 1, "watched changes must re-index an extensionless Perl script");

        std::fs::write(&old_path, "plain text after the shebang is removed\n")?;
        server.handle_did_change_watched_files(Some(json!({
            "changes": [{ "uri": old_uri.to_string(), "type": 2 }]
        })))?;
        let stale = server
            .coordinator()
            .ok_or("missing index coordinator")?
            .index()
            .find_symbols("changed_tool");
        assert!(stale.is_empty(), "removing the shebang must evict stale workspace symbols");

        std::fs::write(&old_path, "#!/usr/bin/env perl\nsub changed_tool { 1 }\n1;\n")?;
        std::fs::rename(&old_path, &new_path)?;
        server.handle_did_rename_files(Some(json!({
            "files": [{ "oldUri": old_uri.to_string(), "newUri": new_uri.to_string() }]
        })))?;
        let renamed = server
            .coordinator()
            .ok_or("missing index coordinator")?
            .index()
            .find_symbols("changed_tool");
        assert_eq!(renamed.len(), 1, "renames must index an extensionless Perl script");
        assert!(
            server
                .coordinator()
                .ok_or("missing index coordinator")?
                .index()
                .file_symbols(old_uri.as_str())
                .is_empty(),
            "renames must remove the old extensionless file identity"
        );
        assert_eq!(
            server
                .coordinator()
                .ok_or("missing index coordinator")?
                .index()
                .file_symbols(new_uri.as_str())
                .len(),
            1,
            "renames must retain the new extensionless file identity"
        );
        Ok(())
    }

    #[cfg(all(feature = "workspace", unix))]
    #[test]
    fn changed_events_retain_facts_when_the_disk_read_fails()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir()?;
        let script_path = directory.path().join("transient-tool");
        let script_uri = url::Url::from_file_path(&script_path).map_err(|_| "invalid URI")?;
        std::fs::write(&script_path, "#!/usr/bin/env perl\nsub transient_tool { 1 }\n1;\n")?;

        let mut server = LspServer::new();
        server.index_coordinator =
            Some(std::sync::Arc::new(IndexCoordinator::with_limits_and_caps(
                IndexResourceLimits::default(),
                IndexPerformanceCaps::default(),
            )));

        server.handle_did_change_watched_files(Some(json!({
            "changes": [{ "uri": script_uri.to_string(), "type": 2 }]
        })))?;
        let index = server.coordinator().ok_or("missing index coordinator")?.index();
        assert!(
            index
                .file_symbols(script_uri.as_str())
                .iter()
                .any(|symbol| symbol.name == "transient_tool"),
            "the readable script must be indexed by its changed event"
        );

        // A permission change makes the next read fail with an error that is
        // not NotFound. The facts indexed before the failure must survive the
        // event instead of being evicted as confirmed non-Perl content.
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o000))?;
        server.handle_did_change_watched_files(Some(json!({
            "changes": [{ "uri": script_uri.to_string(), "type": 2 }]
        })))?;
        assert!(
            index
                .file_symbols(script_uri.as_str())
                .iter()
                .any(|symbol| symbol.name == "transient_tool"),
            "a transient read failure must retain existing facts"
        );

        // A later confirmed read still reconciles the index.
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o644))?;
        std::fs::write(&script_path, "#!/usr/bin/env perl\nsub transient_tool_v2 { 1 }\n1;\n")?;
        server.handle_did_change_watched_files(Some(json!({
            "changes": [{ "uri": script_uri.to_string(), "type": 2 }]
        })))?;
        assert!(
            index
                .file_symbols(script_uri.as_str())
                .iter()
                .any(|symbol| symbol.name == "transient_tool_v2"),
            "a confirmed later read must refresh the retained facts"
        );
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn file_lifecycle_events_never_index_disk_bytes_behind_open_buffer()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let create_path = directory.path().join("created-tool");
        let change_path = directory.path().join("changed-tool");
        let old_path = directory.path().join("old-tool");
        let rename_path = directory.path().join("renamed-tool");
        let create_uri =
            url::Url::from_file_path(&create_path).map_err(|_| "invalid create URI")?;
        let change_uri =
            url::Url::from_file_path(&change_path).map_err(|_| "invalid change URI")?;
        let old_uri = url::Url::from_file_path(&old_path).map_err(|_| "invalid old URI")?;
        let rename_uri =
            url::Url::from_file_path(&rename_path).map_err(|_| "invalid rename URI")?;

        std::fs::write(&create_path, "#!/usr/bin/env perl\nsub disk_create { 1 }\n1;\n")?;
        std::fs::write(&change_path, "#!/usr/bin/env perl\nsub disk_change { 1 }\n1;\n")?;
        std::fs::write(&old_path, "#!/usr/bin/env perl\nsub disk_rename { 1 }\n1;\n")?;

        let mut server = LspServer::new();
        server.index_coordinator =
            Some(std::sync::Arc::new(IndexCoordinator::with_limits_and_caps(
                IndexResourceLimits::default(),
                IndexPerformanceCaps::default(),
            )));

        // A synchronously observed didOpen is the deterministic stand-in for
        // the lifecycle race: every disk operation must re-check this same
        // authority before mutating the workspace index.
        server.test_apply_did_open(create_uri.as_str(), "sub buffer_create { 1 }\n1;\n", 1)?;
        let index = server.coordinator().ok_or("missing index coordinator")?.index();
        assert!(
            index
                .file_symbols(create_uri.as_str())
                .iter()
                .any(|symbol| symbol.name == "buffer_create"),
            "didOpen must publish buffer_create facts before a create event"
        );
        server.handle_did_create_files(Some(json!({
            "files": [{ "uri": create_uri.to_string() }]
        })))?;

        server.test_apply_did_open(change_uri.as_str(), "sub buffer_change { 1 }\n1;\n", 1)?;
        assert!(
            index
                .file_symbols(change_uri.as_str())
                .iter()
                .any(|symbol| symbol.name == "buffer_change"),
            "didOpen must publish buffer_change facts before a watcher event"
        );
        server.handle_did_change_watched_files(Some(json!({
            "changes": [{ "uri": change_uri.to_string(), "type": 2 }]
        })))?;

        index.index_initial_file(
            url::Url::parse(old_uri.as_str())?,
            "#!/usr/bin/env perl\nsub disk_rename { 1 }\n1;\n".to_string(),
        )?;
        std::fs::rename(&old_path, &rename_path)?;
        server.test_apply_did_open(rename_uri.as_str(), "sub buffer_rename { 1 }\n1;\n", 1)?;
        assert!(
            index
                .file_symbols(rename_uri.as_str())
                .iter()
                .any(|symbol| symbol.name == "buffer_rename"),
            "didOpen must publish buffer_rename facts before a rename event"
        );
        server.handle_did_rename_files(Some(json!({
            "files": [{ "oldUri": old_uri.to_string(), "newUri": rename_uri.to_string() }]
        })))?;

        for disk_symbol in ["disk_create", "disk_change", "disk_rename"] {
            assert!(
                index.find_symbols(disk_symbol).is_empty(),
                "open-buffer lifecycle must not index disk symbol {disk_symbol}"
            );
        }
        assert!(
            index.file_symbols(old_uri.as_str()).is_empty(),
            "rename must remove the old index identity"
        );
        let renamed_symbols = index.file_symbols(rename_uri.as_str());
        assert!(
            renamed_symbols.iter().any(|symbol| symbol.name == "buffer_rename"),
            "rename must preserve the new open-buffer facts"
        );
        assert!(
            renamed_symbols.iter().all(|symbol| symbol.uri == rename_uri.as_str()),
            "rename must keep every surviving fact on the new URI identity"
        );
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn failed_file_lifecycle_reads_clear_stale_closed_file_facts()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let create_path = directory.path().join("created-tool");
        let old_path = directory.path().join("old-tool");
        let new_path = directory.path().join("renamed-tool");
        let create_uri =
            url::Url::from_file_path(&create_path).map_err(|_| "invalid create URI")?;
        let old_uri = url::Url::from_file_path(&old_path).map_err(|_| "invalid old URI")?;
        let new_uri = url::Url::from_file_path(&new_path).map_err(|_| "invalid new URI")?;

        let mut server = LspServer::new();
        server.index_coordinator =
            Some(std::sync::Arc::new(IndexCoordinator::with_limits_and_caps(
                IndexResourceLimits::default(),
                IndexPerformanceCaps::default(),
            )));
        let index = server.coordinator().ok_or("missing index coordinator")?.index();

        index.index_initial_file(
            url::Url::parse(create_uri.as_str())?,
            "sub stale_create { 1 }\n1;\n".to_string(),
        )?;
        std::fs::write(&create_path, "not Perl source\n")?;
        server.handle_did_create_files(Some(json!({
            "files": [{ "uri": create_uri.to_string() }]
        })))?;
        assert!(
            index.find_symbols("stale_create").is_empty(),
            "failed create classification must clear stale closed-file facts"
        );

        index.index_initial_file(
            url::Url::parse(old_uri.as_str())?,
            "sub stale_old { 1 }\n1;\n".to_string(),
        )?;
        index.index_initial_file(
            url::Url::parse(new_uri.as_str())?,
            "sub stale_new { 1 }\n1;\n".to_string(),
        )?;
        server.handle_did_rename_files(Some(json!({
            "files": [{ "oldUri": old_uri.to_string(), "newUri": new_uri.to_string() }]
        })))?;
        assert!(
            index.find_symbols("stale_old").is_empty(),
            "rename must remove the old file identity"
        );
        assert!(
            index.find_symbols("stale_new").is_empty(),
            "failed rename read must clear stale destination facts"
        );
        Ok(())
    }

    /// #8262 counterexample: the case-sensitive name-index prefix search returns
    /// only `foobar2` for query "foo", but a non-empty candidate set must never
    /// suppress the canonical case-insensitive matcher that also admits `FooBar`.
    #[cfg(feature = "workspace")]
    #[test]
    fn open_document_symbol_query_returns_case_insensitive_matches_despite_partial_candidates()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut server = LspServer::new();
        server.index_coordinator = None;
        server.test_apply_did_open(
            "file:///wssym8262/upper.pm",
            "package Upper;\nsub FooBar { 1 }\n1;\n",
            1,
        )?;
        server.test_apply_did_open(
            "file:///wssym8262/lower.pm",
            "package Lower;\nsub foobar2 { 1 }\n1;\n",
            1,
        )?;

        assert_eq!(
            server.symbol_index.lock().search_prefix("foo"),
            vec!["foobar2".to_string()],
            "precondition: the case-sensitive name index must be partial for this fixture"
        );

        let result = server
            .test_handle_workspace_symbols(Some(json!({"query": "foo"})))
            .map_err(|e| format!("workspace/symbol failed: {e:?}"))?;
        let symbols = result.ok_or("workspace/symbol returned no payload")?;
        let names: Vec<&str> = symbols
            .as_array()
            .ok_or("workspace/symbol must return an array")?
            .iter()
            .filter_map(|symbol| symbol.get("name").and_then(Value::as_str))
            .collect();

        assert_eq!(
            names,
            vec!["FooBar", "foobar2"],
            "canonical case-insensitive matching must surface both symbols in stable rank order"
        );
        Ok(())
    }

    /// #8262 matrix through the production open-document path: mixed case,
    /// camelCase/snake_case/acronyms, package-qualified names, one-char vs
    /// loose-query threshold, empty/whitespace queries, duplicate names across
    /// documents, and multiple occurrences of one name. Every row must match
    /// what the unrestricted canonical matcher produces.
    #[cfg(feature = "workspace")]
    #[test]
    fn open_document_symbol_query_matrix_is_completeness_neutral()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut server = LspServer::new();
        server.index_coordinator = None;
        server.test_apply_did_open(
            "file:///wssym8262/matrix_a.pm",
            "package MatrixA;\nsub FooBar { 1 }\nsub run { 2 }\nsub getLogger { 3 }\n1;\n",
            1,
        )?;
        server.test_apply_did_open(
            "file:///wssym8262/matrix_b.pm",
            "package MatrixB;\nsub foobar2 { 1 }\nsub run { 2 }\nsub parseHTML { 3 }\n1;\n",
            1,
        )?;
        server.test_apply_did_open(
            "file:///wssym8262/matrix_c.pm",
            "package MatrixC::Inner;\nsub run { 1 }\npackage MatrixC::Other;\nsub run { 2 }\n1;\n",
            1,
        )?;

        let names_for = |query: &str| -> Result<Vec<String>, Box<dyn std::error::Error>> {
            let result = server
                .test_handle_workspace_symbols(Some(json!({ "query": query })))
                .map_err(|e| format!("workspace/symbol failed: {e:?}"))?;
            let payload = result.ok_or("workspace/symbol returned no payload")?;
            let array = payload.as_array().ok_or("workspace/symbol must return an array")?;
            Ok(array
                .iter()
                .filter_map(|symbol| symbol.get("name").and_then(Value::as_str))
                .map(str::to_string)
                .collect())
        };

        assert_eq!(names_for("foo")?, vec!["FooBar".to_string(), "foobar2".to_string()]);
        assert_eq!(names_for("FooBar")?.first(), Some(&"FooBar".to_string()));
        assert!(names_for("gL")?.contains(&"getLogger".to_string()));
        assert!(names_for("html")?.contains(&"parseHTML".to_string()));
        assert_eq!(names_for("MatrixC")?.len(), 2, "package-qualified names match");

        assert_eq!(
            names_for("f")?,
            vec!["FooBar".to_string(), "foobar2".to_string()],
            "one-char queries stay on exact/prefix tier"
        );

        let all = names_for("")?;
        let whitespace = names_for("   ")?;
        assert_eq!(all.len(), 12, "empty query returns every open-document symbol");
        assert_eq!(whitespace.len(), all.len(), "whitespace queries trim to empty");

        assert_eq!(
            names_for("run")?.iter().filter(|name| name.as_str() == "run").count(),
            4,
            "duplicate names keep every occurrence across and within documents"
        );
        Ok(())
    }

    /// #8262: caps apply after the canonical full search, so truncation never
    /// depends on candidate acceleration.
    #[cfg(feature = "workspace")]
    #[test]
    fn open_document_symbol_cap_truncates_after_canonical_search()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut server = LspServer::new();
        server.index_coordinator = None;
        let mut source = String::from("package CapDemo;\n");
        for i in 0..250 {
            source.push_str(&format!("sub cap_symbol_{i:03} {{ {i} }}\n"));
        }
        source.push_str("1;\n");
        server.test_apply_did_open("file:///wssym8262/cap.pm", &source, 1)?;

        let result = server
            .test_handle_workspace_symbols(Some(json!({ "query": "cap_symbol" })))
            .map_err(|e| format!("workspace/symbol failed: {e:?}"))?;
        let payload = result.ok_or("workspace/symbol returned no payload")?;
        let array = payload.as_array().ok_or("workspace/symbol must return an array")?;

        assert_eq!(array.len(), crate::state::workspace_symbol_cap().min(250));
        Ok(())
    }

    #[derive(Clone, Default)]
    struct OutputCapture {
        buffer: Arc<Mutex<Vec<u8>>>,
    }

    impl OutputCapture {
        fn messages(&self) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
            let bytes = self.buffer.lock().clone();
            let mut framer = ContentLengthFramer::new();
            framer.push(&bytes);
            let mut messages = Vec::new();
            while let Some(body) = framer.try_next()? {
                messages.push(serde_json::from_slice::<Value>(&body)?);
            }
            Ok(messages)
        }

        /// Return the end of the observed frames so a subsequent wait cannot reuse one.
        fn wait_for_diagnostics(
            &self,
            start: usize,
            uri: &str,
            version: i32,
            phase: &str,
        ) -> Result<usize, Box<dyn std::error::Error>> {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let messages = self.messages()?;
                let publications = messages.iter().skip(start).filter(|message| {
                    message.get("method").and_then(Value::as_str)
                        == Some("textDocument/publishDiagnostics")
                });
                let observed: Vec<_> = publications
                    .map(|message| {
                        (
                            message.pointer("/params/uri").and_then(Value::as_str),
                            message.pointer("/params/version").and_then(Value::as_i64),
                        )
                    })
                    .collect();
                if observed.contains(&(Some(uri), Some(i64::from(version)))) {
                    return Ok(messages.len());
                }
                if std::time::Instant::now() >= deadline {
                    return Err(format!(
                        "{phase} did not publish diagnostics for {uri} at version {version}. Observed {observed:?}"
                    ).into());
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    impl Write for OutputCapture {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.buffer.lock().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn server_with_output_capture() -> (LspServer, OutputCapture) {
        let output = OutputCapture::default();
        let server = LspServer::with_output(Arc::new(Mutex::new(
            Box::new(output.clone()) as Box<dyn Write + Send>
        )));
        (server, output)
    }

    #[test]
    fn null_invalidation_preserves_two_roots_until_scoped_pull_and_refreshes_fallback_consumers()
    -> Result<(), Box<dyn std::error::Error>> {
        let verify =
            |condition: bool, message: &'static str| -> Result<(), Box<dyn std::error::Error>> {
                if condition { Ok(()) } else { Err(message.into()) }
            };
        let (server, output) = server_with_output_capture();
        let temp = tempfile::tempdir()?;
        let a_path = temp.path().join("a");
        let b_path = temp.path().join("b");
        let outside_path = temp.path().join("outside");
        std::fs::create_dir_all(&a_path)?;
        std::fs::create_dir_all(&b_path)?;
        std::fs::create_dir_all(&outside_path)?;
        std::fs::create_dir_all(a_path.join("new-lib"))?;
        std::fs::write(
            a_path.join("new-lib").join("FolderScopedOnlyA.pm"),
            "package FolderScopedOnlyA;\n1;\n",
        )?;
        let a_uri =
            url::Url::from_directory_path(&a_path).map_err(|_| "invalid A URI")?.to_string();
        let b_uri =
            url::Url::from_directory_path(&b_path).map_err(|_| "invalid B URI")?.to_string();
        let a_doc = url::Url::from_file_path(a_path.join("main.pl"))
            .map_err(|_| "invalid A document URI")?
            .to_string();
        let b_doc = url::Url::from_file_path(b_path.join("main.pl"))
            .map_err(|_| "invalid B document URI")?
            .to_string();
        let outside_doc = url::Url::from_file_path(outside_path.join("main.pl"))
            .map_err(|_| "invalid outside document URI")?
            .to_string();
        let is_doc = |message: &Value, uri: &str| {
            message.pointer("/params/uri").and_then(Value::as_str).is_some_and(|actual| {
                actual == uri
                    || (cfg!(windows)
                        && actual.get(..8) == Some("file:///")
                        && uri.get(..8) == Some("file:///")
                        && actual.get(9..10) == Some(":")
                        && uri.get(9..10) == Some(":")
                        && actual
                            .get(8..9)
                            .zip(uri.get(8..9))
                            .is_some_and(|(left, right)| left.eq_ignore_ascii_case(right))
                        && actual.get(9..) == uri.get(9..))
            })
        };
        {
            let mut folders = server.workspace_folders.lock();
            for (uri, path, include_path) in
                [(a_uri.clone(), a_path.clone(), "lib-a"), (b_uri.clone(), b_path, "lib-b")]
            {
                let mut folder = super::WorkspaceFolderState::new(uri).with_path(path);
                folder.effective_workspace_config.include_paths = vec![include_path.to_string()];
                folders.push(folder);
            }
        }
        server.test_apply_did_open(&a_doc, "use FolderScopedOnlyA;\n", 1)?;
        server.test_apply_did_open(&b_doc, "use FolderScopedOnlyA;\n", 1)?;
        server.test_apply_did_open(&outside_doc, "use FolderScopedOnlyA;\n", 1)?;
        server.publish_diagnostics(&a_doc);
        server.publish_diagnostics(&b_doc);
        server.publish_diagnostics(&outside_doc);
        server.client_capabilities.lock().workspace_configuration_support = true;
        server.initialized.store(true, Ordering::Release);

        // Diagnostics compute off-lock. Observe all initial missing-module
        // publications and a short quiet interval before measuring the pull.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut last_len = 0;
        let mut stable_since = std::time::Instant::now();
        loop {
            let observed = output.messages()?;
            if observed.len() != last_len {
                last_len = observed.len();
                stable_since = std::time::Instant::now();
            }
            let all_missing = [&a_doc, &b_doc, &outside_doc].iter().all(|doc| {
                observed.iter().any(|message| {
                    message.get("method").and_then(Value::as_str)
                        == Some("textDocument/publishDiagnostics")
                        && is_doc(message, doc)
                        && message
                            .pointer("/params/diagnostics")
                            .and_then(Value::as_array)
                            .is_some_and(|diagnostics| {
                                diagnostics.iter().any(|diagnostic| {
                                    diagnostic.get("code") == Some(&json!("PL701"))
                                })
                            })
                })
            });
            if all_missing && stable_since.elapsed() >= std::time::Duration::from_millis(50) {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err(
                    format!("initial PL701 diagnostics did not settle: {observed:?}").into()
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let before_invalidation = server.workspace_identity_generation.load(Ordering::SeqCst);
        server.test_handle_did_change_configuration(Some(json!({ "settings": null })));
        verify(
            server.workspace_identity_generation.load(Ordering::SeqCst) == before_invalidation,
            "null invalidation must not reject unchanged in-flight diagnostics",
        )?;
        verify(
            server.config_for_doc(&a_doc).ok_or("A config missing")?.include_paths
                == vec!["lib-a".to_string()],
            "null invalidation must preserve A's include paths",
        )?;
        verify(
            server.config_for_doc(&b_doc).ok_or("B config missing")?.include_paths
                == vec!["lib-b".to_string()],
            "null invalidation must preserve B's include paths",
        )?;
        // The outbound writer runs on another thread. A synchronous snapshot
        // after didChangeConfiguration can precede its queued request under
        // parallel test load, even though the request was accepted.
        let request_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let (invalidated, request) = loop {
            let observed = output.messages()?;
            if let Some(request) = observed.iter().rev().find(|message| {
                message.get("method").and_then(Value::as_str) == Some("workspace/configuration")
            }) {
                break (observed.clone(), request.clone());
            }
            if std::time::Instant::now() >= request_deadline {
                return Err(format!("scoped configuration request missing: {observed:?}").into());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let id = request.get("id").ok_or("configuration request id missing")?;
        verify(
            request.pointer("/params/items/1/scopeUri") == Some(&json!(a_uri)),
            "A's scoped pull item is missing",
        )?;
        verify(
            request.pointer("/params/items/2/scopeUri") == Some(&json!(b_uri)),
            "B's scoped pull item is missing",
        )?;

        // #18774's identical-content law suppresses an outbound frame whose
        // diagnostics array is byte-identical to the last committed one. The
        // scoped-pull refresh republishes all three documents, but only A's
        // squiggles actually change -- B and the folderless document keep the
        // same PL701, so their refresh frames are suppressed. This test's
        // claim is about the wire -- "refreshes fallback consumers" with their
        // diagnostic policy -- so detach the committed ledger and let the
        // refresh reach the client.
        server.test_clear_committed_push_diagnostics();
        server.handle_client_response(Some(json!({
            "id": id,
            "result": [
                {},
                { "workspace": { "includePaths": ["new-lib"] } },
                { "workspace": { "includePaths": ["lib-b"] } }
            ]
        })));
        verify(
            server.config_for_doc(&a_doc).ok_or("A config missing")?.include_paths
                == vec!["new-lib".to_string()],
            "A's scoped pull did not update its include paths",
        )?;
        verify(
            server.config_for_doc(&b_doc).ok_or("B config missing")?.include_paths
                == vec!["lib-b".to_string()],
            "A's scoped pull changed B's include paths",
        )?;
        verify(
            server.workspace_identity_generation.load(Ordering::SeqCst) > before_invalidation,
            "changed scoped include paths must invalidate diagnostic identity",
        )?;
        for doc in [&b_doc, &outside_doc] {
            verify(
                server.include_paths_for_doc(doc).contains(&a_path.join("new-lib")),
                "other folders and folderless documents must see A's fallback include path",
            )?;
        }
        let refresh_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let refreshed = loop {
            let observed = output.messages()?;
            if [&a_doc, &b_doc, &outside_doc].iter().all(|doc| {
                observed.iter().skip(invalidated.len()).any(|message| {
                    message.get("method").and_then(Value::as_str)
                        == Some("textDocument/publishDiagnostics")
                        && is_doc(message, doc)
                })
            }) {
                break observed;
            }
            if std::time::Instant::now() >= refresh_deadline {
                return Err(
                    format!("changed A diagnostics were not published: {observed:?}").into()
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let new_diagnostics: Vec<&Value> = refreshed
            .iter()
            .skip(invalidated.len())
            .filter(|message| {
                message.get("method").and_then(Value::as_str)
                    == Some("textDocument/publishDiagnostics")
            })
            .collect();
        verify(
            new_diagnostics.iter().filter(|message| is_doc(message, &a_doc)).all(|message| {
                message.pointer("/params/diagnostics").and_then(Value::as_array).is_some_and(
                    |diagnostics| {
                        diagnostics
                            .iter()
                            .all(|diagnostic| diagnostic.get("code") != Some(&json!("PL701")))
                    },
                )
            }),
            "A's new include path must resolve its own module",
        )?;
        // Push diagnostics use a narrower per-document @INC than the shared
        // include_paths_for_doc fallback; republishing B and a folderless
        // document does not make their missing-module warnings disappear.
        for doc in [&b_doc, &outside_doc] {
            verify(
                new_diagnostics.iter().filter(|message| is_doc(message, doc)).any(|message| {
                    message.pointer("/params/diagnostics").and_then(Value::as_array).is_some_and(
                        |diagnostics| {
                            diagnostics
                                .iter()
                                .any(|diagnostic| diagnostic.get("code") == Some(&json!("PL701")))
                        },
                    )
                }),
                "fallback consumer must be republished with its diagnostic policy",
            )?;
        }

        // One VS Code event can change Critic and includePaths together. The
        // session-only push must not rebuild either folder before its pull.
        server.test_handle_did_change_configuration(Some(json!({
            "settings": { "perl": { "critic": { "severity": 4 } } }
        })));
        verify(
            server.config_for_doc(&a_doc).ok_or("A config missing")?.include_paths
                == vec!["new-lib".to_string()],
            "Critic-only push rebuilt A's include paths",
        )?;
        verify(
            server.config_for_doc(&b_doc).ok_or("B config missing")?.include_paths
                == vec!["lib-b".to_string()],
            "Critic-only push rebuilt B's include paths",
        )?;
        Ok(())
    }

    #[test]
    fn pull_diagnostics_refresh_after_each_accepted_include_path_change()
    -> Result<(), Box<dyn std::error::Error>> {
        let (server, output) = server_with_output_capture();
        let temp = tempfile::tempdir()?;
        let uri = url::Url::from_directory_path(temp.path())
            .map_err(|_| "invalid workspace URI")?
            .to_string();
        server
            .workspace_folders
            .lock()
            .push(super::WorkspaceFolderState::new(uri).with_path(temp.path().to_path_buf()));
        {
            let mut capabilities = server.client_capabilities.lock();
            capabilities.workspace_configuration_support = true;
            capabilities.diagnostic_refresh_support = true;
        }
        server.client_supports_pull_diags.store(true, Ordering::Release);
        server.initialized.store(true, Ordering::Release);

        for include_path in ["first-lib", "second-lib"] {
            server.request_workspace_configuration_for_folders();
            let request_id = server
                .pending_workspace_configuration_requests
                .lock()
                .keys()
                .next()
                .copied()
                .ok_or("scoped request missing")?;
            server.handle_client_response(Some(json!({
                "id": request_id.as_i32(),
                "result": [{}, { "workspace": { "includePaths": [include_path] } }]
            })));
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let observed = output.messages()?;
            let refresh_count = observed
                .iter()
                .filter(|message| {
                    message.get("method").and_then(Value::as_str)
                        == Some("workspace/diagnostic/refresh")
                })
                .count();
            if refresh_count == 2 {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err(format!(
                    "expected one pull diagnostic refresh per accepted change, saw {refresh_count}: {observed:?}"
                ).into());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Ok(())
    }

    #[test]
    fn test_module_name_appears_exact_match() {
        assert!(module_name_appears_in_text("use MyBase;", "MyBase"));
    }

    #[test]
    fn invalid_client_enum_setting_is_shown_once_and_keeps_current_value()
    -> Result<(), Box<dyn std::error::Error>> {
        let (server, output) = server_with_output_capture();

        server.test_handle_did_change_configuration(Some(json!({
            "settings": {
                "perl": {
                    "critic": { "engine": "nativ" }
                }
            }
        })));
        server.test_handle_did_change_configuration(Some(json!({
            "settings": {
                "perl": {
                    "critic": { "engine": "nativ" }
                }
            }
        })));
        server.test_handle_did_change_configuration(Some(json!({
            "settings": {
                "perl": {
                    "critic": { "engine": " Nativ " },
                    "formatting": { "engine": "bad_mode" }
                }
            }
        })));
        server.test_handle_did_change_configuration(Some(json!({
            "settings": {
                "perl": {
                    "formatting": { "engine": "bad-mode" }
                }
            }
        })));

        let current_engine = server.config.lock().critic_engine;
        drop(server);

        let messages = output.messages()?;
        let warnings: Vec<&Value> = messages
            .iter()
            .filter(|message| {
                message.get("method").and_then(Value::as_str) == Some("window/showMessage")
            })
            .collect();
        let warning = warnings.first().ok_or("expected an invalid-setting warning")?;
        assert_eq!(
            warnings.len(),
            2,
            "semantically repeated values must be deduplicated: {warnings:?}"
        );
        assert_eq!(warning.pointer("/params/type").and_then(Value::as_i64), Some(2));
        let text = warning
            .pointer("/params/message")
            .and_then(Value::as_str)
            .ok_or("expected warning message text")?;
        assert!(text.contains("critic.engine"), "critic warning must name its setting: {text}");
        assert!(text.contains("nativ"), "critic warning must preserve the supplied value: {text}");
        assert!(text.contains("native"), "critic warning must list the accepted value: {text}");
        let formatter_warning = warnings
            .iter()
            .find(|message| {
                message
                    .pointer("/params/message")
                    .and_then(Value::as_str)
                    .is_some_and(|message| message.contains("formatting.engine"))
            })
            .ok_or("expected a formatter warning")?;
        let formatter_text = formatter_warning
            .pointer("/params/message")
            .and_then(Value::as_str)
            .ok_or("expected formatter warning message text")?;
        assert!(
            formatter_text.contains("bad_mode"),
            "formatter warning must preserve the supplied value: {formatter_text}"
        );
        assert!(
            formatter_text.contains("Valid values"),
            "formatter warning must list the accepted values: {formatter_text}"
        );
        assert_eq!(current_engine, perl_lsp_rs_core::config::CriticEngine::Native);
        Ok(())
    }

    #[test]
    fn rejected_include_path_entry_is_shown_once_and_keeps_valid_sibling()
    -> Result<(), Box<dyn std::error::Error>> {
        let (server, output) = server_with_output_capture();
        let absolute = if cfg!(windows) { "C:\\Windows" } else { "/etc" };

        // The #17164 live repro: an absolute entry alongside a valid
        // workspace-relative sibling, delivered twice on the same channel.
        // Validation behavior is unchanged (absolute dropped, sibling kept);
        // only visibility is added: one editor-visible warning, deduped.
        let payload = json!({
            "settings": {
                "perl": { "workspace": { "includePaths": [absolute, "lib"] } }
            }
        });
        server.test_handle_did_change_configuration(Some(payload.clone()));
        server.test_handle_did_change_configuration(Some(payload));

        let include_paths = server.workspace_config.lock().include_paths.clone();
        drop(server);

        let messages = output.messages()?;
        let warnings: Vec<&Value> = messages
            .iter()
            .filter(|message| {
                message.get("method").and_then(Value::as_str) == Some("window/showMessage")
            })
            .collect();
        assert_eq!(
            warnings.len(),
            1,
            "the rejected entry must surface exactly once per session: {warnings:?}"
        );
        let warning = warnings[0];
        assert_eq!(warning.pointer("/params/type").and_then(Value::as_i64), Some(2));
        let text = warning
            .pointer("/params/message")
            .and_then(Value::as_str)
            .ok_or("expected warning message text")?;
        assert!(text.contains(absolute), "warning must name the rejected entry: {text}");
        assert!(
            !text.contains("externalIncludePaths"),
            "warning must not advise the inert `externalIncludePaths` setting (#17164): {text}"
        );
        assert!(
            text.contains("workspace-relative"),
            "warning must name the supported form: {text}"
        );
        assert!(
            include_paths.iter().any(|path| path == "lib"),
            "the workspace-relative sibling must still be accepted: {include_paths:?}"
        );
        assert!(
            !include_paths.iter().any(|path| path == absolute),
            "the absolute entry must stay rejected: {include_paths:?}"
        );
        Ok(())
    }

    #[test]
    fn rejected_include_path_in_configuration_response_warns_once_across_pulls()
    -> Result<(), Box<dyn std::error::Error>> {
        let (server, output) = server_with_output_capture();
        let absolute = if cfg!(windows) { "C:\\Windows" } else { "/etc" };
        let temp = tempfile::tempdir()?;
        let uri = url::Url::from_directory_path(temp.path())
            .map_err(|_| "failed to create folder URI")?
            .to_string();
        server
            .workspace_folders
            .lock()
            .push(super::WorkspaceFolderState::new(uri).with_path(temp.path().to_path_buf()));
        {
            let mut capabilities = server.client_capabilities.lock();
            capabilities.workspace_configuration_support = true;
        }
        server.initialized.store(true, Ordering::Release);

        // The same rejected entry arriving through two scoped
        // `workspace/configuration` pulls must surface once (#17164).
        for _ in 0..2 {
            server.request_workspace_configuration_for_folders();
            let request_id = server
                .pending_workspace_configuration_requests
                .lock()
                .keys()
                .next()
                .copied()
                .ok_or("scoped request missing")?;
            server.handle_client_response(Some(json!({
                "id": request_id.as_i32(),
                "result": [{}, { "workspace": { "includePaths": [absolute, "lib"] } }]
            })));
        }

        drop(server);
        let messages = output.messages()?;
        let warnings: Vec<&Value> = messages
            .iter()
            .filter(|message| {
                message.get("method").and_then(Value::as_str) == Some("window/showMessage")
            })
            .collect();
        assert_eq!(
            warnings.len(),
            1,
            "one rejected entry across two configuration pulls must warn once: {warnings:?}"
        );
        Ok(())
    }

    #[test]
    fn configuration_change_invalidates_identity_before_and_after_application() {
        let server = LspServer::new();
        let before = server.workspace_identity_generation.load(Ordering::SeqCst);

        server.test_handle_did_change_configuration(Some(json!({
            "settings": {
                "perl": {
                    "workspace": {
                        "resolutionTimeout": 123
                    }
                }
            }
        })));

        let after = server.workspace_identity_generation.load(Ordering::SeqCst);
        assert!(
            after >= before + 2,
            "configuration changes must invalidate both before and after application: \
             before={before}, after={after}"
        );
    }

    #[test]
    fn pulled_resolver_toggle_invalidates_identity_without_include_path_change()
    -> Result<(), Box<dyn std::error::Error>> {
        // #17444: a pulled `useSystemInc` flip with identical include paths
        // must invalidate workspace identity so diagnostics refresh; the
        // include-paths-only gate left published diagnostics stale.
        let temp = tempfile::tempdir()?;
        let doc = url::Url::from_file_path(temp.path().join("main.pl"))
            .map_err(|_| "invalid document URI")?;
        check_pulled_resolver_toggle(temp.path(), doc.as_str(), &perl_uri::uri_key(doc.as_str()))
    }

    fn check_pulled_resolver_toggle(
        folder: &std::path::Path,
        doc: &str,
        refresh_uri: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (server, output) = server_with_output_capture();
        let uri = url::Url::from_directory_path(folder)
            .map_err(|_| "failed to create folder URI")?
            .to_string();
        server
            .workspace_folders
            .lock()
            .push(super::WorkspaceFolderState::new(uri).with_path(folder.to_path_buf()));
        server.client_capabilities.lock().workspace_configuration_support = true;
        server.initialized.store(true, Ordering::Release);
        let version = 1;
        server.test_apply_did_open(doc, "use FolderScopedOnlyA;\n", version)?;
        // didOpen publishes the client URI. A configuration refresh walks
        // the document keys, which lowercase a Windows drive letter. Require
        // a new frame after the baseline even when both spellings coincide.
        let initial_end = output.wait_for_diagnostics(0, doc, version, "didOpen")?;

        let pull = |payload: serde_json::Value| -> Result<(), Box<dyn std::error::Error>> {
            server.request_workspace_configuration_for_folders();
            let request_id = server
                .pending_workspace_configuration_requests
                .lock()
                .keys()
                .next()
                .copied()
                .ok_or("scoped request missing")?;
            server.handle_client_response(Some(json!({
                "id": request_id.as_i32(),
                "result": [{}, payload]
            })));
            Ok(())
        };

        let before = server.workspace_identity_generation.load(Ordering::SeqCst);
        // Detach the committed push ledger so the flip's republish reaches the
        // wire even when its payload is identical to what the client already has
        // (identical-content suppression, #18774). Without this, a correct
        // refresh is indistinguishable from no refresh at all.
        server.test_clear_committed_push_diagnostics();
        pull(json!({ "workspace": { "useSystemInc": true } }))?;
        let after_flip = server.workspace_identity_generation.load(Ordering::SeqCst);
        assert!(
            after_flip > before,
            "pulled useSystemInc flip must invalidate identity: before={before}, after={after_flip}"
        );
        // The flip must also republish diagnostics for open documents on
        // the push path; identity invalidation alone would leave stale
        // PL701 publications on screen.
        output.wait_for_diagnostics(
            initial_end,
            refresh_uri,
            version,
            "pulled useSystemInc flip",
        )?;
        let refreshed = server
            .test_last_committed_push_diagnostic(refresh_uri)
            .ok_or("refresh missing from the diagnostic ledger")?;

        // Control: re-pulling the identical payload changes nothing, so no
        // further invalidation may fire.
        pull(json!({ "workspace": { "useSystemInc": true } }))?;
        let after_repeat = server.workspace_identity_generation.load(Ordering::SeqCst);
        assert_eq!(
            after_repeat, after_flip,
            "unchanged pulled settings must not invalidate identity"
        );
        assert_eq!(
            server.test_last_committed_push_diagnostic(refresh_uri),
            Some(refreshed),
            "unchanged settings must not commit another diagnostic refresh"
        );
        Ok(())
    }

    #[test]
    fn did_change_configuration_ignores_removed_test_runner_authority() {
        let server = LspServer::new();

        server.test_handle_did_change_configuration(Some(json!({
            "settings": {
                "perl": {
                    "testRunner": {
                        "enabled": false,
                        "command": "CANARY-EXECUTABLE",
                        "args": ["CANARY-ARG"],
                        "cwd": "CANARY-CWD",
                        "env": {"CANARY": "CANARY-VALUE"},
                        "timeout": 0
                    },
                    "telemetry": {"enabled": true}
                }
            }
        })));

        assert!(server.config.lock().telemetry_enabled);
        let serialized = serde_json::to_value(&*server.config.lock()).expect("serialize config");
        assert!(serialized.get("testRunner").is_none());
        assert!(serialized.to_string().find("CANARY").is_none());
    }

    #[test]
    fn invalid_client_enum_warning_keeps_json_types_distinct()
    -> Result<(), Box<dyn std::error::Error>> {
        let (server, output) = server_with_output_capture();

        for engine in [json!("false"), json!(false)] {
            server.test_handle_did_change_configuration(Some(json!({
                "settings": { "perl": { "critic": { "engine": engine } } }
            })));
        }

        drop(server);
        let warnings: Vec<Value> = output
            .messages()?
            .into_iter()
            .filter(|message| {
                message.get("method").and_then(Value::as_str) == Some("window/showMessage")
                    && message
                        .pointer("/params/message")
                        .and_then(Value::as_str)
                        .is_some_and(|text| text.contains("critic.engine"))
            })
            .collect();

        assert_eq!(warnings.len(), 2, "string and boolean values need distinct warning keys");
        Ok(())
    }

    #[test]
    fn test_module_name_appears_as_suffix_rejected() {
        // "Base" must NOT match inside "Database" (false-positive guard)
        assert!(!module_name_appears_in_text("use Database;", "Base"));
    }

    #[test]
    fn test_module_name_appears_as_prefix_rejected() {
        // "Foo" must NOT match inside "FooBar"
        assert!(!module_name_appears_in_text("FooBar->method()", "Foo"));
    }

    #[test]
    fn test_module_name_appears_with_colon_boundary() {
        // "Bar" must NOT match when followed by "::" (it is a namespace prefix, not a standalone name)
        assert!(!module_name_appears_in_text("Foo::Bar::Baz", "Bar"));
    }

    #[test]
    fn test_module_name_appears_qualified_name() {
        // "Foo::Bar" should match as a whole module path
        assert!(module_name_appears_in_text("use Foo::Bar;", "Foo::Bar"));
    }

    #[test]
    fn test_module_name_appears_in_string_literal() {
        // Module name inside a single-quoted string counts as a reference
        assert!(module_name_appears_in_text("use parent 'MyBase';", "MyBase"));
    }

    #[test]
    fn test_module_name_empty_returns_false() {
        assert!(!module_name_appears_in_text("anything", ""));
    }

    #[test]
    fn test_module_name_unicode_letter_before_rejected() {
        // Unicode letters still extend identifiers; do not match inside "ÅBase".
        assert!(!module_name_appears_in_text("use ÅBase;", "Base"));
    }

    #[test]
    fn test_module_name_unicode_letter_after_rejected() {
        // Unicode letters still extend identifiers; do not match inside "BaseΔ".
        assert!(!module_name_appears_in_text("use BaseΔ;", "Base"));
    }

    #[test]
    fn did_change_workspace_folders_clears_pending_workspace_configuration_requests()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::new();
        let generation_before =
            server.workspace_topology_generation.load(std::sync::atomic::Ordering::SeqCst);
        let request_id =
            crate::runtime::types::ServerRequestId::new(7).ok_or("valid request id")?;
        server.pending_workspace_configuration_requests.lock().insert(
            request_id,
            crate::runtime::PendingWorkspaceConfigurationRequest {
                folder_uris: vec!["file:///tmp/folder-a".to_string()],
                includes_global_item: true,
                created_at: std::time::Instant::now(),
            },
        );

        let result = server.handle_did_change_workspace_folders(Some(json!({
            "event": {
                "added": [
                    { "uri": "file:///tmp/folder-b", "name": "folder-b" }
                ],
                "removed": []
            }
        })));

        assert!(result.is_ok());
        assert!(server.pending_workspace_configuration_requests.lock().is_empty());
        assert_eq!(
            server.workspace_topology_generation.load(std::sync::atomic::Ordering::SeqCst),
            generation_before + 1,
            "added workspace folders must invalidate in-flight subjects"
        );
        assert!(
            server.workspace_topology_stable.load(std::sync::atomic::Ordering::SeqCst),
            "a completed folder/configuration transition publishes stable authority"
        );
        Ok(())
    }

    #[test]
    fn added_folder_repulls_scoped_configuration_and_ignores_old_response()
    -> Result<(), Box<dyn std::error::Error>> {
        let (server, output) = server_with_output_capture();
        let temp = tempfile::tempdir()?;
        let a_path = temp.path().join("a");
        let b_path = temp.path().join("b");
        std::fs::create_dir_all(&a_path)?;
        std::fs::create_dir_all(&b_path)?;
        let a_uri =
            url::Url::from_directory_path(&a_path).map_err(|_| "invalid A URI")?.to_string();
        let b_uri =
            url::Url::from_directory_path(&b_path).map_err(|_| "invalid B URI")?.to_string();
        server
            .workspace_folders
            .lock()
            .push(super::WorkspaceFolderState::new(a_uri.clone()).with_path(a_path));
        server.client_capabilities.lock().workspace_configuration_support = true;
        server.initialized.store(true, Ordering::Release);
        let wait_for_pulls = |count: usize| -> Result<Vec<Value>, Box<dyn std::error::Error>> {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let observed = output.messages()?;
                let pulls = observed
                    .iter()
                    .filter(|message| {
                        message.get("method").and_then(Value::as_str)
                            == Some("workspace/configuration")
                    })
                    .count();
                if pulls >= count {
                    return Ok(observed);
                }
                if std::time::Instant::now() >= deadline {
                    return Err(format!("expected {count} scoped pulls, saw {observed:?}").into());
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        server.request_workspace_configuration_for_folders();
        let first = wait_for_pulls(1)?;
        let old_id = first
            .iter()
            .find(|message| {
                message.get("method").and_then(Value::as_str) == Some("workspace/configuration")
            })
            .and_then(|message| message.get("id"))
            .ok_or("initial scoped request missing")?
            .clone();

        server.handle_did_change_workspace_folders(Some(json!({
            "event": { "added": [{ "uri": b_uri, "name": "b" }], "removed": [] }
        })))?;
        let after = wait_for_pulls(2)?;
        let new_request = after
            .iter()
            .rev()
            .find(|message| {
                message.get("method").and_then(Value::as_str) == Some("workspace/configuration")
            })
            .ok_or("topology change did not repull scoped configuration")?;
        let new_id = new_request.get("id").ok_or("new scoped request id missing")?;
        if new_id == &old_id
            || new_request.pointer("/params/items/1/scopeUri") != Some(&json!(a_uri))
            || new_request.pointer("/params/items/2/scopeUri") != Some(&json!(b_uri))
        {
            return Err(
                format!("new scoped request did not cover both roots: {new_request}").into()
            );
        }

        server.handle_client_response(Some(json!({
            "id": old_id,
            "result": [{}, { "workspace": { "includePaths": ["stale-a"] } }]
        })));
        if server
            .config_for_doc(&a_uri)
            .ok_or("A config missing")?
            .include_paths
            .contains(&"stale-a".to_string())
        {
            return Err("stale pre-transition response changed A".into());
        }
        server.handle_client_response(Some(json!({
            "id": new_id,
            "result": [
                {},
                {},
                { "workspace": { "includePaths": ["new-b"] } }
            ]
        })));
        if server.config_for_doc(&b_uri).ok_or("B config missing")?.include_paths
            != vec!["new-b".to_string()]
        {
            return Err("new folder did not receive its scoped include paths".into());
        }
        Ok(())
    }

    #[test]
    fn workspace_folder_configuration_failure_stays_unstable_until_recovery()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        std::fs::write(temp.path().join(".perl-lsp.toml"), "[perl\n")?;
        let uri = url::Url::from_file_path(temp.path()).map_err(|_| "temp path URI")?.to_string();
        let server = LspServer::new();

        server.handle_did_change_workspace_folders(Some(json!({
            "event": { "added": [{ "uri": uri, "name": "broken" }], "removed": [] }
        })))?;
        assert!(!server.workspace_topology_stable.load(std::sync::atomic::Ordering::SeqCst));

        std::fs::write(temp.path().join(".perl-lsp.toml"), "[perl]\n")?;
        server.handle_did_change_workspace_folders(Some(json!({
            "event": { "added": [], "removed": [{ "uri": uri }] }
        })))?;
        let uri = url::Url::from_file_path(temp.path()).map_err(|_| "temp path URI")?.to_string();
        server.handle_did_change_workspace_folders(Some(json!({
            "event": { "added": [{ "uri": uri, "name": "recovered" }], "removed": [] }
        })))?;
        assert!(server.workspace_topology_stable.load(std::sync::atomic::Ordering::SeqCst));
        Ok(())
    }

    #[test]
    fn workspace_folder_change_blocks_pull_reuse_until_config_is_published() -> anyhow::Result<()> {
        let old_dir = tempfile::tempdir()?;
        let new_dir = tempfile::tempdir()?;
        let old_root = url::Url::from_directory_path(old_dir.path())
            .map_err(|_| anyhow::anyhow!("invalid old workspace root"))?
            .to_string();
        let new_root = url::Url::from_directory_path(new_dir.path())
            .map_err(|_| anyhow::anyhow!("invalid new workspace root"))?
            .to_string();
        let document_path = old_dir.path().join("main.pl");
        let document_uri = url::Url::from_file_path(&document_path)
            .map_err(|_| anyhow::anyhow!("invalid document URI"))?
            .to_string();

        let server = Arc::new(LspServer::new());
        // Diagnostics only ever run inside an initialized session, so give the
        // fixture the coordinate authority initialize would have published
        // (same premise as the diagnostics fixtures). Publishing directly
        // rather than calling handle_initialize keeps the workspace-folder and
        // project-config premises of this test untouched.
        server.publish_position_encoding_session_context();
        server.workspace_folders.lock().push(
            super::WorkspaceFolderState::new(old_root.clone())
                .with_path(old_dir.path().to_path_buf()),
        );
        server.test_handle_did_open(Some(json!({
            "textDocument": {
                "uri": document_uri,
                "languageId": "perl",
                "version": 1,
                "text": "my $value = 1;\n"
            }
        })))?;

        let initial = server
            .test_handle_document_diagnostic(Some(json!({
                "textDocument": { "uri": document_uri }
            })))?
            .ok_or_else(|| anyhow::anyhow!("initial pull diagnostic returned no report"))?;
        anyhow::ensure!(initial["kind"] == "full", "initial pull must be a full report: {initial}");
        let previous_result_id = initial["resultId"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("initial pull must provide a reusable result id"))?
            .to_owned();

        // Observe a real diagnostic snapshot triggered by transition recovery.
        // Stable membership must never be paired with the old aggregate identity.
        let old_workspace_generation = server.workspace_identity_generation.load(Ordering::SeqCst);
        let old_topology = server.workspace_topology_generation.load(Ordering::SeqCst);
        let exposed_old_identity = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = Arc::clone(&exposed_old_identity);
        let stable = Arc::clone(&server.workspace_topology_stable);
        let topology = Arc::clone(&server.workspace_topology_generation);
        let identity = Arc::clone(&server.workspace_identity_generation);
        let publication_lock = Arc::clone(&server.workspace_identity_lock);
        *server.diagnostic_after_snapshot_hook.lock() = Some(Box::new(move || {
            let _publication = publication_lock.lock();
            if stable.load(Ordering::SeqCst)
                && topology.load(Ordering::SeqCst) != old_topology
                && identity.load(Ordering::SeqCst) == old_workspace_generation
            {
                observed.store(true, Ordering::SeqCst);
            }
        }));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        server.test_gate_workspace_topology_transition(started_tx, release_rx);
        let notification_server = Arc::clone(&server);
        let notification = std::thread::spawn(move || {
            notification_server.handle_did_change_workspace_folders(Some(json!({
                "event": {
                    "added": [{ "uri": new_root, "name": "new" }],
                    "removed": []
                }
            })))
        });
        started_rx.recv_timeout(std::time::Duration::from_secs(5))?;

        let during_result = server
            .test_handle_document_diagnostic(Some(json!({
                "textDocument": { "uri": document_uri },
                "previousResultId": previous_result_id
            })))
            .map_err(|error| anyhow::anyhow!("transition pull diagnostic failed: {error}"))
            .and_then(|report| {
                report
                    .ok_or_else(|| anyhow::anyhow!("transition pull diagnostic returned no report"))
            });

        release_tx.send(())?;
        notification
            .join()
            .map_err(|_| anyhow::anyhow!("workspace notification thread panicked"))??;
        anyhow::ensure!(
            !exposed_old_identity.load(Ordering::SeqCst),
            "recovery diagnostics observed stable topology before aggregate identity advanced"
        );
        let during = during_result?;
        anyhow::ensure!(
            during["kind"] == "full" && during.get("resultId").is_none(),
            "unstable transition must return an uncached full report: {during}"
        );
        anyhow::ensure!(
            server.workspace_topology_stable.load(std::sync::atomic::Ordering::SeqCst),
            "successful config publication must restore stable authority"
        );

        let fresh = server
            .test_handle_document_diagnostic(Some(json!({
                "textDocument": { "uri": document_uri }
            })))?
            .ok_or_else(|| anyhow::anyhow!("post-transition pull diagnostic returned no report"))?;
        anyhow::ensure!(
            fresh["kind"] == "full" && fresh["resultId"].as_str().is_some(),
            "stable transition must produce a reusable full report: {fresh}"
        );
        Ok(())
    }

    #[test]
    fn workspace_folder_notifications_serialize_while_config_is_loading() -> anyhow::Result<()> {
        let server = Arc::new(LspServer::new());
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        server.test_gate_workspace_topology_transition(started_tx, release_rx);

        let first_server = Arc::clone(&server);
        let first = std::thread::spawn(move || {
            first_server.handle_did_change_workspace_folders(Some(json!({
                "event": {
                    "added": [{ "uri": "file:///serialized-first", "name": "first" }],
                    "removed": []
                }
            })))
        });
        started_rx.recv_timeout(std::time::Duration::from_secs(5))?;

        let (second_attempt_tx, second_attempt_rx) = std::sync::mpsc::channel();
        let (second_done_tx, second_done_rx) = std::sync::mpsc::channel();
        let second_server = Arc::clone(&server);
        let second = std::thread::spawn(move || {
            let _ = second_attempt_tx.send(());
            let result = second_server.handle_did_change_workspace_folders(Some(json!({
                "event": {
                    "added": [{ "uri": "file:///serialized-second", "name": "second" }],
                    "removed": []
                }
            })));
            let _ = second_done_tx.send(());
            result
        });
        second_attempt_rx.recv_timeout(std::time::Duration::from_secs(5))?;
        anyhow::ensure!(
            second_done_rx.recv_timeout(std::time::Duration::from_millis(100)).is_err(),
            "a second folder writer completed while the first still held the transition gate"
        );

        release_tx.send(())?;
        first.join().map_err(|_| anyhow::anyhow!("first workspace notification panicked"))??;
        second.join().map_err(|_| anyhow::anyhow!("second workspace notification panicked"))??;

        let folders = server.workspace_folders.lock();
        anyhow::ensure!(
            folders.iter().any(|folder| folder.uri == "file:///serialized-first")
                && folders.iter().any(|folder| folder.uri == "file:///serialized-second"),
            "serialized writers must preserve both workspace memberships"
        );
        anyhow::ensure!(
            server.workspace_topology_stable.load(std::sync::atomic::Ordering::SeqCst),
            "the final serialized transition must publish stable authority"
        );
        Ok(())
    }

    #[test]
    fn did_change_workspace_folders_empty_event_is_noop() -> Result<(), Box<dyn std::error::Error>>
    {
        let server = LspServer::new();
        let request_id =
            crate::runtime::types::ServerRequestId::new(8).ok_or("valid request id")?;
        server.pending_workspace_configuration_requests.lock().insert(
            request_id,
            crate::runtime::PendingWorkspaceConfigurationRequest {
                folder_uris: vec!["file:///tmp/folder-a".to_string()],
                includes_global_item: true,
                created_at: std::time::Instant::now(),
            },
        );
        let before_invocations = server.workspace_indexing_invocation_count();

        let result = server.handle_did_change_workspace_folders(Some(json!({
            "event": {
                "added": [],
                "removed": []
            }
        })));

        assert!(result.is_ok());
        assert_eq!(server.pending_workspace_configuration_requests.lock().len(), 1);
        assert_eq!(server.workspace_indexing_invocation_count(), before_invocations);
        Ok(())
    }

    /// #17332 (pull remainder): a watched DELETED event must ask a
    /// pull-diagnostics client to re-pull, because the push republish is a
    /// no-op for that client and its open consumers keep stale findings.
    #[cfg(feature = "workspace")]
    #[test]
    fn watched_delete_requests_pull_diagnostic_refresh() -> Result<(), Box<dyn std::error::Error>> {
        let (server, output) = server_with_output_capture();
        let dir = tempfile::tempdir()?;
        let consumer_path = dir.path().join("consumer.pm");
        let consumer_uri =
            url::Url::from_file_path(&consumer_path).map_err(|_| "invalid file path")?.to_string();
        let deleted_uri = url::Url::from_file_path(dir.path().join("gone.pm"))
            .map_err(|_| "invalid file path")?
            .to_string();
        server.client_capabilities.lock().diagnostic_refresh_support = true;
        server.client_supports_pull_diags.store(true, Ordering::Release);
        server.initialized.store(true, Ordering::Release);

        server.did_open(json!({
            "textDocument": {
                "uri": consumer_uri,
                "languageId": "perl",
                "version": 1,
                "text": "package Consumer;\nuse Gone;\n1;\n"
            }
        }))?;
        server.handle_did_change_watched_files(Some(json!({
            "changes": [{ "uri": deleted_uri, "type": 3 }]
        })))?;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let refresh_count = output
                .messages()?
                .iter()
                .filter(|message| {
                    message.get("method").and_then(Value::as_str)
                        == Some("workspace/diagnostic/refresh")
                })
                .count();
            if refresh_count == 1 {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(format!(
                    "expected one pull diagnostic refresh after a watched delete, saw {refresh_count}"
                )
                .into());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn watched_delete_resolves_raw_uri_spelling_under_open_buffer_authority()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::new();
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("delete_variant.pm");
        let source = "package Delete::Variant;\nsub gone { 1 }\n1;\n";
        std::fs::write(&path, source)?;
        let normalized_uri = url::Url::from_file_path(&path).map_err(|_| "invalid file path")?;
        let normalized_uri = normalized_uri.to_string();
        let file_path_part = normalized_uri.strip_prefix("file:///").ok_or("expected file URI")?;
        let raw_uri = format!("file://localhost/{file_path_part}");

        assert_ne!(raw_uri, normalized_uri);
        assert_eq!(server.normalize_uri_key(&raw_uri), server.normalize_uri_key(&normalized_uri));

        server.did_open(json!({
            "textDocument": {
                "uri": normalized_uri,
                "languageId": "perl",
                "version": 1,
                "text": source
            }
        }))?;
        let in_flight_token = server.new_parse_token(&normalized_uri);
        server.stream_sessions().start_session(crate::runtime::stream_session::SessionKey {
            uri: normalized_uri.clone(),
            document_version: 1,
            line: 0,
            character: 0,
        });
        if let Some(coordinator) = server.coordinator() {
            coordinator
                .index()
                .index_file(url::Url::parse(&normalized_uri)?, source.to_string())?;
            assert!(!coordinator.index().file_symbols(&normalized_uri).is_empty());
            assert!(coordinator.index().document_store().get(&normalized_uri).is_some());
        }

        // The delete arrives under a non-canonical URI spelling while the
        // document is open: backing-file authority is dropped for every key
        // spelling, but the open buffer and its session survive (#8041).
        server.handle_did_change_watched_files(Some(json!({
            "changes": [
                { "uri": raw_uri, "type": 3 }
            ]
        })))?;

        assert!(
            !in_flight_token.load(std::sync::atomic::Ordering::Relaxed),
            "the open document's parse token must survive the external delete"
        );
        let after_delete = server.memory_state_snapshot();
        assert_eq!(after_delete.documents, 1, "open buffer survives the watched delete");
        assert!(after_delete.open_text_bytes > 0);
        assert_eq!(after_delete.parse_cancel_flags, 1);
        assert_eq!(after_delete.stream_sessions, 1);
        if let Some(coordinator) = server.coordinator() {
            assert!(coordinator.index().file_symbols(&normalized_uri).is_empty());
            assert!(coordinator.index().file_symbols(&raw_uri).is_empty());
            assert!(coordinator.index().document_store().get(&normalized_uri).is_none());
            assert!(coordinator.index().document_store().get(&raw_uri).is_none());
        }
        assert_eq!(
            server.take_backing_file_transition(&raw_uri),
            Some(BackingFileTransition::Deleted),
            "the transition resolves regardless of the spelling it arrived under"
        );

        // didClose completes the handoff: with the backing file gone the
        // remaining subject state clears for both spellings.
        server.handle_did_close(Some(json!({
            "textDocument": { "uri": raw_uri }
        })))?;

        assert!(in_flight_token.load(std::sync::atomic::Ordering::Relaxed));
        let after_close = server.memory_state_snapshot();
        assert_eq!(after_close.documents, 0);
        assert_eq!(after_close.open_text_bytes, 0);
        assert_eq!(after_close.parse_cancel_flags, 0);
        assert_eq!(after_close.stream_sessions, 0);

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn bulk_file_watcher_churn_drains_pressure_and_delete_state()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::runtime::file_watcher_debounce::FileWatcherDebouncer;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let server = LspServer::with_io(Box::new(std::io::empty()), Box::new(Vec::<u8>::new()));
        let delivered = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let delivered_for_worker = Arc::clone(&delivered);
        server.install_file_watcher_debouncer(FileWatcherDebouncer::with_interval(
            Duration::from_millis(150),
            move |uris| {
                delivered_for_worker.lock().extend(uris);
            },
        ));

        let dir = tempfile::tempdir()?;
        let mut uris = Vec::new();
        for i in 0..20 {
            let path = dir.path().join(format!("BulkWatcher{i}.pm"));
            let source = format!("package BulkWatcher{i};\nsub value {{ {i} }}\n1;\n");
            std::fs::write(&path, &source)?;
            let uri = url::Url::from_file_path(&path).map_err(|_| "invalid file path")?;
            let uri = uri.to_string();

            server.did_open(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": source
                }
            }))?;
            server.new_parse_token(&uri);
            server.stream_sessions().start_session(crate::runtime::stream_session::SessionKey {
                uri: uri.clone(),
                document_version: 1,
                line: i,
                character: 0,
            });
            if let Some(coordinator) = server.coordinator() {
                coordinator.index().index_file(url::Url::parse(&uri)?, source)?;
                assert!(
                    !coordinator.index().file_symbols(&uri).is_empty(),
                    "workspace index should contain {uri} before delete"
                );
            }
            uris.push(uri);
        }

        let changes = uris.iter().map(|uri| json!({ "uri": uri, "type": 2 })).collect::<Vec<_>>();
        server.handle_did_change_watched_files(Some(json!({ "changes": changes })))?;

        let mut max_pending = 0usize;
        let pressure_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < pressure_deadline {
            let pending = server.runtime_pressure_snapshot().file_watcher_pending_uris;
            max_pending = max_pending.max(pending);
            if pending == uris.len() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            max_pending > 1,
            "bulk watched-file changes should raise file watcher pressure, max pending {max_pending}"
        );

        let drain_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < drain_deadline {
            if server.runtime_pressure_snapshot().file_watcher_pending_uris == 0
                && delivered.lock().len() == uris.len()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(server.runtime_pressure_snapshot().file_watcher_pending_uris, 0);

        let delivered_uris = delivered.lock().clone();
        assert_eq!(delivered_uris.len(), uris.len());
        server.handle_watched_file_batch(delivered_uris);

        for uri in &uris {
            if let Some(path) = perl_uri::uri_to_fs_path(uri) {
                std::fs::remove_file(path)?;
            }
        }
        let deletes = uris.iter().map(|uri| json!({ "uri": uri, "type": 3 })).collect::<Vec<_>>();
        server.handle_did_change_watched_files(Some(json!({ "changes": deletes })))?;

        for _ in 0..100 {
            let pressure = server.runtime_pressure_snapshot();
            if pressure.pending_index_tasks == 0 && pressure.file_watcher_pending_uris == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let memory = server.memory_state_snapshot();
        // Open-buffer authority (#8041): the watched deletes drop each open
        // document's backing-file facts but must not evict the buffers, so
        // every per-document session survives until didClose/didSave.
        assert_eq!(memory.documents, uris.len());
        assert!(memory.open_text_bytes > 0);
        assert_eq!(memory.parse_cancel_flags, uris.len());
        assert_eq!(memory.stream_sessions, uris.len());
        assert_eq!(memory.pending_index_tasks, 0);
        assert_eq!(server.runtime_pressure_snapshot().file_watcher_pending_uris, 0);

        if let Some(coordinator) = server.coordinator() {
            for uri in &uris {
                assert!(
                    coordinator.index().file_symbols(uri).is_empty(),
                    "stale disk-backed symbols for {uri} must be gone after delete"
                );
                assert!(coordinator.index().document_store().get(uri).is_none());
            }
        }

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn workspace_folder_removal_evicts_open_docs_under_root()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::new();
        let dir = tempfile::tempdir()?;
        let removed_root = dir.path().join("removed");
        let kept_root = dir.path().join("kept");
        std::fs::create_dir_all(&removed_root)?;
        std::fs::create_dir_all(&kept_root)?;

        let removed_path = removed_root.join("inside.pm");
        let kept_path = kept_root.join("outside.pm");
        let removed_source = "package Removed::Inside;\nsub inside { 1 }\n1;\n";
        let kept_source = "package Kept::Outside;\nsub outside { 1 }\n1;\n";
        std::fs::write(&removed_path, removed_source)?;
        std::fs::write(&kept_path, kept_source)?;

        let removed_folder_uri =
            url::Url::from_directory_path(&removed_root).map_err(|_| "invalid removed root")?;
        let kept_folder_uri =
            url::Url::from_directory_path(&kept_root).map_err(|_| "invalid kept root")?;
        let removed_uri = url::Url::from_file_path(&removed_path)
            .map_err(|_| "invalid removed path")?
            .to_string();
        let kept_uri =
            url::Url::from_file_path(&kept_path).map_err(|_| "invalid kept path")?.to_string();

        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(
                removed_folder_uri.to_string(),
            ),
        );
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(
                kept_folder_uri.to_string(),
            ),
        );

        server.did_open(json!({
            "textDocument": {
                "uri": removed_uri,
                "languageId": "perl",
                "version": 1,
                "text": removed_source
            }
        }))?;
        server.did_open(json!({
            "textDocument": {
                "uri": kept_uri,
                "languageId": "perl",
                "version": 1,
                "text": kept_source
            }
        }))?;
        let removed_token = server.new_parse_token(&removed_uri);
        let kept_token = server.new_parse_token(&kept_uri);
        server.stream_sessions().start_session(crate::runtime::stream_session::SessionKey {
            uri: removed_uri.clone(),
            document_version: 1,
            line: 0,
            character: 0,
        });
        server.stream_sessions().start_session(crate::runtime::stream_session::SessionKey {
            uri: kept_uri.clone(),
            document_version: 1,
            line: 0,
            character: 0,
        });

        server.handle_did_change_workspace_folders(Some(json!({
            "event": {
                "added": [],
                "removed": [
                    { "uri": removed_folder_uri.to_string(), "name": "removed" }
                ]
            }
        })))?;

        assert!(removed_token.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!kept_token.load(std::sync::atomic::Ordering::Relaxed));
        {
            let documents = server.documents.lock();
            assert!(!documents.contains_key(&server.normalize_uri_key(&removed_uri)));
            assert!(documents.contains_key(&server.normalize_uri_key(&kept_uri)));
        }
        assert!(!server.parse_cancel_flags.lock().contains_key(&removed_uri));
        assert!(server.parse_cancel_flags.lock().contains_key(&kept_uri));
        assert_eq!(server.stream_sessions().len(), 1);
        assert!(
            server
                .workspace_folders
                .lock()
                .iter()
                .all(|folder| { folder.uri != removed_folder_uri.to_string() })
        );

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn workspace_removal_releases_topology_before_document_eviction()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::{Arc, Barrier, mpsc};

        let server = Arc::new(LspServer::new());
        let folder_uri = "file:///removed".to_string();
        server
            .workspace_folders
            .lock()
            .push(crate::runtime::workspace_folder::WorkspaceFolderState::new(folder_uri.clone()));
        let removed = std::collections::HashSet::from([folder_uri.clone()]);
        let ready = Arc::new(Barrier::new(2));
        let (phase_a_tx, phase_a_rx) = mpsc::channel();
        let worker_server = Arc::clone(&server);
        let worker_ready = Arc::clone(&ready);
        let worker = std::thread::spawn(move || {
            worker_ready.wait();
            worker_server.apply_workspace_folder_removal(&removed);
            phase_a_tx.send(()).expect("phase-A signal");
            worker_server.evict_workspace_folder_state(&folder_uri);
        });

        // Hold `documents` across the topology phase.  The worker must still
        // complete phase A and release `workspace_folders`; otherwise this
        // assertion would observe the lock inversion directly.
        let documents_guard = server.documents.lock();
        ready.wait();
        let phase_a = phase_a_rx.recv_timeout(std::time::Duration::from_secs(2));
        let topology_released = server.workspace_folders.try_lock().is_some();
        drop(documents_guard);
        worker.join().map_err(|_| "workspace eviction worker panicked")?;
        phase_a.map_err(|error| format!("phase-A completion timed out: {error}"))?;
        assert!(
            topology_released,
            "workspace topology guard must be released before document eviction"
        );
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn read_text_file_with_encoding_decodes_utf16le_bom() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("utf16le.pm");
        let text = "my $x = \"π\";";
        let mut bytes = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        std::fs::File::create(&path)?.write_all(&bytes)?;

        let read = read_text_file_with_encoding(&path)?;
        assert_eq!(read, text);
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn real_indexing_thread_emits_populated_readiness_receipt()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let source_path = dir.path().join("readiness.pm");
        std::fs::write(&source_path, "package Readiness;\nsub ready { 1 }\n1;\n")?;
        let folder_uri = url::Url::from_directory_path(dir.path())
            .map_err(|_| "invalid workspace folder path")?
            .to_string();

        let mut server = LspServer::new();
        server.index_coordinator =
            Some(std::sync::Arc::new(IndexCoordinator::with_limits_and_caps(
                IndexResourceLimits::default(),
                IndexPerformanceCaps { initial_scan_budget_ms: 30_000, ..Default::default() },
            )));
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(folder_uri)
                .with_path(dir.path().to_path_buf()),
        );
        let (receipt_tx, receipt_rx) = std::sync::mpsc::channel();
        let _receipt_observer_guard =
            crate::runtime::readiness::set_workspace_readiness_receipt_observer(receipt_tx);
        server
            .readiness_receipt_observer_id
            .store(_receipt_observer_guard.id(), std::sync::atomic::Ordering::Relaxed);

        server.start_workspace_indexing();
        // The channel is the observable completion barrier; the timeout only
        // prevents a broken indexing thread from hanging the test forever.
        let receipt = receipt_rx.recv_timeout(std::time::Duration::from_secs(30))?;

        assert_eq!(receipt["workspace_start_us"], 0);
        let _whole_workspace_ready_us =
            receipt["whole_workspace_ready_us"].as_u64().ok_or("missing ready milestone")?;
        let peak_queued_work =
            receipt["peak_queued_work"].as_u64().ok_or("missing queued-work receipt")?;
        assert_eq!(peak_queued_work, 1);
        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        assert_eq!(coordinator.index().file_count(), 1);
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn an_indexing_thread_that_cannot_start_leaves_the_index_degraded() {
        let (server, output) = server_with_output_capture();
        let coordinator = IndexCoordinator::new();
        let transition_lock = Mutex::new(());
        let error = std::io::Error::from(std::io::ErrorKind::WouldBlock);
        let report = |in_progress: bool| {
            super::report_indexing_start_failure(
                &error,
                &coordinator,
                &std::sync::atomic::AtomicBool::new(in_progress),
                &transition_lock,
                &server.outbound,
            );
        };

        // A queued rescan that already runs owns the state.
        report(true);
        assert!(matches!(coordinator.state(), IndexState::Building { .. }));

        report(false);
        assert!(matches!(
            coordinator.state(),
            IndexState::Degraded { reason: DegradationReason::IoError { .. }, .. }
        ));
        // Dropping the server joins its writer, so the notification is flushed.
        drop(server);
        let written = String::from_utf8_lossy(&output.buffer.lock()).into_owned();
        assert_eq!(written.matches("perl-lsp/index-ready").count(), 1, "{written}");
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn cancelled_indexing_is_degraded_and_cleans_up_progress_registration()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        for index in 0..128 {
            std::fs::write(
                dir.path().join(format!("cancel-{index}.pm")),
                format!("package Cancel{index};\nsub symbol_{index} {{ 1 }}\n1;\n"),
            )?;
        }
        let folder_uri = url::Url::from_directory_path(dir.path())
            .map_err(|_| "invalid workspace folder path")?
            .to_string();

        let (mut server, output) = server_with_output_capture();
        server.client_capabilities.lock().work_done_progress_support = true;
        server.index_coordinator =
            Some(std::sync::Arc::new(IndexCoordinator::with_limits_and_caps(
                IndexResourceLimits::default(),
                IndexPerformanceCaps { initial_scan_budget_ms: 30_000, ..Default::default() },
            )));
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(folder_uri)
                .with_path(dir.path().to_path_buf()),
        );

        let (receipt_tx, receipt_rx) = std::sync::mpsc::channel();
        let _receipt_observer_guard =
            crate::runtime::readiness::set_workspace_readiness_receipt_observer(receipt_tx);
        server
            .readiness_receipt_observer_id
            .store(_receipt_observer_guard.id(), std::sync::atomic::Ordering::Relaxed);
        let client_request_id = JsonRpcId::Integer(1);
        GLOBAL_CANCELLATION_REGISTRY.remove_request(&client_request_id);
        GLOBAL_CANCELLATION_REGISTRY.register_token(PerlLspCancellationToken::new(
            client_request_id.clone(),
            "client-request".to_string(),
        ))?;
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        server.test_gate_workspace_indexing_start(started_tx, release_rx);

        server.start_workspace_indexing();
        started_rx.recv_timeout(SCAN_GATE_WAIT)?;
        server.handle_progress_cancel(Some(json!({
            "token": "workspace-index"
        })));
        release_tx.send(())?;

        let receipt = receipt_rx.recv_timeout(std::time::Duration::from_secs(30))?;
        if receipt["whole_workspace_ready_us"].is_number() {
            return Err("cancelled indexing reported whole-workspace readiness".into());
        }
        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        if !matches!(
            coordinator.state(),
            IndexState::Degraded { reason: DegradationReason::Cancelled, .. }
        ) {
            return Err("cancelled indexing did not leave the coordinator degraded".into());
        }
        if server.progress_tokens.lock().contains(WORKSPACE_INDEX_PROGRESS_TOKEN)
            || server.progress_token_to_request.lock().contains_key(WORKSPACE_INDEX_PROGRESS_TOKEN)
        {
            return Err("cancelled indexing left progress registration behind".into());
        }
        let client_request_preserved =
            GLOBAL_CANCELLATION_REGISTRY.get_token(&client_request_id).is_some();
        GLOBAL_CANCELLATION_REGISTRY.remove_request(&client_request_id);
        if !client_request_preserved {
            return Err("workspace indexing overwrote a client cancellation registration".into());
        }
        drop(server);
        let messages = output.messages()?;
        if !messages.iter().any(|message| {
            message.get("method").and_then(Value::as_str) == Some("$/progress")
                && message.pointer("/params/value/kind").and_then(Value::as_str) == Some("begin")
                && message.pointer("/params/value/cancellable").and_then(Value::as_bool)
                    == Some(true)
        }) {
            return Err("workspace indexing did not advertise cancellable progress".into());
        }
        if !messages.iter().any(|message| {
            message.get("method").and_then(Value::as_str) == Some("$/progress")
                && message.pointer("/params/value/kind").and_then(Value::as_str) == Some("end")
                && message.pointer("/params/value/message").and_then(Value::as_str)
                    == Some("Indexing cancelled")
        }) {
            return Err(
                "cancelled indexing did not end progress with a cancellation message".into()
            );
        }
        Ok(())
    }

    #[cfg(feature = "workspace")]
    fn assert_indexing_cancellation_is_session_scoped(
        other_supports_progress: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let cancelled_dir = tempfile::tempdir()?;
        let other_dir = tempfile::tempdir()?;
        const FILE_COUNT: usize = 40;
        for (directory, prefix) in
            [(cancelled_dir.path(), "CancelledSession"), (other_dir.path(), "OtherSession")]
        {
            for index in 0..FILE_COUNT {
                std::fs::write(
                    directory.join(format!("session-{index:03}.pm")),
                    format!(
                        "package {prefix}{index:03};\nsub symbol_{index:03} {{ {index} }}\n1;\n"
                    ),
                )?;
            }
        }
        let (mut cancelled_server, _cancelled_output) = server_with_output_capture();
        let (mut other_server, _other_output) = server_with_output_capture();
        let (receipt_tx, receipt_rx) = std::sync::mpsc::channel();
        let receipt_guard =
            crate::runtime::readiness::set_workspace_readiness_receipt_observer(receipt_tx);
        for (server, directory, supports_progress, budget_ms) in [
            (&mut cancelled_server, cancelled_dir.path(), true, 30_000),
            (&mut other_server, other_dir.path(), other_supports_progress, 0),
        ] {
            server.client_capabilities.lock().work_done_progress_support = supports_progress;
            server.index_coordinator =
                Some(std::sync::Arc::new(IndexCoordinator::with_limits_and_caps(
                    IndexResourceLimits::default(),
                    IndexPerformanceCaps {
                        initial_scan_budget_ms: budget_ms,
                        ..Default::default()
                    },
                )));
            let uri = url::Url::from_directory_path(directory)
                .map_err(|_| "invalid session workspace path")?
                .to_string();
            server.workspace_folders.lock().push(
                crate::runtime::workspace_folder::WorkspaceFolderState::new(uri)
                    .with_path(directory.to_path_buf()),
            );
            server
                .readiness_receipt_observer_id
                .store(receipt_guard.id(), std::sync::atomic::Ordering::Relaxed);
        }
        let (cancelled_started_tx, cancelled_started_rx) = std::sync::mpsc::channel();
        let (cancelled_release_tx, cancelled_release_rx) = std::sync::mpsc::channel();
        cancelled_server
            .test_gate_workspace_indexing_start(cancelled_started_tx, cancelled_release_rx);
        let (other_started_tx, other_started_rx) = std::sync::mpsc::channel();
        let (other_release_tx, other_release_rx) = std::sync::mpsc::channel();
        other_server.test_gate_workspace_indexing_start(other_started_tx, other_release_rx);
        let mut cancelled_scan = cancelled_server.test_observe_indexing_scan()?;
        let mut other_scan = other_server.test_observe_indexing_scan()?;
        cancelled_server.start_workspace_indexing();
        cancelled_started_rx.recv_timeout(SCAN_GATE_WAIT)?;
        other_server.start_workspace_indexing();
        other_started_rx.recv_timeout(SCAN_GATE_WAIT)?;
        let cancelled_request = cancelled_server
            .progress_token_to_request
            .lock()
            .get(WORKSPACE_INDEX_PROGRESS_TOKEN)
            .cloned()
            .ok_or("cancelled session did not register progress")?;
        let other_request = other_server
            .progress_token_to_request
            .lock()
            .get(WORKSPACE_INDEX_PROGRESS_TOKEN)
            .cloned();
        cancelled_server.handle_progress_cancel(Some(json!({"token": "workspace-index"})));
        // Keep A paused with its cancelled token live while B completes. This
        // makes the historical cross-session collision deterministic.
        other_release_tx.send(())?;
        receipt_rx.recv_timeout(std::time::Duration::from_secs(30))?;
        cancelled_release_tx.send(())?;
        receipt_rx.recv_timeout(std::time::Duration::from_secs(30))?;
        cancelled_scan.wait_for_exit(SCAN_GATE_WAIT);
        other_scan.wait_for_exit(SCAN_GATE_WAIT);
        assert_eq!(
            cancelled_scan.snapshot_at(std::time::Instant::now()).state(),
            "exited_before_first_commit_gate"
        );
        assert_eq!(
            other_scan.snapshot_at(std::time::Instant::now()).state(),
            "exited_after_first_commit_gate"
        );
        let other_coordinator = other_server.coordinator().ok_or("missing other coordinator")?;
        assert!(
            matches!(other_coordinator.state(), IndexState::Ready { .. }),
            "another session's cancellation changed readiness: {:?}",
            other_coordinator.state()
        );
        assert_eq!(other_coordinator.index().file_count(), FILE_COUNT);
        let cancelled_coordinator =
            cancelled_server.coordinator().ok_or("missing cancelled coordinator")?;
        assert!(matches!(
            cancelled_coordinator.state(),
            IndexState::Degraded { reason: DegradationReason::Cancelled, .. }
        ));
        assert!(cancelled_server.progress_token_to_request.lock().is_empty());
        assert!(other_server.progress_token_to_request.lock().is_empty());
        assert!(GLOBAL_CANCELLATION_REGISTRY.get_token(&cancelled_request).is_none());
        if let Some(other_request) = other_request {
            assert_ne!(cancelled_request, other_request);
            assert!(GLOBAL_CANCELLATION_REGISTRY.get_token(&other_request).is_none());
        }
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn indexing_cancellation_does_not_cross_progress_sessions()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_indexing_cancellation_is_session_scoped(true)
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn indexing_cancellation_does_not_cross_sessions_without_progress()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_indexing_cancellation_is_session_scoped(false)
    }

    /// #17245: a tripped initial scan budget must degrade readiness reporting,
    /// not coverage. With a zero-length budget every scan trips immediately;
    /// the scan must still index every discovered file, report ready_limited
    /// once at the trip, and finish in the Ready state with a ready=true
    /// index-ready notification.
    #[cfg(feature = "workspace")]
    #[test]
    fn budget_limited_initial_scan_reports_limited_then_completes_coverage()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        const FILE_COUNT: usize = 40;
        for index in 0..FILE_COUNT {
            std::fs::write(
                dir.path().join(format!("budget-{index:03}.pm")),
                format!("package Budget{index:03};\nsub symbol_{index:03} {{ {index} }}\n1;\n"),
            )?;
        }
        let folder_uri = url::Url::from_directory_path(dir.path())
            .map_err(|_| "invalid workspace folder path")?
            .to_string();

        let (mut server, output) = server_with_output_capture();
        server.index_coordinator =
            Some(std::sync::Arc::new(IndexCoordinator::with_limits_and_caps(
                IndexResourceLimits::default(),
                IndexPerformanceCaps { initial_scan_budget_ms: 0, ..Default::default() },
            )));
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(folder_uri)
                .with_path(dir.path().to_path_buf()),
        );

        let (receipt_tx, receipt_rx) = std::sync::mpsc::channel();
        let _receipt_observer_guard =
            crate::runtime::readiness::set_workspace_readiness_receipt_observer(receipt_tx);
        server
            .readiness_receipt_observer_id
            .store(_receipt_observer_guard.id(), std::sync::atomic::Ordering::Relaxed);

        server.start_workspace_indexing();
        // The readiness receipt is the observable completion barrier; the
        // timeout only prevents a broken indexing thread from hanging the test.
        receipt_rx.recv_timeout(std::time::Duration::from_secs(30))?;

        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        if !matches!(coordinator.state(), IndexState::Ready { .. }) {
            return Err(format!(
                "a budget-limited scan that continued to completion must end Ready, got {:?}",
                coordinator.state()
            )
            .into());
        }
        let indexed_files = coordinator.index().file_count();
        if indexed_files != FILE_COUNT {
            return Err(format!(
                "budget-limited scan covered {indexed_files} of {FILE_COUNT} files; the \
                 continuation must index every discovered file (#17245)"
            )
            .into());
        }

        drop(server);
        let messages = output.messages()?;
        let index_ready: Vec<&Value> = messages
            .iter()
            .filter(|message| {
                message.get("method").and_then(Value::as_str) == Some("perl-lsp/index-ready")
            })
            .collect();
        if !index_ready.iter().any(|message| {
            message.pointer("/params/ready").and_then(Value::as_bool) == Some(false)
                && message.pointer("/params/state").and_then(Value::as_str) == Some("ready_limited")
        }) {
            return Err(
                "budget trip did not report ready_limited at the moment the index was partial \
                 (#17245)"
                    .into(),
            );
        }
        let last_ready = index_ready.last().ok_or("no perl-lsp/index-ready notification")?;
        if last_ready.pointer("/params/ready").and_then(Value::as_bool) != Some(true)
            || last_ready.pointer("/params/state").and_then(Value::as_str) != Some("ready")
        {
            return Err(format!(
                "the final index-ready after a completed continuation must be ready=true, got \
                 {last_ready}"
            )
            .into());
        }
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn workspace_folder_change_during_indexing_triggers_rescan()
    -> Result<(), Box<dyn std::error::Error>> {
        let old_dir = tempfile::tempdir()?;
        let new_dir = tempfile::tempdir()?;
        let old_path = old_dir.path().join("Old.pm");
        let new_path = new_dir.path().join("New.pm");
        std::fs::write(&old_path, "package OldFolder;\nsub old_symbol { 1 }\n1;\n")?;
        std::fs::write(&new_path, "package NewFolder;\nsub new_symbol { 1 }\n1;\n")?;
        let old_uri = url::Url::from_directory_path(old_dir.path())
            .map_err(|_| "invalid old workspace folder path")?
            .to_string();
        let new_uri = url::Url::from_directory_path(new_dir.path())
            .map_err(|_| "invalid new workspace folder path")?
            .to_string();

        let mut server = LspServer::new();
        server.index_coordinator =
            Some(std::sync::Arc::new(IndexCoordinator::with_limits_and_caps(
                IndexResourceLimits::default(),
                IndexPerformanceCaps { initial_scan_budget_ms: 30_000, ..Default::default() },
            )));
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(old_uri.clone())
                .with_path(old_dir.path().to_path_buf()),
        );

        let (receipt_tx, receipt_rx) = std::sync::mpsc::channel();
        let receipt_observer_guard =
            crate::runtime::readiness::set_workspace_readiness_receipt_observer(receipt_tx);
        server
            .readiness_receipt_observer_id
            .store(receipt_observer_guard.id(), std::sync::atomic::Ordering::Relaxed);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        server.test_gate_workspace_indexing_start(started_tx, release_rx);

        server.start_workspace_indexing();
        started_rx.recv_timeout(SCAN_GATE_WAIT)?;

        server.handle_did_change_workspace_folders(Some(json!({
            "event": {
                "added": [{ "uri": new_uri, "name": "new" }],
                "removed": [{ "uri": old_uri, "name": "old" }]
            }
        })))?;
        release_tx.send(())?;

        let _first_receipt = receipt_rx.recv_timeout(std::time::Duration::from_secs(30))?;
        let _second_receipt = receipt_rx.recv_timeout(std::time::Duration::from_secs(30))?;
        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        if coordinator.index().find_definition("NewFolder::new_symbol").is_none() {
            return Err("pending folder change did not index the new workspace".into());
        }
        if coordinator.index().find_definition("OldFolder::old_symbol").is_some() {
            return Err("superseded scan reintroduced the removed workspace".into());
        }
        if server.workspace_indexing_invocation_count() < 3 {
            return Err("expected initial scan, pending request, and follow-up scan".into());
        }
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn indexing_slot_handoff_keeps_pending_request_visible_to_completion()
    -> Result<(), Box<dyn std::error::Error>> {
        let indexing_in_progress = std::sync::atomic::AtomicBool::new(true);
        let indexing_rescan_pending = std::sync::atomic::AtomicBool::new(false);
        let indexing_transition_lock = parking_lot::Mutex::new(());

        if super::claim_indexing_slot(
            &indexing_in_progress,
            &indexing_rescan_pending,
            &indexing_transition_lock,
        ) {
            return Err("an active scan unexpectedly accepted a second slot".into());
        }
        if !indexing_rescan_pending.load(std::sync::atomic::Ordering::Acquire) {
            return Err("the concurrent request did not remain pending".into());
        }
        if !super::release_indexing_slot(
            &indexing_in_progress,
            &indexing_rescan_pending,
            &indexing_transition_lock,
        ) {
            return Err("scan completion did not observe the pending request".into());
        }
        if indexing_rescan_pending.load(std::sync::atomic::Ordering::Acquire) {
            return Err("scan completion left the pending request set".into());
        }
        if !super::claim_indexing_slot(
            &indexing_in_progress,
            &indexing_rescan_pending,
            &indexing_transition_lock,
        ) {
            return Err("follow-up scan could not claim the released slot".into());
        }
        Ok(())
    }

    /// Shared harness: server + coordinator bound to a temp workspace folder.
    #[cfg(feature = "workspace")]
    fn gated_scan_server(dir: &tempfile::TempDir) -> Result<LspServer, Box<dyn std::error::Error>> {
        let folder_uri = url::Url::from_directory_path(dir.path())
            .map_err(|_| "invalid workspace folder path")?
            .to_string();
        let mut server = LspServer::new();
        server.index_coordinator = Some(Arc::new(IndexCoordinator::with_limits_and_caps(
            IndexResourceLimits::default(),
            IndexPerformanceCaps { initial_scan_budget_ms: 30_000, ..Default::default() },
        )));
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(folder_uri)
                .with_path(dir.path().to_path_buf()),
        );
        Ok(server)
    }

    /// Shared harness variant: the workspace folder carries an explicit
    /// effective workspace config (extra discovery extensions, ...).
    #[cfg(feature = "workspace")]
    fn configured_scan_server(
        dir: &tempfile::TempDir,
        config: crate::state::WorkspaceConfig,
    ) -> Result<LspServer, Box<dyn std::error::Error>> {
        let folder_uri = url::Url::from_directory_path(dir.path())
            .map_err(|_| "invalid workspace folder path")?
            .to_string();
        let mut server = LspServer::new();
        server.index_coordinator = Some(Arc::new(IndexCoordinator::with_limits_and_caps(
            IndexResourceLimits::default(),
            IndexPerformanceCaps { initial_scan_budget_ms: 30_000, ..Default::default() },
        )));
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(folder_uri)
                .with_path(dir.path().to_path_buf())
                .with_effective_workspace_config(config),
        );
        Ok(server)
    }

    /// Budget for waiting on the background workspace-indexing scan to reach
    /// one of its test gates, or to exit.
    ///
    /// This has to outlast the harness's own lease, and it deliberately
    /// matches it. `readiness::INDEXING_START_GATE_WAIT_MS` parks a scan for
    /// 30s waiting to be released, and `wait_for_indexing_completion` below
    /// already waits 30s for that same scan to finish. A shorter test-side
    /// wait is not a stricter measurement of anything — it is a structural
    /// race with the harness. When the whole `perl-lsp-rs` lib suite runs in
    /// parallel, thousands of tests contend for the scheduler, the spawned
    /// scan thread can be started well after the test has begun waiting, and
    /// the test then reports `RecvTimeoutError::Timeout` at 5s with
    /// `admitted: true, started: true, commit_gate_reached: false`. That
    /// failure reads like a product defect and is not one: the invariant the
    /// test exists to prove was simply never exercised.
    ///
    /// These are scheduling budgets, not assertions. What the test asserts
    /// about the scan's behavior is unchanged.
    #[cfg(feature = "workspace")]
    const SCAN_GATE_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

    /// #16695: a test that waits less than the gate's own release lease can
    /// time out while its scan is still legitimately parked at the gate, and
    /// the resulting `RecvTimeoutError` reports a defect that was never
    /// measured. This pins the relationship so a future edit to either side
    /// cannot silently reintroduce that race.
    #[cfg(feature = "workspace")]
    #[test]
    fn scan_gate_test_budget_outlasts_the_harness_gate_lease() {
        let lease = std::time::Duration::from_millis(
            crate::runtime::readiness::INDEXING_START_GATE_WAIT_MS,
        );
        assert!(
            SCAN_GATE_WAIT >= lease,
            "test wait budget {SCAN_GATE_WAIT:?} is shorter than the gate's own release lease \
             {lease:?}, so a scan parked at the gate can outlive the test that is waiting for it"
        );
    }

    /// Shared harness: block until the background scan releases the indexing
    /// slot.
    #[cfg(feature = "workspace")]
    fn wait_for_indexing_completion(server: &LspServer) -> Result<(), Box<dyn std::error::Error>> {
        let deadline = std::time::Instant::now() + SCAN_GATE_WAIT;
        while server.indexing_in_progress.load(std::sync::atomic::Ordering::Acquire) {
            if std::time::Instant::now() >= deadline {
                return Err("indexing thread did not finish before timeout".into());
            }
            std::thread::yield_now();
        }
        Ok(())
    }

    /// #14074 review regression: a discovered path replaced by a writer-less
    /// FIFO before the scan's read must not block the read. The commit gate
    /// parks the scan before the (lexically later) swapped file is read, so
    /// the swap lands inside the discovery-to-read window; unfixed code
    /// blocks in `std::fs::read` forever holding the indexing slot, fails
    /// the completion deadline, and blocks every future scan.
    #[cfg(all(feature = "workspace", unix))]
    #[test]
    fn startup_scan_does_not_wedge_when_discovered_file_becomes_fifo()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let gate_path = dir.path().join("aaa_gate.pl");
        let swapped_path = dir.path().join("zzz_swapped.pm");
        std::fs::write(&gate_path, "package Gate;\nsub gate_holder { 1 }\n1;\n")?;
        std::fs::write(&swapped_path, "package Swapped;\nsub swapped_symbol { 1 }\n1;\n")?;
        let server = gated_scan_server(&dir)?;

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        server.test_gate_indexing_commit(started_tx, release_rx);
        server.start_workspace_indexing();
        // The scan is now paused at the first file's commit seam, before
        // `zzz_swapped.pm` is read.
        started_rx.recv_timeout(SCAN_GATE_WAIT)?;
        std::fs::remove_file(&swapped_path)?;
        let fifo = std::process::Command::new("mkfifo")
            .arg(&swapped_path)
            .status()
            .map_err(|err| std::io::Error::other(format!("failed to spawn mkfifo: {err}")))?;
        if !fifo.success() {
            return Err("mkfifo could not create the FIFO fixture".into());
        }
        release_tx.send(())?;
        wait_for_indexing_completion(&server)?;

        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        if coordinator.index().find_definition("Gate::gate_holder").is_none() {
            return Err("scan lost the control file's symbols".into());
        }
        if coordinator.index().find_definition("Swapped::swapped_symbol").is_some() {
            return Err("a FIFO-replaced path's bytes were indexed as Perl".into());
        }
        Ok(())
    }

    /// #13308 regression: an extensionless path that discovery classified as
    /// Perl must be reclassified from the bytes actually read at the final
    /// indexing seam. The first (lexically) file's commit fires the commit
    /// gate, the test rewrites the not-yet-read second file to non-Perl
    /// content, and the scan must skip it instead of indexing it as Perl.
    #[cfg(feature = "workspace")]
    #[test]
    fn startup_scan_reclassifies_swapped_content_at_final_seam()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let gate_path = dir.path().join("aaa_gate.pl");
        let swapped_path = dir.path().join("zzz_swapped_script");
        std::fs::write(&gate_path, "package Gate;\nsub gate_holder { 1 }\n1;\n")?;
        std::fs::write(
            &swapped_path,
            "#!/usr/bin/env perl\npackage Swapped;\nsub swapped_symbol { 1 }\n1;\n",
        )?;
        let server = gated_scan_server(&dir)?;

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        server.test_gate_indexing_commit(started_tx, release_rx);
        server.start_workspace_indexing();
        // The scan is now paused holding `indexing_transition_lock` at the
        // first file's commit seam, before `zzz_swapped_script` is read.
        started_rx.recv_timeout(SCAN_GATE_WAIT)?;
        // The replacement keeps the symbol text but loses the Perl shebang:
        // unfixed code indexes it (shell content as Perl), fixed code must
        // reject it at the seam, so the assertion discriminates both ways.
        std::fs::write(
            &swapped_path,
            "#!/bin/sh\npackage Swapped;\nsub swapped_symbol { 1 }\n1;\n",
        )?;
        release_tx.send(())?;
        wait_for_indexing_completion(&server)?;

        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        if coordinator.index().find_definition("Gate::gate_holder").is_none() {
            return Err("startup scan lost the control file's symbols".into());
        }
        if coordinator.index().find_definition("Swapped::swapped_symbol").is_some() {
            return Err("startup scan indexed non-Perl content swapped in after discovery".into());
        }
        Ok(())
    }

    /// #13308 companion control: without the swap, extensionless shebang
    /// scripts are still indexed by the startup scan, proving the seam
    /// reclassification does not over-reject.
    #[cfg(feature = "workspace")]
    #[test]
    fn startup_scan_still_indexes_extensionless_perl_scripts()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let plain_path = dir.path().join("Plain.pl");
        let script_path = dir.path().join("deploy_hook");
        std::fs::write(&plain_path, "package Plain;\nsub plain_symbol { 1 }\n1;\n")?;
        std::fs::write(
            &script_path,
            "#!/usr/bin/env perl\npackage Hook;\nsub hook_symbol { 1 }\n1;\n",
        )?;
        let server = gated_scan_server(&dir)?;
        server.start_workspace_indexing();
        wait_for_indexing_completion(&server)?;

        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        if coordinator.index().find_definition("Plain::plain_symbol").is_none() {
            return Err("startup scan lost extension file symbols".into());
        }
        if coordinator.index().find_definition("Hook::hook_symbol").is_none() {
            return Err("startup scan no longer indexes extensionless shebang scripts".into());
        }
        Ok(())
    }

    /// #14186 regression (P1): discovery admits `.xs`/`.i` as built-in
    /// discovery-only formats, and the final startup seam must keep that
    /// admission instead of silently dropping their workspace symbols.
    #[cfg(feature = "workspace")]
    #[test]
    fn startup_scan_indexes_xs_and_swig_discovery_formats() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let xs_path = dir.path().join("Native.xs");
        let swig_path = dir.path().join("Api.i");
        std::fs::write(&xs_path, "package Native;\nsub native_symbol { 1 }\n1;\n")?;
        std::fs::write(&swig_path, "package Swig;\nsub swig_symbol { 1 }\n1;\n")?;
        let server = gated_scan_server(&dir)?;
        server.start_workspace_indexing();
        wait_for_indexing_completion(&server)?;

        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        if coordinator.index().find_definition("Native::native_symbol").is_none() {
            return Err("startup scan dropped discovery-admitted .xs symbols".into());
        }
        if coordinator.index().find_definition("Swig::swig_symbol").is_none() {
            return Err("startup scan dropped discovery-admitted .i symbols".into());
        }
        Ok(())
    }

    /// #14186 regression: raw user-config spellings of extra extensions
    /// (`".FOO"`) are normalized by the same `DiscoveryConfig` authority
    /// discovery uses, so a discovered `asset.foo` is not dropped at the
    /// final seam because the seam lookup stayed raw.
    #[cfg(feature = "workspace")]
    #[test]
    fn startup_scan_admits_raw_spelled_extra_extensions() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let asset_path = dir.path().join("asset.foo");
        std::fs::write(&asset_path, "package Asset;\nsub asset_symbol { 1 }\n1;\n")?;
        let mut config = crate::state::WorkspaceConfig::default();
        config.discovery_extra_extensions = vec![".FOO".to_string()];
        let server = configured_scan_server(&dir, config)?;
        server.start_workspace_indexing();
        wait_for_indexing_completion(&server)?;

        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        if coordinator.index().find_definition("Asset::asset_symbol").is_none() {
            return Err("startup scan dropped a file admitted via a raw \".FOO\" \
                        extra-extension spelling"
                .into());
        }
        Ok(())
    }

    /// #14186 regression (stale reclassified symbols): a script indexed by an
    /// earlier scan that loses its shebang must have its stale symbols
    /// cleared by the next startup scan instead of staying searchable until
    /// some watcher event happens to arrive.
    #[cfg(feature = "workspace")]
    #[test]
    fn startup_scan_clears_stale_symbols_when_script_loses_shebang()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let control_path = dir.path().join("aaa_control.pl");
        let script_path = dir.path().join("deploy_hook");
        std::fs::write(&control_path, "package Control;\nsub control_symbol { 1 }\n1;\n")?;
        std::fs::write(
            &script_path,
            "#!/usr/bin/env perl\npackage Hook;\nsub hook_symbol { 1 }\n1;\n",
        )?;
        let server = gated_scan_server(&dir)?;
        // Scan 1: the script still carries its shebang, so its symbols land
        // in the workspace index.
        server.start_workspace_indexing();
        wait_for_indexing_completion(&server)?;

        {
            let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
            if coordinator.index().find_definition("Hook::hook_symbol").is_none() {
                return Err("fixture: first scan must index the shebang script".into());
            }
        }

        // Scan 2: the script is discovered while it still has its shebang,
        // but loses it before the final read — the scan pauses at the first
        // file's commit seam so the swap lands inside the discovery→read
        // window and the seam reclassification actually fires.
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        server.test_gate_indexing_commit(started_tx, release_rx);
        server.start_workspace_indexing();
        started_rx.recv_timeout(SCAN_GATE_WAIT)?;
        std::fs::write(&script_path, "#!/bin/sh\npackage Hook;\nsub hook_symbol { 1 }\n1;\n")?;
        release_tx.send(())?;
        wait_for_indexing_completion(&server)?;

        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        if coordinator.index().find_definition("Hook::hook_symbol").is_some() {
            return Err("stale symbols from a de-shebanged script survived a rescan".into());
        }
        if coordinator.index().find_definition("Control::control_symbol").is_none() {
            return Err("rescan lost the control file's symbols".into());
        }
        Ok(())
    }

    /// #14186 regression: a watched disk change to a discovery-only format
    /// (`.xs`) classifies under the containing folder's discovery policy and
    /// keeps its index facts instead of clearing them.
    #[cfg(feature = "workspace")]
    #[test]
    fn watched_change_keeps_discovery_only_format_facts() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let xs_path = dir.path().join("Native.xs");
        std::fs::write(&xs_path, "package Native;\nsub native_symbol { 1 }\n1;\n")?;
        let server = gated_scan_server(&dir)?;
        server.start_workspace_indexing();
        wait_for_indexing_completion(&server)?;

        {
            let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
            if coordinator.index().find_definition("Native::native_symbol").is_none() {
                return Err("fixture: startup scan must index the .xs file".into());
            }
        }

        std::fs::write(
            &xs_path,
            "package Native;\nsub native_symbol { 1 }\nsub updated_symbol { 2 }\n1;\n",
        )?;
        let uri = url::Url::from_file_path(&xs_path).map_err(|_| "invalid .xs uri")?.to_string();
        server.process_file_watcher_uri_immediate(&uri);

        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        if coordinator.index().find_definition("Native::native_symbol").is_none() {
            return Err("watched .xs change cleared discovery-only format facts".into());
        }
        if coordinator.index().find_definition("Native::updated_symbol").is_none() {
            return Err("watched .xs change did not refresh the index from disk".into());
        }
        Ok(())
    }

    /// #14186: extra-extension policies stay folder-scoped. Folder B, which
    /// configures no extras, must not index B-side `.foo` files even while
    /// folder A's policy admits A-side ones.
    #[cfg(feature = "workspace")]
    #[test]
    fn multi_root_extra_extensions_stay_folder_scoped() -> Result<(), Box<dyn std::error::Error>> {
        let dir_a = tempfile::tempdir()?;
        let dir_b = tempfile::tempdir()?;
        std::fs::write(
            dir_a.path().join("plant.foo"),
            "package Plant;\nsub plant_symbol { 1 }\n1;\n",
        )?;
        std::fs::write(
            dir_b.path().join("other.foo"),
            "package Other;\nsub other_symbol { 1 }\n1;\n",
        )?;
        std::fs::write(
            dir_b.path().join("control.pm"),
            "package BControl;\nsub b_control_symbol { 1 }\n1;\n",
        )?;

        let mut config_a = crate::state::WorkspaceConfig::default();
        config_a.discovery_extra_extensions = vec![".FOO".to_string()];
        let mut server = LspServer::new();
        server.index_coordinator = Some(Arc::new(IndexCoordinator::with_limits_and_caps(
            IndexResourceLimits::default(),
            IndexPerformanceCaps { initial_scan_budget_ms: 30_000, ..Default::default() },
        )));
        for (dir, config) in [(&dir_a, Some(config_a)), (&dir_b, None)].into_iter() {
            let folder_uri = url::Url::from_directory_path(dir.path())
                .map_err(|_| "invalid workspace folder path")?
                .to_string();
            let mut folder =
                crate::runtime::workspace_folder::WorkspaceFolderState::new(folder_uri)
                    .with_path(dir.path().to_path_buf());
            if let Some(config) = config {
                folder = folder.with_effective_workspace_config(config);
            }
            server.workspace_folders.lock().push(folder);
        }

        server.start_workspace_indexing();
        wait_for_indexing_completion(&server)?;

        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        if coordinator.index().find_definition("Plant::plant_symbol").is_none() {
            return Err("folder A's configured .foo policy lost its own files".into());
        }
        if coordinator.index().find_definition("Other::other_symbol").is_some() {
            return Err(
                "folder B indexed a .foo file no folder policy covering B configures".into()
            );
        }
        if coordinator.index().find_definition("BControl::b_control_symbol").is_none() {
            return Err("folder B lost its ordinary .pm symbols".into());
        }
        Ok(())
    }

    /// #14186 review regression (nested roots): a parent folder's extra
    /// extension must not admit files inside a stricter nested root. The
    /// startup seam resolves every path against the most-specific containing
    /// folder, not the folder whose scan happened to discover it.
    #[cfg(feature = "workspace")]
    #[test]
    fn nested_root_extra_extension_wins_over_parent() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let nested = dir.path().join("nested");
        std::fs::create_dir_all(&nested)?;
        std::fs::write(dir.path().join("top.foo"), "package Top;\nsub top_symbol { 1 }\n1;\n")?;
        std::fs::write(nested.join("inner.foo"), "package Inner;\nsub inner_symbol { 1 }\n1;\n")?;
        std::fs::write(
            nested.join("inner.pm"),
            "package InnerCtl;\nsub inner_ctl_symbol { 1 }\n1;\n",
        )?;

        let mut parent_config = crate::state::WorkspaceConfig::default();
        parent_config.discovery_extra_extensions = vec![".FOO".to_string()];
        let mut server = LspServer::new();
        server.index_coordinator = Some(Arc::new(IndexCoordinator::with_limits_and_caps(
            IndexResourceLimits::default(),
            IndexPerformanceCaps { initial_scan_budget_ms: 30_000, ..Default::default() },
        )));
        let parent_folder_uri = url::Url::from_directory_path(dir.path())
            .map_err(|_| "invalid parent folder path")?
            .to_string();
        let nested_folder_uri = url::Url::from_directory_path(&nested)
            .map_err(|_| "invalid nested folder path")?
            .to_string();
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(parent_folder_uri)
                .with_path(dir.path().to_path_buf())
                .with_effective_workspace_config(parent_config),
        );
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(nested_folder_uri)
                .with_path(nested.clone()),
        );

        server.start_workspace_indexing();
        wait_for_indexing_completion(&server)?;

        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        if coordinator.index().find_definition("Top::top_symbol").is_none() {
            return Err("parent root's configured .foo policy lost its own files".into());
        }
        if coordinator.index().find_definition("Inner::inner_symbol").is_some() {
            return Err(
                "parent's .foo policy admitted a file inside the stricter nested root".into()
            );
        }
        if coordinator.index().find_definition("InnerCtl::inner_ctl_symbol").is_none() {
            return Err("nested root lost its ordinary .pm symbols".into());
        }
        Ok(())
    }

    /// #14186 review regression (open-buffer authority at the startup seam):
    /// an admitted file whose editor buffer was open before the scan must
    /// keep its live buffer facts — the scan's disk read can never replace
    /// them, and the commit critical section rechecks openness before
    /// committing.
    #[cfg(feature = "workspace")]
    #[test]
    fn startup_scan_defers_to_open_buffer_for_admitted_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let control_path = dir.path().join("aaa_control.pl");
        let subject_path = dir.path().join("subject.pl");
        std::fs::write(&control_path, "package Control;\nsub control_symbol { 1 }\n1;\n")?;
        std::fs::write(&subject_path, "package Disk;\nsub disk_symbol { 1 }\n1;\n")?;
        let server = gated_scan_server(&dir)?;

        let subject_uri =
            url::Url::from_file_path(&subject_path).map_err(|_| "invalid subject uri")?.to_string();
        server.did_open(json!({
            "textDocument": {
                "uri": subject_uri,
                "languageId": "perl",
                "version": 1,
                "text": "package Buffer;\nsub buffer_symbol { 1 }\n1;\n"
            }
        }))?;
        // didOpen commits the buffer facts through its own lifecycle; wait
        // for that fixture commit so the assertion below observes the scan's
        // effect on live facts, not a race against didOpen's background task.
        {
            let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while coordinator.index().find_definition("Buffer::buffer_symbol").is_none() {
                if std::time::Instant::now() >= deadline {
                    return Err("fixture: didOpen never committed the buffer facts".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }

        server.start_workspace_indexing();
        wait_for_indexing_completion(&server)?;

        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        if coordinator.index().find_definition("Buffer::buffer_symbol").is_none() {
            return Err("startup scan displaced the open buffer's live facts".into());
        }
        if coordinator.index().find_definition("Disk::disk_symbol").is_some() {
            return Err("startup scan committed disk bytes behind an open document".into());
        }
        if coordinator.index().find_definition("Control::control_symbol").is_none() {
            return Err("startup scan lost the closed control file's symbols".into());
        }
        Ok(())
    }

    /// #14186 review regression (cross-scan declassification): discovery
    /// cannot re-return an extensionless script whose shebang is already
    /// gone, so the final seam never sees it. A completed rescan must
    /// reconcile such stale entries away instead of keeping them searchable
    /// until a watcher event happens to arrive.
    #[cfg(feature = "workspace")]
    #[test]
    fn rescan_clears_symbols_for_script_declassified_between_scans()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let control_path = dir.path().join("aaa_control.pl");
        let script_path = dir.path().join("deploy_hook");
        std::fs::write(&control_path, "package Control;\nsub control_symbol { 1 }\n1;\n")?;
        std::fs::write(
            &script_path,
            "#!/usr/bin/env perl\npackage Hook;\nsub hook_symbol { 1 }\n1;\n",
        )?;
        let server = gated_scan_server(&dir)?;
        server.start_workspace_indexing();
        wait_for_indexing_completion(&server)?;

        {
            let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
            if coordinator.index().find_definition("Hook::hook_symbol").is_none() {
                return Err("fixture: first scan must index the shebang script".into());
            }
        }

        // The shebang is lost BEFORE the rescan starts, so discovery never
        // returns the path and the final seam cannot reclassify it.
        std::fs::write(&script_path, "#!/bin/sh\npackage Hook;\nsub hook_symbol { 1 }\n1;\n")?;
        server.start_workspace_indexing();
        wait_for_indexing_completion(&server)?;

        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        if coordinator.index().find_definition("Hook::hook_symbol").is_some() {
            return Err(
                "stale symbols from a script declassified between scans survived a rescan".into()
            );
        }
        if coordinator.index().find_definition("Control::control_symbol").is_none() {
            return Err("rescan lost the control file's symbols".into());
        }
        Ok(())
    }

    /// #14074 review regression: the cross-scan reconciliation must screen
    /// non-regular objects before opening and must never span disk I/O while
    /// holding `indexing_transition_lock`. A regular-file-to-FIFO replacement
    /// would otherwise block the scan's read inside the lock and wedge every
    /// didOpen transition behind it. On unfixed code the reconciliation read
    /// blocks forever on the writer-less FIFO, so the scan never completes
    /// and the completion deadline fails the test. Discovery skips non-regular
    /// objects, so only the reconciliation pass can touch this URI.
    #[cfg(all(feature = "workspace", unix))]
    #[test]
    fn rescan_reconciliation_does_not_wedge_on_fifo_replaced_script()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let control_path = dir.path().join("aaa_control.pl");
        let script_path = dir.path().join("deploy_hook");
        std::fs::write(&control_path, "package Control;\nsub control_symbol { 1 }\n1;\n")?;
        std::fs::write(
            &script_path,
            "#!/usr/bin/env perl\npackage Hook;\nsub hook_symbol { 1 }\n1;\n",
        )?;
        let server = gated_scan_server(&dir)?;
        server.start_workspace_indexing();
        wait_for_indexing_completion(&server)?;

        {
            let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
            if coordinator.index().find_definition("Hook::hook_symbol").is_none() {
                return Err("fixture: first scan must index the shebang script".into());
            }
        }

        // Replace the indexed extensionless script with a writer-less FIFO.
        // Opening it for reading blocks forever; only a non-regular-object
        // screen can keep the reconciliation from wedging.
        std::fs::remove_file(&script_path)?;
        let fifo = std::process::Command::new("mkfifo")
            .arg(&script_path)
            .status()
            .map_err(|err| std::io::Error::other(format!("failed to spawn mkfifo: {err}")))?;
        if !fifo.success() {
            return Err("mkfifo could not create the FIFO fixture".into());
        }

        server.start_workspace_indexing();
        wait_for_indexing_completion(&server)?;

        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        if coordinator.index().find_definition("Hook::hook_symbol").is_some() {
            return Err(
                "stale symbols from a script replaced by a non-regular object survived a rescan"
                    .into(),
            );
        }
        if coordinator.index().find_definition("Control::control_symbol").is_none() {
            return Err("rescan lost the control file's symbols".into());
        }
        Ok(())
    }

    /// #14186 review regression (directory events): deleting a directory URI
    /// must evict every indexed descendant, not just the exact URI.
    #[cfg(feature = "workspace")]
    #[test]
    fn directory_delete_evicts_descendant_symbols() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let nested = dir.path().join("pkg");
        std::fs::create_dir_all(&nested)?;
        std::fs::write(nested.join("a.pm"), "package PkgA;\nsub pkg_a_symbol { 1 }\n1;\n")?;
        std::fs::write(nested.join("b.pm"), "package PkgB;\nsub pkg_b_symbol { 1 }\n1;\n")?;
        std::fs::write(
            dir.path().join("sibling.pm"),
            "package Sibling;\nsub sibling_symbol { 1 }\n1;\n",
        )?;
        let server = gated_scan_server(&dir)?;
        server.start_workspace_indexing();
        wait_for_indexing_completion(&server)?;

        let nested_uri = url::Url::from_directory_path(&nested)
            .map_err(|_| "invalid nested directory uri")?
            .to_string();
        server.handle_did_delete_files(Some(json!({ "files": [{ "uri": nested_uri }] })))?;

        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        if coordinator.index().find_definition("PkgA::pkg_a_symbol").is_some()
            || coordinator.index().find_definition("PkgB::pkg_b_symbol").is_some()
        {
            return Err("directory delete left indexed descendant symbols searchable".into());
        }
        if coordinator.index().find_definition("Sibling::sibling_symbol").is_none() {
            return Err("directory delete evicted files outside the deleted directory".into());
        }
        Ok(())
    }

    /// #14074 review regression (open-buffer authority): an open descendant
    /// of a deleted directory must receive the same recorded backing handoff
    /// as the exact-URI seam, so didSave/didClose can complete the transition
    /// instead of the backing file vanishing silently.
    #[cfg(feature = "workspace")]
    #[test]
    fn directory_delete_records_backing_transition_for_open_descendant()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let nested = dir.path().join("pkg");
        std::fs::create_dir_all(&nested)?;
        let child_path = nested.join("open_child.pm");
        let child_source = "package OpenChild;\nsub open_child_symbol { 1 }\n1;\n";
        std::fs::write(&child_path, child_source)?;
        std::fs::write(nested.join("closed.pm"), "package Closed;\nsub closed_symbol { 1 }\n1;\n")?;
        let server = gated_scan_server(&dir)?;
        server.start_workspace_indexing();
        wait_for_indexing_completion(&server)?;

        let child_uri = url::Url::from_directory_path(&child_path)
            .map_err(|_| "invalid child uri")?
            .to_string();
        server.did_open(json!({
            "textDocument": {
                "uri": child_uri,
                "languageId": "perl",
                "version": 1,
                "text": child_source
            }
        }))?;

        let nested_uri = url::Url::from_directory_path(&nested)
            .map_err(|_| "invalid nested directory uri")?
            .to_string();
        server.handle_did_delete_files(Some(json!({ "files": [{ "uri": nested_uri }] })))?;

        assert!(
            server.document_is_open(&child_uri),
            "the open descendant's buffer must survive the directory delete"
        );
        assert_eq!(
            server.take_backing_file_transition(&child_uri),
            Some(BackingFileTransition::Deleted),
            "the open descendant must inherit the exact-URI seam's Deleted handoff"
        );
        assert_eq!(
            server.take_backing_file_transition(&child_uri),
            None,
            "the backing handoff must resolve exactly once"
        );
        Ok(())
    }

    /// #14074 review regression (open-buffer authority): an open descendant
    /// of a renamed directory must record the same RenamedOrMoved backing
    /// handoff as the exact-URI seam, with its destination remapped under
    /// the new root, while closed descendants lose their old-root facts.
    #[cfg(feature = "workspace")]
    #[test]
    fn directory_rename_records_backing_transition_for_open_descendant()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let old_nested = dir.path().join("pkg");
        std::fs::create_dir_all(&old_nested)?;
        let child_path = old_nested.join("open_child.pm");
        let child_source = "package OpenChild;\nsub open_child_symbol { 1 }\n1;\n";
        std::fs::write(&child_path, child_source)?;
        std::fs::write(
            old_nested.join("closed.pm"),
            "package Closed;\nsub closed_symbol { 1 }\n1;\n",
        )?;
        let server = gated_scan_server(&dir)?;
        server.start_workspace_indexing();
        wait_for_indexing_completion(&server)?;

        let child_uri = url::Url::from_directory_path(&child_path)
            .map_err(|_| "invalid child uri")?
            .to_string();
        server.did_open(json!({
            "textDocument": {
                "uri": child_uri,
                "languageId": "perl",
                "version": 1,
                "text": child_source
            }
        }))?;

        let new_nested = dir.path().join("pkg2");
        std::fs::rename(&old_nested, &new_nested)?;
        let old_nested_uri = url::Url::from_directory_path(&old_nested)
            .map_err(|_| "invalid old directory uri")?
            .to_string();
        let new_nested_uri = url::Url::from_directory_path(&new_nested)
            .map_err(|_| "invalid new directory uri")?
            .to_string();
        server.handle_did_rename_files(Some(json!({
            "files": [{ "oldUri": old_nested_uri, "newUri": new_nested_uri }]
        })))?;

        let expected_child_uri = url::Url::from_file_path(new_nested.join("open_child.pm"))
            .map_err(|_| "invalid remapped child uri")?
            .to_string();
        assert!(
            server.document_is_open(&child_uri),
            "the open descendant's buffer stays bound to its original URI"
        );
        // The exact-URI seam records its transition under the handler's
        // normalized URI spelling, so the descendant handoff is compared
        // through the same denominator.
        let recorded = server.take_backing_file_transition(&child_uri);
        assert!(
            matches!(&recorded, Some(BackingFileTransition::RenamedOrMoved { .. })),
            "the open descendant must inherit the exact-URI seam's RenamedOrMoved \
             handoff, got {recorded:?}"
        );
        if let Some(BackingFileTransition::RenamedOrMoved { new_uri }) = recorded {
            assert_eq!(
                server.normalize_uri_key(&new_uri),
                server.normalize_uri_key(&expected_child_uri),
                "the recorded descendant destination must remap under the new root"
            );
        }
        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        assert!(
            coordinator.index().find_definition("Closed::closed_symbol").is_none(),
            "a closed descendant of the renamed directory must not keep old-root facts"
        );
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn scan_gate_observation_reports_real_empty_scan_exit_with_sender_retained()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let server = gated_scan_server(&dir)?;
        let (started, receiver) = std::sync::mpsc::channel();
        let (_release, release_receiver) = std::sync::mpsc::channel();
        server.test_gate_indexing_commit(started, release_receiver);
        let mut observation = server.test_observe_indexing_scan()?;
        server.start_workspace_indexing();
        observation.wait_for_exit(SCAN_GATE_WAIT);
        let snapshot = observation.snapshot_at(std::time::Instant::now());
        if snapshot.state() != "exited_before_first_commit_gate" {
            return Err(
                format!("empty real scan did not report its terminal state: {snapshot:?}").into()
            );
        }
        if receiver.try_recv() != Err(std::sync::mpsc::TryRecvError::Empty) {
            return Err(
                "empty scan control did not retain its unconsumed commit-gate sender".into()
            );
        }
        if server.indexing_in_progress.load(std::sync::atomic::Ordering::Acquire) {
            return Err("scan exit was observed before the indexing guard released its slot".into());
        }
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn scan_gate_observation_is_consumed_only_when_a_queued_scan_is_admitted()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let server = gated_scan_server(&dir)?;
        let mut first = server.test_observe_indexing_scan()?;
        let (started, receiver) = std::sync::mpsc::channel();
        let (release, release_receiver) = std::sync::mpsc::channel();
        server.test_gate_workspace_indexing_start(started, release_receiver);
        server.start_workspace_indexing();
        if let Err(error) = receiver.recv_timeout(SCAN_GATE_WAIT) {
            let _ = release.send(());
            first.wait_for_exit(std::time::Duration::from_secs(1));
            return Err(error.into());
        }

        // The first scan owns the slot while parked at startup. A request to
        // rescan must leave the second registration for the admitted follow-up.
        let mut second = match server.test_observe_indexing_scan() {
            Ok(observation) => observation,
            Err(error) => {
                let _ = release.send(());
                first.wait_for_exit(std::time::Duration::from_secs(1));
                return Err(error.into());
            }
        };
        server.start_workspace_indexing();
        let queued_snapshot = second.snapshot_at(std::time::Instant::now());
        let _ = release.send(());
        first.wait_for_exit(SCAN_GATE_WAIT);
        second.wait_for_exit(SCAN_GATE_WAIT);
        if queued_snapshot.state() != "no_scan_admission_observed"
            || first.snapshot_at(std::time::Instant::now()).state()
                != "exited_before_first_commit_gate"
            || second.snapshot_at(std::time::Instant::now()).state()
                != "exited_before_first_commit_gate"
        {
            return Err("queued scan observation was consumed outside its admitted owner".into());
        }
        Ok(())
    }

    /// Shared harness for the transition-lock insertion-wait proof: pause the
    /// real scan at its commit seam, then run `didOpen` on a thread and prove
    /// the handler cannot complete (and therefore cannot insert the document)
    /// while the scan holds `indexing_transition_lock`.
    #[cfg(feature = "workspace")]
    fn assert_did_open_waits_for_indexing_transition(
        server: Arc<LspServer>,
        uri: String,
        params: Value,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        server.test_gate_indexing_commit(started_tx, release_rx);
        let mut observation = server.test_observe_indexing_scan()?;
        server.start_workspace_indexing();
        let wait_started = std::time::Instant::now();
        let wait_budget = SCAN_GATE_WAIT;
        let deadline =
            wait_started.checked_add(wait_budget).ok_or("commit-gate deadline overflow")?;
        if let Err(error) = started_rx.recv_timeout(wait_budget) {
            return Err(observation
                .failed_gate_wait(
                    error,
                    deadline,
                    wait_started.elapsed(),
                    &release_tx,
                    std::time::Duration::from_secs(1),
                )
                .into());
        }

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let did_open_server = Arc::clone(&server);
        let handle = std::thread::spawn(move || {
            let result = did_open_server.test_handle_did_open(Some(params));
            let _ = done_tx.send(());
            result
        });

        // The insertion-side lock must make didOpen wait: while the scan
        // holds the transition lock, the handler must neither complete nor
        // insert its document. A server whose didOpen insertion-side lock
        // was removed surfaces either as an early handler completion or as
        // the document appearing in `documents` during the hold (the parsed
        // branch would only later block in its background commit task).
        // `recv_timeout` blocks until the didOpen thread actually signals,
        // so the poll wakes immediately on completion instead of burning the
        // 10ms sleep quantum per check.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1_500);
        let outcome = loop {
            // Timeout and Disconnected both mean "not completed yet" here;
            // the poll continues to the open-document and deadline checks.
            if done_rx.recv_timeout(std::time::Duration::from_millis(10)).is_ok() {
                break Some("didOpen completed while the scan held the indexing transition lock");
            }
            if server.document_is_open(&uri) {
                break Some(
                    "didOpen inserted its document while the scan held the indexing transition lock",
                );
            }
            if std::time::Instant::now() >= deadline {
                break None;
            }
        };
        if let Some(violation) = outcome {
            release_tx.send(()).ok();
            let _ = handle.join();
            return Err(violation.into());
        }
        release_tx.send(())?;
        let result = handle.join().map_err(|_| "didOpen thread panicked")?;
        result.map_err(|err| {
            std::io::Error::other(format!("didOpen failed after the gate released: {err}")).into()
        })
    }

    /// #13308 regression (parsed branch): didOpen's document insertion waits
    /// for the background scan's commit critical section, and the live index
    /// ends up reflecting the open buffer rather than the disk content.
    #[cfg(feature = "workspace")]
    #[test]
    fn did_open_parsed_insertion_waits_for_indexing_transition_lock()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let script_path = dir.path().join("script.pl");
        std::fs::write(&script_path, "package Disk;\nsub disk_symbol { 1 }\n1;\n")?;
        let script_uri =
            url::Url::from_file_path(&script_path).map_err(|_| "invalid script URI")?.to_string();
        let server = Arc::new(gated_scan_server(&dir)?);
        let params = json!({
            "textDocument": {
                "uri": script_uri,
                "languageId": "perl",
                "version": 1,
                "text": "package Disk;\nsub buffer_symbol { 1 }\n1;\n",
            }
        });
        assert_did_open_waits_for_indexing_transition(
            Arc::clone(&server),
            script_uri.clone(),
            params,
        )?;

        // In unit tests (no tokio runtime) the background live-index commit
        // runs synchronously inside didOpen, so the index is settled now.
        let coordinator = server.coordinator().ok_or("missing workspace coordinator")?;
        if coordinator.index().find_definition("Disk::buffer_symbol").is_none() {
            return Err("final live index does not reflect the opened buffer".into());
        }
        if coordinator.index().find_definition("Disk::disk_symbol").is_some() {
            return Err("final live index kept stale disk symbols over the open buffer".into());
        }
        Ok(())
    }

    /// #13308 regression (template guard branch): the guarded no-parse
    /// insertion takes the same transition lock.
    #[cfg(feature = "workspace")]
    #[test]
    fn did_open_template_insertion_waits_for_indexing_transition_lock()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("gate.pl"), "package Gate;\n1;\n")?;
        let server = Arc::new(gated_scan_server(&dir)?);
        let template_uri = url::Url::from_file_path(dir.path().join("layout.ep"))
            .map_err(|_| "invalid template URI")?
            .to_string();
        let params = json!({
            "textDocument": {
                "uri": template_uri,
                "languageId": "html",
                "version": 1,
                "text": "%= content\n",
            }
        });
        assert_did_open_waits_for_indexing_transition(Arc::clone(&server), template_uri, params)?;
        Ok(())
    }

    /// #13308 regression (oversized guard branch): the size-limit insertion
    /// takes the same transition lock.
    #[cfg(feature = "workspace")]
    #[test]
    fn did_open_oversized_insertion_waits_for_indexing_transition_lock()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("gate.pl"), "package Gate;\n1;\n")?;
        let server = Arc::new(gated_scan_server(&dir)?);
        let big_uri = url::Url::from_file_path(dir.path().join("big.pl"))
            .map_err(|_| "invalid big-file URI")?
            .to_string();
        let oversized_text = "# padding line\n".repeat(90_000);
        let params = json!({
            "textDocument": {
                "uri": big_uri,
                "languageId": "perl",
                "version": 1,
                "text": oversized_text,
            }
        });
        assert_did_open_waits_for_indexing_transition(Arc::clone(&server), big_uri, params)?;
        Ok(())
    }

    /// #13308 regression (binary guard branch): the binary-content insertion
    /// takes the same transition lock.
    #[cfg(feature = "workspace")]
    #[test]
    fn did_open_binary_insertion_waits_for_indexing_transition_lock()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("gate.pl"), "package Gate;\n1;\n")?;
        let server = Arc::new(gated_scan_server(&dir)?);
        let binary_uri = url::Url::from_file_path(dir.path().join("blob.pl"))
            .map_err(|_| "invalid binary URI")?
            .to_string();
        let params = json!({
            "textDocument": {
                "uri": binary_uri,
                "languageId": "perl",
                "version": 1,
                "text": "package Bin;\nmy $payload = \"a\u{0}b\";\n1;\n",
            }
        });
        assert_did_open_waits_for_indexing_transition(Arc::clone(&server), binary_uri, params)?;
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn real_indexing_thread_resets_readiness_between_runs() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let active_path = dir.path().join("main.pl");
        let dependency_path = dir.path().join("Dep.pm");
        let replacement_path = dir.path().join("Replacement.pm");
        let active_uri = url::Url::from_file_path(&active_path)
            .map_err(|_| "invalid active document path")?
            .to_string();
        let dependency_uri = url::Url::from_file_path(&dependency_path)
            .map_err(|_| "invalid dependency path")?
            .to_string();
        let replacement_uri = url::Url::from_file_path(&replacement_path)
            .map_err(|_| "invalid replacement path")?
            .to_string();
        let active_text = "package Main;\nuse Dep;\nmy $value = 1;\n$value;\n";
        std::fs::write(&active_path, active_text)?;
        std::fs::write(&dependency_path, "package Dep;\nsub value { 1 }\n1;\n")?;
        let folder_uri = url::Url::from_directory_path(dir.path())
            .map_err(|_| "invalid workspace folder path")?
            .to_string();

        let mut server = LspServer::new();
        server.index_coordinator =
            Some(std::sync::Arc::new(IndexCoordinator::with_limits_and_caps(
                IndexResourceLimits::default(),
                IndexPerformanceCaps { initial_scan_budget_ms: 30_000, ..Default::default() },
            )));
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(folder_uri)
                .with_path(dir.path().to_path_buf()),
        );
        server.test_set_readiness_target(Some(&active_uri), &[&dependency_uri]);

        let (receipt_tx, receipt_rx) = std::sync::mpsc::channel();
        let _receipt_observer_guard =
            crate::runtime::readiness::set_workspace_readiness_receipt_observer(receipt_tx);
        server
            .readiness_receipt_observer_id
            .store(_receipt_observer_guard.id(), std::sync::atomic::Ordering::Relaxed);

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        server.test_gate_workspace_indexing_start(started_tx, release_rx);
        server.start_workspace_indexing();
        started_rx.recv_timeout(SCAN_GATE_WAIT)?;
        server.test_apply_did_open(&active_uri, active_text, 1)?;

        let provider_result = server.test_handle_completion(Some(json!({
            "textDocument": {"uri": active_uri},
            "position": {"line": 3, "character": 1},
            "context": {"triggerKind": 1}
        })));
        let observation_result = server.test_record_readiness_provider_observation(
            "completion",
            &provider_result,
            "explicit_partial_or_fallback",
        );
        release_tx.send(())?;
        provider_result?;
        observation_result.map_err(std::io::Error::other)?;

        let first_receipt = receipt_rx.recv_timeout(std::time::Duration::from_secs(30))?;
        if first_receipt["first_correct_answers"]["completion"].is_null() {
            return Err("first indexing run did not record its provider observation".into());
        }
        if !first_receipt["active_document_ready_us"].is_u64()
            || !first_receipt["direct_dependency_set_ready_us"].is_u64()
        {
            return Err("first indexing run did not record target milestones".into());
        }

        let wait_for_indexing = || -> Result<(), Box<dyn std::error::Error>> {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while server.indexing_in_progress.load(std::sync::atomic::Ordering::Acquire) {
                if std::time::Instant::now() >= deadline {
                    return Err("indexing thread did not finish before timeout".into());
                }
                std::thread::yield_now();
            }
            Ok(())
        };
        wait_for_indexing()?;

        std::fs::remove_file(&active_path)?;
        std::fs::remove_file(&dependency_path)?;
        std::fs::write(&replacement_path, "package Replacement;\n1;\n")?;

        server.start_workspace_indexing();
        let second_receipt = receipt_rx.recv_timeout(std::time::Duration::from_secs(30))?;
        wait_for_indexing()?;

        if !second_receipt["workspace_start_us"].is_u64()
            || !second_receipt["whole_workspace_ready_us"].is_u64()
        {
            return Err("second indexing run did not emit fresh workspace milestones".into());
        }
        if second_receipt["first_correct_answers"]["completion"].is_object()
            || second_receipt["active_document_ready_us"].is_number()
            || second_receipt["direct_dependency_set_ready_us"].is_number()
        {
            return Err("second indexing run retained stale readiness state".into());
        }

        let receipt = server.workspace_readiness_receipt.lock();
        let (configured_active_uri, configured_dependencies, indexed_uris) =
            receipt.test_target_state();
        if configured_active_uri.as_deref() != Some(active_uri.as_str())
            || !configured_dependencies.contains(&dependency_uri)
            || indexed_uris.contains(&active_uri)
            || indexed_uris.contains(&dependency_uri)
            || !indexed_uris.contains(&replacement_uri)
            || indexed_uris.len() != 1
        {
            return Err(
                "second indexing run did not reset indexed state or preserve targets".into()
            );
        }

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn readiness_probe_records_pre_index_answer_and_index_milestones()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let active_path = dir.path().join("main.pl");
        let dependency_path = dir.path().join("Dep.pm");
        let active_uri = url::Url::from_file_path(&active_path)
            .map_err(|_| "invalid active document path")?
            .to_string();
        let dependency_uri = url::Url::from_file_path(&dependency_path)
            .map_err(|_| "invalid dependency path")?
            .to_string();
        let active_text = "package Main;\nuse Dep;\nmy $value = 1;\n$value;\n";
        std::fs::write(&active_path, active_text)?;
        std::fs::write(&dependency_path, "package Dep;\nsub value { 1 }\n1;\n")?;
        let folder_uri = url::Url::from_directory_path(dir.path())
            .map_err(|_| "invalid workspace folder path")?
            .to_string();

        let mut server = LspServer::new();
        server.index_coordinator =
            Some(std::sync::Arc::new(IndexCoordinator::with_limits_and_caps(
                IndexResourceLimits::default(),
                IndexPerformanceCaps { initial_scan_budget_ms: 30_000, ..Default::default() },
            )));
        server.workspace_folders.lock().push(
            crate::runtime::workspace_folder::WorkspaceFolderState::new(folder_uri)
                .with_path(dir.path().to_path_buf()),
        );
        server.test_set_readiness_target(Some(&active_uri), &[&dependency_uri]);

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        server.test_gate_workspace_indexing_start(started_tx, release_rx);
        let (receipt_tx, receipt_rx) = std::sync::mpsc::channel();
        let receipt_observer_guard =
            crate::runtime::readiness::set_workspace_readiness_receipt_observer(receipt_tx);
        server
            .readiness_receipt_observer_id
            .store(receipt_observer_guard.id(), std::sync::atomic::Ordering::Relaxed);

        server.start_workspace_indexing();
        started_rx.recv_timeout(SCAN_GATE_WAIT)?;
        server.test_apply_did_open(&active_uri, active_text, 1)?;

        let provider_result = server.test_handle_completion(Some(json!({
            "textDocument": {"uri": active_uri},
            "position": {"line": 3, "character": 1},
            "context": {"triggerKind": 1}
        })));
        let observation_result = server.test_record_readiness_provider_observation(
            "completion",
            &provider_result,
            "explicit_partial_or_fallback",
        );
        let pre_index_receipt = server.test_readiness_receipt_snapshot();
        release_tx.send(())?;

        provider_result?;
        observation_result.map_err(std::io::Error::other)?;
        if pre_index_receipt["first_correct_answers"]["completion"].is_null() {
            return Err("pre-index completion observation was not recorded".into());
        }
        if pre_index_receipt["whole_workspace_ready_us"].is_number() {
            return Err("pre-index probe observed whole-workspace readiness too early".into());
        }

        let receipt = receipt_rx.recv_timeout(std::time::Duration::from_secs(30))?;
        for field in [
            "active_document_ready_us",
            "direct_dependency_set_ready_us",
            "whole_workspace_ready_us",
        ] {
            if !receipt[field].is_u64() {
                return Err(format!("readiness receipt missing {field}: {receipt}").into());
            }
        }
        let answer_elapsed = receipt["first_correct_answers"]["completion"]["elapsed_us"]
            .as_u64()
            .ok_or("missing completion answer elapsed time")?;
        let whole_ready = receipt["whole_workspace_ready_us"]
            .as_u64()
            .ok_or("missing whole-workspace elapsed time")?;
        if answer_elapsed > whole_ready {
            return Err(format!(
                "pre-index completion elapsed after whole-workspace readiness: {answer_elapsed} > {whole_ready}"
            )
            .into());
        }
        if receipt["first_correct_answers"]["completion"]["readiness_outcome"] != "partial" {
            return Err("completion readiness outcome was not preserved".into());
        }

        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn read_text_file_with_encoding_strips_utf8_bom() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("utf8_bom.pm");
        std::fs::write(&path, [0xEF, 0xBB, 0xBF, b'p', b'a', b'c', b'k', b'a', b'g', b'e'])?;

        let read = read_text_file_with_encoding(&path)?;
        assert_eq!(read, "package");
        Ok(())
    }

    /// Regression: a UTF-16 LE BOM followed by an odd number of payload
    /// bytes must not panic or silently truncate. We fall back to lossy
    /// UTF-8 of the original bytes so the caller still gets something
    /// reasonable to index.
    #[cfg(feature = "workspace")]
    #[test]
    fn read_text_file_with_encoding_handles_odd_length_utf16le()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("odd_utf16le.pm");
        // BOM (2 bytes) + 3 payload bytes = odd-length UTF-16 payload.
        std::fs::write(&path, [0xFF, 0xFE, 0x6D, 0x00, 0x79])?;

        let read = read_text_file_with_encoding(&path)?;
        // Must return something (not panic) — the replacement string is
        // lossy but deterministic.
        assert!(!read.is_empty());
        Ok(())
    }

    /// Regression: a UTF-16 BE BOM followed by an odd number of payload
    /// bytes must not panic or silently truncate.
    #[cfg(feature = "workspace")]
    #[test]
    fn read_text_file_with_encoding_handles_odd_length_utf16be()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("odd_utf16be.pm");
        // BOM (2 bytes) + 3 payload bytes = odd-length UTF-16 payload.
        std::fs::write(&path, [0xFE, 0xFF, 0x00, 0x6D, 0x00])?;

        let read = read_text_file_with_encoding(&path)?;
        assert!(!read.is_empty());
        Ok(())
    }

    /// Edge case: empty file should decode to an empty string without panic.
    #[cfg(feature = "workspace")]
    #[test]
    fn read_text_file_with_encoding_handles_empty_file() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("empty.pm");
        std::fs::write(&path, [])?;

        let read = read_text_file_with_encoding(&path)?;
        assert_eq!(read, "", "Empty file should decode to empty string");
        Ok(())
    }

    /// Edge case: file with only a UTF-8 BOM and no content should decode
    /// to an empty string (BOM is stripped, nothing remains).
    #[cfg(feature = "workspace")]
    #[test]
    fn read_text_file_with_encoding_handles_bom_only_file() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bom_only.pm");
        std::fs::write(&path, [0xEF, 0xBB, 0xBF])?;

        let read = read_text_file_with_encoding(&path)?;
        assert_eq!(read, "", "BOM-only file should decode to empty string after BOM strip");
        Ok(())
    }

    #[test]
    fn did_change_configuration_preserves_initialization_options_base_layer()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::new();
        let temp = tempfile::tempdir()?;
        let folder = temp.path().join("workspace");
        std::fs::create_dir_all(&folder)?;
        let uri =
            url::Url::from_directory_path(&folder).map_err(|_| "invalid folder path")?.to_string();

        let init_params = json!({
            "capabilities": {},
            "workspaceFolders": [{ "uri": uri, "name": "workspace" }],
            "initializationOptions": {
                "perl": {
                    "workspace": {
                        "includePaths": ["lib", "local"]
                    }
                }
            }
        });
        server.handle_initialize(Some(init_params))?;

        // Change a different workspace setting; includePaths from init options should remain.
        server.handle_did_change_configuration(Some(json!({
            "settings": {
                "perl": {
                    "workspace": {
                        "resolutionTimeout": 123
                    }
                }
            }
        })));

        let folders = server.workspace_folders.lock();
        let folder_state = folders.first().ok_or("workspace folder should exist")?;
        assert_eq!(folder_state.effective_workspace_config.include_paths, vec!["lib", "local"]);
        assert_eq!(folder_state.effective_workspace_config.resolution_timeout_ms, 123);
        Ok(())
    }

    /// #19942: with no resolvable `Dancer2` module, route search by name
    /// still finds an open app's routes from source, once each, and a file
    /// without `use Dancer2` contributes none.
    #[cfg(feature = "workspace")]
    #[test]
    fn workspace_symbol_finds_unconfirmed_dancer2_routes_from_source()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        server.test_apply_did_open(
            "file:///workspace/unconfirmed_routes_app.pl",
            "use Dancer2;\nget '/orders' => sub { 1 };\nget 'order_show', '/orders/:id' => sub { 2 };\n",
            1,
        )?;
        server.test_apply_did_open(
            "file:///workspace/plain_orders.pl",
            "sub get { 1 }\nget '/orders_plain' => sub { 1 };\n",
            1,
        )?;
        let names = |query: &str| -> Result<Vec<String>, Box<dyn std::error::Error>> {
            let result = server.handle_workspace_symbols_v2(Some(json!({ "query": query })))?;
            Ok(result
                .and_then(|value| value.as_array().cloned())
                .unwrap_or_default()
                .iter()
                .filter_map(|symbol| symbol.get("name").and_then(Value::as_str).map(str::to_string))
                .collect())
        };
        let orders = names("orders")?;
        assert_eq!(
            orders.iter().filter(|n| n.as_str() == "/orders [Dancer2 route]").count(),
            1,
            "route found once by its pattern: {orders:?}"
        );
        assert!(
            !orders.iter().any(|n| n.contains("orders_plain") && n.contains("[Dancer2 route]")),
            "no Dancer2 entry without use Dancer2: {orders:?}"
        );
        let named = names("order_show")?;
        assert!(
            named.iter().any(|n| n == "order_show [Dancer2 route]"),
            "route found by its name: {named:?}"
        );
        Ok(())
    }

    /// #19942 review: a Dancer2 match must not hide another framework's
    /// route that only the open-document search finds, and every entry keeps
    /// the LSP shape.
    #[cfg(feature = "workspace")]
    #[test]
    fn workspace_symbol_dancer2_routes_do_not_hide_open_document_results()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        server.test_apply_did_open(
            "file:///workspace/dancer_orders.pl",
            "use Dancer2;\nget '/orders' => sub { 1 };\n",
            1,
        )?;
        server.test_apply_did_open(
            "file:///workspace/mojo_orders.pl",
            "use Mojolicious::Lite;\nget '/orders/mojo' => sub { 1 };\n",
            1,
        )?;
        let result = server.handle_workspace_symbols_v2(Some(json!({ "query": "/orders" })))?;
        let symbols = result.and_then(|value| value.as_array().cloned()).unwrap_or_default();
        let names: Vec<&str> =
            symbols.iter().filter_map(|s| s.get("name").and_then(Value::as_str)).collect();
        assert_eq!(
            names.iter().filter(|n| **n == "/orders [Dancer2 route]").count(),
            1,
            "Dancer2 route found once: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.contains("/orders/mojo")),
            "Mojolicious route still found beside the Dancer2 one: {names:?}"
        );
        assert!(
            symbols.iter().all(|s| s.get("location").and_then(|l| l.get("uri")).is_some()),
            "every entry has an LSP location: {symbols:?}"
        );
        Ok(())
    }

    /// #19942 review: while the index is building, Dancer2 routes are still
    /// found, both when the partial index has no match and when it has one.
    #[cfg(feature = "workspace")]
    #[test]
    fn workspace_symbol_finds_dancer2_routes_while_index_builds()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = LspServer::default();
        server
            .test_index_file_in_building_state(
                "file:///workspace/order_tools.pm",
                "package OrderTools;\nsub orders_total { 1 }\n1;\n",
            )
            .map_err(std::io::Error::other)?;
        server.test_apply_did_open(
            "file:///workspace/building_app.pl",
            "use Dancer2;\nget '/orders' => sub { 1 };\nget '/basket' => sub { 2 };\n",
            1,
        )?;
        let names = |query: &str| -> Result<Vec<String>, Box<dyn std::error::Error>> {
            let result = server.handle_workspace_symbols_v2(Some(json!({ "query": query })))?;
            Ok(result
                .and_then(|value| value.as_array().cloned())
                .unwrap_or_default()
                .iter()
                .filter_map(|symbol| symbol.get("name").and_then(Value::as_str).map(str::to_string))
                .collect())
        };
        let basket = names("basket")?;
        assert!(
            basket.iter().any(|n| n == "/basket [Dancer2 route]"),
            "route found while building, index has no match: {basket:?}"
        );
        let orders = names("orders")?;
        assert!(
            orders.iter().any(|n| n == "orders_total"),
            "test setup: the partial index has a match: {orders:?}"
        );
        assert!(
            orders.iter().any(|n| n == "/orders [Dancer2 route]"),
            "route found while building beside index matches: {orders:?}"
        );
        Ok(())
    }

    #[cfg(feature = "workspace")]
    #[test]
    fn workspace_symbol_skips_stale_workspace_index_tier() -> Result<(), Box<dyn std::error::Error>>
    {
        let server = LspServer::default();
        let source_uri = "file:///workspace/stale_ws_symbol_source.pl";
        let source_v1 = "package StaleWs::Source;\nsub stale_symbol { return 1; }\n1;\n";
        let source_v2 = "package StaleWs::Source;\nsub fresh_only { return 2; }\n1;\n";

        server.test_apply_did_open(source_uri, source_v1, 1)?;
        server
            .test_index_file_in_building_state(source_uri, source_v1)
            .map_err(std::io::Error::other)?;
        server.test_simulate_indexing_complete();

        let fresh = server.handle_workspace_symbols_v2(Some(json!({"query": "stale_symbol"})))?;
        let fresh_symbols = fresh.and_then(|value| value.as_array().cloned()).unwrap_or_default();
        assert!(
            fresh_symbols
                .iter()
                .any(|symbol| symbol.get("name").and_then(|name| name.as_str())
                    == Some("stale_symbol")),
            "fresh workspace index should return stale_symbol: {fresh_symbols:?}"
        );

        server
            .test_replace_document_without_index(source_uri, source_v2, 2)
            .map_err(std::io::Error::other)?;
        assert!(
            server.workspace_index_stale_for_any_open_document(),
            "test setup must leave the workspace index stale relative to open documents"
        );

        let stale = server.handle_workspace_symbols_v2(Some(json!({"query": "stale_symbol"})))?;
        let stale_symbols = stale.and_then(|value| value.as_array().cloned()).unwrap_or_default();
        assert!(
            !stale_symbols
                .iter()
                .any(|symbol| symbol.get("name").and_then(|name| name.as_str())
                    == Some("stale_symbol")),
            "stale workspace index must not return removed symbol: {stale_symbols:?}"
        );

        Ok(())
    }

    #[test]
    fn merge_client_settings_patch_deep_merges_objects_and_replaces_scalars() {
        // #15715: each tier-3 notification is a patch. Objects merge
        // recursively so fields absent from a later payload retain earlier
        // accepted values; scalars, arrays, and type changes replace.
        let mut base = json!({
            "critic": { "severity": 4, "theme": "core" },
            "other": 1,
            "list": [1],
        });
        let patch = json!({
            "critic": { "severity": 2 },
            "list": [2, 3],
        });
        super::merge_client_settings_patch(&mut base, &patch);
        assert_eq!(
            base,
            json!({
                "critic": { "severity": 2, "theme": "core" },
                "other": 1,
                "list": [2, 3],
            }),
            "absent object fields must be retained, present scalars and arrays replaced: {base:?}",
        );
    }

    #[test]
    fn record_client_settings_accumulates_across_notifications() {
        // #15715: a later patch that omits an earlier field must not erase
        // it from the replay cache.
        let cache = Arc::new(Mutex::new(None));
        super::record_client_settings(&cache, &json!({ "critic": { "severity": 4 } }));
        super::record_client_settings(&cache, &json!({ "diagnostics": { "limit": 10 } }));
        let cached = cache.lock().clone().expect("cache must hold accumulated settings");
        assert_eq!(
            cached,
            json!({ "critic": { "severity": 4 }, "diagnostics": { "limit": 10 } }),
            "second patch must accumulate, not overwrite: {cached:?}",
        );
    }
}
