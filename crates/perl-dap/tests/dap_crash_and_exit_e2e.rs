//! Stopping where a program dies (#9081), the exit code it ends with (#2321),
//! and Pause while already stopped (#19898), against a real `perl -d`.

// Tests skip when `perl` is unavailable; the skip must be visible in CI logs.
#![allow(clippy::print_stderr)]

mod common;

use common::{DapWorkflowSession, perl_available, workflow_timeout};
use perl_dap::debug_adapter::DapMessage;
use serde_json::{Value, json};
use std::time::Instant;
use tempfile::{TempDir, tempdir};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Program {
    session: DapWorkflowSession,
    path: String,
    locals_reference: Value,
    _directory: TempDir,
}

impl Program {
    /// Launch `source` and run it. `None` when there is no perl.
    fn run(source: &str, filters: &[&str], breakpoints: &[i64]) -> TestResult<Option<Self>> {
        if !perl_available() {
            eprintln!("Skipping crash and exit code e2e - perl not available");
            return Ok(None);
        }
        let directory = tempdir()?;
        let path = directory.path().join("main.pl");
        std::fs::write(&path, source)?;
        std::fs::write(
            directory.path().join("Broken.pm"),
            "package Broken;\ndie \"broken\\n\";\n",
        )?;
        std::fs::write(
            directory.path().join("Helper.pm"),
            "package Helper;\nsub help {\n    my $n = shift;\n    return $n + 1;\n}\n1;\n",
        )?;
        let path = path.to_str().ok_or("temporary path is not UTF-8")?.to_string();
        let mut session = DapWorkflowSession::new(workflow_timeout())?;
        session.launch(&path)?;
        let mut program =
            Self { session, path, locals_reference: Value::Null, _directory: directory };
        program.filters(filters)?;
        if !breakpoints.is_empty() {
            let lines: Vec<_> = breakpoints.iter().map(|line| json!({ "line": line })).collect();
            let source = json!({ "path": program.path });
            program.request("setBreakpoints", json!({ "source": source, "breakpoints": lines }))?;
        }
        program.session.configuration_done()?;
        Ok(Some(program))
    }

    fn request(&mut self, command: &str, arguments: Value) -> TestResult<Value> {
        let response = self.session.request(command, Some(arguments));
        Ok(self.session.expect_success(&response, command)?.unwrap_or_default())
    }

    fn filters(&mut self, filters: &[&str]) -> TestResult {
        self.request("setExceptionBreakpoints", json!({ "filters": filters })).map(|_| ())
    }

