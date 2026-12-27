//! Regression tests for #19826: when several indexed files define the same
//! package, go-to-definition on a call opens the copy Perl would load through
//! the caller's effective include roots, not whichever copy the index lists first.
//!
//! Every fixture puts `sub marker` on a different line in each copy, and every
//! ordering case runs in both directions, so an implementation that ignores the
//! include roots cannot pass by luck of index order.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::lsp_harness::{LspHarness, TempWorkspace};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// `package <name>` with `sub marker` declared on zero-based line `line`.
fn module(name: &str, line: usize) -> String {
    let padding = "# padding\n".repeat(line.saturating_sub(1));
    format!("package {name};\n{padding}sub marker {{ return {line} }}\n1;\n")
}

struct Session {
    harness: LspHarness,
    workspace: TempWorkspace,
}

impl Session {
    /// Start a server over `folders` (paths relative to the temporary root),
    /// index `modules`, and leave every module closed.
    fn start(
        folders: &[&str],
        files: &[(&str, &str)],
        modules: &[&str],
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let workspace = TempWorkspace::new()?;
        for (relative, source) in files {
            workspace.write(relative, source)?;
        }
        let folders: Vec<Value> = folders
            .iter()
            .map(|folder| json!({"uri": workspace.uri(folder), "name": folder}))
            .collect();
        let mut harness = LspHarness::new_raw();
        harness.request_with_timeout(
            "initialize",
            json!({
                "processId": std::process::id(),
                "capabilities": {},
                "workspaceFolders": folders
            }),
            Duration::from_secs(5),
        )?;
        harness.notify("initialized", json!({}));
        for relative in modules {
            harness.wait_for_symbol(
                "marker",
                Some(&workspace.uri(relative)),
                Duration::from_secs(10),
            )?;
        }
        Ok(Self { harness, workspace })
    }

    /// Definition targets, as `(path relative to the root, line)`, for the last
    /// occurrence of `needle` in `source`, with the cursor on its final letter.
    fn definition(
        &mut self,
        relative: &str,
        source: &str,
        needle: &str,
    ) -> Result<Vec<(String, u64)>, Box<dyn std::error::Error>> {
        let uri = self.workspace.uri(relative);
        self.harness.open(&uri, source)?;
        self.harness.barrier();
        let offset = source.rfind(needle).ok_or("needle not in source")? + needle.len() - 1;
        let before = &source[..offset];
        let line = before.matches('\n').count();
        let character = offset - before.rfind('\n').map_or(0, |newline| newline + 1);
        let result = self.harness.request_with_timeout(
            "textDocument/definition",
            json!({
                "textDocument": {"uri": uri},
                "position": {"line": line, "character": character}
            }),
            Duration::from_secs(5),
        )?;
        let root = self.workspace.uri("");
        let root = root.trim_end_matches('/');
        result
            .as_array()
            .into_iter()
            .flatten()
            .map(|location| {
                let uri = location["uri"].as_str().ok_or("location without uri")?;
                let line =
                    location["range"]["start"]["line"].as_u64().ok_or("location without line")?;
                let path = uri.strip_prefix(root).unwrap_or(uri).trim_start_matches('/');
                Ok((path.to_string(), line))
            })
            .collect()
    }
}

fn config(include_paths: &[&str]) -> String {
    format!("[perl]\ninclude_paths = {}\n", json!(include_paths))
}

fn target(path: &str, line: u64) -> Vec<(String, u64)> {
    vec![(path.to_string(), line)]
}

/// Two copies in one folder, one caller; returns the call's targets.
fn two_copies(
    include_paths: &[&str],
    caller: &str,
    needle: &str,
) -> Result<Vec<(String, u64)>, Box<dyn std::error::Error>> {
    let mut session = Session::start(
        &["ws"],
        &[
            ("ws/.perl-lsp.toml", &config(include_paths)),
            ("ws/a_old/Foo/Util.pm", &module("Foo::Util", 2)),
            ("ws/lib/Foo/Util.pm", &module("Foo::Util", 4)),
            ("ws/smoke.pl", caller),
        ],
        &["ws/a_old/Foo/Util.pm", "ws/lib/Foo/Util.pm"],
    )?;
    session.definition("ws/smoke.pl", caller, needle)
}

const QUALIFIED: &str = "use Foo::Util;\nFoo::Util::marker();\n";

