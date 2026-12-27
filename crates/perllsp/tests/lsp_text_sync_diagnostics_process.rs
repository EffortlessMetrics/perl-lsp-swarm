//! Full-sync rejection and recovery through the exact public JSON-RPC process.
//! Ranged edits remain unsupported; fresh processes independently parse the
//! literal final document as the oracle for diagnostics and UTF-16 references.

#![deny(clippy::map_err_ignore)]

#[path = "support/real_process.rs"]
mod real_process;

use anyhow::{Context, Result, ensure};
use real_process::RealProcessClient;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const URI: &str = "file:///text-sync-diagnostics.pl";
const OLD: &str = "print \"😀\"; sub before { return 1; }\r\nbefore();\r\n";
const FINAL: &str = "use strict;\r\n# kept warning control 😀\r\nprint \"🚀\"; sub after { return 2; }\r\nafter();\r\n";

fn timeout() -> Duration {
    Duration::from_secs(10)
}

fn request(client: &mut RealProcessClient, method: &str, params: Value) -> Result<Value> {
    let id = json!(method);
    let response = client.request(id.clone(), method, params, timeout())?;
    ensure!(response.get("jsonrpc") == Some(&json!("2.0")), "invalid response: {response}");
    ensure!(response.get("id") == Some(&id), "response ID mismatch: {response}");
    ensure!(response.get("error").is_none(), "{method} failed: {response}");
    response.get("result").cloned().context("response omitted result")
}

fn start() -> Result<RealProcessClient> {
    let mut client = RealProcessClient::spawn_exact_with_env(&[
        ("PERL_LSP_DIAGNOSTIC_MODE", "normal"),
        ("RUST_LOG", "warn"),
    ])?;
    let root_uri = url::Url::from_file_path(client.workspace_path())
        .map_err(|()| anyhow::anyhow!("fixture workspace cannot be expressed as a file URI"))?;
    let result = request(
        &mut client,
        "initialize",
        json!({
            "processId": null,
            "rootUri": root_uri.as_str(),
            "workspaceFolders": [{ "uri": root_uri.as_str(), "name": "fixture" }],
            "capabilities": {
                "general": { "positionEncodings": ["utf-16"] },
                "textDocument": { "diagnostic": {} }
            }
        }),
    )?;
    ensure!(
        result.pointer("/capabilities/textDocumentSync/change") == Some(&json!(1)),
        "fixture requires advertised Full synchronization: {result}"
    );
    ensure!(
        result.pointer("/capabilities/positionEncoding") == Some(&json!("utf-16")),
        "fixture requires UTF-16: {result}"
    );
    client.notify("initialized", json!({}))?;
    Ok(client)
}

fn finish(mut client: RealProcessClient) -> Result<()> {
    ensure!(request(&mut client, "shutdown", Value::Null)?.is_null());
    client.notify("exit", Value::Null)?;
    ensure!(client.wait_for_exit(timeout())?.success(), "server did not exit cleanly");
    client.assert_transport_clean()
}

fn open(client: &mut RealProcessClient, text: &str) -> Result<()> {
    client.notify(
        "textDocument/didOpen",
        json!({
            "textDocument": { "uri": URI, "languageId": "perl", "version": 1, "text": text }
        }),
    )?;
    wait_for_parse(client)
}

fn change(client: &mut RealProcessClient, version: i32, changes: Value) -> Result<()> {
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": URI, "version": version }, "contentChanges": changes
        }),
    )
}

fn wait_for_parse(client: &mut RealProcessClient) -> Result<()> {
    let deadline = Instant::now() + timeout();
    loop {
        let result = request(
            client,
            "textDocument/semanticTokens/full",
            json!({
                "textDocument": { "uri": URI }
            }),
        )?;
        if result.get("resultId").and_then(Value::as_str).is_some()
            && result.get("data").and_then(Value::as_array).is_some_and(|data| !data.is_empty())
        {
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "current parse never became ready: {result}");
    }
}

fn diagnostics(client: &mut RealProcessClient, previous: Option<&str>) -> Result<Value> {
    request(
        client,
        "textDocument/diagnostic",
        json!({
            "textDocument": { "uri": URI }, "previousResultId": previous
        }),
    )
}

