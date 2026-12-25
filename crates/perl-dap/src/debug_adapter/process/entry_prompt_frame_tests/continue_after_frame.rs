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
