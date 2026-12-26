//! Conditions (#8988), hit counts (#8994) and log messages (#9000) of
//! breakpoints, against a real `perl -d`.

#![expect(
    clippy::print_stderr,
    reason = "Integration-test diagnostic and skip output; tracing is not the harness logger."
)]
use perl_dap::debug_adapter::DapMessageWithEpoch;
use perl_dap::{DapMessage, DebugAdapter};
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::Duration;
use tempfile::TempDir;

mod common;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// Line 4 runs once for each `$i` from 1 to 5.
const LOOP: &str = "\
use strict; use warnings;
my %want = (n => 3);
for my $i (1 .. 5) {
    my $copy = $i;
}
my $end = 1;
";

struct Session {
    adapter: DebugAdapter,
    events: Receiver<DapMessageWithEpoch>,
    /// Output that is not the program's own, by line.
    console: Vec<String>,
    /// All output in the order it was sent.
    output: String,
    /// Bodies of `breakpoint` events seen so far.
    changes: Vec<Value>,
    root: PathBuf,
    _workspace: TempDir,
}

impl Session {
    /// Start `main.pl`, up to where the client sets breakpoints. `None` when
    /// the host has no usable debugger.
    fn launch(files: &[(&str, &str)], extra: Value) -> TestResult<Option<Self>> {
        if common::debuggee_perl_or_typed_skip("dap_conditional_breakpoints_e2e").is_none() {
            eprintln!("Skipping conditional breakpoint e2e - perl is not available");
            return Ok(None);
        }
        let workspace = tempfile::Builder::new().prefix("conditional bp ").tempdir()?;
        let root = workspace.path().to_path_buf();
        for (name, text) in files {
            fs::write(root.join(name), text)?;
        }
        let mut adapter = DebugAdapter::new();
        let (sender, events) = sync_channel(4096);
        adapter.set_event_sender(sender);
        common::install_unbounded_test_authority(&adapter);
        let mut session = Self {
            adapter,
            events,
            console: Vec::new(),
            output: String::new(),
            changes: Vec::new(),
            root,
            _workspace: workspace,
        };
        session.request("initialize", json!({}))?;
        let perl = common::resolve_launch_perl_path()?
            .ok_or("the availability gate resolved no launch interpreter")?;
        let mut arguments = json!({
            "program": session.root.join("main.pl"),
            "cwd": session.root,
            "stopOnEntry": false,
            "perlPath": perl.to_string_lossy(),
        });
        for (name, value) in extra.as_object().into_iter().flatten() {
            arguments[name] = value.clone();
        }
        session.request("launch", arguments)?;
        Ok(Some(session))
    }

    fn request(&mut self, command: &str, arguments: Value) -> TestResult<Value> {
        match self.adapter.handle_request(1, command, Some(arguments)) {
            DapMessage::Response { success: true, body, .. } => Ok(body.unwrap_or_default()),
            other => Err(format!("`{command}` failed: {other:?}").into()),
        }
    }

    fn set(&mut self, file: &str, breakpoints: Value) -> TestResult<Vec<Value>> {
        let source = json!({ "path": self.root.join(file) });
        let arguments = json!({ "source": source, "breakpoints": breakpoints });
        let body = self.request("setBreakpoints", arguments)?;
        Ok(body["breakpoints"].as_array().ok_or("no breakpoints")?.clone())
    }

    fn set_verified(&mut self, file: &str, breakpoints: Value) -> TestResult {
        let answers = self.set(file, breakpoints)?;
        assert!(answers.iter().all(|answer| answer["verified"] == true), "{answers:?}");
        Ok(())
    }

    fn run(&mut self) -> TestResult {
        self.request("configurationDone", json!({})).map(|_| ())
    }

    fn resume(&mut self, command: &str) -> TestResult {
        let thread = self.request("threads", json!({}))?["threads"][0]["id"].clone();
        self.request(command, json!({ "threadId": thread })).map(|_| ())
    }