fn workspace_diagnostics(client: &mut RealProcessClient, previous: &str) -> Result<Value> {
    request(
        client,
        "workspace/diagnostic",
        json!({ "previousResultIds": [{ "uri": URI, "value": previous }] }),
    )
}

fn workspace_item(report: &Value, uri: &str) -> Result<Value> {
    let items = report["items"].as_array().context("workspace report omitted items")?;
    let matching: Vec<_> = items.iter().filter(|item| item["uri"] == uri).collect();
    ensure!(matching.len() == 1, "expected one report for {uri}: {report}");
    Ok(matching[0].clone())
}

fn references(client: &mut RealProcessClient, line: u32, character: u32) -> Result<Value> {
    request(
        client,
        "textDocument/references",
        json!({
            "textDocument": { "uri": URI }, "position": { "line": line, "character": character },
            "context": { "includeDeclaration": true }
        }),
    )
}

fn sorted_array(value: &Value) -> Result<Vec<Value>> {
    let mut items = value.as_array().cloned().context("expected array")?;
    items.sort_by_key(Value::to_string);
    Ok(items)
}

fn assert_final_matches_fresh(client: &mut RealProcessClient) -> Result<()> {
    let mut fresh = start()?;
    open(&mut fresh, FINAL)?;
    let report = diagnostics(client, None)?;
    let oracle = diagnostics(&mut fresh, None)?;
    ensure!(report["kind"] == "full" && oracle["kind"] == "full");
    ensure!(
        oracle["items"].as_array().is_some_and(|items| !items.is_empty()),
        "fresh diagnostic retention control must be nonempty: {oracle}"
    );
    ensure!(sorted_array(&report["items"])? == sorted_array(&oracle["items"])?);
    let column = u32::try_from("print \"🚀\"; sub ".encode_utf16().count())?;
    let actual = sorted_array(&references(client, 2, column + 1)?)?;
    let expected = sorted_array(&references(&mut fresh, 2, column + 1)?)?;
    ensure!(!expected.is_empty(), "fresh reference oracle was vacuous");
    ensure!(actual == expected, "post-recovery references differ: {actual:?} != {expected:?}");
    ensure!(
        actual.iter().any(|location| location["range"]
            == json!({
                "start": { "line": 2, "character": column },
                "end": { "line": 2, "character": column + 5 }
            })),
        "reference declaration did not use exact UTF-16 range: {actual:?}"
    );
    let id = report["resultId"].as_str().context("recovered report omitted reusable ID")?;
    ensure!(diagnostics(client, Some(id))?["kind"] == "unchanged");
    finish(fresh)
}

#[test]
fn ranged_edits_cannot_resurrect_pull_diagnostics_or_cache_ids() -> Result<()> {
    let mut client = start()?;
    open(&mut client, OLD)?;
    let baseline = diagnostics(&mut client, None)?;
    ensure!(
        baseline["items"].as_array().is_some_and(|items| !items.is_empty()),
        "predecessor diagnostic control must be nonempty: {baseline}"
    );
    let old_id = baseline["resultId"].as_str().context("baseline omitted result ID")?;
    // Two sequential UTF-16 edits: replace the complete astral scalar, then
    // replace the CRLF boundary. Even aligned ranges are outside Full sync.
    change(
        &mut client,
        2,
        json!([
            { "range": { "start": { "line": 0, "character": 7 },
                         "end": { "line": 0, "character": 9 } }, "text": "🚀" },
            { "range": { "start": { "line": 0, "character": 36 },
                         "end": { "line": 1, "character": 0 } }, "text": "\n" }
        ]),
    )?;
    let unavailable = diagnostics(&mut client, Some(old_id))?;
    ensure!(
        unavailable == json!({ "kind": "full", "items": [] }),
        "rejected ranged edits resurrected predecessor diagnostics or a cache ID: {unavailable}"
    );
    ensure!(
        references(&mut client, 0, 16)? == json!([]),
        "desynchronized references remained current"
    );
    // A valid first replacement followed by a ranged member commits nothing;
    // later rejected edits must keep the document unavailable.
    change(
        &mut client,
        3,
        json!([
            { "text": FINAL },
            { "range": { "start": { "line": 3, "character": 0 },
                         "end": { "line": 3, "character": 5 } }, "text": "before" }
        ]),
    )?;
    ensure!(diagnostics(&mut client, None)? == json!({ "kind": "full", "items": [] }));
    change(&mut client, 4, json!([{ "text": FINAL }]))?;
    wait_for_parse(&mut client)?;
    assert_final_matches_fresh(&mut client)?;
    finish(client)
}

