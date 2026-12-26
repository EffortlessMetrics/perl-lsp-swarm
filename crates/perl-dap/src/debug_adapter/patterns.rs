use regex::Regex;
use std::collections::VecDeque;

use super::regexes::{
    ANSI_ESCAPE_RE, ASSIGNMENT_OPS_RE, CONTEXT_RE, DANGEROUS_OPS_RE, DEREF_RE, DIE_SUFFIX_RE,
    ERROR_RE, EXCEPTION_RE, FUNCTION_BREAKPOINT_NAME_RE, GLOB_RE, INC_RE, PROMPT_RE,
    REGEX_MUTATION_RE, SET_VARIABLE_NAME_RE, STACK_FRAME_RE, VARIABLE_RE, WARNING_RE,
};

pub(super) const DEBUG_SESSION_TERMINATE_WAIT_MS: u64 = 250;
pub(super) const DEBUGGER_QUERY_WAIT_MS: u64 = 75;
pub(super) const DEBUGGER_FRAME_POLL_MS: u64 = 10;

/// Effective kill-confirmation budget for the terminate/cleanup paths.
///
/// Production keeps the tight [`DEBUG_SESSION_TERMINATE_WAIT_MS`] bounded
/// reap: after `kill()` the exit confirmation only needs to absorb
/// process-teardown latency, and a tight bound keeps a genuinely stuck
/// cleanup verdict prompt.
///
/// #17173: under the parallel unit-test suite the reaping thread itself can
/// be starved well past that budget (observed: 10 polls / 260ms for an
/// already-terminated child), which fails tests that drive real children
/// through `disconnect`/`terminate` and cleanup retries with a spurious
/// "cleanup remains unconfirmed" verdict. Test builds resolve a larger
/// budget so the assertion stays "the killed child was reaped", not "the
/// reaper thread won a scheduling race". The value stays under the
/// cleanup-driving tests' own 2s response deadlines so a slow confirm
/// surfaces as a pass, not as a different timeout, and the production
/// default is unchanged.
pub(super) fn debug_session_terminate_wait_ms() -> u64 {
    if cfg!(test) {
        // Test-build budget (#17173): ~5x the observed worst starvation
        // (260ms) while remaining under the 2s response deadlines of the
        // disconnect/terminate tests. TerminateProcess/`kill()` completes
        // in milliseconds; the window only absorbs observer scheduling
        // latency under load and returns as soon as the exit is observed.
        1_500
    } else {
        DEBUG_SESSION_TERMINATE_WAIT_MS
    }
}

pub(super) const RECENT_OUTPUT_MAX_LINES: usize = 2048;

/// Capacity of the outbound DAP event queue.
///
/// Mirrors `OUTBOUND_CAPACITY` from `perl-lsp-rs/src/runtime/outbound.rs` and
/// `EVENT_WRITE_BATCH_MAX` in `transport.rs`.  Output events that arrive when
/// the queue is full are dropped with a warn log; lifecycle events and
/// the launched program's own output wait until a slot is available.
pub(crate) const EVENT_QUEUE_CAPACITY: usize = 64;
const MAX_DEBUGGER_IDENTIFIER_LEN: usize = 512;

#[derive(Debug, Clone)]
pub(super) struct RecentOutputLine {
    pub(super) id: u64,
    pub(super) normalized: String,
}

#[derive(Debug)]
pub(super) struct RecentOutputBuffer {
    pub(super) lines: VecDeque<RecentOutputLine>,
    pub(super) next_line_id: u64,
}

impl RecentOutputBuffer {
    pub(super) fn new() -> Self {
        Self { lines: VecDeque::with_capacity(RECENT_OUTPUT_MAX_LINES), next_line_id: 1 }
    }
}

