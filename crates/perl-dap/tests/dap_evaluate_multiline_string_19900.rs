//! Watching a string that holds a newline shows the whole value (#19900).
//!
//! perl5db's dumper writes such a string across several lines, and evaluate
//! used to show only its last fragment (`'` for `"ab\ncd\n"`). This drives
//! the built `perl-dap` binary over stdio against a real `perl -d`.

// Tests skip when `perl` is unavailable; the skip must be visible in CI logs.
#![allow(clippy::print_stderr)]

mod common;

use anyhow::{Context, Result, anyhow, bail};
use common::perl_available;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::Duration;

const MESSAGE_TIMEOUT: Duration = Duration::from_secs(30);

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

struct Client {
    child: Child,
    stdin: ChildStdin,
    messages: Receiver<Value>,
    seq: i64,
    /// What the program printed.
    printed: String,
}

impl Client {
    fn start(directory: &std::path::Path) -> Result<Self> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_perl-dap"))
            .arg("--trusted-root")
            .arg(directory)
            .current_dir(directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take().context("no stdin")?;
        let mut stdout = BufReader::new(child.stdout.take().context("no stdout")?);
        let (sender, messages) = channel();
        thread::spawn(move || {
            while let Ok(Some(message)) = read_message(&mut stdout) {
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        Ok(Self { child, stdin, messages, seq: 0, printed: String::new() })
    }

    /// Run `source` to `line`. Returns the innermost frame too.
    fn stopped_at(source: &str, line: i64) -> Result<(Self, Value, tempfile::TempDir)> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let program = root.join("program.pl");
        fs::write(&program, source)?;
        let mut client = Self::start(&root)?;
        client.request("initialize", json!({ "adapterID": "perl-dap" }))?;
        client
            .request("launch", json!({ "program": program, "cwd": root, "stopOnEntry": false }))?;
        client.request(
            "setBreakpoints",
            json!({ "source": { "path": program }, "breakpoints": [{ "line": line }] }),
        )?;
        client.request("configurationDone", json!({}))?;
        let thread = client.wait_for("stopped")?["threadId"].clone();
        let frames = client.request("stackTrace", json!({ "threadId": thread }))?;
        let frame = frames["stackFrames"][0]["id"].clone();
        Ok((client, frame, directory))
    }

    fn watch(&mut self, frame: &Value, expression: &str) -> Result<String> {
        let body = self.request(
            "evaluate",
            json!({ "expression": expression, "frameId": frame, "context": "watch" }),
        )?;
        Ok(body["result"].as_str().unwrap_or_default().to_string())
    }

    /// Continue to the end. Returns what the program printed.
    fn finish(mut self) -> Result<String> {
        self.request("continue", json!({ "threadId": 1 }))?;
        self.wait_for("terminated")?;
        Ok(self.printed.clone())
    }

    /// The next message, keeping what the program printed.
    fn next_message(&mut self) -> Result<Value> {
        let message = self.messages.recv_timeout(MESSAGE_TIMEOUT).map_err(|e| anyhow!("{e}"))?;
        if message["event"] == "output" && message["body"]["category"] == "stdout" {
            self.printed.push_str(message["body"]["output"].as_str().unwrap_or_default());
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
        }
    }

    fn wait_for(&mut self, event: &str) -> Result<Value> {
        loop {
            let message = self.next_message()?;
            if message["event"] == event {
                return Ok(message["body"].clone());
            }
            if message["event"] == "terminated" {
                bail!("terminated before {event}");
            }
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn watching_a_string_with_newlines_shows_the_whole_value() -> Result<()> {
    if !perl_available() {
        eprintln!(
            "SKIP watching_a_string_with_newlines_shows_the_whole_value: perl is not available"
        );
        return Ok(());
    }
    let source = "my $v = \"ab\\ncd\\n\";\nmy $nl = \"\\n\\n\";\nmy $plain = 'it\\'s';\nmy @l = (1, \"x\\ny\");\nmy $z = 1;\n";
    let (mut client, frame, _directory) = Client::stopped_at(source, 5)?;
    let mut evaluate = |expression: &str, context: &str| -> Result<String> {
        // Only the REPL lines that change the dumper's settings need this.
        let body = client.request(
            "evaluate",
            json!({
                "expression": expression, "frameId": frame, "context": context,
                "allowSideEffects": expression.starts_with("$dumpvar::"),
            }),
        )?;
        Ok(body["result"].as_str().unwrap_or_default().to_string())
    };
    for context in ["watch", "repl"] {
        assert_eq!(evaluate("$v", context)?, r#""ab\ncd\n""#, "{context}");
        assert_eq!(evaluate("\"p\\nq\"", context)?, r#""p\nq""#, "{context}");
        assert_eq!(evaluate("$nl", context)?, r#""\n\n""#, "{context}");
        assert_eq!(evaluate("$plain", context)?, r"'it\'s'", "{context}");
        assert_eq!(evaluate("@l", context)?, r#"(1, "x\ny")"#, "{context}");
        assert_eq!(evaluate("length $v", context)?, "6", "{context}");
    }
    // `o quote='` switches the dumper to `unctrl`, which would write `^J`.
    evaluate("$dumpvar::unctrl = 'unctrl'", "repl")?;
    assert_eq!(evaluate("$v", "watch")?, r#""ab\ncd\n""#, "unctrl mode");
    // A setting the user changes on purpose is kept, not reverted.
    evaluate("$dumpvar::tick = q(')", "repl")?;
    assert_eq!(evaluate("$DB::dap_saved_tick", "watch")?, r"'\''", "user's tick is kept");
    assert_eq!(evaluate("$DB::dap_saved_unctrl", "watch")?, "'unctrl'", "user's unctrl is kept");
    Ok(())
}

/// A failing watch is no failure of the program, so its handler stays out.
#[test]
fn a_failing_watch_does_not_call_the_programs_die_handler() -> Result<()> {
    if !perl_available() {
        eprintln!("SKIP a_failing_watch_does_not_call_the_programs_die_handler: no perl");
        return Ok(());
    }
    let source = "\
$SIG{__DIE__} = sub { print \"handler: @_\"; exit 3 };
my $none;
print \"end\\n\";
die \"real\\n\";
";
    let (mut client, frame, _directory) = Client::stopped_at(source, 3)?;
    let error = client.watch(&frame, "$none->name").err().context("the watch must fail")?;
    assert!(error.to_string().contains("undefined value"), "{error}");
    assert_eq!(client.watch(&frame, "1 + 1")?, "2");
    // The handler is back for the program's own failure.
    assert_eq!(client.finish()?.replace("\r\n", "\n"), "end\nhandler: real\n");
    Ok(())
}

/// `$,` and `$\` belong to what the program prints, not to the debugger.
#[test]
fn watching_works_while_the_program_sets_output_separators() -> Result<()> {
    if !perl_available() {
        eprintln!("SKIP watching_works_while_the_program_sets_output_separators: no perl");
        return Ok(());
    }
    for separator in ["n", "!\\n"] {
        let source = format!("$, = '-'; $\\ = \"{separator}\";\nmy @l = (1, 2);\nprint @l;\n");
        let (mut client, frame, _directory) = Client::stopped_at(&source, 3)?;
        let scopes = client.request("scopes", json!({ "frameId": frame }))?;
        for scope in scopes["scopes"].as_array().context("no scopes")? {
            client.request(
                "variables",
                json!({ "variablesReference": scope["variablesReference"] }),
            )?;
        }
        assert_eq!(client.watch(&frame, "@l")?, "(1, 2)", "{separator}");
        assert_eq!(client.watch(&frame, "$l[1]")?, "2", "{separator}");
        let expected = format!("1-2{}", separator.replace("\\n", "\n"));
        assert_eq!(client.finish()?.replace("\r\n", "\n"), expected);
    }
    Ok(())
}
