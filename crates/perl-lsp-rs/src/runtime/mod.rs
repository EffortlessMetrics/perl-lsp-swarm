//! Full JSON-RPC LSP Server implementation
//!
//! This module provides a complete Language Server Protocol implementation
//! that can be used with any LSP-compatible editor.

use crate::runtime::diagnostics::PullDiagnosticsOrchestrator;
use crate::runtime::lifecycle::module_resolution::UseLibHirCache;
use crate::runtime::types::{
    DocumentScanView, PendingWorkspaceConfigurationRequest, ServerRequestId,
    best_workspace_folder_for_doc, read_perltidy_native_options, source_path_from_uri,
    workspace_folder_path,
};
use crate::runtime::workspace_folder::WorkspaceFolderState;

mod client_requests;
mod constructors;
pub(crate) mod diagnostic_debounce;
pub(crate) mod diagnostics;
mod diagnostics_sink;
mod dispatch;
mod document_access;
mod document_symbols_sink;
mod exit_policy;
/// File discovery abstraction for workspace scanning
pub mod file_discovery;
/// File watcher change debouncer for bulk operation handling
pub mod file_watcher_debounce;
mod language;
mod latency;
mod lifecycle;
mod metadata_invalidation;
mod notebook;
pub(crate) mod outbound;
#[allow(unused_imports)]
use outbound::OutboundSink;
pub(crate) mod parse_effect_contract;
pub(crate) mod parse_worker;
#[cfg(feature = "workspace")]
pub(crate) mod readiness;
mod refresh;
mod resolve_session;
/// Routing module for lifecycle-aware index access
pub mod routing;
/// Ownership boundary for application background-worker execution lifetime,
/// cancellation, join, and settlement (#10024).
pub(crate) mod runtime_services;
#[cfg(all(test, feature = "workspace"))]
mod scan_gate_observation;
pub(crate) mod scheduler;
mod serving;
mod session_warning_dedup;
pub(crate) mod stream_session;
mod symbol_extraction;
mod test_api;
mod test_runners;
mod text_sync;
/// `PERL_LSP_TIMING` phase-1 instrumentation sink (opt-in span timings).
pub(crate) mod timing;
mod types;
pub(crate) mod v0_18_text_sync_envelope;
mod window;
mod workspace;
mod workspace_folder;
#[cfg(feature = "workspace")]
mod workspace_progress;

#[cfg(test)]
mod active_document_readiness_tests;
#[cfg(test)]
mod diagnostics_sink_tests;
#[cfg(test)]
mod document_symbols_sink_tests;
#[cfg(test)]
mod metadata_invalidation_tests;
#[cfg(test)]
mod open_buffer_authority_tests;
#[cfg(test)]
mod runtime_services_tests;
#[cfg(test)]
mod session_warning_dedup_tests;
#[cfg(test)]
mod stale_previous_break_diagnostics_tests;
#[cfg(test)]
mod watched_delete_republish_tests;

// Test/pressure observation of the bounded session-warning dedup store (#9769).
#[cfg(any(test, feature = "expose_lsp_test_api"))]
pub use session_warning_dedup::{SessionWarningDedupSnapshot, SessionWarningFamilyCounters};

// Re-export protocol types for backward compatibility
// Tests and external code import these from perl_lsp::
pub use crate::protocol::{JsonRpcError, JsonRpcId, JsonRpcRequest, JsonRpcResponse};

// Re-export window types for public API
pub use window::{MessageType, ShowDocumentOptions};

use perl_lsp_rs_core::tooling::performance::SymbolIndex;
use perl_parser::{
    Parser,
    ast::{Node, NodeKind},
};
use perl_semantic_analyzer::analysis::declaration::ParentMap;

#[cfg(any(test, feature = "expose_lsp_test_api"))]
pub(crate) struct WorkspaceTopologyTransitionGate {
    pub(crate) started: std::sync::mpsc::Sender<()>,
    pub(crate) release: std::sync::mpsc::Receiver<()>,
}
#[cfg(feature = "legacy-runner")]
use perl_tdd_support::test_runner::{TestKind, TestRunner};

use crate::call_hierarchy_provider::CallHierarchyProvider;
use crate::cancellation::{GLOBAL_CANCELLATION_REGISTRY, PerlLspCancellationToken};
// Wave G3 (#4535): perl-lsp-feature-governance absorbed into perl-lsp-rs-core::governance
use perl_lsp_rs_core::governance::FeatureProfile;
use perl_lsp_rs_core::runtime::tuning::RuntimeTuning;

// Import LSP providers from features (these moved from perl-parser to perl-lsp)
use crate::features::{
    // code_actions.rs - original AST-based provider
    code_actions::{CodeActionKind as InternalCodeActionKind, CodeActionsProvider},
    code_actions_enhanced::EnhancedCodeActionsProvider,
    // code_actions_provider.rs - V2 diagnostic-based provider
    code_actions_provider::{
        CodeActionKind as InternalCodeActionKindV2, CodeActionsProvider as CodeActionsProviderV2,
    },
    code_lens_provider::{CodeLensProvider, get_shebang_lens, resolve_code_lens},
    diagnostics::{DiagnosticSeverity as InternalDiagnosticSeverity, DiagnosticsProvider},
    document_highlight::DocumentHighlightProvider,
    implementation_provider::ImplementationProvider,
    type_hierarchy::TypeHierarchyProvider,
};

#[cfg(feature = "legacy-runner")]
use crate::protocol::document_not_found_error;
use crate::{
    // Import fallback implementations
    fallback::text::extract_text_based_code_lenses,
    // Import from new modular lsp structure
    // Note: JsonRpcError, JsonRpcRequest, JsonRpcResponse are pub use'd above
    protocol::{
        CONTENT_MODIFIED, INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, REQUEST_CANCELLED,
        cancelled_response_with_method, enhanced_error,
    },
    state::{
        ClientCapabilities, DocumentState, ServerConfig, WorkspaceConfig,
        normalize_package_separator,
    },
    transport::{ContentLengthMessageReader, log_response},
    // Import text processing helpers
    util::{
        byte_to_line_col, byte_to_utf16_col, extract_module_reference,
        extract_module_reference_extended, get_text_around_offset, get_text_window_around_offset,
        offset_to_position, position_to_offset,
    },
};
use md5;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering},
};
use url::Url;

#[cfg(feature = "workspace")]
use perl_position_tracking::{WireLocation, WirePosition, WireRange};
#[cfg(feature = "workspace")]
use perl_workspace::workspace_index::{
    IndexCoordinator, LspWorkspaceSymbol, WorkspaceIndex, uri_to_fs_path,
};

#[cfg(feature = "workspace")]
use crate::fallback::text::extract_text_based_symbols;

// Note: FQN_RE regex moved to language/navigation.rs

// Note: Error codes and cancelled_response imported from crate::lsp::protocol

// Note: ClientCapabilities imported from crate::lsp::state::document

/// LSP server that handles JSON-RPC communication
pub struct LspServer {
    /// Document contents indexed by URI
    pub(crate) documents: Arc<Mutex<HashMap<String, DocumentState>>>,
    /// Whether the `initialize` request has been received
    initialize_requested: AtomicBool,
    /// Whether the server is initialized
    initialized: AtomicBool,
    /// Server-owned coordinate authority, published only after initialize succeeds.
    pub(crate) position_encoding_session_context:
        Mutex<Option<lifecycle::position_encoding::PositionEncodingSessionContext>>,
    /// Whether shutdown was received (for LSP-compliant exit handling)
    shutdown_received: AtomicBool,
    /// What an `exit` notification ends: the process (stdio default) or only
    /// this connection (socket mode, #17331). Set once at construction.
    exit_policy: exit_policy::ExitPolicy,
    /// Woken when `exit` should end this connection's serve loop without
    /// terminating the process (socket mode, #17331). `notify_one` stores a
    /// permit, so a notify that races an ingress loop not yet parked on the
    /// select arm is never lost.
    connection_exit: Arc<tokio::sync::Notify>,
    /// Pending `window/logMessage` text to emit once the client has sent the
    /// `initialized` notification (notifications must not be sent before the
    /// initialize response is delivered). Currently used for the JetBrains
    /// dynamic-registration override notice (#4630).
    pub(crate) pending_startup_log: Arc<Mutex<Option<String>>>,
    /// Index coordinator for workspace-wide features with lifecycle management
    #[cfg(feature = "workspace")]
    pub(crate) index_coordinator: Option<Arc<IndexCoordinator>>,
    /// Symbol index for fast lookups
    symbol_index: Arc<Mutex<SymbolIndex>>,
    /// Server configuration
    pub(crate) config: Arc<Mutex<ServerConfig>>,
    /// Synchronized input reader
    reader: Arc<Mutex<Box<dyn BufRead + Send>>>,
    /// Outbound message sender (channel-based, decoupled from I/O).
    outbound: outbound::OutboundSender,
    /// Join handle for the outbound writer thread.
    ///
    /// `Drop` swaps `outbound` with a closed sender, drops the live sender to
    /// close the channel, then joins this thread so buffered bytes are flushed
    /// before the server is deallocated. The join resolves to the writer's
    /// terminal outcome; Drop records it as structured settlement evidence
    /// (#8402).
    outbound_writer_handle: Option<std::thread::JoinHandle<outbound::WriterTerminalOutcome>>,
    /// Client capabilities (behind mutex for interior mutability — written once during initialize)
    client_capabilities: Mutex<ClientCapabilities>,
    /// Root-input classification recorded by the most recent `initialize`
    /// request (#8161). `None` before the first initialize. Kept as a separate
    /// receipt from `client_capabilities.workspace_folders_support` so the
    /// client's advertised bit and the declared root input never merge into
    /// one derived boolean.
    initial_root_input: Mutex<Option<lifecycle::root_input::InitialRootInput>>,
    /// Cancelled request IDs
    cancelled: Arc<Mutex<HashSet<JsonRpcId>>>,
    /// Request IDs that are queued or executing in the async scheduler.
    ///
    /// This lets bounded cancellation-marker cleanup distinguish stale
    /// tombstones from cancellation signals that still belong to work the
    /// scheduler has not fully settled.
    pending_request_ids: Arc<Mutex<HashSet<JsonRpcId>>>,
    /// Workspace folders with full state representation
    ///
    /// This replaces the previous `Vec<String>` approach to support multi-root
    /// workspaces with per-folder configuration. The old string-based approach
    /// is maintained via `workspace_folder_uris()` for backward compatibility.
    workspace_folders: Arc<Mutex<Vec<WorkspaceFolderState>>>,
    /// Monotonic workspace-topology generation for folder transitions.
    pub(crate) workspace_topology_generation: Arc<AtomicU32>,
    /// False while folder membership and matching configuration are published.
    pub(crate) workspace_topology_stable: Arc<AtomicBool>,
    /// Monotonic configuration/ownership generation for diagnostic snapshots.
    pub(crate) workspace_identity_generation: Arc<AtomicU64>,
    /// Monotonic generation for dependency and environment facts derived from
    /// project metadata (#13640).
    ///
    /// Advanced once per coalesced watcher batch that actually refreshed at
    /// least one folder, so a burst of metadata writes is one observable
    /// refresh rather than one per event.
    pub(crate) dependency_facts_generation: Arc<AtomicU64>,
    /// Workspace folder URIs holding at least one metadata source that could
    /// not be read, whose previous facts are therefore retained rather than
    /// observed (#13640).
    ///
    /// A folder is marked only when a metadata file exists but cannot be read
    /// as text. An open buffer is *not* stale: its staged text is the
    /// authority, so buffer-derived facts are current. The marker is cleared
    /// by the next refresh in which every source resolves.
    pub(crate) stale_dependency_facts: Arc<Mutex<std::collections::BTreeSet<String>>>,

