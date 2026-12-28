//! Call stacks (#19877) and Pause (#19878) against a real `perl -d` session.

#![expect(
    clippy::print_stderr,
    reason = "Integration-test diagnostic and skip output; tracing is not the harness logger."
)]
use perl_dap::debug_adapter::DapMessageWithEpoch;
use perl_dap::{DapMessage, DebugAdapter};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;
use tempfile::{TempDir, tempdir};

mod common;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn timeout() -> Duration {
    if std::env::var_os("LLVM_PROFILE_FILE").is_some()
        || std::env::var_os("CARGO_LLVM_COV").is_some()
    {
        Duration::from_mins(1)
    } else {
        Duration::from_secs(15)
    }
}

struct Session {
    adapter: DebugAdapter,
    events: Receiver<DapMessageWithEpoch>,
    thread_id: i64,
    main: PathBuf,
    workspace: TempDir,
}

impl Session {
    /// Launch `main.pl` with one optional breakpoint and run it. `None` when
    /// the host has no usable debugger.
    fn launch(source: &str, breakpoint: Option<i64>) -> TestResult<Option<Self>> {
        if common::debuggee_perl_or_typed_skip("dap_call_stack_and_pause_e2e").is_none() {
            eprintln!("Skipping call-stack and pause e2e - perl is not available");
            return Ok(None);
        }
        let perl = common::resolve_launch_perl_path()?
            .ok_or("the availability gate resolved no launch interpreter")?;
        let workspace = tempdir()?;
        let main = workspace.path().join("main.pl");
        std::fs::write(&main, source)?;
        std::fs::write(
            workspace.path().join("Helper.pm"),
            "package Helper;\nsub call {\n    my ($code) = @_;\n    $code->(1);\n}\n1;\n",
        )?;

        let mut adapter = DebugAdapter::new();
        let (sender, events) = sync_channel(4096);
        adapter.set_event_sender(sender);
        common::install_unbounded_test_authority(&adapter);
        let mut session = Self { adapter, events, thread_id: 0, main, workspace };
        session.request("initialize", None)?;
        session.request(
            "launch",
            Some(json!({
                "program": session.main,
                "args": [],
                "stopOnEntry": false,
                "perlPath": perl.to_string_lossy(),
            })),
        )?;
        if let Some(line) = breakpoint {
            let body = session.request(
                "setBreakpoints",
                Some(json!({
                    "source": { "path": session.main },
                    "breakpoints": [{ "line": line }]
                })),
            )?;
            assert_eq!(body["breakpoints"][0]["verified"], true, "{body}");
        }
        session.request("configurationDone", None)?;
        session.thread_id = session.request("threads", None)?["threads"][0]["id"]
            .as_i64()
            .ok_or("no live thread was reported")?;
        Ok(Some(session))
    }

    fn request(&mut self, command: &str, arguments: Option<Value>) -> TestResult<Value> {
        match self.adapter.handle_request(1, command, arguments) {
            DapMessage::Response { success: true, body, .. } => Ok(body.unwrap_or_default()),
            other => Err(format!("`{command}` failed: {other:?}").into()),
        }
    }

    fn control(&mut self, command: &str) -> TestResult {
        let arguments = json!({ "threadId": self.thread_id });
        self.request(command, Some(arguments)).map(|_| ())
    }

    /// Wait until the running program has printed `text`.
    #[cfg(unix)]
    fn wait_for_output(&self, text: &str) -> TestResult {
        let deadline = Instant::now() + timeout();
        while Instant::now() < deadline {
            if let DapMessage::Event { body: Some(body), .. } =
                common::wait_for_event(&self.events, "output", timeout())?
                && body["output"].as_str().is_some_and(|output| output.contains(text))
            {
                return Ok(());
            }
        }
        Err(format!("the program never printed {text:?}").into())
    }

    fn stop_reason(&self) -> TestResult<String> {
        match common::wait_for_event(&self.events, "stopped", timeout())? {
            DapMessage::Event { body: Some(body), .. } => {
                Ok(body["reason"].as_str().unwrap_or_default().to_string())
            }
            other => Err(format!("stopped event had no body: {other:?}").into()),
        }
    }

    /// The call stack as `(sub, file name, line)`, innermost first.
    fn stack(&mut self) -> TestResult<Vec<(String, String, i64)>> {
        let arguments = json!({ "threadId": self.thread_id });
        let body = self.request("stackTrace", Some(arguments))?;
        let frames = body["stackFrames"].as_array().ok_or("no stackFrames")?;
        assert_eq!(body["totalFrames"], frames.len(), "{body}");
        frames
            .iter()
            .map(|frame| {
                let path = Path::new(frame["source"]["path"].as_str().ok_or("no path")?);
                Ok((
                    frame["name"].as_str().ok_or("no name")?.to_string(),
                    path.file_name().ok_or("no file")?.to_string_lossy().into_owned(),
                    frame["line"].as_i64().ok_or("no line")?,
                ))
            })
            .collect()
    }

