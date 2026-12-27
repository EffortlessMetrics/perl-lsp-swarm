#![cfg(feature = "integration-test")]
//! Temporary probe for #20028. Not for merge: it reports, it does not judge.

use perl_lsp_ux_tests::{FakeWorkspace, ScenarioConfig, UxClient};
use serde_json::{Value, json};
use std::io::Write;
use std::time::Duration;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Write past the test harness's output capture.
fn say(line: &str) {
    let _ = writeln!(std::io::stderr(), "PROBE20028 {line}");
}

fn vscode_spelling(uri: &str) -> String {
    if cfg!(windows) {
        let rest = uri.strip_prefix("file:///").unwrap_or(uri);
        let (drive, path) = rest.split_once(':').unwrap_or((rest, ""));
        format!("file:///{}%3A{path}", drive.to_ascii_lowercase())
    } else {
        uri.replace('+', "%2B")
    }
}

fn lower_drive(uri: &str) -> String {
    if cfg!(windows) {
        uri.replacen("file:///D:", "file:///d:", 1).replacen("file:///C:", "file:///c:", 1)
    } else {
        uri.to_string()
    }
}

fn places(response: &Value) -> Vec<String> {
    let result = response.get("result").cloned().unwrap_or(Value::Null);
    let rows = match result {
        Value::Array(rows) => rows,
        Value::Null => vec![],
        other => vec![other],
    };
    rows.iter()
        .map(|row| {
            let at = row.get("location").unwrap_or(row);
            let uri = at
                .get("uri")
                .or_else(|| at.get("targetUri"))
                .and_then(Value::as_str)
                .unwrap_or("?");
            let range = at.get("range").or_else(|| at.get("targetSelectionRange"));
            let line = range.and_then(|r| r.pointer("/start/line")).and_then(Value::as_u64);
            format!(
                "{}{}@{line:?}",
                row.get("name")
                    .and_then(Value::as_str)
                    .map(|n| format!("{n} "))
                    .unwrap_or_default(),
                uri
            )
        })
        .collect()
}

fn probe(label: &str, spell: fn(&str) -> String) -> TestResult {
    let binary = std::env::var("PERL_LSP_BIN")?;
    let timeout = Duration::from_secs(20);
    let folder = if cfg!(windows) { "proj" } else { "pro+j" };
    let mut workspace = FakeWorkspace::new()?;
    let library = "package Lib;\n\nsub foo { return 1 }\n1;\n";
    let edited = "package Lib;\n\n\n\n\nsub bar { return 1 }\n1;\n";
    let caller = "use lib 'lib';\nuse Lib;\nLib::foo();\nLib::bar();\n";
    workspace.write(&format!("{folder}/lib/Lib.pm"), library)?;
    workspace.write(&format!("{folder}/caller.pl"), caller)?;
    workspace.root_uri = spell(&workspace.dir_uri(folder)?);
    let lib_uri = spell(&workspace.uri(&format!("{folder}/lib/Lib.pm")));
    let caller_uri = spell(&workspace.uri(&format!("{folder}/caller.pl")));
    say(&format!("[{label}] root {} lib {lib_uri}", workspace.root_uri));
    let config = ScenarioConfig { timeout, ..ScenarioConfig::default() };
    let client = UxClient::spawn(&binary, &workspace, &config)?;
    say(&format!(
        "[{label}] index-ready seen: {}",
        client
            .wait_for_events(timeout, |seen| format!("{seen:?}")
                .contains("index-ready")
                .then_some(()))
            .is_ok()
    ));
    client.did_open(&lib_uri, library)?;
    client.did_open(&caller_uri, caller)?;
    std::thread::sleep(Duration::from_secs(3));
    let ask = |what: &str, method: &str, params: Value| -> TestResult {
        let response = client.request(method, params, timeout)?;
        say(&format!(
            "[{label}] {what}: {:?} error={:?}",
            places(&response),
            response.get("error")
        ));
        Ok(())
    };
    let at = |uri: &str, line: u32, character: u32| json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": character}, "context": {"includeDeclaration": true}});
    ask("before edit, symbol foo", "workspace/symbol", json!({"query": "foo"}))?;
    ask("before edit, references foo", "textDocument/references", at(&lib_uri, 2, 5))?;
    client.did_change_full(&lib_uri, 2, edited)?;
    std::thread::sleep(Duration::from_secs(3));
    ask("after edit, symbol foo (expect none)", "workspace/symbol", json!({"query": "foo"}))?;
    ask(
        "after edit, definition of removed foo (expect none)",
        "textDocument/definition",
        at(&caller_uri, 2, 6),
    )?;
    ask("after edit, references bar (expect 2)", "textDocument/references", at(&lib_uri, 5, 5))?;
    client.shutdown_and_exit(timeout)?;
    Ok(())
}

#[test]
fn report_plain_then_editor_spellings() -> TestResult {
    probe("as on disk", str::to_string)?;
    probe("lowercase drive", lower_drive)?;
    probe("VS Code encoding", vscode_spelling)
}