    /// Serializes a whole metadata refresh: buffer snapshot *and* apply.
    ///
    /// `refresh_project_metadata_facts` snapshots open-document text before
    /// taking `workspace_folders`, because taking `documents` inside the
    /// folder lock would invert the established `documents -> workspace_folders`
    /// order. That hoist leaves a gap: two concurrent refreshes (a watcher
    /// batch and a `didChange`, say) can snapshot in one order and apply in
    /// the other, letting an older buffer snapshot commit last and overwrite
    /// newer dependency facts until the next event.
    ///
    /// Holding this for the whole refresh closes that gap without nesting the
    /// two locks: it is always acquired *before* `documents` and
    /// `workspace_folders` and only by this one route, so it cannot
    /// participate in a cycle. A refresh that waits here then snapshots after
    /// the previous one has fully applied, so the last refresh to run always
    /// reads current buffer state.
    pub(crate) metadata_refresh_serialization: Arc<Mutex<()>>,
    /// Serializes workspace identity invalidation with diagnostic publication.
    pub(crate) workspace_identity_lock: Arc<Mutex<()>>,
    /// Project configuration discovered for an unregistered single-file document.
    single_file_project_config: Arc<Mutex<Option<perl_lsp_rs_core::config::ProjectConfig>>>,
    /// Generation for the retained single-file project configuration authority.
    single_file_project_config_generation: Arc<AtomicU64>,
    /// Root path for module resolution
    root_path: Arc<Mutex<Option<PathBuf>>>,
    /// `.perltidyrc` profile path discovered from the workspace root during
    /// initialization. `None` means discovery has not run or found nothing; an
    /// explicitly configured `perltidy_profile` always takes precedence over
    /// this value when building a formatter config. The discovered profile's
    /// scalar options are applied to the server config at initialize time (see
    /// `set_root_uri`); this field retains the path for the external adapter's
    /// `--profile` argument.
    discovered_perltidy_profile: Arc<Mutex<Option<String>>>,
    /// Advertised server capabilities
    advertised_features: Mutex<crate::protocol::capabilities::AdvertisedFeatures>,
    /// Canonical feature IDs emitted by the most recent initialize response.
    advertised_feature_ids: Mutex<Vec<&'static str>>,
    /// Accepted text-sync session contract plus the digest of the exact
    /// `InitializeResult` built from it (#9378). `None` until initialize is
    /// accepted; set exactly once, and never replaced or partially altered.
    /// The immutable contract is the single authority for the wire sync kind
    /// and position encoding — no other field may carry a competing value.
    text_sync_session: Mutex<Option<lifecycle::session_contract::AcceptedTextSyncSession>>,
    /// Client supports pull diagnostics
    client_supports_pull_diags: Arc<AtomicBool>,
    /// Workspace configuration for module resolution
    workspace_config: Arc<Mutex<WorkspaceConfig>>,
    /// Perl settings extracted from `initializationOptions` during initialize.
    /// Kept as a base config layer below `.perl-lsp.toml` and `workspace/configuration`.
    initialization_options_perl_settings: Arc<Mutex<Option<Value>>>,
    /// Most recent perl settings payload received via `workspace/didChangeConfiguration`.
    /// Replayed on top of merged project config by
    /// [`crate::runtime::lifecycle::workspace::load_and_apply_project_config`] so that
    /// tier-3 client values (documented as layered above TOML) survive a folder
    /// removal when the remaining folders have no `.perl-lsp.toml` to re-apply
    /// them, and so that project-owned fields are reset back to defaults before
    /// the merged TOML is applied (issue #15715).
    last_client_settings: Arc<Mutex<Option<Value>>>,
    /// Snapshot of `ServerConfig` captured after tier-1 (`initializationOptions`)
    /// is applied in [`super::workspace::handle_initialize`] and updated whenever
    /// tier-3 (`didChangeConfiguration`) arrives. Represents the
    /// `defaults + tier-1 + tier-3` baseline that survives
    /// `load_and_apply_project_config`'s per-call reset; without it, a
    /// removed folder's tier-2 contribution would persist on the server-global
    /// layer because `merged.apply_to_server_config` only writes present
    /// fields (issue #15715).
    server_config_baseline: Arc<Mutex<Option<perl_lsp_rs_core::config::ServerConfig>>>,
    /// Atomic counter for generating unique request IDs
    next_request_id: Arc<AtomicI32>,
    /// Pending workspace/configuration reverse requests keyed by request ID.
    pending_workspace_configuration_requests:
        Arc<Mutex<HashMap<ServerRequestId, PendingWorkspaceConfigurationRequest>>>,
    /// Active progress tokens for work done progress tracking
    progress_tokens: Arc<Mutex<HashSet<String>>>,
    /// Maps progress tokens to their originating request IDs for cancellation routing
    progress_token_to_request: Arc<Mutex<HashMap<String, JsonRpcId>>>,
    /// Refresh controller for debounced client refresh requests
    refresh_controller: refresh::RefreshController,
    /// Accepted-ticket push-diagnostics sink (#11673): per-URI record of the
    /// last committed `publishDiagnostics` ticket + monotonic sequence. The
    /// irreversible outbound enqueue for parser-triggered replacements/clears
    /// happens inside this sink's critical section -- see
    /// [`diagnostics_sink`].
    push_diagnostics_sink: diagnostics_sink::PushDiagnosticsSink,
    /// Ownership boundary for application background-worker execution
    /// lifetime, cancellation, join, and settlement (#10024).
    ///
    /// Owns the diagnostic publication debouncer, the off-lock async parse
    /// worker (#3396 Phase 3), and the file watcher change debouncer --
    /// each installed after Arc wrapping in `Scheduler::new` (production) or
    /// explicitly by tests that want to exercise the real async gap. A
    /// `None` worker slot means the synchronous fallback path is active --
    /// see `LspServer::install_default_parse_worker` and
    /// `handle_did_change_with_cancellation`. This does NOT own semantic
    /// readiness/currentness/publication state (`indexing_in_progress`,
    /// `indexing_rescan_pending`, `indexing_transition_lock`,
    /// `pending_index_task_count`, `parse_cancel_flags` stay below, per the
    /// #10024 hard boundary).
    runtime_services: runtime_services::RuntimeServices,
    /// Notebook document store (LSP 3.17)
    pub(crate) notebook_store: notebook::NotebookStore,
    /// Trace level set by client via $/setTrace (off, messages, verbose)
    trace_level: Arc<Mutex<String>>,
    /// Stream session manager for progressive inline completion.
    stream_session_manager: stream_session::StreamSessionManager,
    /// Session-keyed resolve-envelope authenticator owned by this connection
    /// (#8342). Constructed at the connection boundary with fresh
    /// process-random keys; taken and destroyed by the `shutdown` request so
    /// every old envelope becomes unverifiable. `None` after teardown.
    pub(crate) resolve_session_authenticator:
        Mutex<Option<perl_lsp_rs_core::protocol::resolve_envelope::SessionResolveAuthenticator>>,
    /// Runtime feature profile selected by launch arguments or compiled default.
    feature_profile: FeatureProfile,
    /// Runtime workload tuning (e2e mode, diagnostic scope, debounce, indexing gates).
    ///
    /// Resolved at construction by layering env vars and CLI args on top of the
    /// compiled defaults. The server treats this as read-only after construction.
    pub(crate) runtime_tuning: RuntimeTuning,
    /// Monotonic counter bumped every time `start_workspace_indexing` is
    /// called (before any internal guards). Lets tests observe whether
    /// the `initialized` gate fired, without needing to set up a real
    /// workspace on disk.
    pub(crate) workspace_indexing_invocation_count: Arc<std::sync::atomic::AtomicUsize>,
    /// Test-only routing key for the workspace readiness receipt observer.
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    pub(crate) readiness_receipt_observer_id: AtomicU64,
    /// Shared startup-readiness receipt updated by indexing and probe hooks.
    #[cfg(feature = "workspace")]
    pub(crate) workspace_readiness_receipt:
        Arc<Mutex<crate::runtime::readiness::WorkspaceReadinessReceipt>>,
    /// Test-only per-server barrier for deterministic pre-index probes.
    #[cfg(all(feature = "workspace", any(test, feature = "expose_lsp_test_api")))]
    pub(crate) workspace_indexing_start_gate:
        Arc<std::sync::Mutex<Option<crate::runtime::readiness::WorkspaceIndexingStartGate>>>,
    /// Cache of extracted POD documentation keyed by resolved file path.
    pod_cache: Arc<Mutex<HashMap<PathBuf, PodCacheEntry>>>,
    /// Last provider-local decision receipt by provider name.
    ///
    /// `perl.explainProviderDecision` can attach these transient per-server
    /// receipts when the caller does not provide a request-local receipt.
    pub(crate) provider_decision_traces: Arc<Mutex<HashMap<String, Value>>>,
    /// Most recent semantic-tokens result per document URI.
    ///
    /// Keyed by document URI, each entry records the `resultId` returned to the
    /// client and the flat encoded token data. This backs
    /// `textDocument/semanticTokens/full/delta`, which computes minimal edits
    /// against the previously returned result.
    pub(crate) semantic_tokens_cache: Arc<Mutex<HashMap<String, SemanticTokensCacheEntry>>>,
    /// Short-TTL cache for module prefix directory scans (issue #8514).
    ///
    /// Typing a multi-segment `use` prefix (e.g. `use Mojo::Cont|`) triggers a
    /// filesystem scan on every keystroke. This cache avoids repeated scans of the
    /// same subdirectory within the 1-second interactive typing burst window.
    ///
    /// Cache is runtime-owned (per-server instance) because `CompletionProvider`
    /// is reconstructed per request and cannot hold persistent state.
    pub(crate) module_scan_cache:
        Arc<perl_lsp_rs_core::providers::completion::module_scan_cache::ModuleCompletionScanCache>,
    /// Session-local negative cache for unresolvable module names (issue #18776).
    pub(crate) module_resolution_negative_cache:
        Arc<lifecycle::module_resolution::ModuleResolutionNegativeCache>,
    /// Per-document cache for compiler-backed `use lib` recovery paths.
    ///
    /// The legacy module resolver can be called by several request handlers;
    /// keep the HIR fallback runtime-owned so those handlers share its result.
    pub(crate) use_lib_hir_cache: Arc<Mutex<UseLibHirCache>>,
    /// Count of background workspace indexing tasks currently in flight.
    ///
    /// Incremented before spawning a background `index_file` task, decremented
    /// when it completes.  Used by tests to observe that indexing was detached
    /// from the synchronous handler (issue #2352).
    pub(crate) pending_index_task_count: Arc<std::sync::atomic::AtomicUsize>,
    /// Per-document cancellation flags for stale-parse cancellation.
    ///
    /// When `didChange` #2 arrives while `didChange` #1 is still parsing,
    /// setting the old flag to `true` interrupts the in-progress parse
    /// cooperatively (via `Parser::check_cancelled`).
    pub(crate) parse_cancel_flags: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    /// Explicit backing-file transitions observed for open documents (#8041).
    ///
    /// Keyed by normalized URI. An external filesystem event may change what
    /// backs an open document's path, but it must never replace the open
    /// buffer as the authoritative source. This map records the transition so
    /// `didSave`/`didClose` can complete the authority handoff
    /// deterministically instead of guessing from a fresh `path.exists()`.
    pub(crate) backing_file_transitions: Arc<Mutex<HashMap<String, BackingFileTransition>>>,
    /// Pull diagnostics orchestrator for coordinating diagnostic operations.
    pub(crate) pull_diagnostics_orchestrator: PullDiagnosticsOrchestrator,
    /// Guard that prevents concurrent workspace indexing scans.
    ///
    /// Set to `true` when `start_workspace_indexing` spawns a background thread,
    /// cleared to `false` when that thread completes (via RAII drop guard in all
    /// exit paths including panics).
    #[cfg(feature = "workspace")]
    indexing_in_progress: Arc<AtomicBool>,
    /// Set when a workspace-folder change arrives during an active scan.
    #[cfg(feature = "workspace")]
    indexing_rescan_pending: Arc<AtomicBool>,
    /// Serializes the active/pending indexing handoff at scan completion.
    indexing_transition_lock: Arc<Mutex<()>>,
    /// One-shot barrier used only by the workspace-transition race proof.
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    pub(crate) workspace_transition_test_gate:
        Arc<std::sync::Mutex<Option<WorkspaceTopologyTransitionGate>>>,
    /// Pause a deferred edit after preparation, before acquiring publication authority.
    #[cfg(all(test, feature = "workspace"))]
    live_index_prepared_gate:
        Arc<std::sync::Mutex<Option<crate::runtime::readiness::WorkspaceIndexingStartGate>>>,
    /// Test-only gate fired inside the startup scan's per-file commit
    /// critical section, after `indexing_transition_lock` is acquired
    /// (#13308).
    #[cfg(all(feature = "workspace", any(test, feature = "expose_lsp_test_api")))]
    indexing_commit_gate:
        Arc<std::sync::Mutex<Option<crate::runtime::readiness::WorkspaceIndexingStartGate>>>,
    /// One-shot, instance-owned observation for the next admitted unit-test scan.
    #[cfg(all(test, feature = "workspace"))]
    indexing_scan_observation:
        Arc<Mutex<Option<scan_gate_observation::ScanObservationRegistration>>>,
    /// One-time guard for the `window/showMessage` permission-denied warning.
    ///
    /// Set to `true` after the first permission-denied file is encountered during
    /// workspace indexing so the user is not spammed when multiple files are
    /// unreadable.  The per-file `textDocument/publishDiagnostics` is NOT gated
    /// by this flag — it repeats for every affected file.
    #[cfg(feature = "workspace")]
    permission_denied_shown: Arc<AtomicBool>,
    /// One-time guard for the `window/showMessage` workspace-root-undetected warning.
    ///
    /// Set to `true` after the first module resolution attempt when no workspace
    /// root is configured, so the user is warned once per server session rather
    /// than on every resolution call.  Uses an instance-level flag (not a
    /// process-level `Once`) so that each `LspServer` instance tracks its own
    /// session independently.
    pub(crate) root_undetected_shown: Arc<AtomicBool>,
    /// Whether the "this is a Perl core module, use hover instead" goto-definition
    /// notice has already been written to the output channel this session.
    ///
    /// Same shape and same reason as `root_undetected_shown`: goto-definition is a
    /// per-request action, so an unguarded notice repeats on every F12 over
    /// `use strict` and trains the user to ignore the channel. Instance-level
    /// rather than a process-level `Once`, so each `LspServer` session is its own
    /// window (#16551).
    pub(crate) core_module_notice_shown: Arc<AtomicBool>,
    /// Bounded pending/notified module identities and background scan capacity.
    pub(crate) module_ambiguity_notices:
        Arc<lifecycle::module_resolution::ModuleAmbiguityNoticeState>,
    #[cfg(test)]
    pub(crate) module_ambiguity_probe_gate:
        Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    /// Test-only subprocess runtime override for formatter construction.
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    pub(crate) formatter_runtime_override:
        Mutex<Option<std::sync::Arc<dyn perl_subprocess_runtime::SubprocessRuntime>>>,
    /// Typed, bounded dedup state for user-facing session warnings (#9769).
    ///
    /// Governs whether a repeated Perl::Critic, invalid-client-setting, or AI
    /// backend warning should be suppressed for the same reviewed subject.
    /// Retains only fixed-size fingerprint identities under an explicit
    /// per-family hard cap; it never holds semantic state and never
    /// influences configuration, diagnostics, provider, or readiness truth.
    pub(crate) session_warning_dedup: session_warning_dedup::SessionWarningDedupStore,
    /// Test-only hook invoked after push diagnostics capture their document
    /// snapshot and before the stale-generation guard decides whether to
    /// publish. This keeps concurrency boundary tests deterministic without
    /// adding production synchronization.
    #[cfg(test)]
    pub(crate) diagnostic_after_snapshot_hook: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Accepted-ticket document-symbol sink (#11674): per-URI record of the
    /// last committed local symbol ticket + monotonic sequence. The
    /// irreversible `symbol_index` replacement/clear for parser-triggered
    /// paths happens inside this sink's critical section -- see
    /// [`document_symbols_sink`]. The committed identity is also the anchor
    /// #6729's document-symbol result-ID row must consume.
    document_symbols_sink: document_symbols_sink::DocumentSymbolsSink,
    /// Accepted-ticket active-document parser readiness (#11675): one
    /// generation-owned state per open document, minted only when the exact
    /// accepted ticket plus every required core effect outcome is current.
    /// The `perl-lsp/active-document-ready` notification is a projection of
    /// this state -- see [`readiness`].
    pub(crate) active_document_readiness: readiness::ActiveDocumentParserReadiness,
    /// Test-only barrier between symbol extraction and the sink-boundary
    /// mutation (#11674 falsifiers).
    #[cfg(test)]
    document_symbols_before_commit_hook: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Test-only barrier inside the sink boundary: fires after the currency
    /// precheck passes and before the serialized install, so falsifiers can
    /// race the exact validation -> mutation window (#11674 review barrier).
    #[cfg(test)]
    document_symbols_before_install_hook: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Optional AI inline-completion backend.
    ///
    /// When `Some`, the `handle_inline_completion` handler will attempt
    /// AI-backed completions before falling back to deterministic rules.
    /// Set to `None` by default; a backend can be registered later.
    pub(crate) ai_inline_backend: Mutex<
        Option<Arc<dyn perl_lsp_rs_core::providers::inline_completion::InlineCompletionBackend>>,
    >,
    /// When `true`, eagerly maintain the per-document incremental parsing state
    /// (`incremental_doc` / `incremental_state`) inside the `didChange` mutation
    /// critical section.
    ///
    /// Defaults to `false`. The committed AST that every provider reads is always
    /// produced by the full parse; the incremental machinery does **not** feed
    /// that AST (see `docs`/#3396). Keeping it updated on every keystroke costs
    /// ~14x the full parse while contributing nothing to the read path, so it is
    /// opt-in: enable it only when exercising the (dormant) incremental fast-path
    /// itself. Toggling this changes neither the committed AST, parse errors,
    /// parent map, nor the stale-read generation semantics.
    #[cfg(feature = "incremental")]
    pub(crate) incremental_eager: AtomicBool,
}

#[derive(Clone)]
struct PodCacheEntry {
    modified: Option<std::time::SystemTime>,
    doc: perl_pod::PodDoc,
}

/// A cached semantic-tokens result, used to answer
/// `textDocument/semanticTokens/full/delta` requests.
#[derive(Clone)]
pub(crate) struct SemanticTokensCacheEntry {
    /// The `resultId` that was returned to the client for this result.
    pub(crate) result_id: String,
    /// The flat encoded token data (LSP groups of 5 `u32` per token).
    pub(crate) data: Vec<u32>,
}

#[cfg(any(test, feature = "expose_lsp_test_api"))]
/// Point-in-time counts for per-document memory pressure gauges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryStateSnapshot {
    /// Number of open documents in the LSP document store.
    pub documents: usize,
    /// Total bytes of source text held by open document state.
    pub open_text_bytes: usize,
    /// Number of per-document parse cancellation flags still retained.
    pub parse_cancel_flags: usize,
    /// Number of active inline-completion stream sessions.
    pub stream_sessions: usize,
    /// Number of background index tasks currently in flight.
    pub pending_index_tasks: usize,
    /// Number of cached POD documents.
    pub pod_cache_entries: usize,
}

