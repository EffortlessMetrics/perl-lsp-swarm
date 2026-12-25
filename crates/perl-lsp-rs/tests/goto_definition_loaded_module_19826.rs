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

/// #19838: the `use` line follows the same rule as the call below it, even when
/// another folder's `lib` comes first or a shadowed copy is open in a tab.
#[test]
fn use_line_opens_the_callers_own_copy() -> TestResult {
    let old = module("Foo::Util", 5);
    let mut session = Session::start(
        &["A", "B"],
        &[
            ("A/.perl-lsp.toml", &config(&["lib"])),
            ("A/lib/Foo/Util.pm", &module("Foo::Util", 2)),
            ("B/.perl-lsp.toml", &config(&["lib", "old"])),
            ("B/lib/Foo/Util.pm", &module("Foo::Util", 4)),
            ("B/old/Foo/Util.pm", &old),
        ],
        &["A/lib/Foo/Util.pm", "B/lib/Foo/Util.pm", "B/old/Foo/Util.pm"],
    )?;
    let own = target("B/lib/Foo/Util.pm", 0);
    assert_eq!(session.definition("B/one.pl", QUALIFIED, "use Foo::Util")?, own);

    // The ambiguity notice still names the copy that was opened.
    let start = std::time::Instant::now();
    let selected = format!("Selected: {}", session.workspace.uri("B/lib/Foo/Util.pm"));
    let mut announced = false;
    while !announced && start.elapsed() < Duration::from_secs(5) {
        announced = session
            .harness
            .drain_notifications(Some("window/logMessage"), 100)
            .iter()
            .any(|notice| notice["params"]["message"].to_string().contains(&selected));
    }
    assert!(announced, "expected an ambiguity notice with {selected}");

    let old_uri = session.workspace.uri("B/old/Foo/Util.pm");
    session.harness.open(&old_uri, &old)?;
    assert_eq!(session.definition("B/two.pl", QUALIFIED, "use Foo::Util")?, own);
    Ok(())
}

/// #19838 controls: with no copy in the caller's folder, another folder's module
/// and an unsaved open module are still found.
#[test]
fn use_line_still_reaches_other_folders_and_unsaved_modules() -> TestResult {
    let mut session = Session::start(
        &["A", "B"],
        &[
            ("A/.perl-lsp.toml", &config(&["lib"])),
            ("A/lib/Foo/Util.pm", &module("Foo::Util", 2)),
            ("B/.perl-lsp.toml", &config(&["lib"])),
        ],
        &["A/lib/Foo/Util.pm"],
    )?;
    assert_eq!(
        session.definition("B/one.pl", QUALIFIED, "use Foo::Util")?,
        target("A/lib/Foo/Util.pm", 0)
    );
    let unsaved = session.workspace.uri("B/lib/Fresh.pm");
    session.harness.open(&unsaved, &module("Fresh", 2))?;
    assert_eq!(
        session.definition("B/two.pl", "use Fresh;\n", "use Fresh")?,
        target("B/lib/Fresh.pm", 0)
    );
    Ok(())
}

/// #19838: in a project opened through a symlink, the `use` line returns to the
/// tab the editor already has instead of opening the file under its real path.
#[cfg(unix)]
#[test]
fn use_line_keeps_the_open_path_of_a_symlinked_project() -> TestResult {
    let util = module("Foo::Util", 2);
    let mut session = Session::start(
        &["link"],
        &[("real/.perl-lsp.toml", &config(&["lib"])), ("real/lib/Foo/Util.pm", &util)],
        &[],
    )?;
    let link = session.workspace.dir.path().join("link");
    std::os::unix::fs::symlink(session.workspace.dir.path().join("real"), link)?;
    let open = session.workspace.uri("link/lib/Foo/Util.pm");
    session.harness.open(&open, &util)?;
    assert_eq!(
        session.definition("link/one.pl", QUALIFIED, "use Foo::Util")?,
        target("link/lib/Foo/Util.pm", 0)
    );
    Ok(())
}