    /// Wait for the next stop: its reason, its line, and the value of
    /// `expression` there. `None` when the program ended instead.
    fn next_stop(&mut self, expression: &str) -> TestResult<Option<(String, i64, String)>> {
        let stopped = loop {
            let (message, _) =
                self.events.recv_timeout(Duration::from_secs(30)).map_err(|error| {
                    format!("{error}; {:?}; console: {:?}", self.changes, self.console)
                })?;
            let DapMessage::Event { event, body, .. } = message else { continue };
            let body = body.unwrap_or_default();
            match event.as_str() {
                "breakpoint" => self.changes.push(body),
                "output" => {
                    let text = body["output"].as_str().ok_or("no output")?;
                    self.output.push_str(text);
                    if body["category"] != "stdout" {
                        self.console.extend(text.lines().map(str::to_string));
                    }
                }
                "stopped" => break body,
                "terminated" => return Ok(None),
                _ => {}
            }
        };
        let stack = self.request("stackTrace", json!({ "threadId": stopped["threadId"] }))?;
        let frame = &stack["stackFrames"][0];
        let value = self.request(
            "evaluate",
            json!({ "expression": expression, "frameId": frame["id"], "context": "watch" }),
        )?;
        Ok(Some((
            stopped["reason"].as_str().ok_or("no reason")?.to_string(),
            frame["line"].as_i64().ok_or("no line")?,
            value["result"].as_str().ok_or("no result")?.to_string(),
        )))
    }

    /// Continue from stop to stop until the program ends. Returns the line and
    /// the value of `expression` at each stop.
    fn stops_until_end(&mut self, expression: &str) -> TestResult<Vec<(i64, String)>> {
        let mut stops = Vec::new();
        while let Some((reason, line, value)) = self.next_stop(expression)? {
            assert_eq!(reason, "breakpoint", "on line {line}");
            stops.push((line, value));
            if stops.len() > 20 {
                return Err(format!("too many stops: {stops:?}").into());
            }
            self.resume("continue")?;
        }
        Ok(stops)
    }

    fn disconnect(mut self) -> TestResult {
        self.request("disconnect", json!({})).map(|_| ())
    }
}

/// Run `main` with these breakpoints. Returns the session, ended, and the stops.
type Stops = Vec<(i64, String)>;
fn run(main: &str, breakpoints: Value, expression: &str) -> TestResult<Option<(Session, Stops)>> {
    let Some(mut session) = Session::launch(&[("main.pl", main)], json!({}))? else {
        return Ok(None);
    };
    session.set_verified("main.pl", breakpoints)?;
    session.run()?;
    let stops = session.stops_until_end(expression)?;
    Ok(Some((session, stops)))
}

fn at(line: i64, values: &[&str]) -> Stops {
    values.iter().map(|value| (line, value.to_string())).collect()
}

#[test]
fn a_condition_uses_the_programs_own_variables() -> TestResult {
    let breakpoints = json!([{ "line": 4, "condition": "$i == $want{n} || $i > 4" }]);
    let Some((session, stops)) = run(LOOP, breakpoints, "$i")? else { return Ok(()) };
    assert_eq!(stops, at(4, &["3", "5"]));
    assert_eq!(session.console, Vec::<String>::new());
    session.disconnect()
}

#[test]
fn every_kind_of_hit_count_stops_at_the_right_passes() -> TestResult {
    for (count, passes) in [
        ("3", &["3"][..]),
        ("== 2", &["2"]),
        (">= 4", &["4", "5"]),
        ("> 4", &["5"]),
        ("<= 2", &["1", "2"]),
        ("< 2", &["1"]),
        ("%2", &["2", "4"]),
    ] {
        let breakpoints = json!([{ "line": 4, "hitCondition": count }]);
        let Some((session, stops)) = run(LOOP, breakpoints, "$i")? else { return Ok(()) };
        assert_eq!(stops, at(4, passes), "{count}");
        session.disconnect()?;
    }
    Ok(())
}

/// Hits are only counted when the condition holds, and a log message that has
/// both is written only then. It never stops the program.
#[test]
fn conditions_counts_and_messages_combine() -> TestResult {
    let breakpoints = json!([
        { "line": 4, "condition": "$i % 2", "hitCondition": "2" },
        {
            "line": 4,
            "condition": "$i > 1",
            "hitCondition": "%2",
            "logMessage": "i={$i} {$want{n}} {join '-', 1 .. $i} {} {",
        },
    ]);
    let Some((session, stops)) = run(LOOP, breakpoints, "$i")? else { return Ok(()) };
    assert_eq!(stops, at(4, &["3"]));
    assert_eq!(session.console, ["i=3 3 1-2-3 {} {", "i=5 3 1-2-3-4-5 {} {"]);
    session.disconnect()
}

