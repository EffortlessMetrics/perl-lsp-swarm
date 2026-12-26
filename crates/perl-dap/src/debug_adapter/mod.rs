//! Debug Adapter Protocol (DAP) implementation for Perl debugging
//!
//! This module provides a DAP server that integrates with Perl's built-in debugger
//! to enable debugging support in VSCode and other DAP-compatible editors.

mod breakpoints;
mod data_breakpoints;
mod evaluation;
mod execution;
mod frames;
mod logpoint;
mod operation_broker;
mod output;
mod patterns;
mod process;
mod reload_route;
mod variables;

#[cfg(test)]
mod dap_outbound_backpressure_tests;
mod dispatch;
mod parsing;
mod regexes;
pub(crate) mod safe_eval;
mod session;
mod sync_utils;
mod tcp_attach_forwarder;
mod transport;
pub mod var_ref;
mod variable_cache;

// Single-authority re-exports of the standard DAP command list, consumed
// by the reload contract's protocol-surface collision check (#10097). The
// list itself is enumerated only by tests.
pub(crate) use dispatch::DapRequestRoute;
#[cfg(test)]
pub(crate) use dispatch::SUPPORTED_COMMANDS;
pub(crate) use dispatch::is_supported_dap_command;

use crate::breakpoint::{AstBreakpointValidator, BreakpointValidator};
use crate::eval::{ReplTrustPolicy, SafeEvaluator};
use crate::feature_catalog::has_feature as catalog_has_feature;
use crate::inline_values::{collect_inline_values_with_runtime, extract_variable_names};
use crate::protocol::{
    BreakpointLocation, BreakpointLocationsArguments, BreakpointLocationsResponseBody,
    CancelArguments, CompletionItem, CompletionsArguments, CompletionsResponseBody,
    ContinueResponseBody, DataBreakpointInfoArguments, DataBreakpointInfoResponseBody,
    DisconnectArguments, EvaluateArguments, EvaluateResponseBody, ExceptionDetails,
    ExceptionInfoArguments, ExceptionInfoResponseBody, GotoArguments, GotoTarget,
    GotoTargetsArguments, GotoTargetsResponseBody, InlineValuesArguments, InlineValuesResponseBody,
    LoadedSourcesResponseBody, Module, ModulesArguments, ModulesResponseBody, RestartArguments,
    Scope, ScopesArguments, ScopesResponseBody, SetDataBreakpointsArguments,
    SetDataBreakpointsResponseBody, SetExceptionBreakpointsArguments, SetExpressionArguments,
    SetExpressionResponseBody, SetFunctionBreakpointsArguments, SetVariableArguments,
    SetVariableResponseBody, SourceArguments, SourceResponseBody, StackTraceArguments,
    TerminateArguments, VariablesArguments,
};
use crate::stack::{PerlStackParser, is_internal_frame_name_and_path};
use crate::tcp_attach::{DapEvent, TcpAttachConfig, TcpAttachSession};
use crate::types::{Source, StackFrame, Variable};
use crate::variables::{PerlVariableRenderer, RenderedVariable, VariableParser, VariableRenderer};
use perl_lexer::DAP_COMPLETION_KEYWORDS;
use perl_lsp_rs_core::transport::framing::ContentLengthFramer;
use perl_module::module_path_to_name;
use perl_source_identity::ContentDigest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::breakpoints::{BreakpointStore, EngineBreakpointHitOutcome};
use crate::debug_adapter::data_breakpoints::DataBreakpointRecord;
use crate::debug_adapter::session::{DebugSession, DebugState, ResumeMode};
use crate::debug_adapter::variable_cache::CachedVariable;
#[cfg(any(test, feature = "test-helpers"))]
use crate::debug_adapter::variable_cache::VariableCache;
use crate::debug_adapter::variable_cache::{VariableCacheKind, slice_variables};
#[cfg(any(test, feature = "test-helpers"))]
use crate::reload::RuntimeModuleGenerationClock;
use crate::security;
use crate::security::launch_authority::LaunchAuthority;
// The production SIGTERM grace budget is referenced only by the unix branch
// of `terminate_child_process_with_outcome`; the test-build budget helper
// replaces it everywhere else (#17173).
#[cfg(unix)]
use patterns::DEBUG_SESSION_TERMINATE_WAIT_MS;
use patterns::{
    DEBUGGER_QUERY_WAIT_MS, EVENT_QUEUE_CAPACITY, RECENT_OUTPUT_MAX_LINES, RecentOutputBuffer,
    RecentOutputLine, ansi_escape_re, assignment_ops_re, context_re, dangerous_ops_re,
    debug_session_terminate_wait_ms, deref_re, die_suffix_re, error_re, exception_re, glob_re,
    inc_re, is_valid_function_breakpoint_name, is_valid_set_variable_name, prompt_re,
    regex_mutation_re, stack_frame_re, warning_re,
};
use safe_eval::validate_safe_expression;
pub use sync_utils::{DapMessageWithEpoch, DrainEpoch};
use sync_utils::{EventSender, lock_or_recover};

#[derive(Debug, Default)]
struct TerminationState {
    generation: u64,
    emitted: bool,
    terminal_committed: bool,
}

/// Check if the match is an escape sequence (preceded by backslash)
fn is_escape_sequence(s: &str, match_start: usize) -> bool {
    if match_start == 0 {
        return false;
    }
    s.as_bytes()[match_start - 1] == b'\\'
}

/// Deserialize a DAP request's arguments into a typed struct with an honest
/// error message (#9588).
///
/// `Ok(args)` requires well-formed arguments; `None` arguments report
/// `Missing arguments`, and malformed JSON (including an unsupported option
/// inside a `ValueFormat` object, which `deny_unknown_fields` rejects) reports
/// `Invalid arguments: <serde error>` instead of masquerading as missing
/// arguments. All `ValueFormat` request families share this single behavior.
pub(super) fn parse_dap_arguments<T: serde::de::DeserializeOwned>(
    arguments: Option<Value>,
) -> Result<T, String> {
    match arguments {
        None => Err("Missing arguments".to_string()),
        Some(value) => {
            serde_json::from_value(value).map_err(|error| format!("Invalid arguments: {error}"))
        }
    }
}

/// DAP server that handles debug sessions
pub struct DebugAdapter {
    /// Whether this adapter is serving the proven native stdio transport.
    /// Direct/in-process and peer frontends remain fail-closed for cancellation.
    native_stdio_transport: bool,
    /// Sequence number for messages
    seq: Arc<Mutex<i64>>,
    /// Active debug session (process-based)
    session: Arc<Mutex<Option<DebugSession>>>,
    /// A replacement child whose cleanup was not confirmed; retained so a
    /// later terminal cleanup can retry it instead of losing ownership.
    rejected_child: Arc<Mutex<Option<Child>>>,
    /// Legacy signal-control state, dead for production attach requests.
    /// Only the test/test-helpers seed can populate this field; retained readers
    /// characterize legacy cleanup and signal failure, not supported PID attach.
    /// Removal owner: #8109; retention expires 2026-10-13. Real native attach
    /// requires #6684's transport/session proof rather than reviving this state.
    attached_pid: Arc<Mutex<Option<u32>>>,
    /// TCP attach session (for connecting to running debugger)
    tcp_session: Arc<Mutex<Option<TcpAttachSession>>>,
    /// Breakpoints store
    breakpoints: BreakpointStore,
    /// Keeps the debugger's breakpoints in line with the store.
    engine_breakpoints: breakpoints::EngineBreakpointSync,
    /// Thread ID counter
    ///
    /// Atomic rather than lock-based: a poisoned-mutex fallback that returned
    /// a previously minted constant (e.g. `1`) could revive a stale execution
    /// context id after a session replacement (#8294). Allocation must have
    /// no failure path that reuses an id.
    thread_counter: Arc<AtomicI32>,
    /// Bounded output channel for sending events to client
    event_sender: Option<EventSender>,
    /// Ensures competing session shutdown paths emit one terminal event per session.
    termination_state: Arc<Mutex<TerminationState>>,
    /// Bounded history of debugger output for stack/variable/evaluate parsing
    recent_output: Arc<Mutex<RecentOutputBuffer>>,
    /// Function breakpoints (`setFunctionBreakpoints`) stored with REPLACE semantics
    function_breakpoints: Arc<Mutex<Vec<String>>>,
    /// Monotonic IDs for function breakpoints
    next_function_breakpoint_id: Arc<Mutex<i64>>,
    /// Exception breakpoint policy: break on `die`/uncaught exception output.
    exception_break_on_die: Arc<Mutex<bool>>,
    /// Exception breakpoint policy: break on `warn`/carp/cluck output.
    exception_break_on_warn: Arc<Mutex<bool>>,
    /// The same policy where the running program can read it (#9081).
    exception_filters: Arc<Mutex<Option<process::exception_stops::ExceptionFilterFile>>>,
    /// Unique marker IDs used to frame debugger output per command.
    debugger_output_marker: Arc<AtomicU64>,
    /// Test-observable count of framed debugger query writes.
    debugger_query_count: Arc<AtomicU64>,
    /// Data breakpoints (watchpoints) stored with REPLACE semantics
    /// Legacy retained slot: the #9091 fail-closed request path neither reads
    /// nor writes it; lifecycle cleanup retires it at its own boundary.
    #[allow(dead_code)]
    data_breakpoints: Arc<Mutex<Vec<DataBreakpointRecord>>>,
    /// Last exception message captured by the output reader (for exceptionInfo)
    last_exception_message: Arc<Mutex<Option<String>>>,
    /// When the program was last resumed. perl5db drops an interrupt that
    /// arrives before it has read the resume command, so a Pause this soon
    /// after a resume has to be checked and repeated (#19878).
    resumed_at: Arc<Mutex<Option<Instant>>>,
    /// Stored launch arguments for restart support
    last_launch_args: Arc<Mutex<Option<Value>>>,
    /// Source identity captured at successful launch for breakpoint revision
    /// checks. The debugger engine must never be credited with a later disk
    /// revision merely because the path remained the same.
    launch_source_identity: Arc<Mutex<Option<(PathBuf, String)>>>,
    /// Goto target ID → (file_path, line) mapping for cross-file goto
    goto_targets: Arc<Mutex<HashMap<i64, (String, i64)>>>,
    /// Monotonic goto target ID counter
    next_goto_target_id: Arc<Mutex<i64>>,
    /// Workspace root for path validation (set during launch)
    workspace_root: Arc<Mutex<Option<PathBuf>>>,
    /// Resolved startup launch authority (#8656). Absent only for direct
    /// adapter constructions that never went through `DapServer::new`; launch
    /// requests are refused in that case rather than falling back to implicit
    /// authority.
    launch_authority: Arc<Mutex<Option<LaunchAuthority>>>,
    /// Receipt of the most recently begun authority session (mode, root
    /// count, identities, generation — no paths). Retained so successful
    /// launches stay auditable instead of discarding the session record.
    last_authority_receipt:
        Arc<Mutex<Option<crate::security::launch_authority::LaunchAuthorityReceipt>>>,
    /// Transport broken flag: set by the event handler on the first write or flush failure
    transport_broken: Arc<AtomicBool>,
    /// Events enqueued but not yet written by the transport's event
    /// consumer; the request loop waits on it (bounded) before each
    /// response so handler-emitted events precede the response on the wire.
    event_drain: sync_utils::EventDrainLatch,
    /// Test-only fault injection for exercising retained cleanup ownership.
    #[cfg(test)]
    cleanup_failure_for_test: Arc<AtomicBool>,
    /// Tracks whether initialize request has been received (state machine validation)
    initialized: Arc<AtomicBool>,
    /// Whether the explicit `repl` context may execute side-effectful Perl.
    ///
    /// Process-owned and never read from project or workspace configuration, so
    /// a checked-in project file cannot grant broader execution authority to
    /// whoever opens the folder (#9385).
    repl_trust: ReplTrustPolicy,
    /// Reload-family route state (R03, #10102): the exact preview/test
    /// profile gate, session epoch, negotiated family wiring, and
    /// subject bindings. Absent behavior (the default) leaves the family
    /// request unavailable.
    reload_route: Arc<Mutex<reload_route::ReloadRouteState>>,
    /// Typed, generation-aware broker for framed debugger operations (#8564).
    /// Wraps the begin/end-marker query primitive; direct writes elsewhere
    /// remain registered migration debt.
    operation_broker: Arc<operation_broker::OperationBroker>,
}

/// Represents a DAP message, which can be a request, response, or event.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum DapMessage {
    /// A request from the client to the debug adapter.
    #[serde(rename = "request")]
    Request {
        /// Sequence number of the request.
        seq: i64,
        /// The command to execute.
        command: String,
        /// Arguments for the command.
        arguments: Option<Value>,
    },
    /// A response from the debug adapter to a client request.
    #[serde(rename = "response")]
    Response {
        /// Sequence number of the response.
        seq: i64,
        /// Sequence number of the corresponding request.
        request_seq: i64,
        /// Indicates whether the request was successful.
        success: bool,
        /// The command that was executed.
        command: String,
        /// The body of the response.
        #[serde(skip_serializing_if = "Option::is_none")]
        body: Option<Value>,
        /// An optional message providing additional information.
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// An event from the debug adapter to the client.
    #[serde(rename = "event")]
    Event {
        /// Sequence number of the event.
        seq: i64,
        /// The type of event.
        event: String,
        /// The body of the event.
        #[serde(skip_serializing_if = "Option::is_none")]
        body: Option<Value>,
    },
}

impl Default for DebugAdapter {
    fn default() -> Self {
        Self::new()
    }
}

/// Refusal message for launch requests that arrive with no resolved startup
/// authority installed (#8656). The native lifecycle resolves authority in
/// `DapServer::new`; direct adapter constructions must install one explicitly
/// or every launch fails closed.
pub(super) const LAUNCH_AUTHORITY_MISSING_MESSAGE: &str = "launch refused: no startup launch authority is configured. Start the adapter through DapServer with trusted roots or an explicit unbounded acknowledgement before launching a session.";

/// Refusal for a launch whose only boundary candidate came from launch
/// arguments: launch arguments can never create authority (#8656).
pub(super) const LAUNCH_REFUSED_NO_AUTHORITY_MESSAGE: &str = "launch refused: no startup launch authority is configured, and launch arguments cannot create one. Configure trusted roots (--trusted-root) or an explicit unbounded acknowledgement (--allow-unbounded) at startup.";

/// Refusal for a launch with neither authority nor any configured workspace
/// boundary (#8656). The historical boundary-free launch path is retired.
pub(super) const LAUNCH_REFUSED_NO_BOUNDARY_MESSAGE: &str = "launch refused: no startup launch authority or workspace boundary is configured. Configure trusted roots (--trusted-root) or an explicit unbounded acknowledgement (--allow-unbounded) at startup.";

impl Drop for DebugAdapter {
    fn drop(&mut self) {
        // Adapter drop settles every pending broker operation (#8564): the
        // correlation surface is going away with the adapter.
        self.operation_broker.settle_all("adapter_dropped");
        self.clear_active_session_state();
    }
}

impl DebugAdapter {
    /// Create a new debug adapter
    pub fn new() -> Self {
        Self {
            native_stdio_transport: false,
            seq: Arc::new(Mutex::new(0)),
            session: Arc::new(Mutex::new(None)),
            rejected_child: Arc::new(Mutex::new(None)),
            attached_pid: Arc::new(Mutex::new(None)),
            tcp_session: Arc::new(Mutex::new(None)),
            breakpoints: BreakpointStore::new(),
            engine_breakpoints: breakpoints::EngineBreakpointSync::default(),
            thread_counter: Arc::new(AtomicI32::new(0)),
            event_sender: None,
            termination_state: Arc::new(Mutex::new(TerminationState::default())),
            recent_output: Arc::new(Mutex::new(RecentOutputBuffer::new())),
            function_breakpoints: Arc::new(Mutex::new(Vec::new())),
            next_function_breakpoint_id: Arc::new(Mutex::new(1)),
            exception_break_on_die: Arc::new(Mutex::new(false)),
            exception_break_on_warn: Arc::new(Mutex::new(false)),
            exception_filters: Arc::new(Mutex::new(None)),
            debugger_output_marker: Arc::new(AtomicU64::new(1)),
            debugger_query_count: Arc::new(AtomicU64::new(0)),
            data_breakpoints: Arc::new(Mutex::new(Vec::new())),
            last_exception_message: Arc::new(Mutex::new(None)),
            resumed_at: Arc::new(Mutex::new(None)),
            last_launch_args: Arc::new(Mutex::new(None)),
            launch_source_identity: Arc::new(Mutex::new(None)),
            goto_targets: Arc::new(Mutex::new(HashMap::new())),
            next_goto_target_id: Arc::new(Mutex::new(1)),
            workspace_root: Arc::new(Mutex::new(None)),
            launch_authority: Arc::new(Mutex::new(None)),
            last_authority_receipt: Arc::new(Mutex::new(None)),
            transport_broken: Arc::new(AtomicBool::new(false)),
            event_drain: sync_utils::EventDrainLatch::default(),
            #[cfg(test)]
            cleanup_failure_for_test: Arc::new(AtomicBool::new(false)),
            initialized: Arc::new(AtomicBool::new(false)),
            repl_trust: ReplTrustPolicy::default(),
            reload_route: Arc::new(Mutex::new(reload_route::ReloadRouteState::default())),
            operation_broker: Arc::new(operation_broker::OperationBroker::new()),
        }
    }