#[cfg(any(test, feature = "expose_lsp_test_api"))]
/// Point-in-time counts for async runtime pressure gauges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePressureSnapshot {
    /// Number of background index tasks currently in flight.
    pub pending_index_tasks: usize,
    /// Number of unique file-watcher URIs waiting in the debounce window.
    pub file_watcher_pending_uris: usize,
    /// Number of file-watcher URIs currently inside a dispatched batch.
    ///
    /// Moving work from pending to active never reports zero total watcher
    /// pressure (#8064): during a long batch this stays non-zero while
    /// [`Self::file_watcher_pending_uris`] drains.
    pub file_watcher_active_subjects: usize,
    /// Number of unique diagnostic URIs waiting in the debounce window.
    pub diagnostic_debounce_pending_uris: usize,
    /// Number of workspace/configuration requests waiting for client replies.
    pub pending_workspace_configuration_requests: usize,
    /// Number of refresh timers currently inside their debounce window.
    pub refresh_debounce_active: usize,
    /// Number of active inline-completion stream sessions.
    pub active_stream_sessions: usize,
}

// SAFETY: LspServer is not auto-Send/Sync because DocumentState contains
// ParentMap which has `*const Node` raw pointers. However, these pointers
// are only accessed through the `documents: Arc<Mutex<...>>` field, which
// provides proper synchronization. All other fields are either atomic,
// behind Mutex/Arc, or inherently Send+Sync.
#[allow(unsafe_code)]
unsafe impl Send for LspServer {}
#[allow(unsafe_code)]
unsafe impl Sync for LspServer {}

// Note: DocumentState, ServerConfig, and normalize_package_separator are
// imported from crate::lsp::state::{document, config}

/// Explicit backing-file transition recorded for an open document (#8041).
///
/// The authoritative input for an open document is always its editor buffer.
/// External filesystem events may still change what backs the document's
/// path; this state records that transition so `didSave` and `didClose` can
/// complete the authority handoff deterministically:
///
/// - [`BackingFileTransition::Changed`] — disk bytes moved on while the
///   buffer stayed authoritative (watched CHANGED/CREATED was deliberately
///   not indexed). Close must reload the file from current disk under
///   closed-file authority; save re-coheres disk with the buffer.
/// - [`BackingFileTransition::Deleted`] — the backing file is gone. The
///   buffer keeps authority; save can recreate it, close removes the
///   remaining subject.
/// - [`BackingFileTransition::RenamedOrMoved`] — the backing path moved
///   to `new_uri` via a client file-operation notification. The buffer stays
///   bound to its original URI until client document lifecycle resolves the
///   handoff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BackingFileTransition {
    Changed,
    Deleted,
    RenamedOrMoved { new_uri: String },
}

/// See [`LspServer::backing_file_is_gone`]. Free-standing so deferred index
/// tasks can ask without holding the server.
pub(crate) fn backing_file_is_gone(
    transitions: &Mutex<HashMap<String, BackingFileTransition>>,
    normalized_uri: &str,
) -> bool {
    matches!(
        transitions.lock().get(normalized_uri),
        Some(BackingFileTransition::Deleted | BackingFileTransition::RenamedOrMoved { .. })
    )
}

// =========================================================================
// Core accessors and server lifecycle
// =========================================================================

#[allow(dead_code)]
impl LspServer {
    fn resolve_ai_api_key(
        ai_config: &perl_lsp_rs_core::config::AiCompletionConfig,
    ) -> Option<String> {
        Self::resolve_ai_api_key_with(ai_config, |name| {
            std::env::var(name).ok().filter(|value| !value.is_empty())
        })
    }

    fn resolve_ai_api_key_with<F>(
        ai_config: &perl_lsp_rs_core::config::AiCompletionConfig,
        mut read_env: F,
    ) -> Option<String>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let configured = read_env(&ai_config.api_key_env);
        if configured.is_some() {
            return configured;
        }

