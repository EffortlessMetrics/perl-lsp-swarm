//! Continue may resume the session after END but before the debugger's own
//! trailing prompt arrives. Line 5 is the only installed source breakpoint.

use super::*;
use crate::protocol::{SetBreakpointsArguments, Source, SourceBreakpoint};
use std::sync::mpsc::Receiver;
use tempfile::NamedTempFile;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Output {
    Newline,
    Value,
    JoinedLocation,
    JoinedLocationSplit,
    ImmediateLocation,
    PreviousLineListing,
    PromptOnlyBootstrap,
    PartialLineBeforeEnd,
    PartialLineBeforeLocation,
    PromptThenPartialLineBeforeLocation,
}

const PROMPT: &str = " [0] DB<0>";
const SCRIPT: &[u8] = b"use strict;\nuse warnings;\nmy $x = 1;\nprint STDERR ($ARGV[0] ? \"\\n\" : \"value\\n\");\n$x++;\nprint \"$x\\n\";\n";

// This wrapper returns each chosen read as one record from the underlying
// Read implementation. The receiver fires after the production loop has
// consumed all supplied bytes and asks for the next read.
fn measured(
    pipe: Box<dyn Read + Send>,
    sizes: Vec<usize>,
) -> (Box<dyn Read + Send>, Receiver<Vec<Vec<u8>>>) {
    let (consumed, observed) = sync_channel(1);
    (
        Box::new(ChunkedPipe {
            pipe,
            sizes: sizes.into_iter(),
            resume_after_context: None,
            delivered: Vec::new(),
            consumed: Some(consumed),
        }),
        observed,
    )
}

