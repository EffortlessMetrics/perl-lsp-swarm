//! One file, two URI spellings (#20028).
//!
//! VS Code escapes characters that a URI built from the disk path leaves
//! literal: it opens `/w/pro+j/x.pm` as `file:///w/pro%2Bj/x.pm`, and a
//! Windows drive as `d%3A`. The workspace scan indexes the disk file under
//! the literal spelling. If the two spellings get different keys, the open
//! file is indexed twice and the disk copy keeps answering after an unsaved
//! edit.
#![cfg(feature = "workspace")]

mod support;

use serde_json::{Value, json};
use std::time::{Duration, Instant};
use support::lsp_harness::LspHarness;
use support::test_workspace::TempWorkspace;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn timeout() -> Duration {
    let is_ci = std::env::var("CI").is_ok() || std::env::var("GITHUB_ACTIONS").is_ok();
    if is_ci { Duration::from_secs(15) } else { Duration::from_secs(8) }
}

fn symbols(
    harness: &mut LspHarness,
    query: &str,
) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let reply = harness.request_with_timeout(
        "workspace/symbol",
        json!({"query": query}),
        Duration::from_millis(1900),
    )?;
    Ok(reply.as_array().ok_or("workspace/symbol must return an array")?.clone())
}

fn symbol_uris(symbols: &[Value], name: &str) -> Vec<String> {
    symbols
        .iter()
        .filter(|item| item.get("name").and_then(Value::as_str) == Some(name))
        .filter_map(|item| item.pointer("/location/uri").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

/// Poll workspace/symbol until `name` resolves to exactly `expected`.
fn wait_for_symbol(harness: &mut LspHarness, name: &str, expected: &[&str]) -> TestResult {
    let deadline = Instant::now() + timeout();
    let mut last = Vec::new();
    while Instant::now() < deadline {
        last = symbol_uris(&symbols(harness, name)?, name);
        if last == expected {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(format!("`{name}` resolved to {last:?}, expected {expected:?}").into())
}

#[test]
fn an_escaped_open_document_replaces_its_literal_disk_copy() -> TestResult {
    let workspace = TempWorkspace::new()?;
    let lib_text = "package Lib;\nsub foo { 1 }\n1;\n";
    let caller_text = "use lib 'lib';\nuse Lib;\nLib::foo();\nLib::bar();\n";
    workspace.write("pro+j/lib/Lib.pm", lib_text)?;
    workspace.write("pro+j/caller.pl", caller_text)?;
    workspace.write("pro+j/lib/Base.pm", "package Base;\nsub base_sub { 1 }\n1;\n")?;

    let literal_root = workspace.uri("pro+j");
    let literal_lib = workspace.uri("pro+j/lib/Lib.pm");
    assert!(literal_lib.contains("/pro+j/"), "url must leave `+` literal: {literal_lib}");
    let escaped = |uri: &str| uri.replace("/pro+j", "/pro%2Bj");
    let (root, lib, caller) =
        (escaped(&literal_root), escaped(&literal_lib), escaped(&workspace.uri("pro+j/caller.pl")));

    let mut harness = LspHarness::new_raw();
    harness.request_with_timeout(
        "initialize",
        json!({
            "processId": std::process::id(),
            "capabilities": {},
            "rootUri": root,
            "workspaceFolders": [{"uri": root, "name": "pro+j"}]
        }),
        timeout(),
    )?;
    harness.notify("initialized", json!({}));
    // The scan reads the disk file and spells it from its path; the answer
    // takes the spelling of the workspace folder the client sent.
    wait_for_symbol(&mut harness, "foo", &[lib.as_str()])?;

    for (uri, text) in [(&lib, lib_text), (&caller, caller_text)] {
        harness.notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": uri, "languageId": "perl", "version": 1, "text": text}}),
        );
    }
    // An unsaved edit renames foo to bar.
    harness.notify(
        "textDocument/didChange",
        json!({
            "textDocument": {"uri": lib, "version": 2},
            "contentChanges": [{"text": "package Lib;\nuse parent -norequire, 'Base';\n\n\nsub bar { 1 }\n1;\n"}]
        }),
    );

    // One file, one entry, in the editor's spelling; the disk copy is gone.
    wait_for_symbol(&mut harness, "bar", &[lib.as_str()])?;
    let stale = symbol_uris(&symbols(&mut harness, "foo")?, "foo");
    assert!(stale.is_empty(), "the disk copy of the edited file still answers: {stale:?}");

    let at = |line: u32| json!({"textDocument": {"uri": caller}, "position": {"line": line, "character": 6}});
    let removed = harness.request("textDocument/definition", at(2))?;
    let removed_targets = removed.as_array().map_or(0, Vec::len);
    assert_eq!(removed_targets, 0, "definition of the removed sub answered: {removed}");

    let definition = harness.request("textDocument/definition", at(3))?.to_string();
    assert!(definition.contains(&format!("\"{lib}\"")), "definition of bar: {definition}");
    assert!(
        !definition.contains("/pro+j/"),
        "definition of bar uses the disk spelling: {definition}"
    );

    let mut references = at(3);
    references["context"] = json!({"includeDeclaration": true});
    let references = harness.request("textDocument/references", references)?;
    let locations = references.as_array().ok_or("references must return an array")?;
    let mut seen: Vec<(String, u64)> = Vec::new();
    for location in locations {
        let uri = location.get("uri").and_then(Value::as_str).ok_or("location without uri")?;
        let line =
            location.pointer("/range/start/line").and_then(Value::as_u64).unwrap_or(u64::MAX);
        assert!(!uri.contains("/pro+j/"), "reference in the disk spelling: {references}");
        assert!(!seen.contains(&(uri.to_owned(), line)), "duplicate reference: {references}");
        seen.push((uri.to_owned(), line));
    }
    assert!(seen.contains(&(lib.clone(), 4)), "the declaration of bar is missing: {references}");
    assert!(seen.contains(&(caller.clone(), 3)), "the call of bar is missing: {references}");

    // Type hierarchy looks the item's document up by the URI it handed out.
    let prepared = harness.request(
        "textDocument/prepareTypeHierarchy",
        json!({"textDocument": {"uri": lib}, "position": {"line": 0, "character": 9}}),
    )?;
    let item = prepared.get(0).ok_or_else(|| format!("no type hierarchy item: {prepared}"))?;
    let supertypes = harness.request("typeHierarchy/supertypes", json!({"item": item}))?;
    assert!(supertypes.to_string().contains("\"Base\""), "supertypes of Lib: {supertypes}");

    // A file rename edits the files that load the module, in the editor's spelling.
    let renamed = escaped(&workspace.uri("pro+j/lib/Renamed.pm"));
    let edit = harness.request(
        "workspace/willRenameFiles",
        json!({"files": [{"oldUri": lib, "newUri": renamed}]}),
    )?;
    let edit_text = edit.to_string();
    assert!(edit_text.contains(&format!("\"{caller}\"")), "willRenameFiles edits: {edit}");
    assert!(!edit_text.contains("/pro+j/"), "willRenameFiles in the disk spelling: {edit}");
    Ok(())
}