    /// Everything up to the next stop or the end of the program: the program's
    /// output, then the names of the other events with the value that matters.
    fn next_events(&self) -> TestResult<(String, Vec<String>)> {
        let deadline = Instant::now() + self.session.timeout;
        let (mut output, mut events) = (String::new(), Vec::new());
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let message = self
                .session
                .rx
                .recv_timeout(left)
                .map_err(|error| format!("{error}; {output:?} {events:?}"))?;
            let (DapMessage::Event { event, body, .. }, _) = message else { continue };
            let body = body.unwrap_or_default();
            match event.as_str() {
                "output" => output.push_str(body["output"].as_str().unwrap_or_default()),
                "exited" => events.push(format!("exited {}", body["exitCode"])),
                "stopped" => {
                    events.push(body["reason"].as_str().unwrap_or_default().to_string());
                    return Ok((output, events));
                }
                "terminated" => {
                    events.push(event);
                    return Ok((output, events));
                }
                _ => {}
            }
        }
    }

    fn events(&self) -> TestResult<Vec<String>> {
        Ok(self.next_events()?.1)
    }

    fn thread(&mut self) -> TestResult<Value> {
        Ok(self.request("threads", json!({}))?["threads"][0]["id"].clone())
    }

    fn control(&mut self, command: &str) -> TestResult {
        let thread = self.thread()?;
        self.request(command, json!({ "threadId": thread })).map(|_| ())
    }

    fn frames(&mut self) -> TestResult<Vec<Value>> {
        let thread = self.thread()?;
        let body = self.request("stackTrace", json!({ "threadId": thread }))?;
        Ok(body["stackFrames"].as_array().ok_or("no stackFrames")?.clone())
    }

    /// The call stack as `sub:line`, innermost first.
    fn stack(&mut self) -> TestResult<Vec<String>> {
        let describe = |frame: &Value| {
            format!("{}:{}", frame["name"].as_str().unwrap_or_default(), frame["line"])
        };
        Ok(self.frames()?.iter().map(describe).collect())
    }

    fn watch(&mut self, expression: &str) -> TestResult<String> {
        let frame = self.frames()?.first().and_then(|frame| frame["id"].as_i64()).unwrap_or(0);
        Ok(self.session.evaluate_expression(expression, frame)?.0)
    }

    /// The Locals view, as `name=value`.
    fn locals(&mut self) -> TestResult<Vec<String>> {
        let frame = self.frames()?.first().ok_or("no frame")?["id"].clone();
        let scopes = self.request("scopes", json!({ "frameId": frame }))?;
        let scopes = scopes["scopes"].as_array().ok_or("no scopes")?.clone();
        let locals = scopes.iter().find(|scope| scope["name"] == "Locals").ok_or("no Locals")?;
        self.locals_reference = locals["variablesReference"].clone();
        self.children(None)
    }

    /// What opening a variable of the last [`Self::locals`] shows, as
    /// `name=value`, or the Locals themselves without a name.
    fn children(&mut self, name: Option<&str>) -> TestResult<Vec<String>> {
        let mut reference = self.locals_reference.clone();
        if let Some(name) = name {
            let body = self.request("variables", json!({ "variablesReference": reference }))?;
            let rows = body["variables"].as_array().ok_or("no variables")?;
            let row = rows.iter().find(|row| row["name"] == name).ok_or("no such local")?;
            reference = row["variablesReference"].clone();
            if reference == 0 {
                return Err(format!("{row} cannot be opened").into());
            }
        }
        let body = self.request("variables", json!({ "variablesReference": reference }))?;
        let describe = |variable: &Value| {
            let text = |key: &str| variable[key].as_str().unwrap_or_default().to_string();
            format!("{}={}", text("name"), text("value"))
        };
        Ok(body["variables"].as_array().ok_or("no variables")?.iter().map(describe).collect())
    }

    fn exception(&mut self) -> TestResult<String> {
        let thread = self.thread()?;
        let body = self.request("exceptionInfo", json!({ "threadId": thread }))?;
        Ok(body["description"].as_str().unwrap_or_default().to_string())
    }
}

#[test]
fn an_uncaught_die_stops_where_it_happened() -> TestResult {
    let source = "\
use strict; use warnings;
sub inner {
    my ($order) = @_;
    my $total = $order * 2;
    die \"bad order $order\";
}
sub outer { inner(21); }
outer();
print \"unreachable\\n\";
";
    let Some(mut program) = Program::run(source, &["die"], &[])? else { return Ok(()) };
    assert_eq!(program.events()?, ["exception"]);
    assert_eq!(program.stack()?, ["main::inner:5", "main::outer:7", "main:8"]);
    assert_eq!(program.watch("$total")?, "42");
    let message = format!("bad order 21 at {} line 5.", program.path);
    assert_eq!(program.exception()?, message);

    // The program then dies as it would without a debugger.
    program.control("continue")?;
    let (output, events) = program.next_events()?;
    assert_eq!(output, format!("{message}\n"));
    assert_eq!(events, ["exited 255", "terminated"]);
    Ok(())
}

