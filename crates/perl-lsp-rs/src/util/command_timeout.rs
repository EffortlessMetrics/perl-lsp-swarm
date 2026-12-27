//! Timeout-safe command execution wrapper.
//!
//! Provides a helper to run `std::process::Command` with a wall-clock
//! timeout enforced by polling child process state. When the timeout
//! expires, the child process is terminated.

use std::io::Read;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// How long an exited command may take to hand over the output it already wrote.
const COLLECT_ALLOWANCE: Duration = Duration::from_secs(1);

/// Largest output kept from each of stdout and stderr.
const MAX_STREAM_BYTES: usize = 16 * 1024 * 1024;

/// Why a command gave no output.
#[derive(Debug)]
pub(crate) enum CommandFailure {
    /// The command never ran, so running another one instead is safe.
    NotStarted(String),
    /// The command ran but was stopped or lost. Running it again would repeat its effects.
    Interrupted(String),
}

impl CommandFailure {
    fn into_message(self) -> String {
        match self {
            Self::NotStarted(message) | Self::Interrupted(message) => message,
        }
    }
}

/// Execute `cmd` with a wall-clock `timeout_secs` limit.
///
/// Returns `Ok(Output)` if the command finishes within the timeout, or
/// `Err(String)` with a human-readable message if it times out or fails
/// to spawn. A `timeout_secs` value of `0` disables timeout enforcement.
///
/// Output is read while the command runs, because a command that fills a pipe
/// nobody reads never exits (#19869). More than 16 MiB on one stream stops the
/// command with an error rather than returning part of its output as complete.
///
/// The child's stdin is the null device. Server-spawned children must never
/// inherit this process's stdin: it is the LSP JSON-RPC transport, so an
/// inheriting child would read protocol bytes, and on Windows a console child
/// holding that inherited pipe handle blocks inside process initialization and
/// never executes — every `perl.runFile`-family command then burned its full
/// 30-second timeout and returned no output (#17305).
pub fn run_command_with_timeout(cmd: Command, timeout_secs: u64) -> Result<Output, String> {
    run_command(cmd, timeout_secs, MAX_STREAM_BYTES).map_err(CommandFailure::into_message)
}

/// As [`run_command_with_timeout`], keeping apart commands that never started.
pub(crate) fn run_command_once(cmd: Command, timeout_secs: u64) -> Result<Output, CommandFailure> {
    run_command(cmd, timeout_secs, MAX_STREAM_BYTES)
}

fn run_command(
    mut cmd: Command,
    timeout_secs: u64,
    max_stream_bytes: usize,
) -> Result<Output, CommandFailure> {
    let timeout = (timeout_secs > 0).then(|| Duration::from_secs(timeout_secs));
    let start = Instant::now();
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|error| CommandFailure::NotStarted(format!("command failed to start: {error}")))?;

    collect_output(&mut child, start, timeout, max_stream_bytes).map_err(|message| {
        let _ = child.kill();
        let _ = child.wait();
        CommandFailure::Interrupted(message)
    })
}

#[derive(Clone, Copy)]
enum Stream {
    Stdout,
    Stderr,
}

type StreamResult = (Stream, Result<Vec<u8>, String>);