pub(super) fn context_re() -> Option<&'static Regex> {
    CONTEXT_RE
        .get_or_init(|| {
            // Match Perl debugger context lines of the form:
            //   Func::Name(/path/to/file.pl:42):
            //   main::(/path/to/file.pl:42):
            //   main::(C:\Windows\path\file.pl:42):
            //   main::__ANON__[/path/to/file.pl:44](/path/to/file.pl:42):
            //   main::CODE(0x55db9ddf9ac0)(/path/to/file.pl:42):
            //
            // perl5db identifies an anonymous sub by its definition site or
            // its address. Neither is part of the function name or the file,
            // and a breakpoint only matches when the file is read exactly.
            //
            // File paths may contain spaces, parentheses, and `:` (including a
            // Windows drive prefix). A lazy capture expands to the final
            // `:<line>` delimiter required by the end anchor, preserving those
            // characters even when a filename contains an earlier `:digits)`
            // sequence and retaining the legacy optional `)` fallback.
            Regex::new(r"^(?:(?P<func>[A-Za-z_][\w:]*?)(?:::)?(?:\[.+?:\d+\]|\(0x[0-9a-f]+\))?(?:\((?P<file>.+?):(?P<line>\d+)\):?|__ANON__)|main::(?:\()?(?P<file2>.+?)(?:\))?:(?P<line2>\d+):?)(?:\t.*)?$")
        })
        .as_ref()
        .ok()
}

pub(super) fn prompt_re() -> Option<&'static Regex> {
    PROMPT_RE.get_or_init(|| Regex::new(r"^\s*DB<?\d*>?\s*$")).as_ref().ok()
}

/// Match the bare location-suffix line perl5db's `__DIE__`/`__WARN__` handlers
/// print after the message line (` at /path/file.pl line 5.`).
///
/// Stock `perl -d` installs `DB::dbdie`/`DB::dbwarn` handlers that report an
/// uncaught `die` (or a `warn`) as the message line followed by this
/// suffix-only line — including for `die "msg\n"` whose own text carries no
/// suffix. A `print` of identical text never triggers the handler, and a
/// `die` caught by `eval` propagates silently, so this line is the stream
/// signal that the debugger's condition handler actually fired. The reader
/// trims leading whitespace before analysis, so the pattern anchors at `^at`.
pub(super) fn die_suffix_re() -> Option<&'static Regex> {
    DIE_SUFFIX_RE
        .get_or_init(|| Regex::new(r"^at\s+(?P<file>\S+)\s+line\s+(?P<line>\d+)\.?$"))
        .as_ref()
        .ok()
}

pub(super) fn stack_frame_re() -> Option<&'static Regex> {
    STACK_FRAME_RE
        .get_or_init(|| {
            Regex::new(r"^\s*#?\s*(?P<frame>\d+)?\s+(?P<func>[A-Za-z_][\w:]*?)(?:\s+called)?\s+at\s+(?P<file>.+?)\s+line\s+(?P<line>\d+)")
        })
        .as_ref()
        .ok()
}

#[allow(dead_code)] // Reserved for future variable parsing enhancements
pub(super) fn variable_re() -> Option<&'static Regex> {
    VARIABLE_RE
        .get_or_init(|| Regex::new(r"^\s*(?P<name>[\$\@\%][\w:]+)\s*=\s*(?P<value>.*?)$"))
        .as_ref()
        .ok()
}

pub(super) fn error_re() -> Option<&'static Regex> {
    ERROR_RE
        .get_or_init(|| {
            Regex::new(r"^(?:.*?\s+at\s+(?P<file>[^\s]+)\s+line\s+(?P<line>\d+)|Syntax error|Can't locate|Global symbol).*$")
        })
        .as_ref()
        .ok()
}

pub(super) fn exception_re() -> Option<&'static Regex> {
    EXCEPTION_RE
        .get_or_init(|| {
            // Perl `die` often emits two lines:
            //  - message text
            //  - `at /path/file.pl line N.`
            Regex::new(r"(?i)\b(?:died|uncaught exception|panic)\b|^\s*at\s+\S+?\s+line\s+\d+\.?$")
        })
        .as_ref()
        .ok()
}

