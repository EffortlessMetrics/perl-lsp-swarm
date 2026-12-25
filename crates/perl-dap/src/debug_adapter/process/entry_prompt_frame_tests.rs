//! Replay each breakpoint command sequence with a controlled first pipe read
//! at its native prompt. The child holds its actual stderr pipe open until
//! the test has inspected the operation, events, and frame.

use super::super::operation_broker::{BrokerOperation, BrokerTerminal};
use super::*;
use std::io;
use std::process::Command;
use std::sync::mpsc::{SyncSender, sync_channel};

struct ChunkedPipe {
    pipe: Box<dyn Read + Send>,
    sizes: std::vec::IntoIter<usize>,
    resume_after_context: Option<Arc<Mutex<Option<DebugSession>>>>,
    delivered: Vec<Vec<u8>>,
    consumed: Option<SyncSender<Vec<Vec<u8>>>>,
}

impl Read for ChunkedPipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // In the non-entry control the suspended session resumes exactly
        // between the native context and the command prompts.
        if self.delivered.len() == 1
            && let Some(session) = self.resume_after_context.take()
        {
            let mut session = lock_or_recover(&session, "entry_fixture.resume");
            session.as_mut().ok_or_else(|| io::Error::other("missing session"))?.state =
                DebugState::Running;
        }
        if let Some(size) = self.sizes.next() {
            let chunk =
                buf.get_mut(..size).ok_or_else(|| io::Error::other("fixture read too small"))?;
            self.pipe.read_exact(chunk)?;
            self.delivered.push(chunk.to_vec());
            return Ok(size);
        }
        // fill_buf has exhausted all fixture bytes. The final record ended with
        // a newline, so its reader arm and any event send have already completed.
        if let Some(consumed) = self.consumed.take() {
            consumed
                .send(std::mem::take(&mut self.delivered))
                .map_err(|_| io::Error::other("fixture receiver closed"))?;
        }
        self.pipe.read(buf)
    }
}

const SOURCE: &str = "/tmp/entry_stop_18491.pl";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scenario {
    Stored,
    OneBreakpoint,
    TwoBreakpoints,
    InterveningText,
    UnregisteredMarker,
    OrdinaryOutput,
    InsideFrame,
    AlreadyResumed,
    NoNativeContext,
    AfterFrameNested,
    AfterFrameThreaded,
    ContextlessPromptRun,
    NativeContextAcrossFrame,
}

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Probe = (BrokerOperation, String, String);

fn submit_probe(adapter: &DebugAdapter, line: i64, bound: Duration) -> Result<Probe, String> {
    let cmd = DebugAdapter::engine_breakpoint_probe_command(SOURCE, line);
    adapter.send_framed_debugger_query(
        &mut Vec::new(),
        &[cmd],
        bound.as_millis().try_into().map_err(|_| "invalid fixture budget")?,
    )
}

fn completed_payload(
    adapter: &DebugAdapter,
    probe: &Probe,
    remaining: Duration,
) -> Result<Vec<String>, String> {
    let (operation, begin, end) = probe;
    let mut operation = operation.clone();
    operation.timeout = operation.timeout.min(remaining);
    let ack = adapter.await_framed_debugger_output_for_operation(&operation, begin, end);
    match ack {
        BrokerTerminal::Completed(lines) => Ok(lines),
        other => Err(format!("{end}: {other:?}")),
    }
}

