//! Regression tests for #19838: go-to-definition and the document link on a `use`
//! line open the copy Perl would load for the calling file, spelled as the client
//! opened it.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::lsp_harness::{LspHarness, TempWorkspace};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const USE_LINE: &str = "use Foo::Util;\n";

/// `package <name>` with `sub marker` declared on zero-based line `line`.
fn module(name: &str, line: usize) -> String {
    let padding = "# padding\n".repeat(line.saturating_sub(1));
    format!("package {name};\n{padding}sub marker {{ return {line} }}\n1;\n")
}

fn config(include_paths: &[&str]) -> String {
    format!("[perl]\ninclude_paths = {}\n", json!(include_paths))
}

fn target(path: &str, line: u64) -> Vec<(String, u64)> {
    vec![(path.to_string(), line)]
}

struct Session {
    harness: LspHarness,
    workspace: TempWorkspace,
}

impl Session {
    /// Start a server over `folders` (paths relative to the temporary root).
    fn start(folders: &[&str], files: &[(&str, &str)]) -> Result<Self, Box<dyn std::error::Error>> {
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
        Ok(Self { harness, workspace })
    }

    /// Definition targets, as `(path relative to the root, line)`, for the module
    /// named on the first `use Module` line of `source`.
    fn definition(
        &mut self,
        relative: &str,
        source: &str,
    ) -> Result<Vec<(String, u64)>, Box<dyn std::error::Error>> {
        let uri = self.workspace.uri(relative);
        self.harness.open(&uri, source)?;
        self.harness.barrier();
        let line = source
            .lines()
            .position(|line| {
                line.strip_prefix("use ").is_some_and(|name| name.starts_with(char::is_uppercase))
            })
            .ok_or("no module is used in source")?;
        let result = self.harness.request_with_timeout(
            "textDocument/definition",
            json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": 6}}),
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

    /// Target, relative to the root, of the only document link in `source`.
    fn link_target(
        &mut self,
        relative: &str,
        source: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let uri = self.workspace.uri(relative);
        self.harness.open(&uri, source)?;
        self.harness.barrier();
        let links = self.harness.document_links(&uri)?;
        let [link] = links.as_array().ok_or("document links are not an array")?.as_slice() else {
            return Err(format!("expected one document link, got {links}").into());
        };
        self.resolve(link.clone())
    }

    /// Where `link` leads, relative to the root.
    fn resolve(&mut self, link: Value) -> Result<String, Box<dyn std::error::Error>> {
        let resolved = self.harness.resolve_document_link(link)?;
        let target = resolved["target"].as_str().ok_or("resolved link without target")?;
        let root = self.workspace.uri("");
        let root = root.trim_end_matches('/');
        Ok(target.strip_prefix(root).unwrap_or(target).trim_start_matches('/').to_string())
    }
}

/// The `use` line opens the copy Perl would load, even when another folder's `lib` comes first or a shadowed copy is open in a tab.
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
    )?;
    let own = target("B/lib/Foo/Util.pm", 0);
    assert_eq!(session.definition("B/one.pl", USE_LINE)?, own);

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
    assert_eq!(session.definition("B/two.pl", USE_LINE)?, own);
    Ok(())
}

/// The clickable link on a `use` line opens the copy in the folder of the document
/// that holds the link, whichever folder comes first and whichever copy is open.
#[test]
fn use_line_link_opens_the_callers_own_copy() -> TestResult {
    let copy_b = module("Foo::Util", 4);
    let mut session = Session::start(
        &["A", "B"],
        &[
            ("A/.perl-lsp.toml", &config(&["lib"])),
            ("A/lib/Foo/Util.pm", &module("Foo::Util", 2)),
            ("B/.perl-lsp.toml", &config(&["lib"])),
            ("B/lib/Foo/Util.pm", &copy_b),
        ],
    )?;
    assert_eq!(session.link_target("B/one.pl", USE_LINE)?, "B/lib/Foo/Util.pm");

    let open = session.workspace.uri("B/lib/Foo/Util.pm");
    session.harness.open(&open, &copy_b)?;
    assert_eq!(session.link_target("B/two.pl", USE_LINE)?, "B/lib/Foo/Util.pm");
    assert_eq!(session.link_target("A/one.pl", USE_LINE)?, "A/lib/Foo/Util.pm");
    Ok(())
}

/// The link follows the `use lib` and `no lib` lines above it, like
/// go-to-definition, whichever copy is open in a tab (#19984).
#[test]
fn use_line_link_follows_use_lib() -> TestResult {
    let test_copy = module("Foo::Util", 4);
    let mut session = Session::start(
        &["ws"],
        &[
            ("ws/.perl-lsp.toml", &config(&["lib"])),
            ("ws/lib/Foo/Util.pm", &module("Foo::Util", 2)),
            ("ws/t/lib/Foo/Util.pm", &test_copy),
        ],
    )?;
    let above = "use lib 't/lib';\nuse Foo::Util;\n";
    let after = "use Foo::Util;\nuse lib 't/lib';\n";
    let cancelled = "use lib 't/lib';\nno lib 't/lib';\nuse Foo::Util;\n";
    for round in ["closed", "open"] {
        for (name, source, expected) in [
            ("above", above, "ws/t/lib/Foo/Util.pm"),
            ("after", after, "ws/lib/Foo/Util.pm"),
            ("cancelled", cancelled, "ws/lib/Foo/Util.pm"),
        ] {
            let script = format!("ws/t/{name}_{round}.t");
            assert_eq!(session.link_target(&script, source)?, expected, "{script}");
            assert_eq!(session.definition(&script, source)?, target(expected, 0), "{script}");
        }
        let open = session.workspace.uri("ws/t/lib/Foo/Util.pm");
        session.harness.open(&open, &test_copy)?;
    }
    Ok(())
}