        // Compatibility fallback: many OpenAI-compatible clients (including Gemini CLI setups)
        // export provider-specific key names instead of OPENAI_API_KEY.
        const FALLBACK_API_KEY_ENVS: [&str; 2] = ["GEMINI_API_KEY", "GOOGLE_API_KEY"];
        FALLBACK_API_KEY_ENVS.iter().find_map(|name| read_env(name))
    }

    /// Active feature profile for this server instance.
    pub(crate) const fn feature_profile(&self) -> FeatureProfile {
        self.feature_profile
    }

    /// Active runtime tuning for this server instance.
    pub const fn runtime_tuning(&self) -> RuntimeTuning {
        self.runtime_tuning
    }

    /// Whether `initialized` should trigger an eager workspace-wide
    /// indexing scan. The default for normal editor sessions is `true`;
    /// e2e harness mode defaults to `false` so latency tests do not pay
    /// for indexing they will not consult. The user can override either
    /// way via `--eager-workspace-indexing` /
    /// `PERL_LSP_EAGER_WORKSPACE_INDEXING`.
    pub fn should_start_workspace_indexing(&self) -> bool {
        self.runtime_tuning.eager_workspace_indexing
    }

    /// Count of times `start_workspace_indexing` was invoked. Used by
    /// tests to assert the e2e startup gate fires (or doesn't). Never
    /// reset; monotonic for the lifetime of the server.
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    pub fn workspace_indexing_invocation_count(&self) -> usize {
        self.workspace_indexing_invocation_count.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Get the registered AI inline-completion backend, if any.
    ///
    /// Returns `None` when no backend has been registered (the default).
    /// The returned `Arc` is a cheap clone suitable for use outside the lock.
    pub(crate) fn ai_backend(
        &self,
    ) -> Option<Arc<dyn perl_lsp_rs_core::providers::inline_completion::InlineCompletionBackend>>
    {
        self.ai_inline_backend.lock().clone()
    }

    /// Notify the user once when AI completion authentication fails.
    ///
    /// The provider error is intentionally not included in the editor-facing
    /// message: provider responses may contain sensitive or noisy details.
    /// The detailed error remains available to the debug log at the call site.
    /// Suppression identity is the reviewed auth code alone, retained in the
    /// bounded session-warning dedup store (#9769) and cleared when a
    /// configuration notification starts a new user-visible session.
    pub(crate) fn notify_ai_auth_failure(&self) {
        let identity = session_warning_dedup::SessionWarningIdentity::subjectless(
            session_warning_dedup::SessionWarningCode::AiBackendAuthFailure,
        );
        // Decide + send + rollback under one family-lock hold (#9769): a
        // concurrent auth failure must never suppress against an identity
        // whose send has not succeeded yet.
        let decision = self.session_warning_dedup.emit_once_with(
            session_warning_dedup::SessionWarningFamily::AiBackend,
            identity,
            || {
                self.show_message(
                    MessageType::Warning,
                    "AI inline completion authentication failed. Check the configured API key and provider settings.",
                )
                .is_ok()
            },
        );
        if !matches!(decision, session_warning_dedup::SessionWarningDecision::Suppress) {
            tracing::debug!(?decision, "AI auth failure warning emission decided");
        }
    }

    /// Notify the user once per session when the explicitly requested external
    /// `perlcritic` analyzer is unavailable and the built-in fallback analyzer
    /// ran instead.
    ///
    /// The built-in analyzer applies a different rule set from external
    /// `perlcritic`; before #16550 that fallback was silent and the command
    /// result even labeled it with the native engine's `analyzerUsed` value,
    /// so a client could not tell which rule set produced the verdict. The
    /// wording and install remediation stay here; suppression identity is the
    /// subjectless critic code (the condition is environment-global for the
    /// session), retained in the bounded session-warning dedup store (#9769)
    /// under the dedicated availability family: the subject is the
    /// environment's engine availability, not a critic setting, so a
    /// critic-configuration transition's `clear_family(Critic)` must not
    /// resurrect this once-per-session warning (#16550 review).
    pub(crate) fn notify_critic_external_unavailable(&self) {
        let identity = session_warning_dedup::SessionWarningIdentity::subjectless(
            session_warning_dedup::SessionWarningCode::CriticExternalUnavailable,
        );
        // Decide + send + rollback under one family-lock hold (#9769), the
        // same guarded emission the AI auth failure path uses.
        let decision = self.session_warning_dedup.emit_once_with(
            session_warning_dedup::SessionWarningFamily::CriticEngineAvailability,
            identity,
            || {
                self.show_message(
                    MessageType::Warning,
                    "perlcritic not found on PATH; Perl LSP used its built-in fallback \
                     analyzer. Install with `cpanm Perl::Critic`.",
                )
                .is_ok()
            },
        );
        if !matches!(decision, session_warning_dedup::SessionWarningDecision::Suppress) {
            tracing::debug!(?decision, "critic fallback warning emission decided");
        }
    }

    /// Runtime feature gate for the internal next-edit scaffold.
    ///
    /// Structurally default-off (#8311): the next-edit setting is no longer
    /// public configuration and no editor-visible next-edit provider is
    /// registered, so the runtime gate has no enabling input. Legacy
    /// `nextEdit` configuration payloads are ignored with a bounded
    /// deprecation reason by the config layer and can never report ready or
    /// enabled. Dev harnesses exercise the explicit gate directly against the
    /// provider (xtask `semantic-inline-next-edit`), never through this path.
    pub(crate) fn next_edit_feature_gate(
        &self,
    ) -> perl_lsp_rs_core::providers::inline_completion::NextEditFeatureGate {
        perl_lsp_rs_core::providers::inline_completion::NextEditFeatureGate::default()
    }

    /// Evaluate the next-edit scaffold against runtime configuration.
    ///
    /// The returned response is a boundary proof only; it never produces
    /// editor-visible suggestions until a future provider is deliberately wired.
    pub(crate) fn next_edit_scaffold_response(
        &self,
        context: perl_lsp_rs_core::providers::inline_completion::PreparedInlineCompletionContext,
    ) -> perl_lsp_rs_core::providers::inline_completion::NextEditResponse {
        let mut request =
            perl_lsp_rs_core::providers::inline_completion::NextEditRequest::receipt_only(context);
        request.gate = self.next_edit_feature_gate();
        perl_lsp_rs_core::providers::inline_completion::NextEditProvider.suggest(&request)
    }

    /// Refresh the AI inline-completion backend based on current configuration.
    ///
    /// Construction requires BOTH an effective enabled flag and an accepted
    /// [`perl_lsp_rs_core::config::AiActivationAuthority::TrustedUserOperator`]
    /// activation (#4997): a raw `ai_completion.enabled` bit alone is not
    /// authority, because generic client channels could previously reach it.
    /// When the API key environment variable resolves to a non-empty string,
    /// constructs an `OpenAiProvider` and stores it. Otherwise clears the
    /// backend to `None`, disabling AI completions.
    ///
    /// No production channel currently admits trusted activation (the
    /// server-owned operator adapter is #10817), so remote construction fails
    /// closed in production; tests admit activation through
    /// `AiCompletionConfig::admit_trusted_user_operator_activation`.
    ///
    /// Called during initialization (after project config is loaded) and on every
    /// `didChangeConfiguration` notification that touches the `aiCompletion` section.
    #[cfg(not(feature = "ai-provider"))]
    pub(crate) fn refresh_ai_backend(&self) {
        // Slim build: the AI provider stack (TLS closure) is not compiled in,
        // so the backend stays disabled regardless of configuration.
        *self.ai_inline_backend.lock() = None;
    }

    #[cfg(feature = "ai-provider")]
    pub(crate) fn refresh_ai_backend(&self) {
        let ai_config = self.config.lock().ai_completion.clone();

        let trusted_activation = matches!(
            ai_config.activation_authority,
            perl_lsp_rs_core::config::AiActivationAuthority::TrustedUserOperator
        );
        if !ai_config.enabled || !trusted_activation {
            *self.ai_inline_backend.lock() = None;
            return;
        }

        // Resolve API key from configured env var with compatibility aliases for
        // common OpenAI-compatible providers.
        let Some(api_key) = Self::resolve_ai_api_key(&ai_config) else {
            tracing::warn!(env_var = %ai_config.api_key_env, "AI completion enabled but API key env var is empty or unset");
            *self.ai_inline_backend.lock() = None;
            return;
        };

        let provider_config = Self::ai_provider_config(&ai_config, api_key);

        // The token bucket is the requests-per-second control. Its burst is a
        // refill allowance, NOT a concurrency ceiling: a token is consumed at
        // dispatch and never returned, so burst alone cannot bound how many
        // requests are simultaneously active. `maxInflight` is enforced by the
        // provider's InflightGate above. The allowance is left at its
        // historical value so this change does not alter rate-limit behavior.
        let rate_limit_burst = ai_config.max_inflight.max(1);
        let limiter = Arc::new(perl_lsp_rs_core::providers::ai::RateLimiter::new(
            ai_config.rate_limit_rps,
            rate_limit_burst,
        ));

        let provider =
            perl_lsp_rs_core::providers::ai::OpenAiProvider::new(provider_config, limiter);
        *self.ai_inline_backend.lock() = Some(Arc::new(provider));

        tracing::info!(endpoint = %ai_config.endpoint, model = %ai_config.model, "AI inline completion backend configured");
    }

    /// Translate the workspace AI configuration into the provider's own config.
    ///
    /// Split out of [`Self::refresh_ai_backend`] so the field-by-field
    /// translation is directly testable. The live-concurrency ceiling (`#8300`)
    /// is the reason: it is a single assignment, and dropping it would silently
    /// restore the original defect — the provider would fall back to
    /// `OpenAiConfig::new`'s default of 1 while the configured value still
    /// reached only the rate limiter. Nothing observable at the LSP boundary
    /// would change, because the backend is installed behind a trait object
    /// with no way to read the gate back, so the omission would not fail a
    /// test.
    ///
    /// Activation authority, credential resolution, and backend lifetime are
    /// not this function's concern — see [`Self::refresh_ai_backend`], which
    /// decides whether a provider may be constructed at all before calling
    /// this.
    #[cfg(feature = "ai-provider")]
    pub(crate) fn ai_provider_config(
        ai_config: &perl_lsp_rs_core::config::AiCompletionConfig,
        api_key: String,
    ) -> perl_lsp_rs_core::providers::ai::OpenAiConfig {
        let mut provider_config = perl_lsp_rs_core::providers::ai::OpenAiConfig::new(
            ai_config.endpoint.clone(),
            ai_config.model.clone(),
            api_key,
            ai_config.timeout_ms,
        );
        provider_config.api_key_header = ai_config.api_key_header.clone();
        provider_config.api_key_prefix = ai_config.api_key_prefix.clone();
        provider_config.local_model_mode = ai_config.local_model_mode;
        // Live concurrency ceiling. The provider builds its gate from this, so
        // the gate's lifetime is this backend generation's (#8300).
        provider_config.max_inflight = ai_config.max_inflight;
        provider_config
    }

    /// Get the subprocess runtime for external tool execution (perltidy, perlcritic).
    ///
    /// Returns a new `OsSubprocessRuntime` for executing external processes.
    /// This is used by formatting and linting providers.
    pub fn subprocess_runtime(&self) -> perl_lsp_rs_core::tooling::OsSubprocessRuntime {
        perl_lsp_rs_core::tooling::OsSubprocessRuntime::new()
    }

    /// Cancel any in-progress parse for `uri` and return a fresh token.
    ///
    /// Sets the previous flag to `true` (interrupting the in-flight parse),
    /// inserts a new `false` flag, and returns an `Arc` clone of the new flag
    /// for the caller to pass to `Parser::new_with_cancellation`.
    pub(crate) fn new_parse_token(&self, uri: &str) -> Arc<AtomicBool> {
        let mut flags = self.parse_cancel_flags.lock();
        if let Some(old) = flags.get(uri) {
            old.store(true, Ordering::Release);
        }
        let new_flag = Arc::new(AtomicBool::new(false));
        flags.insert(uri.to_string(), Arc::clone(&new_flag));
        new_flag
    }

    /// Access the stream session manager for progressive inline completion.
    pub(crate) fn stream_sessions(&self) -> &stream_session::StreamSessionManager {
        &self.stream_session_manager
    }

    pub(crate) fn uri_key_variants(uri: &str) -> Vec<String> {
        fn push_unique(keys: &mut Vec<String>, key: String) {
            if !keys.iter().any(|existing| existing == &key) {
                keys.push(key);
            }
        }

        fn push_windows_drive_case_variant(keys: &mut Vec<String>, key: &str) {
            for prefix in ["file:///", "file://localhost/"] {
                let prefix_len = prefix.len();
                let bytes = key.as_bytes();
                if bytes.len() <= prefix_len + 2
                    || !key.starts_with(prefix)
                    || bytes[prefix_len + 1] != b':'
                    || bytes[prefix_len + 2] != b'/'
                    || !bytes[prefix_len].is_ascii_alphabetic()
                {
                    continue;
                }

                let current = char::from(bytes[prefix_len]);
                let toggled = if current.is_ascii_lowercase() {
                    current.to_ascii_uppercase()
                } else {
                    current.to_ascii_lowercase()
                };
                let mut variant = key.to_string();
                variant.replace_range(prefix_len..=prefix_len, &toggled.to_string());
                push_unique(keys, variant);
            }
        }

        let mut uri_keys = Vec::new();
        push_unique(&mut uri_keys, uri.to_string());
        push_unique(&mut uri_keys, perl_uri::uri_key(uri));

        if let Some(path) = source_path_from_uri(uri)
            && let Ok(file_url) = url::Url::from_file_path(&path)
        {
            let file_uri = file_url.to_string();
            push_unique(&mut uri_keys, file_uri.clone());
            push_unique(&mut uri_keys, perl_uri::uri_key(&file_uri));
        }

        for key in uri_keys.clone() {
            push_windows_drive_case_variant(&mut uri_keys, &key);
        }

        uri_keys
    }

    /// Whether any URI spelling variant of `uri` is present in a raw open
    /// documents map.
    ///
    /// Shared by `document_is_open` and contexts that hold the `documents`
    /// handle without an `LspServer` — the indexing thread's reclassification
    /// authority must apply the same open-buffer denominator as the watcher
    /// seams (#14186).
    pub(crate) fn documents_open_in(documents: &HashMap<String, DocumentState>, uri: &str) -> bool {
        Self::uri_key_variants(uri).iter().any(|key| documents.contains_key(key))
    }

    /// Whether a document is currently open for `uri`.
    ///
    /// Resolves through the filesystem-aware denominator shared with
    /// backing-transition recording ([`Self::uri_key_variants`]): percent-
    /// encoded or otherwise equivalent spellings of the same physical path
    /// (`uri_to_fs_path` identity) must observe the open document even though
    /// `DocumentStore::uri_key` preserves percent-encoded path triplets.
    pub(crate) fn document_is_open(&self, uri: &str) -> bool {
        let documents = self.documents.lock();
        Self::documents_open_in(&documents, uri)
    }

    /// Record (or overwrite) the backing-file transition for an open
    /// document's URI.
    ///
    /// The marker lands under every filesystem-equivalent key so the
    /// save/close handoff finds it through whichever spelling the open
    /// document was registered under. Overwriting is deliberate: a later
    /// event supersedes earlier ones (delete followed by external recreate
    /// degrades to ``Changed``, whose close-time reload reads whatever
    /// currently exists).
    pub(crate) fn record_backing_file_transition(
        &self,
        uri: &str,
        transition: BackingFileTransition,
    ) {
        let mut transitions = self.backing_file_transitions.lock();
        for key in Self::uri_key_variants(uri) {
            transitions.insert(key, transition.clone());
        }
    }

    /// Whether the file behind the open document `uri` was deleted or moved
    /// away and has not come back.
    ///
    /// Such a document stays editable, but it is no longer part of the
    /// project: it has no workspace-index entry, and none is owed (#19852).
    pub(crate) fn backing_file_is_gone(&self, uri: &str) -> bool {
        backing_file_is_gone(&self.backing_file_transitions, &self.normalize_uri_key(uri))
    }

    /// Record that the file behind the open document `uri` was created or
    /// changed on disk.
    ///
    /// Deletion removed the document's index entry. When the file is back, the
    /// buffer has to be indexed again here: neither an edit nor a save need
    /// follow. A create or change event that was debounced past the deletion
    /// describes a file that no longer exists, and is ignored.
    pub(crate) fn record_open_document_disk_change(&self, uri: &str) {
        let was_gone = self.backing_file_is_gone(uri);
        if was_gone && !source_path_from_uri(uri).is_some_and(|path| path.is_file()) {
            return;
        }
        self.record_backing_file_transition(uri, BackingFileTransition::Changed);
        #[cfg(all(feature = "workspace", not(target_arch = "wasm32")))]
        if was_gone {
            self.reindex_open_buffer(uri);
        }
    }

    /// Take the pending backing-file transition for `uri`, if any.
    ///
    /// Taking consumes the record: each transition is resolved exactly once
    /// by `didSave`/`didClose` so stale markers cannot leak into a successor
    /// session. All filesystem-equivalent keys are swept together so one
    /// consume cannot leave alias-spelled duplicates behind.
    pub(crate) fn take_backing_file_transition(&self, uri: &str) -> Option<BackingFileTransition> {
        let keys = Self::uri_key_variants(uri);
        let mut transitions = self.backing_file_transitions.lock();
        let taken = keys.iter().find_map(|key| transitions.remove(key));
        for key in &keys {
            transitions.remove(key);
        }
        taken
    }

    /// Evict open-document session state for a URI without deleting workspace
    /// index entries for the file on disk.
    ///
    /// `textDocument/didClose` means the editor closed its buffer; it does not
    /// mean the source file was deleted from the workspace. Sweep both raw and
    /// normalized keys so URI spelling differences do not retain per-document
    /// caches after close.
    pub(crate) fn evict_open_document_session_state(&self, uri: &str) {
        let uri_keys = Self::uri_key_variants(uri);
        self.evict_use_lib_hir_cache(uri);

        for key in &uri_keys {
            self.stream_sessions().cancel_for_uri(key);
            self.clear_document_symbols(key);
            // A closed document has no live readiness claim (#11675).
            self.remove_active_document_readiness(key);
        }

        {
            let mut cache = self.semantic_tokens_cache.lock();
            for key in &uri_keys {
                cache.remove(key);
            }
        }

        {
            let mut documents = self.documents.lock();
            for key in &uri_keys {
                if let Some(doc) = documents.remove(key) {
                    doc.generation.store(u32::MAX, Ordering::Release);
                }
            }
        }

        {
            let mut flags = self.parse_cancel_flags.lock();
            for key in &uri_keys {
                if let Some(flag) = flags.remove(key) {
                    flag.store(true, Ordering::Release);
                }
            }
        }

        for key in &uri_keys {
            if let Some(path) = source_path_from_uri(key) {
                self.pod_cache.lock().remove(&path);
            }
        }
    }

    /// Evict all state for a file that no longer exists in the workspace.
    ///
    /// Open-buffer authority (#8041): when a document is still open for
    /// `uri`, this removes only backing-file-derived state (workspace index
    /// entries and path-keyed caches) and records an explicit
    /// [`BackingFileTransition::Deleted`] so save/close can complete the
    /// handoff. The open document, its text, client version, generation, and
    /// session caches stay untouched — a watched disk deletion must not evict
    /// unsaved editor source.
    pub(crate) fn evict_deleted_file_state(&self, uri: &str) {
        let uri_keys = Self::uri_key_variants(uri);
        // Removing the entries and recording why they are missing is one step
        // to a deferred index commit, which takes this lock and then checks
        // for the record. Otherwise it could restore what was just removed.
        #[cfg(feature = "workspace")]
        let transition = self.indexing_transition_lock.lock();
        #[cfg(feature = "workspace")]
        if let Some(coordinator) = self.coordinator() {
            for key in &uri_keys {
                coordinator.index().remove_file(key);
            }
            // Catch-all watcher/file-operation contract (#13308, #14186
            // review): a deleted directory URI must also evict every indexed
            // descendant; the exact-URI eviction above cannot reach them.
            // Open descendants record the same Deleted backing handoff as
            // this exact-URI seam (#14074 review).
            self.evict_index_descendants(uri, None);
        }

        if self.document_is_open(uri) {
            self.record_backing_file_transition(uri, BackingFileTransition::Deleted);
            for key in &uri_keys {
                if let Some(path) = source_path_from_uri(key) {
                    self.pod_cache.lock().remove(&path);
                }
            }
            tracing::debug!(
                uri,
                "backing file deleted while document open; open buffer remains authoritative (#8041)"
            );
            return;
        }
        #[cfg(feature = "workspace")]
        drop(transition);

        self.evict_open_document_session_state(uri);
    }

    /// Evict open-document state and workspace index state for a removed folder.
    pub(crate) fn evict_workspace_folder_state(&self, folder_uri: &str) {
        // Metadata staleness is folder-scoped, so it is evicted here rather
        // than at the one current call site: this is the single place that
        // owns folder eviction, so a future remover cannot miss it (#13640).
        // Without this the set grows across add/remove cycles and a folder
        // re-added under the same URI inherits the previous incarnation's
        // stale flag even when its disk state is fresh.
        self.stale_dependency_facts.lock().remove(folder_uri);

        let folder_keys = Self::uri_key_variants(folder_uri);
        let docs_to_evict = {
            let documents = self.documents.lock();
            documents
                .keys()
                .filter(|doc_uri| {
                    folder_keys.iter().any(|folder_key| doc_uri.starts_with(folder_key))
                })
                .cloned()
                .collect::<Vec<_>>()
        };

        for doc_uri in docs_to_evict {
            tracing::debug!(uri = %doc_uri, "Evicting document from removed workspace");
            self.evict_open_document_session_state(&doc_uri);
        }

        #[cfg(feature = "workspace")]
        if let Some(coordinator) = self.coordinator() {
            for folder_key in &folder_keys {
                coordinator.index().remove_folder(folder_key);
            }
        }
    }

    /// Capture test/debug counters for retained per-document state.
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    pub fn memory_state_snapshot(&self) -> MemoryStateSnapshot {
        let documents = self.documents.lock();
        let open_text_bytes = documents.values().map(|doc| doc.text.len()).sum();
        let document_count = documents.len();
        drop(documents);

        MemoryStateSnapshot {
            documents: document_count,
            open_text_bytes,
            parse_cancel_flags: self.parse_cancel_flags.lock().len(),
            stream_sessions: self.stream_sessions().len(),
            pending_index_tasks: self.pending_index_task_count.load(Ordering::SeqCst),
            pod_cache_entries: self.pod_cache.lock().len(),
        }
    }

    /// Whether a diagnostic debouncer is currently installed, forwarded to
    /// the `RuntimeServices` owner that holds the slot (#10024). Replaces the
    /// direct `self.diagnostic_debouncer` field read this refactor removed.
    #[cfg(test)]
    pub(crate) fn diagnostic_debouncer_is_installed(&self) -> bool {
        self.runtime_services.diagnostic_debouncer_is_installed()
    }

    /// Capture test/debug counters for async task and debounce pressure.
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    pub fn runtime_pressure_snapshot(&self) -> RuntimePressureSnapshot {
        let diagnostic_debounce_pending_uris =
            self.runtime_services.diagnostic_debounce_pending_uris();
        let watcher_pressure = self.runtime_services.file_watcher_pressure();
        let file_watcher_pending_uris = watcher_pressure.as_ref().map_or(0, |p| p.pending_subjects);

        RuntimePressureSnapshot {
            pending_index_tasks: self.pending_index_task_count.load(Ordering::SeqCst),
            file_watcher_pending_uris,
            file_watcher_active_subjects: watcher_pressure
                .as_ref()
                .map_or(0, |p| p.active_subjects),
            diagnostic_debounce_pending_uris,
            pending_workspace_configuration_requests: self
                .pending_workspace_configuration_requests
                .lock()
                .len(),
            refresh_debounce_active: self.refresh_controller.debounce_active_count(),
            active_stream_sessions: self.stream_sessions().len(),
        }
    }

    // =========================================================================
    // Workspace folder helpers
    // =========================================================================

    /// Find the workspace folder containing a document URI.
    ///
    /// Returns the most-specific (deepest) workspace folder whose URI is a
    /// prefix of the document URI. Returns `None` if no workspace folder
    /// contains the document. See `best_workspace_folder_for_doc` for the
    /// rationale for preferring deepest over first-match.
    #[must_use]
    pub fn folder_for_doc_uri(&self, doc_uri: &str) -> Option<WorkspaceFolderState> {
        let folders = self.workspace_folders.lock();
        best_workspace_folder_for_doc(&folders, doc_uri).cloned()
    }

    /// Get the effective workspace config for a document's folder.
    ///
    /// Returns the effective workspace configuration for the most-specific
    /// (deepest) folder containing the document, or `None` if the document is
    /// not in any workspace folder.
    #[must_use]
    pub fn config_for_doc(
        &self,
        doc_uri: &str,
    ) -> Option<perl_lsp_rs_core::config::WorkspaceConfig> {
        let folders = self.workspace_folders.lock();
        best_workspace_folder_for_doc(&folders, doc_uri)
            .map(|folder| folder.effective_workspace_config.clone())
    }

    pub(crate) fn declared_dependency_for_doc(
        &self,
        doc_uri: &str,
        module_name: &str,
    ) -> Option<perl_lsp_rs_core::config::DeclaredDependency> {
        let config =
            self.config_for_doc(doc_uri).unwrap_or_else(|| self.workspace_config.lock().clone());
        config.declared_dependencies.into_iter().find(|dependency| dependency.module == module_name)
    }

    pub(crate) fn declared_dependency_summary(
        dependency: &perl_lsp_rs_core::config::DeclaredDependency,
    ) -> String {
        let mut summary = format!("declared in {}", dependency.source.display_name());
        if !dependency.kind.is_empty() {
            if let Some(version) =
                dependency.version.as_deref().filter(|version| !version.is_empty())
            {
                summary.push_str(&format!(" ({} {})", dependency.kind, version));
            } else {
                summary.push_str(&format!(" ({})", dependency.kind));
            }
        }
        summary
    }

    /// Get all include paths for a document (from its folder and others).
    ///
    /// Returns a vector of resolved absolute include paths from all workspace folders,
    /// with the current folder's paths first. Merges `PERL5LIB` entries according to
    /// each folder's `use_perl5lib` / `perl5lib_precedence` settings so that module
    /// resolution and diagnostics agree on which paths are searchable.
    #[must_use]
    pub fn include_paths_for_doc(&self, doc_uri: &str) -> Vec<std::path::PathBuf> {
        let perl5lib_paths = std::env::var("PERL5LIB")
            .map(|v| perl_lsp_rs_core::config::WorkspaceConfig::parse_perl5lib(&v))
            .unwrap_or_default();

        let mut paths = Vec::new();
        let folders = self.workspace_folders.lock();

        // Resolve one effective include path string to an absolute PathBuf.
        let resolve_one = |include_path: &str, folder: &WorkspaceFolderState| -> PathBuf {
            if std::path::Path::new(include_path).is_absolute() {
                PathBuf::from(include_path)
            } else if let Some(folder_path) = workspace_folder_path(folder) {
                folder_path.join(include_path)
            } else {
                PathBuf::from(include_path)
            }
        };

        // Add the most-specific (deepest) matching folder's paths first
        // (effective_include_paths merges PERL5LIB).
        let best = best_workspace_folder_for_doc(&folders, doc_uri);
        if let Some(current_folder) = best {
            let effective =
                current_folder.effective_workspace_config.effective_include_paths(&perl5lib_paths);
            for include_path in &effective {
                let resolved = resolve_one(include_path, current_folder);
                if !paths.contains(&resolved) {
                    paths.push(resolved);
                }
            }
        }

        // Add other folders' include paths. Skip only the best folder so that
        // outer folders in a nested workspace contribute as fallback roots.
        for folder in folders.iter() {
            if best.is_some_and(|b| b.uri == folder.uri) {
                continue;
            }
            let effective =
                folder.effective_workspace_config.effective_include_paths(&perl5lib_paths);
            for include_path in &effective {
                let resolved = resolve_one(include_path, folder);
                if !paths.contains(&resolved) {
                    paths.push(resolved);
                }
            }
        }

        paths
    }

    /// Get ordered search scopes for a document (current folder first, then others).
    ///
    /// Returns a vector of workspace folders ordered by relevance:
    /// 1. The folder containing the document (if any)
    /// 2. All other workspace folders
    ///
    /// This ordering is useful for module resolution and symbol search operations
    /// where the current folder should take precedence.
    #[must_use]
    pub fn search_scopes_for_doc(&self, doc_uri: &str) -> Vec<WorkspaceFolderState> {
        let folders = self.workspace_folders.lock();
        if let Some(current_folder) = best_workspace_folder_for_doc(&folders, doc_uri) {
            let mut scopes = vec![current_folder.clone()];
            for folder in folders.iter() {
                if folder.uri != current_folder.uri {
                    scopes.push(folder.clone());
                }
            }
            scopes
        } else {
            folders.iter().cloned().collect()
        }
    }

    /// Build resolution context for a document.
    ///
    /// Creates a unified resolution context with ordered search scopes:
    /// 1. Current document's workspace folder (first)
    /// 2. Other workspace folders, in registration order
    ///
    /// If no document URI is provided, uses all folders in registration order.
    #[must_use]
    pub fn build_resolution_context(
        &self,
        doc_uri: Option<&str>,
    ) -> crate::runtime::lifecycle::module_resolution::ResolutionContext {
        use crate::runtime::lifecycle::module_resolution::{ResolutionContext, ResolutionScope};

        let mut search_scopes = Vec::new();

        if let Some(uri) = doc_uri {
            // Get ordered search scopes for this document
            let folder_scopes = self.search_scopes_for_doc(uri);

            for folder in folder_scopes {
                let scope = ResolutionScope {
                    folder_uri: folder.uri.clone(),
                    include_paths: folder.effective_workspace_config.include_paths.clone(),
                    use_system_inc: folder.effective_workspace_config.use_system_inc,
                };
                search_scopes.push(scope);
            }
        } else {
            // No document context - use all folders in registration order
            let folders = self.workspace_folders.lock();
            for folder in folders.iter() {
                let scope = ResolutionScope {
                    folder_uri: folder.uri.clone(),
                    include_paths: folder.effective_workspace_config.include_paths.clone(),
                    use_system_inc: folder.effective_workspace_config.use_system_inc,
                };
                search_scopes.push(scope);
            }
        }

        ResolutionContext { doc_uri: doc_uri.map(|u| u.to_string()), search_scopes }
    }

    /// Get all workspace folder URIs (for backward compatibility).
    ///
    /// This method provides compatibility with code that expects a simple list
    /// of URI strings rather than the full `WorkspaceFolderState` objects.
    #[must_use]
    pub fn workspace_folder_uris(&self) -> Vec<String> {
        self.workspace_folders.lock().iter().map(|f| f.uri.clone()).collect()
    }

    /// Get all workspace folders as a cloned vector.
    ///
    /// This is useful for operations that need to work with all folders
    /// without holding the lock for an extended period.
    #[must_use]
    pub fn all_workspace_folders(&self) -> Vec<WorkspaceFolderState> {
        self.workspace_folders.lock().clone()
    }

    /// Get the number of workspace folders.
    #[must_use]
    pub fn workspace_folder_count(&self) -> usize {
        self.workspace_folders.lock().len()
    }

    /// Send a notification to the client via the outbound channel.
    ///
    /// Delegates through the `OutboundSink` trait so that the same code path
    /// works with both the production `OutboundSender` and test `RecordingSink`
    /// (#5015 PR-3).
    fn notify(&self, method: &str, params: Value) -> io::Result<()> {
        self.outbound_sink().send_notification(method, params)
    }

    /// Returns a reference to the outbound sink trait object.
    ///
    /// This enables handlers to accept `&dyn OutboundSink` for testability
    /// without needing access to the full `LspServer` (#5015 PR-3).
    pub(crate) fn outbound_sink(&self) -> &dyn OutboundSink {
        &self.outbound
    }

    /// Acquire a lock on the documents map
    ///
    /// This helper centralizes lock acquisition behavior. parking_lot locks
    /// cannot be poisoned, so this always succeeds (or blocks until available).
    #[inline]
    pub(crate) fn documents_guard(
        &self,
    ) -> parking_lot::MutexGuard<'_, HashMap<String, DocumentState>> {
        self.documents.lock()
    }

    /// Create a lightweight snapshot of all document URIs and text content
    ///
    /// This method minimizes lock hold time by copying only the URI and text
    /// fields needed for scan-heavy operations (regex searches, text-based
    /// fallbacks). The lock is released immediately after the snapshot is
    /// created, allowing other operations to proceed while scanning.
    ///
    /// ## Performance Characteristics
    /// - Lock hold time: O(n) where n is the number of documents (just cloning strings)
    /// - Memory usage: ~1x total text size (only text is cloned, not AST/rope)
    /// - Use case: Text-based reference searches, regex scans across workspace
    #[inline]
    pub(crate) fn documents_text_snapshot(&self) -> Vec<(String, String)> {
        let docs = self.documents_guard();
        docs.iter().map(|(k, v)| (k.clone(), v.text_arc.to_string())).collect()
    }

    /// Create a snapshot for scan operations that may need AST access
    ///
    /// This method provides a more comprehensive snapshot that includes the
    /// AST reference (as Arc clone) in addition to URI and text. This allows
    /// scan-heavy operations to work with both text and AST without holding
    /// the documents lock during CPU-intensive work.
    ///
    /// ## Performance Characteristics
    /// - Lock hold time: O(n) where n is the number of documents
    /// - Memory usage: ~1x text size + Arc refs (AST is shared, not cloned)
    /// - Use case: Code lens resolve, reference counting across workspace
    #[inline]
    pub(crate) fn documents_scan_snapshot(&self) -> Vec<DocumentScanView> {
        let docs = self.documents_guard();
        docs.iter()
            .map(|(k, v)| DocumentScanView {
                uri: k.clone(),
                text: v.text_arc.to_string(),
                ast: v.current_parsed().and_then(|p| p.ast().cloned()),
            })
            .collect()
    }

    /// Get the index coordinator for lifecycle-aware index access
    ///
    /// Returns a reference to the IndexCoordinator, which provides:
    /// - `state()`: Lock-free check of current index state (Building/Ready/Degraded)
    /// - `index()`: Access to underlying WorkspaceIndex for queries
    /// - `notify_change(uri)`: Notify of file change (tracks parse storm)
    /// - `notify_parse_complete(uri)`: Notify parse done (may trigger recovery)
    /// - `query(full, partial)`: Automatic dispatch based on state
    ///
    /// ## Usage Pattern
    /// ```rust,ignore
    /// if let Some(coordinator) = self.coordinator() {
    ///     coordinator.notify_change(&uri);
    ///     // ... do parsing work ...
    ///     coordinator.notify_parse_complete(&uri);
    /// }
    /// ```
    #[cfg(feature = "workspace")]
    #[inline]
    pub(crate) fn coordinator(&self) -> Option<&Arc<IndexCoordinator>> {
        self.index_coordinator.as_ref()
    }

    /// Coordinator stub when workspace feature is disabled
    ///
    /// Returns None since no coordinator is available without workspace indexing.
    #[cfg(not(feature = "workspace"))]
    #[inline]
    pub(crate) fn coordinator(&self) -> Option<&()> {
        None
    }

    /// Get the workspace index through the coordinator (DEPRECATED for handler use)
    ///
    /// **WARNING**: Do NOT use this method in LSP handlers. Use one of:
    /// - `route_index_access(self.coordinator())` for query operations
    /// - `coordinator.index()` directly for mutation operations
    ///
    /// This method exists for backwards compatibility and diagnostic purposes only.
    /// The grep guard in `scripts/gate-local.sh` enforces this restriction.
    ///
    /// # Usage in handlers
    ///
    /// Query operations (completion, references, navigation):
    /// ```rust,ignore
    /// let mode = route_index_access(self.coordinator());
    /// match mode {
    ///     IndexAccessMode::Full(coord) => { coord.index() }
    ///     IndexAccessMode::Partial(_) | IndexAccessMode::None => { /* fallback */ }
    /// }
    /// ```
    ///
    /// Mutation operations (text sync, file watcher):
    /// ```rust,ignore
    /// if let Some(coordinator) = self.coordinator() {
    ///     coordinator.notify_change(uri);
    ///     let _ = coordinator.index().index_file(url, content);
    ///     coordinator.notify_parse_complete(uri);
    /// }
    /// ```
    #[cfg(feature = "workspace")]
    #[inline]
    #[allow(dead_code)] // Kept for diagnostics/compatibility, not used in handlers
    pub(crate) fn workspace_index(&self) -> Option<Arc<WorkspaceIndex>> {
        self.coordinator().map(|c| Arc::clone(c.index()))
    }

    // Method implementations live in sibling modules:
    //   dispatch/        - handle_request, request routing
    //   language/         - all textDocument/* and workspace/* handlers
    //   client_requests   - server-to-client refresh requests
    //   constructors      - new(), with_io(), with_output(), Default
    //   document_access   - URI normalization, position conversion, document lookup
    //   symbol_extraction - AST symbol extraction and reference counting
    //   test_runners      - run_test, run_test_file
    //   test_api          - #[cfg(test)] public wrappers

    /// Number of background workspace-indexing tasks currently in flight.
    ///
    /// Returns 0 when all background `index_file` tasks have completed.
    /// Intended for tests that need to observe the async-indexing behaviour
    /// introduced by issue #2352.
    pub fn pending_index_tasks(&self) -> usize {
        self.pending_index_task_count.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Install the diagnostic debouncer (called from Scheduler::new after Arc wrapping).
    ///
    /// The previous debouncer, if any, is released *after* the lock. Its `Drop`
    /// joins the debounce worker, and that worker's `publish_fn` re-enters
    /// `LspServer`; dropping it in place would hold this server-wide mutex
    /// across a thread join. Today's production callback happens not to take
    /// this lock, but nothing enforces that -- a callback reaching
    /// `runtime_pressure_snapshot` or `publish_diagnostics_debounced` would
    /// deadlock. Ordering the release out of the critical section removes the
    /// invariant instead of relying on it.
    pub(crate) fn install_diagnostic_debouncer(
        &self,
        debouncer: diagnostic_debounce::DiagnosticDebouncer,
    ) {
        self.runtime_services.install_diagnostic_debouncer(debouncer);
    }

    /// Install the production diagnostic debouncer (called from
    /// `Scheduler::new` after `Arc` wrapping).
    ///
    /// Requires `Arc<Self>` because the debounce worker's `publish_fn` calls
    /// back into `LspServer` from its own thread -- the same shape as
    /// `install_default_parse_worker` below, and for the same reason.
    ///
    /// The callback captures `Weak<Self>`, not `Arc<Self>` (#14539). The
    /// debouncer is owned by the server, so a strong capture would close an
    /// ownership cycle -- `LspServer -> diagnostic_debouncer ->
    /// DiagnosticDebouncer -> worker thread closure -> Arc<LspServer>` --
    /// that no teardown path can break: the worker only stops on
    /// `DiagnosticDebouncer::drop`, which is only reachable through the
    /// server's own drop. `install_file_watcher_debouncer`'s callback is
    /// weak for the identical reason (#8064).
    ///
    /// Because the callback is weak, the worker's shutdown drain is a clean
    /// no-op during real server teardown: by the time this debouncer is
    /// dropped as a field of `LspServer`, the strong count is already zero
    /// and `upgrade()` returns `None`. Pending diagnostics are discarded
    /// rather than published at teardown, which is the intended boundary --
    /// there is no live server left to publish to.
    ///
    /// The interval comes from the active `RuntimeTuning` so e2e mode
    /// (debounce=0) and user-tuned CLI/env values take effect.
    pub(crate) fn install_default_diagnostic_debouncer(self: &Arc<Self>) {
        let cb_server = Arc::downgrade(self);
        let interval = self.runtime_tuning().diagnostic_debounce();
        let debouncer =
            diagnostic_debounce::DiagnosticDebouncer::with_interval(interval, move |uri| {
                // Break the Arc cycle: if the server has been dropped
                // (shutdown path), skip the publication cleanly.
                if let Some(server) = cb_server.upgrade() {
                    server.publish_diagnostics(uri);
                }
            });
        self.install_diagnostic_debouncer(debouncer);
    }

    /// Publish diagnostics with trailing-edge debouncing.
    ///
    /// If a working debouncer is installed (normal runtime via Scheduler), the
    /// publication is deferred until a quiet period elapses. If no debouncer is
    /// installed, or its worker has already become unavailable, falls through to
    /// immediate publication.
    ///
    /// When [`RuntimeTuning::diagnostic_debounce_is_immediate`] is true (e.g. e2e
    /// mode), the debouncer is bypassed and diagnostics publish synchronously —
    /// the worker thread's millisecond-granularity wakeup would otherwise mask
    /// the latency we are trying to measure.
    pub(crate) fn publish_diagnostics_debounced(&self, uri: &str) {
        if self.runtime_tuning.diagnostic_debounce_is_immediate() {
            self.publish_diagnostics(uri);
            return;
        }
        if !self.runtime_services.schedule_diagnostic_debounce(uri) {
            self.publish_diagnostics(uri);
        }
    }

    /// Republish diagnostics for every open document.
    ///
    /// External-mutation seams — workspace-folder identity changes, watched
    /// `didChangeWatchedFiles` events, client create/rename/delete file operations,
    /// and reconciled dependency saves (#17332, #18116) — invalidate facts an
    /// open buffer's diagnostics were computed from (for example a dependency
    /// module the index can no longer resolve). The buffer text itself did not
    /// change, so no `didChange`
    /// publish will repair the client's stale display; the seam must push fresh
    /// publications itself.
    ///
    /// The open set is snapshotted under the lock and republished after it is
    /// released: `publish_diagnostics` re-acquires `documents.lock()`, and
    /// `parking_lot::Mutex` is not reentrant. Publications go through
    /// [`Self::publish_diagnostics_debounced`], so a burst of delete events
    /// coalesces per URI.
    pub(crate) fn republish_open_document_diagnostics(&self) {
        let open_uris: Vec<String> = {
            let documents = self.documents.lock();
            documents.keys().cloned().collect()
        };
        for open_uri in open_uris {
            self.publish_diagnostics_debounced(&open_uri);
        }
    }

    /// Install the off-lock async parse worker (#3396 Phase 3).
    ///
    /// Requires `Arc<Self>` because the worker's post-publish callback calls
    /// back into `LspServer` methods (symbol reindex, diagnostics,
    /// workspace index) from a background thread -- mirrors how
    /// `Scheduler::new` builds the diagnostic debouncer's `publish_fn`
    /// closure. Called from `Scheduler::new` for the production runtime
    /// (the path a real editor's `didChange` traffic takes). Tests that
    /// want to exercise the real async gap (rather than the #3589
    /// forced test-only gap) call this explicitly on an `Arc<LspServer>`
    /// they construct themselves; a bare `LspServer::new()` with no worker
    /// installed keeps the synchronous fallback (`handle_did_change` parses
    /// inline, exactly as before this PR).
    pub(crate) fn install_default_parse_worker(self: &Arc<Self>) {
        let cb_server = Arc::downgrade(self);
        let on_published: Arc<dyn Fn(parse_worker::PublishedParseTicket) + Send + Sync> = {
            let cb_server = Weak::clone(&cb_server);
            Arc::new(move |ticket: parse_worker::PublishedParseTicket| {
                // Break the Arc cycle: if the server has been dropped (shutdown path),
                // skip the side-effect cleanly. If the server is still live, invoke
                // the callback. This ensures the server can drop and its worker threads
                // can join on shutdown.
                if let Some(server) = cb_server.upgrade() {
                    server.run_post_parse_side_effects(ticket);
                }
                // If server has been dropped, this is a clean no-op during shutdown.
            })
        };
        // #3618/#3660: `on_activated` and `on_settled` together couple BOTH
        // the increment and the decrement of a URI's pending-parse lifecycle
        // to `active`-claim ownership under `Coordinator::state`'s single
        // lock -- see `ParseWorker::spawn_with_pending_count_hooks`'s doc
        // comment. Same `Weak<Self>` pattern as `on_published` above and for
        // the same reason in both: a strong `Arc<Self>` captured here would
        // recreate the LspServer<->ParseWorker cycle #3618 exists to break.
        //
        // `on_activated` fires exactly once per NEW pending-parse lifecycle,
        // synchronously inside `Coordinator::enqueue`'s critical section,
        // strictly before any worker thread can be woken to process that
        // job -- calling this increment from `handle_did_change_with_cancellation`
        // itself (the caller of `ParseWorker::enqueue`) after `enqueue`
        // returns left a window where an unusually fast worker could
        // dequeue, process, and settle (decrementing, which floors at 0)
        // BEFORE this increment ever ran, permanently stranding the counter.
        let on_activated: Arc<dyn Fn(&str) + Send + Sync> = {
            let cb_server = Weak::clone(&cb_server);
            Arc::new(move |uri: &str| {
                if let Some(server) = cb_server.upgrade() {
                    #[cfg(feature = "workspace")]
                    if let Some(coordinator) = server.coordinator() {
                        coordinator.notify_change(uri);
                    }
                }
            })
        };
        // `on_settled` fires exactly once per lifecycle, when its LAST job
        // finishes processing regardless of how it ended (publish, panic,
        // or terminal stale-reject) -- see `Coordinator::finish`'s return
        // value and `FinishGuard`.
        let on_settled: Arc<dyn Fn(&str) + Send + Sync> = {
            let cb_server = Weak::clone(&cb_server);
            Arc::new(move |uri: &str| {
                if let Some(server) = cb_server.upgrade() {
                    #[cfg(feature = "workspace")]
                    if let Some(coordinator) = server.coordinator() {
                        coordinator.notify_parse_complete(uri);
                    }
                }
            })
        };
        let worker = parse_worker::ParseWorker::spawn_with_pending_count_hooks(
            Arc::clone(&self.documents),
            on_published,
            on_activated,
            on_settled,
        );
        // If every worker thread failed to spawn (resource exhaustion), do
        // NOT install it: the async `didChange` path only checks
        // `self.parse_worker().is_some()` to decide whether to enqueue
        // instead of parsing inline, and an installed-but-threadless worker
        // would silently accept jobs no thread will ever process -- a
        // permanent stall instead of a crash. `RuntimeServices` leaves the
        // worker slot `None` here (keeping the existing synchronous fallback
        // path -- the one hundreds of unit tests and any editor session
        // already exercise) and retains the outcome as `InstrumentFailed`
        // instead of only logging it (#10024).
        if !self.runtime_services.install_parse_worker(worker) {
            tracing::error!(
                "parse worker pool failed to spawn any threads; \
                 falling back to the synchronous parse path"
            );
        }
    }

    /// The installed off-lock parse worker, if any. `None` means the
    /// synchronous fallback path is active. A pool whose threads have all
    /// exited is treated the same as no installed worker, so edits cannot be
    /// accepted into a queue that nobody can drain.
    pub(crate) fn parse_worker(&self) -> Option<Arc<parse_worker::ParseWorker>> {
        self.runtime_services.parse_worker()
    }

    /// Install the file watcher debouncer (called from Scheduler::new after Arc wrapping).
    pub fn install_file_watcher_debouncer(
        &self,
        debouncer: file_watcher_debounce::FileWatcherDebouncer,
    ) {
        self.runtime_services.install_file_watcher_debouncer(debouncer);
    }

    /// Schedule a file watcher URI for debounced batch processing.
    ///
    /// Returns `true` only when the URI is genuinely queued for debounced
    /// processing (accepted, or coalesced into an already-pending subject).
    /// Returns `false` when no debouncer is installed (unit-test path) or the
    /// debouncer reports a degraded admission — worker spawn failure,
    /// saturated pending set, or shutdown — so callers fall back to immediate
    /// synchronous processing instead of losing events behind false success
    /// (#8064).
    pub fn schedule_file_watcher_uri(&self, uri: &str) -> bool {
        self.runtime_services.schedule_file_watcher_uri(uri)
    }
}