/// #9399: arrays and hashes open, at an exception as well as at a breakpoint.
#[test]
fn local_arrays_and_hashes_can_be_opened() -> TestResult {
    let source = "\
sub f {
    my @list = @_;
    my %map = (k => \"v\\n\", n => undef);
    my $object = bless {}, 'Foo';
    die \"d\\n\";
}
f(10, 'a, b', [1]);
";
    let Some(mut program) = Program::run(source, &["die"], &[4])? else { return Ok(()) };
    for reason in ["breakpoint", "exception"] {
        assert_eq!(program.events()?, [reason]);
        let locals = program.locals()?;
        // Not the bare address, which reads as a number.
        if reason == "exception" {
            assert!(locals.iter().any(|local| local == "$object=Foo = HASH(...)"), "{locals:?}");
            assert!(program.children(Some("$object")).is_err(), "it would open to nothing");
        }
        let list = program.children(Some("@list"))?;
        assert_eq!(list[..2], ["[0]=10", "[1]=\"a, b\""], "{reason}");
        assert!(list.len() == 3 && list[2].starts_with("[2]=\"ARRAY(0x"), "{list:?}");
        assert_eq!(program.children(Some("%map"))?, ["k=\"v\\n\"", "n=undef"], "{reason}");
        program.control("continue")?;
    }
    Ok(())
}

/// Editors load the Locals at every stop.
#[test]
fn viewing_variables_keeps_the_programs_errno() -> TestResult {
    let source = "\
my $ok = open my $file, '<', '/no/such/file';
my $reason = $! + 0;
my $end = 1;
";
    let Some(mut program) = Program::run(source, &[], &[2, 3])? else { return Ok(()) };
    assert_eq!(program.events()?, ["breakpoint"]);
    program.locals()?;
    program.control("continue")?;
    assert_eq!(program.events()?, ["breakpoint"]);
    // ENOENT on every platform Perl runs on.
    assert_eq!(program.watch("$reason")?, "2");
    Ok(())
}