fn run(output: Output) -> TestResult {
    let source = NamedTempFile::with_suffix(".pl")?;
    std::fs::write(source.path(), SCRIPT)?;
    let path = source.path().to_str().ok_or("non-UTF8 fixture path")?;
    let (sender, events) = sync_channel(64);
    let mut adapter = DebugAdapter::new();
    adapter.set_event_sender(sender);
    adapter.initialized.store(true, Ordering::Release);
    adapter.operation_broker.open_session();
    let records = adapter.breakpoints.set_breakpoints(&SetBreakpointsArguments {
        source: Source { name: None, path: Some(path.to_owned()) },
        breakpoints: Some(vec![SourceBreakpoint {
            line: 5,
            column: None,
            condition: None,
            hit_condition: None,
            log_message: None,
        }]),
        source_modified: None,
    });
    assert!(matches!(records.as_slice(), [bp] if bp.verified && bp.id == 1));

    let bound = Duration::from_secs(3);
    let deadline = Instant::now() + bound;
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let query = adapter.send_framed_debugger_query(
        &mut Vec::new(),
        &[DebugAdapter::engine_breakpoint_probe_command(path, 5)],
        3000,
    )?;
    let (_, begin, end) = &query;
    let entry_context = format!("main::({path}:3):\n3:\tmy $x = 1;\n");
    let mut prefix = if output == Output::PromptOnlyBootstrap {
        format!("{PROMPT}\n")
    } else {
        format!("{entry_context}{PROMPT}\n")
    };
    if output == Output::PreviousLineListing {
        // A repeat of the line-3 location while stopped re-arms source
        // authority. The bare frame begin leaves that context unconsumed.
        prefix.push_str(&entry_context);
        prefix.push_str(&format!("{begin}\n"));
    } else {
        prefix.push_str(&format!("{PROMPT} {PROMPT} {begin}\n"));
    }
    // A forked debuggee can leave an unfinished line on the shared stream.
    let partial = if output == Output::PartialLineBeforeEnd { "." } else { "" };
    prefix.push_str(&format!("{PROMPT} DAP_BP:31\n{PROMPT} {partial}{end}\n"));
    let location = format!("main::({path}:5):");
    let prelude = match output {
        Output::Newline | Output::PromptOnlyBootstrap | Output::PartialLineBeforeEnd => {
            format!("{PROMPT}\n")
        }
        Output::Value => format!("{PROMPT} value\n"),
        Output::JoinedLocation | Output::JoinedLocationSplit => format!("{PROMPT} "),
        // A child may write between the query's own prompt and the next one, or
        // before the only prompt left on the record.
        Output::PartialLineBeforeLocation => format!(".{PROMPT} "),
        Output::PromptThenPartialLineBeforeLocation => format!("{PROMPT} .{PROMPT} "),
        Output::ImmediateLocation => String::new(),
        Output::PreviousLineListing => format!("{PROMPT} 3==>\tmy $x = 1;\n"),
    };
    let suffix = format!("{prelude}{location}\n5:\t$x++;\n{PROMPT}\n");
    let mut sizes = vec![prefix.len()];
    if output == Output::JoinedLocationSplit {
        sizes.extend([PROMPT.len(), suffix.len() - PROMPT.len()]);
    } else {
        sizes.push(suffix.len());
    }

    // Two commands order the state transition independently of scheduling.
    // Only the actual continue handler can supply c. The fixture sends SHOW
    // after it has observed continued and checked the resumed session state.
    let child = Command::new("sh")
        .args(["-c", "printf '%s' \"$1\" >&2; IFS= read -r cmd && [ \"$cmd\" = c ] && IFS= read -r show && [ \"$show\" = SHOW ] || exit 1; printf '%s' \"$2\" >&2; IFS= read -r inspected || :", "fixture", &prefix, &suffix])
        .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
    *lock_or_recover(&adapter.session, "trailing_fixture") = Some(DebugSession {
        process: child,
        state: DebugState::Running,
        stack_frames: Vec::new(),
        stack_frame_arguments: HashMap::new(),
        variable_cache: VariableCache::default(),
        thread_id: 1,
        debuggee_cwd: PathBuf::from("/tmp"),
        last_resume_mode: ResumeMode::Unknown,
        reader_stop_epoch: 0,
        entry_stop_pending: true,
        initial_stop_pending: false,
        stopped_generation: 0,
        module_generation: RuntimeModuleGenerationClock::new(),
    });

    let prefix_len = prefix.len();
    let (tx, rx) = sync_channel(1);
    adapter.start_output_reader_with(PathBuf::from("/tmp"), None, move |pipe| {
        let (all, all_read) = measured(pipe, sizes);
        let (first, first_read) = measured(all, vec![prefix_len]);
        let _ = tx.send((first_read, all_read));
        first
    });
    let (first_read, all_read) = rx.recv_timeout(remaining())?;
    assert_eq!(first_read.recv_timeout(remaining())?.concat(), prefix.as_bytes());
    assert_eq!(completed_payload(&adapter, &query, remaining())?, ["DAP_BP:31"]);
    let entries: Vec<_> = events
        .try_iter()
        .filter_map(|(event, _)| match event {
            DapMessage::Event { event, body, .. } if event == "stopped" => body,
            _ => None,
        })
        .collect();
    assert!(matches!(entries.as_slice(), [entry] if entry["reason"] == "entry"), "{entries:?}");
    {
        let guard = lock_or_recover(&adapter.session, "trailing_fixture");
        let session = guard.as_ref().ok_or("session lost at entry")?;
        assert_eq!(session.state, DebugState::Stopped);
        assert!(!session.entry_stop_pending);
        let top = session.stack_frames.first().ok_or("missing entry frame")?;
        if output != Output::PromptOnlyBootstrap {
            assert_eq!((top.source.path.as_str(), top.line), (path, 3));
        }
    }
    assert!(adapter.breakpoints.mark_engine_installed(
        1,
        path,
        5,
        adapter.current_session_generation(),
        perl_source_identity::ContentDigest::of_bytes(SCRIPT).to_string()
    ));
    let result = adapter.handle_continue(100, 100, Some(json!({"threadId":1})));
    assert!(matches!(result, DapMessage::Response { success: true, .. }), "{result:?}");
    assert!(
        matches!(events.recv_timeout(remaining())?.0, DapMessage::Event { event, .. } if event == "continued")
    );
    {
        let mut guard = lock_or_recover(&adapter.session, "trailing_fixture");
        let session = guard.as_mut().ok_or("session lost after continue")?;
        assert_eq!(session.state, DebugState::Running);
        assert!(matches!(session.last_resume_mode, ResumeMode::Continue));
        let stdin = session.process.stdin.as_mut().ok_or("missing fixture stdin")?;
        stdin.write_all(b"SHOW\n")?;
        stdin.flush()?;
    }
    let chunks = all_read.recv_timeout(remaining())?;
    assert_eq!(chunks.concat(), [prefix, suffix].concat().as_bytes());
    if output == Output::JoinedLocationSplit {
        assert_eq!(chunks.get(1).map(Vec::as_slice), Some(PROMPT.as_bytes()));
    }

    let mut saw_location = false;
    let mut breakpoints = 0;
    for (message, _) in events.try_iter() {
        if let DapMessage::Event { event, body: Some(body), .. } = message {
            if event == "output"
                && body["output"].as_str().is_some_and(|s| s.trim_end().ends_with(&location))
            {
                saw_location = true;
            }
            if event == "stopped" {
                assert!(saw_location, "{output:?} stopped before line 5: {body}");
                assert_eq!(body["reason"], "breakpoint");
                assert_eq!(body["hitBreakpointIds"], json!([1]));
                breakpoints += 1;
            }
        }
    }
    assert_eq!(breakpoints, 1, "{output:?}");
    {
        let mut guard = lock_or_recover(&adapter.session, "trailing_fixture");
        let session = guard.as_mut().ok_or("fixture ended before line-5 inspection")?;
        assert_eq!(session.state, DebugState::Stopped);
        let top = session.stack_frames.first().ok_or("missing breakpoint frame")?;
        assert_eq!((top.source.path.as_str(), top.line), (path, 5));
        drop(session.process.stdin.take());
    }
    loop {
        if let DapMessage::Event { event, .. } = events.recv_timeout(remaining())?.0 {
            assert_ne!(event, "stopped", "duplicate stop after inspection");
            if event == "terminated" {
                break;
            }
        }
    }
    Ok(())
}

