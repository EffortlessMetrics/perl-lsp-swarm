//! What a debugged program prints, as an editor sees it (#19874, #19875).
//!
//! Each test drives the built `perl-dap` binary over stdio against a real
//! `perl -d` and compares the complete `output` text, so both missing program
//! output and leaked debugger traffic fail.

// Tests skip when `perl` is unavailable; the skip must be visible in CI logs.
#![allow(clippy::print_stderr)]

mod common;

use anyhow::{Context, Result, anyhow, bail};
use common::perl_available;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::Duration;
use tempfile::TempDir;

const MESSAGE_TIMEOUT: Duration = Duration::from_secs(30);

struct Client {
    child: Child,
    stdin: ChildStdin,
    messages: Receiver<Value>,
    /// Dropped to let the reader start taking messages.
    hold: Option<std::sync::mpsc::Sender<()>>,
    seq: i64,
    program: PathBuf,
    /// Environment added by the launch request.
    env: Value,
    /// Every `output` event so far, as (category, text).
    output: Vec<(String, String)>,
    /// All output received before each `stopped` event.
    output_at_stops: Vec<String>,
    /// Other events that arrived while waiting for a response.
    events: VecDeque<Value>,
    directory: TempDir,
}

fn read_message(reader: &mut BufReader<ChildStdout>) -> Result<Option<Value>> {
    let mut length = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 {
            return Ok(None);
        }
        let header = header.trim();
        if header.is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("Content-Length:") {
            length = Some(value.trim().parse::<usize>()?);
        }
    }
    let mut body = vec![0; length.context("message without Content-Length")?];
    reader.read_exact(&mut body)?;
    Ok(Some(serde_json::from_slice(&body)?))
}

impl Client {
    fn start(program: &str) -> Result<Self> {
        Self::start_named("program.pl", program)
    }

    fn start_named(name: &str, program: &str) -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().canonicalize()?.join(name);
        fs::write(&path, program)?;
        let mut child = Command::new(env!("CARGO_BIN_EXE_perl-dap"))
            .arg("--trusted-root")
            .arg(path.parent().unwrap_or(&path))
            .current_dir(directory.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take().context("no stdin")?;
        let mut stdout = BufReader::new(child.stdout.take().context("no stdout")?);
        let (sender, messages) = channel();
        let (hold, held) = channel::<()>();
        thread::spawn(move || {
            while let Ok(Some(message)) = read_message(&mut stdout) {
                // A client that asked to pause stops reading after `launch`.
                let paused = message["command"] == "configurationDone";
                if sender.send(message).is_err() {
                    break;
                }
                if paused {
                    let _ = held.recv();
                }
            }
        });
        let mut client = Self {
            child,
            stdin,
            messages,
            hold: Some(hold),
            seq: 0,
            program: path,
            env: json!({}),
            output: Vec::new(),
            output_at_stops: Vec::new(),
            events: VecDeque::new(),
            directory,
        };
        client.request("initialize", json!({ "adapterID": "perl-dap" }))?;
        Ok(client)
    }

    fn run(&mut self, breakpoint_lines: &[u64]) -> Result<()> {
        self.hold = None;
        self.run_held(breakpoint_lines)
    }

    /// Start the program, and read nothing more until `hold` is dropped.
    fn run_held(&mut self, breakpoint_lines: &[u64]) -> Result<()> {
        let program = self.program.clone();
        // The interpreter that `skip_without_perl` checked.
        let perl = common::resolve_launch_perl_path()
            .map_err(|reason| anyhow!("{reason}"))?
            .context("perl disappeared")?;
        self.request(
            "launch",
            json!({
                "program": program, "cwd": self.directory.path(), "stopOnEntry": false,
                "env": self.env, "perlPath": perl.to_string_lossy()
            }),
        )?;
        let lines: Vec<_> = breakpoint_lines.iter().map(|line| json!({ "line": line })).collect();
        self.request(
            "setBreakpoints",
            json!({ "source": { "path": program }, "breakpoints": lines }),
        )?;
        self.request("configurationDone", json!({}))?;
        Ok(())
    }

    fn next_message(&mut self) -> Result<Value> {
        let message = self
            .messages
            .recv_timeout(MESSAGE_TIMEOUT)
            .map_err(|error| anyhow!("{error}; output so far: {:?}", self.output))?;
        if message["event"] == "output" {
            let text = |key: &str| message["body"][key].as_str().unwrap_or_default().to_string();
            self.output.push((text("category"), text("output")));
        } else if message["event"] == "stopped" {
            self.output_at_stops.push(self.all_text());
        }
        Ok(message)
    }