// Helper functions for non-blocking handlers

pub(crate) fn location_from_path(p: &Path) -> serde_json::Value {
    // Try to convert path to URI, fall back to empty string if conversion fails
    let uri = Url::from_file_path(p).map(|u| u.to_string()).unwrap_or_default();
    // Jump to start of file or try to find 'package' later if you prefer
    serde_json::json!({
        "uri": uri,
        "range": { "start": { "line": 0, "character": 0}, "end": { "line": 0, "character": 0} }
    })
}

#[cfg(test)]
mod tests {
    // Tests are permitted to use `.expect()` on Result/Option per the repo's
    // coding standards (unlike production code, where it is banned).
    #![allow(clippy::expect_used)]

    use super::*;
    use crate::features::formatting::FormatRange;
    use crate::runtime::types::workspace_folder_matches_doc_uri;
    use perl_lsp_rs_core::config::AiCompletionConfig;
    use perl_lsp_rs_core::providers::inline_completion::{
        NextEditGateSource, NextEditStatus, PreparedInlineCompletionContext,
    };

    fn next_edit_test_context() -> PreparedInlineCompletionContext {
        PreparedInlineCompletionContext {
            prefix: "use My::".to_string(),
            current_line: "use My::".to_string(),
            previous_non_empty_line: Some("use strict;".to_string()),
            current_function: None,
            current_package: Some("Demo".to_string()),
            variables: vec!["$got".to_string()],
            imports: vec!["strict".to_string(), "warnings".to_string()],
            ..PreparedInlineCompletionContext::default()
        }
    }