#[test]
fn qualified_call_opens_the_copy_on_the_include_path() -> TestResult {
    assert_eq!(two_copies(&["lib"], QUALIFIED, "marker")?, target("ws/lib/Foo/Util.pm", 4));
    assert_eq!(two_copies(&["a_old"], QUALIFIED, "marker")?, target("ws/a_old/Foo/Util.pm", 2));
    Ok(())
}

#[test]
fn include_path_order_decides_between_two_reachable_copies() -> TestResult {
    let lib_first = two_copies(&["lib", "a_old"], QUALIFIED, "marker")?;
    assert_eq!(lib_first, target("ws/lib/Foo/Util.pm", 4));
    let old_first = two_copies(&["a_old", "lib"], QUALIFIED, "marker")?;
    assert_eq!(old_first, target("ws/a_old/Foo/Util.pm", 2));
    Ok(())
}

#[test]
fn lexical_use_lib_outranks_the_configured_include_path() -> TestResult {
    let old = "use lib 'a_old';\nuse Foo::Util;\nFoo::Util::marker();\n";
    assert_eq!(two_copies(&["lib"], old, "marker")?, target("ws/a_old/Foo/Util.pm", 2));
    let lib = "use lib 'lib';\nuse Foo::Util;\nFoo::Util::marker();\n";
    assert_eq!(two_copies(&["a_old"], lib, "marker")?, target("ws/lib/Foo/Util.pm", 4));
    Ok(())
}

#[test]
fn class_method_and_imported_calls_follow_the_include_path() -> TestResult {
    for caller in [
        "use Foo::Util;\nFoo::Util->marker();\n",
        "use Foo::Util qw(marker);\nmarker();\n",
        "package Kid;\nuse parent 'Foo::Util';\nsub go { my $self = shift; $self->marker(); }\n",
    ] {
        let lib = two_copies(&["lib"], caller, "marker")?;
        assert_eq!(lib, target("ws/lib/Foo/Util.pm", 4), "{caller}");
        let old = two_copies(&["a_old"], caller, "marker")?;
        assert_eq!(old, target("ws/a_old/Foo/Util.pm", 2), "{caller}");
    }
    Ok(())
}

/// Each folder holds both copies and is configured for the opposite one.
#[test]
fn each_workspace_folder_uses_its_own_include_paths() -> TestResult {
    let mut session = Session::start(
        &["A", "B"],
        &[
            ("A/.perl-lsp.toml", &config(&["inc-a"])),
            ("A/inc-a/Foo/Util.pm", &module("Foo::Util", 2)),
            ("A/inc-b/Foo/Util.pm", &module("Foo::Util", 3)),
            ("A/smoke.pl", QUALIFIED),
            ("B/.perl-lsp.toml", &config(&["inc-b"])),
            ("B/inc-a/Foo/Util.pm", &module("Foo::Util", 4)),
            ("B/inc-b/Foo/Util.pm", &module("Foo::Util", 5)),
            ("B/smoke.pl", QUALIFIED),
        ],
        &[
            "A/inc-a/Foo/Util.pm",
            "A/inc-b/Foo/Util.pm",
            "B/inc-a/Foo/Util.pm",
            "B/inc-b/Foo/Util.pm",
        ],
    )?;
    assert_eq!(
        session.definition("A/smoke.pl", QUALIFIED, "marker")?,
        target("A/inc-a/Foo/Util.pm", 2)
    );
    assert_eq!(
        session.definition("B/smoke.pl", QUALIFIED, "marker")?,
        target("B/inc-b/Foo/Util.pm", 5)
    );
    Ok(())
}

/// Relative include paths belong to the caller's folder: the same `lib` in
/// another folder is not a competing root.
#[test]
fn the_same_relative_include_path_stays_in_the_callers_folder() -> TestResult {
    let mut session = Session::start(
        &["A", "B"],
        &[
            ("A/.perl-lsp.toml", &config(&["lib"])),
            ("A/lib/Foo/Util.pm", &module("Foo::Util", 2)),
            ("A/smoke.pl", QUALIFIED),
            ("B/.perl-lsp.toml", &config(&["lib"])),
            ("B/lib/Foo/Util.pm", &module("Foo::Util", 4)),
            ("B/smoke.pl", QUALIFIED),
        ],
        &["A/lib/Foo/Util.pm", "B/lib/Foo/Util.pm"],
    )?;
    for (folder, line) in [("A", 2), ("B", 4)] {
        assert_eq!(
            session.definition(&format!("{folder}/smoke.pl"), QUALIFIED, "marker")?,
            target(&format!("{folder}/lib/Foo/Util.pm"), line)
        );
    }
    Ok(())
}

