//! LspServer constructors.
//!
//! All `LspServer::new*` and `LspServer::with_*` constructors live here
//! so that `mod.rs` is limited to the struct definition and core accessors.

use super::{
    Arc, AtomicBool, AtomicI32, AtomicU64, BufReader, ClientCapabilities, FeatureProfile, HashMap,
    HashSet, IndexCoordinator, LspServer, Mutex, Read, ServerConfig, SymbolIndex, UseLibHirCache,
    WorkspaceConfig, Write, exit_policy, io, notebook, outbound, refresh,
};
use perl_lsp_rs_core::runtime::tuning::RuntimeTuning;

/// The transport the default constructors bind.
///
/// In a unit-test build the process stdout is libtest's own event stream.
/// Emitting LSP base-protocol frames there corrupts the `--format json`
/// observation stream that the nightly flake lane parses, and the lane then
/// fails closed with a `STREAM_INVALID` verdict and zero test failures
/// (#18643). Unit-test builds therefore bind a sink instead.
///
/// Tests that need to assert on emitted frames keep the injectable seam:
/// [`LspServer::with_io`] or [`LspServer::with_output`].
#[cfg(test)]
fn default_output_writer() -> Box<dyn Write + Send> {
    Box::new(io::sink())
}

/// The transport the default constructors bind (production).
///
/// In production the server's transport *is* the process stdout, so the
/// default constructors bind it directly: `crates/perl-lsp-rs/src/cli.rs`
/// launches the stdio server through
/// [`LspServer::new_with_feature_profile_and_tuning`]. The unit-test variant
/// of this function documents why a test build must not do the same.
#[cfg(not(test))]
fn default_output_writer() -> Box<dyn Write + Send> {
    Box::new(io::stdout())
}

impl LspServer {
    /// Create a new LSP server
    pub fn new() -> Self {
        Self::new_with_feature_profile(FeatureProfile::current())
    }

    /// Create a new LSP server using an explicit feature profile.
    ///
    /// Runtime tuning defaults to env-derived values (so `PERL_LSP_E2E=1` in
    /// the environment is honoured even when no explicit tuning is supplied).
    /// For deterministic test setups, prefer
    /// [`Self::new_with_tuning`] / [`Self::new_with_feature_profile_and_tuning`].
    pub fn new_with_feature_profile(feature_profile: FeatureProfile) -> Self {
        Self::new_with_feature_profile_and_tuning(feature_profile, RuntimeTuning::from_env())
    }

    /// Create a new LSP server with an explicit runtime tuning, using the
    /// current feature profile.
    pub fn new_with_tuning(runtime_tuning: RuntimeTuning) -> Self {
        Self::new_with_feature_profile_and_tuning(FeatureProfile::current(), runtime_tuning)
    }

