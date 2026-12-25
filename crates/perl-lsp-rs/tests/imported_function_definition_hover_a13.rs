//! Definition and hover for imported functions and class-method calls whose
//! target lives in another workspace module.
//!
//! Cases from the v0.18 smoke test (core `lib/` in the workspace):
//! 1. `croak` after `use Carp;` (Exporter `@EXPORT` default import);
//! 2. `cluck` after `use Carp qw(cluck);` (`@EXPORT_OK` explicit import);
//! 3. `File::Spec->catfile(...)` where `File::Spec` declares `catfile`;
//! 4. `File::Spec->catfile(...)` where `catfile` is inherited one level
//!    through `use parent 'File::Spec::Unix'`;
//! 5. a function the module does not export stays an honest refusal (not
//!    Carp's private sub, and not the enclosing `sub tempfile`);
//! 6. a parent chosen at runtime (`@ISA = ("File::Spec::$module")`, the real
//!    core shape) refuses instead of guessing a platform module.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::lsp_harness::{LspHarness, TempWorkspace};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const CARP_PM: &str = r#"package Carp;
use strict;
use Exporter ();
our @ISA = ('Exporter');
our @EXPORT = qw(confess croak carp);
our @EXPORT_OK = qw(cluck longmess);

sub croak {
    die @_;
}

sub carp {
    warn @_;
}

sub cluck {
    warn @_;
}

sub confess {
    die @_;
}

sub longmess {
    return join '', @_;
}

sub _internal {
    return 1;
}

1;
"#;

const SPEC_DIRECT_PM: &str = r#"package File::Spec;
use strict;

sub catfile {
    my ($self, @parts) = @_;
    return join '/', @parts;
}

1;
"#;

const SPEC_PARENT_PM: &str = r#"package File::Spec;
use strict;
use parent 'File::Spec::Unix';

1;
"#;

const SPEC_UNIX_PM: &str = r#"package File::Spec::Unix;
use strict;

sub catfile {
    my ($self, @parts) = @_;
    return join '/', @parts;
}

1;
"#;

const TEMP_PM: &str = r#"package File::Temp;
use strict;
use Carp;
use Carp qw(cluck);
use File::Spec;

sub tempfile {
    my (%args) = @_;
    croak "bad template" unless $args{TEMPLATE};
    cluck "noisy";
    _internal();
    return File::Spec->catfile('tmp', $args{TEMPLATE});
}

1;
"#;

fn pos_of(source: &str, needle: &str) -> Result<(u32, u32), String> {
    for (line_idx, line) in source.lines().enumerate() {
        if let Some(idx) = line.find(needle) {
            return Ok((line_idx as u32, idx as u32));
        }
    }
    Err(format!("needle {needle:?} not found"))
}

fn request(
    harness: &mut LspHarness,
    method: &str,
    uri: &str,
    line: u32,
    character: u32,
) -> Result<Value, Box<dyn std::error::Error>> {
    Ok(harness.request_with_timeout(
        method,
        json!({
            "textDocument": {"uri": uri},
            "position": {"line": line, "character": character}
        }),
        Duration::from_secs(3),
    )?)
}

fn lands_on(result: &Value, file_suffix: &str, line: u32) -> bool {
    result.as_array().is_some_and(|items| {
        items.iter().any(|item| {
            item.get("uri").and_then(Value::as_str).is_some_and(|uri| uri.ends_with(file_suffix))
                && item.pointer("/range/start/line").and_then(Value::as_u64)
                    == Some(u64::from(line))
        })
    })
}

fn hover_text(result: &Value) -> String {
    result
        .pointer("/contents/value")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_default()
}

struct Fixture {
    harness: LspHarness,
    workspace: TempWorkspace,
}

fn open(
    files: &[(&str, &str)],
    ready: (&str, &str),
) -> Result<Fixture, Box<dyn std::error::Error>> {
    let workspace = TempWorkspace::new()?;
    for (relative, source) in files {
        workspace.write(relative, source)?;
    }
    let mut harness = LspHarness::new();
    harness.initialize_with_root(&workspace.root_uri, None)?;
    for (relative, source) in files {
        harness.open(&workspace.uri(relative), source)?;
    }
    harness.barrier();
    harness.wait_for_symbol(ready.0, Some(&workspace.uri(ready.1)), Duration::from_secs(5))?;
    Ok(Fixture { harness, workspace })
}