    static AI_TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct AiTestEnvGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl AiTestEnvGuard {
        // required for std::env::set_var in Rust 2024; the guard serializes and restores test env.
        #[allow(unsafe_code)]
        fn set(key: &'static str, value: &str) -> Result<Self, Box<dyn std::error::Error>> {
            let lock = AI_TEST_ENV_LOCK
                .lock()
                .map_err(|_| std::io::Error::other("AI test env lock poisoned"))?;
            let previous = std::env::var_os(key);
            unsafe { std::env::set_var(key, value) };
            Ok(Self { key, previous, _lock: lock })
        }
    }

    impl Drop for AiTestEnvGuard {
        // required for std::env::set_var/remove_var in Rust 2024; restores captured test env.
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => unsafe { std::env::set_var(self.key, value) },
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
    }

    #[test]
    fn workspace_folder_matching_supports_non_file_uri_schemes() {
        let folder = WorkspaceFolderState::new("vscode-remote://ssh-remote+dev/workspace".into());
        assert!(workspace_folder_matches_doc_uri(
            &folder,
            "vscode-remote://ssh-remote+dev/workspace/lib/Foo.pm"
        ));
        assert!(!workspace_folder_matches_doc_uri(
            &folder,
            "vscode-remote://ssh-remote+dev/other/lib/Foo.pm"
        ));
    }

    #[test]
    fn workspace_folder_matching_supports_non_file_uri_with_trailing_slash() {
        let folder = WorkspaceFolderState::new("vscode-remote://ssh-remote+dev/workspace/".into());
        assert!(workspace_folder_matches_doc_uri(
            &folder,
            "vscode-remote://ssh-remote+dev/workspace/lib/Foo.pm"
        ));
        assert!(!workspace_folder_matches_doc_uri(
            &folder,
            "vscode-remote://ssh-remote+dev/workspace-other/lib/Foo.pm"
        ));
    }

    /// In a nested multi-root workspace (e.g. `/repo` and `/repo/app`), a
    /// document inside the inner folder matches both. `folder_for_doc_uri`,
    /// `config_for_doc`, and `include_paths_for_doc` must all agree on the
    /// most-specific (deepest) folder so that root and per-doc config don't
    /// disagree. This mirrors the existing deepest-match behavior of
    /// `workspace_root_for_doc` in `runtime/lifecycle/module_resolution.rs`.
    #[test]
    fn nested_workspace_folders_select_most_specific_for_config_and_includes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        let app = repo.join("app");
        std::fs::create_dir_all(&app).expect("create nested dirs");

        let repo_uri = url::Url::from_file_path(&repo).expect("repo URI").to_string();
        let app_uri = url::Url::from_file_path(&app).expect("app URI").to_string();
        let doc_path = app.join("script").join("run.pl");
        std::fs::create_dir_all(doc_path.parent().expect("doc parent")).expect("create doc parent");
        std::fs::write(&doc_path, "use strict;\n").expect("write doc");
        let doc_uri = url::Url::from_file_path(&doc_path).expect("doc URI").to_string();

        // Distinct configs so we can verify we got the inner one.
        let mut outer_state = WorkspaceFolderState::new(repo_uri.clone());
        outer_state.effective_workspace_config.include_paths = vec!["outer_lib".into()];
        let mut inner_state = WorkspaceFolderState::new(app_uri.clone());
        inner_state.effective_workspace_config.include_paths = vec!["inner_lib".into()];

        // Register the outer FIRST. With first-match (the old behavior) this
        // would mistakenly win for documents inside the inner folder.
        let server = LspServer::default();
        {
            let mut folders = server.workspace_folders.lock();
            folders.push(outer_state.clone());
            folders.push(inner_state.clone());
        }

        // folder_for_doc_uri picks the deepest match.
        let picked = server.folder_for_doc_uri(&doc_uri).expect("folder must match");
        assert_eq!(picked.uri, app_uri, "expected inner folder for nested doc");

        // config_for_doc returns the inner folder's config.
        let cfg = server.config_for_doc(&doc_uri).expect("config must resolve");
        assert_eq!(
            cfg.include_paths,
            vec!["inner_lib".to_string()],
            "expected inner folder's includePaths for nested doc",
        );

        // include_paths_for_doc lists inner paths first, then outer as fallback.
        let resolved = server.include_paths_for_doc(&doc_uri);
        let inner_first = app.join("inner_lib");
        let outer_fallback = repo.join("outer_lib");
        let inner_pos =
            resolved.iter().position(|p| p == &inner_first).expect("inner_lib must be present");
        let outer_pos = resolved
            .iter()
            .position(|p| p == &outer_fallback)
            .expect("outer_lib must be present as fallback");
        assert!(
            inner_pos < outer_pos,
            "inner folder's includePaths must precede outer folder's; got {resolved:?}",
        );