    /// Set the trusted-REPL execution policy for this adapter.
    ///
    /// Deliberately an in-process constructor-style setter rather than a
    /// configuration key: project and workspace input must not be able to widen
    /// execution authority (#9385).
    #[must_use]
    pub fn with_repl_trust(mut self, policy: ReplTrustPolicy) -> Self {
        self.repl_trust = policy;
        self
    }

    /// The trusted-REPL execution policy in force for this adapter.
    #[must_use]
    pub(crate) fn repl_trust(&self) -> ReplTrustPolicy {
        self.repl_trust
    }

    /// Set the event sender (primarily for testing).
    ///
    /// The sender must come from a `sync_channel` — an unbounded `channel`
    /// sender will fail to compile since `SyncSender` and `Sender` are distinct
    /// types.  Use `sync_channel(EVENT_QUEUE_CAPACITY)` or any capacity large
    /// enough for the test's event volume.
    pub fn set_event_sender(&mut self, sender: SyncSender<DapMessageWithEpoch>) {
        self.event_sender = Some(EventSender::new(sender));
    }

    /// Configure the workspace boundary used to validate launch/attach paths.
    ///
    /// This is the server-configured root — normally wired from
    /// `DapConfig.workspace_root` when the adapter is constructed
    /// (see `DapServer::new`). It is the authoritative boundary: a
    /// launch-args `workspaceRoot` may narrow it for a single launch, but
    /// can never widen it (see `handle_launch`). Takes `&self` because the
    /// underlying field is an `Arc<Mutex<_>>`, so this is safe to call
    /// without exclusive access to the adapter.
    pub fn set_workspace_root(&self, root: PathBuf) {
        *lock_or_recover(&self.workspace_root, "debug_adapter.workspace_root") = Some(root);
    }

    /// Install the resolved startup launch authority (#8656).
    ///
    /// Called once by `DapServer::new` after `LaunchAuthority::resolve`
    /// succeeded. The mode and identity are immutable afterwards; each launch
    /// begins a new session generation. Launch arguments can never replace or
    /// widen this authority.
    pub fn set_launch_authority(&self, authority: LaunchAuthority) {
        let mut guard = lock_or_recover(&self.launch_authority, "debug_adapter.launch_authority");
        if guard.is_none() {
            *guard = Some(authority);
        }
    }

    /// Whether a resolved startup authority is installed.
    pub(super) fn has_launch_authority(&self) -> bool {
        lock_or_recover(&self.launch_authority, "debug_adapter.launch_authority").is_some()
    }

    /// Begin a new authority session, returning `(generation, receipt)`.
    ///
    /// Returns `None` when no startup authority was installed, which refuses
    /// the launch. The receipt is retained on the adapter so admitted
    /// launches stay auditable.
    pub(super) fn begin_authority_session(
        &self,
    ) -> Option<(u64, crate::security::launch_authority::LaunchAuthorityReceipt)> {
        let mut guard = lock_or_recover(&self.launch_authority, "debug_adapter.launch_authority");
        let authority = guard.as_mut()?;
        let generation = authority.begin_session();
        let receipt = authority.receipt();
        *lock_or_recover(&self.last_authority_receipt, "debug_adapter.last_authority_receipt") =
            Some(receipt.clone());
        Some((generation, receipt))
    }

    /// Receipt of the most recently begun authority session, if any.
    pub fn last_authority_receipt(
        &self,
    ) -> Option<crate::security::launch_authority::LaunchAuthorityReceipt> {
        lock_or_recover(&self.last_authority_receipt, "debug_adapter.last_authority_receipt")
            .clone()
    }

    /// Admit the launch program path and resolve the launch-args
    /// `workspaceRoot` against the installed startup authority (#8656).
    ///
    /// Workspace-bound authority requires the program inside a trusted root
    /// and allows a launch-args root only to narrow one. Explicitly unbounded
    /// authority admits any program and never creates a boundary from launch
    /// arguments. Fails closed when no authority was installed.
    pub(super) fn admit_launch_against_authority(
        &self,
        program: Option<&Path>,
        launch_root: Option<&Path>,
    ) -> Result<Option<PathBuf>, String> {
        let guard = lock_or_recover(&self.launch_authority, "debug_adapter.launch_authority");
        let authority =
            guard.as_ref().ok_or_else(|| LAUNCH_AUTHORITY_MISSING_MESSAGE.to_string())?;
        if let Some(program) = program {
            authority.admits_launch_path(program)?;
        }
        match launch_root {
            Some(root) => authority.narrow_launch_root(root),
            None => Ok(None),
        }
    }

    /// Whether the installed authority is explicitly unbounded.
    pub(super) fn launch_authority_is_unbounded(&self) -> bool {
        lock_or_recover(&self.launch_authority, "debug_adapter.launch_authority")
            .as_ref()
            .is_some_and(|authority| {
                authority.mode()
                    == crate::security::launch_authority::LaunchAuthorityMode::ExplicitUnbounded
            })
    }

    /// Canonical trusted root admitting `program`, if any. Used to align the
    /// spawner's defense-in-depth boundary with the admission decision.
    pub(super) fn authority_root_for_program(&self, program: &Path) -> Option<PathBuf> {
        lock_or_recover(&self.launch_authority, "debug_adapter.launch_authority")
            .as_ref()
            .and_then(|authority| authority.root_for_program(program))
    }

    /// Start a new session generation and reset its terminal-event gate.
    ///
    /// Advancing the session settles every pending broker operation as
    /// `SessionGone` (#8564): operations belong to the session they were
    /// submitted against and never leak into the next one.
    pub(super) fn begin_session_generation(&self) -> u64 {
        self.begin_session_generation_with_reason("session_generation_advanced")
    }

    pub(super) fn begin_session_generation_with_reason(&self, reason: &'static str) -> u64 {
        self.operation_broker.settle_all(reason);
        let mut state = lock_or_recover(&self.termination_state, "debug_adapter.termination_state");
        state.generation = state.generation.saturating_add(1);
        state.emitted = false;
        state.generation
    }

    /// Invalidate a session after an operation may have reached the debugger.
    ///
    /// The broker settlement and adapter generation check are conditional on
    /// the same captured generation.  Teardown runs while the termination
    /// state lock is held, so a replacement cannot be cleared by a late
    /// acknowledgement timeout.
    pub(super) fn invalidate_session_generation_if_current(
        &self,
        expected_adapter_generation: u64,
        expected_broker_generation: operation_broker::SessionGeneration,
        reason: &'static str,
    ) -> bool {
        if !self.operation_broker.settle_all_if_current(reason, expected_broker_generation) {
            return false;
        }

        let mut state = lock_or_recover(&self.termination_state, "debug_adapter.termination_state");
        if state.generation != expected_adapter_generation {
            return false;
        }
        state.generation = state.generation.saturating_add(1);
        state.emitted = false;
        Self::clear_active_session_state_with_state(
            &self.session,
            &self.tcp_session,
            &self.attached_pid,
        )
    }

    /// Close the session generation at the end of a client-initiated terminal
    /// request (`terminate`/`disconnect`).
    ///
    /// The request's own emission attempt ran against the generation it closed
    /// (yielding to an asynchronous winner when one already emitted, per the
    /// single-emission gate). Closing the generation afterwards:
    ///
    /// - keeps every asynchronous emitter of the closed generation suppressed
    ///   through the generation check in `reserve_terminated_event`, and retires
    ///   a reservation still outstanding at delivery time via
    ///   `terminated_delivery_is_current` (an old session's terminal event must
    ///   not leak into a newer client conversation), and
    /// - re-arms the gate so the *next* client terminal request is acknowledged
    ///   with its own `terminated` event (#383 terminate-idempotency matrix,
    ///   re-established by #12082 after the gate landed without moving the
    ///   matrix).
    ///
    /// Without this close, a second successful `terminate` could never emit:
    /// the first request left `emitted` latched with no live session left to
    /// reset it (`clear_active_session_state` does not touch the gate).
    pub(super) fn close_terminal_session_generation(&self, reason: &'static str) {
        self.begin_session_generation_with_reason(reason);
    }

    pub(super) fn retire_pending_terminal_before_request(&self, command: &str) {
        if !matches!(command, "disconnect" | "terminate") {
            return;
        }
        let mut state = lock_or_recover(&self.termination_state, "terminal_request");
        state.generation = state.generation.saturating_add(1);
        if !state.terminal_committed {
            state.emitted = false;
        }
    }

    fn admit_terminal_lifecycle(&self) {
        lock_or_recover(&self.termination_state, "terminal_lifecycle").terminal_committed = false;
    }

    /// Return the current session generation for event-handler threads.
    pub(super) fn current_session_generation(&self) -> u64 {
        lock_or_recover(&self.termination_state, "debug_adapter.termination_state").generation
    }

    /// Validate a client-provided source path against the workspace root.
    ///
    /// Returns the validated `PathBuf` on success, or an error message on failure.
    /// If no workspace root is set (pre-launch), the path is allowed through with a
    /// warning — defense-in-depth only blocks when a workspace boundary is known.
    fn validate_source_path(&self, path: &str) -> Result<PathBuf, String> {
        let ws = lock_or_recover(&self.workspace_root, "debug_adapter.workspace_root");
        Self::validate_source_path_at(path, ws.as_deref())
    }

