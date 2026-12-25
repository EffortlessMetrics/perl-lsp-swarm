//! Full-sync UTF-16 positions through the exact public JSON-RPC process
//! (#9383, #9386).
//!
//! One document shape is written with every admitted separator and Unicode
//! width class. The oracle finds `target` in the literal text itself, by LF
//! rows (ADR-0048) and UTF-16 units, so no production converter grades itself.
//! Every provider must then name exactly those places.

#![deny(clippy::map_err_ignore)]

#[path = "support/real_process.rs"]
mod real_process;

use anyhow::{Context, Result, ensure};
use real_process::RealProcessClient;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

const URI: &str = "file:///full-sync-utf16-matrix.pl";
const NAME: &str = "target";

/// Zero-based line and UTF-16 column.
type Site = (u64, u64);

fn timeout() -> Duration {
    Duration::from_secs(10)
}

fn request(client: &mut RealProcessClient, method: &str, params: Value) -> Result<Value> {
    let response = client.request(json!(method), method, params, timeout())?;
    ensure!(response.get("error").is_none(), "{method} failed: {response}");
    response.get("result").cloned().context("response omitted result")
}

fn initialize(client: &mut RealProcessClient, general: Value) -> Result<Value> {
    let result = request(
        client,
        "initialize",
        json!({
            "processId": null, "rootUri": null,
            "capabilities": {
                "general": general,
                "textDocument": {
                    "diagnostic": {}, "rename": { "prepareSupport": true },
                    "documentSymbol": { "hierarchicalDocumentSymbolSupport": true }
                }
            }
        }),
    )?;
    ensure!(
        result.pointer("/capabilities/textDocumentSync/change") == Some(&json!(1)),
        "server must advertise Full synchronization: {result}"
    );
    Ok(result)
}

fn start() -> Result<RealProcessClient> {
    let mut client = RealProcessClient::spawn_exact()?;
    initialize(&mut client, json!({ "positionEncodings": ["utf-16"] }))?;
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
    )
}

fn replace(client: &mut RealProcessClient, version: i32, text: &str) -> Result<()> {
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": URI, "version": version },
            "contentChanges": [{ "text": text }]
        }),
    )
}

fn document() -> Value {
    json!({ "textDocument": { "uri": URI } })
}

fn at(site: Site) -> Value {
    // One unit inside the name, so a boundary error on either side is visible.
    json!({
        "textDocument": { "uri": URI },
        "position": { "line": site.0, "character": site.1 + 1 }
    })
}

/// Every occurrence of `NAME` in the literal text.
fn sites(text: &str) -> BTreeSet<Site> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    text.split('\n')
        .zip(0u64..)
        .flat_map(|(line, row)| {
            line.match_indices(NAME)
                .map(move |(byte, _)| (row, line[..byte].encode_utf16().count() as u64))
        })
        .collect()
}

fn site(range: &Value) -> Result<Site> {
    let point = |end: &str| -> Result<Site> {
        let line = range[end]["line"].as_u64().context("range omitted line")?;
        Ok((line, range[end]["character"].as_u64().context("range omitted character")?))
    };
    let (start, end) = (point("start")?, point("end")?);
    ensure!(
        end == (start.0, start.1 + NAME.len() as u64),
        "range does not cover exactly `{NAME}`: {range}"
    );
    Ok(start)
}

fn ranges<'a>(items: &'a Value, field: &str) -> Result<BTreeSet<Site>> {
    let items: Vec<&'a Value> = match items {
        Value::Array(items) => items.iter().collect(),
        Value::Null => Vec::new(),
        single => vec![single],
    };
    items.into_iter().map(|item| site(&item[field])).collect()
}

/// Semantic tokens at `NAME`-length spans, decoded from the relative stream.
fn token_starts(result: &Value) -> Result<BTreeSet<Site>> {
    let data: Vec<u64> =
        result["data"].as_array().into_iter().flatten().filter_map(Value::as_u64).collect();
    let (mut line, mut character) = (0, 0);
    let mut starts = BTreeSet::new();
    for token in data.as_chunks::<5>().0 {
        if token[0] > 0 {
            line += token[0];
            character = 0;
        }
        character += token[1];
        if token[2] == NAME.len() as u64 {
            starts.insert((line, character));
        }
    }
    Ok(starts)
}

fn wait_for_sites(client: &mut RealProcessClient, expected: &BTreeSet<Site>) -> Result<()> {
    let deadline = Instant::now() + timeout();
    loop {
        let tokens = request(client, "textDocument/semanticTokens/full", document())?;
        if token_starts(&tokens)?.is_superset(expected)
            && tokens["data"].as_array().is_some_and(|data| !data.is_empty())
        {
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "tokens never reached {expected:?}: {tokens}");
    }
}