/// With several links to one module, each follows the lines above it. Once an
/// edit makes it unclear which one was meant, the configured copy opens.
#[test]
fn each_link_to_one_module_follows_its_own_line() -> TestResult {
    let mut session = Session::start(
        &["ws"],
        &[
            ("ws/.perl-lsp.toml", &config(&["lib"])),
            ("ws/lib/Foo/Util.pm", &module("Foo::Util", 2)),
            ("ws/t/lib/Foo/Util.pm", &module("Foo::Util", 4)),
        ],
    )?;
    let uri = session.workspace.uri("ws/t/twice.t");
    session.harness.open(&uri, "use Foo::Util;\nuse lib 't/lib';\nuse Foo::Util;\n")?;
    session.harness.barrier();
    let links = session.harness.document_links(&uri)?;
    let [first, second] = links.as_array().ok_or("links are not an array")?.as_slice() else {
        return Err(format!("expected two document links, got {links}").into());
    };
    assert_eq!(session.resolve(first.clone())?, "ws/lib/Foo/Util.pm");
    assert_eq!(session.resolve(second.clone())?, "ws/t/lib/Foo/Util.pm");

    let edited = "# added\nuse lib 't/lib';\n\nuse Foo::Util;\nuse Foo::Util;\n";
    session.harness.notify(
        "textDocument/didChange",
        json!({
            "textDocument": {"uri": uri, "version": 2},
            "contentChanges": [{"text": edited}]
        }),
    );
    session.harness.barrier();
    assert_eq!(session.resolve(second.clone())?, "ws/lib/Foo/Util.pm");
    Ok(())
}

/// A link sent before an edit follows its `use` line to where it is now.
#[test]
fn use_line_link_survives_an_edit_above_it() -> TestResult {
    let mut session = Session::start(
        &["ws"],
        &[
            ("ws/.perl-lsp.toml", &config(&["lib"])),
            ("ws/lib/Foo/Util.pm", &module("Foo::Util", 2)),
            ("ws/t/lib/Foo/Util.pm", &module("Foo::Util", 4)),
        ],
    )?;
    let uri = session.workspace.uri("ws/t/edited.t");
    session.harness.open(&uri, "use lib 't/lib';\nuse Foo::Util;\n")?;
    session.harness.barrier();
    let links = session.harness.document_links(&uri)?;
    let link = links.get(0).ok_or("no document link")?.clone();
    for (version, edited, expected) in [
        (2, "use lib 't/lib';\n# added\nno lib 't/lib';\nuse Foo::Util;\n", "ws/lib/Foo/Util.pm"),
        (3, "# added\n\nuse lib 't/lib';\nuse Foo::Util;\n", "ws/t/lib/Foo/Util.pm"),
    ] {
        session.harness.notify(
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": uri, "version": version},
                "contentChanges": [{"text": edited}]
            }),
        );
        session.harness.barrier();
        assert_eq!(session.resolve(link.clone())?, expected, "{edited}");
    }
    Ok(())
}

/// Controls: with no copy in the caller's folder, another folder's module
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
    )?;
    assert_eq!(session.definition("B/one.pl", USE_LINE)?, target("A/lib/Foo/Util.pm", 0));
    let unsaved = session.workspace.uri("B/lib/Fresh.pm");
    session.harness.open(&unsaved, &module("Fresh", 2))?;
    assert_eq!(session.definition("B/two.pl", "use Fresh;\n")?, target("B/lib/Fresh.pm", 0));
    Ok(())
}

/// In a project opened through a symlink, the `use` line returns to the
/// tab the editor already has instead of opening the file under its real path.
#[cfg(unix)]
#[test]
fn use_line_keeps_the_open_path_of_a_symlinked_project() -> TestResult {
    let util = module("Foo::Util", 2);
    let mut session = Session::start(
        &["link"],
        &[("real/.perl-lsp.toml", &config(&["lib"])), ("real/lib/Foo/Util.pm", &util)],
    )?;
    let link = session.workspace.dir.path().join("link");
    std::os::unix::fs::symlink(session.workspace.dir.path().join("real"), link)?;
    let open = session.workspace.uri("link/lib/Foo/Util.pm");
    session.harness.open(&open, &util)?;
    assert_eq!(session.definition("link/one.pl", USE_LINE)?, target("link/lib/Foo/Util.pm", 0));
    Ok(())
}

/// With one file open under both its real path and the project's symlink, the
/// answer is the project's spelling, not whichever tab comes first (#19984).
#[cfg(unix)]
#[test]
fn use_line_prefers_the_projects_spelling_when_both_are_open() -> TestResult {
    let mut session = Session::start(&["link"], &[("real/.perl-lsp.toml", &config(&["lib"]))])?;
    let root = session.workspace.dir.path().to_path_buf();
    std::os::unix::fs::symlink(root.join("real"), root.join("link"))?;
    // The open tabs have no fixed order, so one module could pass by luck.
    for name in ["One", "Two", "Three", "Four", "Five", "Six"] {
        let source = module(name, 2);
        session.workspace.write(&format!("real/lib/{name}.pm"), &source)?;
        for folder in ["real", "link"] {
            let uri = session.workspace.uri(&format!("{folder}/lib/{name}.pm"));
            session.harness.open(&uri, &source)?;
        }
        let script = format!("use {name};\n");
        let expected = format!("link/lib/{name}.pm");
        assert_eq!(session.link_target(&format!("link/{name}.pl"), &script)?, expected);
    }
    Ok(())
}
