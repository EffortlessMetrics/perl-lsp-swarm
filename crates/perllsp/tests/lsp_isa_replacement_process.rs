//! An explicit @ISA assignment replaces the loaded parents at that statement (#20045).
#![deny(clippy::map_err_ignore)]

#[path = "support/real_process.rs"]
mod real_process;

use anyhow::{Context, Result, ensure};
use real_process::RealProcessClient;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);
const MODULES: &[(&str, &str)] = &[
    ("Base", "package Base;\nuse utf8;\nmy $x = '🦀'; sub marker { 1 }\nsub base_only { 1 }\n1;\n"),
    (
        "Extra",
        "package Extra;\nuse utf8;\n\nmy $x = '🦀'; sub marker { 2 }\nsub extra_only { 1 }\n1;\n",
    ),
    ("Mid", "package Mid;\nuse parent 'Base';\nsub direct { 1 }\n1;\n"),
    ("Other", "package Other;\nuse parent 'Base';\n1;\n"),
    ("Reload", "package Reload;\nuse Base ();\nour @ISA = ('Base');\n1;\n"),
    ("Kid", "package Kid;\nuse parent 'Mid';\n1;\n"),
];

fn request(client: &mut RealProcessClient, method: &str, params: Value) -> Result<Value> {
    let response = client.request(json!(method), method, params, TIMEOUT)?;
    ensure!(response.get("error").is_none(), "{method}: {response}");
    response.get("result").cloned().context("response omitted result")
}

// Check every call in order against its unique declaring package, or no target.
// All modules stay closed. Only the saved caller is opened.
fn definitions(body: &str, expected: &[Option<&str>]) -> Result<()> {
    let mut client = RealProcessClient::spawn_exact()?;
    let root = client.workspace_path().canonicalize()?;
    let root_uri =
        url::Url::from_directory_path(&root).map_err(|()| anyhow::anyhow!("fixture root"))?;
    std::fs::create_dir(root.join("lib"))?;
    for (package, source) in MODULES {
        std::fs::write(root.join(format!("lib/{package}.pm")), source)?;
    }
    let script = format!("use Mid;\nuse Extra ();\nuse Other;\nuse Kid;\n{body}");
    std::fs::write(root.join("script.pl"), &script)?;
    let uri = root_uri.join("script.pl")?.to_string();
    request(
        &mut client,
        "initialize",
        json!({
            "processId": null, "rootUri": root_uri.as_str(), "capabilities": {},
            "workspaceFolders": [{ "uri": root_uri.as_str(), "name": "fixture" }]
        }),
    )?;
    client.notify("initialized", json!({}))?;
    client.notify(
        "textDocument/didOpen",
        json!({
            "textDocument": {"uri": uri, "languageId": "perl", "version": 1, "text": script}
        }),
    )?;

    // A negative assertion must not pass because its old target is unindexed.
    let deadline = Instant::now() + TIMEOUT;
    for (package, _) in MODULES {
        let target = root_uri.join(&format!("lib/{package}.pm"))?;
        loop {
            let symbols = request(&mut client, "workspace/symbol", json!({"query": package}))?;
            if symbols
                .as_array()
                .context("symbol list")?
                .iter()
                .any(|s| s["name"] == *package && s["location"]["uri"] == target.as_str())
            {
                break;
            }
            ensure!(Instant::now() < deadline, "not indexed: {target}");
        }
    }
    let mut answers = expected.iter();
    for (row, line) in script.lines().enumerate() {
        let Some((prefix, call)) = line.split_once("->") else { continue };
        let (method, _) = call.split_once('(').context("fixture method")?;
        let character = prefix.encode_utf16().count() + 2;
        let actual = request(
            &mut client,
            "textDocument/definition",
            json!({
                "textDocument": {"uri": uri}, "position": {"line": row, "character": character}
            }),
        )?;
        let Some(package) = answers.next().context("missing expected result")? else {
            ensure!(
                actual.is_null() || actual == json!([]),
                "stale target at {row} {line}: {actual}"
            );
            continue;
        };
        let (_, source) = MODULES.iter().find(|(p, _)| p == package).context("fixture package")?;
        let (line_no, decl) = source
            .lines()
            .enumerate()
            .find(|(_, s)| s.contains(&format!("sub {method} ")))
            .context("fixture sub")?;
        let start = decl.split_once("sub ").context("sub")?.0.encode_utf16().count();
        let target = root_uri.join(&format!("lib/{package}.pm"))?;
        assert_eq!(
            actual,
            json!([{"uri":target.as_str(), "range":{
                "start":{"line":line_no,"character":start},
                "end":{"line":line_no,"character":decl.encode_utf16().count()}
            }}]),
            "at {row} {line}"
        );
    }
    ensure!(answers.next().is_none(), "unused expected result");
    request(&mut client, "shutdown", Value::Null)?;
    client.notify("exit", Value::Null)?;
    ensure!(client.wait_for_exit(TIMEOUT)?.success(), "server exit");
    client.assert_transport_clean()
}