fn collect_output(
    child: &mut Child,
    start: Instant,
    timeout: Option<Duration>,
    max_stream_bytes: usize,
) -> Result<Output, String> {
    let (sender, receiver) = mpsc::channel();
    let mut stdout = None;
    let mut stderr = None;
    match child.stdout.take() {
        Some(pipe) => read_in_background(Stream::Stdout, pipe, max_stream_bytes, sender.clone())?,
        None => stdout = Some(Vec::new()),
    }
    match child.stderr.take() {
        Some(pipe) => read_in_background(Stream::Stderr, pipe, max_stream_bytes, sender)?,
        None => stderr = Some(Vec::new()),
    }

    let mut exited: Option<(ExitStatus, Instant)> = None;
    loop {
        // Check completion before the deadline so a process that finishes
        // exactly at the deadline boundary is never reported as timed out.
        if exited.is_none() {
            exited = child
                .try_wait()
                .map_err(|error| format!("failed waiting for command: {error}"))?
                .map(|status| (status, Instant::now()));
        }
        if let Some((status, _)) = exited
            && let (Some(out), Some(err)) = (&mut stdout, &mut stderr)
        {
            return Ok(Output { status, stdout: std::mem::take(out), stderr: std::mem::take(err) });
        }

        // A process that the command left behind can hold the pipes open.
        let collecting = exited.is_some_and(|(_, at)| at.elapsed() < COLLECT_ALLOWANCE);
        if let Some(timeout) = timeout
            && start.elapsed() >= timeout
            && !collecting
        {
            return Err(format!("command timed out after {} seconds", timeout.as_secs()));
        }

        match receiver.recv_timeout(POLL_INTERVAL) {
            Ok((Stream::Stdout, bytes)) => stdout = Some(bytes?),
            Ok((Stream::Stderr, bytes)) => stderr = Some(bytes?),
            Err(RecvTimeoutError::Timeout) => {}
            // Both streams have ended and only the exit is still to come.
            Err(RecvTimeoutError::Disconnected) => thread::sleep(POLL_INTERVAL),
        }
    }
}

