//! Breakpoints in files other than the launched program (#1742), against a real
//! `perl -d`.

#![expect(
    clippy::print_stderr,
    reason = "Integration-test diagnostic and skip output; tracing is not the harness logger."
)]
use perl_dap::debug_adapter::DapMessageWithEpoch;
use perl_dap::{DapMessage, DebugAdapter};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::{Duration, Instant};
use tempfile::TempDir;

mod common;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// Line 2 runs while the file loads, lines 5 and 6 when `twice` is called.
const MODULE: &str = "\
package My::Mod;
our $loaded = 1;
sub twice {
    my ($v) = @_;
    my $r = $v * 2;
    return $r;
}
1;
";

struct Session {
    adapter: DebugAdapter,
    events: Receiver<DapMessageWithEpoch>,
    /// Bodies of `breakpoint` events seen so far.
    changes: Vec<Value>,
    root: PathBuf,
    _workspace: TempDir,
}

impl Session {
    /// `None` when the host has no usable debugger.
    fn new(files: &[(&str, &str)]) -> TestResult<Option<Self>> {
        if common::debuggee_perl_or_typed_skip("dap_module_breakpoints_e2e").is_none() {
            eprintln!("Skipping module breakpoint e2e - perl is not available");
            return Ok(None);
        }
        let workspace = tempfile::Builder::new().prefix("module bp ").tempdir()?;
        let root = workspace.path().to_path_buf();
        for (name, text) in files {
            let path = root.join(name);
            fs::create_dir_all(path.parent().ok_or("no parent")?)?;
            fs::write(path, text)?;
        }
        let mut adapter = DebugAdapter::new();
        let (sender, events) = sync_channel(4096);
        adapter.set_event_sender(sender);
        common::install_unbounded_test_authority(&adapter);
        let mut session =
            Self { adapter, events, changes: Vec::new(), root, _workspace: workspace };
        session.request("initialize", json!({}))?;
        Ok(Some(session))
    }

    fn request(&mut self, command: &str, arguments: Value) -> TestResult<Value> {
        match self.adapter.handle_request(1, command, Some(arguments)) {
            DapMessage::Response { success: true, body, .. } => Ok(body.unwrap_or_default()),
            other => Err(format!("`{command}` failed: {other:?}").into()),
        }
    }

    fn launch(&mut self) -> TestResult {
        let perl = common::resolve_launch_perl_path()?
            .ok_or("the availability gate resolved no launch interpreter")?;
        let arguments = json!({
            "program": self.root.join("main.pl"),
            "cwd": self.root,
            "stopOnEntry": false,
            "perlPath": perl.to_string_lossy(),
        });
        self.request("launch", arguments).map(|_| ())
    }

    fn set(&mut self, file: &str, lines: &[i64]) -> TestResult<Vec<Value>> {
        let lines: Vec<_> = lines.iter().map(|line| json!({ "line": line })).collect();
        let source = json!({ "path": self.root.join(file) });
        let body =
            self.request("setBreakpoints", json!({ "source": source, "breakpoints": lines }))?;
        Ok(body["breakpoints"].as_array().ok_or("no breakpoints")?.clone())
    }

    fn run(&mut self) -> TestResult {
        self.request("configurationDone", json!({})).map(|_| ())
    }

