//! A workspace file with a very long or deeply nested expression must not take
//! the server down (#18537). A stack overflow aborts the process, so only a
//! real process can prove this.

#[path = "support/real_process.rs"]
mod real_process;

use anyhow::{Result, anyhow, ensure};
use real_process::RealProcessClient;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use url::Url;

const TIMEOUT: Duration = Duration::from_secs(20);

fn chain(terms: usize) -> String {
    format!("my $v = 2;\nmy $x = {};\n", vec!["$v"; terms].join(" . "))
}

fn wait_for_symbol(client: &mut RealProcessClient, name: &str) -> Result<()> {
    let deadline = Instant::now() + TIMEOUT;
    for attempt in 0.. {
        let response = client.request(
            json!(format!("{name}-{attempt}")),
            "workspace/symbol",
            json!({"query": name}),
            TIMEOUT,
        )?;
        if response["result"].as_array().is_some_and(|symbols| !symbols.is_empty()) {
            break;
        }
        ensure!(Instant::now() < deadline, "{name} was never indexed: {response}");
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

#[test]
fn deep_workspace_files_do_not_kill_the_server() -> Result<()> {
    let mut client = RealProcessClient::spawn_exact()?;
    let root = client.workspace_path().to_path_buf();
    // The longest chain that is still analyzed, so its tree reaches every walk.
    let analyzed = chain(1_022);
    let too_long = chain(5_000);
    for (name, source) in [
        ("analyzed.pl", analyzed.clone()),
        ("huge.pl", chain(50_000)),
        ("too_long.pl", too_long.clone()),
        ("braces.pl", format!("{}1;{}\n", "{".repeat(5_000), "}".repeat(5_000))),
        ("ternaries.pl", format!("my $x = {}1;\n", "$a ? 1 : ".repeat(5_000))),
        ("healthy.pl", "sub healthy_marker { return 1 }\n".to_owned()),
    ] {
        std::fs::write(root.join(name), source)?;
    }
    let uri = |name: &str| -> Result<String> {
        Ok(Url::from_file_path(root.join(name)).map_err(|()| anyhow!("bad path"))?.to_string())
    };
    let root_uri = Url::from_directory_path(&root).map_err(|()| anyhow!("bad root"))?.to_string();

    client.request(
        json!("init"),
        "initialize",
        json!({
            "rootUri": root_uri,
            "workspaceFolders": [{"uri": root_uri, "name": "deep"}],
            "capabilities": {}
        }),
        TIMEOUT,
    )?;
    client.notify("initialized", json!({}))?;

    // Indexing reached and survived the whole workspace.
    wait_for_symbol(&mut client, "healthy_marker")?;

    // So did the watcher, which indexes changed files on a thread of its own.
    let watched = format!("{analyzed}sub watched_marker {{ return 1 }}\n");
    std::fs::write(root.join("watched.pl"), watched)?;
    std::fs::write(root.join("huge.pl"), chain(40_000))?;
    client.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes": [
            {"uri": uri("huge.pl")?, "type": 2},
            {"uri": uri("watched.pl")?, "type": 1}
        ]}),
    )?;
    wait_for_symbol(&mut client, "watched_marker")?;

    for (name, source) in [("analyzed.pl", analyzed), ("too_long.pl", too_long)] {
        let uri = uri(name)?;
        client.notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": uri, "languageId": "perl", "version": 1, "text": source}}),
        )?;
        for method in ["hover", "definition", "documentSymbol", "semanticTokens/full"] {
            let response = client.request(
                json!(format!("{name}-{method}")),
                &format!("textDocument/{method}"),
                json!({"textDocument": {"uri": uri}, "position": {"line": 1, "character": 4}}),
                TIMEOUT,
            )?;
            // A file without a tree may refuse a request; it must still answer.
            ensure!(
                name == "too_long.pl" || response.get("error").is_none(),
                "{name} {method}: {response}"
            );
        }
    }

    // The parse runs in the background, so the first pull can precede it.
    let deadline = Instant::now() + TIMEOUT;
    let mut attempt = 0;
    let limit = loop {
        let report = client.request(
            json!(format!("diagnostics-{attempt}")),
            "textDocument/diagnostic",
            json!({"textDocument": {"uri": uri("too_long.pl")?}}),
            TIMEOUT,
        )?;
        let limit = report["result"]["items"].as_array().and_then(|items| {
            items.iter().find(|item| {
                item["message"].as_str().is_some_and(|m| m.contains("too long to analyze"))
            })
        });
        if let Some(limit) = limit {
            break limit.clone();
        }
        ensure!(Instant::now() < deadline, "the limit is not explained: {report}");
        std::thread::sleep(Duration::from_millis(20));
        attempt += 1;
    };
    ensure!(limit["severity"] == json!(2), "valid Perl must not be an error: {limit}");
    ensure!(limit["range"]["start"] == json!({"line": 1, "character": 8}), "{limit}");

    client.request(json!("bye"), "shutdown", Value::Null, TIMEOUT)?;
    client.notify("exit", Value::Null)?;
    ensure!(client.wait_for_exit(TIMEOUT)?.success());
    Ok(())
}
