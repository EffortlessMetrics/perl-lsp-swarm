//! Source breakpoints in the running debugger, including in files Perl has not
//! loaded yet (#1742).
//!
//! A labelled launch defines `DB::dap_breakpoints` (see
//! `process/program_output.rs`). It keeps the wanted breakpoints of each source
//! inside the debugger, sets them in every loaded copy of that file, and sets
//! them again when Perl loads the file later. For each breakpoint it sets or
//! refuses it prints one report, which the output reader handles here. So a
//! module breakpoint starts out pending and becomes verified when it is real.
//!
//! The debugger also decides about conditions, hit counts and log messages
//! (#8988, #8994, #9000): the program runs on inside it, without a stop here,
//! until a breakpoint applies. Its `hit` report names the breakpoints that the
//! stop after it belongs to.
//!
//! The debugger only reads commands while the program is stopped. A change made
//! while the program runs is sent at its next stop.

use super::{DebugAdapter, DebugState, HashMap, ResumeMode, Value, Write, json, lock_or_recover};
use crate::breakpoints::{
    BreakpointRecord, BreakpointStore, EngineReportOutcome, log_message_parts, parse_hit_condition,
};
use crate::debug_adapter::EngineBreakpointAcknowledgeError;
use crate::debug_adapter::operation_broker::BrokerTerminal;
use crate::debug_adapter::session::DebugSession;
use crate::types::StackFrame;
use perl_source_identity::ContentDigest;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const REPORT_PREFIX: &str = "DAP_BREAKPOINT ";
const NOT_LOADED: &str = "Perl has not loaded this file yet. The breakpoint is set when it does.";
pub(super) const NO_ENGINE: &str = "Conditions, hit counts and log messages do not work when the launch configuration sets PERL5DB";
/// A slower debugger still reports later, so this only bounds how long the
/// client waits for an answer.
const SYNC_TIMEOUT: Duration = Duration::from_secs(5);
/// Most text sent to the debugger before it has answered. It has to fit in the
/// pipe: while the debugger waits for its reports to be read, it reads nothing.
const BATCH_BYTES: usize = 16 * 1024;

/// What the output reader and the request handlers share about `DB::dap_breakpoints`.
#[derive(Clone, Default)]
pub(in crate::debug_adapter) struct EngineBreakpointSync {
    /// The session was launched with `DB::dap_breakpoints` defined.
    available: Arc<AtomicBool>,
    /// Sources changed while the program was running.
    unsent: Arc<Mutex<BTreeSet<String>>>,
    /// The changes sent at the latest stop did not fit in one batch.
    more_at_stop: Arc<AtomicBool>,
}

impl EngineBreakpointSync {
    pub(in crate::debug_adapter) fn reset(&self, available: bool) {
        self.available.store(available, Ordering::Release);
        lock_or_recover(&self.unsent, "engine_breakpoints.unsent").clear();
        self.more_at_stop.store(false, Ordering::Release);
    }

    /// Take unsent sources until their commands fill `bytes`, but at least one.
    fn take_batch(&self, breakpoints: &BreakpointStore, bytes: usize) -> Batch {
        let mut unsent = lock_or_recover(&self.unsent, "engine_breakpoints.unsent");
        let mut batch = Batch::default();
        let mut taken = 0;
        while let Some(source) = unsent.pop_first() {
            let command = breakpoints_command(&source, breakpoints);
            taken += command.len();
            if taken > bytes && !batch.sources.is_empty() {
                unsent.insert(source);
                break;
            }
            batch.sources.push(source);
            batch.commands.push(command);
        }
        batch
    }

    /// The program has just stopped, so the debugger reads commands again.
    pub(in crate::debug_adapter) fn send_at_stop(
        &self,
        session: &mut DebugSession,
        breakpoints: &BreakpointStore,
    ) {
        self.send(session, self.take_batch(breakpoints, BATCH_BYTES).commands);
        let more = !lock_or_recover(&self.unsent, "engine_breakpoints.unsent").is_empty();
        self.more_at_stop.store(more, Ordering::Release);
    }