pub(super) fn warning_re() -> Option<&'static Regex> {
    WARNING_RE
        .get_or_init(|| {
            // Perl `warn`, `Carp::carp`, and `Carp::cluck` emit warning messages.
            // Common patterns:
            //  - "Something went wrong at script.pl line 42."
            //  - "Use of uninitialized value..."
            //  - Explicit warn/carp/cluck output
            Regex::new(
                r"(?i)\b(?:warn(?:ing)?|carp|cluck)\b.*\bat\s+\S+?\s+line\s+\d+|^.+\bat\s+\S+?\s+line\s+\d+\.?\s*$",
            )
        })
        .as_ref()
        .ok()
}

pub(super) fn dangerous_ops_re() -> Option<&'static Regex> {
    DANGEROUS_OPS_RE
        .get_or_init(|| {
            // Dangerous operations that can mutate state, perform I/O, or execute code
            // Categories:
            //   - State mutation: push, pop, shift, unshift, splice, delete, undef, srand
            //   - Process control: system, exec, fork, exit, dump, kill, alarm, sleep, wait, waitpid
            //   - I/O: qx, readpipe, syscall, open, close, print, say, printf, sysread, syswrite, glob, readline, ioctl, fcntl, flock, select, dbmopen, dbmclose
            //   - Filesystem: mkdir, rmdir, unlink, rename, chdir, chmod, chown, chroot, truncate, symlink, link
            //   - Code loading: eval, require, do (file)
            //   - Tie/untie: can execute arbitrary code via FETCH/STORE
            //   - Network: socket, connect, bind, listen, accept, send, recv, shutdown
            //   - IPC: msg*, sem*, shm*
            // Note: s/tr/y regex mutation operators handled separately via regex_mutation_re()
            //
            // `each` is denied: it advances the hash iterator (perlfunc).
            // `keys`/`values` also reset that iterator. That reset is accepted —
            // they return a complete snapshot rather than walking the iterator,
            // and Watch/repl cannot send allowSideEffects. Do not add `keys` or
            // `values` here (#18436 item 2).
            let ops = [
                // State mutation
                "push",
                "pop",
                "shift",
                "unshift",
                "splice",
                "delete",
                "undef",
                "srand",
                "bless",
                "each",
                "reset", // Process control
                "system",
                "exec",
                "fork",
                "exit",
                "dump",
                "kill",
                "alarm",
                "sleep",
                "wait",
                "waitpid",
                "setpgrp",
                "setpriority",
                "umask",
                "lock", // I/O
                "qx",
                "readpipe",
                "syscall",
                "open",
                "close",
                "print",
                "say",
                "printf",
                "sysread",
                "syswrite",
                "glob",
                "readline",
                "eof",
                "ioctl",
                "fcntl",
                "flock",
                "select",
                "dbmopen",
                "dbmclose",
                "binmode",
                "opendir",
                "closedir",
                "readdir",
                "rewinddir",
                "seekdir",
                "telldir",
                "seek",
                "sysseek",
                "formline",
                "write",
                "pipe",
                "socketpair", // Filesystem
                "mkdir",
                "rmdir",
                "unlink",
                "rename",
                "chdir",
                "chmod",
                "chown",
                "chroot",
                "truncate",
                "utime",
                "symlink",
                "link", // Code loading/execution
                "eval",
                "require",
                "do", // Tie mechanism (can execute arbitrary code)
                "tie",
                "untie", // Network
                "socket",
                "connect",
                "bind",
                "listen",
                "accept",
                "send",
                "recv",
                "shutdown",
                "setsockopt",
                // IPC
                "msgget",
                "msgsnd",
                "msgrcv",
                "msgctl",
                "semget",
                "semop",
                "semctl",
                "shmget",
                "shmat",
                "shmdt",
                "shmctl",
            ];
            // Build pattern: \b(op1|op2|...)\b
            let pattern = format!(r"\b(?:{})\b", ops.join("|"));
            Regex::new(&pattern)
        })
        .as_ref()
        .ok()
}