/// Positions a `NAME` query in every representative provider and compares the
/// answers with the literal text.
fn assert_providers_agree(client: &mut RealProcessClient, text: &str) -> Result<()> {
    let expected = sites(text);
    let declaration = *expected.first().context("fixture has no declaration")?;
    let only_declaration = BTreeSet::from([declaration]);
    wait_for_sites(client, &expected)?;

    for &from in &expected {
        let mut references = at(from);
        references["context"] = json!({ "includeDeclaration": true });
        let references = request(client, "textDocument/references", references)?;
        ensure!(ranges(&references, "range")? == expected, "references {from:?}: {references}");

        let definition = request(client, "textDocument/definition", at(from))?;
        // Some routes answer with the name and some with the whole `sub`.
        let target = &definition[0]["range"]["start"];
        ensure!(
            target["line"] == json!(declaration.0)
                && (target["character"] == json!(declaration.1)
                    || target["character"] == json!(declaration.1 - "sub ".len() as u64)),
            "definition {from:?}: {definition}"
        );

        let prepared = request(client, "textDocument/prepareRename", at(from))?;
        let prepared = prepared.get("range").unwrap_or(&prepared);
        ensure!(site(prepared)? == from, "prepareRename {from:?}: {prepared}");

        let mut rename = at(from);
        rename["newName"] = json!("renamed");
        let edit = request(client, "textDocument/rename", rename)?;
        let edits = edit
            .pointer(&format!("/changes/{}", URI.replace('/', "~1")))
            .or_else(|| edit.pointer("/documentChanges/0/edits"))
            .context("rename returned no edits for the document")?;
        ensure!(ranges(edits, "range")? == expected, "rename {from:?}: {edit}");
    }

    let symbols = request(client, "textDocument/documentSymbol", document())?;
    let symbol = symbols
        .as_array()
        .and_then(|symbols| symbols.iter().find(|symbol| symbol["name"] == NAME))
        .with_context(|| format!("no `{NAME}` symbol: {symbols}"))?;
    ensure!(site(&symbol["selectionRange"])? == declaration, "document symbol: {symbol}");

    let hierarchy = request(client, "textDocument/prepareCallHierarchy", at(declaration))?;
    ensure!(
        ranges(&hierarchy, "selectionRange")? == only_declaration,
        "call hierarchy: {hierarchy}"
    );

    let call = text
        .strip_prefix('\u{feff}')
        .unwrap_or(text)
        .split('\n')
        .position(|line| line.contains("sub caller"))
        .context("fixture has no caller")?;
    let incoming = request(client, "callHierarchy/incomingCalls", json!({ "item": hierarchy[0] }))?;
    let from = incoming
        .as_array()
        .and_then(|calls| calls.iter().find(|call| call["from"]["name"] == "caller"))
        .with_context(|| format!("no incoming call from `caller`: {incoming}"))?;
    let expected_call = expected.iter().find(|site| site.0 == call as u64);
    let (line, character) = *expected_call.context("caller row has no call")?;
    ensure!(
        from["from"]["selectionRange"]["start"]["line"] == json!(line)
            && from["fromRanges"][0]["start"] == json!({ "line": line, "character": character }),
        "incoming call: {incoming}"
    );

    let package = text
        .strip_prefix('\u{feff}')
        .unwrap_or(text)
        .split('\n')
        .position(|line| line.contains("package Kid"))
        .context("fixture has no package")?;
    let types = request(
        client,
        "textDocument/prepareTypeHierarchy",
        json!({
            "textDocument": { "uri": URI }, "position": { "line": package, "character": 9 }
        }),
    )?;
    ensure!(
        types[0]["name"] == "Kid" && types[0]["range"]["start"]["line"] == json!(package),
        "type hierarchy did not name the package row {package}: {types}"
    );
    Ok(())
}

/// The same program with `separator` between statements and `filler` before
/// each occurrence of the name.
fn program(separator: &str, filler: &str) -> String {
    [
        format!("my $a = \"{filler}\"; sub target {{ return 1; }}"),
        "package Kid;".to_owned(),
        "package main;".to_owned(),
        "sub caller { target(); }".to_owned(),
        "target();".to_owned(),
        format!("print \"{filler}\"; target();"),
    ]
    .join(separator)
}