#[test]
fn ordered_full_replacements_and_stale_ranges_match_fresh_unicode_parse() -> Result<()> {
    let mut client = start()?;
    open(&mut client, OLD)?;
    change(&mut client, 5, json!([{ "text": "sub intermediate { }\n" }, { "text": FINAL }]))?;
    wait_for_parse(&mut client)?;
    assert_final_matches_fresh(&mut client)?;
    // A proven stale ranged packet must not invalidate newer accepted text.
    change(
        &mut client,
        4,
        json!([{
            "range": { "start": { "line": 0, "character": 0 },
                       "end": { "line": 0, "character": 1 } }, "text": "x"
        }]),
    )?;
    assert_final_matches_fresh(&mut client)?;
    finish(client)
}

#[test]
fn workspace_pull_clears_desynchronized_diagnostics_and_recovers_like_restart() -> Result<()> {
    const SIBLING: &str = "file:///text-sync-diagnostics-sibling.pl";
    let mut client = start()?;
    open(&mut client, OLD)?;
    client.notify(
        "textDocument/didOpen",
        json!({ "textDocument": {
            "uri": SIBLING, "languageId": "perl", "version": 1, "text": OLD
        } }),
    )?;
    let deadline = Instant::now() + timeout();
    let baseline = loop {
        let report = workspace_diagnostics(&mut client, "unknown")?;
        if report["items"].as_array().is_some_and(|items| items.len() == 2) {
            break report;
        }
        ensure!(Instant::now() < deadline, "workspace parses never became ready: {report}");
    };
    let old = workspace_item(&baseline, URI)?;
    let sibling = workspace_item(&baseline, SIBLING)?;
    ensure!(old["items"].as_array().is_some_and(|items| !items.is_empty()));
    ensure!(sibling["items"].as_array().is_some_and(|items| !items.is_empty()));
    let old_id = old["resultId"].as_str().context("workspace baseline omitted result ID")?;
    ensure!(
        workspace_item(&workspace_diagnostics(&mut client, old_id)?, URI)?["kind"] == "unchanged"
    );

    for version in [2, 3] {
        change(
            &mut client,
            version,
            json!([{ "range": { "start": { "line": 0, "character": 0 },
                                  "end": { "line": 0, "character": 1 } }, "text": "x" }]),
        )?;
        ensure!(diagnostics(&mut client, Some(old_id))? == json!({ "kind": "full", "items": [] }));
        let report = workspace_diagnostics(&mut client, old_id)?;
        ensure!(
            workspace_item(&report, URI)?
                == json!({ "uri": URI, "version": version, "kind": "full", "items": [] }),
            "workspace pull did not explicitly withdraw predecessor diagnostics: {report}"
        );
        let retained = workspace_item(&report, SIBLING)?;
        ensure!(retained["kind"] == "full" && retained["version"] == 1);
        ensure!(retained["items"] == sibling["items"], "unrelated diagnostics changed");
    }
    // A client drops its cached ID after a no-ID clear, then pulls again.
    let without_previous =
        request(&mut client, "workspace/diagnostic", json!({ "previousResultIds": [] }))?;
    ensure!(
        workspace_item(&without_previous, URI)?
            == json!({ "uri": URI, "version": 3, "kind": "full", "items": [] })
    );
    ensure!(workspace_item(&without_previous, SIBLING)?["items"] == sibling["items"]);

    change(&mut client, 4, json!([{ "text": FINAL }]))?;
    wait_for_parse(&mut client)?;
    let recovered = workspace_item(&workspace_diagnostics(&mut client, old_id)?, URI)?;
    ensure!(recovered["kind"] == "full" && recovered["version"] == 4);
    ensure!(recovered["resultId"].as_str().is_some_and(|id| id != old_id));
    ensure!(recovered["items"] != old["items"], "retained predecessor findings survived resync");
    let mut fresh = start()?;
    open(&mut fresh, FINAL)?;
    let oracle = workspace_item(&workspace_diagnostics(&mut fresh, "unknown")?, URI)?;
    ensure!(oracle["items"].as_array().is_some_and(|items| !items.is_empty()));
    ensure!(sorted_array(&recovered["items"])? == sorted_array(&oracle["items"])?);
    let recovered_id = recovered["resultId"].as_str().context("recovered workspace ID missing")?;
    ensure!(
        workspace_item(&workspace_diagnostics(&mut client, recovered_id)?, URI)?["kind"]
            == "unchanged"
    );
    finish(fresh)?;
    finish(client)
}

