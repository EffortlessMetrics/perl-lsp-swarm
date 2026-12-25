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
        Ok(Self { child, stdin, messages, seq: 0 })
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
            let message =
                self.messages.recv_timeout(MESSAGE_TIMEOUT).map_err(|e| anyhow!("{e}"))?;
            if message["type"] == "response" && message["request_seq"] == self.seq {
                if message["success"] != true {
                    bail!("{command} failed: {message}");
                }
                return Ok(message["body"].clone());
            }
        }
    }

    fn wait_stopped(&mut self) -> Result<Value> {
        loop {
            let message =
                self.messages.recv_timeout(MESSAGE_TIMEOUT).map_err(|e| anyhow!("{e}"))?;
            if message["event"] == "stopped" {
                return Ok(message["body"].clone());
            }
            if message["event"] == "terminated" {
                bail!("terminated before stopping");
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
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let program = root.join("program.pl");
    fs::write(
        &program,
        "my $v = \"ab\\ncd\\n\";\nmy $nl = \"\\n\\n\";\nmy $plain = 'it\\'s';\nmy @l = (1, \"x\\ny\");\nmy $z = 1;\n",
    )?;
    let mut client = Client::start(&root)?;
    client.request("initialize", json!({ "adapterID": "perl-dap" }))?;
    client.request("launch", json!({ "program": program, "cwd": root, "stopOnEntry": false }))?;
    client.request(
        "setBreakpoints",
        json!({ "source": { "path": program }, "breakpoints": [{ "line": 5 }] }),
    )?;
    client.request("configurationDone", json!({}))?;
    let thread = client.wait_stopped()?["threadId"].clone();
    let frames = client.request("stackTrace", json!({ "threadId": thread }))?;
    let frame = frames["stackFrames"][0]["id"].clone();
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
