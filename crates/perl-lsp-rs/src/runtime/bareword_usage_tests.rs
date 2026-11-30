//! #19641 usage proof at the actual references and CodeLens request boundary.
//!
//! Indexing uses the supported live-source fixture. Unsaved text uses the
//! existing parsed-document replacement helper to hold the deterministic
//! post-edit/pre-index window. This proves request behavior in that window,
//! not delivery of didChange or the asynchronous worker's scheduling.

use super::LspServer;
use crate::protocol::{JsonRpcId, JsonRpcRequest};
use serde_json::{Value, json};
use std::cell::Cell;
use std::error::Error;
use std::fs;
use std::io::Cursor;
use tempfile::{TempDir, tempdir};
use url::Url;

const NAME: &str = "myConst";
const FIRST_CALL: &str = "my $first = myConst; # first call\n";
const SECOND_CALL: &str = "my $second = myConst; # second call\n";
const MAIN_DECLARATION: &str = "# main declaration";
const LEXICAL_DECLARATION: &str = "# lexical declaration";
const OTHER_DECLARATION: &str = "# other declaration";

fn scoped_source(calls: &str) -> String {
    format!(
        "use v5.28;\n\
         use strict;\n\
         my $before = myConst; # before declaration\n\
         sub myConst () {{ 0.1234 }} # main declaration\n\
         {calls}\
         my %hash = (myConst => 1); # hash key\n\
         my $element = $hash{{myConst}}; # hash subscript\n\
         require myConst; # module operand\n\
         {{\n\
             my sub myConst () {{ 7 }} # lexical declaration\n\
             my $inside = myConst; # lexical call\n\
         }}\n\
         package Other;\n\
         my $before_other = myConst; # wrong package before declaration\n\
         sub myConst () {{ 9 }} # other declaration\n\
         my $other = myConst; # other call\n"
    )
}

type WireRange = (u64, u64, u64, u64);

/// The oracle names individual source lines, rather than searching for every
/// occurrence of the callee name (which would include all negative controls).
fn expected_token(source: &str, marker: &str) -> Result<(usize, WireRange), Box<dyn Error>> {
    let mut line_start = 0;
    for (line_number, line) in source.split_inclusive('\n').enumerate() {
        if line.contains(marker) {
            let column = line.find(NAME).ok_or("marked line has no callee token")?;
            let end = column + NAME.len();
            return Ok((
                line_start + column,
                (
                    line_number as u64,
                    line[..column].encode_utf16().count() as u64,
                    line_number as u64,
                    line[..end].encode_utf16().count() as u64,
                ),
            ));
        }
        line_start += line.len();
    }
    Err(format!("source lacks marker {marker}").into())
}

struct UsageFixture {
    server: LspServer,
    uri: String,
    indexed_generation: u32,
    request_id: Cell<i64>,
    _directory: TempDir,
}

impl UsageFixture {
    fn indexed(source: &str) -> Result<Self, Box<dyn Error>> {
        let directory = tempdir()?;
        let path = directory.path().join("bareword_usage.pl");
        fs::write(&path, source)?;
        let uri = Url::from_file_path(&path).map_err(|()| "invalid file URI")?.to_string();
        let root_uri =
            Url::from_directory_path(directory.path()).map_err(|()| "invalid root URI")?;
        let mut fixture = Self {
            server: LspServer::with_io(
                Box::new(Cursor::new(Vec::<u8>::new())),
                Box::new(Vec::<u8>::new()),
            ),
            uri,
            indexed_generation: 0,
            request_id: Cell::new(1),
            _directory: directory,
        };
        fixture.request(
            "initialize",
            json!({
                "rootUri": root_uri.as_str(),
                "capabilities": {
                    "textDocument": {
                        "codeLens": {"resolveSupport": {"properties": ["command"]}}
                    }
                }
            }),
        )?;
        fixture.server.test_apply_did_open(&fixture.uri, source, 1)?;
        // Give the fixture a non-zero live generation and a current parse,
        // independently of whether didOpen's background work has completed.
        fixture.server.test_replace_document_without_index(&fixture.uri, source, 1)?;
        fixture.indexed_generation = fixture
            .server
            .test_document_generation(&fixture.uri)
            .ok_or("document was not opened")?;
        fixture.server.test_index_live_file(&fixture.uri, source, fixture.indexed_generation)?;
        fixture.server.test_simulate_indexing_complete();
        fixture.assert_index_generation(false)?;
        Ok(fixture)
    }