#[test]
fn prepare_type_hierarchy_uses_only_the_resynchronized_source() -> Result<()> {
    const REPLACEMENT: &str = "package AfterSync;\n1;\n";

    fn prepare(client: &mut RealProcessClient) -> Result<Value> {
        request(
            client,
            "textDocument/prepareTypeHierarchy",
            json!({ "textDocument": { "uri": URI }, "position": { "line": 0, "character": 8 } }),
        )
    }

    fn sole_package(items: &Value, name: &str) -> bool {
        items.as_array().is_some_and(|items| {
            matches!(items.as_slice(), [item] if item["name"] == name && item["uri"] == URI)
        })
    }

    let mut client = start()?;
    open(&mut client, "package BeforeSync;\n1;\n")?;
    let original = prepare(&mut client)?;
    change(
        &mut client,
        2,
        json!([{ "text": "x", "range": {
            "start": { "line": 0, "character": 8 }, "end": { "line": 0, "character": 9 }
        } }]),
    )?;
    let rejected = prepare(&mut client)?;
    change(&mut client, 3, json!([{ "text": "package PartialSync;\n1;\n" }, { "text": 17 }]))?;
    let malformed = prepare(&mut client)?;
    change(&mut client, 4, json!([{ "text": REPLACEMENT }]))?;
    wait_for_parse(&mut client)?;
    let recovered = prepare(&mut client)?;
    finish(client)?;

    let mut fresh = start()?;
    open(&mut fresh, REPLACEMENT)?;
    let expected = prepare(&mut fresh)?;
    finish(fresh)?;

    ensure!(sole_package(&original, "BeforeSync"), "missing original package: {original}");
    ensure!(sole_package(&recovered, "AfterSync"), "unexpected recovered package: {recovered}");
    ensure!(
        recovered == expected,
        "recovered hierarchy differs from fresh open: {recovered} vs {expected}"
    );
    ensure!(malformed == json!([]), "malformed recovery exposed type hierarchy: {malformed}");
    ensure!(rejected == json!([]), "ranged change exposed type hierarchy: {rejected}");
    Ok(())
}