/// Regex to match mutating regex operators (s///, tr///, y///)
/// Matches s, tr, y followed by a delimiter character
pub(super) fn regex_mutation_re() -> Option<&'static Regex> {
    REGEX_MUTATION_RE
        .get_or_init(|| {
            // Match s, tr, y followed by a delimiter character (not alphanumeric/underscore/whitespace)
            // Common delimiters: / # | ! { [ ( ' "
            // Note: We filter out escape sequences like \s manually after matching
            Regex::new(r"\b(?:s|tr|y)[^\w\s]")
        })
        .as_ref()
        .ok()
}

/// Regex to match potential assignment operators (any sequence of operator chars)
pub(super) fn assignment_ops_re() -> Option<&'static Regex> {
    ASSIGNMENT_OPS_RE
        .get_or_init(|| {
            // Match any sequence of operator characters to tokenize operators
            Regex::new(r"([!~^&|+\-*/%=<>]+)")
        })
        .as_ref()
        .ok()
}

/// Regex to match dynamic subroutine dereferencing: &{...}
pub(super) fn deref_re() -> Option<&'static Regex> {
    DEREF_RE.get_or_init(|| Regex::new(r"&[\s]*\{")).as_ref().ok()
}

/// Regex to match glob operations: <*...>
pub(super) fn glob_re() -> Option<&'static Regex> {
    GLOB_RE.get_or_init(|| Regex::new(r"<\*[^>]*>")).as_ref().ok()
}

/// Regex for matching ANSI escape sequences in debugger output.
pub(super) fn ansi_escape_re() -> Option<&'static Regex> {
    ANSI_ESCAPE_RE.get_or_init(|| Regex::new(r"\x1B\[[0-9;]*[A-Za-z]")).as_ref().ok()
}

/// Regex for validating setVariable variable names to avoid debugger command injection.
pub(super) fn set_variable_name_re() -> Option<&'static Regex> {
    SET_VARIABLE_NAME_RE
        .get_or_init(|| {
            Regex::new(r"^[\$\@\%](?:[A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)*|\d+|_)$")
        })
        .as_ref()
        .ok()
}

/// Validate DAP setVariable names (e.g. `$x`, `%ENV`, `$Package::value`) for safe passthrough.
pub(super) fn is_valid_set_variable_name(name: &str) -> bool {
    name.len() <= MAX_DEBUGGER_IDENTIFIER_LEN
        && set_variable_name_re().is_some_and(|re| re.is_match(name))
}

pub(super) fn function_breakpoint_name_re() -> Option<&'static Regex> {
    FUNCTION_BREAKPOINT_NAME_RE
        .get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)*$"))
        .as_ref()
        .ok()
}

pub(super) fn is_valid_function_breakpoint_name(name: &str) -> bool {
    name.len() <= MAX_DEBUGGER_IDENTIFIER_LEN
        && function_breakpoint_name_re().is_some_and(|re| re.is_match(name))
}

pub(super) fn inc_re() -> Option<&'static Regex> {
    INC_RE.get_or_init(|| Regex::new(r"'([^']+)'\s*=>\s*'([^']+)'")).as_ref().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_values_are_admitted_each_remains_denied() {
        use perl_tdd_support::must_some;
        let re = must_some(dangerous_ops_re());

        for expr in ["keys %h", "values %$ref", "scalar keys %h"] {
            assert!(
                !re.is_match(expr),
                "read-only hash snapshot {expr:?} must not match the deny-list"
            );
        }
        assert!(re.is_match("each %h"), "each advances the iterator and must remain denied");
        assert!(
            re.is_match("keys %h; system('true')"),
            "compound expressions must still match remaining dangerous ops"
        );
    }
}