    fn finish(mut self) -> TestResult {
        self.request("disconnect", Some(json!({})))?;
        self.workspace.close()?;
        Ok(())
    }
}

fn stack_of(frames: &[(&str, &str, i64)]) -> Vec<(String, String, i64)> {
    frames.iter().map(|(name, file, line)| (name.to_string(), file.to_string(), *line)).collect()
}

#[test]
fn call_stack_shows_every_caller_at_its_own_line() -> TestResult {
    let source = "\
sub inner {
    my $x = shift;
    return $x;
}
sub middle {
    my $y = 2;
    inner(\"two\\nlines\", 'z' x 900);
}
middle();
my $r = eval {
    inner(3);
};
eval \"inner(4);\\n1\" or die;
$r = 1;
";
    let Some(mut session) = Session::launch(source, Some(3))? else { return Ok(()) };
    for callers in [
        &[("main::inner", "main.pl", 3), ("main::middle", "main.pl", 7), ("main", "main.pl", 9)][..],
        &[("main::inner", "main.pl", 3), ("main", "main.pl", 11)],
        &[("main::inner", "main.pl", 3), ("main", "main.pl", 13)],
    ] {
        assert_eq!(session.stop_reason()?, "breakpoint");
        assert_eq!(session.stack()?, stack_of(callers));
        session.control("continue")?;
    }
    session.finish()
}

#[test]
fn call_stack_outside_any_sub_is_the_main_program() -> TestResult {
    let Some(mut session) = Session::launch("my $x = 1;\n$x++;\n$x++;\n", Some(2))? else {
        return Ok(());
    };
    assert_eq!(session.stop_reason()?, "breakpoint");
    assert_eq!(session.stack()?, stack_of(&[("main", "main.pl", 2)]));
    session.finish()
}

/// The breakpoint is inside an anonymous sub that another file calls.
#[test]
fn breakpoint_in_an_anonymous_sub_stops_and_shows_callers_in_other_files() -> TestResult {
    let source = "\
use FindBin;
use lib $FindBin::Bin;
use Helper;
my $code = sub {
    my $x = shift;
    return $x;
};
Helper::call($code);
$code = 1;
";
    let Some(mut session) = Session::launch(source, Some(6))? else { return Ok(()) };
    assert_eq!(session.stop_reason()?, "breakpoint");
    assert_eq!(
        session.stack()?,
        stack_of(&[
            ("main::__ANON__", "main.pl", 6),
            ("Helper::call", "Helper.pm", 4),
            ("main", "main.pl", 8),
        ])
    );
    session.finish()
}

/// The loop warns on every pass. A warning names a file and line, but it is
/// not a stop, so it must not be reported as one.
#[cfg(unix)]
#[test]
fn pause_reports_one_stop_and_the_program_can_continue() -> TestResult {
    let source = "\
my $tick = sub {
    my $n = shift;
    warn 'tick';
    select undef, undef, undef, 0.01;
    return $n + 1;
};
my $n = 0;
while (1) {
    $n = $tick->($n);
}
";
    let Some(mut session) = Session::launch(source, None)? else { return Ok(()) };
    for _ in 0..2 {
        session.wait_for_output("tick at ")?;
        session.wait_for_output("tick at ")?;
        session.control("pause")?;
        assert_eq!(session.stop_reason()?, "pause");
        let stack = session.stack()?;
        let (name, file, line) = stack.last().ok_or("the paused stack was empty")?;
        assert_eq!((name.as_str(), file.as_str()), ("main", "main.pl"));
        assert!((8..=9).contains(line), "{stack:?}");
        let second = common::wait_for_event(&session.events, "stopped", Duration::from_millis(300));
        assert!(second.is_err(), "one pause must report one stop: {second:?}");
        session.control("continue")?;
    }
    session.finish()
}