    /// Wait until the program has made its `ready` file.
    fn await_ready(&self) -> TestResult {
        let ready = self.root.join("ready");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !ready.exists() {
            if Instant::now() > deadline {
                return Err("the program never started".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    fn resume(&mut self, command: &str) -> TestResult {
        let thread = self.request("threads", json!({}))?["threads"][0]["id"].clone();
        self.request(command, json!({ "threadId": thread })).map(|_| ())
    }

    /// The next `stopped` or `terminated` event.
    fn next_state(&mut self) -> TestResult<(String, Value)> {
        loop {
            let (message, _) = self
                .events
                .recv_timeout(Duration::from_secs(30))
                .map_err(|error| format!("{error}; breakpoint events: {:?}", self.changes))?;
            let DapMessage::Event { event, body, .. } = message else { continue };
            match event.as_str() {
                "breakpoint" => self.changes.extend(body),
                "stopped" | "terminated" => return Ok((event, body.unwrap_or_default())),
                _ => {}
            }
        }
    }

    /// Wait for a stop. Returns its reason and the innermost file and line.
    fn stop(&mut self) -> TestResult<(String, PathBuf, i64)> {
        let (event, body) = self.next_state()?;
        if event != "stopped" {
            return Err(format!("{event} before a stop; events: {:?}", self.changes).into());
        }
        let stack = self.request("stackTrace", json!({ "threadId": body["threadId"] }))?;
        let frame = &stack["stackFrames"][0];
        Ok((
            body["reason"].as_str().ok_or("no reason")?.to_string(),
            frame["source"]["path"].as_str().ok_or("no path")?.into(),
            frame["line"].as_i64().ok_or("no line")?,
        ))
    }

    fn assert_breakpoint_stop(&mut self, file: &str, line: i64) -> TestResult {
        let (reason, path, stopped_line) = self.stop()?;
        assert_eq!((reason.as_str(), stopped_line), ("breakpoint", line), "in {}", path.display());
        assert!(path.is_absolute(), "an editor cannot open {}", path.display());
        assert_eq!(path.canonicalize()?, self.root.join(file).canonicalize()?);
        Ok(())
    }

    fn assert_ends(&mut self) -> TestResult {
        let (event, body) = self.next_state()?;
        assert_eq!(event, "terminated", "{body}");
        Ok(())
    }

    fn disconnect(mut self) -> TestResult {
        self.request("disconnect", json!({})).map(|_| ())
    }
}

/// Reading a source to check a breakpoint must not become the program's last read.
#[test]
fn breakpoints_keep_the_programs_input_line_number() -> TestResult {
    let main = "\
use lib 'lib';
open my $in, '<', 'main.pl' or die $!;
<$in> for 1 .. 2;
require My::Mod;
my $loaded = $.;
my $warning;
local $SIG{__WARN__} = sub { $warning = shift };
$DB::single = 1;
warn 'after the stop';
open my $out, '>', 'result' or die $!;
print $out \"$loaded|$warning\";
close $out;
";
    let files = [("main.pl", main), ("lib/My/Mod.pm", MODULE)];
    let Some(mut session) = Session::new(&files)? else { return Ok(()) };
    session.launch()?;
    session.set("lib/My/Mod.pm", &[5])?;
    session.run()?;
    session.stop()?;
    assert_eq!(session.set("lib/My/Mod.pm", &[6])?[0]["verified"], true);
    session.resume("continue")?;
    session.assert_ends()?;
    let result = fs::read_to_string(session.root.join("result"))?;
    assert!(result.starts_with("2|after the stop"), "{result}");
    assert!(result.contains("<$in> line 2."), "{result}");
    session.disconnect()
}

/// Loaded before the program's first line, so the answer is immediate.
#[test]
fn breakpoint_in_a_used_module_is_verified_and_stops() -> TestResult {
    let main = "use lib 'lib';\nuse My::Mod;\nmy $x = My::Mod::twice(2);\n$x++;\n";
    let files = [("main.pl", main), ("lib/My/Mod.pm", MODULE)];
    let Some(mut session) = Session::new(&files)? else { return Ok(()) };
    session.launch()?;
    let answers = session.set("lib/My/Mod.pm", &[5])?;
    assert_eq!(answers[0]["verified"], true, "{answers:?}");
    session.run()?;
    session.assert_breakpoint_stop("lib/My/Mod.pm", 5)?;
    session.resume("next")?;
    assert_eq!(session.stop()?.2, 6);
    session.resume("continue")?;
    session.assert_ends()?;
    assert_eq!(session.changes, Vec::<Value>::new(), "nothing changed after the answer");
    session.disconnect()
}

/// Perl runs files that are not UTF-8, so their breakpoints must work too
/// (#19901). `0xE9` is a Latin-1 `é`, and is not valid UTF-8 here.
#[test]
fn breakpoints_stop_in_files_that_are_not_utf8() -> TestResult {
    let main = "\
use lib 'lib';
use My::Mod;
my $t = \"\u{e9}\";
my $x = My::Mod::twice(2); # \u{e9}
$x++;
";
    let module = MODULE.replacen("$v * 2;", "$v * 2; # \u{e9}", 1);
    let files = [("main.pl", main), ("lib/My/Mod.pm", module.as_str())];
    let Some(mut session) = Session::new(&files)? else { return Ok(()) };
    for (name, text) in files {
        let bytes = text.chars().map(u8::try_from).collect::<Result<Vec<_>, _>>()?;
        assert!(std::str::from_utf8(&bytes).is_err());
        fs::write(session.root.join(name), bytes)?;
    }
    session.launch()?;
    for (file, lines) in [("main.pl", &[3, 4][..]), ("lib/My/Mod.pm", &[5, 6])] {
        let answers = session.set(file, lines)?;
        assert!(answers.iter().all(|answer| answer["verified"] == true), "{answers:?}");
    }
    session.run()?;
    for (file, line) in [("main.pl", 3), ("main.pl", 4), ("lib/My/Mod.pm", 5), ("lib/My/Mod.pm", 6)]
    {
        session.assert_breakpoint_stop(file, line)?;
        session.resume("continue")?;
    }
    session.assert_ends()?;
    let path = session.root.join("lib/My/Mod.pm");
    let source = session.request("source", json!({ "source": { "path": path } }))?;
    assert_eq!(source["content"], module);
    session.disconnect()
}

/// Every way Perl loads a file by name while the program runs.
#[test]
fn breakpoint_waits_for_the_module_and_reports_once_when_it_loads() -> TestResult {
    for (load, line) in [
        ("require My::Mod;", 5),
        // Runs while the module loads, before `require` returns.
        ("require My::Mod;", 2),
        ("eval 'use My::Mod; 1' or die $@;", 5),
        ("my $file = 'My/Mod.pm'; eval { require $file; 1 } or die $@;", 5),
        // The relative @INC entry means something else after this.
        ("require My::Mod; chdir '/';", 5),
    ] {
        let main = format!("use lib 'lib';\nmy $x = 1;\n{load}\n$x = My::Mod::twice(2);\n$x++;\n");
        let files = [("main.pl", main.as_str()), ("lib/My/Mod.pm", MODULE)];
        let Some(mut session) = Session::new(&files)? else { return Ok(()) };
        session.launch()?;
        let answer = session.set("lib/My/Mod.pm", &[line])?.remove(0);
        assert_eq!(answer["verified"], false, "{load}: {answer}");
        assert!(
            answer["message"].as_str().is_some_and(|text| text.contains("not loaded this file")),
            "{answer}"
        );
        session.run()?;
        session.assert_breakpoint_stop("lib/My/Mod.pm", line)?;
        assert_eq!(
            session.changes,
            [json!({
                "reason": "changed",
                "breakpoint": { "id": answer["id"], "verified": true, "line": line }
            })],
            "{load}"
        );
        session.resume("continue")?;
        session.assert_ends()?;
        session.disconnect()?;
    }
    Ok(())
}

/// Editors may send breakpoints before `launch`, and a second launch keeps them.
#[test]
fn breakpoints_set_before_launch_are_used_by_every_launch() -> TestResult {
    let main = "use lib 'lib';\nmy $x = 1;\nrequire My::Mod;\n$x = My::Mod::twice(2);\n$x++;\n";
    let files = [("main.pl", main), ("lib/My/Mod.pm", MODULE)];
    let Some(mut session) = Session::new(&files)? else { return Ok(()) };
    let id = session.set("lib/My/Mod.pm", &[5])?[0]["id"].clone();
    session.set("main.pl", &[5])?;
    session.launch()?;
    for relaunched in [false, true] {
        if relaunched {
            session.changes.clear();
            session.launch()?;
        }
        session.run()?;
        loop {
            // Ending the first program may still be reported.
            match session.assert_breakpoint_stop("lib/My/Mod.pm", 5) {
                Err(error) if relaunched && error.to_string().starts_with("terminated") => {}
                result => break result?,
            }
        }
        session.resume("continue")?;
        session.assert_breakpoint_stop("main.pl", 5)?;
        let verified: Vec<_> = session
            .changes
            .iter()
            .map(|change| &change["breakpoint"])
            .filter(|breakpoint| breakpoint["id"] == id)
            .map(|breakpoint| breakpoint["verified"] == true)
            .collect();
        // The new program has not loaded the module yet.
        assert_eq!(verified, if relaunched { vec![false, true] } else { vec![true] });
    }
    session.disconnect()
}

/// A start slower than the adapter waits for an answer used to end the session.
#[test]
fn breakpoints_survive_a_slow_start() -> TestResult {
    let main =
        "BEGIN { sleep 6 }\nuse lib 'lib';\nuse My::Mod;\nmy $x = My::Mod::twice(2);\n$x++;\n";
    let files = [("main.pl", main), ("lib/My/Mod.pm", MODULE)];
    let Some(mut session) = Session::new(&files)? else { return Ok(()) };
    session.set("lib/My/Mod.pm", &[5])?;
    session.set("main.pl", &[5])?;
    session.launch()?;
    session.run()?;
    session.assert_breakpoint_stop("lib/My/Mod.pm", 5)?;
    session.resume("continue")?;
    session.assert_breakpoint_stop("main.pl", 5)?;
    let verified = session.changes.iter().filter(|change| change["breakpoint"]["verified"] == true);
    assert_eq!(verified.count(), 2, "{:?}", session.changes);
    session.disconnect()
}

/// Same name and same text in two directories: only the loaded one counts.
#[test]
fn breakpoint_in_another_module_of_the_same_name_does_not_stop() -> TestResult {
    let main = "use lib 'one';\nuse My::Mod;\nmy $x = My::Mod::twice(2);\n$x++;\n$x++;\n";
    let files = [("main.pl", main), ("one/My/Mod.pm", MODULE), ("two/My/Mod.pm", MODULE)];
    let Some(mut session) = Session::new(&files)? else { return Ok(()) };
    session.launch()?;
    // Both lines exist in main.pl too, where they must not stop either.
    let answers = session.set("two/My/Mod.pm", &[4, 5])?;
    assert!(answers.iter().all(|answer| answer["verified"] == false), "{answers:?}");
    session.run()?;
    session.assert_ends()?;
    assert_eq!(session.changes, Vec::<Value>::new());
    session.disconnect()
}

#[cfg(unix)]
#[test]
fn breakpoint_matches_the_real_file_behind_a_symlink() -> TestResult {
    for (library, breakpoint_file) in
        [("link", "lib/My/Mod.pm"), ("lib", "link/My/Mod.pm"), ("link", "link/My/Mod.pm")]
    {
        let main = format!("use lib '{library}';\nrequire My::Mod;\nmy $x = My::Mod::twice(2);\n");
        let files = [("main.pl", main.as_str()), ("lib/My/Mod.pm", MODULE)];
        let Some(mut session) = Session::new(&files)? else { return Ok(()) };
        std::os::unix::fs::symlink(session.root.join("lib"), session.root.join("link"))?;
        session.launch()?;
        session.set(breakpoint_file, &[5])?;
        session.run()?;
        session.assert_breakpoint_stop(breakpoint_file, 5)?;
        session.disconnect()?;
    }
    Ok(())
}

/// Commands used to go to whichever file the debugger was in.
#[test]
fn changes_while_stopped_in_a_module_only_touch_the_named_file() -> TestResult {
    let main = "\
use lib 'lib';
use My::Mod;
my $x = 1;
$x = My::Mod::twice($x);
$x++;
$x = My::Mod::twice($x);
$x++;
";
    let files = [("main.pl", main), ("lib/My/Mod.pm", MODULE)];
    let Some(mut session) = Session::new(&files)? else { return Ok(()) };
    session.launch()?;
    session.set("main.pl", &[5, 6])?;
    session.set("lib/My/Mod.pm", &[4])?;
    session.run()?;
    session.assert_breakpoint_stop("lib/My/Mod.pm", 4)?;
    // Lines 5 and 6 can stop in both files.
    assert_eq!(session.set("main.pl", &[7])?[0]["verified"], true);
    session.resume("continue")?;
    session.assert_breakpoint_stop("lib/My/Mod.pm", 4)?;
    session.set("lib/My/Mod.pm", &[])?;
    session.resume("continue")?;
    session.assert_breakpoint_stop("main.pl", 7)?;
    session.disconnect()
}

/// The debugger cannot take a command while the program runs. That used to
/// time out, or swallow the next stop and hang the session.
#[test]
fn a_change_while_the_program_runs_applies_at_its_next_stop() -> TestResult {
    let main = "\
use lib 'lib';
use My::Mod;
open my $ready, '>', 'ready';
until (-e 'go') { select undef, undef, undef, 0.02 }
my $x = 1;
$x = My::Mod::twice($x);
";
    let files = [("main.pl", main), ("lib/My/Mod.pm", MODULE)];
    let Some(mut session) = Session::new(&files)? else { return Ok(()) };
    session.launch()?;
    session.set("main.pl", &[5])?;
    session.run()?;
    session.await_ready()?;

    let answer = session.set("lib/My/Mod.pm", &[5])?.remove(0);
    assert_eq!(answer["verified"], false, "{answer}");
    assert!(answer["message"].as_str().is_some_and(|text| text.contains("next stops")), "{answer}");
    session.set("main.pl", &[])?;
    fs::write(session.root.join("go"), "")?;

    // Perl still had the old breakpoint, so it stops there once.
    let (reason, _, line) = session.stop()?;
    assert_eq!((reason.as_str(), line), ("step", 5));
    session.resume("continue")?;
    session.assert_breakpoint_stop("lib/My/Mod.pm", 5)?;
    assert_eq!(session.changes.len(), 1, "{:?}", session.changes);
    assert_eq!(session.changes[0]["breakpoint"]["verified"], true);
    session.disconnect()
}

#[test]
fn breakpoint_on_a_line_edited_after_loading_says_so() -> TestResult {
    let main = "use lib 'lib';\nuse My::Mod;\nmy $x = My::Mod::twice(2);\n$x++;\n";
    let files = [("main.pl", main), ("lib/My/Mod.pm", MODULE)];
    let Some(mut session) = Session::new(&files)? else { return Ok(()) };
    session.launch()?;
    session.set("main.pl", &[3])?;
    session.run()?;
    session.assert_breakpoint_stop("main.pl", 3)?;
    let edited = MODULE.replacen("our $loaded", "\nour $loaded", 1);
    fs::write(session.root.join("lib/My/Mod.pm"), edited)?;
    let answer = session.set("lib/My/Mod.pm", &[6])?.remove(0);
    assert_eq!(answer["verified"], false, "{answer}");
    assert!(
        answer["message"].as_str().is_some_and(|text| text.contains("changed since")),
        "{answer}"
    );
    session.resume("continue")?;
    session.assert_ends()?;
    session.disconnect()
}

/// `$DB::single` is Perl's own way to ask for a stop.
#[test]
fn a_stop_requested_by_the_program_is_reported() -> TestResult {
    let files = [("main.pl", "my $x = 1;\n$DB::single = 1;\n$x++;\n$x++;\n")];
    let Some(mut session) = Session::new(&files)? else { return Ok(()) };
    session.launch()?;
    session.run()?;
    let (reason, path, line) = session.stop()?;
    assert_eq!((reason.as_str(), line), ("step", 3));
    assert_eq!(path.file_name(), Path::new("main.pl").file_name());
    session.disconnect()
}

/// More commands and more reports than the debugger's pipes hold. Neither side
/// may wait for the other to read, and all changes must be in place when the
/// client continues at once.
#[test]
fn many_changes_while_the_program_runs_do_not_block_its_next_stop() -> TestResult {
    const LINES: usize = 1200;
    let others: Vec<String> =
        (0..400).map(|n| format!("other/{}/M{n}.pm", "long_name/".repeat(5))).collect();
    let last = others.iter().max().ok_or("no files")?;
    let main = format!(
        "\
use lib 'lib';
use Big;
open my $ready, '>', 'ready';
until (-e 'go') {{ select undef, undef, undef, 0.02 }}
$DB::single = 1;
my $x = 1;
require './{last}';
My::Mod::twice(2);
"
    );
    let big = format!("package Big;\nsub run {{\n{}}}\n1;\n", "    $x++;\n".repeat(LINES));
    let mut files = vec![("main.pl", main.as_str()), ("lib/Big.pm", big.as_str())];
    files.extend(others.iter().map(|name| (name.as_str(), MODULE)));
    let Some(mut session) = Session::new(&files)? else { return Ok(()) };
    session.launch()?;
    session.run()?;
    session.await_ready()?;
    let lines: Vec<i64> = (3..).take(LINES).collect();
    session.set("lib/Big.pm", &lines)?;
    for name in &others {
        session.set(name, &[5])?;
    }
    fs::write(session.root.join("go"), "")?;
    assert_eq!(session.next_state()?.0, "stopped");
    session.resume("continue")?;
    session.assert_breakpoint_stop(last, 5)?;
    assert_eq!(session.changes.len(), LINES + 1);
    assert!(session.changes.iter().all(|change| change["breakpoint"]["verified"] == true));
    session.resume("continue")?;
    session.assert_ends()?;
    session.disconnect()
}

/// Setting a breakpoint before the program starts hides the startup stop from
/// the client. Pause must still know that it has happened.
#[cfg(unix)]
#[test]
fn a_program_with_a_breakpoint_can_be_paused_before_its_first_stop() -> TestResult {
    let main = "\
open my $ready, '>', 'ready';
my $x = 0;
while (1) { $x++; select undef, undef, undef, 0.01 }
$x = 0;
";
    let Some(mut session) = Session::new(&[("main.pl", main)])? else { return Ok(()) };
    session.launch()?;
    session.set("main.pl", &[4])?;
    session.run()?;
    session.await_ready()?;
    session.resume("pause")?;
    let (reason, _, line) = session.stop()?;
    assert_eq!((reason.as_str(), line), ("pause", 3));
    session.disconnect()
}