/// They reach the client through different pipes.
#[test]
fn messages_and_program_output_keep_their_order() -> TestResult {
    let main = "\
$| = 1;
for my $i (1 .. 100) {
    print \"before $i\\n\";
    print \"after $i\\n\";
}
";
    let breakpoints = json!([{ "line": 4, "logMessage": "at {$i}" }]);
    let Some((session, _)) = run(main, breakpoints, "1")? else { return Ok(()) };
    let expected: String = (1..=100).map(|i| format!("before {i}\nat {i}\nafter {i}\n")).collect();
    assert_eq!(session.output, expected);
    session.disconnect()
}

/// Whoever else is on the line, a plain breakpoint stops every time.
#[test]
fn a_plain_breakpoint_on_the_same_line_still_stops() -> TestResult {
    let breakpoints = json!([
        { "line": 4, "condition": "$i == 2" },
        { "line": 4 },
        { "line": 4, "logMessage": "at {$i}" },
    ]);
    let Some((session, stops)) = run(LOOP, breakpoints, "$i")? else { return Ok(()) };
    assert_eq!(stops, at(4, &["1", "2", "3", "4", "5"]));
    assert_eq!(session.console, ["at 1", "at 2", "at 3", "at 4", "at 5"]);
    session.disconnect()
}

/// A condition that cannot be checked is explained once. The program neither
/// stops nor hangs, and other breakpoints still work.
#[test]
fn a_condition_that_fails_is_reported_and_does_not_stop() -> TestResult {
    for (condition, reason, can_run) in [
        ("die \"no\\n\"", "no", true),
        ("$i->name", "Can't locate object method \"name\" via package", true),
        ("$typo == 1", "Global symbol \"$typo\" requires explicit package name", false),
    ] {
        let breakpoints = json!([{ "line": 4, "condition": condition }, { "line": 6 }]);
        let Some((session, stops)) = run(LOOP, breakpoints, "$want{n}")? else { return Ok(()) };
        assert_eq!(stops, at(6, &["3"]), "{condition}");
        let [message] = &session.console[..] else {
            return Err(format!("{condition}: {:?}", session.console).into());
        };
        assert!(message.contains(&format!("condition `{condition}` on line 4")), "{message}");
        assert!(message.contains(reason), "{message}");
        let [change] = &session.changes[..] else {
            return Err(format!("{condition}: {:?}", session.changes).into());
        };
        assert_eq!(change["breakpoint"]["verified"], can_run, "{change}");
        assert_eq!(change["breakpoint"]["message"], message.as_str());
        session.disconnect()?;
    }
    Ok(())
}

#[test]
fn an_expression_with_a_syntax_error_is_refused() -> TestResult {
    let Some(mut session) = Session::launch(&[("main.pl", LOOP)], json!({}))? else {
        return Ok(());
    };
    let breakpoints = json!([
        { "line": 4, "condition": "$i ==" },
        { "line": 4, "logMessage": "{$i +}" },
        { "line": 4, "condition": "$i == 2" },
    ]);
    let answers = session.set("main.pl", breakpoints)?;
    for answer in &answers[..2] {
        assert_eq!(answer["verified"], false, "{answer}");
        let message = answer["message"].as_str().ok_or("no reason")?;
        assert!(message.contains("syntax error"), "{message}");
    }
    assert_eq!(answers[2]["verified"], true, "{answers:?}");
    session.run()?;
    assert_eq!(session.stops_until_end("$i")?, at(4, &["2"]));
    session.disconnect()
}