#[test]
fn providers_agree_with_literal_text_for_every_separator_and_width() -> Result<()> {
    // ASCII, BMP, non-BMP, combining, and the characters Ropey would treat as
    // line breaks but Perl source rows do not.
    let mixed_width = "x\u{e9}\u{ff41}\u{1f600}\u{1d4b3}e\u{301}";
    let lf = program("\n", mixed_width);
    let rows = [
        ("LF", lf.clone()),
        ("LF with final newline", format!("{lf}\n")),
        ("CRLF", program("\r\n", mixed_width)),
        ("mixed LF and CRLF", lf.replacen('\n', "\r\n", 2)),
        ("CR CR LF", program("\r\r\n", mixed_width)),
        ("BOM", format!("\u{feff}{lf}")),
        ("bare CR in a row", lf.replace("; sub target", ";\r sub target")),
        ("form feed on its own row", format!("\u{c}\n{lf}")),
        ("vertical tab", program("\n\u{b}", mixed_width)),
        ("NEL, LS and PS in a string", program("\n", "\u{85}\u{2028}\u{2029}\u{1f600}")),
    ];

    let mut client = start()?;
    open(&mut client, "1;\n")?;
    for ((name, text), version) in rows.iter().zip(2..) {
        replace(&mut client, version, text)?;
        assert_providers_agree(&mut client, text).with_context(|| format!("row: {name}"))?;
    }
    finish(client)
}

/// The accepted encoding is UTF-16 whatever the client offers, because UTF-16
/// is the protocol's mandatory fallback.
#[test]
fn every_encoding_offer_selects_utf16() -> Result<()> {
    for general in [
        json!({}),
        json!({ "positionEncodings": [] }),
        json!({ "positionEncodings": ["utf-16"] }),
        json!({ "positionEncodings": ["utf-8", "utf-16"] }),
        json!({ "positionEncodings": ["utf-8"] }),
    ] {
        let mut client = RealProcessClient::spawn_exact()?;
        let result = initialize(&mut client, general.clone())?;
        let selected = result.pointer("/capabilities/positionEncoding");
        ensure!(
            selected.is_none_or(|encoding| encoding == "utf-16"),
            "offer {general} selected {selected:?}"
        );
        client.notify("initialized", json!({}))?;
        let text = program("\n", "\u{1f600}");
        open(&mut client, &text)?;
        assert_providers_agree(&mut client, &text).with_context(|| format!("offer {general}"))?;
        finish(client)?;
    }
    Ok(())
}

/// Replacing with nothing drops every fact about the old text, and both a full
/// replacement and a reopen bring exact answers back.
#[test]
fn empty_replacement_and_reopen_leave_no_earlier_answer() -> Result<()> {
    let first = program("\r\n", "\u{1f600}");
    let mut client = start()?;
    open(&mut client, &first)?;
    assert_providers_agree(&mut client, &first)?;

    replace(&mut client, 2, "")?;
    // A result ID proves the empty text itself was parsed. Before that, the
    // queries below would only exercise the pending-parse path.
    let deadline = Instant::now() + timeout();
    loop {
        let tokens = request(&mut client, "textDocument/semanticTokens/full", document())?;
        if tokens["resultId"].is_string() && tokens["data"] == json!([]) {
            break;
        }
        ensure!(Instant::now() < deadline, "empty document never became current: {tokens}");
    }
    let symbols = request(&mut client, "textDocument/documentSymbol", document())?;
    ensure!(symbols.is_null() || symbols == json!([]), "empty document kept symbols: {symbols}");
    let mut references = at((1, 0));
    references["context"] = json!({ "includeDeclaration": true });
    let references = request(&mut client, "textDocument/references", references)?;
    ensure!(references.is_null() || references == json!([]), "empty document: {references}");

    let definition = request(&mut client, "textDocument/definition", at((0, 0)))?;
    ensure!(definition.is_null() || definition == json!([]), "empty document: {definition}");

    let second = format!("# moved\n{}", program("\n", "\u{e9}"));
    replace(&mut client, 3, &second)?;
    assert_providers_agree(&mut client, &second)?;

    // A refused ranged edit makes the text unusable; reopening at a restarted
    // version is one of the recovery routes.
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": URI, "version": 4 },
            "contentChanges": [{
                "range": {
                    "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 }
                },
                "text": "x"
            }]
        }),
    )?;
    let symbols = request(&mut client, "textDocument/documentSymbol", document())?;
    ensure!(symbols.is_null() || symbols == json!([]), "refused edit kept symbols: {symbols}");
    client.notify("textDocument/didClose", document())?;
    open(&mut client, &first)?;
    assert_providers_agree(&mut client, &first)?;
    finish(client)
}