/// The breakpoint is on the line that warns, so the warning names exactly the
/// breakpoint's file and line. Only the two real arrivals there are stops.
#[test]
fn a_warning_from_a_breakpoint_line_is_not_a_second_hit() -> TestResult {
    let source = "for my $n (1..2) {\n    warn 'tick';\n}\n";
    let Some(mut session) = Session::launch(source, Some(2))? else { return Ok(()) };
    for _ in 0..2 {
        assert_eq!(session.stop_reason()?, "breakpoint");
        assert_eq!(session.stack()?, stack_of(&[("main", "main.pl", 2)]));
        session.control("continue")?;
    }
    // The reader reports events in output order, so the last warning has been
    // handled once the end of the program is reported.
    let mut warned = false;
    loop {
        let (message, _) = session.events.recv_timeout(timeout())?;
        let DapMessage::Event { event, body, .. } = message else { continue };
        match event.as_str() {
            "output" => {
                warned |= body
                    .as_ref()
                    .and_then(|body| body["output"].as_str())
                    .is_some_and(|output| output.contains("tick at "));
            }
            "stopped" => return Err(format!("the warning was reported as a stop: {body:?}").into()),
            "terminated" => break,
            _ => {}
        }
    }
    assert!(warned, "the last pass never warned");
    session.finish()
}

/// perl5db drops an interrupt that arrives before it has read the resume
/// command. A successful Pause must still stop the program, both at startup and
/// right after Continue.
#[cfg(unix)]
#[test]
fn pause_right_after_a_resume_is_not_lost() -> TestResult {
    let source = "my $n = 0;\nwhile (1) {\n    $n++;\n    select undef, undef, undef, 0.002;\n}\n";
    for _ in 0..10 {
        let Some(mut session) = Session::launch(source, None)? else { return Ok(()) };
        let deadline = Instant::now() + timeout();
        while let Err(refused) = session.control("pause") {
            assert!(refused.to_string().contains("still starting"), "{refused}");
            assert!(Instant::now() < deadline, "Pause was refused for too long");
        }
        assert_eq!(session.stop_reason()?, "pause");
        for _ in 0..5 {
            // Editors read the stack at every stop. It also waits for the
            // prompt of this stop, which could otherwise arrive after Continue
            // and be reported as a step (a separate defect, #19893).
            assert!(!session.stack()?.is_empty());
            session.control("continue")?;
            session.control("pause")?;
            assert_eq!(session.stop_reason()?, "pause");
        }
        session.finish()?;
    }
    Ok(())
}

/// The usual reason to pause: a breakpoint is set, but the program loops
/// somewhere else. The breakpoint query hides perl5db's startup stop from the
/// client, which must not make Pause wait for that stop forever.
#[cfg(unix)]
#[test]
fn pause_works_while_a_breakpoint_has_not_been_hit() -> TestResult {
    let source = "\
my $n = 0;
my $done = 0;
while (!$done) {
    $n++;
    select undef, undef, undef, 0.01;
}
$n = 1;
";
    for _ in 0..5 {
        let Some(mut session) = Session::launch(source, Some(7))? else { return Ok(()) };
        let deadline = Instant::now() + timeout();
        while let Err(refused) = session.control("pause") {
            assert!(refused.to_string().contains("still starting"), "{refused}");
            assert!(Instant::now() < deadline, "Pause was refused for too long: {refused}");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(session.stop_reason()?, "pause");
        let stack = session.stack()?;
        assert!(
            matches!(stack.as_slice(), [(name, file, 1..=5)] if name == "main" && file == "main.pl"),
            "{stack:?}"
        );
        session.finish()?;
    }
    Ok(())
}

/// The program prints progress dots to STDERR, so perl5db's location follows
/// them on the same line. The pause must be reported there too, and at the
/// line the program is on.
#[cfg(unix)]
#[test]
fn pause_is_reported_after_unfinished_stderr_output() -> TestResult {
    let source = "\
my $n = 0;
while (1) {
    select(undef, undef, undef, 0.01), print STDERR '.';
    $n++;
}
";
    let Some(mut session) = Session::launch(source, None)? else { return Ok(()) };
    let deadline = Instant::now() + timeout();
    while let Err(refused) = session.control("pause") {
        assert!(refused.to_string().contains("still starting"), "{refused}");
        assert!(Instant::now() < deadline, "Pause was refused for too long: {refused}");
    }
    for _ in 0..4 {
        assert_eq!(session.stop_reason()?, "pause");
        let stack = session.stack()?;
        assert!(
            matches!(stack.as_slice(), [(name, file, 1..=4)] if name == "main" && file == "main.pl"),
            "{stack:?}"
        );
        session.control("continue")?;
        // Long enough for a line of dots, and past the one-second window in
        // which the interrupt would be repeated.
        std::thread::sleep(Duration::from_millis(1100));
        session.control("pause")?;
    }
    assert_eq!(session.stop_reason()?, "pause");
    session.finish()
}