    /// Create a new LSP server with an explicit feature profile *and* runtime
    /// tuning. The canonical constructor used by the launcher.
    pub fn new_with_feature_profile_and_tuning(
        feature_profile: FeatureProfile,
        runtime_tuning: RuntimeTuning,
    ) -> Self {
        // Initialize workspace indexing with coordinator lifecycle management
        #[cfg(feature = "workspace")]
        let index_coordinator = Some(Arc::new(IndexCoordinator::new()));

        let default_features = feature_profile.advertised_features();
        let default_feature_ids = feature_profile.build_flags().to_feature_ids();
        let (outbound, outbound_writer_handle) = outbound::spawn_writer(default_output_writer());

        Self {
            documents: Arc::new(Mutex::new(HashMap::new())),
            initialize_requested: AtomicBool::new(false),
            initialized: AtomicBool::new(false),
            position_encoding_session_context: Mutex::new(None),
            shutdown_received: AtomicBool::new(false),
            exit_policy: exit_policy::ExitPolicy::default(),
            connection_exit: Arc::new(tokio::sync::Notify::new()),
            pending_startup_log: Arc::new(Mutex::new(None)),
            #[cfg(feature = "workspace")]
            index_coordinator,
            symbol_index: Arc::new(Mutex::new(SymbolIndex::new())),
            config: Arc::new(Mutex::new(ServerConfig::default())),
            reader: Arc::new(Mutex::new(Box::new(BufReader::new(io::stdin())))),
            outbound,
            outbound_writer_handle: Some(outbound_writer_handle),
            client_capabilities: Mutex::new(ClientCapabilities::default()),
            initial_root_input: Mutex::new(None),
            cancelled: Arc::new(Mutex::new(HashSet::new())),
            pending_request_ids: Arc::new(Mutex::new(HashSet::new())),
            workspace_folders: Arc::new(Mutex::new(Vec::new())),
            workspace_topology_generation: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            workspace_topology_stable: Arc::new(AtomicBool::new(true)),
            workspace_identity_generation: Arc::new(AtomicU64::new(0)),
            dependency_facts_generation: Arc::new(AtomicU64::new(0)),
            stale_dependency_facts: Arc::new(Mutex::new(std::collections::BTreeSet::new())),
            metadata_refresh_serialization: Arc::new(Mutex::new(())),
            workspace_identity_lock: Arc::new(Mutex::new(())),
            single_file_project_config: Arc::new(Mutex::new(None)),
            single_file_project_config_generation: Arc::new(AtomicU64::new(0)),
            root_path: Arc::new(Mutex::new(None)),
            discovered_perltidy_profile: Arc::new(Mutex::new(None)),
            advertised_features: Mutex::new(default_features),
            advertised_feature_ids: Mutex::new(default_feature_ids),
            text_sync_session: Mutex::new(None),
            client_supports_pull_diags: Arc::new(AtomicBool::new(false)),
            workspace_config: Arc::new(Mutex::new(WorkspaceConfig::default())),
            initialization_options_perl_settings: Arc::new(Mutex::new(None)),
            last_client_settings: Arc::new(Mutex::new(None)),
            server_config_baseline: Arc::new(Mutex::new(None)),
            next_request_id: Arc::new(AtomicI32::new(1)),
            pending_workspace_configuration_requests: Arc::new(Mutex::new(HashMap::new())),
            progress_tokens: Arc::new(Mutex::new(HashSet::new())),
            progress_token_to_request: Arc::new(Mutex::new(HashMap::new())),
            refresh_controller: refresh::RefreshController::new(),
            push_diagnostics_sink: super::diagnostics_sink::PushDiagnosticsSink::default(),
            runtime_services: super::runtime_services::RuntimeServices::new(),
            notebook_store: notebook::NotebookStore::new(),
            trace_level: Arc::new(Mutex::new("off".to_string())),
            stream_session_manager: super::stream_session::StreamSessionManager::new(),
            resolve_session_authenticator: Mutex::new(super::resolve_session::new_session_authenticator()),
            feature_profile,
            runtime_tuning,
            workspace_indexing_invocation_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(any(test, feature = "expose_lsp_test_api"))]
            readiness_receipt_observer_id: AtomicU64::new(0),
            #[cfg(feature = "workspace")]
            workspace_readiness_receipt: Arc::new(Mutex::new(
                crate::runtime::readiness::WorkspaceReadinessReceipt::default(),
            )),
            #[cfg(all(feature = "workspace", any(test, feature = "expose_lsp_test_api")))]
            workspace_indexing_start_gate: Arc::new(std::sync::Mutex::new(None)),
            pod_cache: Arc::new(Mutex::new(HashMap::new())),
            pending_index_task_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            parse_cancel_flags: Arc::new(Mutex::new(HashMap::new())),
            backing_file_transitions: Arc::new(Mutex::new(HashMap::new())),
            pull_diagnostics_orchestrator: super::diagnostics::PullDiagnosticsOrchestrator::new(),
            provider_decision_traces: Arc::new(Mutex::new(HashMap::new())),
            semantic_tokens_cache: Arc::new(Mutex::new(HashMap::new())),
            module_scan_cache: Arc::new(
                perl_lsp_rs_core::providers::completion::module_scan_cache::ModuleCompletionScanCache::new(),
            ),
            module_resolution_negative_cache: Arc::new(
                super::lifecycle::module_resolution::ModuleResolutionNegativeCache::default(),
            ),
            use_lib_hir_cache: Arc::new(Mutex::new(UseLibHirCache::default())),
            #[cfg(feature = "workspace")]
            indexing_in_progress: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "workspace")]
            diagnostics_pulled_during_scan: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "workspace")]
            indexing_rescan_pending: Arc::new(AtomicBool::new(false)),
            indexing_transition_lock: Arc::new(Mutex::new(())),
            #[cfg(any(test, feature = "expose_lsp_test_api"))]
            workspace_transition_test_gate: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(all(feature = "workspace", any(test, feature = "expose_lsp_test_api")))]
            indexing_commit_gate: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(all(test, feature = "workspace"))]
            live_index_prepared_gate: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(all(test, feature = "workspace"))]
            indexing_scan_observation: Arc::new(Mutex::new(None)),
            #[cfg(feature = "workspace")]
            permission_denied_shown: Arc::new(AtomicBool::new(false)),
            root_undetected_shown: Arc::new(AtomicBool::new(false)),
            core_module_notice_shown: Arc::new(AtomicBool::new(false)),
            module_ambiguity_notices: Arc::new(Default::default()),
            #[cfg(test)]
            module_ambiguity_probe_gate: Mutex::new(None),

            #[cfg(any(test, feature = "expose_lsp_test_api"))]
            formatter_runtime_override: Mutex::new(None),

            session_warning_dedup: super::session_warning_dedup::SessionWarningDedupStore::default(),
            #[cfg(test)]
            diagnostic_after_snapshot_hook: Mutex::new(None),
            document_symbols_sink: super::document_symbols_sink::DocumentSymbolsSink::default(),
            active_document_readiness: super::readiness::ActiveDocumentParserReadiness::default(),
            #[cfg(test)]
            document_symbols_before_commit_hook: Mutex::new(None),
            #[cfg(test)]
            document_symbols_before_install_hook: Mutex::new(None),
            ai_inline_backend: Mutex::new(None),
            #[cfg(feature = "incremental")]
            incremental_eager: AtomicBool::new(false),
        }
    }

    /// Opt into eagerly maintaining the per-document incremental parsing state
    /// (`incremental_doc` / `incremental_state`) inside the `didChange` mutation
    /// critical section.
    ///
    /// Off by default. The committed AST that providers read always comes from
    /// the full parse; the incremental fields feed nothing on the read path, so
    /// maintaining them on every keystroke is pure overhead unless the dormant
    /// incremental fast-path is itself being exercised. Enabling it changes
    /// neither the committed AST, parse errors, parent map, nor the stale-read
    /// generation semantics — only whether those two fields are kept populated.
    #[cfg(feature = "incremental")]
    pub fn set_incremental_eager(&self, enabled: bool) {
        self.incremental_eager.store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    /// Scope the LSP `exit` notification to the sending connection
    /// (#17331).
    ///
    /// Multi-session transports (socket mode) must keep the process — the
    /// listener and every concurrent session — alive when one client follows
    /// the spec's `shutdown` → `exit` teardown. With this policy the exit
    /// handler settles this connection's outbound writer and then releases
    /// only this connection's serve loop; stdio keeps the default
    /// process-exit semantics because its single client owns the process.
    pub fn exit_ends_connection(mut self) -> Self {
        self.exit_policy = exit_policy::ExitPolicy::EndConnection;
        self
    }

    /// Create a new LSP server with custom I/O (for testing)
    ///
    /// This constructor allows you to provide custom Read and Write trait objects
    /// for testing purposes, enabling you to test LSP protocol edge cases without
    /// requiring actual stdin/stdout or process spawning.
    ///
    /// # Parameters
    ///
    /// - `reader`: A boxed reader implementing `Read + Send` for reading LSP messages
    /// - `writer`: A boxed writer implementing `Write + Send` for writing LSP responses
    ///
    /// # Thread Safety
    ///
    /// Both reader and writer are automatically wrapped in `Arc<Mutex<...>>` to ensure
    /// thread-safe access. The server can safely be used from multiple threads.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use std::io::Cursor;
    /// use perl_lsp::LspServer;
    ///
    /// let input = Cursor::new(Vec::new());
    /// let output = Vec::new();
    ///
    /// let server = LspServer::with_io(
    ///     Box::new(input),
    ///     Box::new(output)
    /// );
    /// ```
    #[allow(clippy::boxed_local)] // reader is intentionally unused for API compatibility
    pub fn with_io<R, W>(reader: Box<R>, writer: Box<W>) -> Self
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        Self::with_io_and_feature_profile(reader, writer, FeatureProfile::current())
    }

    /// Create a new LSP server with custom I/O and explicit feature profile.
    pub fn with_io_and_feature_profile<R, W>(
        reader: Box<R>,
        writer: Box<W>,
        feature_profile: FeatureProfile,
    ) -> Self
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        Self::with_io_feature_profile_and_tuning(
            reader,
            writer,
            feature_profile,
            RuntimeTuning::from_env(),
        )
    }

    /// Create a new LSP server with custom I/O, explicit feature profile, and
    /// explicit runtime tuning. Used by integration tests that need to exercise
    /// e2e-mode behavior without relying on process env vars.
    pub fn with_io_feature_profile_and_tuning<R, W>(
        reader: Box<R>,
        writer: Box<W>,
        feature_profile: FeatureProfile,
        runtime_tuning: RuntimeTuning,
    ) -> Self
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        // Initialize workspace indexing with coordinator lifecycle management
        #[cfg(feature = "workspace")]
        let index_coordinator = Some(Arc::new(IndexCoordinator::new()));

        let default_features = feature_profile.advertised_features();
        let default_feature_ids = feature_profile.build_flags().to_feature_ids();
        let (outbound, outbound_writer_handle) =
            outbound::spawn_writer(writer as Box<dyn Write + Send>);

        Self {
            documents: Arc::new(Mutex::new(HashMap::new())),
            initialize_requested: AtomicBool::new(false),
            initialized: AtomicBool::new(false),
            position_encoding_session_context: Mutex::new(None),
            shutdown_received: AtomicBool::new(false),
            exit_policy: exit_policy::ExitPolicy::default(),
            connection_exit: Arc::new(tokio::sync::Notify::new()),
            pending_startup_log: Arc::new(Mutex::new(None)),
            #[cfg(feature = "workspace")]
            index_coordinator,
            symbol_index: Arc::new(Mutex::new(SymbolIndex::new())),
            config: Arc::new(Mutex::new(ServerConfig::default())),
            reader: Arc::new(Mutex::new(Box::new(BufReader::new(reader)))),
            outbound,
            outbound_writer_handle: Some(outbound_writer_handle),
            client_capabilities: Mutex::new(ClientCapabilities::default()),
            initial_root_input: Mutex::new(None),
            cancelled: Arc::new(Mutex::new(HashSet::new())),
            pending_request_ids: Arc::new(Mutex::new(HashSet::new())),
            workspace_folders: Arc::new(Mutex::new(Vec::new())),
            workspace_topology_generation: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            workspace_topology_stable: Arc::new(AtomicBool::new(true)),
            workspace_identity_generation: Arc::new(AtomicU64::new(0)),
            dependency_facts_generation: Arc::new(AtomicU64::new(0)),
            stale_dependency_facts: Arc::new(Mutex::new(std::collections::BTreeSet::new())),
            metadata_refresh_serialization: Arc::new(Mutex::new(())),
            workspace_identity_lock: Arc::new(Mutex::new(())),
            single_file_project_config: Arc::new(Mutex::new(None)),
            single_file_project_config_generation: Arc::new(AtomicU64::new(0)),
            root_path: Arc::new(Mutex::new(None)),
            discovered_perltidy_profile: Arc::new(Mutex::new(None)),
            advertised_features: Mutex::new(default_features),
            advertised_feature_ids: Mutex::new(default_feature_ids),
            text_sync_session: Mutex::new(None),
            client_supports_pull_diags: Arc::new(AtomicBool::new(false)),
            workspace_config: Arc::new(Mutex::new(WorkspaceConfig::default())),
            initialization_options_perl_settings: Arc::new(Mutex::new(None)),
            last_client_settings: Arc::new(Mutex::new(None)),
            server_config_baseline: Arc::new(Mutex::new(None)),
            next_request_id: Arc::new(AtomicI32::new(1)),
            pending_workspace_configuration_requests: Arc::new(Mutex::new(HashMap::new())),
            progress_tokens: Arc::new(Mutex::new(HashSet::new())),
            progress_token_to_request: Arc::new(Mutex::new(HashMap::new())),
            refresh_controller: refresh::RefreshController::new(),
            push_diagnostics_sink: super::diagnostics_sink::PushDiagnosticsSink::default(),
            runtime_services: super::runtime_services::RuntimeServices::new(),
            notebook_store: notebook::NotebookStore::new(),
            trace_level: Arc::new(Mutex::new("off".to_string())),
            stream_session_manager: super::stream_session::StreamSessionManager::new(),
            resolve_session_authenticator: Mutex::new(super::resolve_session::new_session_authenticator()),
            feature_profile,
            runtime_tuning,
            workspace_indexing_invocation_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(any(test, feature = "expose_lsp_test_api"))]
            readiness_receipt_observer_id: AtomicU64::new(0),
            #[cfg(feature = "workspace")]
            workspace_readiness_receipt: Arc::new(Mutex::new(
                crate::runtime::readiness::WorkspaceReadinessReceipt::default(),
            )),
            #[cfg(all(feature = "workspace", any(test, feature = "expose_lsp_test_api")))]
            workspace_indexing_start_gate: Arc::new(std::sync::Mutex::new(None)),
            pod_cache: Arc::new(Mutex::new(HashMap::new())),
            pending_index_task_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            parse_cancel_flags: Arc::new(Mutex::new(HashMap::new())),
            backing_file_transitions: Arc::new(Mutex::new(HashMap::new())),
            pull_diagnostics_orchestrator: super::diagnostics::PullDiagnosticsOrchestrator::new(),
            provider_decision_traces: Arc::new(Mutex::new(HashMap::new())),
            semantic_tokens_cache: Arc::new(Mutex::new(HashMap::new())),
            module_scan_cache: Arc::new(
                perl_lsp_rs_core::providers::completion::module_scan_cache::ModuleCompletionScanCache::new(),
            ),
            module_resolution_negative_cache: Arc::new(
                super::lifecycle::module_resolution::ModuleResolutionNegativeCache::default(),
            ),
            use_lib_hir_cache: Arc::new(Mutex::new(UseLibHirCache::default())),
            #[cfg(feature = "workspace")]
            indexing_in_progress: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "workspace")]
            diagnostics_pulled_during_scan: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "workspace")]
            indexing_rescan_pending: Arc::new(AtomicBool::new(false)),
            indexing_transition_lock: Arc::new(Mutex::new(())),
            #[cfg(any(test, feature = "expose_lsp_test_api"))]
            workspace_transition_test_gate: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(all(feature = "workspace", any(test, feature = "expose_lsp_test_api")))]
            indexing_commit_gate: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(all(test, feature = "workspace"))]
            live_index_prepared_gate: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(all(test, feature = "workspace"))]
            indexing_scan_observation: Arc::new(Mutex::new(None)),
            #[cfg(feature = "workspace")]
            permission_denied_shown: Arc::new(AtomicBool::new(false)),
            root_undetected_shown: Arc::new(AtomicBool::new(false)),
            core_module_notice_shown: Arc::new(AtomicBool::new(false)),
            module_ambiguity_notices: Arc::new(Default::default()),
            #[cfg(test)]
            module_ambiguity_probe_gate: Mutex::new(None),

            #[cfg(any(test, feature = "expose_lsp_test_api"))]
            formatter_runtime_override: Mutex::new(None),

            session_warning_dedup: super::session_warning_dedup::SessionWarningDedupStore::default(),
            #[cfg(test)]
            diagnostic_after_snapshot_hook: Mutex::new(None),
            document_symbols_sink: super::document_symbols_sink::DocumentSymbolsSink::default(),
            active_document_readiness: super::readiness::ActiveDocumentParserReadiness::default(),
            #[cfg(test)]
            document_symbols_before_commit_hook: Mutex::new(None),
            #[cfg(test)]
            document_symbols_before_install_hook: Mutex::new(None),
            ai_inline_backend: Mutex::new(None),
            #[cfg(feature = "incremental")]
            incremental_eager: AtomicBool::new(false),
        }
    }

    /// Create a new LSP server with custom output (for testing)
    ///
    /// **Deprecated**: Use `with_io()` instead for full control over I/O.
    /// This method is maintained for backward compatibility.
    pub fn with_output(output: Arc<Mutex<Box<dyn Write + Send>>>) -> Self {
        Self::with_output_and_feature_profile(output, FeatureProfile::current())
    }

    /// Create a new LSP server with custom output and explicit feature profile.
    pub fn with_output_and_feature_profile(
        output: Arc<Mutex<Box<dyn Write + Send>>>,
        feature_profile: FeatureProfile,
    ) -> Self {
        Self::with_output_feature_profile_and_tuning(
            output,
            feature_profile,
            RuntimeTuning::from_env(),
        )
    }

    /// Create a new LSP server with custom output, explicit feature profile,
    /// and explicit runtime tuning.
    pub fn with_output_feature_profile_and_tuning(
        output: Arc<Mutex<Box<dyn Write + Send>>>,
        feature_profile: FeatureProfile,
        runtime_tuning: RuntimeTuning,
    ) -> Self {
        // Initialize workspace indexing with coordinator lifecycle management
        #[cfg(feature = "workspace")]
        let index_coordinator = Some(Arc::new(IndexCoordinator::new()));

        let default_features = feature_profile.advertised_features();
        let default_feature_ids = feature_profile.build_flags().to_feature_ids();
        let (outbound, outbound_writer_handle) = outbound::spawn_writer_shared(output);

        Self {
            documents: Arc::new(Mutex::new(HashMap::new())),
            initialize_requested: AtomicBool::new(false),
            initialized: AtomicBool::new(false),
            position_encoding_session_context: Mutex::new(None),
            shutdown_received: AtomicBool::new(false),
            exit_policy: exit_policy::ExitPolicy::default(),
            connection_exit: Arc::new(tokio::sync::Notify::new()),
            pending_startup_log: Arc::new(Mutex::new(None)),
            #[cfg(feature = "workspace")]
            index_coordinator,
            symbol_index: Arc::new(Mutex::new(SymbolIndex::new())),
            config: Arc::new(Mutex::new(ServerConfig::default())),
            reader: Arc::new(Mutex::new(Box::new(BufReader::new(io::stdin())))),
            outbound,
            outbound_writer_handle: Some(outbound_writer_handle),
            client_capabilities: Mutex::new(ClientCapabilities::default()),
            initial_root_input: Mutex::new(None),
            cancelled: Arc::new(Mutex::new(HashSet::new())),
            pending_request_ids: Arc::new(Mutex::new(HashSet::new())),
            workspace_folders: Arc::new(Mutex::new(Vec::new())),
            workspace_topology_generation: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            workspace_topology_stable: Arc::new(AtomicBool::new(true)),
            workspace_identity_generation: Arc::new(AtomicU64::new(0)),
            dependency_facts_generation: Arc::new(AtomicU64::new(0)),
            stale_dependency_facts: Arc::new(Mutex::new(std::collections::BTreeSet::new())),
            metadata_refresh_serialization: Arc::new(Mutex::new(())),
            workspace_identity_lock: Arc::new(Mutex::new(())),
            single_file_project_config: Arc::new(Mutex::new(None)),
            single_file_project_config_generation: Arc::new(AtomicU64::new(0)),
            root_path: Arc::new(Mutex::new(None)),
            discovered_perltidy_profile: Arc::new(Mutex::new(None)),
            advertised_features: Mutex::new(default_features),
            advertised_feature_ids: Mutex::new(default_feature_ids),
            text_sync_session: Mutex::new(None),
            client_supports_pull_diags: Arc::new(AtomicBool::new(false)),
            workspace_config: Arc::new(Mutex::new(WorkspaceConfig::default())),
            initialization_options_perl_settings: Arc::new(Mutex::new(None)),
            last_client_settings: Arc::new(Mutex::new(None)),
            server_config_baseline: Arc::new(Mutex::new(None)),
            next_request_id: Arc::new(AtomicI32::new(1)),
            pending_workspace_configuration_requests: Arc::new(Mutex::new(HashMap::new())),
            progress_tokens: Arc::new(Mutex::new(HashSet::new())),
            progress_token_to_request: Arc::new(Mutex::new(HashMap::new())),
            refresh_controller: refresh::RefreshController::new(),
            push_diagnostics_sink: super::diagnostics_sink::PushDiagnosticsSink::default(),
            runtime_services: super::runtime_services::RuntimeServices::new(),
            notebook_store: notebook::NotebookStore::new(),
            trace_level: Arc::new(Mutex::new("off".to_string())),
            stream_session_manager: super::stream_session::StreamSessionManager::new(),
            resolve_session_authenticator: Mutex::new(super::resolve_session::new_session_authenticator()),
            feature_profile,
            runtime_tuning,
            workspace_indexing_invocation_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(any(test, feature = "expose_lsp_test_api"))]
            readiness_receipt_observer_id: AtomicU64::new(0),
            #[cfg(feature = "workspace")]
            workspace_readiness_receipt: Arc::new(Mutex::new(
                crate::runtime::readiness::WorkspaceReadinessReceipt::default(),
            )),
            #[cfg(all(feature = "workspace", any(test, feature = "expose_lsp_test_api")))]
            workspace_indexing_start_gate: Arc::new(std::sync::Mutex::new(None)),
            pod_cache: Arc::new(Mutex::new(HashMap::new())),
            pending_index_task_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            parse_cancel_flags: Arc::new(Mutex::new(HashMap::new())),
            backing_file_transitions: Arc::new(Mutex::new(HashMap::new())),
            pull_diagnostics_orchestrator: super::diagnostics::PullDiagnosticsOrchestrator::new(),
            provider_decision_traces: Arc::new(Mutex::new(HashMap::new())),
            semantic_tokens_cache: Arc::new(Mutex::new(HashMap::new())),
            module_scan_cache: Arc::new(
                perl_lsp_rs_core::providers::completion::module_scan_cache::ModuleCompletionScanCache::new(),
            ),
            module_resolution_negative_cache: Arc::new(
                super::lifecycle::module_resolution::ModuleResolutionNegativeCache::default(),
            ),
            use_lib_hir_cache: Arc::new(Mutex::new(UseLibHirCache::default())),
            #[cfg(feature = "workspace")]
            indexing_in_progress: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "workspace")]
            diagnostics_pulled_during_scan: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "workspace")]
            indexing_rescan_pending: Arc::new(AtomicBool::new(false)),
            indexing_transition_lock: Arc::new(Mutex::new(())),
            #[cfg(any(test, feature = "expose_lsp_test_api"))]
            workspace_transition_test_gate: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(all(feature = "workspace", any(test, feature = "expose_lsp_test_api")))]
            indexing_commit_gate: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(all(test, feature = "workspace"))]
            live_index_prepared_gate: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(all(test, feature = "workspace"))]
            indexing_scan_observation: Arc::new(Mutex::new(None)),
            #[cfg(feature = "workspace")]
            permission_denied_shown: Arc::new(AtomicBool::new(false)),
            root_undetected_shown: Arc::new(AtomicBool::new(false)),
            core_module_notice_shown: Arc::new(AtomicBool::new(false)),
            module_ambiguity_notices: Arc::new(Default::default()),
            #[cfg(test)]
            module_ambiguity_probe_gate: Mutex::new(None),

            #[cfg(any(test, feature = "expose_lsp_test_api"))]
            formatter_runtime_override: Mutex::new(None),

            session_warning_dedup: super::session_warning_dedup::SessionWarningDedupStore::default(),
            #[cfg(test)]
            diagnostic_after_snapshot_hook: Mutex::new(None),
            document_symbols_sink: super::document_symbols_sink::DocumentSymbolsSink::default(),
            active_document_readiness: super::readiness::ActiveDocumentParserReadiness::default(),
            #[cfg(test)]
            document_symbols_before_commit_hook: Mutex::new(None),
            #[cfg(test)]
            document_symbols_before_install_hook: Mutex::new(None),
            ai_inline_backend: Mutex::new(None),
            #[cfg(feature = "incremental")]
            incremental_eager: AtomicBool::new(false),
        }
    }
}

