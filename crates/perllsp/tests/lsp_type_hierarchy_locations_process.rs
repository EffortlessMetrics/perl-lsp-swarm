//! Type hierarchy results through the exact public process open the package
//! declaration they name, in whichever file declares it (#19166).

#![deny(clippy::map_err_ignore)]

#[path = "support/real_process.rs"]
mod real_process;

use anyhow::{Context, Result, ensure};
use real_process::RealProcessClient;
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, Instant};

const GRAND_AND_PARENT: &str =
    "# \u{1f600}\npackage Grand;\n\u{c}\npackage OpenParent;\nour @ISA = ('Grand');\n1;\n";
const CLOSED: &str = "# one\npackage Closed;\nsub Parent { 1 }\npackage Closed::Parent;\nuse parent 'Closed::Grand';\n1;\n";
const CLOSED_GRAND: &str = "\n\n\npackage Closed::Grand;\n1;\n";
const SCRIPT: &str = "# script\nuse parent -norequire, 'OpenParent';\n1;\n";
const KID: &str = "# kid\npackage Kid;\nuse parent -norequire, 'OpenParent', 'Closed::Parent', 'Local', 'Nowhere';\n\"\u{1f600}\"; package Local { sub x { 1 } }\n1;\n";

fn timeout() -> Duration {
    Duration::from_secs(10)
}

fn request(client: &mut RealProcessClient, method: &str, params: Value) -> Result<Value> {
    let response = client.request(json!(method), method, params, timeout())?;
    ensure!(response.get("error").is_none(), "{method} failed: {response}");
    response.get("result").cloned().context("response omitted result")
}

fn file_uri(path: &Path) -> Result<String> {
    url::Url::from_file_path(path)
        .map(String::from)
        .map_err(|()| anyhow::anyhow!("{} is not a file URI", path.display()))
}

fn open(client: &mut RealProcessClient, uri: &str, text: &str) -> Result<()> {
    client.notify(
        "textDocument/didOpen",
        json!({
            "textDocument": { "uri": uri, "languageId": "perl", "version": 1, "text": text }
        }),
    )
}

fn related(client: &mut RealProcessClient, direction: &str, item: &Value) -> Result<Vec<Value>> {
    let result = request(client, &format!("typeHierarchy/{direction}"), json!({ "item": item }))?;
    result.as_array().cloned().with_context(|| format!("{direction} is not a list: {result}"))
}

fn named(items: &[Value], name: &str) -> Result<Value> {
    items
        .iter()
        .find(|item| item["name"] == name)
        .cloned()
        .with_context(|| format!("no `{name}` in {items:?}"))
}

/// The row of `package <name>` in the literal text, and the UTF-16 column of
/// `package` in it.
fn declaration(text: &str, name: &str) -> Result<Value> {
    let needle = format!("package {name}");
    text.split('\n')
        .zip(0u64..)
        .find_map(|(line, row)| {
            let byte = line.find(&needle)?;
            let character = line[..byte].encode_utf16().count();
            Some(json!({ "line": row, "character": character }))
        })
        .with_context(|| format!("fixture does not declare {name}"))
}

fn assert_opens(item: &Value, uri: &str, text: &str) -> Result<()> {
    let name = item["name"].as_str().context("item has no name")?;
    ensure!(item["uri"] == uri, "`{name}` must open {uri}: {item}");
    let start = declaration(text, name)?;
    ensure!(item["range"]["start"] == start, "`{name}` must open its declaration: {item}");
    let line = start["line"].as_u64().context("line")?;
    let column = start["character"].as_u64().context("column")? + "package ".len() as u64;
    let end = column + name.len() as u64;
    ensure!(
        item["selectionRange"]
            == json!({
                "start": { "line": line, "character": column },
                "end": { "line": line, "character": end }
            }),
        "`{name}` must select its name: {item}"
    );
    let range_end = &item["range"]["end"];
    ensure!(
        (range_end["line"].as_u64(), range_end["character"].as_u64()) >= (Some(line), Some(end)),
        "`{name}` range must contain its name: {item}"
    );
    Ok(())
}