#[test]
fn default_export_croak_resolves_to_carp() -> TestResult {
    let mut fx =
        open(&[("lib/Carp.pm", CARP_PM), ("lib/File/Temp.pm", TEMP_PM)], ("croak", "lib/Carp.pm"))?;
    let uri = fx.workspace.uri("lib/File/Temp.pm");
    let (line, character) = pos_of(TEMP_PM, "croak \"bad")?;
    let (decl, _) = pos_of(CARP_PM, "sub croak")?;
    let def = request(&mut fx.harness, "textDocument/definition", &uri, line, character + 1)?;
    assert!(lands_on(&def, "lib/Carp.pm", decl), "croak must land on Carp::croak, got: {def}");
    let hover =
        hover_text(&request(&mut fx.harness, "textDocument/hover", &uri, line, character + 1)?);
    assert!(hover.contains("Carp"), "croak hover must name Carp, got: {hover:?}");
    Ok(())
}

#[test]
fn export_ok_cluck_resolves_to_carp() -> TestResult {
    let mut fx =
        open(&[("lib/Carp.pm", CARP_PM), ("lib/File/Temp.pm", TEMP_PM)], ("cluck", "lib/Carp.pm"))?;
    let uri = fx.workspace.uri("lib/File/Temp.pm");
    let (line, character) = pos_of(TEMP_PM, "cluck \"noisy")?;
    let (decl, _) = pos_of(CARP_PM, "sub cluck")?;
    let def = request(&mut fx.harness, "textDocument/definition", &uri, line, character + 1)?;
    assert!(lands_on(&def, "lib/Carp.pm", decl), "cluck must land on Carp::cluck, got: {def}");
    Ok(())
}

#[test]
fn unexported_function_is_not_guessed() -> TestResult {
    let mut fx = open(
        &[("lib/Carp.pm", CARP_PM), ("lib/File/Temp.pm", TEMP_PM)],
        ("_internal", "lib/Carp.pm"),
    )?;
    let uri = fx.workspace.uri("lib/File/Temp.pm");
    let (line, character) = pos_of(TEMP_PM, "_internal()")?;
    let def = request(&mut fx.harness, "textDocument/definition", &uri, line, character + 1)?;
    assert_eq!(
        def,
        json!([]),
        "an unexported Carp::_internal must refuse, not land on Carp or the enclosing sub"
    );
    Ok(())
}

#[test]
fn class_method_resolves_to_declaring_module() -> TestResult {
    let mut fx = open(
        &[("lib/File/Spec.pm", SPEC_DIRECT_PM), ("lib/File/Temp.pm", TEMP_PM)],
        ("catfile", "lib/File/Spec.pm"),
    )?;
    let uri = fx.workspace.uri("lib/File/Temp.pm");
    let (line, character) = pos_of(TEMP_PM, "->catfile")?;
    let (decl, _) = pos_of(SPEC_DIRECT_PM, "sub catfile")?;
    let def = request(&mut fx.harness, "textDocument/definition", &uri, line, character + 3)?;
    assert!(
        lands_on(&def, "lib/File/Spec.pm", decl),
        "catfile must land on File::Spec, got: {def}"
    );
    let hover =
        hover_text(&request(&mut fx.harness, "textDocument/hover", &uri, line, character + 3)?);
    assert!(hover.contains("catfile"), "catfile hover must answer, got: {hover:?}");
    Ok(())
}

#[test]
fn class_method_resolves_through_use_parent() -> TestResult {
    let mut fx = open(
        &[
            ("lib/File/Spec.pm", SPEC_PARENT_PM),
            ("lib/File/Spec/Unix.pm", SPEC_UNIX_PM),
            ("lib/File/Temp.pm", TEMP_PM),
        ],
        ("catfile", "lib/File/Spec/Unix.pm"),
    )?;
    let uri = fx.workspace.uri("lib/File/Temp.pm");
    let (line, character) = pos_of(TEMP_PM, "->catfile")?;
    let (decl, _) = pos_of(SPEC_UNIX_PM, "sub catfile")?;
    let def = request(&mut fx.harness, "textDocument/definition", &uri, line, character + 3)?;
    assert!(
        lands_on(&def, "lib/File/Spec/Unix.pm", decl),
        "inherited catfile must land on File::Spec::Unix, got: {def}"
    );
    Ok(())
}