#[test]
fn output_reader_continue_query_prompt_newline() -> TestResult {
    run(Output::Newline)
}
#[test]
fn output_reader_continue_query_prompt_value() -> TestResult {
    run(Output::Value)
}
#[test]
fn output_reader_continue_query_prompt_joined_location() -> TestResult {
    run(Output::JoinedLocation)
}
#[test]
fn output_reader_continue_query_prompt_joined_location_split() -> TestResult {
    run(Output::JoinedLocationSplit)
}
#[test]
fn output_reader_continue_query_prompt_immediate_location() -> TestResult {
    run(Output::ImmediateLocation)
}
#[test]
fn output_reader_continue_query_prompt_old_line_listing() -> TestResult {
    run(Output::PreviousLineListing)
}
#[test]
fn output_reader_continue_query_prompt_preserves_bootstrap() -> TestResult {
    run(Output::PromptOnlyBootstrap)
}
#[test]
fn output_reader_continue_query_partial_line_before_end() -> TestResult {
    run(Output::PartialLineBeforeEnd)
}
#[test]
fn output_reader_continue_query_partial_line_before_location() -> TestResult {
    run(Output::PartialLineBeforeLocation)
}
#[test]
fn output_reader_continue_query_prompt_then_partial_line_before_location() -> TestResult {
    run(Output::PromptThenPartialLineBeforeLocation)
}