impl Default for LspServer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
impl LspServer {
    /// Test helper: drive a real initialize so the session is accepted.
    ///
    /// Setting [`Self::initialize_requested`] alone must not open serving;
    /// tests that need a live session run the real acceptance path, which
    /// also publishes the active position-encoding context.
    pub(crate) fn test_mark_initialize_session_accepted(&self) {
        let Ok(Some(_)) = self.handle_initialize(None) else {
            unreachable!("default initialize must accept in tests");
        };
    }
}

impl Drop for LspServer {
    fn drop(&mut self) {
        self.runtime_services.settle_and_report_on_server_drop();

        let outbound = std::mem::replace(&mut self.outbound, outbound::closed_sender());
        drop(outbound);

        if let Some(handle) = self.outbound_writer_handle.take() {
            match handle.join() {
                Ok(outcome) => outcome.report_settlement(),
                Err(_) => {
                    tracing::error!("outbound writer thread panicked before terminal settlement")
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::unwrap_used,
        reason = "tracked conversion debt: https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/3021"
    )]
    use super::*;
    use serde_json::json;
    use std::io::{self, Cursor};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    struct SlowVecWriter {
        inner: Arc<Mutex<Vec<u8>>>,
        pause: Duration,
    }

    impl Write for SlowVecWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            thread::sleep(self.pause);
            self.inner.lock().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn drop_waits_for_writer_flush_after_closing_sender() {
        let output = Arc::new(Mutex::new(Vec::new()));
        let writer = SlowVecWriter { inner: Arc::clone(&output), pause: Duration::from_millis(60) };
        let server = LspServer::with_io(Box::new(Cursor::new(Vec::<u8>::new())), Box::new(writer));

        server.notify("window/logMessage", json!({"type": 4, "message": "flush me"})).unwrap();

        let start = Instant::now();
        drop(server);

        assert!(
            start.elapsed() >= Duration::from_millis(40),
            "drop returned before the writer thread had time to flush"
        );

        let bytes = output.lock().clone();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("window/logMessage"));
        assert!(text.contains("flush me"));
    }

    /// #8402: dropping a server whose outbound writer already failed on its
    /// sink must settle promptly through the typed terminal outcome rather
    /// than deadlocking, and the settlement record must name the first
    /// causal sink error — the `ConnectionAborted` write failure — so the
    /// failure surface is observable instead of silently discarded.
    #[test]
    fn drop_with_failed_outbound_writer_does_not_deadlock() {
        struct FailingWriter;

        impl Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "controlled write failure (#8402)",
                ))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        // Statically observe the causal error path of the controlled sink:
        // `FailingWriter::write` fails with ConnectionAborted, and the writer
        // loop turns that exact error into the typed first cause reported in
        // the settlement record asserted below.
        let mut probe_sink = FailingWriter;
        let probe = probe_sink.write(&[]);
        assert!(
            matches!(&probe, Err(err) if err.kind() == io::ErrorKind::ConnectionAborted),
            "controlled writer must fail writes with ConnectionAborted, got {probe:?}"
        );