/// An expression in a log message that fails says so in its place.
#[test]
fn a_failing_part_of_a_log_message_is_shown_in_the_message() -> TestResult {
    let breakpoints =
        json!([{ "line": 6, "logMessage": "a {die \"no\\n\"} b {$want{n}} {undef}" }]);
    let Some((session, stops)) = run(LOOP, breakpoints, "1")? else { return Ok(()) };
    assert_eq!(stops, []);
    assert_eq!(session.console, ["a <error: no> b 3 undef"]);
    session.disconnect()
}

/// Stopping at `die` and `warn` is about the program, not about a condition.
#[test]
fn a_failing_condition_is_not_an_exception_of_the_program() -> TestResult {
    let main = "my $x = 1;\nwarn 'mine';\n$x++;\n$x++;\ndie \"boom\\n\";\n";
    let Some(mut session) = Session::launch(&[("main.pl", main)], json!({}))? else {
        return Ok(());
    };
    session.set_verified(
        "main.pl",
        json!([
            { "line": 3, "condition": "warn 'c'; die 'no'" },
            { "line": 4, "condition": "eval { die 'caught' }; warn 'c'; $x == 2" },
        ]),
    )?;
    session.request("setExceptionBreakpoints", json!({ "filters": ["die", "warn"] }))?;
    session.run()?;
    for (reason, line) in [("exception", 2), ("breakpoint", 4), ("exception", 5)] {
        let stop = session.next_stop("$x")?.ok_or("the program ended")?;
        assert_eq!((stop.0.as_str(), stop.1), (reason, line), "{:?}", session.console);
        session.resume("continue")?;
    }
    assert_eq!(session.next_stop("$x")?, None);
    session.disconnect()
}

