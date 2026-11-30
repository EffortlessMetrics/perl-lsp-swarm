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
    marked_token(source, marker, NAME)
}

fn marked_token(
    source: &str,
    marker: &str,
    name: &str,
) -> Result<(usize, WireRange), Box<dyn Error>> {
    let mut line_start = 0;
    for (line_number, line) in source.split_inclusive('\n').enumerate() {
        if line.contains(marker) {
            let column = line.find(name).ok_or("marked line has no callee token")?;
            let end = column + name.len();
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
        Self::indexed_named("bareword_usage.pl", source)
    }

    fn indexed_named(name: &str, source: &str) -> Result<Self, Box<dyn Error>> {
        let directory = tempdir()?;
        let path = directory.path().join(name);
        fs::create_dir_all(path.parent().ok_or("missing parent directory")?)?;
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

    fn add_indexed_file(&self, name: &str, source: &str) -> Result<(String, u32), Box<dyn Error>> {
        let path = self._directory.path().join(name);
        fs::write(&path, source)?;
        let uri = Url::from_file_path(&path).map_err(|()| "invalid file URI")?.to_string();
        self.server.test_apply_did_open(&uri, source, 1)?;
        self.server.test_replace_document_without_index(&uri, source, 1)?;
        let generation = self.server.test_document_generation(&uri).ok_or("missing document")?;
        self.server.test_index_live_file(&uri, source, generation)?;
        self.server.test_simulate_indexing_complete();
        Ok((uri, generation))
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

    fn assert_bound_index(&self, source: &str) -> Result<(), Box<dyn Error>> {
        use perl_workspace::semantic::queries::{QueryContext, SemanticQueries};
        let index = self.server.coordinator().ok_or("missing coordinator")?.index();
        for (declaration, call) in [
            (MAIN_DECLARATION, "# first call"),
            (LEXICAL_DECLARATION, "# lexical call"),
            (OTHER_DECLARATION, "# other call"),
        ] {
            let (decl_start, _) = expected_token(source, declaration)?;
            let (call_start, _) = expected_token(source, call)?;
            let matched = index.with_semantic_queries_for_uri(&self.uri, |file_id, queries| {
                let (entity, occurrence) = queries.symbol_at(file_id, call_start as u32)?;
                assert_eq!(occurrence.kind, perl_semantic_facts::OccurrenceKind::Call);
                let span = queries.anchor_source_span(entity.anchor_id?)?;
                assert_eq!(
                    (span.start_byte as usize, span.end_byte as usize),
                    (decl_start, decl_start + NAME.len()),
                    "{call} selected the wrong declaration"
                );
                let ctx = QueryContext::new(file_id, None, Some(decl_start as u32));
                let matching = queries
                    .definitions(NAME, &ctx)
                    .into_iter()
                    .filter(|candidate| candidate.entity_id == entity.id)
                    .count();
                assert_eq!(matching, 1);
                Some(())
            });
            assert_eq!(matched, Some(Some(())), "missing canonical indexed call fact for {call}");
        }
        Ok(())
    }

    fn assert_noncall_queries(&self, source: &str) -> Result<(), Box<dyn Error>> {
        for marker in [
            "# before declaration",
            "# hash key",
            "# hash subscript",
            "# module operand",
            "# wrong package before declaration",
        ] {
            let (_, query) = expected_token(source, marker)?;
            for include in [false, true] {
                let result = self.request(
                    "textDocument/references",
                    json!({
                        "textDocument": {"uri": self.uri},
                        "position": {"line": query.0, "character": query.1},
                        "context": {"includeDeclaration": include}
                    }),
                )?;
                assert_eq!(
                    result,
                    json!([]),
                    "negative query {marker}, includeDeclaration={include}"
                );
            }
        }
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
        if !self.server.workspace_index_stale_for_any_open_document() {
            let traces = self.server.provider_decision_traces.lock();
            let trace = traces.get("references").ok_or("missing references decision trace")?;
            assert_eq!(
                trace["answering_tier"], "semantic_source_backed",
                "fresh request must consume the unified index: {trace}"
            );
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
    fixture.assert_bound_index(&source)?;
    fixture.assert_noncall_queries(&source)?;
    assert_scoped_references(&fixture, &source, &["# first call"])?;
    fixture.assert_index_generation(false)?;

    for (version, calls, markers) in edits() {
        let source = scoped_source(&calls);
        fixture.replace_unsaved(&source, version)?;
        fixture.assert_noncall_queries(&source)?;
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
    for marker in [
        "# before declaration",
        "# hash key",
        "# hash subscript",
        "# module operand",
        "# wrong package before declaration",
    ] {
        let (offset, _) = expected_token(&source, marker)?;
        assert!(
            analyzer.find_all_references(offset, false).is_empty(),
            "negative semantic query {marker}"
        );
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

fn request_references(
    fixture: &UsageFixture,
    uri: &str,
    line: u64,
    column: u64,
    include_declaration: bool,
) -> Result<Vec<(String, WireRange)>, Box<dyn Error>> {
    let result = fixture.request(
        "textDocument/references",
        json!({"textDocument":{"uri":uri},"position":{"line":line,"character":column},
            "context":{"includeDeclaration":include_declaration}}),
    )?;
    let mut locations = Vec::new();
    for row in result.as_array().ok_or("references must be an array")? {
        locations.push((
            row["uri"].as_str().ok_or("missing reference URI")?.to_owned(),
            (
                row["range"]["start"]["line"].as_u64().ok_or("missing start line")?,
                row["range"]["start"]["character"].as_u64().ok_or("missing start column")?,
                row["range"]["end"]["line"].as_u64().ok_or("missing end line")?,
                row["range"]["end"]["character"].as_u64().ok_or("missing end column")?,
            ),
        ));
    }
    locations.sort_unstable();
    Ok(locations)
}

fn reference_lens(fixture: &UsageFixture, name: &str, line: u64) -> Result<Value, Box<dyn Error>> {
    let result =
        fixture.request("textDocument/codeLens", json!({"textDocument":{"uri":fixture.uri}}))?;
    result
        .as_array()
        .ok_or("codeLens must be an array")?
        .iter()
        .find(|lens| {
            lens["data"]["kind"] == "subroutine"
                && lens["data"]["name"] == name
                && lens["range"]["start"]["line"] == line
        })
        .cloned()
        .ok_or_else(|| "missing reference lens".into())
}

#[test]
fn qualified_cross_file_references_and_lens_follow_the_current_caller() -> Result<(), Box<dyn Error>>
{
    let source = "package Parity;\nsub calc { return 1; }\n";
    let caller = "use Parity;\nParity::calc();\nParity::calc();\n";
    let fixture = UsageFixture::indexed_named("lib/Parity.pm", source)?;
    let (caller_uri, caller_generation) = fixture.add_indexed_file("app.pl", caller)?;
    fixture.add_indexed_file(
        "other.pl",
        "use v5.28; package Other; sub calc { 2 } calc(); { my sub calc { 3 } calc(); }",
    )?;
    fixture.assert_index_generation(false)?;

    for (version, current_caller, expected_lines) in [
        (1, caller.to_owned(), vec![1, 2]),
        (2, format!("{caller}Parity::calc();\n"), vec![1, 2, 3]),
        (3, format!("{caller}Other::calc();\n"), vec![1, 2]),
        (4, "use Parity;\n".to_owned(), vec![]),
    ] {
        if version > 1 {
            fixture.server.test_replace_document_without_index(
                &caller_uri,
                &current_caller,
                version,
            )?;
        }
        for include in [false, true] {
            let mut expected: Vec<_> = expected_lines
                .iter()
                .map(|line| (caller_uri.clone(), (*line, 8, *line, 12)))
                .collect();
            if include {
                expected.push((fixture.uri.clone(), (1, 4, 1, 8)));
            }
            expected.sort_unstable();
            assert_eq!(
                request_references(&fixture, &fixture.uri, 1, 4, include)?,
                expected,
                "caller version {version}"
            );
        }
        let lens = reference_lens(&fixture, "calc", 1)?;
        let resolved = fixture.request("codeLens/resolve", lens)?;
        assert_eq!(
            resolved["command"]["title"],
            format!("{} references", expected_lines.len()),
            "caller version {version}: {resolved}"
        );
        let index = fixture.server.coordinator().ok_or("missing coordinator")?.index();
        assert_eq!(
            index.indexed_generation(&caller_uri),
            Some(caller_generation),
            "the current caller must not be reindexed by requests"
        );
        if version == 1 {
            let traces = fixture.server.provider_decision_traces.lock();
            assert_eq!(
                traces.get("references").ok_or("missing trace")?["answering_tier"],
                "workspace_exact"
            );
        } else {
            assert!(fixture.server.workspace_index_stale_for_any_open_document());
        }
    }
    Ok(())
}

#[test]
fn coderef_argument_calls_keep_canonical_package_and_lexical_entities() -> Result<(), Box<dyn Error>>
{
    use perl_workspace::semantic::queries::SemanticQueries;
    let source = "use v5.28;\nsub f { 1 } # package declaration\n{\nmy sub f { 2 } # lexical declaration\nmy $x = \\&f(1); # lexical call\n}\nmy $y = \\&f(1); # package call\n";
    let fixture = UsageFixture::indexed(source)?;
    let index = fixture.server.coordinator().ok_or("missing coordinator")?.index();
    for (declaration, call) in
        [("# package declaration", "# package call"), ("# lexical declaration", "# lexical call")]
    {
        let (decl_start, decl_range) = marked_token(source, declaration, "f")?;
        let (call_start, call_range) = marked_token(source, call, "f")?;
        let matched = index.with_semantic_queries_for_uri(&fixture.uri, |file_id, queries| {
            let (entity, occurrence) = queries.symbol_at(file_id, call_start as u32)?;
            assert_eq!(occurrence.kind, perl_semantic_facts::OccurrenceKind::Call);
            let anchor = queries.anchor_source_span(entity.anchor_id?)?;
            assert_eq!(
                (anchor.start_byte as usize, anchor.end_byte as usize),
                (decl_start, decl_start + 1),
                "{call} must select its declaration, not the last same-named entry"
            );
            Some(())
        });
        assert_eq!(matched, Some(Some(())), "missing canonical identity for {call}");
        assert_eq!(
            request_references(&fixture, &fixture.uri, decl_range.0, decl_range.1, false)?,
            [(fixture.uri.clone(), call_range)]
        );
        let lens = reference_lens(&fixture, "f", decl_range.0)?;
        assert_eq!(fixture.request("codeLens/resolve", lens)?["command"]["title"], "1 reference");
    }
    Ok(())
}

#[test]
fn forward_declaration_aliases_match_fresh_and_stale_requests() -> Result<(), Box<dyn Error>> {
    let source = "use v5.28;\nmy sub f;\nsub f { 1 }\nmy $value = f;\n";
    let fixture = UsageFixture::indexed(source)?;
    let old_lens = reference_lens(&fixture, "f", 2)?;
    for stale in [false, true] {
        if stale {
            fixture.replace_unsaved(&format!("{source}# unsaved edit\n"), 2)?;
        }
        for query in [(1, 7), (2, 4), (3, 12)] {
            for include in [false, true] {
                let mut expected = vec![(fixture.uri.clone(), (3, 12, 3, 13))];
                if include {
                    expected.extend([
                        (fixture.uri.clone(), (1, 7, 1, 8)),
                        (fixture.uri.clone(), (2, 4, 2, 5)),
                    ]);
                }
                expected.sort_unstable();
                assert_eq!(
                    request_references(&fixture, &fixture.uri, query.0, query.1, include)?,
                    expected,
                    "stale={stale}, query={query:?}"
                );
            }
        }
    }
    let resolved = fixture.request("codeLens/resolve", old_lens)?;
    assert!(
        resolved.get("command").is_none(),
        "a lens from an earlier document generation must not acquire a new count"
    );
    Ok(())
}

#[test]
fn selected_qualified_call_preserves_the_wire_token_and_prefix_boundary()
-> Result<(), Box<dyn Error>> {
    let source = "package Foo;\nsub f {}\nFoo::f();\n";
    let fixture = UsageFixture::indexed(source)?;
    for query in [(1, 4), (2, 5)] {
        assert_eq!(
            request_references(&fixture, &fixture.uri, query.0, query.1, false)?,
            [(fixture.uri.clone(), (2, 5, 2, 6))]
        );
    }
    assert!(request_references(&fixture, &fixture.uri, 2, 0, false)?.is_empty());
    Ok(())
}

#[test]
fn mixed_bareword_and_dynamic_requests_preserve_proven_calls_and_lexical_isolation()
-> Result<(), Box<dyn Error>> {
    let source_for = |calls: &str| {
        format!(
            "use v5.28;\nsub myConst () {{ 1 }} # main declaration\n{calls}my $object = bless {{}}, 'main';\n$object->myConst(); # dynamic call\n{{\nmy sub myConst () {{ 2 }} # lexical declaration\nmy $inside = myConst(); # lexical call\n}}\n"
        )
    };
    let source = source_for(FIRST_CALL);
    let fixture = UsageFixture::indexed(&source)?;
    let mut versions = vec![(1, FIRST_CALL.to_owned(), vec!["# first call"])];
    versions.extend(edits());
    for (version, calls, markers) in versions {
        let source = source_for(&calls);
        if version > 1 {
            fixture.replace_unsaved(&source, version)?;
        }
        let (_, declaration) = expected_token(&source, MAIN_DECLARATION)?;
        let mut query_markers = vec![MAIN_DECLARATION];
        if let Some(marker) = markers.first() {
            query_markers.push(marker);
        }
        for query_marker in query_markers {
            let (_, query) = expected_token(&source, query_marker)?;
            for include in [false, true] {
                let mut expected: Vec<_> = markers
                    .iter()
                    .chain(std::iter::once(&"# dynamic call"))
                    .map(|marker| {
                        expected_token(&source, marker)
                            .map(|(_, range)| (fixture.uri.clone(), range))
                    })
                    .collect::<Result<_, _>>()?;
                if include {
                    expected.push((fixture.uri.clone(), declaration));
                }
                expected.sort_unstable();
                assert_eq!(
                    request_references(&fixture, &fixture.uri, query.0, query.1, include)?,
                    expected,
                    "version {version}, query {query_marker}"
                );
                let traces = fixture.server.provider_decision_traces.lock();
                assert_eq!(
                    traces.get("references").ok_or("missing trace")?["answering_tier"],
                    "semantic_analyzer",
                    "an unknown-method compatibility answer must not claim exact source-backed identity"
                );
            }
        }
        let (_, lexical) = expected_token(&source, LEXICAL_DECLARATION)?;
        let (_, lexical_call) = expected_token(&source, "# lexical call")?;
        assert_eq!(
            request_references(&fixture, &fixture.uri, lexical.0, lexical.1, false)?,
            [(fixture.uri.clone(), lexical_call)]
        );
        let lens = reference_lens(&fixture, NAME, declaration.0)?;
        let resolved = fixture.request("codeLens/resolve", lens)?;
        assert!(
            resolved.get("command").is_none(),
            "unknown method binding must not receive an exact count"
        );
    }
    Ok(())
}

#[test]
fn closed_import_candidates_decline_exact_counts_without_hiding_known_calls()
-> Result<(), Box<dyn Error>> {
    let source = "package Parity;\nsub calc { return 1; }\nmy $known = calc;\n";
    let fixture = UsageFixture::indexed_named("lib/Parity.pm", source)?;
    let (qualified_uri, _) =
        fixture.add_indexed_file("qualified.pl", "use Parity;\nParity::calc();\n")?;
    fixture.server.test_apply_did_close(&qualified_uri)?;
    assert!(
        fixture.server.test_document_generation(&qualified_uri).is_none(),
        "qualified caller must actually be closed"
    );
    let known = (fixture.uri.clone(), (2, 12, 2, 16));
    let qualified = (qualified_uri.clone(), (1, 8, 1, 12));
    for include in [false, true] {
        let mut expected = vec![known.clone(), qualified.clone()];
        if include {
            expected.push((fixture.uri.clone(), (1, 4, 1, 8)));
        }
        expected.sort_unstable();
        assert_eq!(
            request_references(&fixture, &fixture.uri, 1, 4, include)?,
            expected,
            "closed qualified positive"
        );
    }
    let lens = reference_lens(&fixture, "calc", 1)?;
    assert_eq!(fixture.request("codeLens/resolve", lens)?["command"]["title"], "2 references");

    let (imported_uri, _) = fixture.add_indexed_file("imported.pl", "use Parity;\ncalc();\n")?;
    fixture.server.test_apply_did_close(&imported_uri)?;
    assert!(
        fixture.server.test_document_generation(&imported_uri).is_none(),
        "imported caller must actually be closed"
    );
    let index = fixture.server.coordinator().ok_or("missing coordinator")?.index();
    assert!(
        index.find_references("calc").iter().any(|location| location.uri == imported_uri),
        "typed bare-name candidates must retain the closed import"
    );
    assert!(
        !index.find_references("Parity::calc").iter().any(|location| location.uri == imported_uri),
        "qualified lookup alone cannot establish completeness"
    );
    for include in [false, true] {
        let locations = request_references(&fixture, &fixture.uri, 1, 4, include)?;
        assert!(
            locations.contains(&known),
            "declining external completeness must preserve the proved local call: {locations:?}"
        );
        let traces = fixture.server.provider_decision_traces.lock();
        assert_ne!(
            traces.get("references").ok_or("missing trace")?["answering_tier"],
            "semantic_source_backed",
            "unknown external import must not re-enter the exact canonical tier"
        );
    }
    let lens = reference_lens(&fixture, "calc", 1)?;
    assert!(
        fixture.request("codeLens/resolve", lens)?.get("command").is_none(),
        "closed unknown import must not receive an exact count"
    );
    Ok(())
}