const SPEC_DYNAMIC_PM: &str = r#"package File::Spec;
use strict;
my %module = (MSWin32 => 'Win32', os2 => 'OS2');
my $module = $module{$^O} || 'Unix';
require "File/Spec/$module.pm";
our @ISA = ("File::Spec::$module");

1;
"#;

/// The real core `File::Spec` picks its parent at runtime
/// (`@ISA = ("File::Spec::$module")`). No static fact names the class, so the
/// honest answer is empty — never a guessed platform module.
#[test]
fn class_method_through_dynamic_isa_refuses() -> TestResult {
    let mut fx = open(
        &[
            ("lib/File/Spec.pm", SPEC_DYNAMIC_PM),
            ("lib/File/Spec/Unix.pm", SPEC_UNIX_PM),
            ("lib/File/Temp.pm", TEMP_PM),
        ],
        ("catfile", "lib/File/Spec/Unix.pm"),
    )?;
    let uri = fx.workspace.uri("lib/File/Temp.pm");
    let (line, character) = pos_of(TEMP_PM, "->catfile")?;
    let def = request(&mut fx.harness, "textDocument/definition", &uri, line, character + 3)?;
    assert_eq!(def, json!([]), "a runtime-chosen parent must refuse, got: {def}");
    Ok(())
}

const TAGS_PM: &str = r#"package Tagged;
use strict;
use Exporter 'import';
our @EXPORT_OK = qw(tg);
our %EXPORT_TAGS = (all => [qw(tg)]);

sub tg {
    return 1;
}

1;
"#;

const A1_PM: &str =
    "package A1;\nuse Exporter 'import';\nour @EXPORT = qw(dup);\nsub dup { 1 }\n1;\n";
const B1_PM: &str =
    "package B1;\nuse Exporter 'import';\nour @EXPORT = qw(dup);\nsub dup { 2 }\n1;\n";

const IMPORT_SHAPES_PM: &str = r#"package Shapes;
use strict;
use Tagged ':all';
use Carp ();
use A1;
use B1;

sub run {
    tg();
    croak "suppressed";
    dup();
    late();
    return run();
}

use Late;

1;
"#;

const LATE_PM: &str =
    "package Late;\nuse Exporter 'import';\nour @EXPORT = qw(late);\nsub late { 1 }\n1;\n";

/// Import shapes around the default-export lookup: a workspace export tag
/// resolves; `use Carp ()` imports nothing; a name exported by two imported
/// modules refuses; a `use` after the call does not apply; same-name
/// recursion still lands on its own sub.
#[test]
fn import_shapes_resolve_or_refuse_honestly() -> TestResult {
    let mut fx = open(
        &[
            ("lib/Tagged.pm", TAGS_PM),
            ("lib/Carp.pm", CARP_PM),
            ("lib/A1.pm", A1_PM),
            ("lib/B1.pm", B1_PM),
            ("lib/Late.pm", LATE_PM),
            ("lib/Shapes.pm", IMPORT_SHAPES_PM),
        ],
        ("late", "lib/Late.pm"),
    )?;
    let uri = fx.workspace.uri("lib/Shapes.pm");

    let (line, character) = pos_of(IMPORT_SHAPES_PM, "tg();")?;
    let def = request(&mut fx.harness, "textDocument/definition", &uri, line, character)?;
    assert!(
        lands_on(&def, "lib/Tagged.pm", pos_of(TAGS_PM, "sub tg")?.0),
        "a workspace export tag must resolve, got: {def}"
    );

    for (needle, label) in [
        ("croak \"suppressed", "`use Carp ()` imports nothing"),
        ("dup();", "a name exported by two imported modules"),
        ("late();", "a `use` after the call"),
    ] {
        let (line, character) = pos_of(IMPORT_SHAPES_PM, needle)?;
        let def = request(&mut fx.harness, "textDocument/definition", &uri, line, character + 1)?;
        assert_eq!(def, json!([]), "{label} must refuse, got: {def}");
    }

    let (line, character) = pos_of(IMPORT_SHAPES_PM, "return run()")?;
    let def = request(
        &mut fx.harness,
        "textDocument/definition",
        &uri,
        line,
        character + "return ".len() as u32,
    )?;
    assert!(
        lands_on(&def, "lib/Shapes.pm", pos_of(IMPORT_SHAPES_PM, "sub run")?.0),
        "same-name recursion must still navigate, got: {def}"
    );
    Ok(())
}