    fn request(&mut self, command: &str, arguments: Value) -> Result<Value> {
        self.seq += 1;
        let request = json!({
            "seq": self.seq, "type": "request", "command": command, "arguments": arguments
        })
        .to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{request}", request.len())?;
        self.stdin.flush()?;
        loop {
            let message = self.next_message()?;
            if message["type"] == "response" && message["request_seq"] == self.seq {
                if message["success"] != true {
                    bail!("{command} failed: {message}");
                }
                return Ok(message["body"].clone());
            }
            // The program can stop or end before the reply to `continue`.
            if message["type"] == "event" && message["event"] != "output" {
                self.events.push_back(message);
            }
        }
    }

    fn wait_event(&mut self, event: &str) -> Result<Value> {
        loop {
            let message = match self.events.pop_front() {
                Some(message) => message,
                None => self.next_message()?,
            };
            if message["event"] == event {
                return Ok(message["body"].clone());
            }
            if message["event"] == "terminated" {
                bail!("terminated before {event}; output: {:?}", self.output);
            }
        }
    }

    fn text(&self, category: &str) -> String {
        self.output.iter().filter(|(kind, _)| kind == category).map(|(_, text)| &**text).collect()
    }

    fn all_text(&self) -> String {
        self.output.iter().map(|(_, text)| &**text).collect()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // Closing stdin ends the adapter, which ends the program.
        self.hold = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn skip_without_perl(test: &str) -> bool {
    let missing = !perl_available();
    if missing {
        eprintln!("SKIP {test}: perl is not available");
    }
    missing
}

/// STDOUT is block-buffered on a pipe, so this also fails if output is read but
/// never flushed.
#[test]
fn output_printed_before_a_stop_arrives_before_the_stop() -> Result<()> {
    if skip_without_perl("output_printed_before_a_stop_arrives_before_the_stop") {
        return Ok(());
    }
    let mut client = Client::start(
        "print \"one\\n\";\nprint STDERR \"two\\n\";\nmy $x = 1;\nprint \"three\\n\";\n$x++;\n",
    )?;
    client.run(&[2, 3, 5])?;
    for _ in 0..3 {
        let thread = client.wait_event("stopped")?["threadId"].clone();
        client.request("continue", json!({ "threadId": thread }))?;
    }
    client.wait_event("terminated")?;

    assert_eq!(client.output_at_stops, ["one\n", "one\ntwo\n", "one\ntwo\nthree\n"]);
    assert_eq!(client.text("stdout"), "one\nthree\n");
    assert_eq!(client.text("stderr"), "two\n");
    Ok(())
}

#[test]
fn output_just_before_exit_arrives_before_terminated() -> Result<()> {
    if skip_without_perl("output_just_before_exit_arrives_before_terminated") {
        return Ok(());
    }
    // No newline, buffering switched back on, and an explicit exit.
    for ending in ["", "exit 3;\n", "die \"boom\\n\";\n"] {
        let mut client =
            Client::start(&format!("$| = 0;\nprint 'caf\u{e9} last words';\n{ending}"))?;
        client.run(&[])?;
        client.wait_event("terminated")?;
        assert_eq!(client.text("stdout"), "caf\u{e9} last words", "ending {ending:?}");
        assert_eq!(client.text("stderr").contains("boom"), ending.contains("boom"));
    }
    Ok(())
}

/// The debugger waits at a prompt after the program ends, so neither pipe closes.
#[test]
fn an_unfinished_character_at_the_end_is_not_lost() -> Result<()> {
    if skip_without_perl("an_unfinished_character_at_the_end_is_not_lost") {
        return Ok(());
    }
    let mut client =
        Client::start("print 'out', pack('C', 0xc3);\nprint STDERR 'err', pack('C', 0xe9);\n")?;
    client.run(&[])?;
    client.wait_event("terminated")?;
    assert_eq!(client.text("stdout"), "out\u{fffd}");
    assert_eq!(client.text("stderr"), "err\u{fffd}");
    Ok(())
}

/// Reading the stack answers a prompt, and the end message follows it on its line.
#[test]
fn an_unfinished_character_after_a_viewed_stop_is_not_lost() -> Result<()> {
    if skip_without_perl("an_unfinished_character_after_a_viewed_stop_is_not_lost") {
        return Ok(());
    }
    let mut client = Client::start("my $x = 1;\nprint STDERR 'err', pack('C', 0xe9);\n")?;
    client.run(&[2])?;
    client.wait_event("stopped")?;
    let stack = client.request("stackTrace", json!({"threadId": 1}))?;
    let frame = stack["stackFrames"][0]["id"].clone();
    client.request("scopes", json!({"frameId": frame}))?;
    client.request("evaluate", json!({"expression": "$x", "frameId": frame}))?;
    client.request("continue", json!({"threadId": 1}))?;
    client.wait_event("terminated")?;
    assert_eq!(client.text("stderr"), "err\u{fffd}");
    Ok(())
}

#[test]
fn a_program_named_like_a_debugger_file_keeps_its_warnings() -> Result<()> {
    if skip_without_perl("a_program_named_like_a_debugger_file_keeps_its_warnings") {
        return Ok(());
    }
    for name in ["perl5db.pl", "dumpvar.pl", "my_dumpvar.pl"] {
        let mut client =
            Client::start_named(name, "warn \"mine\\n\";\neval 'warn \"eval\\n\"';\n")?;
        client.run(&[])?;
        client.wait_event("terminated")?;
        assert_eq!(client.text("stderr"), "mine\neval\n", "{name}");
    }
    Ok(())
}

/// 200,000 bytes is well past a pipe plus Perl's own buffer.
#[test]
fn a_program_that_prints_a_lot_finishes() -> Result<()> {
    if skip_without_perl("a_program_that_prints_a_lot_finishes") {
        return Ok(());
    }
    let mut client = Client::start("print 'x' x 200_000;\nmy $x = 1;\n")?;
    client.run(&[])?;
    client.wait_event("terminated")?;
    assert_eq!(client.text("stdout"), "x".repeat(200_000));
    Ok(())
}

#[test]
fn the_console_shows_only_what_the_program_printed() -> Result<()> {
    if skip_without_perl("the_console_shows_only_what_the_program_printed") {
        return Ok(());
    }
    let mut client = Client::start(concat!(
        "use strict; use warnings;\n",
        "our @list = (1, 2);\n",
        "sub add {\n",
        "    my ($a1, $b1) = @_;\n",
        "    return $a1 + $b1;\n",
        "}\n",
        "my $sum = add(1, 2);\n",
        // Text shaped like the debugger's own, on the debugger's own pipe.
        "print STDERR \"DB<1> \\nmain::(x.pl:3):\\t1;\\nDAP_BEGIN_1\\n  DB<2> \";\n",
        "warn \"careful\";\n",
        "print \"sum=$sum\\n\";\n",
    ))?;
    client.run(&[5])?;
    let thread = client.wait_event("stopped")?["threadId"].clone();
    let frames = client.request("stackTrace", json!({ "threadId": thread }))?;
    let frame = frames["stackFrames"][0]["id"].clone();
    let scopes = client.request("scopes", json!({ "frameId": frame }))?;
    for scope in scopes["scopes"].as_array().context("no scopes")? {
        client
            .request("variables", json!({ "variablesReference": scope["variablesReference"] }))?;
    }
    let value = client.request(
        "evaluate",
        json!({ "expression": "$a1 + 1", "frameId": frame, "context": "watch" }),
    )?;
    assert_eq!(value["result"], "2");
    client.request("stepOut", json!({ "threadId": thread }))?;
    client.wait_event("stopped")?;
    assert_eq!(client.all_text(), "", "the program has printed nothing yet");

    client.request("continue", json!({ "threadId": thread }))?;
    client.wait_event("terminated")?;
    assert_eq!(client.text("stdout"), "sum=3\n");
    let place = format!("at {} line 9.\n", client.program.display());
    assert_eq!(
        client.text("stderr"),
        format!("DB<1> \nmain::(x.pl:3):\t1;\nDAP_BEGIN_1\n  DB<2> careful {place}")
    );
    Ok(())
}

/// perl5db would add a stack trace to these. The stop must not depend on it.
#[test]
fn a_death_or_warning_stops_and_shows_only_its_own_message() -> Result<()> {
    if skip_without_perl("a_death_or_warning_stops_and_shows_only_its_own_message") {
        return Ok(());
    }
    // (filter, program, line of the stop, message; PLACE is the program's path)
    let programs = [
        ("die", "my $x = 1;\ndie \"stopped\";\n", Some(2), "stopped at PLACE line 2.\n"),
        ("die", "sub f { die \"no line\\n\" }\nf();\n", Some(1), "no line\n"),
        ("die", "use Carp;\nsub f { croak 'bad call' }\nf();\n", Some(2), CROAKED),
        ("die", "my $x = 1;\nwarn 'careful';\n", None, "careful at PLACE line 2.\n"),
        ("die", "eval { die 'caught' };\nprint STDERR \"died at x line 1.\\n\";\n", None, DIED),
        ("warn", "my $x = 1;\nwarn \"careful\\n\";\n", Some(2), "careful\n"),
        (
            "warn",
            "package O; use overload '\"\"' => sub { 'list' };\nwarn bless [];\n",
            Some(2),
            LIST,
        ),
        ("warn", "print STDERR \"a at x line 1.\\n\";\n", None, "a at x line 1.\n"),
    ];
    const CROAKED: &str = "bad call at PLACE line 2.\n\tmain::f() called at PLACE line 3\n";
    const LIST: &str = "list at PLACE line 2.\n";
    const DIED: &str = "died at x line 1.\n";
    for (filter, source, line, message) in programs {
        let mut client = Client::start(source)?;
        client.request("setExceptionBreakpoints", json!({ "filters": [filter] }))?;
        client.run(&[])?;
        let message = message.replace("PLACE", &client.program.display().to_string());
        if let Some(line) = line {
            let stop = client.wait_event("stopped").context(source)?;
            assert_eq!(stop["reason"], "exception", "{source}");
            let thread = stop["threadId"].clone();
            let info = client.request("exceptionInfo", json!({ "threadId": thread }))?;
            assert_eq!(info["description"], message.trim_end(), "{source}");
            let stack = client.request("stackTrace", json!({ "threadId": thread }))?;
            // `croak` dies in Carp, below the program's own call.
            let frames = stack["stackFrames"].as_array().context("no stackFrames")?;
            let own = frames.iter().find(|frame| frame["source"]["name"] != "Carp.pm");
            assert_eq!(own.context("no program frame")?["line"], line, "{source}");
            client.request("continue", json!({ "threadId": thread }))?;
        }
        client.wait_event("terminated")?;
        assert_eq!(client.text("stderr"), message, "{source}");
        // Perl prints the message of a `die` once the program goes on dying.
        let shown = if filter == "die" { String::new() } else { message.clone() };
        let stops: Vec<_> = line.iter().map(|_| shown.clone()).collect();
        assert_eq!(client.output_at_stops, stops, "{source}");
    }
    Ok(())
}

/// The program's `$\\` must not end up in the debugger's own text, where it
/// would hide the prompt that follows.
#[test]
fn a_program_that_changes_the_output_separators_still_stops_and_ends() -> Result<()> {
    if skip_without_perl("a_program_that_changes_the_output_separators_still_stops_and_ends") {
        return Ok(());
    }
    let mut client =
        Client::start("$\\ = '!'; $, = '-';\nwarn \"a\\n\";\nprint 'b', 'c';\ndie \"d\\n\";\n")?;
    client.request("setExceptionBreakpoints", json!({ "filters": ["die"] }))?;
    client.run(&[3])?;
    for reason in ["breakpoint", "exception"] {
        let stop = client.wait_event("stopped")?;
        assert_eq!(stop["reason"], reason);
        client.request("continue", json!({ "threadId": stop["threadId"] }))?;
    }
    client.wait_event("terminated")?;
    assert_eq!(client.text("stdout"), "b-c!");
    assert_eq!(client.text("stderr"), "a\nd\n");
    Ok(())
}

/// Before perl5db opens its own output it complains on STDERR, as it does on
/// Windows without a console. This stand-in complains, then loads perl5db.
#[test]
fn what_the_debugger_says_while_loading_stays_hidden() -> Result<()> {
    if skip_without_perl("what_the_debugger_says_while_loading_stays_hidden") {
        return Ok(());
    }
    let mut client = Client::start("print STDERR \"mine\\n\";\n")?;
    let library = client.directory.path().join("lib");
    fs::create_dir(&library)?;
    fs::write(
        library.join("perl5db.pl"),
        "print STDERR \"no console\\n\"; print \"loading\\n\";\n\
         shift @INC; delete $INC{'perl5db.pl'}; require 'perl5db.pl';\n",
    )?;
    client.env = json!({ "PERL5LIB": library });
    client.run(&[])?;
    client.wait_event("terminated")?;
    assert_eq!(client.text("stdout"), "loading\n", "the stand-in was not loaded");
    assert_eq!(client.text("stderr"), "mine\n");
    Ok(())
}

/// A client that stops reading must hold the program up, not fill the
/// adapter's memory, and must lose nothing once it reads again.
#[test]
fn a_slow_client_holds_the_program_and_loses_nothing() -> Result<()> {
    if skip_without_perl("a_slow_client_holds_the_program_and_loses_nothing") {
        return Ok(());
    }
    const LINES: usize = 80_000;
    let mut client = Client::start(&format!(
        "print sprintf('%099d', $_), \"\\n\" for 1 .. {LINES};\nopen my $f, '>', 'done';\n"
    ))?;
    let done = client.directory.path().join("done");
    client.run_held(&[])?;
    thread::sleep(Duration::from_millis(1500));
    assert!(!done.exists(), "8 MB was accepted with nobody reading it");

    client.hold = None;
    client.wait_event("terminated")?;
    assert!(done.exists());
    let stdout = client.text("stdout");
    let lines: Vec<_> = stdout.lines().collect();
    assert_eq!(lines.len(), LINES);
    assert!(lines.iter().zip(1..).all(|(line, n)| line.parse() == Ok(n)), "lines out of order");
    Ok(())
}