/// Every text-derived answer that needs no parse, plus the two multi-file edit
/// planners, must stop using a buffer the server no longer knows, while an
/// untouched sibling keeps answering (#9382).
#[test]
fn desynchronized_text_answers_and_cross_file_edits_are_withheld_until_resync() -> Result<()> {
    const MODULE: &str =
        "package Sync::Mod;\nsub greet { my ($n) = @_; return substr($n, 1); }\n1;\n";
    const SCRIPT: &str =
        "use Sync::Mod;\nsub script_only { return 1; }\nprint Sync::Mod::greet('bob');\n";

    let mut client = start()?;
    let module_path = client.workspace_path().join("lib/Sync/Mod.pm");
    let script_path = client.workspace_path().join("script.pl");
    let module_dir = module_path.parent().context("module path has a parent")?;
    std::fs::create_dir_all(module_dir)?;
    let to_uri = |path: &std::path::Path| {
        url::Url::from_file_path(path)
            .map(|uri| uri.to_string())
            .map_err(|()| anyhow::anyhow!("fixture path cannot be expressed as a file URI"))
    };
    let module = to_uri(&module_path)?;
    let script = to_uri(&script_path)?;
    let renamed_module = to_uri(&module_dir.join("New.pm"))?;
    for (path, uri, text) in [(&module_path, &module, MODULE), (&script_path, &script, SCRIPT)] {
        std::fs::write(path, text)?;
        client.notify(
            "textDocument/didOpen",
            json!({ "textDocument": {
                "uri": uri, "languageId": "perl", "version": 1, "text": text
            } }),
        )?;
    }

    let rename = |client: &mut RealProcessClient| {
        let id = json!("rename");
        client.request(
            id,
            "textDocument/rename",
            json!({ "textDocument": { "uri": module }, "position": { "line": 1, "character": 5 },
                    "newName": "welcome" }),
            timeout(),
        )
    };
    let will_rename = |client: &mut RealProcessClient| {
        request(
            client,
            "workspace/willRenameFiles",
            json!({ "files": [{ "oldUri": module, "newUri": renamed_module }] }),
        )
    };
    let symbols = |client: &mut RealProcessClient, query: &str| {
        request(client, "workspace/symbol", json!({ "query": query }))
    };
    // Answers scanned from raw text, which a missing parse alone does not stop.
    let text_answers = |client: &mut RealProcessClient, uri: &str, line: u32, call: u32| {
        let document = json!({ "uri": uri });
        let position = json!({ "line": line, "character": call });
        let range = json!({
            "start": { "line": 0, "character": 0 }, "end": { "line": 3, "character": 0 }
        });
        Ok::<_, anyhow::Error>([
            request(
                client,
                "textDocument/selectionRange",
                json!({ "textDocument": document, "positions": [position] }),
            )?,
            request(
                client,
                "textDocument/inlineValue",
                json!({ "textDocument": document, "range": range,
                        "context": { "frameId": 1, "stoppedLocation": range } }),
            )?,
            request(
                client,
                "textDocument/signatureHelp",
                json!({ "textDocument": document, "position": position }),
            )?,
        ])
    };
    let is_empty = |value: &Value| value.is_null() || value.as_array().is_some_and(Vec::is_empty);
    let call = u32::try_from("sub greet { my ($n) = @_; return substr(".len())?;

    // Baseline: both planners reach both files, and every answer is nonempty.
    let deadline = Instant::now() + timeout();
    loop {
        let changes = rename(&mut client)?["result"]["changes"].clone();
        if changes.get(&module).is_some() && changes.get(&script).is_some() {
            break;
        }
        ensure!(Instant::now() < deadline, "rename never reached both files: {changes}");
    }
    let planned = will_rename(&mut client)?["changes"].clone();
    ensure!(planned.get(&module).is_some() && planned.get(&script).is_some(), "{planned}");
    for answer in text_answers(&mut client, &module, 1, call)? {
        ensure!(!is_empty(&answer), "vacuous baseline answer: {answer}");
    }
    ensure!(symbols(&mut client, "script_only")?.to_string().contains(&script));

    // Desynchronize only the script; the module stays exact.
    let change_script = |client: &mut RealProcessClient, version: i32, change: Value| {
        client.notify(
            "textDocument/didChange",
            json!({ "textDocument": { "uri": script, "version": version },
                    "contentChanges": [change] }),
        )
    };
    let ranged = json!({ "text": "x\n", "range": {
        "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 }
    } });
    change_script(&mut client, 2, ranged.clone())?;

    let refused = rename(&mut client)?;
    ensure!(
        refused.pointer("/error/data/reason") == Some(&json!("full_sync_required"))
            && refused.pointer("/error/data/uri") == Some(&json!(script)),
        "rename must refuse to edit a desynchronized file: {refused}"
    );
    let planned = will_rename(&mut client)?["changes"].clone();
    ensure!(
        planned.get(&module).is_some() && planned.get(&script).is_none(),
        "file rename must skip only the desynchronized file: {planned}"
    );
    let stale = symbols(&mut client, "script_only")?;
    ensure!(is_empty(&stale), "desynchronized symbols stayed current: {stale}");
    ensure!(symbols(&mut client, "greet")?.to_string().contains(&module));
    for answer in text_answers(&mut client, &module, 1, call)? {
        ensure!(!is_empty(&answer), "an unaffected document lost its answer: {answer}");
    }

    // Recovery restores the script, and only from the replacement text.
    change_script(&mut client, 3, json!({ "text": format!("# moved\n{SCRIPT}") }))?;
    let deadline = Instant::now() + timeout();
    loop {
        let response = rename(&mut client)?;
        let edits = &response["result"]["changes"][&script];
        if edits.pointer("/0/range/start/line") == Some(&json!(3)) {
            break;
        }
        ensure!(Instant::now() < deadline, "rename never used the replacement: {response}");
    }

    // The requested document itself refuses raw-text answers.
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": module, "version": 2 }, "contentChanges": [ranged] }),
    )?;
    for answer in text_answers(&mut client, &module, 1, call)? {
        ensure!(is_empty(&answer), "predecessor text answered the user: {answer}");
    }
    finish(client)
}
