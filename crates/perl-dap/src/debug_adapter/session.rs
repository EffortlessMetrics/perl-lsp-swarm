use super::variable_cache::VariableCache;
use crate::reload::RuntimeModuleGenerationClock;
use crate::types::StackFrame;
use std::collections::HashMap;
use std::process::Child;

/// Active debug session
pub(super) struct DebugSession {
    /// Perl debugger process
    pub(super) process: Child,
    /// Current execution state
    pub(super) state: DebugState,
    /// Stack frames
    pub(super) stack_frames: Vec<StackFrame>,
    /// Best-effort arguments captured from verbose stack output, keyed by frame id.
    pub(super) stack_frame_arguments: HashMap<i32, Vec<String>>,
    /// Variables in current scope, including root scopes and child expansions.
    pub(super) variable_cache: VariableCache,
    /// Thread ID
    pub(super) thread_id: i32,
    /// Working directory used by the debuggee process for relative sources.
    pub(super) debuggee_cwd: std::path::PathBuf,
    /// Last resume command issued while running.
    pub(super) last_resume_mode: ResumeMode,
    /// Whether a `stopOnEntry` launch still owes the client exactly one
    /// `stopped(reason=entry)` event (#15637). The launch path no longer emits
    /// it eagerly: the output reader consumes this flag at the first real
    /// debugger suspension — after the native source frame and its ordering
    /// prompt when one is fresh, or after the prompt-only fallback frame when
    /// no fresh source frame exists — once stopped-state and frame authority
    /// exist, so the event can never announce a stop that `stackTrace` cannot
    /// yet see.
    pub(super) entry_stop_pending: bool,
    /// Whether the debugger's implicit startup pause is still available for
    /// projection onto an acknowledged main-source breakpoint.
    pub(super) initial_stop_pending: bool,
    /// Monotonic stopped-suspension authority used to prevent old frame ids
    /// from becoming valid again when the debugger reuses a numeric frame id.
    pub(super) stopped_generation: u64,
    /// Monotonic count of reader-published stop transitions (#18491). The
    /// output reader is the authority that publishes a stop (entry, step,
    /// breakpoint, exception) or retains the pre-configurationDone startup
    /// pause. Adapter-internal framed queries that mask the session as
    /// `Stopped` for their echo window snapshot this epoch and only restore
    /// their masked state when it is unchanged, so they can never clobber a
    /// suspension the reader published while the query was in flight.
    pub(super) reader_stop_epoch: u64,
    /// Monotonic runtime-module generation authority (ADR-0046 §4): advanced
    /// by both terminal mutation outcomes of a loaded-module reload and
    /// reset only when the debuggee process/session is replaced. Carried on
    /// the session per the frozen contract (#10097/#10102).
    pub(super) module_generation: RuntimeModuleGenerationClock,
}

#[derive(Debug, Clone, PartialEq)]
// Terminated is recorded by shutdown paths even when some targets only observe Running/Stopped.
#[allow(dead_code)]
pub(super) enum DebugState {
    Running,
    Stopped,
    Terminated,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum ResumeMode {
    Continue,
    /// Like `Continue` but auto-continues past any non-breakpoint stop.
    /// Used when `configurationDone` runs with `stopOnEntry: false` to
    /// silently skip the debugger's implicit first-line stop and run to
    /// the first user-set breakpoint.
    RunToBreakpoint,
    Next,
    StepIn,
    StepOut,
    /// An interrupt was delivered to the running program (#19878). The next
    /// native source context is the pause the client asked for, whatever resume
    /// command was in flight.
    #[cfg_attr(not(unix), allow(dead_code))]
    Pause,
    /// Run-to-line resume. Unreachable while standard DAP `goto` is fail-closed
    /// (#9064); retained for the proven-primitive re-enable gate.
    #[allow(dead_code)]
    Goto,
    Unknown,
}