/// A live reader over `cat`, so each step controls exactly which debugger
/// records arrive. Line 5 holds the only installed breakpoint.
struct Live {
    adapter: DebugAdapter,
    events: Receiver<super::super::super::sync_utils::DapMessageWithEpoch>,
    source: NamedTempFile,
    deadline: Instant,
    barriers: usize,
}

impl Live {
    fn start(
        mode: ResumeMode,
        entry_stop_pending: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let source = NamedTempFile::with_suffix(".pl")?;
        std::fs::write(source.path(), SCRIPT)?;
        let path = source.path().to_str().ok_or("non-UTF8 fixture path")?.to_owned();
        let (sender, events) = sync_channel(256);
        let mut adapter = DebugAdapter::new();
        adapter.set_event_sender(sender);
        adapter.initialized.store(true, Ordering::Release);
        adapter.operation_broker.open_session();
        let records = adapter.breakpoints.set_breakpoints(&SetBreakpointsArguments {
            source: Source { name: None, path: Some(path.clone()) },
            breakpoints: Some(vec![SourceBreakpoint {
                line: 5,
                column: None,
                condition: None,
                hit_condition: None,
                log_message: None,
            }]),
            source_modified: None,
        });
        assert!(matches!(records.as_slice(), [bp] if bp.verified && bp.id == 1));
        assert!(adapter.breakpoints.mark_engine_installed(
            1,
            &path,
            5,
            adapter.current_session_generation(),
            perl_source_identity::ContentDigest::of_bytes(SCRIPT).to_string()
        ));
        let child = Command::new("sh")
            .args(["-c", "exec cat >&2"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        *lock_or_recover(&adapter.session, "live_fixture") = Some(DebugSession {
            process: child,
            state: DebugState::Running,
            stack_frames: Vec::new(),
            stack_frame_arguments: HashMap::new(),
            variable_cache: VariableCache::default(),
            thread_id: 1,
            debuggee_cwd: PathBuf::from("/tmp"),
            last_resume_mode: mode,
            reader_stop_epoch: 0,
            entry_stop_pending,
            initial_stop_pending: false,
            stopped_generation: 0,
            module_generation: RuntimeModuleGenerationClock::new(),
        });
        adapter.start_output_reader(PathBuf::from("/tmp"));
        let deadline = Instant::now() + Duration::from_secs(5);
        Ok(Self { adapter, events, source, deadline, barriers: 0 })
    }

    fn location(&self) -> String {
        format!("main::({}:5):\t$x++;", self.source.path().display())
    }

    fn write(&self, records: &str) -> TestResult {
        let mut guard = lock_or_recover(&self.adapter.session, "live_fixture");
        let session = guard.as_mut().ok_or("session lost")?;
        let stdin = session.process.stdin.as_mut().ok_or("missing fixture stdin")?;
        stdin.write_all(records.as_bytes())?;
        stdin.flush()?;
        Ok(())
    }

    /// Feed `records`, wait until the reader has passed all of them, and return
    /// the stops they produced.
    fn stops_after(&mut self, records: &str) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
        self.barriers += 1;
        let barrier = format!("reader barrier {}", self.barriers);
        self.write(&format!("{records}{barrier}\n"))?;
        let mut stops = Vec::new();
        loop {
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            let (message, _) = self
                .events
                .recv_timeout(remaining)
                .map_err(|error| format!("{barrier}: {error}; stops so far {stops:?}"))?;
            let DapMessage::Event { event, body, .. } = message else { continue };
            assert_ne!(event, "terminated", "reader ended before {barrier}");
            let body = body.unwrap_or_default();
            if event == "stopped" {
                stops.push(body);
            } else if event == "output"
                && body["output"].as_str().is_some_and(|text| text.trim_end().ends_with(&barrier))
            {
                return Ok(stops);
            }
        }
    }

    fn assert_line_five(&self, arguments: Option<&[String]>) -> TestResult {
        let guard = lock_or_recover(&self.adapter.session, "live_fixture");
        let session = guard.as_ref().ok_or("session lost")?;
        assert_eq!(session.state, DebugState::Stopped);
        let top = session.stack_frames.first().ok_or("missing visible frame")?;
        assert_eq!(Some(top.source.path.as_str()), self.source.path().to_str());
        assert_eq!(top.line, 5);
        assert_eq!(session.stack_frame_arguments.get(&top.id).map(Vec::as_slice), arguments);
        Ok(())
    }
}

fn assert_one_breakpoint_stop(stops: &[Value], context: &str) {
    assert!(
        matches!(stops, [stop] if stop["reason"] == "breakpoint"
            && stop["hitBreakpointIds"] == json!([1])),
        "{context}: {stops:?}"
    );
}

#[test]
fn output_reader_partial_line_before_location_publishes_one_breakpoint_stop() -> TestResult {
    for mode in [ResumeMode::Continue, ResumeMode::RunToBreakpoint] {
        for prefix in [
            ".  DB<3> ",
            "  DB<2> .  DB<3> ",
            "\u{e9}[0] DB<<3>> ",
            ".\u{1b}[4m  DB<3> \u{1b}[24m\u{1b}[1m\u{1b}[0m",
        ] {
            let mut live = Live::start(mode.clone(), false)?;
            let records = format!("{prefix}{}\n  DB<4> \n", live.location());
            let stops = live.stops_after(&records)?;
            assert_one_breakpoint_stop(&stops, prefix);
            live.assert_line_five(None)?;
        }
    }
    Ok(())
}

#[test]
fn output_reader_partial_line_keeps_prompt_shaped_output_ordinary() -> TestResult {
    for prefix in [
        // No prompt, or one that perl5db cannot have rendered.
        ". ",
        ".  DB<> ",
        ".  DB<d> ",
        ".  DB<<3> ",
        ".  DB<3 ",
        ".xDB<3> ",
        // Output after the prompt is not the debugger's location record.
        ".  DB<3> said ",
    ] {
        let mut live = Live::start(ResumeMode::Continue, false)?;
        let records = format!("{prefix}{}\n", live.location());
        assert_eq!(live.stops_after(&records)?, Vec::<Value>::new(), "{prefix}");
        let guard = lock_or_recover(&live.adapter.session, "live_fixture");
        let session = guard.as_ref().ok_or("session lost")?;
        assert_eq!(session.state, DebugState::Running, "{prefix}");
        assert!(session.stack_frames.is_empty(), "{prefix}");
    }
    Ok(())
}

#[test]
fn output_reader_partial_line_cannot_authorize_a_pending_entry() -> TestResult {
    let mut live = Live::start(ResumeMode::Unknown, true)?;
    let records = format!(".  DB<1> {}\n", live.location());
    assert_eq!(live.stops_after(&records)?, Vec::<Value>::new());
    let guard = lock_or_recover(&live.adapter.session, "live_fixture");
    let session = guard.as_ref().ok_or("session lost")?;
    assert!(session.entry_stop_pending);
    assert!(session.stack_frames.is_empty());
    Ok(())
}

#[test]
fn output_reader_partial_line_location_counts_only_while_running() -> TestResult {
    let mut live = Live::start(ResumeMode::Continue, false)?;
    let first_stop = format!("  DB<1> {}\n", live.location());
    assert_one_breakpoint_stop(&live.stops_after(&first_stop)?, "first stop");
    live.assert_line_five(None)?;
    // The stop reset the resume mode, which would reject the record by itself.
    // Restore a resumed mode so only the Stopped state can reject it.
    {
        let mut guard = lock_or_recover(&live.adapter.session, "live_fixture");
        guard.as_mut().ok_or("session lost")?.last_resume_mode = ResumeMode::Continue;
    }
    let stops = live.stops_after(".  DB<2> main::(/tmp/unrelated.pl:999):\n")?;
    assert_eq!(stops, Vec::<Value>::new());
    live.assert_line_five(None)
}

#[test]
fn output_reader_partial_line_before_begin_preserves_the_visible_frame() -> TestResult {
    const FORGED: &str = "main::(/tmp/unrelated.pl:999):";
    let budget = Duration::from_secs(3);
    let mut live = Live::start(ResumeMode::Continue, false)?;
    let first_stop = format!("  DB<1> {}\n", live.location());
    assert_one_breakpoint_stop(&live.stops_after(&first_stop)?, "first stop");
    let arguments = vec!["sentinel_arg".to_owned()];
    {
        let mut guard = lock_or_recover(&live.adapter.session, "live_fixture");
        let session = guard.as_mut().ok_or("session lost")?;
        let id = session.stack_frames.first().ok_or("missing stop frame")?.id;
        session.stack_frame_arguments.insert(id, arguments.clone());
    }

    // The second response is the ordinary shape that must keep working after a
    // recovered one; the third adds the prompt of the command before it.
    for prefix in [".  DB<2> ", "  DB<5> ", "  DB<8> .  DB<9> "] {
        let query = live.adapter.send_framed_debugger_query(
            &mut Vec::new(),
            &[format!("p '{FORGED}'")],
            3000,
        )?;
        let (_, begin, end) = &query;
        let stops = live.stops_after(&format!(
            "{prefix}{begin}\n  DB<3> {FORGED}\n  DB<4> {end}\n  DB<5> \n"
        ))?;
        assert_eq!(stops, Vec::<Value>::new(), "{prefix}");
        assert_eq!(completed_payload(&live.adapter, &query, budget)?, [FORGED], "{prefix}");
        live.assert_line_five(Some(&arguments))?;
    }

    // The frame closed at its own END, so the next real location still stops.
    let continued = live.adapter.handle_continue(1, 1, Some(json!({"threadId": 1})));
    assert!(matches!(continued, DapMessage::Response { success: true, .. }), "{continued:?}");
    let next_stop = format!(".  DB<6> {}\n  DB<7> \n", live.location());
    assert_one_breakpoint_stop(&live.stops_after(&next_stop)?, "stop after queries");
    live.assert_line_five(None)
}

#[test]
fn output_reader_partial_line_before_begin_spends_the_location_prompt() -> TestResult {
    let mut live = Live::start(ResumeMode::Continue, false)?;
    let query = live.adapter.send_framed_debugger_query(&mut Vec::new(), &["p 1".into()], 3000)?;
    let (_, begin, end) = &query;
    let location = live.location();
    let stops = live.stops_after(&format!(
        "{location}\n.  DB<2> {begin}\n  DB<3> 1\n  DB<4> {end}\n  DB<5> \n"
    ))?;
    assert_one_breakpoint_stop(&stops, "stop before the query");
    let continued = live.adapter.handle_continue(1, 1, Some(json!({"threadId": 1})));
    assert!(matches!(continued, DapMessage::Response { success: true, .. }), "{continued:?}");
    // The program now writes prompt-shaped text in two parts. While a prompt was
    // still expected, the first part alone would read as a new stop.
    live.write("  DB<9>")?;
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(live.stops_after(" program text\n")?, Vec::<Value>::new());
    Ok(())
}

#[test]
fn output_reader_partial_line_opens_only_the_exact_registered_marker() -> TestResult {
    let mut live = Live::start(ResumeMode::Continue, false)?;
    let query = live.adapter.send_framed_debugger_query(&mut Vec::new(), &["p 1".into()], 3000)?;
    let begin = &query.1;
    // Opening on any of these would drain the stop that follows them.
    let records = format!(
        ".  DB<1> {begin}0\n.  DB<1> response: {begin}\n.  DB<1> {begin} suffix\n.  DB<1 {begin}\n.  DB<1> {}\n",
        live.location()
    );
    assert_one_breakpoint_stop(&live.stops_after(&records)?, "undrained stop");
    live.assert_line_five(None)
}