    fn request(&self, method: &str, params: Value) -> Result<Value, Box<dyn Error>> {
        let id = self.request_id.get();
        self.request_id.set(id + 1);
        let response = self
            .server
            .handle_request(JsonRpcRequest {
                _jsonrpc: "2.0".to_string(),
                id: Some(JsonRpcId::Integer(id)),
                method: method.to_string(),
                params: Some(params),
            })
            .ok_or("request returned no response")?;
        assert!(response.error.is_none(), "{method} failed: {:?}", response.error);
        response.result.ok_or_else(|| format!("{method} returned no result").into())
    }

    fn assert_index_generation(&self, stale: bool) -> Result<(), Box<dyn Error>> {
        let index = self.server.coordinator().ok_or("workspace coordinator is absent")?.index();
        assert_eq!(
            index.indexed_generation(&self.uri),
            Some(self.indexed_generation),
            "the fixture and requests must not reindex the unsaved buffer"
        );
        let current =
            self.server.test_document_generation(&self.uri).ok_or("open document disappeared")?;
        if stale {
            assert!(current > self.indexed_generation);
        } else {
            assert_eq!(current, self.indexed_generation);
        }
        assert_eq!(self.server.workspace_index_stale_for_any_open_document(), stale);
        Ok(())
    }

    fn replace_unsaved(&self, source: &str, version: i32) -> Result<(), Box<dyn Error>> {
        self.server.test_replace_document_without_index(&self.uri, source, version)?;
        self.assert_index_generation(true)
    }

    fn assert_references(
        &self,
        source: &str,
        query_marker: &str,
        declaration_marker: &str,
        call_markers: &[&str],
        include_declaration: bool,
    ) -> Result<(), Box<dyn Error>> {
        let (_, query) = expected_token(source, query_marker)?;
        let result = self.request(
            "textDocument/references",
            json!({
                "textDocument": {"uri": self.uri},
                "position": {"line": query.0, "character": query.1},
                "context": {"includeDeclaration": include_declaration}
            }),
        )?;
        let empty = Vec::new();
        let rows = if result.is_null() {
            &empty
        } else {
            result.as_array().ok_or("references response must be an array")?
        };
        let mut actual = Vec::new();
        for row in rows {
            assert_eq!(row["uri"], self.uri);
            let range = &row["range"];
            actual.push((
                range["start"]["line"].as_u64().ok_or("missing start line")?,
                range["start"]["character"].as_u64().ok_or("missing start column")?,
                range["end"]["line"].as_u64().ok_or("missing end line")?,
                range["end"]["character"].as_u64().ok_or("missing end column")?,
            ));
        }
        let mut expected: Vec<_> = call_markers
            .iter()
            .map(|marker| expected_token(source, marker).map(|(_, range)| range))
            .collect::<Result<_, _>>()?;
        if include_declaration {
            expected.push(expected_token(source, declaration_marker)?.1);
        }
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(
            actual, expected,
            "references from {query_marker}, includeDeclaration={include_declaration}: {result}"
        );
        Ok(())
    }

    fn assert_code_lens(
        &self,
        source: &str,
        declaration_marker: &str,
        count: usize,
    ) -> Result<(), Box<dyn Error>> {
        let (_, declaration) = expected_token(source, declaration_marker)?;
        let result = self.request(
            "textDocument/codeLens",
            json!({
                "textDocument": {"uri": self.uri}
            }),
        )?;
        let lenses = result.as_array().ok_or("codeLens response must be an array")?;
        let matches: Vec<_> = lenses
            .iter()
            .filter(|lens| {
                lens["range"]["start"]["line"].as_u64() == Some(declaration.0)
                    && lens["data"]["kind"] == "subroutine"
            })
            .collect();
        assert_eq!(matches.len(), 1, "expected one reference lens on {declaration_marker}");
        let lens = matches.first().ok_or("reference lens is missing")?;
        assert!(lens.get("command").is_none(), "client requested deferred command resolution");
        let resolved = self.request("codeLens/resolve", (**lens).clone())?;
        assert_eq!(resolved["command"]["command"], "editor.action.findReferences");
        let title = format!("{count} reference{}", if count == 1 { "" } else { "s" });
        assert_eq!(resolved["command"]["title"], title, "{declaration_marker}: {resolved}");
        Ok(())
    }
}