    /// The debugger has carried out one command, so there is room for another.
    pub(in crate::debug_adapter) fn send_next(
        &self,
        session: &mut DebugSession,
        breakpoints: &BreakpointStore,
    ) {
        if session.state == DebugState::Stopped {
            self.send(session, self.take_batch(breakpoints, 0).commands);
        }
    }

    fn send(&self, session: &mut DebugSession, commands: Vec<String>) {
        if let Some(stdin) = session.process.stdin.as_mut()
            && !commands.is_empty()
        {
            let sent = stdin
                .write_all(format!("{}\n", commands.join("\n")).as_bytes())
                .and_then(|()| stdin.flush());
            if let Err(error) = sent {
                tracing::warn!(%error, "Could not send breakpoints to the debugger");
            }
        }
    }
}

#[derive(Default)]
struct Batch {
    sources: Vec<String>,
    commands: Vec<String>,
}

/// Replace all breakpoints of one source in the debugger.
fn breakpoints_command(source: &str, breakpoints: &BreakpointStore) -> String {
    // Perl's file calls do not all take the `\\?\` form that Rust returns.
    #[cfg(windows)]
    let source_for_perl = source.strip_prefix(r"\\?\UNC\").map_or_else(
        || source.strip_prefix(r"\\?\").unwrap_or(source).to_string(),
        |share| format!(r"\\{share}"),
    );
    #[cfg(not(windows))]
    let source_for_perl = source.to_string();
    let path = encode_hex(&source_for_perl);
    let wanted: String = breakpoints
        .get_breakpoints(source)
        .iter()
        .filter(|record| record.verified)
        .map(wanted_breakpoint)
        .collect();
    format!("DB::dap_breakpoints('{path}'{wanted})")
}

/// One breakpoint as `DB::dap_breakpoints` takes it: `,[ID,LINE]`, followed by
/// the condition, the hit count and the log message if it has any of them.
fn wanted_breakpoint(record: &BreakpointRecord) -> String {
    let BreakpointRecord { id, line, .. } = record;
    if !record.is_decided_by_engine() {
        return format!(",[{id},{line}]");
    }
    // Free text goes over as digits, so it can never be read as a command.
    let quoted = |text: &str| format!("'{}'", encode_hex(text));
    let condition = record.condition.as_deref().map_or("undef".to_string(), quoted);
    let count = record
        .hit_condition
        .as_deref()
        .and_then(parse_hit_condition)
        .map_or("undef".to_string(), |(operator, count)| format!("['{operator}',{count}]"));
    let message = record.log_message.as_deref().map_or("undef".to_string(), |message| {
        let parts: Vec<_> = log_message_parts(message).into_iter().map(quoted).collect();
        format!("[{}]", parts.join(","))
    });
    format!(",[{id},{line},{condition},{count},{message}]")
}

fn encode_hex(text: &str) -> String {
    text.bytes().map(|byte| format!("{byte:02x}")).collect()
}

fn decode_hex(digits: &str) -> Option<String> {
    let bytes: Vec<u8> = (0..digits.len())
        .step_by(2)
        .map(|at| digits.get(at..at + 2).and_then(|byte| u8::from_str_radix(byte, 16).ok()))
        .collect::<Option<_>>()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// One line printed by `DB::dap_breakpoints`.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::debug_adapter) enum EngineReport {
    /// A command has been carried out; the debugger's next prompt belongs to it.
    Done,
    /// `refusal` is `None` when the breakpoint is set.
    Breakpoint { id: i64, line: i64, refusal: Option<String>, file: String },
    /// The next stop is at these breakpoints.
    Hit(Vec<i64>),
    /// A log message to show. The program runs on.
    Log { id: i64, text: String },
    /// A condition could not be evaluated, so it did not stop the program.
    /// Reported once for each breakpoint.
    ConditionFailed { id: i64, reason: String, can_run: bool },
}

impl EngineReport {
    pub(in crate::debug_adapter) fn parse(line: &str) -> Option<Self> {
        let report = line.trim_end().strip_prefix(REPORT_PREFIX)?;
        if report == "done" {
            return Some(Self::Done);
        }
        if let Some(ids) = report.strip_prefix("hit ") {
            return ids.split(' ').map(|id| id.parse().ok()).collect::<Option<_>>().map(Self::Hit);
        }
        let mut fields = report.split(' ');
        let first = fields.next()?;
        if matches!(first, "log" | "failed" | "rejected") {
            let id = fields.next()?.parse().ok()?;
            let text = decode_hex(fields.next()?)?;
            return match (first, fields.next()) {
                ("log", None) => Some(Self::Log { id, text }),
                (_, None) => {
                    Some(Self::ConditionFailed { id, reason: text, can_run: first == "failed" })
                }
                _ => None,
            };
        }
        let id = first.parse().ok()?;
        let line = fields.next()?.parse().ok()?;
        let state = fields.next()?;
        let file = decode_hex(fields.next()?)?;
        let refusal = match state {
            "set" => None,
            "changed" => Some(
                "This line has changed since the program loaded the file. Restart to use the new version."
                    .to_string(),
            ),
            "unbreakable" => Some("Perl cannot stop on this line".to_string()),
            "invalid" => Some(format!("Perl rejects this expression: {}", decode_hex(fields.next()?)?)),
            _ => return None,
        };
        fields.next().is_none().then_some(Self::Breakpoint { id, line, refusal, file })
    }

    /// Act on a report that does not concern a prompt or a stop. Returns the
    /// events to send.
    pub(in crate::debug_adapter) fn events(
        self,
        breakpoints: &BreakpointStore,
        session_generation: u64,
    ) -> Vec<(&'static str, Value)> {
        let output = |category: &str, text: String, place: Option<(String, i64)>| {
            let mut body = json!({ "category": category, "output": format!("{text}\n") });
            if let Some((path, line)) = place {
                body["source"] = json!({ "path": path });
                body["line"] = json!(line);
            }
            ("output", body)
        };
        match self {
            Self::Done | Self::Hit(_) => Vec::new(),
            Self::Log { id, text } => vec![output("console", text, breakpoints.place_of(id))],
            Self::ConditionFailed { id, reason, can_run } => {
                let Some(record) = breakpoints.get_breakpoint_by_id(id) else { return Vec::new() };
                let condition = record.condition.unwrap_or_default();
                let message = format!(
                    "Could not check the breakpoint condition `{condition}` on line {}, so the program did not stop: {reason}. Further failures of this breakpoint are not shown.",
                    record.line
                );
                let changed = json!({
                    "reason": "changed",
                    "breakpoint": { "id": id, "verified": can_run, "line": record.line, "message": message },
                });
                vec![output("stderr", message, breakpoints.place_of(id)), ("breakpoint", changed)]
            }
            Self::Breakpoint { .. } => {
                let event = self.record(breakpoints, session_generation);
                event.map(|body| ("breakpoint", body)).into_iter().collect()
            }
        }
    }

    /// Record whether a breakpoint is set. Returns the `breakpoint` event body
    /// for one that the client was told is not verified.
    fn record(self, breakpoints: &BreakpointStore, session_generation: u64) -> Option<Value> {
        let Self::Breakpoint { id, line, refusal, file } = self else { return None };
        let outcome = breakpoints.record_engine_report(
            id,
            line,
            refusal,
            &file,
            session_generation,
            |source| {
                std::fs::read(source).map(|bytes| ContentDigest::of_bytes(&bytes).to_string()).ok()
            },
        );
        let changed = match outcome {
            EngineReportOutcome::NothingNew => return None,
            EngineReportOutcome::Installed => json!({ "id": id, "verified": true, "line": line }),
            EngineReportOutcome::Refused(message) => {
                json!({ "id": id, "verified": false, "line": line, "message": message })
            }
        };
        Some(json!({ "reason": "changed", "breakpoint": changed }))
    }
}

impl DebugAdapter {
    /// Whether the running debugger has `DB::dap_breakpoints`.
    pub(in crate::debug_adapter) fn has_engine_breakpoint_sync(&self) -> bool {
        self.engine_breakpoints.available.load(Ordering::Acquire)
            && lock_or_recover(&self.session, "debug_adapter.session").is_some()
    }

    /// Hand all stored breakpoints to a debugger that has just been launched.
    pub(in crate::debug_adapter) fn replay_engine_breakpoints(&self) {
        for id in self.breakpoints.start_engine_session() {
            let body = json!({
                "reason": "changed",
                "breakpoint": { "id": id, "verified": false, "message": NOT_LOADED },
            });
            self.send_event("breakpoint", Some(body));
        }
        self.sync_engine_breakpoints(self.breakpoints.sources());
    }

    /// A program started with its own `PERL5DB` has no `DB::dap_breakpoints`.
    /// Tell the client about stored breakpoints that would need it.
    pub(in crate::debug_adapter) fn report_undecidable_breakpoints(&self) {
        for source in self.breakpoints.sources() {
            for record in self.breakpoints.get_breakpoints(&source) {
                if record.verified && record.is_decided_by_engine() {
                    let body = json!({
                        "reason": "changed",
                        "breakpoint": { "id": record.id, "verified": false, "message": NO_ENGINE },
                    });
                    self.send_event("breakpoint", Some(body));
                }
            }
        }
    }

    /// Bring the debugger's breakpoints for `sources` in line with the store.
    /// Results arrive through [`EngineReport`]; when the debugger can answer
    /// now, this waits for them.
    pub(in crate::debug_adapter) fn sync_engine_breakpoints(
        &self,
        sources: impl IntoIterator<Item = String>,
    ) {
        lock_or_recover(&self.engine_breakpoints.unsent, "engine_breakpoints.unsent")
            .extend(sources);
        let running = lock_or_recover(&self.session, "debug_adapter.session").as_ref().is_none_or(
            |session| {
                // Before the first resume the debugger is at, or on its way to,
                // its first prompt.
                matches!(session.state, DebugState::Running)
                    && session.last_resume_mode != ResumeMode::Unknown
            },
        );
        if running {
            return;
        }
        loop {
            let batch = self.engine_breakpoints.take_batch(&self.breakpoints, BATCH_BYTES);
            if batch.commands.is_empty() {
                return;
            }
            match self.query_at_prompt(&batch.commands, SYNC_TIMEOUT) {
                Ok(BrokerTerminal::Completed(_)) => {}
                Err(EngineBreakpointAcknowledgeError::Rejected(error)) => {
                    // Nothing was written, so these still have to be sent.
                    tracing::warn!(%error, "Could not send breakpoints to the debugger");
                    lock_or_recover(&self.engine_breakpoints.unsent, "engine_breakpoints.unsent")
                        .extend(batch.sources);
                    return;
                }
                other => {
                    tracing::debug!(?other, "The debugger has not confirmed its breakpoints yet");
                    return;
                }
            }
        }
    }

    /// Before the program resumes, send what the reader has not sent yet since
    /// the program stopped.
    pub(in crate::debug_adapter) fn finish_engine_breakpoints(&self) {
        if self.engine_breakpoints.more_at_stop.swap(false, Ordering::AcqRel) {
            self.sync_engine_breakpoints([]);
        }
    }

    /// Answers for the breakpoints of one source: `None` when it is set in the
    /// debugger, otherwise why it is not yet.
    pub(in crate::debug_adapter) fn engine_breakpoint_answers(
        &self,
        source: &str,
    ) -> HashMap<i64, Option<String>> {
        let generation = self.current_session_generation();
        let waiting = if lock_or_recover(&self.engine_breakpoints.unsent, "engine_breakpoints")
            .contains(source)
        {
            "This change takes effect when the program next stops"
        } else {
            NOT_LOADED
        };
        self.breakpoints
            .get_breakpoints(source)
            .into_iter()
            .map(|record| {
                let answer = match self.breakpoints.engine_answer(record.id, generation) {
                    Some(answer) => answer,
                    None => Some(waiting.to_string()),
                };
                (record.id, answer)
            })
            .collect()
    }

    /// Perl may load a file under a relative name or through a symlink. Give the
    /// client a path it can open, and its own path for a file with breakpoints.
    pub(in crate::debug_adapter) fn name_sources_for_client(&self, frames: &mut [StackFrame]) {
        let generation = self.current_session_generation();
        let Some(directory) = lock_or_recover(&self.session, "debug_adapter.session")
            .as_ref()
            .map(|session| session.debuggee_cwd.clone())
        else {
            return;
        };
        for frame in frames {
            let path = &frame.source.path;
            let known = self.breakpoints.source_for_engine_file(path, generation).or_else(|| {
                let absolute = directory.join(path);
                (Path::new(path).is_relative() && absolute.is_file())
                    .then(|| absolute.to_str().map(str::to_string))
                    .flatten()
            });
            if let Some(known) = known {
                frame.source.path = known;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{SetBreakpointsArguments, Source, SourceBreakpoint};

    fn report(state: &str) -> Option<EngineReport> {
        EngineReport::parse(&format!("DAP_BREAKPOINT 7 3 {state} 6c69622f412e706d\n"))
    }

    #[test]
    fn only_complete_reports_are_accepted() {
        assert_eq!(EngineReport::parse("DAP_BREAKPOINT done"), Some(EngineReport::Done));
        assert_eq!(
            report("set"),
            Some(EngineReport::Breakpoint {
                id: 7,
                line: 3,
                refusal: None,
                file: "lib/A.pm".to_string()
            })
        );
        for refused in ["changed", "unbreakable"] {
            assert!(
                matches!(report(refused), Some(EngineReport::Breakpoint { refusal: Some(_), .. })),
                "{refused}"
            );
        }
        for line in [
            "DAP_BREAKPOINT",
            "DAP_BREAKPOINT 7 3 set",
            "DAP_BREAKPOINT 7 3 set 6",
            "DAP_BREAKPOINT 7 3 set \u{e9}1",
            "DAP_BREAKPOINT 7 3 other 6c",
            "DAP_BREAKPOINT 7 3 set 6c 6c",
            "x DAP_BREAKPOINT done",
        ] {
            assert_eq!(EngineReport::parse(line), None, "{line}");
        }
    }

    #[test]
    fn reports_of_checks_are_parsed_completely() {
        assert_eq!(
            EngineReport::parse("DAP_BREAKPOINT hit 7 12\n"),
            Some(EngineReport::Hit(vec![7, 12]))
        );
        assert_eq!(
            EngineReport::parse("DAP_BREAKPOINT log 7 78c3a90a"),
            Some(EngineReport::Log { id: 7, text: "x\u{e9}\n".to_string() })
        );
        for (word, can_run) in [("failed", true), ("rejected", false)] {
            assert_eq!(
                EngineReport::parse(&format!("DAP_BREAKPOINT {word} 7 6e6f")),
                Some(EngineReport::ConditionFailed { id: 7, reason: "no".to_string(), can_run })
            );
        }
        assert_eq!(
            EngineReport::parse("DAP_BREAKPOINT 7 3 invalid 41 6e6f"),
            Some(EngineReport::Breakpoint {
                id: 7,
                line: 3,
                refusal: Some("Perl rejects this expression: no".to_string()),
                file: "A".to_string()
            })
        );
        for line in ["hit", "hit x", "log 7", "log 7 6", "log 7 61 61", "failed x 61"] {
            assert_eq!(EngineReport::parse(&format!("DAP_BREAKPOINT {line}")), None, "{line}");
        }
    }

    /// What the user typed reaches the debugger as digits, never as Perl code.
    #[test]
    fn expressions_are_sent_as_digits() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("a.pl");
        std::fs::write(&path, "my $x = 1;\n$x++;\n")?;
        let store = BreakpointStore::new();
        let breakpoint = |condition: &str, hits: &str, message: &str| SourceBreakpoint {
            line: 2,
            column: None,
            condition: (!condition.is_empty()).then(|| condition.to_string()),
            hit_condition: (!hits.is_empty()).then(|| hits.to_string()),
            log_message: (!message.is_empty()).then(|| message.to_string()),
        };
        store.set_breakpoints(&SetBreakpointsArguments {
            source: Source { path: path.to_str().map(str::to_string), name: None },
            breakpoints: Some(vec![
                breakpoint("", "", ""),
                breakpoint("'\u{e9}'", "", ""),
                breakpoint("", " % 2", "a{$x}'"),
            ]),
            source_modified: None,
        });
        let records = store.get_breakpoints(path.to_str().ok_or("non-UTF-8 path")?);
        let sent: Vec<_> = records.iter().map(wanted_breakpoint).collect();
        let ids: Vec<_> = records.iter().map(|record| record.id).collect();
        assert_eq!(
            sent,
            [
                format!(",[{},2]", ids[0]),
                format!(",[{},2,'27c3a927',undef,undef]", ids[1]),
                format!(",[{},2,undef,['%',2],['61','2478','27']]", ids[2]),
            ]
        );
        Ok(())
    }

    /// The client hears about a breakpoint only when its last answer is out of date.
    #[test]
    fn events_follow_what_the_client_was_told() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("A.pm");
        std::fs::write(&path, "my $x = 1;\n$x++;\n$x++;\n")?;
        let source = path.to_str().ok_or("non-UTF-8 path")?.to_string();
        let store = BreakpointStore::new();
        let set = store.set_breakpoints(&SetBreakpointsArguments {
            source: Source { path: Some(source.clone()), name: None },
            breakpoints: Some(vec![SourceBreakpoint {
                line: 3,
                column: None,
                condition: None,
                hit_condition: None,
                log_message: None,
            }]),
            source_modified: None,
        });
        let id = set.first().ok_or("no breakpoint")?.id;
        let send = |refusal: Option<&str>, line, generation| {
            let refusal = refusal.map(str::to_string);
            EngineReport::Breakpoint { id, line, refusal, file: "lib/A.pm".to_string() }
                .record(&store, generation)
        };

        assert_eq!(send(Some("no"), 3, 1), None, "the reply will carry it");
        assert_eq!(store.engine_answer(id, 1), Some(Some("no".to_string())));
        assert_eq!(send(Some("no"), 3, 1), None, "the client knows");
        assert_eq!(send(None, 2, 1), None, "not this breakpoint's line");
        let event = send(None, 3, 1).ok_or("a set breakpoint needs an event")?;
        assert_eq!(event["breakpoint"]["verified"], true);
        assert_eq!(send(None, 3, 1), None, "loaded again");
        assert_eq!(send(Some("no"), 3, 1), None, "one copy took it");
        assert_eq!(store.engine_answer(id, 1), Some(None));
        assert_eq!(store.source_for_engine_file("lib/A.pm", 1), Some(source));
        assert_eq!(store.source_for_engine_file("lib/A.pm", 2), None);

        assert_eq!(store.start_engine_session(), [id], "a new debugger has not set it");
        assert_eq!(store.engine_answer(id, 2), None);
        Ok(())
    }
}