/// `lib/Zed/Base.pm` is where Perl loads the class from. Other files reopen or
/// mock it, and sort before it or are open.
#[test]
fn a_parent_opens_its_module_file_and_follows_unsaved_edits() -> Result<()> {
    const BASE: &str = "# real\n\npackage Zed::Base;\nuse parent -norequire, 'Old';\n1;\n";
    const PATCH: &str = "package Zed::Base;\nsub patched { 1 }\n1;\n";
    const CHILD: &str = "package Child;\nuse lib 'lib';\nuse parent 'Zed::Base';\n1;\n";

    let mut client = RealProcessClient::spawn_exact()?;
    // `@` has two valid URI spellings.
    let root = client.workspace_path().canonicalize()?.join("a@b");
    for dir in ["lib/Zed", "bin", "inc", "t"] {
        std::fs::create_dir_all(root.join(dir))?;
    }
    std::fs::write(root.join("lib/Zed/Base.pm"), BASE)?;
    for patch in ["bin/patch.pm", "inc/patch.pm", "lib/Aaa.pm", "t/mock.t"] {
        std::fs::write(root.join(patch), PATCH)?;
    }
    let root_uri = file_uri(&root)?;
    let base_uri = file_uri(&root.join("lib/Zed/Base.pm"))?;
    let child_uri = file_uri(&root.join("child.pl"))?;
    request(
        &mut client,
        "initialize",
        json!({
            "processId": null, "rootUri": root_uri, "capabilities": {},
            "workspaceFolders": [{ "uri": root_uri, "name": "fixture" }]
        }),
    )?;
    client.notify("initialized", json!({}))?;
    open(&mut client, &file_uri(&root.join("t/mock.t"))?, PATCH)?;
    open(&mut client, &child_uri, CHILD)?;

    let deadline = Instant::now() + timeout();
    let base = loop {
        let prepared = request(
            &mut client,
            "textDocument/prepareTypeHierarchy",
            json!({
                "textDocument": { "uri": child_uri }, "position": { "line": 0, "character": 9 }
            }),
        )?;
        let child = named(prepared.as_array().map_or(&[], Vec::as_slice), "Child")?;
        let base = named(&related(&mut client, "supertypes", &child)?, "Zed::Base")?;
        if base["uri"] == base_uri.as_str() {
            break base;
        }
        ensure!(Instant::now() < deadline, "module file never chosen: {base}");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_opens(&base, &base_uri, BASE)?;
    named(&related(&mut client, "supertypes", &base)?, "Old")?;

    // The same file opened under the other spelling, with an unsaved change.
    let respelled = if base_uri.contains("a@b") {
        base_uri.replace("a@b", "a%40b")
    } else {
        base_uri.replace("a%40b", "a@b")
    };
    ensure!(respelled != base_uri, "fixture path has one spelling: {base_uri}");
    open(&mut client, &respelled, &BASE.replace("'Old'", "'New'"))?;
    let deadline = Instant::now() + timeout();
    loop {
        let parents = related(&mut client, "supertypes", &base)?;
        if named(&parents, "New").is_ok() {
            break;
        }
        ensure!(Instant::now() < deadline, "saved text still answers: {parents:?}");
        std::thread::sleep(Duration::from_millis(20));
    }

    ensure!(request(&mut client, "shutdown", Value::Null)?.is_null());
    client.notify("exit", Value::Null)?;
    ensure!(client.wait_for_exit(timeout())?.success(), "server did not exit cleanly");
    client.assert_transport_clean()
}

#[test]
fn related_types_open_their_own_package_declaration() -> Result<()> {
    let mut client = RealProcessClient::spawn_exact()?;
    let root = client.workspace_path().canonicalize()?;
    std::fs::create_dir_all(root.join("lib/Closed"))?;
    std::fs::write(root.join("lib/Closed/Parent.pm"), CLOSED)?;
    std::fs::write(root.join("lib/Closed/Grand.pm"), CLOSED_GRAND)?;
    // The saved copy is older than the open one and declares the class elsewhere.
    std::fs::write(root.join("lib/OpenParent.pm"), "package OpenParent;\n1;\n")?;
    std::fs::write(root.join("kid.pl"), KID)?;
    let root_uri = file_uri(&root)?;
    let closed_uri = file_uri(&root.join("lib/Closed/Parent.pm"))?;
    let parent_uri = file_uri(&root.join("lib/OpenParent.pm"))?;
    let kid_uri = file_uri(&root.join("kid.pl"))?;

    request(
        &mut client,
        "initialize",
        json!({
            "processId": null, "rootUri": root_uri, "capabilities": {},
            "workspaceFolders": [{ "uri": root_uri, "name": "fixture" }]
        }),
    )?;
    client.notify("initialized", json!({}))?;
    open(&mut client, &parent_uri, GRAND_AND_PARENT)?;
    open(&mut client, &kid_uri, KID)?;

    // Wait for the closed file to be indexed; everything else is open.
    let deadline = Instant::now() + timeout();
    let (kid, parents) = loop {
        let prepared = request(
            &mut client,
            "textDocument/prepareTypeHierarchy",
            json!({
                "textDocument": { "uri": kid_uri }, "position": { "line": 1, "character": 9 }
            }),
        )?;
        let kid = named(prepared.as_array().map_or(&[], Vec::as_slice), "Kid")?;
        let parents = related(&mut client, "supertypes", &kid)?;
        if parents.iter().any(|item| item["uri"] == closed_uri.as_str()) {
            break (kid, parents);
        }
        ensure!(Instant::now() < deadline, "closed parent never resolved: {parents:?}");
        std::thread::sleep(Duration::from_millis(20));
    };

    ensure!(parents.len() == 4, "`-norequire` is not a parent: {parents:?}");
    let open_parent = named(&parents, "OpenParent")?;
    assert_opens(&open_parent, &parent_uri, GRAND_AND_PARENT)?;
    assert_opens(&named(&parents, "Closed::Parent")?, &closed_uri, CLOSED)?;
    assert_opens(&named(&parents, "Local")?, &kid_uri, KID)?;

    // A parent nobody declares still shows, at the class that names it.
    let unknown = named(&parents, "Nowhere")?;
    ensure!(
        unknown["uri"] == kid_uri.as_str()
            && unknown["range"] == kid["range"]
            && unknown["detail"].as_str().is_some_and(|text| text.contains("not found")),
        "unresolved parent: {unknown}"
    );

    // Continuing from a result uses the file that declares it, and coming back
    // down finds the subclass in its own file.
    let grandparents = related(&mut client, "supertypes", &open_parent)?;
    assert_opens(&named(&grandparents, "Grand")?, &parent_uri, GRAND_AND_PARENT)?;
    let closed_parent = named(&parents, "Closed::Parent")?;
    let closed_grand = related(&mut client, "supertypes", &closed_parent)?;
    let closed_grand = named(&closed_grand, "Closed::Grand")?;
    assert_opens(&closed_grand, &file_uri(&root.join("lib/Closed/Grand.pm"))?, CLOSED_GRAND)?;
    for parent in [&open_parent, &closed_parent, &unknown] {
        let children = related(&mut client, "subtypes", parent)?;
        ensure!(children.len() == 1, "expected only Kid below {parent}: {children:?}");
        assert_opens(&named(&children, "Kid")?, &kid_uri, KID)?;
    }

    // A script without a package statement inherits as `main`, from its top.
    // Each script has its own.
    let scripts = [file_uri(&root.join("a.pl"))?, file_uri(&root.join("b.pl"))?];
    for script in &scripts {
        open(&mut client, script, SCRIPT)?;
    }
    let children = related(&mut client, "subtypes", &open_parent)?;
    ensure!(children.len() == 3, "expected Kid and two scripts: {children:?}");
    for script in &scripts {
        ensure!(
            children.iter().any(|item| item["name"] == "main"
                && item["uri"] == script.as_str()
                && item["range"]["start"] == json!({ "line": 0, "character": 0 })),
            "{script} is missing: {children:?}"
        );
    }

    ensure!(request(&mut client, "shutdown", Value::Null)?.is_null());
    client.notify("exit", Value::Null)?;
    ensure!(client.wait_for_exit(timeout())?.success(), "server did not exit cleanly");
    client.assert_transport_clean()
}