/// The debugger is entered from its own handler, whose variables must not show.
#[test]
fn the_locals_view_shows_the_programs_variables() -> TestResult {
    let source = "\
sub earlier { my $gone = 1; }
sub named { my $in_named = shift; warn \"w\\n\"; earlier(); return $in_named; }
my $anonymous = sub { my $in_anonymous = shift; warn \"w\\n\"; };
my $top = 5;
earlier();
warn \"w\\n\";
named(6);
$anonymous->(7);
die \"d\\n\";
";
    let filters = ["die", "warn"];
    let Some(mut program) = Program::run(source, &filters, &[])? else { return Ok(()) };
    for (line, variable) in [(6, "$top=5"), (2, "$in_named=6"), (3, "$in_anonymous=7")] {
        assert_eq!(program.events()?, ["exception"]);
        assert_eq!(program.frames()?[0]["line"], line);
        let locals = program.locals()?;
        assert!(locals.iter().any(|local| local == variable), "line {line}: {locals:?}");
        assert!(!locals.iter().any(|local| local.starts_with("$OUT")), "line {line}: {locals:?}");

        // The next, ordinary stop must be right too.
        program.control("next")?;
        assert_eq!(program.events()?, ["step"]);
        let locals = program.locals()?;
        let expected = if line == 3 { "$top=5" } else { variable };
        assert!(locals.iter().any(|local| local == expected), "after {line}: {locals:?}");
        program.control("continue")?;
    }
    assert_eq!(program.events()?, ["exception"]);
    let locals = program.locals()?;
    assert!(locals.iter().any(|local| local == "$top=5"), "{locals:?}");
    Ok(())
}

/// Stopping at a warning must not change what the program sees.
#[test]
fn a_warning_leaves_the_programs_error_variables_alone() -> TestResult {
    let source = "$@ = 'kept'; $! = 5; warn \"w\\n\"; print $@, $! + 0, \"\\n\";\n";
    let Some(mut program) = Program::run(source, &["warn"], &[])? else { return Ok(()) };
    assert_eq!(program.events()?, ["exception"]);
    program.control("continue")?;
    assert_eq!(program.next_events()?.0, "kept5\n");
    Ok(())
}

/// `$.` belongs to the handle read last, which its warnings name too.
#[test]
fn a_warning_leaves_the_programs_input_line_number_alone() -> TestResult {
    let source = "\
open my $f, '<', $0; <$f>; <$f>;
warn 'one';
print STDERR \"[$.]\\n\";
warn 'two';
print STDERR \"[$.]\\n\";
";
    for filters in [&[][..], &["die"], &["warn"]] {
        let Some(mut program) = Program::run(source, filters, &[])? else { return Ok(()) };
        let (mut output, mut events) = program.next_events()?;
        while events == ["exception"] {
            program.control("continue")?;
            let (more, next) = program.next_events()?;
            output.push_str(&more);
            events = next;
        }
        let at = |line| format!("at {} line {line}, <$f> line 2.\n", program.path);
        let expected = format!("one {}[2]\ntwo {}[2]\n", at(2), at(4));
        assert_eq!(output, expected, "{filters:?}");
    }
    Ok(())
}

#[test]
fn a_die_the_program_catches_does_not_stop() -> TestResult {
    let source = "\
use strict; use warnings; use FindBin; use lib $FindBin::Bin;
sub fail { die \"caught\\n\" }
eval { fail(); 1 } or print $@;
eval 'fail(); 1' or print $@;
eval { require Broken; 1 } or print 'require ', $@ =~ /^broken/ ? \"ok\\n\" : $@;
eval { local $SIG{ALRM} = sub { die \"late\\n\" }; kill 'ALRM', $$ if $^O ne 'MSWin32'; };
my @sorted = sort { eval { die }; $a <=> $b } 2, 1;
print \"@sorted\\n\";
";
    let Some(program) = Program::run(source, &["die"], &[])? else { return Ok(()) };
    let (output, events) = program.next_events()?;
    assert_eq!(output, "caught\ncaught\nrequire ok\n1 2\n");
    assert_eq!(events, ["exited 0", "terminated"]);
    Ok(())
}

#[test]
fn every_kind_of_uncaught_exception_stops_once() -> TestResult {
    for (source, line, message) in [
        ("my $x;\n$x->run;\n", 2, "Can't call method \"run\" on an undefined value"),
        ("my $x = 1;\ndie { code => 7 };\n", 2, "HASH(0x"),
        ("my $x = 1;\ndie \"\\x{263a} two\\nlines\\n\";\n", 2, "\u{263a} two\nlines"),
        (
            "package E; use overload '\"\"' => sub { 'E: ' . $_[0][0] };\ndie bless ['text'];\n",
            2,
            "E: text",
        ),
        ("package E; use overload '\"\"' => sub { '' };\ndie bless [];\n", 2, ""),
    ] {
        let Some(mut program) = Program::run(source, &["die"], &[])? else { return Ok(()) };
        assert_eq!(program.events().map_err(|error| format!("{source}: {error}"))?, ["exception"]);
        assert_eq!(program.frames()?[0]["line"], line, "{source}");
        let described = program.exception()?;
        assert!(described.starts_with(message), "{source}: {described}");
        program.control("continue")?;
        assert_eq!(program.events()?.last().map(String::as_str), Some("terminated"), "{source}");
    }

    // Perl turns the object into text once more to print it, and dies there too.
    let source = "package E; use overload '\"\"' => sub { die \"x\\n\" };\ndie bless [];\n";
    let Some(mut program) = Program::run(source, &["die"], &[])? else { return Ok(()) };
    for (line, message) in [(2, ""), (1, "x")] {
        assert_eq!(program.events()?, ["exception"]);
        assert_eq!(program.frames()?[0]["line"], line);
        assert_eq!(program.exception()?, message);
        program.control("continue")?;
    }
    assert_eq!(program.events()?, ["exited 255", "terminated"]);

    // `require` raises the exception of the file it loads a second time.
    let source = "use FindBin;\nuse lib $FindBin::Bin;\nrequire Broken;\n";
    let Some(mut program) = Program::run(source, &["die"], &[])? else { return Ok(()) };
    assert_eq!(program.events()?, ["exception"]);
    assert_eq!(program.frames()?[0]["source"]["name"], "Broken.pm");
    program.control("continue")?;
    assert_eq!(program.events()?, ["exited 255", "terminated"]);
    Ok(())
}

/// `croak` dies inside Carp; the editor should open the program's own call.
#[test]
fn croak_points_the_editor_at_the_program() -> TestResult {
    let source = "use Carp;\nsub check {\n    croak 'bad';\n}\ncheck(1);\n";
    let Some(mut program) = Program::run(source, &["die"], &[])? else { return Ok(()) };
    assert_eq!(program.events()?, ["exception"]);
    let frames = program.frames()?;
    let shown = frames
        .iter()
        .find(|frame| frame["source"]["presentationHint"] != "deemphasize")
        .ok_or("every frame was de-emphasized")?;
    assert_eq!((&shown["name"], &shown["line"]), (&json!("main::check"), &json!(3)), "{frames:?}");
    Ok(())
}

#[test]
fn a_warning_stops_only_with_its_filter_and_stepping_goes_on() -> TestResult {
    let source = "\
sub check {
    my $n = shift;
    warn \"careful $n\\n\";
    return $n;
}
check(1);
check(2);
";
    let Some(program) = Program::run(source, &["die"], &[])? else { return Ok(()) };
    assert_eq!(program.events()?, ["exited 0", "terminated"]);

    let Some(mut program) = Program::run(source, &["warn"], &[4])? else { return Ok(()) };
    let (output, events) = program.next_events()?;
    assert_eq!((output.as_str(), events), ("careful 1\n", vec!["exception".to_string()]));
    assert_eq!(program.stack()?, ["main::check:3", "main:6"]);
    assert_eq!(program.watch("$n")?, "1");
    assert_eq!(program.exception()?, "careful 1");

    program.control("next")?;
    assert_eq!(program.events()?, ["step"]);
    assert_eq!(program.stack()?, ["main::check:4", "main:6"]);
    // This stop has no exception, so the earlier one must not be shown.
    assert_eq!(program.exception()?, "Unknown exception");

    program.filters(&[])?;
    program.control("continue")?;
    assert_eq!(program.events()?, ["breakpoint"]);
    program.control("continue")?;
    assert_eq!(program.events()?, ["exited 0", "terminated"]);
    Ok(())
}

/// A breakpoint on the line that dies is its own stop, before the exception.
#[test]
fn a_breakpoint_on_the_dying_line_stops_first() -> TestResult {
    let source = "my $x = 1;\nmy $y = 2;\ndie 'here';\n";
    let Some(mut program) = Program::run(source, &["die"], &[3])? else { return Ok(()) };
    assert_eq!(program.events()?, ["breakpoint"]);
    program.control("continue")?;
    assert_eq!(program.events()?, ["exception"]);
    assert_eq!(program.stack()?, ["main:3"]);
    program.control("next")?;
    assert_eq!(program.events()?, ["exited 255", "terminated"]);
    Ok(())
}

#[test]
fn a_filter_changed_while_the_program_runs_takes_effect() -> TestResult {
    let source = "\
$| = 1; print \"running\\n\";
select undef, undef, undef, 0.01 while !-e \"$0.go\";
$! = 0; die \"later\\n\";
";
    for (before, after, expected) in [
        (&[][..], &["die"][..], &["exception"][..]),
        (&["die"], &[], &["exited 255", "terminated"]),
    ] {
        let Some(mut program) = Program::run(source, before, &[])? else { return Ok(()) };
        program.session.drain_until_event("output")?;
        program.filters(after)?;
        std::fs::write(format!("{}.go", program.path), "")?;
        assert_eq!(program.events()?, expected);
    }
    Ok(())
}

/// The debugger reads commands only while stopped, and an exception stop is the
/// first one after the change.
#[test]
fn a_breakpoint_changed_while_running_is_set_at_an_exception_stop() -> TestResult {
    for (filter, raise) in [("warn", "warn \"w\\n\"; Helper::help(1);"), ("die", "die \"d\\n\";")] {
        let source = format!(
            "use FindBin; use lib $FindBin::Bin; use Helper;\n\
             $| = 1; print \"running\\n\";\n\
             select undef, undef, undef, 0.01 while !-e \"$0.go\";\n\
             {raise}\n\
             END {{ Helper::help(2) }}\n"
        );
        let Some(mut program) = Program::run(&source, &[filter], &[])? else { return Ok(()) };
        program.session.drain_until_event("output")?;
        let helper = std::path::Path::new(&program.path).with_file_name("Helper.pm");
        let breakpoints = json!({ "source": { "path": helper }, "breakpoints": [{ "line": 4 }] });
        program.request("setBreakpoints", breakpoints)?;
        std::fs::write(format!("{}.go", program.path), "")?;

        assert_eq!(program.events()?, ["exception"], "{filter}");
        program.control("continue")?;
        assert_eq!(program.events()?, ["breakpoint"], "{filter}");
        assert_eq!(program.stack()?[0], "Helper::help:4", "{filter}");
    }
    Ok(())
}

#[test]
fn the_exit_code_is_reported_before_the_end() -> TestResult {
    let mut programs = vec![
        ("my $x = 1;\n", 0),
        ("exit 3;\n", 3),
        ("die \"no filter\\n\";\n", 255),
        ("$! = 5; die \"errno\\n\";\n", 5),
        ("exit 3; END { $? = 7 }\n", 7),
        ("my $x = 1; END { print \"bye\\n\" }\n", 0),
        // Perl runs END blocks inside its own `eval`, so this never stops.
        ("my $x = 1; END { $! = 0; $? = 0; die \"at the end\\n\" }\n", 255),
        ("use POSIX (); POSIX::_exit(4);\n", 4),
    ];
    if cfg!(unix) {
        programs.push(("kill 'KILL', $$; sleep 5;\n", 137));
        programs.push(("exec $^X, '-e', 'exit 6';\n", 6));
    }
    for (source, code) in programs {
        let filters: &[&str] = if source.contains("at the end") { &["die"] } else { &[] };
        let Some(program) = Program::run(source, filters, &[])? else { return Ok(()) };
        assert_eq!(program.events()?, [format!("exited {code}"), "terminated".into()], "{source}");
    }
    Ok(())
}

/// Ending the session from the editor is not the program's exit.
#[test]
fn stopping_the_session_reports_no_exit_code() -> TestResult {
    let Some(mut program) = Program::run("sleep 1 while 1;\n", &[], &[1])? else { return Ok(()) };
    assert_eq!(program.events()?, ["breakpoint"]);
    program.request("disconnect", json!({}))?;
    assert_eq!(program.events()?, ["terminated"]);
    Ok(())
}

/// At top level the saved frame is the only record of where the program is.
#[test]
fn pause_while_stopped_keeps_the_call_stack() -> TestResult {
    let source = "my $a = 1;\nmy $b = 2;\nmy $c = 3;\n";
    let Some(mut program) = Program::run(source, &[], &[2])? else { return Ok(()) };
    assert_eq!(program.events()?, ["breakpoint"]);
    for _ in 0..2 {
        program.control("pause")?;
        assert_eq!(program.stack()?, ["main:2"]);
    }
    program.control("next")?;
    assert_eq!(program.events()?, ["step"]);
    assert_eq!(program.stack()?, ["main:3"]);
    // An interrupt left over from Pause would stop here again.
    program.control("continue")?;
    assert_eq!(program.events()?, ["exited 0", "terminated"]);
    Ok(())
}