/// An editor tab on the shadowed copy does not change what Perl loads.
#[test]
fn an_open_shadowed_copy_does_not_win() -> TestResult {
    let old = module("Foo::Util", 2);
    let mut session = Session::start(
        &["ws"],
        &[
            ("ws/.perl-lsp.toml", &config(&["lib", "a_old"])),
            ("ws/a_old/Foo/Util.pm", &old),
            ("ws/lib/Foo/Util.pm", &module("Foo::Util", 4)),
            ("ws/smoke.pl", QUALIFIED),
        ],
        &["ws/a_old/Foo/Util.pm", "ws/lib/Foo/Util.pm"],
    )?;
    let old_uri = session.workspace.uri("ws/a_old/Foo/Util.pm");
    session.harness.open(&old_uri, &old)?;
    assert_eq!(
        session.definition("ws/smoke.pl", QUALIFIED, "marker")?,
        target("ws/lib/Foo/Util.pm", 4)
    );
    Ok(())
}

/// A file that defines the package itself is running its own copy.
#[test]
fn a_definition_in_the_calling_file_wins() -> TestResult {
    let caller = "package Foo::Util;\nsub marker { 1 }\npackage main;\nFoo::Util::marker();\n";
    assert_eq!(two_copies(&["lib"], caller, "marker")?, target("ws/smoke.pl", 1));
    Ok(())
}

/// Reopening a loaded package in the script adds to it. The parents its module
/// file declared still apply, on the include path or off it.
#[test]
fn reopening_a_parent_package_keeps_its_inherited_methods() -> TestResult {
    let caller = "use Kid;\n{ package Mid; sub extra { 1 } }\nKid->marker();\n";
    for include_path in ["lib", "elsewhere"] {
        let mut session = Session::start(
            &["ws"],
            &[
                ("ws/.perl-lsp.toml", &config(&[include_path])),
                ("ws/lib/Base.pm", &module("Base", 2)),
                ("ws/lib/Mid.pm", "package Mid;\nuse parent 'Base';\n1;\n"),
                ("ws/lib/Kid.pm", "package Kid;\nuse parent 'Mid';\n1;\n"),
            ],
            &["ws/lib/Base.pm"],
        )?;
        assert_eq!(
            session.definition("ws/script.pl", caller, "marker")?,
            target("ws/lib/Base.pm", 2),
            "{include_path}"
        );
    }
    Ok(())
}

/// `lib/Mid.pm` inherits from `Base`, and the calling file declares `Mid` too.
/// Returns where `needle` in `caller` leads (#19984).
fn reopened_mid(
    caller_path: &str,
    caller: &str,
    needle: &str,
) -> Result<Vec<(String, u64)>, Box<dyn std::error::Error>> {
    let base = "package Base;\nsub marker { 1 }\nsub base_only { 1 }\n1;\n";
    let extra = "package Extra;\n\n\nsub marker { 1 }\nsub extra_only { 1 }\n1;\n";
    let mut session = Session::start(
        &["ws"],
        &[
            ("ws/.perl-lsp.toml", &config(&["lib"])),
            ("ws/lib/Base.pm", base),
            ("ws/lib/Extra.pm", extra),
            ("ws/lib/Mid.pm", "package Mid;\nuse parent 'Base';\nsub mid { 1 }\n1;\n"),
        ],
        &["ws/lib/Base.pm", "ws/lib/Extra.pm"],
    )?;
    let mid = session.workspace.uri("ws/lib/Mid.pm");
    session.harness.wait_for_symbol("mid", Some(&mid), Duration::from_secs(10))?;
    session.definition(caller_path, caller, needle)
}

/// `use parent` and `push @ISA` in a script add to the parents the module set,
/// so the module's parents are searched first and both are searched.
#[test]
fn parents_added_by_the_script_follow_the_modules_own() -> TestResult {
    for added in ["use parent 'Extra';", "our @ISA; push @ISA, 'Extra';"] {
        for (method, expected) in [
            ("marker", target("ws/lib/Base.pm", 1)),
            ("base_only", target("ws/lib/Base.pm", 2)),
            ("extra_only", target("ws/lib/Extra.pm", 4)),
        ] {
            let caller = format!("use Mid;\n{{ package Mid; {added} }}\nMid->{method}();\n");
            assert_eq!(reopened_mid("ws/script.pl", &caller, method)?, expected, "{caller}");
        }
    }
    Ok(())
}