/// Read `pipe` to its end on its own thread, which reports once.
fn read_in_background(
    stream: Stream,
    pipe: impl Read + Send + 'static,
    max_bytes: usize,
    sender: Sender<StreamResult>,
) -> Result<(), String> {
    thread::Builder::new()
        .name("command-output".to_string())
        .spawn(move || {
            let mut bytes = Vec::new();
            let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX).saturating_add(1);
            let result = match pipe.take(limit).read_to_end(&mut bytes) {
                Ok(_) if bytes.len() > max_bytes => {
                    Err(format!("command output exceeded {max_bytes} bytes"))
                }
                Ok(_) => Ok(bytes),
                Err(error) => Err(format!("failed collecting command output: {error}")),
            };
            // The receiver is gone when the command was already given up on.
            let _ = sender.send((stream, result));
        })
        .map(|_| ())
        .map_err(|error| format!("failed collecting command output: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn slow_command() -> Command {
        #[cfg(windows)]
        {
            let mut cmd = Command::new("powershell");
            cmd.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 10"]);
            cmd
        }

        #[cfg(not(windows))]
        {
            let mut cmd = Command::new("sleep");
            cmd.arg("10");
            cmd
        }
    }

    #[cfg(windows)]
    mod windows;
    #[cfg(windows)]
    use windows::{fast_command, stderr_command};

    #[cfg(not(windows))]
    fn fast_command() -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "printf hello"]);
        cmd
    }

    fn guaranteed_nonzero_exit_command() -> Command {
        #[cfg(windows)]
        {
            let mut cmd = Command::new("cmd");
            cmd.args(["/C", "exit", "7"]);
            cmd
        }

        #[cfg(not(windows))]
        {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "exit 7"]);
            cmd
        }
    }

    fn nonexistent_command() -> Command {
        Command::new("__perl_lsp_nonexistent_command__")
    }

    #[test]
    fn unit_timeout_fires_for_slow_command() {
        let start = Instant::now();
        let result = run_command_with_timeout(slow_command(), 1);
        let elapsed = start.elapsed();

        assert!(result.is_err(), "expected timeout error");
        // Should take approximately 1s, allow up to 4s for slow CI
        assert!(elapsed.as_secs() < 4, "timeout took too long: {}ms", elapsed.as_millis());
    }

    #[test]
    fn unit_fast_command_succeeds() {
        let result = run_command_with_timeout(fast_command(), 10);

        assert!(result.is_ok(), "expected success, got: {:?}", result.err());
        if let Ok(output) = result {
            assert!(output.status.success());
            assert_eq!(output.stdout, b"hello");
            assert!(output.stderr.is_empty());
        }
    }

    #[cfg(not(windows))]
    fn stderr_command() -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "printf diagnostic >&2"]);
        cmd
    }

    #[test]
    fn unit_command_captures_stderr_without_losing_successful_completion() {
        let result = run_command_with_timeout(stderr_command(), 10);

        assert!(result.is_ok(), "expected command output, got: {:?}", result.err());
        if let Ok(output) = result {
            assert!(output.status.success());
            assert!(output.stdout.is_empty());
            assert_eq!(output.stderr, b"diagnostic");
        }
    }

    /// #19869: a pipe holds about 64 KB, so unread output used to block the command.
    #[cfg(not(windows))]
    fn noisy_command() -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "head -c 300000 /dev/zero; head -c 200000 /dev/zero >&2"]);
        cmd
    }

    #[cfg(not(windows))]
    #[test]
    fn unit_output_larger_than_a_pipe_is_collected() -> Result<(), Box<dyn std::error::Error>> {
        let output = run_command_with_timeout(noisy_command(), 10)?;

        assert!(output.status.success());
        assert_eq!((output.stdout.len(), output.stderr.len()), (300_000, 200_000));
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn unit_output_over_the_limit_is_an_error_not_a_short_result() {
        assert!(run_command(noisy_command(), 10, 300_000).is_ok());

        let result = run_command(noisy_command(), 10, 299_999);
        assert!(
            matches!(&result, Err(CommandFailure::Interrupted(message)) if message.contains("exceeded")),
            "{result:?}"
        );
    }

    /// The command exits at once, but a process it started keeps its stdout.
    #[cfg(not(windows))]
    #[test]
    fn unit_deadline_holds_when_a_left_behind_process_keeps_the_pipe() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 8 & exit 0"]);
        let start = Instant::now();

        assert!(run_command_with_timeout(cmd, 1).is_err());
        assert!(start.elapsed() < Duration::from_secs(6), "{:?}", start.elapsed());
    }

    #[test]
    fn unit_zero_timeout_disables_deadline() {
        let result = run_command_with_timeout(fast_command(), 0);

        assert!(result.is_ok(), "expected zero-timeout command to run to completion");
    }

    #[test]
    fn unit_nonzero_exit_is_returned_as_output() {
        let result = run_command_with_timeout(guaranteed_nonzero_exit_command(), 10);

        assert!(result.is_ok(), "process should run and exit");
        if let Ok(output) = result {
            assert_eq!(output.status.code(), Some(7));
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
            assert!(output.stderr.is_empty());
        }
    }

    #[test]
    fn unit_spawn_failure_surfaces_start_error() {
        let result = run_command_with_timeout(nonexistent_command(), 10);

        assert!(result.is_err(), "expected spawn error for nonexistent command");
        if let Err(message) = result {
            assert!(message.contains("command failed to start"));
        }
    }

    /// #17305: the child must read EOF even when given an open input pipe.
    #[test]
    fn unit_child_stdin_reaches_eof_instead_of_inheriting_the_transport()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{Read, Write};

        const CHILD: &str = "PERL_LSP_COMMAND_TIMEOUT_EOF_CHILD";
        const MARKER: &[u8] = b"stdin-eof";
        if std::env::var_os(CHILD).is_some() {
            // A successful zero-byte read into a nonempty buffer proves EOF.
            // A read error or any input must not produce the success marker.
            assert_eq!(std::io::stdin().read(&mut [0; 1])?, 0);
            // libtest writes its own progress to stdout.
            std::io::stderr().write_all(MARKER)?;
            return Ok(());
        }

        let (_, module) = module_path!().split_once("::").ok_or("missing test module")?;
        let name =
            format!("{module}::unit_child_stdin_reaches_eof_instead_of_inheriting_the_transport");
        let (reader, writer) = std::io::pipe()?;
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.args(["--exact", &name, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .stdin(reader);

        // Keep the writer alive so removing the null-stdin override blocks
        // on the read, even if cargo itself has closed stdin (#17317).
        let start = Instant::now();
        let result = run_command_with_timeout(cmd, 10);
        drop(writer);
        let output = result.map_err(|err| format!("child must observe EOF on stdin: {err}"))?;
        assert!(output.status.success(), "EOF child failed: {output:?}");
        assert_eq!(output.stderr, MARKER);
        assert!(
            start.elapsed() < Duration::from_secs(9),
            "stdin reader must not approach the timeout: {:?}",
            start.elapsed()
        );
        Ok(())
    }
}