fn assert_scoped_references(
    fixture: &UsageFixture,
    source: &str,
    main_calls: &[&str],
) -> Result<(), Box<dyn Error>> {
    for (declaration, calls) in [
        (MAIN_DECLARATION, main_calls),
        (LEXICAL_DECLARATION, &["# lexical call"][..]),
        (OTHER_DECLARATION, &["# other call"][..]),
    ] {
        for include_declaration in [false, true] {
            fixture.assert_references(
                source,
                declaration,
                declaration,
                calls,
                include_declaration,
            )?;
        }
        if let Some(call) = calls.first() {
            fixture.assert_references(source, call, declaration, calls, false)?;
        }
    }
    Ok(())
}

fn edits() -> [(i32, String, Vec<&'static str>); 3] {
    [
        (2, format!("{FIRST_CALL}{SECOND_CALL}"), vec!["# first call", "# second call"]),
        (
            3,
            format!("my $renamed = anotherConst; # renamed call\n{SECOND_CALL}"),
            vec!["# second call"],
        ),
        (4, String::new(), Vec::new()),
    ]
}

#[test]
fn bareword_references_have_exact_scoped_ranges_across_unsaved_edits() -> Result<(), Box<dyn Error>>
{
    let source = scoped_source(FIRST_CALL);
    let fixture = UsageFixture::indexed(&source)?;
    assert_scoped_references(&fixture, &source, &["# first call"])?;
    fixture.assert_index_generation(false)?;

    for (version, calls, markers) in edits() {
        let source = scoped_source(&calls);
        fixture.replace_unsaved(&source, version)?;
        assert_scoped_references(&fixture, &source, &markers)?;
        fixture.assert_index_generation(true)?;
    }
    Ok(())
}

#[test]
fn bareword_code_lens_counts_one_then_two_without_reindex() -> Result<(), Box<dyn Error>> {
    let source = scoped_source(FIRST_CALL);
    let fixture = UsageFixture::indexed(&source)?;
    fixture.assert_code_lens(&source, MAIN_DECLARATION, 1)?;
    fixture.assert_code_lens(&source, LEXICAL_DECLARATION, 1)?;
    fixture.assert_code_lens(&source, OTHER_DECLARATION, 1)?;
    fixture.assert_index_generation(false)?;

    for (version, calls, markers) in edits() {
        let source = scoped_source(&calls);
        fixture.replace_unsaved(&source, version)?;
        fixture.assert_code_lens(&source, MAIN_DECLARATION, markers.len())?;
        fixture.assert_code_lens(&source, LEXICAL_DECLARATION, 1)?;
        fixture.assert_code_lens(&source, OTHER_DECLARATION, 1)?;
        fixture.assert_index_generation(true)?;
    }
    Ok(())
}

#[test]
fn same_file_semantic_references_bind_the_visible_bareword_declaration()
-> Result<(), Box<dyn Error>> {
    let source = scoped_source(FIRST_CALL);
    let ast = crate::Parser::new(&source).parse()?;
    // This is the same SemanticAnalyzer API called by the runtime's final
    // same-file tier, not the separate core navigation helper.
    let analyzer = crate::semantic::SemanticAnalyzer::analyze(&ast);
    for (declaration, call) in [
        (MAIN_DECLARATION, "# first call"),
        (LEXICAL_DECLARATION, "# lexical call"),
        (OTHER_DECLARATION, "# other call"),
    ] {
        let (call_start, _) = expected_token(&source, call)?;
        for query in [declaration, call] {
            let (offset, _) = expected_token(&source, query)?;
            let actual: Vec<_> = analyzer
                .find_all_references(offset, false)
                .into_iter()
                .map(|location| (location.start, location.end))
                .collect();
            assert_eq!(actual, vec![(call_start, call_start + NAME.len())], "query {query}");
        }
    }
    Ok(())
}

#[test]
fn parenthesized_public_requests_have_a_working_positive_control() -> Result<(), Box<dyn Error>> {
    let source = "use strict;\nsub myConst () { 0.1234 } # main declaration\n\
                  my $first = myConst(); # first call\n";
    let fixture = UsageFixture::indexed(source)?;
    for include_declaration in [false, true] {
        fixture.assert_references(
            source,
            MAIN_DECLARATION,
            MAIN_DECLARATION,
            &["# first call"],
            include_declaration,
        )?;
    }
    fixture.assert_code_lens(source, MAIN_DECLARATION, 1)?;
    fixture.assert_index_generation(false)?;
    Ok(())
}