/// Parents are searched in the order Perl adds them. A `use parent` above the
/// line that loads the module runs first; `push @ISA` waits for every `use`.
#[test]
fn parents_added_before_the_module_loads_come_first() -> TestResult {
    let (base, extra) = (target("ws/lib/Base.pm", 1), target("ws/lib/Extra.pm", 3));
    for (above, expected) in [
        ("{ package Mid; use parent 'Extra'; }\nuse Mid;", &extra),
        ("package Mid { use parent 'Extra'; }\nuse Mid;", &extra),
        ("{ package Mid; use parent 'Extra'; }\nuse parent 'Mid';", &extra),
        ("use Mid 1.2;\n{ package Mid; use parent 'Extra'; }", &base),
        ("use parent -norequire, 'Base';\nuse Mid;\n{ package Mid; use parent 'Extra'; }", &base),
        ("require 'Mid.pm';\n{ package Mid; our @ISA; push @ISA, 'Extra'; }", &base),
        ("{ package Mid; our @ISA; require Mid; push @ISA, 'Extra'; }", &base),
        (
            "{ package Other; our @ISA = 'Base'; }\nrequire Mid;\n\
             { package Mid; our @ISA; push @ISA, 'Extra'; }",
            &base,
        ),
        ("use base 'Mid';\n{ package Mid; use parent 'Extra'; }", &base),
        ("require Mid;\n{ package Mid; use parent 'Extra'; }", &extra),
        ("{ package Mid; our @ISA; push @ISA, 'Extra'; }\nrequire 'Mid.pm';", &extra),
        ("{ package Mid; our @ISA; push @ISA, 'Extra'; }\nuse Mid;", &base),
        ("{ package Mid; our @ISA; push @ISA, 'Extra'; }\nBEGIN { require Mid; }", &base),
        ("require Mid;\n{ package Mid; our @ISA; push @ISA, 'Extra'; }", &base),
    ] {
        let caller = format!("{above}\nMid->marker();\n");
        assert_eq!(&reopened_mid("ws/script.pl", &caller, "marker")?, expected, "{caller}");
        // Whichever comes first, the parents from the other file still count.
        for (method, path, line) in
            [("base_only", "ws/lib/Base.pm", 2), ("extra_only", "ws/lib/Extra.pm", 4)]
        {
            let caller = format!("{above}\nMid->{method}();\n");
            let found = reopened_mid("ws/script.pl", &caller, method)?;
            assert_eq!(found, target(path, line), "{caller}");
        }
    }
    Ok(())
}

/// A script that declares a package without loading the module of that name
/// runs with its own parents only.
#[test]
fn a_package_the_script_never_loads_keeps_only_its_own_parents() -> TestResult {
    for unloaded in [
        "{ package Mid; use parent 'Extra'; }",
        "package Mid; use parent -norequire, 'Extra'; package main;",
        "use parent -norequire, 'Mid';\n{ package Mid; use parent 'Extra'; }",
    ] {
        let caller = format!("{unloaded}\nMid->marker();\n");
        let found = reopened_mid("ws/script.pl", &caller, "marker")?;
        assert_eq!(found, target("ws/lib/Extra.pm", 3), "{caller}");
    }
    Ok(())
}

/// Assigning `@ISA` in the script replaces the module's parents.
#[test]
fn parents_assigned_by_the_script_replace_the_modules_own() -> TestResult {
    let caller = "use Mid;\n{ package Mid; our @ISA = ('Extra'); }\nMid->marker();\n";
    assert_eq!(reopened_mid("ws/script.pl", caller, "marker")?, target("ws/lib/Extra.pm", 3));
    Ok(())
}

/// A second copy of the module doesn't load the first one: inside that copy,
/// only its own parents count.
#[test]
fn another_copy_of_the_module_keeps_its_own_parents() -> TestResult {
    let copy = "package Mid;\nuse parent 'Extra';\nsub go { Mid->marker() }\n1;\n";
    assert_eq!(reopened_mid("ws/old/Mid.pm", copy, "marker")?, target("ws/lib/Extra.pm", 3));
    Ok(())
}