    /// Apply the source boundary to a client spelling or an observed debugger alias.
    /// Callers snapshot authority before holding the session lock.
    fn validate_source_path_at(
        path: &str,
        workspace_root: Option<&Path>,
    ) -> Result<PathBuf, String> {
        match workspace_root {
            Some(root) => security::validate_path(Path::new(path), root)
                .map_err(|e| format!("Path validation failed: {e}")),
            None => {
                // No workspace set (pre-launch).  Defense-in-depth: reject paths
                // that contain parent-directory traversal components.  Absolute
                // paths outside the current working directory are allowed with an
                // elevated warning (no workspace boundary is known, so we cannot
                // definitively reject them — temp files and explicit user paths
                // are legitimate pre-launch use cases).
                let p = Path::new(path);

                // Resolve relative spellings once at admission so later launch
                // replay uses the same file identity. Preserve absolute
                // spellings because Windows canonicalize may add a device
                // prefix that does not match the launch identity.
                let stable_path = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    std::fs::canonicalize(p).unwrap_or_else(|_| {
                        std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
                    })
                };
                let resolved = std::fs::canonicalize(p)
                    .map(|c| c.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| stable_path.to_string_lossy().into_owned());

                // Reject any path containing a ParentDir component — these can
                // escape the (unknown) workspace boundary.
                if p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
                    return Err(format!(
                        "Path validation failed: parent-directory traversal not allowed \
                         without a workspace boundary: {resolved}"
                    ));
                }

                // For absolute paths outside the current working directory, emit
                // an elevated warning.  We cannot hard-reject because no workspace
                // boundary is known and temp files / explicit user paths are
                // legitimate pre-launch use cases.
                if p.is_absolute()
                    && let Ok(cwd) = std::env::current_dir()
                {
                    let canonical_p = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
                    let canonical_cwd = std::fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
                    if !canonical_p.starts_with(&canonical_cwd) {
                        tracing::warn!(
                            target = "debug_adapter.security",
                            path = %resolved,
                            "Pre-launch absolute path outside current working directory \
                             accepted without workspace boundary check"
                        );
                        return Ok(stable_path);
                    }
                }

                tracing::warn!(
                    target = "debug_adapter.security",
                    path = %resolved,
                    "Pre-launch path accepted without workspace boundary check"
                );
                Ok(stable_path)
            }
        }
    }

    #[cfg(test)]
    fn register_observed_breakpoint_hit(
        breakpoints: &crate::breakpoints::BreakpointStore,
        source_path: &str,
        line: i64,
        workspace_root: Option<&Path>,
        debuggee_cwd: &Path,
    ) -> crate::breakpoints::BreakpointHitOutcome {
        let observed = Path::new(source_path);
        let resolved = if observed.is_absolute() {
            observed.to_path_buf()
        } else {
            debuggee_cwd.join(observed)
        };
        let Some(resolved) = resolved.to_str() else {
            return crate::breakpoints::BreakpointHitOutcome::default();
        };
        Self::validate_source_path_at(resolved, workspace_root)
            .ok()
            .as_deref()
            .and_then(Path::to_str)
            .map(|path| breakpoints.register_breakpoint_hit(path, line))
            .unwrap_or_default()
    }

    /// Correlate a runtime stop only with a breakpoint that was acknowledged
    /// by the current engine session.
    pub(super) fn register_observed_engine_breakpoint_hit(
        breakpoints: &crate::breakpoints::BreakpointStore,
        source_path: &str,
        line: i64,
        workspace_root: Option<&Path>,
        debuggee_cwd: &Path,
        session_generation: u64,
    ) -> EngineBreakpointHitOutcome {
        let known_source = breakpoints.source_for_engine_file(source_path, session_generation);
        Self::register_observed_engine_breakpoint_hit_with_digest_reader(
            breakpoints,
            known_source.as_deref().unwrap_or(source_path),
            line,
            workspace_root,
            debuggee_cwd,
            session_generation,
            |path| {
                std::fs::read(path)
                    .map(|bytes| ContentDigest::of_bytes(&bytes).to_string())
                    .unwrap_or_default()
            },
        )
    }

    fn register_observed_engine_breakpoint_hit_with_digest_reader(
        breakpoints: &crate::breakpoints::BreakpointStore,
        source_path: &str,
        line: i64,
        workspace_root: Option<&Path>,
        debuggee_cwd: &Path,
        session_generation: u64,
        read_digest: impl FnOnce(&str) -> String,
    ) -> EngineBreakpointHitOutcome {
        let observed = Path::new(source_path);
        let resolved = if observed.is_absolute() {
            observed.to_path_buf()
        } else {
            debuggee_cwd.join(observed)
        };
        let Some(resolved) = resolved.to_str() else {
            return EngineBreakpointHitOutcome::default();
        };
        Self::validate_source_path_at(resolved, workspace_root)
            .ok()
            .as_deref()
            .and_then(Path::to_str)
            .map(|path| {
                if !breakpoints.has_engine_breakpoint_candidate(path, line, session_generation) {
                    return EngineBreakpointHitOutcome::default();
                }
                let digest = read_digest(path);
                breakpoints.register_engine_breakpoint_hit(path, line, session_generation, &digest)
            })
            .unwrap_or_default()
    }

    /// Build the framed `p do { … }` probe that reads back one breakpoint's
    /// perl5db glob slot, resolving the engine's own `_<file` key spelling by
    /// filesystem object identity when the exact spelling misses (#17246).
    pub(super) fn engine_breakpoint_probe_command(source_path: &str, line: i64) -> String {
        let path_hex =
            source_path.as_bytes().iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        format!(
            "p do {{ my $f = pack(\"H*\", \"{path_hex}\"); my $want = eval {{ require Cwd; \
             Cwd::realpath($f) }}; my $key = defined $main::{{\"_<$f\"}} ? $f : undef; \
             if (!defined $key && defined $want) {{ for my $k (grep {{ /^_</ && length $_ > 2 }} \
             keys %main::) {{ my $c = substr($k, 2); my $r = eval {{ Cwd::realpath($c) }}; \
             if (defined $r && $r eq $want) {{ $key = $c; last }} }} }} if (defined $key) {{ \
             DB::break_on_filename_line($key, {line}, 1); my $g = $main::{{\"_<$key\"}}; my $h = \
             defined($g) ? *{{$g}}{{HASH}} : undef; \"DAP_BP:\" . (defined($h) && \
             defined($h->{{{line}}}) ? unpack(\"H*\", $h->{{{line}}}) : \"absent\") }} else {{ \
             \"DAP_BP:absent\" }} }}"
        )
    }

    /// Ask the live Perl debugger to acknowledge one source breakpoint by
    /// probing its exact perl5db glob slot.
    pub(super) fn acknowledge_engine_breakpoint(
        &self,
        source_path: &str,
        line: i64,
        timeout: Duration,
    ) -> Result<(), EngineBreakpointAcknowledgeError> {
        let command = Self::engine_breakpoint_probe_command(source_path, line);
        match self.query_at_prompt(&[command], timeout)? {
            operation_broker::BrokerTerminal::Completed(lines) => {
                if engine_breakpoint_acknowledged(&lines) {
                    Ok(())
                } else {
                    Err(EngineBreakpointAcknowledgeError::Rejected(format!(
                        "engine did not acknowledge breakpoint at {source_path}:{line}"
                    )))
                }
            }
            terminal @ (operation_broker::BrokerTerminal::Cancelled
            | operation_broker::BrokerTerminal::TimedOut
            | operation_broker::BrokerTerminal::TransportFailure(_)
            | operation_broker::BrokerTerminal::ProtocolFailure(_)) => {
                Err(EngineBreakpointAcknowledgeError::Ambiguous(format!(
                    "engine breakpoint acknowledgement settled as {}",
                    terminal.as_str()
                )))
            }
            terminal => Err(EngineBreakpointAcknowledgeError::Rejected(format!(
                "engine breakpoint acknowledgement settled as {}",
                terminal.as_str()
            ))),
        }
    }

    /// Run debugger commands while perl5db is at, or on its way to, a prompt,
    /// without showing the client a stop.
    fn query_at_prompt(
        &self,
        commands: &[String],
        timeout: Duration,
    ) -> Result<operation_broker::BrokerTerminal, EngineBreakpointAcknowledgeError> {
        let captured_generation = self.current_session_generation();
        let (operation, begin, end, prior_state, prior_stop_epoch) = {
            let mut guard = lock_or_recover(&self.session, "debug_adapter.session");
            let session = guard.as_mut().ok_or_else(|| {
                EngineBreakpointAcknowledgeError::Rejected("no active debugger session".to_string())
            })?;
            let stdin = session.process.stdin.as_mut().ok_or_else(|| {
                EngineBreakpointAcknowledgeError::Rejected(
                    "debugger stdin is unavailable".to_string(),
                )
            })?;
            // The query is an adapter-internal inspection while perl5db is at a
            // prompt. Mark that interval stopped so the reader does not expose
            // the query's context echo as a user step stop. configurationDone
            // will establish the real running mode afterward.
            let prior_state = session.state.clone();
            let prior_stop_epoch = session.reader_stop_epoch;
            session.state = DebugState::Stopped;
            let timeout_ms = timeout.as_millis().try_into().unwrap_or(u64::MAX);
            let (operation, begin, end) =
                match self.send_framed_debugger_query(stdin, commands, timeout_ms) {
                    Ok(query) => query,
                    Err(error) => {
                        session.state = prior_state;
                        return Err(if error.starts_with("framed query not submitted") {
                            EngineBreakpointAcknowledgeError::Rejected(error)
                        } else {
                            EngineBreakpointAcknowledgeError::Ambiguous(error)
                        });
                    }
                };
            (operation, begin, end, prior_state, prior_stop_epoch)
        };
        let terminal = self.await_framed_debugger_output_for_operation(&operation, &begin, &end);
        if self.current_session_generation() == captured_generation {
            let mut guard = lock_or_recover(&self.session, "query_at_prompt.restore");
            if let Some(session) = guard.as_mut() {
                // Restore the masked state only when the reader published no
                // suspension while the query was in flight (#18491). The
                // entry-stop publication can land inside this echo window;
                // blindly restoring the pre-query snapshot (e.g. `Running`)
                // desynchronized the advertised stopped state from the
                // debugger, and every subsequent stackTrace answered from the
                // `Stopped`-gated snapshot path with an empty frame list.
                if session.reader_stop_epoch == prior_stop_epoch {
                    session.state = prior_state;
                }
                // An answer means that the startup stop is behind us. The reader
                // did not count it if it came while the state was masked, and
                // Pause would then be refused until the first breakpoint.
                if session.reader_stop_epoch == 0
                    && matches!(terminal, operation_broker::BrokerTerminal::Completed(_))
                {
                    session.reader_stop_epoch = 1;
                }
            }
        }
        Ok(terminal)
    }

    pub(super) fn launch_source_revision_matches(&self, source_path: &str, digest: &str) -> bool {
        let Ok(identity) = self.launch_source_identity.lock() else { return false };
        let Some((launch_path, launch_digest)) = identity.as_ref() else { return false };
        let Ok(requested_path) = std::fs::canonicalize(source_path) else { return false };
        let Ok(launched_path) = std::fs::canonicalize(launch_path) else { return false };
        launched_path == requested_path && launch_digest == digest
    }

    /// Get next sequence number (monotonically increasing, poison-safe)
    fn next_seq(&self) -> i64 {
        let mut seq = lock_or_recover(&self.seq, "next_seq");
        *seq += 1;
        *seq
    }

    /// Send an event to the client.
    ///
    /// Routes through `dispatch_event`: `output` events are non-blocking (dropped
    /// when the queue is full); all other events apply backpressure.
    fn send_event(&self, event: &str, body: Option<Value>) {
        if let Some(ref sender) = self.event_sender {
            // Reserve the latch count before publishing: the transport's request
            // loop waits on this latch before writing a response so accepted
            // events are observed first (bounded, fail-open on timeout).
            // Reserving first closes the race where a fast consumer drains
            // and completes before the increment lands, which left phantom
            // residue that pushed every later response through the full
            // timeout; a refused or dropped dispatch rolls its reservation
            // back below.
            //
            // Reservation is per-epoch (#15725): when the calling thread is
            // the worker thread inside a request handler invocation, the
            // thread-local `DRAIN_EPOCH` is set and the reservation lands on
            // the request-scoped latch. Outside that context — background
            // readers, the forwarder, tests — the cell is unset and we fall
            // back to `DrainEpoch::Global`, which is preserved for backward
            // compatibility but not waited on by the per-request response
            // barrier.
            let drain_epoch = crate::debug_adapter::sync_utils::current_drain_epoch();
            self.event_drain.enqueue_at(drain_epoch, 1);
            if !matches!(
                sender.send_event(&self.seq, event, body),
                crate::debug_adapter::sync_utils::EventDispatchResult::Sent
            ) {
                self.event_drain.complete_at(drain_epoch, 1);
            }
        }
    }

    fn append_recent_output_line_locked(output: &mut RecentOutputBuffer, line: &str) {
        if output.lines.len() >= RECENT_OUTPUT_MAX_LINES {
            let _ = output.lines.pop_front();
        }

        let id = output.next_line_id;
        output.next_line_id = output.next_line_id.saturating_add(1);
        output.lines.push_back(RecentOutputLine {
            id,
            normalized: Self::normalize_debugger_output_line(line),
        });
    }

    /// Allocate a unique marker id used for framed debugger output capture.
    fn next_debugger_marker_id(&self) -> u64 {
        self.debugger_output_marker.fetch_add(1, Ordering::Relaxed)
    }

    #[cfg(any(test, feature = "test-helpers"))]
    /// Return the number of framed debugger queries issued by this adapter.
    pub fn debugger_query_count_for_test(&self) -> u64 {
        self.debugger_query_count.load(Ordering::Relaxed)
    }

    /// Write a debugger command and flush immediately so output framing remains ordered.
    fn write_debugger_command(stdin: &mut impl Write, command: &str) -> Result<(), String> {
        stdin.write_all(command.as_bytes()).map_err(|e| format!("write debugger command: {e}"))?;
        stdin.flush().map_err(|e| format!("flush debugger command: {e}"))?;
        Ok(())
    }

    /// Register a framed query before writing its markers and command.
    ///
    /// Registration must precede transport I/O: an EOF or replacement between
    /// the write and the old post-write registration point must settle this
    /// operation rather than allowing it to bind to the replacement session.
    fn send_framed_debugger_query(
        &self,
        stdin: &mut impl Write,
        commands: &[String],
        timeout_ms: u64,
    ) -> Result<(operation_broker::BrokerOperation, String, String), String> {
        self.send_framed_debugger_query_bound(stdin, commands, timeout_ms, None, None)
    }

    fn send_framed_debugger_query_bound(
        &self,
        stdin: &mut impl Write,
        commands: &[String],
        timeout_ms: u64,
        suspension_generation: Option<u64>,
        expected_session_generation: Option<operation_broker::SessionGeneration>,
    ) -> Result<(operation_broker::BrokerOperation, String, String), String> {
        self.send_framed_debugger_query_bound_with_token(
            stdin,
            commands,
            timeout_ms,
            suspension_generation,
            expected_session_generation,
            None,
            None,
        )
    }

    fn send_framed_debugger_query_bound_for_request(
        &self,
        stdin: &mut impl Write,
        commands: &[String],
        timeout_ms: u64,
        suspension_generation: Option<u64>,
        expected_session_generation: Option<operation_broker::SessionGeneration>,
        request_seq: i64,
    ) -> Result<(operation_broker::BrokerOperation, String, String), String> {
        self.send_framed_debugger_query_bound_with_token(
            stdin,
            commands,
            timeout_ms,
            suspension_generation,
            expected_session_generation,
            Some(request_seq),
            None,
        )
    }

    fn send_framed_debugger_query_bound_with_token(
        &self,
        stdin: &mut impl Write,
        commands: &[String],
        timeout_ms: u64,
        suspension_generation: Option<u64>,
        expected_session_generation: Option<operation_broker::SessionGeneration>,
        request_seq: Option<i64>,
        cancellation: Option<operation_broker::CancellationToken>,
    ) -> Result<(operation_broker::BrokerOperation, String, String), String> {
        self.debugger_query_count.fetch_add(1, Ordering::Relaxed);
        let cancellation = cancellation
            .or_else(|| request_seq.map(|_| operation_broker::CancellationToken::new()));
        let marker_id = self.next_debugger_marker_id();
        let begin_marker = format!("DAP_BEGIN_{marker_id}");
        let end_marker = format!("DAP_END_{marker_id}");
        let spec = operation_broker::BrokerOperationSpec {
            request_seq,
            class: operation_broker::OperationClass::Query,
            session_generation: expected_session_generation
                .unwrap_or_else(|| self.operation_broker.current_session_generation()),
            suspension_generation: suspension_generation
                .map(operation_broker::SuspensionGeneration::from_u64),
            timeout: Duration::from_millis(Self::debugger_timeout_budget_ms(timeout_ms)),
            cancellation,
        };
        let operation = self
            .operation_broker
            .submit(spec)
            .map_err(|terminal| format!("framed query not submitted: {}", terminal.as_str()))?;

        if let Err(error) =
            self.operation_broker.register_reader_frame(&operation, &begin_marker, &end_marker)
        {
            self.operation_broker.retire_after_write_failure(operation.id);
            return Err(error);
        }

        if let Err(error) =
            self.write_framed_debugger_commands(stdin, commands, &begin_marker, &end_marker)
        {
            self.operation_broker.retire_after_write_failure(operation.id);
            return Err(error);
        }

        Ok((operation, begin_marker, end_marker))
    }

    fn write_framed_debugger_commands(
        &self,
        stdin: &mut impl Write,
        commands: &[String],
        begin_marker: &str,
        end_marker: &str,
    ) -> Result<(), String> {
        Self::write_debugger_command(stdin, &format!("p \"{begin_marker}\"\n"))?;
        for command in commands {
            if command.ends_with('\n') {
                Self::write_debugger_command(stdin, command)?;
            } else {
                Self::write_debugger_command(stdin, &format!("{command}\n"))?;
            }
        }
        Self::write_debugger_command(stdin, &format!("p \"{end_marker}\"\n"))?;

        Ok(())
    }

    /// Capture debugger output lines between begin/end markers.
    ///
    /// This is now a thin wrapper over the typed operation broker (#8564):
    /// the operation is submitted against the current session generation and
    /// the broker's framed-query primitive produces the correlated payload or
    /// a typed terminal outcome. The observable `Option<Vec<String>>>`
    /// contract is unchanged for existing callers; `Cancelled`, `TimedOut`,
    /// `SessionGone`, `Rejected`, and `StaleGeneration` all map to `None`
    /// exactly as the previous untyped loop did.
    #[cfg(test)]
    fn capture_framed_debugger_output(
        &self,
        begin_marker: &str,
        end_marker: &str,
        timeout_ms: u64,
    ) -> Option<Vec<String>> {
        let spec = operation_broker::BrokerOperationSpec {
            request_seq: None,
            class: operation_broker::OperationClass::Query,
            session_generation: self.operation_broker.current_session_generation(),
            suspension_generation: None,
            timeout: Duration::from_millis(Self::debugger_timeout_budget_ms(timeout_ms)),
            cancellation: None,
        };
        let operation = match self.operation_broker.submit(spec) {
            Ok(operation) => operation,
            Err(terminal) => {
                tracing::warn!(terminal = terminal.as_str(), "framed query not submitted");
                return None;
            }
        };

        match self.await_framed_debugger_output_for_operation(&operation, begin_marker, end_marker)
        {
            operation_broker::BrokerTerminal::Completed(lines) => Some(lines),
            terminal => {
                tracing::debug!(terminal = terminal.as_str(), "framed query settled uncompleted");
                None
            }
        }
    }

    fn await_framed_debugger_output_for_operation(
        &self,
        operation: &operation_broker::BrokerOperation,
        begin_marker: &str,
        end_marker: &str,
    ) -> operation_broker::BrokerTerminal {
        let terminal = self.operation_broker.await_framed_payload(
            operation,
            begin_marker,
            end_marker,
            &self.recent_output,
        );
        if matches!(terminal, operation_broker::BrokerTerminal::Completed(_))
            && (self.operation_broker.current_session_generation() != operation.session_generation
                || operation.suspension_generation.is_some_and(|expected| {
                    self.current_stopped_generation() != Some(expected.as_u64())
                }))
        {
            return operation_broker::BrokerTerminal::StaleGeneration;
        }
        terminal
    }

    fn current_stopped_generation(&self) -> Option<u64> {
        lock_or_recover(&self.session, "debug_adapter.session")
            .as_ref()
            .filter(|session| session.state == DebugState::Stopped)
            .map(|session| session.stopped_generation)
    }

    fn capture_framed_debugger_output_for_operation(
        &self,
        operation: &operation_broker::BrokerOperation,
        begin_marker: &str,
        end_marker: &str,
    ) -> Option<Vec<String>> {
        match self.await_framed_debugger_output_for_operation(operation, begin_marker, end_marker) {
            operation_broker::BrokerTerminal::Completed(lines) => Some(lines),
            terminal => {
                tracing::debug!(terminal = terminal.as_str(), "framed query settled uncompleted");
                None
            }
        }
    }

    /// Expand debugger query budgets in heavily instrumented environments.
    ///
    /// `cargo llvm-cov` adds noticeable overhead to framed debugger queries against a
    /// real `perl -d` subprocess. Keep the normal fast path unchanged, but allow a
    /// larger budget when coverage profiling is active.
    fn debugger_timeout_budget_ms(timeout_ms: u64) -> u64 {
        let base = timeout_ms.max(DEBUGGER_QUERY_WAIT_MS);
        if std::env::var_os("LLVM_PROFILE_FILE").is_some()
            || std::env::var_os("CARGO_LLVM_COV").is_some()
        {
            base.clamp(15_000, 30_000)
        } else {
            base
        }
    }

    /// Effective framed-debugger-query window, for tests (#18348).
    ///
    /// Some dap unit tests pace fixtures or assert wall-clock bounds against
    /// the framed-query budget, which [`Self::debugger_timeout_budget_ms`]
    /// clamps to >=15s under coverage instrumentation. Those tests must derive
    /// instrumentation-sensitive expectations from this window instead of
    /// re-checking `LLVM_PROFILE_FILE`/`CARGO_LLVM_COV` themselves: delegating
    /// here can never drift from the production budget decision.
    #[cfg(test)]
    fn framed_query_window_for_test(base_ms: u64) -> Duration {
        Duration::from_millis(Self::debugger_timeout_budget_ms(base_ms))
    }

    /// Convert i64 values in protocol payloads to i32 with saturation.
    fn i64_to_i32_saturating(value: i64) -> i32 {
        match i32::try_from(value) {
            Ok(v) => v,
            Err(_) => {
                if value.is_negative() {
                    i32::MIN
                } else {
                    i32::MAX
                }
            }
        }
    }

    /// Convert u64 values (e.g. JSON protocol IDs) to u32 with saturation.
    /// Values above [`u32::MAX`] are clamped to [`u32::MAX`] rather than wrapping.
    fn u64_to_u32_saturating(value: u64) -> u32 {
        u32::try_from(value).unwrap_or(u32::MAX)
    }

    /// Convert u32 process/thread IDs to i32 (as required by Unix signal APIs) with saturation.
    /// Values above [`i32::MAX`] are clamped to [`i32::MAX`] rather than wrapping to negatives.
    // Windows builds do not call the Unix signal PID conversion paths.
    #[cfg_attr(windows, allow(dead_code))]
    fn u32_to_i32_saturating(value: u32) -> i32 {
        i32::try_from(value).unwrap_or(i32::MAX)
    }

    /// Push a line into the recent-output buffer for testing parser paths.
    ///
    /// Only for use in tests; not part of the public API contract.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn push_recent_output_line_for_test(&self, line: &str) {
        let mut output = lock_or_recover(&self.recent_output, "debug_adapter.push_recent_output");
        Self::append_recent_output_line_locked(&mut output, line);
    }

    /// Seed a minimal DebugSession in Running state for testing stale-ref guards.
    ///
    /// Creates a `perl -e 1` child process, installs it as the active session, and
    /// sets the state to `DebugState::Running` so that stale-ref-guard tests can
    /// verify the "session is not stopped" path without a live debugging scenario.
    ///
    /// Only for use in tests; not part of the public API contract.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn seed_running_session_for_test(&self) {
        let _ = self.seed_running_session_for_test_required();
    }

    /// Seed a minimal running session and report setup failure to a proof that
    /// requires the session-preservation subject to execute.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn seed_running_session_for_test_required(&self) -> Result<(), String> {
        use crate::debug_adapter::session::{DebugSession, DebugState, ResumeMode};
        use crate::debug_adapter::variable_cache::VariableCache;
        // #17173: use the cheapest platform no-op child rather than resolving
        // a `perl` interpreter from PATH for every seeded session.
        let child = Self::spawn_noop_child_for_test()
            .map_err(|error| format!("could not seed perl session: {error}"))?;
        let mut guard =
            self.session.lock().map_err(|_| "could not lock session while seeding".to_string())?;
        *guard = Some(DebugSession {
            process: child,
            state: DebugState::Running,
            stack_frames: vec![],
            stack_frame_arguments: HashMap::new(),
            variable_cache: VariableCache::default(),
            thread_id: 1,
            debuggee_cwd: std::path::PathBuf::from("."),
            last_resume_mode: ResumeMode::Continue,
            reader_stop_epoch: 0,
            entry_stop_pending: false,
            initial_stop_pending: false,
            stopped_generation: 0,
            module_generation: RuntimeModuleGenerationClock::new(),
        });
        Ok(())
    }

    /// Seed `attached_pid` with the given PID for testing.
    ///
    /// Use PID 0 to drive the "session present, signal delivery failed" path in
    /// `handle_pause`; `send_interrupt_signal` rejects that reserved sentinel
    /// before reaching the operating system.
    ///
    /// Only for use in tests; not part of the public API contract.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn seed_attached_pid_for_test(&self, pid: u32) {
        if let Ok(mut guard) = self.attached_pid.lock() {
            *guard = Some(pid);
        }
    }

    #[cfg(test)]
    fn seed_session_for_test(&self) -> io::Result<()> {
        // Spawn a cheap no-op subprocess so we have a real Child (no unsafe zeroed memory).
        let child = Self::spawn_noop_child_for_test()?;
        let mut session = lock_or_recover(&self.session, "debug_adapter.seed_session");
        *session = Some(DebugSession {
            process: child,
            state: DebugState::Stopped,
            stack_frames: Vec::new(),
            stack_frame_arguments: HashMap::new(),
            variable_cache: VariableCache::default(),
            thread_id: 1,
            debuggee_cwd: std::path::PathBuf::from("."),
            last_resume_mode: ResumeMode::Unknown,
            reader_stop_epoch: 0,
            entry_stop_pending: false,
            initial_stop_pending: false,
            stopped_generation: 0,
            module_generation: RuntimeModuleGenerationClock::new(),
        });
        Ok(())
    }

    /// Spawn the cheapest available no-op child process for use in unit tests.
    /// Returns an error if no subprocess can be spawned at all — that indicates
    /// a broken CI environment.
    ///
    /// #17173: on Windows the `perl` on `PATH` may resolve to a heavy
    /// interpreter (MSYS and Strawberry builds differ ~2x in spawn+exit cost),
    /// so the native `cmd /c exit 0` no-op is preferred there. Unix keeps the
    /// perl-first order with the platform-native `true` fallback.
    #[cfg(any(test, feature = "test-helpers"))]
    fn spawn_noop_child_for_test() -> io::Result<Child> {
        use std::process::{Command, Stdio};
        fn try_spawn(prog: &str, args: &[&str]) -> io::Result<Child> {
            // Candidates exit immediately with no output.
            Command::new(prog)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
        }
        let candidates: &[(&str, &[&str])] = if cfg!(windows) {
            &[("cmd", &["/c", "exit", "0"]), ("perl", &["-e", "1"])]
        } else {
            &[("perl", &["-e", "1"]), ("true", &[])]
        };
        let mut last_error: Option<io::Error> = None;
        for (prog, args) in candidates {
            match try_spawn(prog, args) {
                Ok(child) => return Ok(child),
                Err(error) => last_error = Some(error),
            }
        }
        let last_error =
            last_error.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no candidates"));
        Err(io::Error::new(
            last_error.kind(),
            format!("cannot spawn noop subprocess: {last_error}"),
        ))
    }

    #[cfg(test)]
    fn inject_stack_frames_for_test(&self, frames: Vec<StackFrame>) {
        let mut session = lock_or_recover(&self.session, "debug_adapter.inject_frames");
        if let Some(ref mut sess) = *session {
            sess.stack_frames = frames;
        }
    }

    #[cfg(test)]
    fn stack_frames_snapshot_for_test(&self) -> Vec<StackFrame> {
        let session = lock_or_recover(&self.session, "debug_adapter.snapshot_frames");
        session.as_ref().map(|s| s.stack_frames.clone()).unwrap_or_default()
    }

    /// Seed the active session's variable_cache with an EvalResult entry for testing.
    ///
    /// Used by the fix #1338 guard test: a CACHED EvalResult ref must serve its children
    /// via the cache-hit path, NOT be swallowed by the early-return short-circuit added
    /// for stale (cache-miss) EvalResult refs.
    ///
    /// Rows are seeded without typed facts, so any DAP `ValueFormat` on a
    /// request served from them projects to the cached display unchanged (#9588).
    ///
    /// Only for use in tests; not part of the public API contract.
    #[cfg(test)]
    pub fn seed_eval_result_cache_for_test(
        &self,
        eval_ref_wire: i32,
        variables: Vec<crate::types::Variable>,
    ) {
        let mut session = lock_or_recover(&self.session, "debug_adapter.seed_eval_result_cache");
        if let Some(ref mut sess) = *session {
            sess.variable_cache.upsert(
                eval_ref_wire,
                VariableCacheKind::EvaluateResult,
                variables.into_iter().map(CachedVariable::untyped).collect(),
            );
        }
    }

    /// Seed a stopped DebugSession with a given set of stack frames for testing
    /// frameId validation paths in handle_evaluate.
    ///
    /// Only for use in tests; not part of the public API contract.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn seed_stopped_session_with_frames_for_test(&self, frames: Vec<crate::types::StackFrame>) {
        use std::process::{Command, Stdio};
        let Ok(child) = Command::new("perl")
            .arg("-e")
            .arg("1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        else {
            return;
        };
        let mut session = lock_or_recover(&self.session, "debug_adapter.seed_stopped_session");
        *session = Some(DebugSession {
            process: child,
            state: DebugState::Stopped,
            stack_frames: frames,
            stack_frame_arguments: HashMap::new(),
            variable_cache: VariableCache::default(),
            thread_id: 1,
            debuggee_cwd: std::path::PathBuf::from("."),
            last_resume_mode: ResumeMode::Unknown,
            reader_stop_epoch: 0,
            entry_stop_pending: false,
            initial_stop_pending: false,
            stopped_generation: 0,
            module_generation: RuntimeModuleGenerationClock::new(),
        });
    }

    /// Seed captured stack-frame arguments for scope/variables protocol tests.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn seed_stack_frame_arguments_for_test(&self, frame_id: i32, arguments: Vec<String>) {
        let mut session = lock_or_recover(&self.session, "debug_adapter.seed_frame_arguments");
        if let Some(ref mut sess) = *session {
            sess.stack_frame_arguments.insert(frame_id, arguments);
        }
    }
}