/// Checking a breakpoint must not change what the program does, whatever the
/// condition runs into. The program compares with a run without breakpoints.
#[test]
fn checks_leave_the_programs_state_alone() -> TestResult {
    let main = "\
open my $in, '<', $0 or die;
open my $out, '>', 'result' or die;
$SIG{__DIE__} = sub { print $out \"die handler\" };
$SIG{__WARN__} = sub { print $out \"warn handler\" };
sub show {
    for (qw(p q)) {
        'abc' =~ /(b)/; <$in>; $! = 2; $? = 5; $@ = 'E';
        local ($,, $\\) = ('-', \"!\\n\");
        my $here = 1;
        print $out $_, $1, $! + 0, $?, $@, $., @_;
    }
}
show(7, 8);
close $out;
";
    let clobber = "'xyz' =~ /(z)/; $_ = 9; $! = 1; $? = 1; $@ = 'q'; $, = $\\ = 'x'; shift; \
                   eval { die 1 }; warn 'w';";
    let mut results = Vec::new();
    for breakpoints in [
        json!([]),
        json!([{ "line": 10, "condition": format!("{clobber} 0") }]),
        json!([{ "line": 10, "condition": format!("{clobber} die 'no'") }]),
        json!([{ "line": 10, "logMessage": format!("x{{{}}}", "'xyz' =~ /(z)/; $_ = 9; $@ = 'q'") }]),
        json!([{ "line": 10, "condition": format!("{clobber} 1") }]),
    ] {
        let Some((session, _)) = run(main, breakpoints.clone(), "1")? else { return Ok(()) };
        // Perl on Windows writes `\r\n`.
        let result = fs::read_to_string(session.root.join("result"))?.replace("\r\n", "\n");
        results.push((breakpoints, result));
        session.disconnect()?;
    }
    assert_eq!(results[0].1, "p-b-2-5-E-1-7-8!\nq-b-2-5-E-2-7-8!\n");
    for (breakpoints, result) in &results {
        assert_eq!(result, &results[0].1, "{breakpoints}");
    }
    Ok(())
}

/// Perl's debugger keeps the text of code compiled at run time. Checks run on
/// every pass, so theirs must not pile up in the program's memory. The
/// program's own code has to stay available for debugging.
#[test]
fn checks_do_not_use_up_memory() -> TestResult {
    let main = "\
for my $i (1 .. 50) {
    my $here = 1;
}
eval 'sub made { 1 }';
open my $out, '>', 'result' or die;
print $out join ',', grep { defined } map { @$_[1] } map { \\@$_ } grep { /^_<\\(eval/ } keys %main::;
close $out;
";
    let breakpoints = json!([
        { "line": 2, "condition": "$i < 0" },
        { "line": 2, "condition": "$i > 49", "logMessage": "{$i}" },
    ]);
    let Some((session, stops)) = run(main, breakpoints, "1")? else { return Ok(()) };
    assert_eq!(stops, []);
    assert_eq!(session.console, ["50"]);
    let kept = fs::read_to_string(session.root.join("result"))?;
    assert!(kept.contains("sub made") && !kept.contains("$i"), "{kept}");
    session.disconnect()
}

/// The condition sees the state of the program at its line.
#[test]
fn a_condition_sees_the_programs_special_variables() -> TestResult {
    let main = "\
for (1 .. 3) {
    \"v$_\" =~ /(\\d)/; $@ = \"E$_\"; $! = $_;
    my $here = 1;
}
sub f {
    my $here = 1;
}
f($_) for 1 .. 3;
";
    let breakpoints = json!([
        { "line": 3, "condition": "$_ == 2 && $1 == 2 && $@ eq 'E2' && $! + 0 == 2" },
        { "line": 6, "condition": "$_[0] == 3" },
    ]);
    let Some((session, stops)) = run(main, breakpoints, "$_")? else { return Ok(()) };
    assert_eq!(stops, [(3, "2".to_string()), (6, "3".to_string())]);
    session.disconnect()
}

const MODULE: &str = "\
package Mod;
use strict;
use List::Util qw(first);
my $private = 2;
sub f {
    my $x = shift;
    return $x + $private;
}
1;
";

/// The file loads after the breakpoints are set. The conditions use a variable
/// and an imported function that only exist inside it.
#[test]
fn breakpoints_in_a_module_that_loads_later() -> TestResult {
    let main = "\
use lib '.';
my $before = 1;
require Mod;
Mod::f($_) for 1 .. 4;
";
    let files = [("main.pl", main), ("Mod.pm", MODULE)];
    let Some(mut session) = Session::launch(&files, json!({}))? else { return Ok(()) };
    let breakpoints = json!([
        { "line": 7, "condition": "$x == $private" },
        { "line": 7, "condition": "first { $_ == $x } 4, 5" },
        { "line": 6, "hitCondition": "3", "logMessage": "third: {@_}" },
    ]);
    let answers = session.set("Mod.pm", breakpoints)?;
    assert!(answers.iter().all(|answer| answer["verified"] == false), "{answers:?}");
    session.run()?;
    assert_eq!(session.stops_until_end("$x")?, at(7, &["2", "4"]));
    assert_eq!(session.console, ["third: 3"]);
    let verified: Vec<_> =
        session.changes.iter().map(|change| &change["breakpoint"]["verified"]).collect();
    assert_eq!(verified, [true; 3], "{:?}", session.changes);
    session.disconnect()
}

/// A client sends all breakpoints of a file to change one of them.
#[test]
fn a_condition_changed_while_stopped_applies_from_then_on() -> TestResult {
    let Some(mut session) = Session::launch(&[("main.pl", LOOP)], json!({}))? else {
        return Ok(());
    };
    let counted = json!({ "line": 4, "hitCondition": "4" });
    session.set_verified("main.pl", json!([{ "line": 4, "condition": "$i == 1" }, counted]))?;
    session.run()?;
    let stop = |line, value: &str| Some(("breakpoint".to_string(), line, value.to_string()));
    assert_eq!(session.next_stop("$i")?, stop(4, "1"));
    session.set_verified("main.pl", json!([{ "line": 4, "condition": "$i == 2" }, counted]))?;
    session.resume("continue")?;
    assert_eq!(session.next_stop("$i")?, stop(4, "2"));
    // The other breakpoint has counted all along.
    session.set_verified("main.pl", json!([counted]))?;
    session.resume("continue")?;
    assert_eq!(session.next_stop("$i")?, stop(4, "4"));
    session.set_verified("main.pl", json!([{ "line": 4 }]))?;
    session.resume("continue")?;
    assert_eq!(session.stops_until_end("$i")?, at(4, &["5"]));
    session.disconnect()
}

/// Perl stops at the first statement whatever breakpoints there are.
#[test]
fn breakpoints_on_the_first_statement_are_decided_too() -> TestResult {
    let main = "my $a = 1;\n$a++;\nmy $b = 1;\n";
    for (first, stops) in [
        (json!({ "line": 1, "condition": "0" }), &[][..]),
        (json!({ "line": 1, "condition": "1" }), &[1][..]),
        (json!({ "line": 1, "hitCondition": "1" }), &[1][..]),
        (json!({ "line": 1, "hitCondition": "2" }), &[][..]),
        (json!({ "line": 1, "logMessage": "first" }), &[][..]),
    ] {
        let breakpoints = json!([first, { "line": 3 }]);
        let Some((session, found)) = run(main, breakpoints, "1")? else { return Ok(()) };
        let expected: Vec<_> =
            stops.iter().chain(&[3]).map(|line| (*line, "1".to_string())).collect();
        assert_eq!(found, expected, "{first}");
        let logged = usize::from(!first["logMessage"].is_null());
        assert_eq!(session.console.len(), logged, "{:?}", session.console);
        session.disconnect()?;
    }
    Ok(())
}

/// Functions called by a condition may have breakpoints of their own.
#[test]
fn a_condition_does_not_stop_inside_what_it_calls() -> TestResult {
    let main = "\
sub big {
    my $v = shift;
    return $v > 2;
}
for my $i (1 .. 3) {
    my $copy = $i;
}
big(9);
";
    let breakpoints = json!([{ "line": 3 }, { "line": 6, "condition": "big($i)" }]);
    let Some((session, stops)) = run(main, breakpoints, "$_[0] // $i")? else { return Ok(()) };
    assert_eq!(stops.iter().map(|stop| stop.0).collect::<Vec<_>>(), [6, 3]);
    session.disconnect()
}

#[test]
fn text_outside_ascii_works_in_conditions_and_messages() -> TestResult {
    let main = "use utf8;\nmy $s = '\u{e9}\u{2603}';\nmy $end = 1;\n";
    let breakpoints = json!([
        { "line": 3, "condition": "$s eq '\u{e9}\u{2603}' && length($s) == 2" },
        { "line": 3, "logMessage": "\u{e9} {$s}" },
    ]);
    let Some((session, stops)) = run(main, breakpoints, "length $s")? else { return Ok(()) };
    assert_eq!(stops, at(3, &["2"]));
    assert_eq!(session.console, ["\u{e9} \u{e9}\u{2603}"]);
    session.disconnect()
}

/// A false condition in a busy loop must not keep Pause from working. This also
/// covers a pause before the first stop, with breakpoints set.
#[cfg(unix)]
#[test]
fn a_program_with_a_false_condition_can_be_paused() -> TestResult {
    let main = "my $i = 1;\nwhile (1) {\n    $i++; select undef, undef, undef, .001;\n}\n";
    let Some(mut session) = Session::launch(&[("main.pl", main)], json!({}))? else {
        return Ok(());
    };
    session.set_verified("main.pl", json!([{ "line": 3, "condition": "$i < 0" }]))?;
    session.run()?;
    std::thread::sleep(Duration::from_millis(300));
    session.resume("pause")?;
    let (reason, ..) = session.next_stop("$i")?.ok_or("the program ended")?;
    assert_eq!(reason, "pause");
    session.disconnect()
}

/// With the user's own `PERL5DB` nothing can decide. Say so instead of stopping
/// every time or never.
#[test]
fn a_custom_debugger_start_refuses_conditions() -> TestResult {
    let extra = json!({ "env": { "PERL5DB": "BEGIN { require 'perl5db.pl' }" } });
    let Some(mut session) = Session::launch(&[("main.pl", LOOP)], extra)? else { return Ok(()) };
    let breakpoints = json!([{ "line": 4, "condition": "$i == 2" }, { "line": 6 }]);
    let answers = session.set("main.pl", breakpoints)?;
    assert_eq!(answers[0]["verified"], false, "{answers:?}");
    let message = answers[0]["message"].as_str().ok_or("no reason")?;
    assert!(message.contains("PERL5DB"), "{message}");
    session.run()?;
    assert_eq!(session.stops_until_end("$want{n}")?, at(6, &["3"]));
    session.disconnect()
}