#[test]
fn removed_parent_cannot_reappear_through_a_fallback() -> Result<()> {
    definitions(
        r#"{ package Mid; our @ISA = ('Extra'); }
Mid->marker();
eval { Mid->base_only() };
Mid->extra_only();
eval { Kid->base_only() };
Kid->marker();
Other->base_only();
Mid->direct();
"#,
        &[Some("Extra"), None, Some("Extra"), None, Some("Extra"), Some("Base"), Some("Mid")],
    )
}

#[test]
fn replacements_take_effect_in_order_including_an_empty_list() -> Result<()> {
    definitions(
        r#"Mid->marker();
eval { Mid->extra_only() };
{ package Mid; our @ISA; @ISA = qw(Extra); }
Mid->marker();
{ package Mid; our @ISA = (); }
eval { Mid->marker() };
eval { Mid->base_only() };
Mid->direct();
"#,
        &[Some("Base"), None, Some("Extra"), None, None, Some("Mid")],
    )
}

#[test]
fn changes_after_replacement_keep_their_order_across_reopens() -> Result<()> {
    definitions(
        r#"{ package Mid; use parent 'Extra'; }
{ package Mid; our @ISA = (); }
eval { Mid->marker() };
{ package Mid; our @ISA; push @ISA, 'Extra'; }
Mid->marker();
eval { Mid->base_only() };
{ package Mid; our @ISA; unshift @ISA, 'Base'; }
Mid->marker();
Mid->extra_only();
"#,
        &[None, Some("Extra"), None, Some("Base"), Some("Extra")],
    )
}

#[test]
fn a_lexical_isa_and_an_unrelated_sub_cannot_restore_a_parent() -> Result<()> {
    definitions(
        r#"use utf8;
my $parent = 'Base';
{ package Mid; our @ISA = ($parent); }
{ package Mid; our @ISA = ('Extra'); }
{ package Mid; my (@ISA); @ISA = ('Base'); }
{ package Unrelated; sub base_only { 1 } }
my $x = '🦀'; Mid->marker();
eval { Mid->base_only() };
"#,
        &[Some("Extra"), None],
    )
}

#[test]
fn parenthesized_updates_and_reads_respect_the_end_of_a_local_scope() -> Result<()> {
    definitions(
        r#"@Mid::ISA = ('Base');
{ package Mid; our (@ISA) = (); push(@ISA, 'Extra'); my $n = scalar(@ISA); }
Mid->marker();
eval { Mid->base_only() };
{ local @Mid::ISA; @Mid::ISA = ('Base'); }
Mid->marker();
eval { Mid->base_only() };
"#,
        &[Some("Extra"), None, Some("Extra"), None],
    )
}

#[test]
fn a_replacement_searches_the_first_parents_ancestors_before_its_siblings() -> Result<()> {
    definitions(
        r#"@Mid::ISA = ('Other', 'Extra');
Mid->marker();
Mid->extra_only();
"#,
        &[Some("Base"), Some("Extra")],
    )
}

#[test]
fn a_loaded_list_can_itself_replace_an_earlier_import() -> Result<()> {
    definitions(
        r#"{ package Reload; use parent 'Extra'; }
use Reload;
Reload->marker();
eval { Reload->extra_only() };
@Reload::ISA = ('Extra');
Reload->marker();
eval { Reload->base_only() };
"#,
        &[Some("Base"), None, Some("Extra"), None],
    )
}