fn replay(scenario: Scenario, first_read: Option<usize>) -> TestResult {
    let (sender, events) = sync_channel(64);
    let mut adapter = DebugAdapter::new();
    adapter.set_event_sender(sender);
    adapter.initialized.store(true, Ordering::Release);
    adapter.operation_broker.open_session();

    let bound = Duration::from_secs(3);
    let deadline = Instant::now() + bound;
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let contextless = matches!(
        scenario,
        Scenario::NoNativeContext
            | Scenario::AfterFrameNested
            | Scenario::AfterFrameThreaded
            | Scenario::ContextlessPromptRun
    );
    let mut context = if contextless {
        String::from("ordinary output\n")
    } else {
        format!("main::({SOURCE}:3):\n3:  my $x = 1;\n")
    };
    if scenario == Scenario::ContextlessPromptRun {
        context.push_str("DB<8>   DB<9>\n");
    }
    let enclosing =
        if matches!(scenario, Scenario::InsideFrame | Scenario::NativeContextAcrossFrame) {
            let outer =
                adapter.send_framed_debugger_query(&mut Vec::new(), &["p 1".into()], 3000)?;
            context.push_str(&format!("{}\n", outer.1));
            if scenario == Scenario::NativeContextAcrossFrame {
                // The prompt-shaped payload belongs to the outer query, and the
                // standalone prompt after its end belongs to its command exchange.
                context.push_str(&format!("DB<2>\nDB<3> captured\n{}\n[7] DB<<4>>\n", outer.2));
            }
            Some(outer)
        } else {
            None
        };
    let first = submit_probe(&adapter, 4, remaining())?;
    let (_, begin, end) = &first;
    let (prompts, payload_prompt) = match scenario {
        Scenario::Stored | Scenario::UnregisteredMarker => ("DB<1>", 2),
        Scenario::TwoBreakpoints => ("DB<1>   DB<2>   DB<3>", 4),
        Scenario::NativeContextAcrossFrame => ("DB<5>", 6),
        Scenario::InterveningText => ("DB<1> ordinary text DB<2>", 3),
        _ => ("DB<1>   DB<2>", 3),
    };
    let payload = "DAP_BP:31";
    let combined = match scenario {
        Scenario::UnregisteredMarker => format!("{prompts} {begin}0\n"),
        Scenario::OrdinaryOutput => String::from("DB<1> ordinary output\n"),
        _ => format!("{prompts} {begin}\n"),
    };
    let forged = matches!(
        scenario,
        Scenario::InterveningText | Scenario::UnregisteredMarker | Scenario::OrdinaryOutput
    );
    let canonical = if scenario == Scenario::NativeContextAcrossFrame {
        combined.trim_end().to_owned()
    } else {
        format!("DB<1> {begin}")
    };
    let mut response =
        format!("DB<{payload_prompt}> {payload}\nDB<{}> {end}\n", payload_prompt + 1);
    if forged {
        response.insert_str(0, &format!("{canonical}\n"));
    }
    match scenario {
        Scenario::InsideFrame => {
            if let Some((_, _, outer_end)) = &enclosing {
                response.push_str(&format!("{outer_end}\n"));
            }
        }
        Scenario::AfterFrameNested => response.push_str("DB<<5>>\n"),
        Scenario::AfterFrameThreaded => response.push_str("[7] DB<5>\n"),
        _ => {}
    }
    let transcript = format!("{context}{combined}{response}");
    let first_read = first_read.unwrap_or(combined.len());
    let sizes = vec![context.len(), first_read, combined.len() - first_read + response.len()];

    let mut child = Command::new("sh")
        .args(["-c", "printf '%s' \"$1\" >&2; exec cat >&2", "fixture", &transcript])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut hold_open = child.stdin.take().ok_or("missing fixture stdin")?;
    *lock_or_recover(&adapter.session, "entry_fixture") = Some(DebugSession {
        process: child,
        // The acknowledgment request marks the debugger stopped while its
        // framed query is in flight. Entry publication is still pending.
        state: DebugState::Stopped,
        stack_frames: Vec::new(),
        stack_frame_arguments: HashMap::new(),
        variable_cache: VariableCache::default(),
        thread_id: 1,
        debuggee_cwd: PathBuf::from("/tmp"),
        last_resume_mode: ResumeMode::Unknown,
        reader_stop_epoch: 0,
        entry_stop_pending: scenario != Scenario::AlreadyResumed,
        initial_stop_pending: false,
        stopped_generation: 0,
        module_generation: RuntimeModuleGenerationClock::new(),
    });

    let (consumed, observed) = sync_channel(1);
    let resume_after_context =
        (scenario == Scenario::AlreadyResumed).then(|| adapter.session.clone());
    adapter.start_output_reader_with(PathBuf::from("/tmp"), None, move |pipe| {
        Box::new(ChunkedPipe {
            pipe,
            sizes: sizes.into_iter(),
            resume_after_context,
            delivered: Vec::new(),
            consumed: Some(consumed),
        })
    });
    let chunks = observed.recv_timeout(remaining())?;
    assert_eq!(chunks.concat(), transcript.as_bytes());
    assert_eq!(chunks.first().map(Vec::as_slice), Some(context.as_bytes()));
    assert_eq!(chunks.get(1).map(Vec::as_slice), combined.as_bytes().get(..first_read));

    let captured = completed_payload(&adapter, &first, remaining())?;
    if scenario == Scenario::InterveningText {
        // A broker that also scans ordinary output may see the later real begin in
        // its payload. Only the acknowledgment scalar establishes installation.
        assert!(captured == [payload] || captured == [begin.as_str(), payload], "{captured:?}");
    } else {
        assert_eq!(captured, [payload]);
    }
    if let Some(outer) = &enclosing {
        let captured = completed_payload(&adapter, outer, remaining())?;
        if scenario == Scenario::NativeContextAcrossFrame {
            assert_eq!(captured, ["captured"]);
        } else {
            assert_eq!(captured, [begin.as_str(), payload, end.as_str()]);
        }
    }
    if scenario == Scenario::TwoBreakpoints {
        // The live handler waits for line 4 before registering and issuing the
        // line-5 probe. Each must complete against its own markers.
        let second = submit_probe(&adapter, 5, remaining())?;
        assert_ne!(begin, &second.1);
        writeln!(hold_open, "DB<6> {}\nDB<7> DAP_BP:31\nDB<8> {}", second.1, second.2)?;
        hold_open.flush()?;
        assert_eq!(completed_payload(&adapter, &second, remaining())?, ["DAP_BP:31"]);
    }

    let mut entry_reasons = Vec::new();
    let mut saw_canonical = false;
    for (message, _) in events.try_iter() {
        if let DapMessage::Event { event, body, .. } = message {
            assert_ne!(event, "terminated", "fixture ended before stdin release");
            if event == "output"
                && body
                    .as_ref()
                    .and_then(|v| v["output"].as_str())
                    .is_some_and(|line| line.trim_end() == canonical)
            {
                saw_canonical = true;
            }
            if event == "stopped" {
                if forged || scenario == Scenario::NativeContextAcrossFrame {
                    assert!(saw_canonical, "{scenario:?} emitted a stop before {canonical}");
                }
                entry_reasons.push(body.and_then(|v| v["reason"].as_str().map(str::to_owned)));
            }
        }
    }
    {
        let guard = lock_or_recover(&adapter.session, "entry_fixture");
        let session = guard.as_ref().ok_or("session lost before EOF")?;
        if scenario == Scenario::AlreadyResumed {
            assert_eq!(
                session.state,
                DebugState::Running,
                "command frame stopped a resumed session"
            );
        }
        if contextless {
            assert!(session.entry_stop_pending, "control bytes spent the pending entry");
            assert!(session.stack_frames.is_empty(), "command frame fabricated a source frame");
        } else {
            let frame = session.stack_frames.first().ok_or("missing top frame before EOF")?;
            assert_eq!((frame.source.path.as_str(), frame.line), (SOURCE, 3));
        }
    }

    drop(hold_open);
    loop {
        let (message, _) = events.recv_timeout(remaining())?;
        if let DapMessage::Event { event, .. } = message {
            assert_ne!(event, "stopped", "late/duplicate stopped event");
            if event == "terminated" {
                break;
            }
        }
    }
    if forged
        || scenario == Scenario::NativeContextAcrossFrame
        || matches!(scenario, Scenario::Stored | Scenario::OneBreakpoint | Scenario::TwoBreakpoints)
    {
        assert_eq!(
            entry_reasons,
            [Some("entry".to_owned())],
            "{scenario:?}, read {first_read}, {end} completed before EOF"
        );
    } else {
        assert!(entry_reasons.is_empty(), "{scenario:?} published {entry_reasons:?}");
    }
    Ok(())
}