        let server =
            LspServer::with_io(Box::new(Cursor::new(Vec::<u8>::new())), Box::new(FailingWriter));
        let _ = server.notify("window/logMessage", json!({"type": 4, "message": "settle"}));

        let dropper = thread::spawn(move || {
            // Capture on this thread: Drop reports settlement while joining
            // the writer thread's terminal outcome.
            let records = outbound::tests::capture_tracing_records(|| drop(server));
            assert!(
                records.contains("outbound writer settled: transport I/O failure"),
                "failed-writer drop must settle with the transport I/O failure record, got: {records}"
            );
            assert!(
                records.contains("phase=\"write\""),
                "settlement must record the write phase, got: {records}"
            );
            assert!(
                records.contains("error_kind=connection aborted"),
                "settlement must preserve the first causal sink error kind, got: {records}"
            );
            assert!(
                !records.contains("error_kind=broken pipe"),
                "later channel-closed observations must not overwrite the first cause, got: {records}"
            );
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while !dropper.is_finished() {
            assert!(
                Instant::now() < deadline,
                "server drop must not deadlock on a failed outbound writer"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(dropper.join().is_ok(), "drop thread must not panic");
    }

    /// #18643: the default constructors must not bind the process stdout in a
    /// unit-test build.
    ///
    /// In a unit-test build the process stdout is libtest's own event stream.
    /// The nightly flake lane parses that stream as `--format json`, so an LSP
    /// base-protocol frame written to stdout corrupts the observation and the
    /// lane fails closed with a `STREAM_INVALID` verdict and zero test
    /// failures. Production keeps stdout because the server's transport *is*
    /// the process stdout (`crates/perl-lsp-rs/src/cli.rs`).
    ///
    /// The assertion is about what the *process* wrote to stdout, which a
    /// same-process test cannot observe: libtest captures `print!` but not
    /// writes to file descriptor 1. The probe therefore runs in a child
    /// process whose stdout the parent captures.
    mod stdout_isolation {
        use super::*;
        use serde_json::json;

        /// Selects which constructor the child probe exercises.
        const CHILD_MODE: &str = "PERL_LSP_STDOUT_PROBE_MODE";

        /// Child side: emit one framed notification through the selected
        /// constructor, then drop the server so the writer thread is joined
        /// and the frame is flushed before the process exits.
        #[test]
        fn stdout_probe_child_emits_frame() {
            let Ok(mode) = std::env::var(CHILD_MODE) else {
                return;
            };
            let server = if mode == "explicit-stdout" {
                LspServer::with_io(
                    Box::new(std::io::Cursor::new(Vec::<u8>::new())),
                    Box::new(std::io::stdout()),
                )
            } else {
                LspServer::new()
            };
            let _ = server.notify("window/logMessage", json!({"type": 4, "message": "probe"}));
            drop(server);
        }

        fn run_probe_child(mode: &str) -> String {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("stdout_probe_child_emits_frame")
                .arg("--nocapture")
                .env(CHILD_MODE, mode)
                .output()
                .unwrap();
            assert!(output.status.success(), "stdout probe child failed: {output:?}");
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            assert!(
                stdout.contains("1 passed"),
                "stdout probe child must execute exactly one test, not an empty filter selection; \
                 output: {stdout}"
            );
            stdout
        }

        #[test]
        fn default_constructor_keeps_process_stdout_clean() {
            // Positive control: an explicitly stdout-bound writer must be
            // observable on stdout. Without it the negative assertion below
            // would be vacuous — a probe that cannot see frames would pass
            // against the defect as readily as against the repair.
            let control = run_probe_child("explicit-stdout");
            assert!(
                control.contains("Content-Length:"),
                "positive control must observe a framed notification on stdout; output: {control}"
            );

            let default = run_probe_child("default");
            assert!(
                !default.contains("Content-Length:"),
                "the default constructor must not write LSP frames to the process stdout; \
                 output: {default}"
            );
        }
    }
}