/// Perl can't load a module that was never saved, so a call opens the copy on
/// disk, as the `use` line does. With no copy on disk the unsaved one answers.
#[test]
fn an_unsaved_module_does_not_hide_the_one_on_disk() -> TestResult {
    let mut session = Session::start(
        &["ws"],
        &[
            ("ws/.perl-lsp.toml", &config(&["lib", "a_old"])),
            ("ws/a_old/Foo/Util.pm", &module("Foo::Util", 2)),
        ],
        &["ws/a_old/Foo/Util.pm"],
    )?;
    for (path, source) in [
        ("ws/lib/Foo/Util.pm", module("Foo::Util", 4)),
        ("ws/a_other/Fresh.pm", module("Fresh", 2)),
        ("ws/lib/Fresh.pm", module("Fresh", 4)),
    ] {
        let uri = session.workspace.uri(path);
        session.harness.open(&uri, &source)?;
        session.harness.wait_for_symbol("marker", Some(&uri), Duration::from_secs(10))?;
    }
    let on_disk = target("ws/a_old/Foo/Util.pm", 2);
    assert_eq!(session.definition("ws/smoke.pl", QUALIFIED, "marker")?, on_disk);
    let opened = session.definition("ws/use.pl", QUALIFIED, "use Foo::Util")?;
    assert_eq!(opened, target("ws/a_old/Foo/Util.pm", 0));

    let fresh = "use Fresh;\nFresh::marker();\n";
    assert_eq!(session.definition("ws/fresh.pl", fresh, "marker")?, target("ws/lib/Fresh.pm", 4));
    Ok(())
}

/// A package defined in one file resolves there even off the include path.
#[test]
fn a_package_defined_in_one_file_still_resolves() -> TestResult {
    let mut session = Session::start(
        &["ws"],
        &[("ws/.perl-lsp.toml", &config(&["lib"])), ("ws/a_old/Solo.pm", &module("Solo", 2))],
        &["ws/a_old/Solo.pm"],
    )?;
    let solo = "use Solo;\nSolo::marker();\n";
    assert_eq!(session.definition("ws/solo.pl", solo, "marker")?, target("ws/a_old/Solo.pm", 2));
    Ok(())
}

/// The loaded copy lacks the sub, so no candidate is right. The answer stays in
/// index order: a copy further along the include path is shadowed, and changing
/// which one is next in line must not change the result.
#[test]
fn a_shadowed_copy_is_not_promoted_when_the_loaded_one_lacks_the_sub() -> TestResult {
    let mut session = Session::start(
        &["ws"],
        &[
            ("ws/.perl-lsp.toml", &config(&["lib"])),
            ("ws/a_old/Foo/Util.pm", &module("Foo::Util", 2)),
            ("ws/lib/Foo/Util.pm", "package Foo::Util;\nsub other { 1 }\n1;\n"),
            ("ws/x/Foo/Util.pm", &module("Foo::Util", 3)),
        ],
        &["ws/a_old/Foo/Util.pm", "ws/x/Foo/Util.pm"],
    )?;
    let mut answer = |next: &str| {
        let caller = format!("use lib '{next}';\nuse lib 'lib';\n{QUALIFIED}");
        session.definition(&format!("ws/{next}.pl"), &caller, "marker")
    };
    let old_next = answer("a_old")?;
    assert_eq!(old_next.len(), 1, "a call with no loaded definition still resolves");
    assert_eq!(old_next, answer("x")?);
    Ok(())
}

/// The include root and the indexed file spell the same directory differently.
#[cfg(unix)]
#[test]
fn an_include_path_through_a_symlink_finds_the_indexed_copy() -> TestResult {
    let workspace_files: [(&str, &str); 4] = [
        ("ws/.perl-lsp.toml", &config(&["current"])),
        ("ws/a_old/Foo/Util.pm", &module("Foo::Util", 2)),
        ("ws/v2/Foo/Util.pm", &module("Foo::Util", 4)),
        ("ws/smoke.pl", QUALIFIED),
    ];
    let mut session =
        Session::start(&["ws"], &workspace_files, &["ws/a_old/Foo/Util.pm", "ws/v2/Foo/Util.pm"])?;
    let root = session.workspace.dir.path().join("ws");
    std::os::unix::fs::symlink(root.join("v2"), root.join("current"))?;
    let targets = session.definition("ws/smoke.pl", QUALIFIED, "marker")?;
    assert_eq!(targets, target("ws/v2/Foo/Util.pm", 4));
    Ok(())
}