#[test]
fn output_reader_entry_frame_split_5() -> Result<(), Box<dyn std::error::Error>> {
    replay(Scenario::OneBreakpoint, Some(5))
}

#[test]
fn output_reader_entry_frame_split_8() -> Result<(), Box<dyn std::error::Error>> {
    replay(Scenario::OneBreakpoint, Some(8))
}

#[test]
fn output_reader_entry_frame_split_9() -> Result<(), Box<dyn std::error::Error>> {
    replay(Scenario::OneBreakpoint, Some(9))
}

#[test]
fn output_reader_entry_frame_whole() -> Result<(), Box<dyn std::error::Error>> {
    replay(Scenario::OneBreakpoint, None)
}

#[test]
fn output_reader_entry_frame_stored_split() -> TestResult {
    replay(Scenario::Stored, Some(5))
}

#[test]
fn output_reader_entry_frame_stored_whole() -> TestResult {
    replay(Scenario::Stored, None)
}

#[test]
fn output_reader_entry_frame_two_breakpoints_split() -> TestResult {
    replay(Scenario::TwoBreakpoints, Some(5))
}

#[test]
fn output_reader_entry_frame_two_breakpoints_whole() -> TestResult {
    replay(Scenario::TwoBreakpoints, None)
}

#[test]
fn output_reader_entry_frame_intervening_text() -> TestResult {
    replay(Scenario::InterveningText, None)
}

#[test]
fn output_reader_entry_frame_inside_frame() -> TestResult {
    replay(Scenario::InsideFrame, None)
}

#[test]
fn output_reader_entry_frame_resumed_session() -> TestResult {
    replay(Scenario::AlreadyResumed, None)
}

#[test]
fn output_reader_entry_frame_without_native_context() -> TestResult {
    replay(Scenario::NoNativeContext, None)
}

#[test]
fn output_reader_entry_frame_unregistered_marker() -> TestResult {
    replay(Scenario::UnregisteredMarker, None)
}

#[test]
fn output_reader_entry_frame_prompt_shaped_ordinary_output() -> TestResult {
    replay(Scenario::OrdinaryOutput, None)
}

#[test]
fn output_reader_entry_frame_post_end_nested_prompt() -> TestResult {
    replay(Scenario::AfterFrameNested, None)
}

#[test]
fn output_reader_entry_frame_post_end_threaded_prompt() -> TestResult {
    replay(Scenario::AfterFrameThreaded, None)
}

#[test]
fn output_reader_entry_frame_contextless_prompt_run() -> TestResult {
    replay(Scenario::ContextlessPromptRun, None)
}

#[test]
fn output_reader_entry_frame_native_context_across_frame() -> TestResult {
    replay(Scenario::NativeContextAcrossFrame, None)
}

mod continue_after_frame;
