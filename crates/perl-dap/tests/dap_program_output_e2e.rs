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
        let directory = tempfile::tempdir()?;
        let path = directory.path().canonicalize()?.join("program.pl");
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
        self.request(
            "launch",
            json!({
                "program": program, "cwd": self.directory.path(), "stopOnEntry": false,
                "env": self.env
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

/// What the program prints on STDOUT without a debugger and without input.
fn plain_stdout(source: &str) -> Result<String> {
    let directory = TempDir::new()?;
    let program = directory.path().join("plain.pl");
    fs::write(&program, source)?;
    let output = Command::new("perl").arg(&program).stdin(Stdio::null()).output()?;
    Ok(String::from_utf8(output.stdout)?.replace("\r\n", "\n"))
}

/// The program's STDIN once carried the debugger's commands, so a read took a
/// command or waited forever (#19931).
#[test]
fn a_program_that_reads_its_input_gets_end_of_file() -> Result<()> {
    if skip_without_perl("a_program_that_reads_its_input_gets_end_of_file") {
        return Ok(());
    }
    const READ: &str = "print defined(<STDIN>) ? 'line' : 'end of file', \"\\n\";\n";
    let child =
        format!("my $p = fork; if (!$p) {{ {READ} exit 3 }}\nwaitpid $p, 0; print $? >> 8;\n");
    // (program, is told that it has no input)
    let programs = [
        (READ, true),
        ("my @lines = <>; print scalar(@lines), \"\\n\";\n", true),
        ("@ARGV = ($0); print scalar(() = <>), \"\\n\"; print <STDIN>;\n", true),
        ("print sysread(STDIN, my $b, 9), eof(STDIN) ? 'end' : 'more', \"\\n\";\n", true),
        ("print -t STDIN ? 'terminal' : 'no terminal', \"\\n\";\n", false),
        (&child, true),
        ("system $^X, '-e', 'exit(defined(readline STDIN) ? 1 : 2)'; print $? >> 8;\n", true),
        ("print \"no input\\n\";\n", false),
    ];
    for (source, is_told) in programs {
        let mut client = Client::start(source)?;
        client.run(&[])?;
        client.wait_event("terminated").context(source.to_string())?;
        assert_eq!(client.text("stdout"), plain_stdout(source)?, "{source}");
        assert_eq!(client.text("stderr"), "", "{source}");
        let notices = client.text("console").matches("gets end of file").count();
        assert_eq!(notices, usize::from(is_told), "{source}");
    }
    Ok(())
}

/// Reading input must leave the debugger's commands alone.
#[test]
fn the_debugger_still_answers_after_the_program_reads_its_input() -> Result<()> {
    if skip_without_perl("the_debugger_still_answers_after_the_program_reads_its_input") {
        return Ok(());
    }
    let mut client = Client::start(
        "my $n = 0;\nmy @lines = <STDIN>;\n$n = 1 + @lines;\nclose STDIN;\n$n++;\nprint \"n $n\\n\";\n",
    )?;
    client.run(&[1, 6])?;
    let mut lines = Vec::new();
    for command in ["next", "next", "continue", "continue"] {
        let thread = client.wait_event("stopped")?["threadId"].clone();
        let stack = client.request("stackTrace", json!({ "threadId": thread }))?;
        lines.push(stack["stackFrames"][0]["line"].as_u64());
        client.request(command, json!({ "threadId": thread }))?;
    }
    client.wait_event("terminated")?;
    assert_eq!(lines, [Some(1), Some(2), Some(3), Some(6)]);
    assert_eq!(client.text("stdout"), "n 2\n");
    Ok(())
}

/// A forked child inherits the debugger. It must run and exit as it would
/// without one, while the parent stays the program being debugged.
mod forked_children {
    use super::*;

    /// Run `source` without breakpoints and return its STDOUT and STDERR.
    fn run_to_end(source: &str) -> Result<(String, String)> {
        let mut client = Client::start(source)?;
        client.run(&[])?;
        client.wait_event("terminated")?;
        Ok((client.text("stdout"), client.text("stderr")))
    }

    #[test]
    fn the_parent_goes_on_after_a_child_ends() -> Result<()> {
        if skip_without_perl("the_parent_goes_on_after_a_child_ends") {
            return Ok(());
        }
        let programs = [
            (
                "exit",
                "my $p = fork; if (!$p) { print \"child\\n\"; exit 3 }\n\
                 waitpid $p, 0; print 'status ', $? >> 8, \"\\n\";\n",
                "child\nstatus 3\n",
            ),
            (
                "end of file",
                "my $p = fork; waitpid $p, 0 if $p;\n\
                 END { print $p ? 'parent' : 'child', \"\\n\" }\n",
                "child\nparent\n",
            ),
            (
                "nested",
                "my $p = fork;\n\
                 if (!$p) { my $q = fork; exit 4 if !$q; waitpid $q, 0; exit 1 + ($? >> 8) }\n\
                 waitpid $p, 0; print 'status ', $? >> 8, \"\\n\";\n",
                "status 5\n",
            ),
            (
                "read from child",
                "my $p = open(my $f, '-|'); if (!$p) { print \"hi\\n\"; exit 0 }\n\
                 print 'got ', <$f>; close $f; print \"end\\n\";\n",
                "got hi\nend\n",
            ),
            (
                "write to child",
                "my $p = open(my $f, '|-'); if (!$p) { print 'child got ', <STDIN>; exit 0 }\n\
                 print $f \"hi\\n\"; close $f; print \"end\\n\";\n",
                "child got hi\nend\n",
            ),
            (
                "worker pool",
                "my @p; for my $n (1 .. 3) { my $p = fork; exit $n if !$p; push @p, $p }\n\
                 my $sum = 0; for (@p) { waitpid $_, 0; $sum += $? >> 8 } print \"sum $sum\\n\";\n",
                "sum 6\n",
            ),
            (
                "system",
                "system 'echo child'; system $^X, '-e', 'exit 2';\n\
                 print 'status ', $? >> 8, \"\\n\";\n",
                "child\nstatus 2\n",
            ),
        ];
        for (name, source, stdout) in programs {
            // Windows perl emulates fork with threads, but not through `open`.
            if cfg!(windows) && source.contains("open(") {
                continue;
            }
            let output = run_to_end(source).context(name)?;
            assert_eq!(output, (plain_stdout(source)?, String::new()), "{name}");
            if cfg!(unix) {
                assert_eq!(output.0, stdout, "{name}");
            }
        }
        Ok(())
    }

    #[test]
    fn breakpoints_and_steps_stop_the_parent_only() -> Result<()> {
        if skip_without_perl("breakpoints_and_steps_stop_the_parent_only") {
            return Ok(());
        }
        let mut client = Client::start(
            "my $x = 1;\nmy $p = fork;\nif (!$p) {\n  for my $n (1 .. 2) {\n    \
             print \"child $n\\n\";\n  }\n  exit 0;\n}\nwaitpid $p, 0;\nprint \"parent\\n\";\n",
        )?;
        client.run(&[2, 5, 10])?;
        let mut lines = Vec::new();
        for command in ["next", "next", "continue", "continue"] {
            let thread = client.wait_event("stopped")?["threadId"].clone();
            let stack = client.request("stackTrace", json!({ "threadId": thread }))?;
            lines.push(stack["stackFrames"][0]["line"].as_u64());
            client.request(command, json!({ "threadId": thread }))?;
        }
        client.wait_event("terminated")?;

        assert_eq!(lines, [Some(2), Some(3), Some(9), Some(10)]);
        assert_eq!(client.text("stdout"), "child 1\nchild 2\nparent\n");
        Ok(())
    }

    /// A file loaded after the child left the debugger must not arm its
    /// breakpoints there.
    #[test]
    fn a_breakpoint_in_a_module_only_the_child_loads_does_not_stop() -> Result<()> {
        if skip_without_perl("a_breakpoint_in_a_module_only_the_child_loads_does_not_stop") {
            return Ok(());
        }
        let mut client = Client::start(
            "my $p = fork;\nif (!$p) {\n  $DB::single = 1;\n  print \"child\\n\";\n  \
             require './Mod.pm';\n  exit 3;\n}\nwaitpid $p, 0;\nprint 'status ', $? >> 8, \"\\n\";\n",
        )?;
        let module = client.directory.path().join("Mod.pm");
        fs::write(&module, "package Mod;\nprint \"loaded\\n\";\n1;\n")?;
        client.request(
            "setBreakpoints",
            json!({ "source": { "path": module }, "breakpoints": [{ "line": 2 }] }),
        )?;
        client.run(&[])?;
        client.wait_event("terminated")?;

        assert!(client.output_at_stops.is_empty(), "stopped for a child: {:?}", client.output);
        assert_eq!(client.text("stdout"), "child\nloaded\nstatus 3\n");
        Ok(())
    }

    /// The session follows the launched program, so it ends with that program
    /// and reports its exit code, not the child's.
    #[cfg(unix)]
    #[test]
    fn a_child_that_outlives_the_parent_does_not_hold_the_session() -> Result<()> {
        if skip_without_perl("a_child_that_outlives_the_parent_does_not_hold_the_session") {
            return Ok(());
        }
        let mut client = Client::start(
            "my $p = fork; if ($p) { print \"parent\\n\"; exit 3 }\n\
             sleep 1 until -e 'go'; open my $f, '>', 'done'; exit 5;\n",
        )?;
        let directory = client.directory.path().to_path_buf();
        client.run(&[])?;
        assert_eq!(client.wait_event("exited")?["exitCode"], 3);
        client.wait_event("terminated")?;
        assert_eq!(client.text("stdout"), "parent\n");

        // The child has been waiting all along, and still runs to its end.
        assert!(!directory.join("done").exists());
        fs::write(directory.join("go"), "")?;
        let deadline = std::time::Instant::now() + MESSAGE_TIMEOUT;
        while !directory.join("done").exists() {
            assert!(std::time::Instant::now() < deadline, "the child did not go on");
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    /// A child's `die` ends the child, so it is not a stop in the program.
    #[test]
    fn a_child_that_dies_only_ends_itself() -> Result<()> {
        if skip_without_perl("a_child_that_dies_only_ends_itself") {
            return Ok(());
        }
        let mut client = Client::start(
            "my $p = fork; if (!$p) { warn \"careful\\n\"; die \"bad\\n\" }\n\
             waitpid $p, 0; print 'status ', $? >> 8, \"\\n\";\n",
        )?;
        client.request("setExceptionBreakpoints", json!({ "filters": ["die", "warn"] }))?;
        client.run(&[])?;
        client.wait_event("terminated")?;

        assert!(client.output_at_stops.is_empty(), "stopped for a child: {:?}", client.output);
        assert_eq!(client.text("stdout"), "status 255\n");
        assert_eq!(client.text("stderr"), "careful\nbad\n");
        Ok(())
    }

    /// The adapter pauses the program with SIGINT; in a child it is only a
    /// signal.
    #[cfg(unix)]
    #[test]
    fn an_interrupt_still_ends_a_child() -> Result<()> {
        if skip_without_perl("an_interrupt_still_ends_a_child") {
            return Ok(());
        }
        let mut client = Client::start(
            "pipe my $r, my $w; my $p = fork;\n\
             if (!$p) { syswrite $w, 'x'; sleep 20; print \"survived\\n\"; exit 0 }\n\
             sysread $r, my $ready, 1; kill 'INT', $p;\n\
             waitpid $p, 0; print 'signal ', $? & 127, \"\\n\";\n",
        )?;
        client.run(&[])?;
        client.wait_event("terminated")?;

        assert_eq!(client.text("stdout"), "signal 2\n");
        Ok(())
    }
}