#[derive(Debug)]
pub(super) enum EngineBreakpointAcknowledgeError {
    Rejected(String),
    Ambiguous(String),
}

/// Accept only the exact scalar marker emitted by the acknowledgement query.
/// Query echoes, absent slots, and unrelated debugger output must not credit an
/// engine installation.
fn engine_breakpoint_acknowledged(lines: &[String]) -> bool {
    lines.iter().any(|line| line.trim().trim_matches('"') == "DAP_BP:31")
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn engine_ack_parser_requires_the_exact_scalar_marker() -> Result<(), Box<dyn Error>> {
        if !engine_breakpoint_acknowledged(&["DAP_BP:31".to_string()])
            || !engine_breakpoint_acknowledged(&["  \"DAP_BP:31\"  ".to_string()])
            || engine_breakpoint_acknowledged(&["p do { ... DAP_BP:31 ... }".to_string()])
            || engine_breakpoint_acknowledged(&["DAP_BP:absent".to_string()])
            || engine_breakpoint_acknowledged(&["DAP_BP:32".to_string()])
            || engine_breakpoint_acknowledged(&[])
        {
            return Err(
                "ack parser accepted a non-exact marker or rejected the exact marker".into()
            );
        }
        Ok(())
    }

    /// The engine-ack probe must resolve perl5db's own `_<file` key spelling
    /// by filesystem identity when the exact client spelling misses, and must
    /// still answer `absent` for an unresolvable file — before #17246 a
    /// Windows spelling mismatch probed a glob that can never exist and left
    /// every breakpoint "pending acknowledgement" (#17246).
    #[test]
    fn engine_breakpoint_probe_resolves_engine_key_by_realpath() {
        let source_path = "F:\\w\\deep.pl";
        let command = DebugAdapter::engine_breakpoint_probe_command(source_path, 6);

        let expected_hex: String = source_path.bytes().map(|byte| format!("{byte:02x}")).collect();
        assert!(
            command.contains(&format!("pack(\"H*\", \"{expected_hex}\")")),
            "client path must arrive hex-encoded: {command}"
        );
        // Object-identity resolution of the engine's own key spelling.
        assert!(
            command.contains("Cwd::realpath($f)"),
            "probe must resolve the requested file: {command}"
        );
        assert!(
            command.contains("Cwd::realpath($c)") && command.contains("$key = $c"),
            "probe must scan the engine's _< globs for the same file: {command}"
        );
        // Installation and read-back both go through the resolved key.
        assert!(command.contains("DB::break_on_filename_line($key, 6, 1)"), "{command}");
        assert!(command.contains("$main::{\"_<$key\"}"), "{command}");
        assert!(command.contains("\"DAP_BP:\""), "{command}");
        assert!(
            command.contains("\"absent\""),
            "unresolvable paths must stay honestly absent: {command}"
        );
    }

    #[test]
    fn launch_source_revision_requires_same_canonical_source_and_digest()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let launched = dir.path().join("launched.pl");
        let other = dir.path().join("other.pl");
        std::fs::write(&launched, "print 1;\n")?;
        std::fs::write(&other, "print 1;\n")?;
        let digest = ContentDigest::of_bytes(&std::fs::read(&launched)?).to_string();
        let adapter = DebugAdapter::new();
        *adapter.launch_source_identity.lock().map_err(|_| "identity lock poisoned")? =
            Some((launched.clone(), digest.clone()));

        if !adapter.launch_source_revision_matches(
            launched.to_str().ok_or("non-UTF-8 launched path")?,
            &digest,
        ) {
            return Err("same canonical source and digest were rejected".into());
        }
        if adapter
            .launch_source_revision_matches(other.to_str().ok_or("non-UTF-8 other path")?, &digest)
            || adapter.launch_source_revision_matches(
                launched.to_str().ok_or("non-UTF-8 launched path")?,
                "changed-digest",
            )
        {
            return Err("different source or digest was accepted".into());
        }
        drop(adapter);
        Ok(())
    }

    #[test]
    fn observed_engine_hit_gates_source_digest_reads() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("digest_gate.pl");
        std::fs::write(&source, "my $x = 1;\n")?;
        let source_path = source.canonicalize()?;
        let source_text = source_path.to_str().ok_or("source path is not UTF-8")?;
        let store = BreakpointStore::new();
        let args = crate::protocol::SetBreakpointsArguments {
            source: crate::protocol::Source { path: Some(source_text.to_string()), name: None },
            breakpoints: Some(vec![crate::protocol::SourceBreakpoint {
                line: 1,
                column: None,
                condition: None,
                hit_condition: None,
                log_message: None,
            }]),
            source_modified: None,
        };
        let response = store.set_breakpoints(&args);
        let id = response.first().ok_or("missing breakpoint response")?.id;
        let digest = ContentDigest::of_bytes(&std::fs::read(&source_path)?).to_string();
        if !store.mark_engine_installed(id, source_text, 1, 7, digest) {
            return Err("engine installation was not committed".into());
        }

        let mut reads = 0;
        let wrong_line = DebugAdapter::register_observed_engine_breakpoint_hit_with_digest_reader(
            &store,
            source_text,
            2,
            Some(dir.path()),
            dir.path(),
            7,
            |_| {
                reads += 1;
                "unused".to_string()
            },
        );
        if wrong_line.matched || reads != 0 {
            return Err("wrong-line engine stop performed attribution I/O".into());
        }
        let mut reads = 0;
        let stale_generation =
            DebugAdapter::register_observed_engine_breakpoint_hit_with_digest_reader(
                &store,
                source_text,
                1,
                Some(dir.path()),
                dir.path(),
                8,
                |_| {
                    reads += 1;
                    "unused".to_string()
                },
            );
        if stale_generation.matched || reads != 0 {
            return Err("stale-generation engine stop performed attribution I/O".into());
        }
        let mut reads = 0;
        let expected_digest = ContentDigest::of_bytes(&std::fs::read(&source_path)?).to_string();
        let current = DebugAdapter::register_observed_engine_breakpoint_hit_with_digest_reader(
            &store,
            source_text,
            1,
            Some(dir.path()),
            dir.path(),
            7,
            |_| {
                reads += 1;
                expected_digest.clone()
            },
        );
        if !current.matched || reads != 1 {
            return Err("current engine stop did not perform one fresh attribution read".into());
        }
        Ok(())
    }

    fn create_breakpoint_test_perl_file()
    -> Result<(tempfile::NamedTempFile, String), Box<dyn std::error::Error>> {
        let mut file = tempfile::NamedTempFile::with_suffix(".pl")?;
        let perl_code = r#"#!/usr/bin/perl
use strict;
use warnings;

my $x = 1;
my $y = 2;
my $z = $x + $y;

if ($x > 0) {
    print "positive\n";
}

my @arr = (1, 2, 3);
while (my $item = shift @arr) {
    my $doubled = $item * 2;
    print "$doubled\n";
}

sub process {
    my ($value) = @_;
    my $result = $value * 2;
    return $result;
}

print "done\n";
my $final = process($x);
print "result: $final\n";
"#;
        file.write_all(perl_code.as_bytes())?;
        file.flush()?;
        let path = file.path().to_string_lossy().to_string();
        Ok((file, path))
    }

    #[test]
    fn test_debug_adapter_creation() {
        let adapter = DebugAdapter::new();
        assert!(adapter.session.lock().ok().is_some_and(|guard| guard.is_none()));
        assert!(adapter.breakpoints.is_empty());
    }

    // --- `impl Drop for DebugAdapter` coverage (#1405) ---
    //
    // These are direct call-observation --lib tests proving the Drop body's two
    // effects without spawning a real `perl -d` child process: (1) the cancel
    // flag is set before delegating to `clear_active_session_state`, and (2)
    // `clear_active_session_state` genuinely clears adapter-owned state when the
    // adapter is dropped (not merely called directly). The SIGTERM/kill branches
    // inside `terminate_child_process` sit behind a real OS process and are
    // covered by the Perl-gated tests in `tests/dap_session_cleanup_e2e.rs`
    // instead (see `ripr-suppress-debug-adapter-drop-process-boundary` in
    // `policy/ripr-suppressions.toml`).

    #[test]
    fn test_drop_clears_attached_pid_session_state() {
        let adapter = DebugAdapter::new();
        let attached_pid = Arc::clone(&adapter.attached_pid);
        if let Ok(mut guard) = attached_pid.lock() {
            *guard = Some(9999);
        }

        drop(adapter);

        assert!(
            attached_pid.lock().ok().is_some_and(|guard| guard.is_none()),
            "Drop must delegate to clear_active_session_state, clearing attached_pid"
        );
    }

    #[test]
    fn test_sequence_numbers() {
        let adapter = DebugAdapter::new();
        assert_eq!(adapter.next_seq(), 1);
        assert_eq!(adapter.next_seq(), 2);
        assert_eq!(adapter.next_seq(), 3);
    }

    #[test]
    fn test_initialize_response() -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        let response = adapter.handle_request(1, "initialize", None);

        match response {
            DapMessage::Response { success, command, body, .. } => {
                assert!(success);
                assert_eq!(command, "initialize");
                assert!(body.is_some());
            }
            _ => return Err("Expected response".into()),
        }
        Ok(())
    }

    #[test]
    fn test_set_breakpoints_replace_semantics_updates_adapter_store()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_keep, source_path) = create_breakpoint_test_perl_file()?;
        let mut adapter = DebugAdapter::new();

        let first = adapter.handle_request(
            1,
            "setBreakpoints",
            Some(json!({
                "source": { "path": source_path },
                "breakpoints": [{ "line": 10 }],
            })),
        );
        match first {
            DapMessage::Response { success: true, command, .. } => {
                assert_eq!(command, "setBreakpoints");
            }
            other => {
                return Err(format!("expected successful setBreakpoints, got {other:?}").into());
            }
        }

        let first_lines: Vec<i64> =
            adapter.breakpoints.get_breakpoints(&source_path).iter().map(|bp| bp.line).collect();
        assert_eq!(first_lines, vec![10], "first request should seed one stored breakpoint");

        let second = adapter.handle_request(
            2,
            "setBreakpoints",
            Some(json!({
                "source": { "path": source_path },
                "breakpoints": [
                    { "line": 20 },
                    { "line": 26 },
                ],
            })),
        );
        match second {
            DapMessage::Response { success: true, command, .. } => {
                assert_eq!(command, "setBreakpoints");
            }
            other => {
                return Err(format!("expected successful setBreakpoints, got {other:?}").into());
            }
        }

        let stored_lines: Vec<i64> =
            adapter.breakpoints.get_breakpoints(&source_path).iter().map(|bp| bp.line).collect();
        assert_eq!(
            stored_lines,
            vec![20, 26],
            "second request must replace the stored adapter breakpoints, not append to them"
        );

        Ok(())
    }

    #[test]
    fn test_set_breakpoints_all_optional_entries_do_not_touch_store()
    -> Result<(), Box<dyn std::error::Error>> {
        // #9578: a request whose entries all carry floored optional fields
        // must not replace desired state, so pre-existing breakpoints for the
        // file survive untouched and no function re-apply pass runs.
        let (_keep, source_path) = create_breakpoint_test_perl_file()?;
        let mut adapter = DebugAdapter::new();

        let first = adapter.handle_request(
            1,
            "setBreakpoints",
            Some(json!({
                "source": { "path": source_path },
                "breakpoints": [{ "line": 10 }],
            })),
        );
        match first {
            DapMessage::Response { success: true, .. } => {}
            other => return Err(format!("expected successful plain request, got {other:?}").into()),
        }
        let before = adapter.breakpoints.get_breakpoints(&source_path);
        assert_eq!(before.len(), 1, "precondition: the plain request stored one breakpoint");

        let rejected = adapter.handle_request(
            2,
            "setBreakpoints",
            Some(json!({
                "source": { "path": source_path },
                "breakpoints": [
                    { "line": 3, "condition": "$x > 0" },
                    { "line": 4, "logMessage": "loop" },
                ],
            })),
        );
        match rejected {
            DapMessage::Response { success: true, body: Some(body), .. } => {
                let breakpoints =
                    body.get("breakpoints").and_then(Value::as_array).ok_or("missing array")?;
                assert_eq!(breakpoints.len(), 2, "one response per input");
                assert!(
                    breakpoints
                        .iter()
                        .all(|bp| bp.get("verified").and_then(Value::as_bool) == Some(false)),
                    "every optional-field entry must reject"
                );
            }
            other => return Err(format!("expected per-item rejections, got {other:?}").into()),
        }

        let after = adapter.breakpoints.get_breakpoints(&source_path);
        assert_eq!(
            after.iter().map(|bp| bp.line).collect::<Vec<_>>(),
            before.iter().map(|bp| bp.line).collect::<Vec<_>>(),
            "a fully-rejected request must not clear or replace stored breakpoints"
        );

        Ok(())
    }

    #[test]
    fn test_set_breakpoints_combined_entry_rejects_every_still_floored_field()
    -> Result<(), Box<dyn std::error::Error>> {
        // #9578 review: one entry carrying all three optional fields rejects
        // on EVERY still-floored capability — the reasons are cumulative, not
        // first-match — so promoting one capability can never admit an entry
        // whose other fields remain floored.
        let (_keep, source_path) = create_breakpoint_test_perl_file()?;
        let mut adapter = DebugAdapter::new();

        let combined = adapter.handle_request(
            1,
            "setBreakpoints",
            Some(json!({
                "source": { "path": source_path },
                "breakpoints": [{
                    "line": 7,
                    "condition": "$x == 1",
                    "hitCondition": ">= 2",
                    "logMessage": "combined",
                }],
            })),
        );
        match combined {
            DapMessage::Response { success: true, body: Some(body), .. } => {
                let breakpoints =
                    body.get("breakpoints").and_then(Value::as_array).ok_or("missing array")?;
                assert_eq!(breakpoints.len(), 1, "one response per input");
                let entry = &breakpoints[0];
                assert_eq!(
                    entry.get("verified").and_then(Value::as_bool),
                    Some(false),
                    "a combined entry with every field floored must reject"
                );
                let message = entry
                    .get("message")
                    .and_then(Value::as_str)
                    .ok_or("rejected entry must carry its refusal reasons")?;
                assert!(
                    message.contains(crate::backend::capabilities::CONDITION_UNSUPPORTED_MESSAGE),
                    "the condition refusal must be present, got: {message}"
                );
                assert!(
                    message
                        .contains(crate::backend::capabilities::HIT_CONDITION_UNSUPPORTED_MESSAGE),
                    "the hitCondition refusal must be present, got: {message}"
                );
                assert!(
                    message.contains(crate::backend::capabilities::LOG_MESSAGE_UNSUPPORTED_MESSAGE),
                    "the logMessage refusal must be present, got: {message}"
                );
            }
            other => return Err(format!("expected per-item rejection, got {other:?}").into()),
        }

        assert!(
            adapter.breakpoints.get_breakpoints(&source_path).is_empty(),
            "a combined rejected entry must not mutate the store"
        );

        Ok(())
    }

    #[test]
    fn test_set_breakpoints_mixed_request_stores_only_plain_entries()
    -> Result<(), Box<dyn std::error::Error>> {
        // #9578: replace semantics run over the plain subset only; the
        // rejected optional-field entry must not leak into the store in any
        // form (unconditional, counted, or simulated-output).
        let (_keep, source_path) = create_breakpoint_test_perl_file()?;
        let mut adapter = DebugAdapter::new();

        let mixed = adapter.handle_request(
            1,
            "setBreakpoints",
            Some(json!({
                "source": { "path": source_path },
                "breakpoints": [
                    { "line": 10 },
                    { "line": 11, "condition": "$y == 2" },
                    { "line": 12, "hitCondition": ">= 5" },
                ],
            })),
        );
        match mixed {
            DapMessage::Response { success: true, body: Some(body), .. } => {
                let breakpoints =
                    body.get("breakpoints").and_then(Value::as_array).ok_or("missing array")?;
                assert_eq!(breakpoints.len(), 3, "one response per input");
                // Pre-launch AST validity is pending engine acknowledgement.
                assert_eq!(breakpoints[0].get("verified").and_then(Value::as_bool), Some(false));
                assert_eq!(breakpoints[1].get("verified").and_then(Value::as_bool), Some(false));
                assert_eq!(breakpoints[2].get("verified").and_then(Value::as_bool), Some(false));
            }
            other => return Err(format!("expected mixed response, got {other:?}").into()),
        }

        let stored = adapter.breakpoints.get_breakpoints(&source_path);
        assert_eq!(stored.len(), 1, "only the plain entry may be stored");
        assert_eq!(stored[0].line, 10);
        assert!(stored[0].condition.is_none(), "no condition may reach the store while floored");
        assert!(
            stored[0].hit_condition.is_none() && stored[0].log_message.is_none(),
            "no optional metadata may reach the store while floored"
        );

        Ok(())
    }

    #[test]
    fn test_set_function_breakpoints_floor_never_mutates_function_registry()
    -> Result<(), Box<dyn std::error::Error>> {
        // #9578: the floored setFunctionBreakpoints path refuses before
        // registry mutation, so the stored function-breakpoint registry stays
        // empty across every shape, and the floor leaves the line-breakpoint
        // store untouched (families stay isolated).
        let (_keep, source_path) = create_breakpoint_test_perl_file()?;
        let mut adapter = DebugAdapter::new();

        adapter.handle_request(
            1,
            "setBreakpoints",
            Some(json!({
                "source": { "path": source_path },
                "breakpoints": [{ "line": 10 }],
            })),
        );

        for (seq, arguments) in [
            (2, Some(json!({ "breakpoints": [{ "name": "main::run" }] }))),
            (3, Some(json!({ "breakpoints": [] }))),
            (4, None),
        ] {
            let response = adapter.handle_request(seq, "setFunctionBreakpoints", arguments);
            match response {
                DapMessage::Response { success: false, message: Some(message), .. } => {
                    assert!(
                        message.contains("supportsFunctionBreakpoints"),
                        "refusal must name the floored capability, got {message:?}"
                    );
                }
                other => return Err(format!("expected the floor refusal, got {other:?}").into()),
            }
            assert!(
                adapter.function_breakpoints.lock().map(|g| g.is_empty()).unwrap_or(true),
                "a refused request must not mutate the function-breakpoint registry"
            );
        }

        let stored = adapter.breakpoints.get_breakpoints(&source_path);
        assert_eq!(stored.len(), 1, "refused function requests must not touch the source family");

        Ok(())
    }

    #[test]
    fn test_initialize_capabilities_mirror_feature_catalog()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        let init = adapter.handle_request(1, "initialize", None);

        let capabilities = match init {
            DapMessage::Response { success: true, command, body: Some(body), .. }
                if command == "initialize" =>
            {
                body
            }
            _ => return Err("Expected successful initialize response".into()),
        };

        let capability_map =
            capabilities.as_object().ok_or("Initialize response body must be a JSON object")?;

        let expectations = [
            ("supportsConfigurationDoneRequest", crate::feature_catalog::has_feature("dap.core")),
            // #9578: the four optional breakpoint capability rows are bound to
            // the fail-closed breakpoint authority, not to `dap.core` or
            // `dap.breakpoints.*`. Their runtime contracts (engine
            // resolution/install, condition enforcement, attributed hit
            // counting, correlated logpoint output) are unproven, so the wire
            // value stays false even while the catalog rows advertise —
            // re-enable gates: #8645, #8988, #8994, #9000.
            (
                "supportsFunctionBreakpoints",
                crate::backend::capabilities::advertises_function_breakpoints(),
            ),
            (
                "supportsConditionalBreakpoints",
                crate::backend::capabilities::advertises_conditional_breakpoints(),
            ),
            (
                "supportsHitConditionalBreakpoints",
                crate::backend::capabilities::advertises_hit_conditional_breakpoints(),
            ),
            // #9573: bound to the hover authority, not to `dap.core`. Hover is
            // gated on a pure selected-frame inspection proof, so the catalog
            // row cannot decide this one.
            (
                "supportsEvaluateForHovers",
                crate::backend::capabilities::advertises_evaluate_for_hovers(),
            ),
            // #8354: bound to the setVariable authority, not to `dap.core`.
            // setVariable is gated on an exact mutation proof, so the catalog
            // row cannot decide this one.
            ("supportsSetVariable", crate::backend::capabilities::advertises_set_variable()),
            (
                // #9581 secondary-capability floor: independent literal `false`
                // row, not a catalog/core derivation. Re-enable gate:
                // #9050 + #8364 + #9070 + #7342/#7345 + #9588 + #9590.
                "supportsValueFormattingOptions",
                false,
            ),
            ("supportTerminateDebuggee", crate::feature_catalog::has_feature("dap.core")),
            ("supportsLogPoints", crate::backend::capabilities::advertises_log_points()),
            (
                "supportsExceptionOptions",
                crate::feature_catalog::has_feature("dap.exceptions.die")
                    || crate::feature_catalog::has_feature("dap.exceptions.warn"),
            ),
            (
                "supportsExceptionFilterOptions",
                crate::feature_catalog::has_feature("dap.exceptions.die")
                    || crate::feature_catalog::has_feature("dap.exceptions.warn"),
            ),
            // #9089: bound to the inline-values extension authority, not to
            // `dap.inline_values`. The routed `inlineValues` request is a
            // project extension, so the catalog row cannot decide this one
            // while its negotiation contract is unproven.
            (
                "supportsInlineValues",
                crate::backend::capabilities::advertises_inline_values_extension(),
            ),
            ("supportsTerminateRequest", crate::feature_catalog::has_feature("dap.core")),
            (
                // #9581 secondary-capability floor: independent literal `false`
                // row. Re-enable gate: #9021 + #9046 + #9050 + #8581 + #9582 +
                // #9584.
                "supportsCompletionsRequest",
                false,
            ),
            (
                // #9581 secondary-capability floor: independent literal `false`
                // row. Re-enable gate: #8581 + #7667/#8668 + #9585 + #9586.
                "supportsModulesRequest",
                false,
            ),
            ("supportsDataBreakpoints", crate::feature_catalog::has_feature("dap.watchpoints")),
            (
                "supportsTerminateThreadsRequest",
                // Handler unconditionally returns success: false — do not
                // advertise (#5045).
                false,
            ),
            (
                "supportsGotoTargetsRequest",
                // Run-to-line is not standard goto; fail closed on the catalog
                // rows (#9064). Advertisement requires the complete contract:
                // targets that `dap.goto` cannot execute must not be published.
                crate::feature_catalog::has_feature("dap.goto_targets")
                    && crate::feature_catalog::has_feature("dap.goto"),
            ),
            (
                "supportsRestartFrame",
                // Handler unconditionally returns success: false — do not
                // advertise (#5045).
                false,
            ),
            (
                "supportsStepInTargetsRequest",
                crate::feature_catalog::has_feature("dap.step_in_targets"),
            ),
            (
                // #9581 secondary-capability floor: independent literal `false`
                // row. Re-enable gate: #9051 + #8691/#8703 + #8974 + #9587 +
                // #8726 + #7568.
                "supportsRestartRequest",
                false,
            ),
            (
                // #9581 secondary-capability floor: independent literal `false`
                // row. Re-enable gate: #8581 + #7667/#8668 + #9585 + #9586.
                "supportsLoadedSourcesRequest",
                false,
            ),
            (
                // #9581 secondary-capability floor: independent literal `false`
                // row. Re-enable gate: #10524 + #2300 + #9021 + #7566.
                "supportsBreakpointLocationsRequest",
                false,
            ),
            (
                // #9581 secondary-capability floor: not `dap.core`.
                // Re-enable gate: #9074 + #8712 + #7568.
                "supportsCancelRequest",
                false,
            ),
        ];

        for (capability, expected) in expectations {
            let actual = capability_map
                .get(capability)
                .and_then(Value::as_bool)
                .ok_or_else(|| format!("Capability `{capability}` must be present as boolean"))?;
            assert_eq!(
                actual, expected,
                "Capability `{capability}` must mirror features.toml advertisement"
            );
        }

        let exception_filters = capability_map
            .get("exceptionBreakpointFilters")
            .and_then(Value::as_array)
            .ok_or("exceptionBreakpointFilters must be present as an array")?;

        let has_filter = |id: &str| -> bool {
            exception_filters.iter().any(|f| f.get("filter").and_then(Value::as_str) == Some(id))
        };

        let die_enabled = crate::feature_catalog::has_feature("dap.exceptions.die");
        let warn_enabled = crate::feature_catalog::has_feature("dap.exceptions.warn");

        assert_eq!(
            has_filter("die"),
            die_enabled,
            "die filter presence must match dap.exceptions.die"
        );
        assert_eq!(
            has_filter("all"),
            die_enabled,
            "all filter presence must match dap.exceptions.die"
        );
        assert_eq!(
            has_filter("warn"),
            warn_enabled,
            "warn filter presence must match dap.exceptions.warn"
        );

        if !die_enabled && !warn_enabled {
            assert!(
                exception_filters.is_empty(),
                "exceptionBreakpointFilters must be empty when no exception features are enabled"
            );
        }

        Ok(())
    }

    #[test]
    fn test_initialize_capabilities_are_backed_by_handlers()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        let init = adapter.handle_request(1, "initialize", None);

        let capabilities = match init {
            DapMessage::Response { success: true, command, body: Some(body), .. }
                if command == "initialize" =>
            {
                body
            }
            _ => return Err("Expected successful initialize response".into()),
        };

        let capability_map =
            capabilities.as_object().ok_or("Initialize response body must be a JSON object")?;

        let capability_to_command = [
            ("supportsConfigurationDoneRequest", "configurationDone"),
            ("supportsFunctionBreakpoints", "setFunctionBreakpoints"),
            ("supportsConditionalBreakpoints", "setBreakpoints"),
            ("supportsHitConditionalBreakpoints", "setBreakpoints"),
            ("supportsEvaluateForHovers", "evaluate"),
            ("supportsSetVariable", "setVariable"),
            ("supportsValueFormattingOptions", "variables"),
            ("supportsLogPoints", "setBreakpoints"),
            ("supportsExceptionOptions", "setExceptionBreakpoints"),
            ("supportsExceptionFilterOptions", "setExceptionBreakpoints"),
            ("supportsInlineValues", "inlineValues"),
            ("supportsTerminateRequest", "terminate"),
            ("supportTerminateDebuggee", "terminate"),
            ("supportsCompletionsRequest", "completions"),
            ("supportsModulesRequest", "modules"),
            ("supportsRestartRequest", "restart"),
            ("supportsExceptionInfoRequest", "exceptionInfo"),
            ("supportsBreakpointLocationsRequest", "breakpointLocations"),
            ("supportsSetExpression", "setExpression"),
            ("supportsDataBreakpoints", "setDataBreakpoints"),
            ("supportsLoadedSourcesRequest", "loadedSources"),
            ("supportsCancelRequest", "cancel"),
            ("supportsRestartFrame", "restartFrame"),
            ("supportsStepInTargetsRequest", "stepInTargets"),
            ("supportsGotoTargetsRequest", "gotoTargets"),
            ("supportsTerminateThreadsRequest", "terminateThreads"),
        ];

        let mut mapped_commands = HashSet::new();
        for (capability, raw_value) in capability_map {
            let is_support_flag =
                capability.starts_with("supports") || capability == "supportTerminateDebuggee";
            if !is_support_flag || !raw_value.as_bool().unwrap_or(false) {
                continue;
            }

            let command = capability_to_command
                .iter()
                .find_map(|(supported, command)| (*supported == capability).then_some(*command))
                .ok_or_else(|| {
                    format!(
                        "Capability `{capability}` is true but has no handler mapping in this invariant test"
                    )
                })?;

            let _ = mapped_commands.insert(command);
        }

        for (request_seq, command) in (2_i64..).zip(mapped_commands) {
            let arguments = match command {
                "configurationDone" => Some(json!({})),
                "setFunctionBreakpoints" => {
                    Some(json!({"breakpoints": [{ "name": "main::noop" }]}))
                }
                "setBreakpoints" => Some(json!({
                    "source": { "path": "/tmp/capability_honesty.pl" },
                    "breakpoints": [{ "line": 1, "hitCondition": ">= 1", "logMessage": "breakpoint hit" }]
                })),
                "setExceptionBreakpoints" => Some(json!({"filters": ["die"]})),
                "evaluate" => {
                    Some(json!({"expression": "$x", "context": "repl", "allowSideEffects": true}))
                }
                "setVariable" => {
                    Some(json!({"variablesReference": 11, "name": "$x", "value": "1"}))
                }
                "variables" => Some(json!({"variablesReference": 11})),
                "inlineValues" => Some(json!({
                    "source": { "path": "/tmp/capability_honesty.pl" },
                    "startLine": 1,
                    "endLine": 1
                })),
                "terminate" => Some(json!({"restart": false})),
                "completions" => Some(json!({"text": "pr", "column": 2})),
                "modules" => Some(json!({})),
                "restart" => Some(json!({})),
                "exceptionInfo" => Some(json!({"threadId": 1})),
                "breakpointLocations" => Some(json!({
                    "source": { "path": "/tmp/capability_honesty.pl" },
                    "line": 1
                })),
                "setExpression" => Some(json!({"expression": "$x", "value": "1"})),
                "setDataBreakpoints" => Some(json!({"breakpoints": []})),
                "loadedSources" => Some(json!({})),
                "cancel" => Some(json!({})),
                "stepInTargets" => Some(json!({"frameId": 1})),
                "gotoTargets" => Some(json!({
                    "source": { "path": "/tmp/capability_honesty.pl" },
                    "line": 1
                })),
                "terminateThreads" => Some(json!({})),
                _ => None,
            };

            let response = adapter.handle_request(request_seq, command, arguments);

            match response {
                DapMessage::Response { command: actual, message, .. } => {
                    assert_eq!(
                        actual, command,
                        "Capability-mapped command `{command}` must route to its handler"
                    );
                    let message_text = message.unwrap_or_default();
                    assert!(
                        !message_text.contains("Unknown command"),
                        "Capability-mapped command `{command}` must not hit unknown-command path"
                    );
                }
                _ => return Err(format!("Expected response for `{command}`").into()),
            }
        }

        // supportsTerminateThreadsRequest is not advertised because the handler
        // unconditionally returns success: false (#5045). The feature catalog
        // entry exists for future use, but the capability is suppressed until
        // a real implementation lands.
        assert_eq!(
            capability_map.get("supportsTerminateThreadsRequest").and_then(|v| v.as_bool()),
            Some(false),
            "supportsTerminateThreadsRequest must not be advertised (handler always fails)"
        );

        Ok(())
    }

    #[test]
    fn test_set_exception_breakpoints_toggles_die_filter() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut adapter = DebugAdapter::new();

        assert!(
            !*lock_or_recover(
                &adapter.exception_break_on_die,
                "test_set_exception_breakpoints.initial"
            ),
            "die filter should default to disabled"
        );

        let response = adapter.handle_request(
            1,
            "setExceptionBreakpoints",
            Some(json!({
                "filters": ["die"]
            })),
        );
        match response {
            DapMessage::Response { success: true, command, .. } => {
                assert_eq!(command, "setExceptionBreakpoints");
            }
            _ => return Err("Expected successful setExceptionBreakpoints response".into()),
        }

        assert!(
            *lock_or_recover(
                &adapter.exception_break_on_die,
                "test_set_exception_breakpoints.enabled"
            ),
            "die filter should be enabled after request"
        );

        let disable = adapter.handle_request(
            2,
            "setExceptionBreakpoints",
            Some(json!({
                "filters": []
            })),
        );
        match disable {
            DapMessage::Response { success: true, command, .. } => {
                assert_eq!(command, "setExceptionBreakpoints");
            }
            _ => return Err("Expected successful setExceptionBreakpoints response".into()),
        }

        assert!(
            !*lock_or_recover(
                &adapter.exception_break_on_die,
                "test_set_exception_breakpoints.disabled"
            ),
            "die filter should be disabled when no matching filters are configured"
        );

        Ok(())
    }

    #[test]
    fn test_attach_missing_arguments() -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        let response = adapter.handle_request(1, "attach", None);

        match response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success);
                assert_eq!(command, "attach");
                assert!(message.is_some());
                let msg = message.ok_or("Expected message")?;
                assert!(msg.contains("Missing attach arguments"));
            }
            _ => return Err("Expected response".into()),
        }
        Ok(())
    }

    #[test]
    fn test_attach_tcp_valid_arguments() -> Result<(), Box<dyn std::error::Error>> {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let mut adapter = DebugAdapter::new();
        let args = json!({
            "host": "127.0.0.1",
            "port": port,
            "timeout": 5000
        });
        let response = adapter.handle_request(1, "attach", Some(args));

        match response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(success);
                assert_eq!(command, "attach");
                assert!(message.is_none());
            }
            _ => return Err("Expected response".into()),
        }
        let (_peer, _) = listener.accept()?;
        assert!(matches!(
            adapter.handle_request(2, "disconnect", None),
            DapMessage::Response { success: true, .. }
        ));
        Ok(())
    }

    #[test]
    fn test_attach_process_id_mode_is_refused_fail_closed() -> Result<(), Box<dyn std::error::Error>>
    {
        // #8109: processId attach must be refused before any target inspection,
        // session mutation, signal, or stopped/entry event — process existence
        // plus signal control is not a stopped debugger session.
        let assert_refused = |response: DapMessage| -> Result<(), Box<dyn std::error::Error>> {
            match response {
                DapMessage::Response { success, command, body, message, .. } => {
                    if success || command != "attach" || body.is_some() {
                        return Err("processId attach was not refused cleanly".into());
                    }
                    let msg = message.ok_or("Expected message")?;
                    if !msg.contains("not supported")
                        || !msg.contains("host")
                        || !msg.contains("port")
                    {
                        return Err(format!("unexpected refusal message: {msg}").into());
                    }
                    Ok(())
                }
                _ => Err("Expected response".into()),
            }
        };
        let assert_invalid = |response: DapMessage| -> Result<(), Box<dyn std::error::Error>> {
            match response {
                DapMessage::Response { success, command, body, message, .. } => {
                    if success || command != "attach" || body.is_some() {
                        return Err("invalid processId was not refused cleanly".into());
                    }
                    let msg = message.ok_or("Expected invalid processId message")?;
                    if !msg.contains("Invalid processId") {
                        return Err(format!("unexpected invalid-input message: {msg}").into());
                    }
                    Ok(())
                }
                _ => Err("Expected response".into()),
            }
        };
        let assert_ambiguous = |response: DapMessage| -> Result<(), Box<dyn std::error::Error>> {
            match response {
                DapMessage::Response { success, command, body, message, .. } => {
                    if success || command != "attach" || body.is_some() {
                        return Err("ambiguous attach was not refused cleanly".into());
                    }
                    let msg = message.ok_or("Expected ambiguous attach message")?;
                    if !msg.contains("Ambiguous attach") {
                        return Err(format!("unexpected ambiguity message: {msg}").into());
                    }
                    Ok(())
                }
                _ => Err("Expected response".into()),
            }
        };

        let mut adapter = DebugAdapter::new();

        // Numeric processId — the previously "successful" shape.
        let args = json!({ "processId": std::process::id() });
        assert_refused(adapter.handle_request(1, "attach", Some(args)))?;

        // stopOnEntry must not change the disposition (no synthetic entry event).
        let args = json!({ "processId": std::process::id(), "stopOnEntry": true });
        assert_refused(adapter.handle_request(2, "attach", Some(args)))?;

        // Malformed processId is rejected before the TCP branch.
        let args = json!({ "processId": "not-a-number" });
        assert_invalid(adapter.handle_request(3, "attach", Some(args)))?;

        // A refused PID attach must not disturb an existing active session:
        // no generation bump, no state clear. This proof is not allowed to
        // silently skip when the Perl session fixture cannot be seeded.
        adapter.seed_running_session_for_test_required().map_err(std::io::Error::other)?;
        let before_generation = adapter.current_session_generation();
        let before_pid = {
            let session = lock_or_recover(&adapter.session, "test.attach_refusal_before_session");
            session
                .as_ref()
                .map(|session| session.process.id())
                .ok_or("seeded session was not installed")?
        };
        let args = json!({ "processId": std::process::id() });
        assert_refused(adapter.handle_request(4, "attach", Some(args)))?;
        let after_valid_generation = adapter.current_session_generation();
        let after_valid_pid = {
            let session =
                lock_or_recover(&adapter.session, "test.attach_refusal_after_valid_session");
            session
                .as_ref()
                .map(|session| session.process.id())
                .ok_or("valid refusal cleared the active session")?
        };
        if after_valid_generation != before_generation {
            return Err("valid refusal changed session generation".into());
        }
        if after_valid_pid != before_pid {
            return Err("valid refusal replaced the active process".into());
        }

        let args = json!({ "processId": "not-a-number" });
        assert_invalid(adapter.handle_request(5, "attach", Some(args)))?;
        let after_invalid_generation = adapter.current_session_generation();
        let after_invalid_pid = {
            let session =
                lock_or_recover(&adapter.session, "test.attach_refusal_after_invalid_session");
            session
                .as_ref()
                .map(|session| session.process.id())
                .ok_or("invalid refusal cleared the active session")?
        };
        if after_invalid_generation != before_generation {
            return Err("invalid refusal changed session generation".into());
        }
        if after_invalid_pid != before_pid {
            return Err("invalid refusal replaced the active process".into());
        }

        let args = json!({
            "processId": std::process::id(),
            "host": "127.0.0.1",
            "port": 13603
        });
        assert_ambiguous(adapter.handle_request(6, "attach", Some(args)))?;
        if adapter.current_session_generation() != before_generation {
            return Err("ambiguous refusal changed session generation".into());
        }
        let args = json!({
            "processId": "not-a-number",
            "host": "127.0.0.1",
            "port": 13603
        });
        assert_invalid(adapter.handle_request(7, "attach", Some(args)))?;
        if adapter.current_session_generation() != before_generation {
            return Err("malformed mixed refusal changed session generation".into());
        }
        let after_mixed_pid = {
            let session =
                lock_or_recover(&adapter.session, "test.attach_refusal_after_mixed_session");
            session
                .as_ref()
                .map(|session| session.process.id())
                .ok_or("mixed refusal cleared the active session")?
        };
        if after_mixed_pid != before_pid {
            return Err("mixed refusal replaced the active process".into());
        }

        Ok(())
    }

    #[test]
    fn test_attach_process_id_refusal_emits_no_events() -> Result<(), Box<dyn std::error::Error>> {
        // The refusal path must be observable as event-silent: with an event
        // channel installed, no stopped/entry/thread/process/terminal event may
        // be emitted for a refused processId attach.
        use std::sync::mpsc::sync_channel;
        let mut adapter = DebugAdapter::new();
        let (tx, rx) = sync_channel::<super::sync_utils::DapMessageWithEpoch>(64);
        // Tests are a child module of `debug_adapter`, so the private field is
        // directly reachable; no production setter is needed.
        adapter.event_sender = Some(EventSender::new(tx));

        let args = json!({ "processId": std::process::id(), "stopOnEntry": true });
        let response = adapter.handle_request(1, "attach", Some(args));
        match response {
            DapMessage::Response { success, .. } => {
                if success {
                    return Err("processId attach must be refused (#8109)".into());
                }
            }
            _ => return Err("Expected response".into()),
        }

        // handle_request is synchronous, so any (forbidden) event emission
        // would already be queued in the channel by the time it returns;
        // require the channel to be empty without sleeping.
        match rx.try_recv() {
            Ok(event) => {
                return Err(format!("refused processId attach emitted an event: {event:?}").into());
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                return Err("event channel disconnected during attach refusal".into());
            }
        }
        for (seq, args, expected) in [
            (
                2,
                json!({ "processId": std::process::id(), "host": "127.0.0.1", "port": 13603 }),
                "Ambiguous attach",
            ),
            (
                3,
                json!({ "processId": "not-a-number", "host": "127.0.0.1", "port": 13603 }),
                "Invalid processId",
            ),
        ] {
            let response = adapter.handle_request(seq, "attach", Some(args));
            match response {
                DapMessage::Response { success, message, .. } => {
                    if success || !message.is_some_and(|message| message.contains(expected)) {
                        return Err(
                            format!("unexpected mixed attach refusal for {expected}").into()
                        );
                    }
                }
                _ => return Err("Expected response".into()),
            }
            if let Ok(event) = rx.try_recv() {
                return Err(format!("mixed attach refusal emitted an event: {event:?}").into());
            }
        }
        Ok(())
    }

    #[test]
    fn test_attach_empty_host() -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        let args = json!({
            "host": "",
            "port": 13603
        });
        let response = adapter.handle_request(1, "attach", Some(args));

        match response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success);
                assert_eq!(command, "attach");
                assert!(message.is_some());
                let msg = message.ok_or("Expected message")?;
                assert!(msg.contains("Host cannot be empty"));
            }
            _ => return Err("Expected response".into()),
        }
        Ok(())
    }

    #[test]
    fn test_attach_whitespace_host() -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        let args = json!({
            "host": "   ",
            "port": 13603
        });
        let response = adapter.handle_request(1, "attach", Some(args));

        match response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success);
                assert_eq!(command, "attach");
                assert!(message.is_some());
                let msg = message.ok_or("Expected message")?;
                assert!(msg.contains("Host cannot be empty"));
            }
            _ => return Err("Expected response".into()),
        }
        Ok(())
    }

    #[test]
    fn test_attach_zero_port() -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        let args = json!({
            "host": "localhost",
            "port": 0
        });
        let response = adapter.handle_request(1, "attach", Some(args));

        match response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success);
                assert_eq!(command, "attach");
                assert!(message.is_some());
                let msg = message.ok_or("Expected message")?;
                assert_eq!(msg, "Invalid port: expected an integer in range 1-65535");
            }
            _ => return Err("Expected response".into()),
        }
        Ok(())
    }

    #[test]
    fn test_attach_zero_timeout() -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        let args = json!({
            "host": "localhost",
            "port": 13603,
            "timeout": 0
        });
        let response = adapter.handle_request(1, "attach", Some(args));

        match response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success);
                assert_eq!(command, "attach");
                assert!(message.is_some());
                let msg = message.ok_or("Expected message")?;
                assert!(msg.contains("Timeout must be greater than 0"));
            }
            _ => return Err("Expected response".into()),
        }
        Ok(())
    }

    #[test]
    fn test_attach_excessive_timeout() -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        let args = json!({
            "host": "localhost",
            "port": 13603,
            "timeout": 400000
        });
        let response = adapter.handle_request(1, "attach", Some(args));

        match response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success);
                assert_eq!(command, "attach");
                assert!(message.is_some());
                let msg = message.ok_or("Expected message")?;
                assert!(msg.contains("Timeout cannot exceed"));
            }
            _ => return Err("Expected response".into()),
        }
        Ok(())
    }

    #[test]
    fn test_attach_custom_port() -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        let args = json!({
            "host": "127.0.0.1",
            "port": 9000
        });
        let response = adapter.handle_request(1, "attach", Some(args));

        match response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success); // Not yet implemented
                assert_eq!(command, "attach");
                assert!(message.is_some());
                let msg = message.ok_or("Expected message")?;
                assert!(msg.contains("127.0.0.1:9000"));
            }
            _ => return Err("Expected response".into()),
        }
        Ok(())
    }

    #[test]
    fn test_attach_trims_host_for_tcp_target() -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        let args = json!({
            "host": " 127.0.0.1 ",
            "port": 9000
        });
        let response = adapter.handle_request(1, "attach", Some(args));

        match response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success);
                assert_eq!(command, "attach");
                assert!(message.is_some());
                let msg = message.ok_or("Expected message")?;
                assert!(msg.contains("127.0.0.1:9000"));
            }
            _ => return Err("Expected response".into()),
        }
        Ok(())
    }

    #[test]
    fn test_attach_accepts_timeout_ms_alias() -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        let args = json!({
            "host": "localhost",
            "port": 13603,
            "timeoutMs": 0
        });
        let response = adapter.handle_request(1, "attach", Some(args));

        match response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success);
                assert_eq!(command, "attach");
                assert!(message.is_some());
                let msg = message.ok_or("Expected message")?;
                assert!(msg.contains("Timeout must be greater than 0"));
            }
            _ => return Err("Expected response".into()),
        }
        Ok(())
    }

    #[test]
    fn test_tcp_session_threads_non_empty() -> Result<(), Box<dyn std::error::Error>> {
        let adapter = DebugAdapter::new();
        // Inject a TcpAttachSession so handle_threads sees it
        {
            let mut guard = lock_or_recover(&adapter.tcp_session, "test.tcp_session");
            *guard = Some(TcpAttachSession::new());
        }
        let response = adapter.handle_threads(1, 1);
        match response {
            DapMessage::Response { success, body: Some(body), .. } => {
                assert!(success);
                let threads = body["threads"].as_array().ok_or("threads must be array")?;
                assert!(!threads.is_empty(), "TCP attach should return non-empty threads");
                assert_eq!(threads[0]["id"], 1);
                assert_eq!(threads[0]["name"], "TCP Attached Thread");
            }
            _ => return Err("Expected successful response with body".into()),
        }
        Ok(())
    }

    #[test]
    fn test_attach_port_out_of_range() -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        // Initialize first so attach is allowed
        let _ = adapter.handle_request(1, "initialize", None);

        for port in [65536_u64, 70000, u64::MAX] {
            let args = json!({ "port": port });
            let response = adapter.handle_request(2, "attach", Some(args));
            match response {
                DapMessage::Response { success, message, .. } => {
                    assert!(!success, "port {port} should be rejected");
                    assert!(
                        message.as_deref()
                            == Some("Invalid port: expected an integer in range 1-65535"),
                        "expected invalid-port error for port {port}, got: {message:?}"
                    );
                }
                _ => return Err(format!("Expected error response for port {port}").into()),
            }
        }
        Ok(())
    }

    #[test]
    fn test_attach_port_valid_boundary() {
        let mut adapter = DebugAdapter::new();
        let _ = adapter.handle_request(1, "initialize", None);

        // Port 1 and 65535 should pass port validation (may fail later at TCP connect)
        for port in [1_u64, 65535] {
            let args = json!({ "port": port });
            let response = adapter.handle_request(2, "attach", Some(args));
            if let DapMessage::Response { message, .. } = response {
                // Boundary integers must pass the native port validation.
                assert!(
                    !message.as_ref().is_some_and(|m| m.contains("Invalid port")),
                    "port {port} should pass range validation, got: {message:?}"
                );
            }
        }
    }

    #[test]
    fn test_goto_missing_arguments() -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        let response = adapter.handle_request(1, "goto", None);
        match response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success);
                assert_eq!(command, "goto");
                // #9064: the fail-closed gate refuses goto before argument
                // parsing while standard goto is unadvertised.
                let msg = message.as_deref().unwrap_or("");
                assert!(
                    msg.contains("unsupported"),
                    "goto must be refused by the fail-closed gate, got: {msg}"
                );
            }
            _ => return Err("Expected response".into()),
        }
        Ok(())
    }

    #[test]
    fn test_goto_invalid_target() -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        let response =
            adapter.handle_request(1, "goto", Some(json!({"threadId": 1, "targetId": -1})));
        match response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success);
                assert_eq!(command, "goto");
                // #9064: no target lookup runs while standard goto is
                // unadvertised — the gate refuses before the map is touched.
                let msg = message.as_deref().unwrap_or("");
                assert!(
                    msg.contains("unsupported"),
                    "goto must be refused by the fail-closed gate, got: {msg}"
                );
            }
            _ => return Err("Expected response".into()),
        }
        Ok(())
    }

    #[test]
    fn test_goto_no_session() -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        // Seed a mapping so an un-gated handler would resolve and try to resume.
        {
            let mut goto_map = lock_or_recover(&adapter.goto_targets, "test.goto_targets");
            goto_map.insert(10, ("/test/file.pl".to_string(), 10));
        }
        let response =
            adapter.handle_request(1, "goto", Some(json!({"threadId": 1, "targetId": 10})));
        match response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success);
                assert_eq!(command, "goto");
                // #9064: goto fails closed before any session lookup or resume;
                // the seeded target must remain retained for auditability.
                let msg = message.as_deref().unwrap_or("");
                assert!(
                    msg.contains("unsupported"),
                    "goto must be refused by the fail-closed gate, got: {msg}"
                );
            }
            _ => return Err("Expected response".into()),
        }
        let goto_map = lock_or_recover(&adapter.goto_targets, "test.goto_targets");
        assert!(goto_map.contains_key(&10), "rejected goto must not consume the target");
        Ok(())
    }

    #[test]
    fn test_terminate_threads_capability_is_not_advertised()
    -> Result<(), Box<dyn std::error::Error>> {
        // #5045: supportsTerminateThreadsRequest is not advertised because the
        // handler unconditionally returns success: false.
        let mut adapter = DebugAdapter::new();
        let init = adapter.handle_request(1, "initialize", None);
        let capabilities = match init {
            DapMessage::Response { success: true, body: Some(body), .. } => body,
            _ => return Err("Expected successful initialize response".into()),
        };
        let cap_map = capabilities.as_object().ok_or("body must be object")?;
        assert_eq!(
            cap_map.get("supportsTerminateThreadsRequest").and_then(|v| v.as_bool()),
            Some(false),
            "supportsTerminateThreadsRequest must not be advertised (handler always fails)"
        );
        Ok(())
    }

    #[test]
    fn test_restart_frame_capability_is_not_advertised() -> Result<(), Box<dyn std::error::Error>> {
        // #5045: supportsRestartFrame is not advertised because the handler
        // unconditionally returns failure ("Perl does not support restarting
        // execution from a specific stack frame").
        let mut adapter = DebugAdapter::new();
        let init = adapter.handle_request(1, "initialize", None);
        let capabilities = match init {
            DapMessage::Response { success: true, body: Some(body), .. } => body,
            _ => return Err("Expected successful initialize response".into()),
        };
        let cap_map = capabilities.as_object().ok_or("body must be object")?;
        assert_eq!(
            cap_map.get("supportsRestartFrame").and_then(|v| v.as_bool()),
            Some(false),
            "supportsRestartFrame must not be advertised (handler always fails)"
        );
        Ok(())
    }

    #[test]
    fn test_goto_requests_fail_closed_while_unadvertised() -> Result<(), Box<dyn std::error::Error>>
    {
        // #9064: standard goto/gotoTargets are fail-closed while the catalog
        // rows are unadvertised. The adapter must explicitly refuse both
        // requests instead of publishing run-to-line as standard goto.
        let mut adapter = DebugAdapter::new();

        let gt_response = adapter.handle_request(
            1,
            "gotoTargets",
            Some(json!({"source": {"path": "/tmp/nonexistent.pl"}, "line": 1})),
        );
        match gt_response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success, "gotoTargets must fail closed while unadvertised");
                assert_eq!(command, "gotoTargets");
                let msg = message.as_deref().unwrap_or("");
                assert!(
                    msg.contains("unsupported"),
                    "gotoTargets must explain that standard goto is unsupported, got: {msg}"
                );
            }
            _ => return Err("Expected response".into()),
        }

        let goto_response =
            adapter.handle_request(2, "goto", Some(json!({"threadId": 1, "targetId": 999})));
        match goto_response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success, "goto must fail closed while unadvertised");
                assert_eq!(command, "goto");
                let msg = message.as_deref().unwrap_or("");
                assert!(
                    msg.contains("unsupported"),
                    "goto must explain that standard goto is unsupported, got: {msg}"
                );
            }
            _ => return Err("Expected response".into()),
        }
        Ok(())
    }

    #[test]
    fn test_goto_targets_unsupported_does_not_discover_or_store()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write;

        let mut adapter = DebugAdapter::new();
        adapter.handle_request(1, "initialize", None);

        // A valid Perl source with executable lines: while unsupported, the
        // adapter must not run AST discovery or publish any target (#9064).
        let dir = tempfile::tempdir()?;
        let file_path = dir.path().join("test_goto.pl");
        {
            let mut f = std::fs::File::create(&file_path)?;
            writeln!(f, "my $x = 1;")?;
            writeln!(f, "my $y = 2;")?;
            writeln!(f, "print $x + $y;")?;
        }

        let path_str = file_path.to_string_lossy().to_string();
        let response = adapter.handle_request(
            2,
            "gotoTargets",
            Some(json!({
                "source": {"path": path_str},
                "line": 2
            })),
        );

        match response {
            DapMessage::Response { success, body, message, .. } => {
                assert!(!success, "gotoTargets on a valid source must still fail closed");
                assert!(body.is_none(), "unsupported gotoTargets must not publish a targets body");
                assert!(message.is_some(), "unsupported gotoTargets must explain why");
            }
            _ => return Err("Expected response".into()),
        }

        // No target may be retained for a later goto to consume.
        let goto_map = lock_or_recover(&adapter.goto_targets, "test.goto_targets");
        assert!(goto_map.is_empty(), "unsupported gotoTargets must not store target mappings");
        Ok(())
    }

    #[test]
    fn test_rejected_goto_preserves_retained_target() -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        adapter.handle_request(1, "initialize", None);

        // Seed a retained target as if an earlier negotiation had stored it.
        {
            let mut goto_map = lock_or_recover(&adapter.goto_targets, "test.goto_targets");
            goto_map.insert(42, ("/some/file.pl".to_string(), 10));
        }

        // A rejected goto must fail closed WITHOUT consuming the retained
        // target or touching the session (#9064).
        let response =
            adapter.handle_request(2, "goto", Some(json!({"threadId": 1, "targetId": 42})));
        match response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success, "goto while unsupported must fail");
                assert_eq!(command, "goto");
                let msg = message.as_deref().unwrap_or("");
                assert!(
                    msg.contains("unsupported"),
                    "goto must explain that standard goto is unsupported, got: {msg}"
                );
            }
            _ => return Err("Expected response".into()),
        }

        // The retained target must still be present: a rejected goto cannot
        // consume or invalidate it.
        let goto_map = lock_or_recover(&adapter.goto_targets, "test.goto_targets");
        assert!(
            goto_map.contains_key(&42),
            "rejected goto must not consume the retained goto target"
        );
        Ok(())
    }

    /// #9089: the negotiation gate refuses before path validation, so a
    /// traversal path receives the authority refusal — not a path-validation
    /// error. The fixture self-validates that the requested path genuinely
    /// escapes the workspace root, so the test cannot silently pass on a safe
    /// path.
    #[test]
    fn test_inline_values_refusal_precedes_traversal_validation()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        adapter.handle_request(1, "initialize", None);

        let dir = tempfile::tempdir()?;
        *lock_or_recover(&adapter.workspace_root, "test.workspace_root") =
            Some(dir.path().to_path_buf());

        // Self-validation: resolve the fixture lexically against the
        // canonical workspace root and require that it escapes — otherwise
        // this test exercises no traversal at all and would pass on a safe
        // path.
        let traversal = "../../../etc/passwd";
        let canonical_root = dir.path().canonicalize()?;
        let joined = canonical_root.join(traversal);
        let mut resolved: Vec<std::path::Component<'_>> = Vec::new();
        for component in joined.components() {
            match component {
                std::path::Component::ParentDir => {
                    resolved.pop();
                }
                std::path::Component::CurDir => {}
                other => resolved.push(other),
            }
        }
        let resolved: std::path::PathBuf = resolved.iter().collect();
        assert!(
            !resolved.starts_with(&canonical_root),
            "fixture must escape the workspace root: {resolved:?} must not be under \
             {canonical_root:?}"
        );

        let response = adapter.handle_request(
            2,
            "inlineValues",
            Some(json!({
                "source": {"path": traversal},
                "startLine": 1,
                "endLine": 1
            })),
        );
        match response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success, "inlineValues with traversal path should fail");
                assert_eq!(command, "inlineValues");
                let msg = message.as_deref().unwrap_or("");
                // #9089: the negotiation gate refuses before path validation
                // and any filesystem read, so even a traversal path receives
                // the authority refusal rather than a path-validation error.
                assert_eq!(
                    msg,
                    crate::backend::capabilities::INLINE_VALUES_EXTENSION_UNSUPPORTED_MESSAGE,
                    "should report the negotiation refusal, got: {msg}"
                );
            }
            _ => return Err("Expected response".into()),
        }
        Ok(())
    }

    #[test]
    fn test_source_rejects_traversal() -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        adapter.handle_request(1, "initialize", None);

        // Set workspace root to a temp directory
        let dir = tempfile::tempdir()?;
        *lock_or_recover(&adapter.workspace_root, "test.workspace_root") =
            Some(dir.path().to_path_buf());

        let response = adapter.handle_request(
            2,
            "source",
            Some(json!({
                "source": {"path": "../../../etc/passwd"},
                "sourceReference": 0
            })),
        );
        match response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success, "source with traversal path should fail");
                assert_eq!(command, "source");
                let msg = message.as_deref().unwrap_or("");
                assert!(
                    msg.contains("Path validation failed"),
                    "should report path validation failure, got: {msg}"
                );
            }
            _ => return Err("Expected response".into()),
        }
        Ok(())
    }

    #[test]
    fn test_breakpoint_locations_rejects_traversal() -> Result<(), Box<dyn std::error::Error>> {
        // #9581: breakpointLocations is floored, so the request is rejected by
        // the dispatch gate before any path validation or source read. The
        // traversal input can never reach the filesystem.
        let mut adapter = DebugAdapter::new();
        adapter.handle_request(1, "initialize", None);

        let dir = tempfile::tempdir()?;
        *lock_or_recover(&adapter.workspace_root, "test.workspace_root") =
            Some(dir.path().to_path_buf());

        let response = adapter.handle_request(
            2,
            "breakpointLocations",
            Some(json!({
                "source": {"path": "../../../etc/passwd"},
                "line": 1
            })),
        );
        match response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success, "breakpointLocations is floored and must fail");
                assert_eq!(command, "breakpointLocations");
                let msg = message.as_deref().unwrap_or("");
                assert!(
                    msg.contains("unsupported")
                        && msg.contains("supportsBreakpointLocationsRequest")
                        && msg.contains("#9581"),
                    "should report the #9581 floor rejection before path work, got: {msg}"
                );
            }
            _ => return Err("Expected response".into()),
        }
        Ok(())
    }

    #[test]
    fn test_goto_targets_rejects_traversal() -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        adapter.handle_request(1, "initialize", None);

        let dir = tempfile::tempdir()?;
        *lock_or_recover(&adapter.workspace_root, "test.workspace_root") =
            Some(dir.path().to_path_buf());

        let response = adapter.handle_request(
            2,
            "gotoTargets",
            Some(json!({
                "source": {"path": "../../../etc/passwd"},
                "line": 1
            })),
        );
        match response {
            DapMessage::Response { success, command, message, .. } => {
                assert!(!success, "gotoTargets with traversal path should fail");
                assert_eq!(command, "gotoTargets");
                // #9064: the fail-closed gate refuses gotoTargets before any
                // path validation or filesystem access, so traversal can never
                // reach target discovery at all.
                let msg = message.as_deref().unwrap_or("");
                assert!(
                    msg.contains("unsupported"),
                    "should be refused by the fail-closed gate, got: {msg}"
                );
            }
            _ => return Err("Expected response".into()),
        }
        Ok(())
    }

    // --- Signal handling tests (#3028) ---

    #[test]
    fn test_send_continue_signal_does_not_panic_on_pid_1() {
        // PID 1 on Unix is init (EPERM). On Windows, send_continue_signal is a
        // no-op that returns true (no SIGCONT equivalent — #4639).
        // Must not panic on any platform.
        let adapter = DebugAdapter::new();
        let _ = adapter.send_continue_signal(1);
    }

    #[test]
    fn test_send_interrupt_signal_does_not_panic_on_pid_1() {
        let adapter = DebugAdapter::new();
        let _ = adapter.send_interrupt_signal(1);
    }

    #[test]
    fn test_send_continue_signal_pid_zero_returns_false() {
        let adapter = DebugAdapter::new();
        assert!(!adapter.send_continue_signal(0));
    }

    #[test]
    fn test_send_interrupt_signal_pid_zero_returns_false() {
        let adapter = DebugAdapter::new();
        assert!(!adapter.send_interrupt_signal(0));
    }

    #[test]
    #[cfg(unix)]
    fn test_send_continue_signal_nonexistent_pid_returns_false() {
        let adapter = DebugAdapter::new();
        assert!(!adapter.send_continue_signal(999_999));
    }

    #[test]
    #[cfg(unix)]
    fn test_send_interrupt_signal_nonexistent_pid_returns_false() {
        let adapter = DebugAdapter::new();
        assert!(!adapter.send_interrupt_signal(999_999));
    }

    // ── Windows signal delivery tests (#4639) ──────────────────────────────────

    /// On Windows, `send_continue_signal` returns `true` for a nonzero pid.
    ///
    /// Regression for #4639 defect #1: the old Windows branch always returned
    /// `false`, which the adapter could misinterpret as "stuck". The fix returns
    /// `true` because external-process continue is a no-op on Windows, not a
    /// failure.
    #[test]
    #[cfg(windows)]
    fn test_send_continue_signal_returns_true_on_windows_for_nonzero_pid() {
        let adapter = DebugAdapter::new();
        let pid = std::process::id();
        assert!(
            adapter.send_continue_signal(pid),
            "send_continue_signal should return true on Windows for a nonzero pid (no-op, not failure)"
        );
    }

    /// On Windows, `send_interrupt_signal` for a nonexistent pid does not panic.
    ///
    /// Regression for #4639 defect #2: the old code could call terminate_child_process
    /// as a fallback on stdin-write failure. The fix returns `false` cleanly without
    /// destroying the debuggee.
    #[test]
    #[cfg(windows)]
    fn test_send_interrupt_signal_nonexistent_pid_no_panic_on_windows() {
        let adapter = DebugAdapter::new();
        // The key assertion is that it doesn't panic or destroy anything.
        let _ = adapter.send_interrupt_signal(999_999);
    }

    // ── context_re unit tests ─────────────────────────────────────────────────

    /// Helper: apply context_re to `line` and return (file, line_num) if matched.
    fn apply_context_re(line: &str) -> Option<(String, String)> {
        let re = context_re()?;
        let caps = re.captures(line)?;
        let file =
            caps.name("file").or_else(|| caps.name("file2")).map(|m| m.as_str().to_string())?;
        let line_num =
            caps.name("line").or_else(|| caps.name("line2")).map(|m| m.as_str().to_string())?;
        Some((file, line_num))
    }

    #[test]
    fn test_context_re_unix_path() {
        let result = apply_context_re("main::(/path/to/file.pl:42):");
        assert_eq!(result, Some(("/path/to/file.pl".to_string(), "42".to_string())));
    }

    #[test]
    fn test_context_re_windows_drive_letter_backslash() {
        // Windows drive-letter path: colon followed by backslash must be captured
        // as part of the file path, not treated as a line-number separator.
        let result = apply_context_re(r"main::(C:\Users\name\file.pl:42):");
        assert_eq!(result, Some((r"C:\Users\name\file.pl".to_string(), "42".to_string())));
    }

    #[test]
    fn test_context_re_windows_drive_letter_forward_slash() {
        // Forward-slash Windows path from Git Bash / cross-platform tools.
        let result = apply_context_re("main::(C:/Users/file.pl:7):");
        assert_eq!(result, Some(("C:/Users/file.pl".to_string(), "7".to_string())));
    }

    #[test]
    fn test_context_re_windows_drive_path_with_spaces() -> Result<(), String> {
        let result = apply_context_re(r"main::(C:\Program Files\Perl\file.pl:7):");
        let expected = Some((r"C:\Program Files\Perl\file.pl".to_string(), "7".to_string()));
        if result != expected {
            return Err(format!("Windows spaced path parsed as {result:?}; expected {expected:?}"));
        }
        Ok(())
    }

    #[test]
    fn test_context_re_unc_path() {
        // UNC path (Windows network share).
        let result = apply_context_re(r"main::(\\server\share\file.pl:5):");
        assert_eq!(result, Some((r"\\server\share\file.pl".to_string(), "5".to_string())));
    }

    #[test]
    fn test_context_re_named_function() {
        // Func::Name context line.
        let result = apply_context_re("Foo::Bar::(/path/script.pl:10):");
        assert_eq!(result, Some(("/path/script.pl".to_string(), "10".to_string())));
    }

    #[test]
    fn test_context_re_windows_path_named_function() {
        // Func::Name context line with Windows path.
        let result = apply_context_re(r"Foo::Bar::(C:\path\script.pl:10):");
        assert_eq!(result, Some((r"C:\path\script.pl".to_string(), "10".to_string())));
    }

    #[test]
    fn context_re_accepts_perl_named_sub_without_trailing_namespace_separator() -> Result<(), String>
    {
        let result = apply_context_re(r"main::inner_sub(C:\Temp\scope_filter_locals.pl:9):")
            .ok_or("named-sub debugger context did not match")?;
        let expected = (r"C:\Temp\scope_filter_locals.pl".to_string(), "9".to_string());
        if result != expected {
            return Err(format!("named-sub context parsed as {result:?}; expected {expected:?}"));
        }
        Ok(())
    }

    #[test]
    fn test_context_re_path_with_spaces() -> Result<(), String> {
        // Spaces are valid in Unix and Windows paths and must remain part of the
        // source location rather than preventing the initial frame from forming.
        let result = apply_context_re("main::(/path with spaces/file.pl:5):");
        let expected = Some(("/path with spaces/file.pl".to_string(), "5".to_string()));
        if result != expected {
            return Err(format!("spaced path parsed as {result:?}; expected {expected:?}"));
        }
        Ok(())
    }

    #[test]
    fn test_context_re_path_with_spaces_and_parentheses() -> Result<(), String> {
        let result = apply_context_re("main::(/path with spaces (ctx)/file (name).pl:5):");
        let expected =
            Some(("/path with spaces (ctx)/file (name).pl".to_string(), "5".to_string()));
        if result != expected {
            return Err(format!("parenthesized path parsed as {result:?}; expected {expected:?}"));
        }
        Ok(())
    }

    #[test]
    fn test_context_re_accepts_perl_source_statement_suffix() -> Result<(), String> {
        let result = apply_context_re("main::(/tmp/script.pl:4):\tif ($x =~ /:99)/) {")
            .ok_or("perl source statement suffix was not accepted")?;
        let expected = ("/tmp/script.pl".to_string(), "4".to_string());
        if result != expected {
            return Err(format!("source suffix parsed as {result:?}; expected {expected:?}"));
        }
        Ok(())
    }

    #[test]
    fn test_context_re_path_with_earlier_digit_colon_parenthesis() -> Result<(), String> {
        let result = apply_context_re("main::(/tmp/a:12)/file.pl:3):");
        let expected = Some(("/tmp/a:12)/file.pl".to_string(), "3".to_string()));
        if result != expected {
            return Err(format!("digit-colon path parsed as {result:?}; expected {expected:?}"));
        }
        Ok(())
    }

    #[test]
    fn test_context_re_source_suffix_uses_last_delimiter() -> Result<(), String> {
        let result = apply_context_re("main::(/tmp/a:12): b.pl:3):\tmy $entry = 1;")
            .ok_or("context with source suffix did not match")?;
        let expected = ("/tmp/a:12): b.pl".to_string(), "3".to_string());
        if result != expected {
            return Err(format!("source suffix parsed as {result:?}; expected {expected:?}"));
        }
        Ok(())
    }

    #[test]
    fn test_context_re_rejects_unmarked_prompt_text() -> Result<(), String> {
        let result = apply_context_re("main::(/tmp/file.pl:3): text :99) text");
        if result.is_some() {
            return Err(format!("unmarked prompt text was accepted as {result:?}"));
        }
        Ok(())
    }

    #[test]
    fn test_context_re_preserves_legacy_main_fallback_shapes() -> Result<(), String> {
        let cases = [
            ("main::(/tmp/file.pl):3:", "/tmp/file.pl"),
            ("main::/tmp/file.pl:3:", "/tmp/file.pl"),
        ];
        for (input, expected_file) in cases {
            let result = apply_context_re(input);
            let expected = Some((expected_file.to_string(), "3".to_string()));
            if result != expected {
                return Err(format!(
                    "legacy context {input:?} parsed as {result:?}; expected {expected:?}"
                ));
            }
        }
        Ok(())
    }

    #[test]
    fn test_context_re_rejects_malformed_line_delimiter() -> Result<(), String> {
        let result = apply_context_re("main::(/tmp/file.pl:3x):");
        if result.is_some() {
            return Err(format!("malformed line delimiter was accepted as {result:?}"));
        }
        Ok(())
    }

    #[test]
    fn test_context_re_colon_digit_is_line_separator() {
        // Colon followed by digit is the line-number separator, not a path component.
        // "/path/file.pl:42" should yield file="/path/file.pl", line="42".
        let result = apply_context_re("main::(/path/file.pl:42):");
        assert_eq!(result, Some(("/path/file.pl".to_string(), "42".to_string())));
    }

    // Helper to create a test stack frame for #964 and #933 tests
    fn make_test_frame(line_num: i32) -> StackFrame {
        StackFrame::new(
            line_num,
            format!("test_func::{}", line_num),
            Source::new(format!("/test/file{}.pl", line_num)),
            line_num,
        )
    }

    #[test]
    fn test_handle_continue_clears_stack_frames() -> Result<(), Box<dyn std::error::Error>> {
        let adapter = DebugAdapter::new();
        adapter.seed_session_for_test()?;
        adapter.inject_stack_frames_for_test(vec![make_test_frame(1), make_test_frame(2)]);

        // Precondition: frames are present
        assert_eq!(
            adapter.stack_frames_snapshot_for_test().len(),
            2,
            "precondition: should have 2 frames before continue"
        );

        // Call the handler (this should clear stack_frames)
        let _response = adapter.handle_continue(1, 1, Some(json!({"threadId": 1})));

        // Assert: frames are now cleared (FAILS if fix not implemented)
        assert_eq!(
            adapter.stack_frames_snapshot_for_test().len(),
            0,
            "handle_continue must clear stack_frames after resume"
        );
        Ok(())
    }

    #[test]
    fn test_handle_next_clears_stack_frames() -> Result<(), Box<dyn std::error::Error>> {
        let adapter = DebugAdapter::new();
        adapter.seed_session_for_test()?;
        adapter.inject_stack_frames_for_test(vec![make_test_frame(1), make_test_frame(2)]);

        assert_eq!(adapter.stack_frames_snapshot_for_test().len(), 2);
        let _response = adapter.handle_next(1, 1, Some(json!({"threadId": 1})));
        assert_eq!(
            adapter.stack_frames_snapshot_for_test().len(),
            0,
            "handle_next must clear stack_frames after resume"
        );
        Ok(())
    }

    #[test]
    fn test_handle_step_in_clears_stack_frames() -> Result<(), Box<dyn std::error::Error>> {
        let adapter = DebugAdapter::new();
        adapter.seed_session_for_test()?;
        adapter.inject_stack_frames_for_test(vec![make_test_frame(1), make_test_frame(2)]);

        assert_eq!(adapter.stack_frames_snapshot_for_test().len(), 2);
        let _response = adapter.handle_step_in(1, 1, Some(json!({"threadId": 1})));
        assert_eq!(
            adapter.stack_frames_snapshot_for_test().len(),
            0,
            "handle_step_in must clear stack_frames after resume"
        );
        Ok(())
    }

    #[test]
    fn test_handle_step_out_clears_stack_frames() -> Result<(), Box<dyn std::error::Error>> {
        let adapter = DebugAdapter::new();
        adapter.seed_session_for_test()?;
        adapter.inject_stack_frames_for_test(vec![make_test_frame(1), make_test_frame(2)]);

        assert_eq!(adapter.stack_frames_snapshot_for_test().len(), 2);
        let _response = adapter.handle_step_out(1, 1, Some(json!({"threadId": 1})));
        assert_eq!(
            adapter.stack_frames_snapshot_for_test().len(),
            0,
            "handle_step_out must clear stack_frames after resume"
        );
        Ok(())
    }

    /// Pause cannot interrupt a running program on Windows. It must say so and
    /// leave the session alone, not report success or write to the debugger's
    /// input.
    #[cfg(windows)]
    #[test]
    fn test_pause_on_windows_is_refused_without_touching_the_session()
    -> Result<(), Box<dyn std::error::Error>> {
        let adapter = DebugAdapter::new();
        adapter.seed_session_for_test()?;
        adapter.inject_stack_frames_for_test(vec![make_test_frame(1), make_test_frame(2)]);
        lock_or_recover(&adapter.session, "test.pause_windows")
            .as_mut()
            .ok_or("test session was not seeded")?
            .state = DebugState::Running;

        let refused = adapter.handle_pause(1, 1, Some(json!({"threadId": 1})));
        let DapMessage::Response { success: false, message: Some(message), .. } = refused else {
            return Err(format!("pause was not refused on Windows: {refused:?}").into());
        };
        assert!(message.contains("not supported on Windows"), "{message}");
        assert_eq!(adapter.stack_frames_snapshot_for_test().len(), 2);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_handle_pause_clears_stack_frames() -> Result<(), Box<dyn std::error::Error>> {
        let adapter = DebugAdapter::new();
        adapter.seed_session_for_test()?;
        adapter.inject_stack_frames_for_test(vec![make_test_frame(1), make_test_frame(2)]);

        // The stop is still current, so its frames are too (#19898).
        let _response = adapter.handle_pause(1, 1, Some(json!({"threadId": 1})));
        assert_eq!(adapter.stack_frames_snapshot_for_test().len(), 2);

        {
            let mut guard = lock_or_recover(&adapter.session, "test.pause_clears");
            let session = guard.as_mut().ok_or("test session was not seeded")?;
            session.state = DebugState::Running;
            session.last_resume_mode = ResumeMode::Continue;
            session.reader_stop_epoch = 1;
        }
        let _response = adapter.handle_pause(2, 2, Some(json!({"threadId": 1})));
        assert_eq!(
            adapter.stack_frames_snapshot_for_test().len(),
            0,
            "pausing a running program must clear stack_frames"
        );
        Ok(())
    }

    /// #19878: before perl5db's startup stop has been read, the queued `c`
    /// would swallow the interrupt, so Pause must say so instead of succeeding.
    #[cfg(unix)]
    #[test]
    fn test_pause_during_startup_is_refused_until_the_startup_stop_is_read()
    -> Result<(), Box<dyn std::error::Error>> {
        let adapter = DebugAdapter::new();
        adapter.seed_running_session_for_test();
        let set = |mode: ResumeMode, epoch: u64| -> Result<(), Box<dyn std::error::Error>> {
            let mut guard = lock_or_recover(&adapter.session, "test.pause_startup");
            let session = guard.as_mut().ok_or("test session was not seeded")?;
            session.last_resume_mode = mode;
            session.reader_stop_epoch = epoch;
            Ok(())
        };
        let mode = || {
            lock_or_recover(&adapter.session, "test.pause_startup")
                .as_ref()
                .map(|session| session.last_resume_mode.clone())
        };

        set(ResumeMode::RunToBreakpoint, 0)?;
        let refused = adapter.handle_pause(1, 1, Some(json!({"threadId": 1})));
        let DapMessage::Response { success: false, message: Some(message), .. } = refused else {
            return Err(format!("startup pause was not refused: {refused:?}").into());
        };
        assert!(message.contains("still starting"), "{message}");
        assert_eq!(mode(), Some(ResumeMode::RunToBreakpoint));

        set(ResumeMode::RunToBreakpoint, 1)?;
        let accepted = adapter.handle_pause(2, 2, Some(json!({"threadId": 1})));
        assert!(
            matches!(accepted, DapMessage::Response { success: true, .. }),
            "pause after the startup stop must be delivered: {accepted:?}"
        );
        assert_eq!(mode(), Some(ResumeMode::Pause));
        Ok(())
    }

    #[test]
    fn test_rejected_goto_preserves_session_state() -> Result<(), Box<dyn std::error::Error>> {
        // #9064: goto is fail-closed while unadvertised. A rejected goto must
        // leave the stopped session untouched — no resume, no cache/frame
        // invalidation, no `continued` event — even when a retained target id
        // would otherwise resolve.
        let adapter = DebugAdapter::new();
        adapter.seed_session_for_test()?;
        adapter.inject_stack_frames_for_test(vec![make_test_frame(1), make_test_frame(2)]);

        // Precondition: frames are present
        assert_eq!(
            adapter.stack_frames_snapshot_for_test().len(),
            2,
            "precondition: should have 2 frames before goto"
        );

        // Seed a goto target so an un-gated handler would resolve and resume.
        {
            let mut goto_map = lock_or_recover(
                &adapter.goto_targets,
                "test.rejected_goto_preserves_session_state",
            );
            goto_map.insert(1, ("/tmp/test_goto.pl".to_string(), 5));
        }

        let _response = adapter.handle_goto(1, 1, Some(json!({"threadId": 1, "targetId": 1})));

        // A rejected goto must not invalidate the current suspension: the
        // stale-frame authority (generation) and frames stay coherent.
        assert_eq!(
            adapter.stack_frames_snapshot_for_test().len(),
            2,
            "rejected goto must not clear or mutate stack_frames"
        );
        Ok(())
    }

    #[test]
    fn test_configuration_done_without_launch_should_fail() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut adapter = DebugAdapter::new();

        // Call initialize first (correct)
        let init_response = adapter.handle_request(1, "initialize", None);
        match init_response {
            DapMessage::Response { success: true, command, .. } => {
                assert_eq!(command, "initialize");
            }
            _ => return Err("Initialize should succeed".into()),
        }

        // Call configurationDone WITHOUT calling launch first (incorrect sequence)
        let config_response = adapter.handle_request(2, "configurationDone", None);

        // This should FAIL because no session exists (launch was never called)
        match config_response {
            DapMessage::Response { success: false, command, message, .. } => {
                assert_eq!(command, "configurationDone");
                assert!(message.is_some(), "should provide error message");
                let msg = message.ok_or("Expected error message")?;
                assert!(
                    msg.contains("No active debug session")
                        || msg.contains("launch")
                        || msg.contains("session"),
                    "Error message should explain that launch was not called, got: {msg}"
                );
                Ok(())
            }
            DapMessage::Response { success: true, .. } => {
                Err("configurationDone should FAIL when no launch has been called".into())
            }
            _ => Err("Expected response".into()),
        }
    }

    #[test]
    fn test_launch_before_initialize_should_fail() -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();

        // Try to call launch WITHOUT calling initialize first (incorrect sequence)
        let launch_response = adapter.handle_request(
            1,
            "launch",
            Some(json!({
                "program": "/tmp/test.pl"
            })),
        );

        // This should FAIL because initialize was never called
        match launch_response {
            DapMessage::Response { success: false, command, message, .. } => {
                assert_eq!(command, "launch");
                assert!(message.is_some(), "should provide error message");
                let msg = message.ok_or("Expected error message")?;
                assert!(
                    msg.contains("initialize")
                        || msg.contains("Initialize")
                        || msg.contains("session"),
                    "Error message should explain that initialize is required, got: {msg}"
                );
                Ok(())
            }
            DapMessage::Response { success: true, .. } => {
                Err("launch should FAIL when initialize has not been called".into())
            }
            _ => Err("Expected response".into()),
        }
    }

    // --- Saturating cast helper tests (#3052) ---

    #[test]
    fn test_u64_to_u32_saturating_below_max() {
        assert_eq!(DebugAdapter::u64_to_u32_saturating(0), 0);
        assert_eq!(DebugAdapter::u64_to_u32_saturating(1), 1);
        assert_eq!(DebugAdapter::u64_to_u32_saturating(u32::MAX as u64), u32::MAX);
    }

    #[test]
    fn test_u64_to_u32_saturating_at_max() {
        assert_eq!(DebugAdapter::u64_to_u32_saturating(u32::MAX as u64), u32::MAX);
    }

    #[test]
    fn test_u64_to_u32_saturating_above_max() {
        assert_eq!(DebugAdapter::u64_to_u32_saturating(u32::MAX as u64 + 1), u32::MAX);
        assert_eq!(DebugAdapter::u64_to_u32_saturating(u64::MAX), u32::MAX);
    }

    #[test]
    fn test_u32_to_i32_saturating_below_max() {
        assert_eq!(DebugAdapter::u32_to_i32_saturating(0), 0);
        assert_eq!(DebugAdapter::u32_to_i32_saturating(1), 1);
        assert_eq!(DebugAdapter::u32_to_i32_saturating(i32::MAX as u32), i32::MAX);
    }

    #[test]
    fn test_u32_to_i32_saturating_at_max() {
        assert_eq!(DebugAdapter::u32_to_i32_saturating(i32::MAX as u32), i32::MAX);
    }

    #[test]
    fn test_u32_to_i32_saturating_above_max() {
        assert_eq!(DebugAdapter::u32_to_i32_saturating(i32::MAX as u32 + 1), i32::MAX);
        assert_eq!(DebugAdapter::u32_to_i32_saturating(u32::MAX), i32::MAX);
    }
}