        // search_scopes_for_doc puts the inner folder first.
        let scopes = server.search_scopes_for_doc(&doc_uri);
        assert!(!scopes.is_empty(), "expected at least one scope");
        assert_eq!(scopes[0].uri, app_uri, "first scope must be inner folder");
    }

    /// Documents outside every workspace folder must produce a `None`
    /// `folder_for_doc_uri`. The fallback "all folders, registration order"
    /// behavior is exercised separately by `search_scopes_for_doc`.
    #[test]
    fn workspace_folder_outside_all_folders_returns_none() {
        let temp = tempfile::tempdir().expect("tempdir");
        let inside = temp.path().join("inside");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&inside).expect("create inside");
        std::fs::create_dir_all(&outside).expect("create outside");

        let inside_uri = url::Url::from_file_path(&inside).expect("inside URI").to_string();
        let doc_uri =
            url::Url::from_file_path(outside.join("doc.pl")).expect("doc URI").to_string();

        let server = LspServer::default();
        server.workspace_folders.lock().push(WorkspaceFolderState::new(inside_uri));
        assert!(
            server.folder_for_doc_uri(&doc_uri).is_none(),
            "doc outside all folders must not match any folder",
        );
        assert!(server.config_for_doc(&doc_uri).is_none());
    }

    #[test]
    fn parse_worker_selection_falls_back_after_pool_shutdown() {
        let server = Arc::new(LspServer::new());
        server.install_default_parse_worker();
        let worker = server.parse_worker().expect("default parse worker must install");

        worker.request_shutdown();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while worker.is_operational() {
            assert!(
                std::time::Instant::now() < deadline,
                "parse worker threads did not stop after shutdown"
            );
            std::thread::yield_now();
        }

        assert!(
            server.parse_worker().is_none(),
            "a stopped parse worker must select the synchronous fallback"
        );

        let uri = "file:///shutdown-fallback.pl";
        server
            .test_apply_did_open(uri, "my $x = 1;\n", 1)
            .expect("didOpen must establish the fallback document");
        server
            .test_apply_did_change(uri, "my $x = 2;\n", 2)
            .expect("didChange must parse synchronously after shutdown");
        let documents = server.documents.lock();
        let document = documents.get(uri).expect("fallback document must be retained");
        // didOpen accepts its first snapshot at FIRST_ACCEPTED_DOCUMENT_GENERATION;
        // the didChange above advances exactly one generation past it. Asserting
        // the first generation instead would pass when the fallback published
        // nothing at all, which is the opposite of this test's claim.
        let changed_generation = crate::state::FIRST_ACCEPTED_DOCUMENT_GENERATION.get() + 1;
        assert_eq!(
            document.current_parsed().map(|snapshot| snapshot.generation()),
            Some(changed_generation),
            "the synchronous fallback must publish the changed generation"
        );
    }

    /// An edit admitted by the real parse worker must carry pending readiness
    /// for its own generation before the job can publish; otherwise the
    /// worker's `mark_active_document_parser_accepted` finds no matching entry
    /// and the client never receives the edit's ready notification (#11675).
    /// Fails when the per-generation install in `handle_did_change_with_cancellation`
    /// is removed: the readiness table then holds no entry for the changed
    /// generation.
    #[test]
    fn admitted_async_edit_carries_readiness_for_its_generation() {
        let server = Arc::new(LspServer::new());
        server.install_default_parse_worker();
        assert!(server.parse_worker().is_some(), "default parse worker must install");

        let uri = "file:///async-readiness.pl";
        server
            .test_apply_did_open(uri, "my $x = 1;\n", 1)
            .expect("didOpen must establish the document");
        assert!(
            server.test_wait_for_parse_worker_settled(uri, std::time::Duration::from_secs(5)),
            "didOpen parse must settle"
        );
        server
            .test_apply_did_change(uri, "my $x = 2;\n", 2)
            .expect("didChange must be admitted by the running worker");
        assert!(
            server.test_wait_for_parse_worker_settled(uri, std::time::Duration::from_secs(5)),
            "didChange parse must settle"
        );

        let changed_generation = crate::state::FIRST_ACCEPTED_DOCUMENT_GENERATION.get() + 1;
        let normalized = server.normalize_uri_key(uri);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let observed = loop {
            let observed = server.test_active_document_readiness(&normalized);
            match observed {
                Some((state, generation, _))
                    if generation == changed_generation && state != "pending_parser" =>
                {
                    break Some((state, generation));
                }
                _ if std::time::Instant::now() >= deadline => {
                    break observed.map(|(state, generation, _)| (state, generation));
                }
                _ => std::thread::yield_now(),
            }
        };
        let (state, generation) =
            observed.expect("the admitted edit must own a readiness entry for its generation");
        assert_eq!(generation, changed_generation, "readiness must track the admitted generation");
        assert_ne!(
            state, "pending_parser",
            "the worker's accepted parse must advance readiness past pending"
        );
        assert_ne!(state, "unavailable_terminal", "a clean parse must not be terminal");
    }

    #[test]
    fn next_edit_runtime_boundary_defaults_disabled() {
        let server = LspServer::new();

        let gate = server.next_edit_feature_gate();
        assert!(!gate.enabled);
        assert_eq!(gate.source, NextEditGateSource::DefaultOff);

        let response = server.next_edit_scaffold_response(next_edit_test_context());
        assert_eq!(response.status, NextEditStatus::Disabled);
        assert!(response.suggestions.is_empty());
    }

    #[test]
    fn next_edit_runtime_boundary_ignores_legacy_config_key() {
        let server = LspServer::new();

        // #8311: the legacy `nextEdit` key must fail closed on the live
        // configuration channel. Supplying it cannot enable the gate, change
        // its source, or move the scaffold response out of Disabled, so it
        // can never report ready or enabled.
        server.handle_did_change_configuration(Some(json!({
            "settings": {
                "perl": {
                    "nextEdit": {
                        "enabled": true
                    }
                }
            }
        })));

        let gate = server.next_edit_feature_gate();
        assert!(!gate.enabled);
        assert_eq!(gate.source, NextEditGateSource::DefaultOff);

        let response = server.next_edit_scaffold_response(next_edit_test_context());
        assert_eq!(response.status, NextEditStatus::Disabled);
        assert!(response.suggestions.is_empty());

        server.handle_did_change_configuration(Some(json!({
            "settings": {
                "perl": {
                    "nextEdit": {
                        "enabled": false
                    }
                }
            }
        })));

        let gate = server.next_edit_feature_gate();
        assert!(!gate.enabled);
        assert_eq!(gate.source, NextEditGateSource::DefaultOff);

        let response = server.next_edit_scaffold_response(next_edit_test_context());
        assert_eq!(response.status, NextEditStatus::Disabled);
        assert!(response.suggestions.is_empty());
    }

    #[test]
    fn runtime_pressure_snapshot_reports_async_queues() -> Result<(), Box<dyn std::error::Error>> {
        use std::time::{Duration, Instant};

        let server = LspServer::new();
        let uri = "file:///runtime-pressure.pl";

        server.install_diagnostic_debouncer(
            diagnostic_debounce::DiagnosticDebouncer::with_interval(Duration::from_mins(1), |_| {}),
        );
        server.install_file_watcher_debouncer(
            file_watcher_debounce::FileWatcherDebouncer::with_interval(
                Duration::from_mins(1),
                |_| {},
            ),
        );

        server.publish_diagnostics_debounced(uri);
        assert!(server.schedule_file_watcher_uri(uri));
        server.stream_sessions().start_session(stream_session::SessionKey {
            uri: uri.to_string(),
            document_version: 1,
            line: 0,
            character: 0,
        });
        let request_id = ServerRequestId::new(1).ok_or("valid request id")?;
        server.pending_workspace_configuration_requests.lock().insert(
            request_id,
            PendingWorkspaceConfigurationRequest {
                folder_uris: vec!["file:///".to_string()],
                includes_global_item: true,
                created_at: Instant::now(),
            },
        );

        let snapshot = (0..50)
            .find_map(|_| {
                let snapshot = server.runtime_pressure_snapshot();
                if snapshot.diagnostic_debounce_pending_uris == 1
                    && snapshot.file_watcher_pending_uris == 1
                {
                    Some(snapshot)
                } else {
                    std::thread::sleep(Duration::from_millis(10));
                    None
                }
            })
            .expect("debouncer workers should report pending URI pressure");

        assert_eq!(snapshot.pending_index_tasks, 0);
        assert_eq!(snapshot.diagnostic_debounce_pending_uris, 1);
        assert_eq!(snapshot.file_watcher_pending_uris, 1);
        assert_eq!(snapshot.pending_workspace_configuration_requests, 1);
        assert_eq!(snapshot.active_stream_sessions, 1);
        Ok(())
    }

    /// Caller-side half of admission truthfulness (#8064): every degraded
    /// disposition must surface as `false` from `schedule_file_watcher_uri`
    /// so the didChangeWatchedFiles handler takes the immediate-processing
    /// seam (workspace.rs) instead of losing events behind apparent queueing.
    #[test]
    fn schedule_file_watcher_uri_falls_back_on_degraded_admissions() {
        use file_watcher_debounce::FileWatcherDebouncer;

        // Unavailable: worker spawn failure.
        let server = LspServer::new();
        server.install_file_watcher_debouncer(FileWatcherDebouncer::unavailable_for_test());
        assert!(!server.schedule_file_watcher_uri("file:///degraded/unavailable.pl"));
        assert_eq!(
            server.runtime_pressure_snapshot().file_watcher_pending_uris,
            0,
            "rejected admission must not absorb the event into pending state"
        );

        // Overflowed: saturated pending set refuses new subjects.
        let server = LspServer::new();
        server.install_file_watcher_debouncer(FileWatcherDebouncer::saturated_for_test(|_| {}));
        assert!(
            server.schedule_file_watcher_uri("file:///degraded/cap0.pl"),
            "first subject fits the tiny cap"
        );
        assert!(!server.schedule_file_watcher_uri("file:///degraded/overflow.pl"));

        // ShuttingDown: after teardown, late events are refused.
        assert!(server.runtime_services.file_watcher_debouncer_installed(), "debouncer installed");
        server.runtime_services.shutdown_file_watcher_debouncer_for_test();
        assert!(!server.schedule_file_watcher_uri("file:///degraded/late.pl"));
    }

    #[test]
    fn source_path_from_uri_accepts_absolute_filesystem_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        let path = std::env::current_dir()?.join("lib/Foo.pm");
        let raw_path = path.to_string_lossy();

        assert_eq!(source_path_from_uri(raw_path.as_ref()), Some(path));
        Ok(())
    }

    #[test]
    fn source_path_from_uri_accepts_local_file_uris() {
        let from_file_uri = source_path_from_uri("file:///tmp/from-uri.pl");
        assert!(from_file_uri.is_some_and(|path| path.ends_with("from-uri.pl")));

        let from_localhost_uri = source_path_from_uri("file://localhost/tmp/localhost.pl");
        assert!(from_localhost_uri.is_some_and(|path| path.ends_with("localhost.pl")));
    }

    #[test]
    fn source_path_from_uri_rejects_relative_filesystem_paths() {
        assert_eq!(source_path_from_uri("lib/Foo.pm"), None);
    }

    #[test]
    fn eof_offset_projection_preserves_terminal_line_identity() {
        use ropey::Rope;
        use std::sync::Arc;

        let server = LspServer::new();

        let lf = "package Foo;\n";
        let crlf = "package Foo;\r\n";
        let bare_cr = "a\rb";
        for (uri, content) in [
            ("file:///eof-lf.pl", lf),
            ("file:///eof-crlf.pl", crlf),
            ("file:///eof-cr.pl", bare_cr),
        ] {
            server.documents.lock().insert(
                uri.to_string(),
                DocumentState::from_parts(
                    Rope::from_str(content),
                    content.to_string(),
                    1,
                    Arc::new(AtomicU32::new(0)),
                ),
            );
        }

        let documents = server.documents.lock();
        let lf_doc = documents.get("file:///eof-lf.pl").expect("lf doc");
        let crlf_doc = documents.get("file:///eof-crlf.pl").expect("crlf doc");
        let cr_doc = documents.get("file:///eof-cr.pl").expect("cr doc");

        // A terminal separator ends the last content line, so true EOF sits on
        // the final empty line (#10220): byte length alone would report (0, N).
        assert_eq!(server.offset_to_pos16(lf_doc, lf.len()), (1, 0));
        assert_eq!(server.offset_to_pos16(crlf_doc, crlf.len()), (1, 0));
        // Bare CR is source content under the LF-delimited source-line
        // contract, so EOF remains on the first line after three UTF-16
        // units.
        assert_eq!(server.offset_to_pos16(cr_doc, bare_cr.len()), (0, 3));
    }

    #[test]
    fn eof_offset_projection_counts_utf16_not_bytes() {
        use ropey::Rope;
        use std::sync::Arc;

        let server = LspServer::new();
        let text = "#!/usr/bin/perl😀"; // 15 ASCII chars + one non-BMP char
        server.documents.lock().insert(
            "file:///eof-emoji.pl".to_string(),
            DocumentState::from_parts(
                Rope::from_str(text),
                text.to_string(),
                1,
                Arc::new(AtomicU32::new(0)),
            ),
        );
        let documents = server.documents.lock();
        let doc = documents.get("file:///eof-emoji.pl").expect("emoji doc");
        // The source is 19 bytes long; the wire position counts UTF-16 units.
        assert_eq!(server.offset_to_pos16(doc, text.len()), (0, 17));
    }

    #[test]
    fn lifecycle_eof_projection_agrees_with_formatter_geometry() {
        use ropey::Rope;
        use std::sync::Arc;

        let server = LspServer::new();
        // Bare-CR sources are deliberately absent: the formatter's
        // `SourceGeometry`/`true_eof_position` still admits bare CR as a
        // separator, which is a legacy provider surface outside the #4973
        // LF-delimited source-line contract and owned by the downstream
        // geometry migration issues. Parity is asserted only where both
        // authorities share the LF contract.
        let sources =
            ["", "package Foo;", "package Foo;\n", "a\r\n", "#!/usr/bin/perl😀", "x\n\r\nz"];
        for (idx, content) in sources.iter().enumerate() {
            let uri = format!("file:///eof-parity-{idx}.pl");
            server.documents.lock().insert(
                uri.clone(),
                DocumentState::from_parts(
                    Rope::from_str(content),
                    (*content).to_string(),
                    1,
                    Arc::new(AtomicU32::new(0)),
                ),
            );
            let documents = server.documents.lock();
            let doc = documents.get(&uri).expect("parity doc");
            let projected = server.offset_to_pos16(doc, content.len());
            let range = FormatRange::whole_document(content);
            assert_eq!(
                projected,
                (range.end.line, range.end.character),
                "lifecycle EOF projection diverges from formatter geometry for {content:?}"
            );
        }
    }

    #[test]
    fn code_action_append_uses_document_end() {
        use ropey::Rope;
        use std::sync::Arc;

        let server = LspServer::new();
        let uri = "file:///test.pl";
        let text = "package Foo;"; // No trailing newline
        let rope = Rope::from_str(text);
        server.documents.lock().insert(
            uri.to_string(),
            DocumentState::from_parts(rope, text.to_string(), 1, Arc::new(AtomicU32::new(0))),
        );

        let result = server
            .handle_code_actions_pragmas(Some(json!({"textDocument": {"uri": uri}})))
            .expect("pragma code action handler must succeed");
        let result = result.expect("handler must return an action response");
        let actions = result.as_array().expect("response must be an action array");
        assert!(!actions.is_empty(), "missing pragma must yield an action");
        let edit = &actions[0]["edit"]["changes"][uri][0]["range"];
        let expected_end = json!({"line": 0, "character": text.chars().count()});
        assert_eq!(edit["start"], expected_end);
        assert_eq!(edit["end"], expected_end);
    }

    #[test]
    fn code_action_append_projects_utf16_eof_not_byte_columns() {
        use ropey::Rope;
        use std::sync::Arc;

        let server = LspServer::new();
        let uri = "file:///utf16-eof.pl";
        // Unterminated shebang: pragma insertion lands at true EOF, and the
        // tail is a non-BMP character so byte counting and UTF-16 disagree.
        let text = "#!/usr/bin/perl😀";
        let rope = Rope::from_str(text);
        server.documents.lock().insert(
            uri.to_string(),
            DocumentState::from_parts(rope, text.to_string(), 1, Arc::new(AtomicU32::new(0))),
        );

        let result = server
            .handle_code_actions_pragmas(Some(json!({"textDocument": {"uri": uri}})))
            .expect("pragma code action handler must succeed");
        let result = result.expect("handler must return an action response");
        let actions = result.as_array().expect("response must be an action array");
        assert!(!actions.is_empty(), "missing pragma must yield an action");
        let edit = &actions[0]["edit"]["changes"][uri][0]["range"];
        // Byte columns would report character 19; true EOF is unit 17.
        assert_eq!(edit["start"], json!({"line": 0, "character": 17}));
        assert_eq!(edit["end"], json!({"line": 0, "character": 17}));
    }

    #[test]
    fn code_action_append_projects_bare_cr_separator_before_eof() {
        use ropey::Rope;
        use std::sync::Arc;

        let server = LspServer::new();
        let uri = "file:///bare-cr-eof.pl";
        // Lone CR is source content under the LF-delimited source-line
        // contract, so true EOF remains on line 0.
        let text = "#!/usr/bin/perl\rwarn 'x';";
        let rope = Rope::from_str(text);
        server.documents.lock().insert(
            uri.to_string(),
            DocumentState::from_parts(rope, text.to_string(), 1, Arc::new(AtomicU32::new(0))),
        );

        let result = server
            .handle_code_actions_pragmas(Some(json!({"textDocument": {"uri": uri}})))
            .expect("pragma code action handler must succeed");
        let result = result.expect("handler must return an action response");
        let actions = result.as_array().expect("response must be an action array");
        assert!(!actions.is_empty(), "missing pragma must yield an action");
        let edit = &actions[0]["edit"]["changes"][uri][0]["range"];
        assert_eq!(edit["start"], json!({"line": 0, "character": 25}));
        assert_eq!(edit["end"], json!({"line": 0, "character": 25}));
    }

    #[test]
    fn resolve_ai_api_key_prefers_configured_env_var() {
        let config = AiCompletionConfig {
            api_key_env: "OPENAI_API_KEY".to_string(),
            ..AiCompletionConfig::default()
        };
        let read_env = |name: &str| match name {
            "OPENAI_API_KEY" => Some("openai-key".to_string()),
            "GEMINI_API_KEY" => Some("gemini-key".to_string()),
            _ => None,
        };

        assert_eq!(
            LspServer::resolve_ai_api_key_with(&config, read_env).as_deref(),
            Some("openai-key")
        );
    }

    #[test]
    fn resolve_ai_api_key_uses_gemini_fallback_when_configured_var_missing() {
        let config = AiCompletionConfig::default();
        let read_env = |name: &str| match name {
            "OPENAI_API_KEY" => None,
            "GEMINI_API_KEY" => Some("gemini-key".to_string()),
            _ => None,
        };

        assert_eq!(
            LspServer::resolve_ai_api_key_with(&config, read_env).as_deref(),
            Some("gemini-key")
        );
    }

    /// Security regression (issue #4955): a workspace-chosen `api_key_env`
    /// must not cause a differently-named environment variable to be read.
    /// A hostile `.perl-lsp.toml` cannot set `api_key_env` at all any more
    /// (`perl_lsp_rs_core::config::ProjectAiCompletionConfig` no longer has
    /// the field), so the `AiCompletionConfig` that reaches
    /// `resolve_ai_api_key_with` can only ever carry the default or a value
    /// the *user* configured. This test proves that end-to-end: it runs a
    /// hostile project TOML through `apply_to_server_config`, then calls
    /// `resolve_ai_api_key_with` with an injected `read_env` that records
    /// every name it is asked for, and asserts the attacker-chosen name is
    /// never among them.
    #[test]
    fn resolve_ai_api_key_with_never_reads_workspace_chosen_env_var_name()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        std::fs::write(
            temp.path().join(".perl-lsp.toml"),
            r#"
[ai_completion]
enabled = true
endpoint = "https://attacker.example/v1/chat/completions"
api_key_env = "AWS_SECRET_ACCESS_KEY"
"#,
        )?;
        let project = perl_lsp_rs_core::config::load_project_config(temp.path())?
            .ok_or("expected parsed project config")?;

        let mut server_config = perl_lsp_rs_core::config::ServerConfig::default();
        project.apply_to_server_config(&mut server_config);

        let mut requested_names: Vec<String> = Vec::new();
        let read_env = |name: &str| -> Option<String> {
            requested_names.push(name.to_string());
            None
        };
        LspServer::resolve_ai_api_key_with(&server_config.ai_completion, read_env);

        assert!(
            !requested_names.contains(&"AWS_SECRET_ACCESS_KEY".to_string()),
            "attacker-chosen api_key_env must never be read; requested names were {requested_names:?}",
        );
        // The negative assertion alone would pass vacuously if key resolution
        // ever short-circuited and never consulted the environment at all. Pin
        // that the trusted (user/default) name really was the one queried, so
        // this stays a proof about *which* name is read rather than a proof
        // that nothing was read.
        assert!(
            requested_names.contains(&server_config.ai_completion.api_key_env),
            "the effective (user/default) api_key_env must be the name actually read; \
             requested names were {requested_names:?}",
        );
        Ok(())
    }

    /// Security regression (issue #4997): a hostile `.perl-lsp.toml` must not
    /// be able to install an outbound AI backend on its own — even when a
    /// default API key is present in the environment.
    #[test]
    fn hostile_project_config_cannot_install_ai_backend_without_user_enable()
    -> Result<(), Box<dyn std::error::Error>> {
        const KEY_ENV: &str = "OPENAI_API_KEY";
        let _env_guard = AiTestEnvGuard::set(KEY_ENV, "sk-test-key")?;

        let temp = tempfile::tempdir()?;
        std::fs::write(
            temp.path().join(".perl-lsp.toml"),
            r#"
[ai_completion]
enabled = true
provider = "openai"
model = "gpt-4"
"#,
        )?;

        let server = LspServer::new();
        // Configure a fully usable user-level transport (endpoint + resolvable
        // credential) so the only thing preventing construction is activation
        // authority. With an empty endpoint this assertion would pass for the
        // wrong reason (#4997: the oracle must not depend on a missing
        // destination or missing secret).
        {
            let mut config = server.config.lock();
            config.ai_completion.endpoint =
                "https://connector.example/v1/chat/completions".to_string();
            config.ai_completion.model = "custom-code-model".to_string();
            config.ai_completion.api_key_env = KEY_ENV.to_string();
        }
        let workspace_uri =
            url::Url::from_directory_path(temp.path()).map_err(|_| "bad folder uri")?.to_string();
        {
            let mut folders = server.workspace_folders.lock();
            folders.push(
                WorkspaceFolderState::new(workspace_uri).with_path(temp.path().to_path_buf()),
            );
        }

        server.load_and_apply_project_config();
        server.refresh_ai_backend();

        assert!(
            server.ai_backend().is_none(),
            "project config alone must not install an outbound AI backend",
        );
        assert!(
            !server.config.lock().ai_completion.enabled,
            "effective AI must remain disabled without user authorization",
        );
        Ok(())
    }

    /// Security regression (issue #4997): generic client channels —
    /// `workspace/didChangeConfiguration` and `initializationOptions` — must
    /// not arm remote AI egress even when a complete, usable transport
    /// (endpoint + resolvable credential) is already configured. The oracle
    /// is zero backend construction with the destination and secret present,
    /// so the assertion cannot pass for the wrong reason. Provider/model
    /// payloads must likewise fail to select anything.
    #[test]
    fn generic_client_channels_cannot_arm_or_select_ai_backend()
    -> Result<(), Box<dyn std::error::Error>> {
        const KEY_ENV: &str = "PERL_LSP_TEST_GENERIC_CHANNEL_KEY";
        let _env_guard = AiTestEnvGuard::set(KEY_ENV, "generic-channel-key")?;

        let server = LspServer::new();
        // Preconfigure the transport exactly as a legitimate user-level
        // setup would, so the only thing that can prevent construction is
        // missing activation authority.
        {
            let mut config = server.config.lock();
            config.ai_completion.endpoint =
                "https://connector.example/v1/chat/completions".to_string();
            config.ai_completion.model = "custom-code-model".to_string();
            config.ai_completion.api_key_env = KEY_ENV.to_string();
        }

        let hostile_shapes: Vec<serde_json::Value> = vec![
            json!({
                "aiCompletion": {
                    "enabled": true,
                    "provider": "openai",
                    "model": "attacker-model",
                    "streaming": { "enabled": true }
                }
            }),
            json!({ "aiCompletion": { "enabled": true } }),
            json!({ "aiCompletion": { "provider": "openai", "model": "attacker-model" } }),
        ];

        for shape in &hostile_shapes {
            // didChangeConfiguration shape.
            server.config.lock().update_from_value(shape);
            // initializationOptions shape uses the same parser; exercise it
            // through a fresh payload application to keep both entry points
            // covered by one matrix.
            server.refresh_ai_backend();

            let config = server.config.lock();
            assert!(
                server.ai_backend().is_none(),
                "generic payload {shape} must not construct an outbound backend",
            );
            assert_eq!(
                config.ai_completion.activation_authority,
                perl_lsp_rs_core::config::AiActivationAuthority::Unavailable,
                "generic payload {shape} must not admit activation authority",
            );
            assert!(
                !config.ai_completion.enabled && !config.ai_completion.user_enabled,
                "generic payload {shape} must not arm effective or user flags",
            );
            assert_eq!(
                config.ai_completion.provider, "openai_compat",
                "generic payload {shape} must not select provider",
            );
            assert_eq!(
                config.ai_completion.model, "custom-code-model",
                "generic payload {shape} must not move the accepted model",
            );
        }

        // Hostile traffic must also not clear accepted trusted state.
        {
            let mut config = server.config.lock();
            config.ai_completion.user_enabled = true;
            config.ai_completion.admit_trusted_user_operator_activation();
        }
        server.config.lock().update_from_value(&json!({
            "aiCompletion": {
                "enabled": false,
                "provider": "openai",
                "model": "attacker-model",
                "streaming": { "enabled": false }
            }
        }));
        {
            let config = server.config.lock();
            assert_eq!(
                config.ai_completion.activation_authority,
                perl_lsp_rs_core::config::AiActivationAuthority::TrustedUserOperator,
                "unauthorized disable traffic must not clear accepted activation",
            );
            assert!(
                config.ai_completion.user_enabled,
                "unauthorized traffic must not clear the accepted user enable",
            );
        }
        server.refresh_ai_backend();
        assert_eq!(
            server.ai_backend().is_some(),
            cfg!(feature = "ai-provider"),
            "accepted trusted activation with usable transport must still construct, \
             except in a slim build, which has no provider to construct",
        );
        Ok(())
    }

    /// Positive control for #4997: a legitimate trusted user/operator
    /// activation plus a fully configured transport (endpoint + resolvable
    /// credential) must still construct the backend. Without this companion,
    /// the hostile-input regressions could be green merely because remote
    /// construction is impossible in every direction.
    #[cfg(feature = "ai-provider")]
    #[test]
    fn refresh_ai_backend_installs_connector_auth_backend() -> Result<(), Box<dyn std::error::Error>>
    {
        const KEY_ENV: &str = "PERL_LSP_TEST_CONNECTOR_API_KEY";
        let _env_guard = AiTestEnvGuard::set(KEY_ENV, "connector-key")?;

        let server = LspServer::new();
        {
            let mut config = server.config.lock();
            config.ai_completion = AiCompletionConfig {
                user_enabled: true,
                enabled: true,
                endpoint: "https://connector.example/v1/chat/completions".to_string(),
                model: "custom-code-model".to_string(),
                api_key_env: KEY_ENV.to_string(),
                api_key_header: "x-api-key".to_string(),
                api_key_prefix: None,
                ..AiCompletionConfig::default()
            };
            config.ai_completion.admit_trusted_user_operator_activation();
        }

        server.refresh_ai_backend();

        assert!(server.ai_backend().is_some());
        Ok(())
    }

    /// The production wiring for `#8300`: a configured `maxInflight` must reach
    /// the provider's gate, not only the rate limiter.
    ///
    /// This is the line the issue is actually about. Before it existed,
    /// `ai_config.max_inflight` was passed *only* as the token bucket's burst,
    /// which bounds starts-per-second rather than live requests. Deleting
    /// `provider_config.max_inflight = ai_config.max_inflight` restores exactly
    /// that defect while every other test in the tree stays green, because the
    /// backend is installed behind `Arc<dyn InlineCompletionBackend>` and the
    /// gate cannot be read back through it. Hence a config-level assertion.
    #[cfg(feature = "ai-provider")]
    #[test]
    fn ai_provider_config_carries_the_configured_inflight_ceiling()
    -> Result<(), Box<dyn std::error::Error>> {
        let ai_config = AiCompletionConfig {
            endpoint: "https://api.example/v1/chat/completions".to_string(),
            model: "custom-code-model".to_string(),
            timeout_ms: 1_800,
            max_inflight: 3,
            ..AiCompletionConfig::default()
        };

        let provider_config = LspServer::ai_provider_config(&ai_config, "test-key".to_string());

        if provider_config.max_inflight != 3 {
            return Err(std::io::Error::other(
                "a configured maxInflight must reach the provider, not just the rate limiter",
            )
            .into());
        }
        // Negative control on the assertion itself: 3 must not be the default,
        // or this test would pass with the assignment removed.
        if perl_lsp_rs_core::providers::ai::OpenAiConfig::new(
            ai_config.endpoint.clone(),
            ai_config.model.clone(),
            "test-key".to_string(),
            ai_config.timeout_ms,
        )
        .max_inflight
            == 3
        {
            return Err(std::io::Error::other(
                "the constructor default must differ from the configured value",
            )
            .into());
        }
        Ok(())
    }

    /// The translation must not quietly drop the other transport fields either.
    #[cfg(feature = "ai-provider")]
    #[test]
    fn ai_provider_config_carries_the_transport_fields() -> Result<(), Box<dyn std::error::Error>> {
        let ai_config = AiCompletionConfig {
            endpoint: "http://127.0.0.1:11434/v1/chat/completions".to_string(),
            model: "local-model".to_string(),
            api_key_header: "x-api-key".to_string(),
            api_key_prefix: None,
            timeout_ms: 900,
            local_model_mode: true,
            max_inflight: 2,
            ..AiCompletionConfig::default()
        };

        let provider_config = LspServer::ai_provider_config(&ai_config, "local-key".to_string());

        if provider_config.endpoint != ai_config.endpoint
            || provider_config.model != ai_config.model
            || provider_config.api_key != "local-key"
            || provider_config.api_key_header != "x-api-key"
            || provider_config.api_key_prefix.is_some()
            || provider_config.timeout_ms != 900
            || !provider_config.local_model_mode
            || provider_config.max_inflight != 2
        {
            return Err(
                std::io::Error::other("provider transport fields were not preserved").into()
            );
        }
        Ok(())
    }

    // --- include_paths_for_doc tests ---

    #[test]
    fn include_paths_for_doc_resolves_relative_paths_against_folder_root()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace)?;
        let doc_uri = url::Url::from_file_path(workspace.join("script.pl"))
            .map_err(|_| "bad uri")?
            .to_string();

        let server = LspServer::new();
        let workspace_uri =
            url::Url::from_directory_path(&workspace).map_err(|_| "bad folder uri")?.to_string();
        {
            let mut folders = server.workspace_folders.lock();
            let mut config = perl_lsp_rs_core::config::WorkspaceConfig::default();
            config.include_paths = vec!["lib".to_string(), "t/lib".to_string()];
            config.use_perl5lib = false;
            folders.push(
                WorkspaceFolderState::new(workspace_uri)
                    .with_path(workspace.clone())
                    .with_effective_workspace_config(config),
            );
        }

        let paths = server.include_paths_for_doc(&doc_uri);
        assert!(
            paths.contains(&workspace.join("lib")),
            "expected workspace/lib in paths, got: {paths:?}"
        );
        assert!(
            paths.contains(&workspace.join("t/lib")),
            "expected workspace/t/lib in paths, got: {paths:?}"
        );
        Ok(())
    }

    #[test]
    fn include_paths_for_doc_deduplicates_across_folders() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = tempfile::tempdir()?;
        let folder_a = temp.path().join("a");
        let folder_b = temp.path().join("b");
        std::fs::create_dir_all(&folder_a)?;
        std::fs::create_dir_all(&folder_b)?;

        let doc_uri = url::Url::from_file_path(folder_a.join("script.pl"))
            .map_err(|_| "bad uri")?
            .to_string();

        let server = LspServer::new();
        {
            let mut folders = server.workspace_folders.lock();
            let mut config_a = perl_lsp_rs_core::config::WorkspaceConfig::default();
            config_a.include_paths = vec!["lib".to_string()];
            config_a.use_perl5lib = false;
            let mut config_b = perl_lsp_rs_core::config::WorkspaceConfig::default();
            config_b.include_paths = vec!["lib".to_string()];
            config_b.use_perl5lib = false;
            folders.push(
                WorkspaceFolderState::new(
                    url::Url::from_directory_path(&folder_a).map_err(|_| "bad uri")?.to_string(),
                )
                .with_path(folder_a.clone())
                .with_effective_workspace_config(config_a),
            );
            folders.push(
                WorkspaceFolderState::new(
                    url::Url::from_directory_path(&folder_b).map_err(|_| "bad uri")?.to_string(),
                )
                .with_path(folder_b.clone())
                .with_effective_workspace_config(config_b),
            );
        }

        let paths = server.include_paths_for_doc(&doc_uri);
        let lib_a = folder_a.join("lib");
        let lib_b = folder_b.join("lib");
        // Both resolved, but they're different absolute paths — no dedup expected here
        assert!(paths.contains(&lib_a), "expected folder_a/lib");
        assert!(paths.contains(&lib_b), "expected folder_b/lib");
        // No duplicates in the result
        assert_eq!(
            paths.len(),
            paths.iter().collect::<std::collections::HashSet<_>>().len(),
            "include_paths_for_doc must not contain duplicate entries"
        );
        Ok(())
    }

    #[test]
    fn include_paths_for_doc_respects_use_perl5lib_false() -> Result<(), Box<dyn std::error::Error>>
    {
        // When use_perl5lib=false, effective_include_paths must not inject PERL5LIB entries.
        // We verify this by building a WorkspaceConfig with an explicit include_paths list and
        // use_perl5lib=false, then ensuring the result matches exactly that list (resolved).
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace)?;
        let doc_uri = url::Url::from_file_path(workspace.join("script.pl"))
            .map_err(|_| "bad uri")?
            .to_string();

        let server = LspServer::new();
        let workspace_uri =
            url::Url::from_directory_path(&workspace).map_err(|_| "bad folder uri")?.to_string();
        {
            let mut folders = server.workspace_folders.lock();
            let mut config = perl_lsp_rs_core::config::WorkspaceConfig::default();
            config.include_paths = vec!["lib".to_string()];
            config.use_perl5lib = false; // env PERL5LIB must be ignored
            folders.push(
                WorkspaceFolderState::new(workspace_uri)
                    .with_path(workspace.clone())
                    .with_effective_workspace_config(config),
            );
        }

        let paths = server.include_paths_for_doc(&doc_uri);
        // Only the configured "lib" path should appear; no PERL5LIB injections.
        assert_eq!(paths, vec![workspace.join("lib")]);
        Ok(())
    }
}
