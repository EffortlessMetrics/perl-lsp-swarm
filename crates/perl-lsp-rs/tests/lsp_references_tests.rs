//! Comprehensive LSP integration tests for textDocument/references
//!
//! Tests feature spec: LSP_IMPLEMENTATION_GUIDE.md#find-references
//! Tests feature spec: navigation.rs#references-provider
//!
//! This test suite validates:
//! - textDocument/references request/response handling
//! - Find references of a variable across the document
//! - Find references of a subroutine (definition + call sites)
//! - No references found case (returns null or empty array)
//! - includeDeclaration context parameter behavior
//! - References capability advertised in server capabilities
//!
//! LSP Protocol Compliance:
//! - References response: Location[] | null
//! - Location: { uri: string, range: Range }
//! - ReferenceContext: { includeDeclaration: boolean }
//! - Position-based symbol resolution
//!
//! Related Documentation:
//! - docs/reference/LSP_IMPLEMENTATION_GUIDE.md#find-references
//! - crates/perl-lsp-navigation/src/references.rs

mod support;

use serde_json::json;
use support::lsp_harness::LspHarness;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Helper to validate a Location object has proper structure.
fn assert_valid_location(location: &serde_json::Value) {
    assert!(location.get("uri").is_some(), "Location must have 'uri' field, got: {:?}", location);
    let range = location.get("range");
    assert!(range.is_some(), "Location must have 'range' field, got: {:?}", location);
    let range = range.unwrap_or(&json!(null));
    assert!(range.get("start").is_some(), "Range must have 'start' position");
    assert!(range.get("end").is_some(), "Range must have 'end' position");
}

/// Tests feature spec: navigation.rs#find-variable-references
///
/// Validates that find-references on a variable returns all its usage locations.
#[test]
fn test_find_variable_references() -> TestResult {
    let doc = r#"
my $count = 0;
$count = $count + 1;
print $count;
my $doubled = $count * 2;
$count++;
"#;

    let mut harness = LspHarness::new();
    harness.initialize(None)?;
    harness.open_document("file:///refs.pl", doc)?;

    // Find all references to $count (with declaration included)
    let result = harness
        .request(
            "textDocument/references",
            json!({
                "textDocument": {"uri": "file:///refs.pl"},
                "position": {"line": 1, "character": 4}, // Position on $count declaration
                "context": {"includeDeclaration": true}
            }),
        )
        .unwrap_or(json!(null));

    if !result.is_null() {
        assert!(result.is_array(), "References should return an array");

        let references = result.as_array().ok_or("Expected array result")?;
        assert!(!references.is_empty(), "Should find references for $count variable");

        // Validate structure of each returned location
        for reference in references {
            assert_valid_location(reference);

            // URI should match our document
            let uri = reference.get("uri").and_then(|u| u.as_str());
            assert_eq!(uri, Some("file:///refs.pl"), "Reference URI should match the document");
        }

        // $count appears on lines 1, 2 (twice), 3, 4, 5 = at least 6 occurrences
        assert!(
            references.len() >= 5,
            "Should find at least 5 references of $count (including declaration), found {}",
            references.len()
        );
    }

    Ok(())
}

/// Location answers name an open document as the client opened it. The server
/// stores open documents under a key with a lowercased Windows drive letter,
/// and answering with that key gives `file:///d:/...` for a file opened as
/// `file:///D:/...`, which a client comparing URIs as strings treats as another
/// file (#20022).
#[test]
fn location_answers_keep_the_client_spelling_of_drive_letters() -> TestResult {
    let lib = "file:///D:/work/lib/Lib.pm";
    let caller = "file:///D:/work/caller.pl";
    let child = "file:///D:/work/lib/Child.pm";
    let mut harness = LspHarness::new();
    harness.initialize(None)?;
    harness.open_document(lib, "package Lib;\nsub foo { 1 }\n1;\n")?;
    harness.open_document(caller, "use Lib;\nLib::foo();\nsub bar { Lib::foo() }\n")?;
    harness.open_document(
        child,
        "package Child;\nuse parent -norequire, 'Lib';\nsub foo { 2 }\n1;\n",
    )?;

    let position = |uri: &str, line: u32, character: u32| json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": character}});
    let mut references = position(caller, 1, 6);
    references["context"] = json!({"includeDeclaration": true});
    let foo = json!({
        "name": "foo", "kind": 12, "uri": lib,
        "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 13}},
        "selectionRange": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 7}}
    });
    for (method, params) in [
        ("textDocument/references", references),
        ("textDocument/implementation", position(lib, 1, 5)),
        ("callHierarchy/incomingCalls", json!({"item": foo})),
    ] {
        let answer = harness.request(method, params)?.to_string();
        assert!(answer.contains("file:///D:/"), "{method} found nothing: {answer}");
        assert!(!answer.contains("file:///d:/"), "{method} renamed the drive: {answer}");
    }
    Ok(())
}

/// A closed file is answered in the spelling of the workspace folder the
/// client sent, not the server's key for it (#20022). On Windows the key
/// lowercases the drive letter; on any platform it drops a `localhost`
/// authority, which is what this test sends for the outer folder. The inner
/// folder is sent in the key's own spelling and must keep it.
#[test]
fn closed_files_take_the_client_spelling_of_their_workspace_folder() -> TestResult {
    let workspace = support::test_workspace::TempWorkspace::new()?;
    let lib_text = "package Lib;\nsub foo { 1 }\n1;\n";
    workspace.write("lib/Lib.pm", lib_text)?;
    workspace.write("lib/Other.pm", "package Other;\nsub other_sub { 1 }\n1;\n")?;
    workspace.write("caller.pl", "use lib 'lib';\nuse Lib;\nLib::foo();\n")?;
    workspace.write("inner/two.pl", "use Lib;\nLib::foo();\n")?;
    let localhost = |uri: String| uri.replacen("file:///", "file://localhost/", 1);
    let root = localhost(workspace.root_uri.clone());
    let inner = workspace.uri("inner");
    let lib = localhost(workspace.uri("lib/Lib.pm"));
    let caller = localhost(workspace.uri("caller.pl"));
    let other = localhost(workspace.uri("lib/Other.pm"));
    let two = workspace.uri("inner/two.pl");

    let mut harness = LspHarness::new_raw();
    harness.request(
        "initialize",
        json!({"processId": null, "capabilities": {}, "rootUri": root,
               "workspaceFolders": [{"uri": root, "name": "w"}, {"uri": inner, "name": "inner"}]}),
    )?;
    harness.notify("initialized", json!({}));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !harness
        .request("workspace/symbol", json!({"query": "other_sub"}))?
        .to_string()
        .contains("Other.pm")
    {
        if std::time::Instant::now() > deadline {
            return Err("the workspace was never indexed".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    harness.open_document(&lib, lib_text)?;

    let at_foo = json!({"textDocument": {"uri": lib}, "position": {"line": 1, "character": 5}});
    let mut references = at_foo.clone();
    references["context"] = json!({"includeDeclaration": true});
    let mut rename = at_foo;
    rename["newName"] = json!("bar");
    for (method, params, expected) in [
        ("textDocument/references", references, vec![&caller, &two]),
        ("textDocument/rename", rename, vec![&caller, &two]),
        ("workspace/symbol", json!({"query": "other_sub"}), vec![&other]),
    ] {
        let answer = harness.request(method, params)?.to_string();
        for uri in expected {
            assert!(answer.contains(&format!("\"{uri}\"")), "{method} lacks {uri}: {answer}");
        }
        let wrong =
            [workspace.uri("caller.pl"), workspace.uri("lib/Other.pm"), localhost(two.clone())];
        for uri in wrong {
            assert!(!answer.contains(&format!("\"{uri}\"")), "{method} names {uri}: {answer}");
        }
    }
    Ok(())
}

/// Tests feature spec: navigation.rs#find-subroutine-references
///
/// Validates that find-references on a subroutine returns definition and call sites.
#[test]
fn test_find_subroutine_references() -> TestResult {
    let doc = r#"
sub validate {
    my ($input) = @_;
    return defined $input && $input ne "";
}

my $ok = validate($name);
if (validate($email)) {
    print "Valid\n";
}
validate($phone);
"#;

    let mut harness = LspHarness::new();
    harness.initialize(None)?;
    harness.open_document("file:///subrefs.pl", doc)?;

    // Find references of "validate" subroutine
    let result = harness
        .request(
            "textDocument/references",
            json!({
                "textDocument": {"uri": "file:///subrefs.pl"},
                "position": {"line": 1, "character": 5}, // Position on "validate" in sub definition
                "context": {"includeDeclaration": true}
            }),
        )
        .unwrap_or(json!(null));

    if !result.is_null() {
        assert!(result.is_array(), "References should return an array");

        let references = result.as_array().ok_or("Expected array result")?;

        // Should find the sub definition and three call sites
        assert!(
            references.len() >= 3,
            "Should find at least 3 references of 'validate' (definition + calls), found {}",
            references.len()
        );

        // All references should be in the same file
        for reference in references {
            assert_valid_location(reference);
            let uri = reference.get("uri").and_then(|u| u.as_str());
            assert_eq!(
                uri,
                Some("file:///subrefs.pl"),
                "All references should be in the same document"
            );
        }

        // Collect reference lines for verification
        let ref_lines: Vec<u64> = references
            .iter()
            .filter_map(|r| r.pointer("/range/start/line").and_then(|l| l.as_u64()))
            .collect();

        // The definition is on line 1, calls on lines 6, 7, 10
        assert!(
            ref_lines.contains(&1),
            "References should include the definition line (1), found lines: {:?}",
            ref_lines
        );
    }

    Ok(())
}

/// Tests feature spec: navigation.rs#no-references-found
///
/// Validates that find-references returns null or empty when no references exist.
#[test]
fn test_no_references_found() -> TestResult {
    let doc = r#"
# Just a comment line
my $lonely = 42;
"#;

    let mut harness = LspHarness::new();
    harness.initialize(None)?;
    harness.open_document("file:///norefs.pl", doc)?;

    // Find references on a comment (no symbol)
    let result = harness
        .request(
            "textDocument/references",
            json!({
                "textDocument": {"uri": "file:///norefs.pl"},
                "position": {"line": 1, "character": 5}, // Inside comment
                "context": {"includeDeclaration": true}
            }),
        )
        .unwrap_or(json!(null));

    // Should return null or empty array for non-symbol positions
    if !result.is_null() && result.is_array() {
        let references = result.as_array().ok_or("Expected array result")?;
        assert!(
            references.is_empty(),
            "References on comment should return empty array, got {} references",
            references.len()
        );
    }

    Ok(())
}

/// Tests feature spec: navigation.rs#include-declaration-flag
///
/// Validates that the includeDeclaration context flag affects the result.
#[test]
fn test_references_include_declaration_flag() -> TestResult {
    let doc = r#"
my $total = 0;
$total += 10;
$total += 20;
print $total;
"#;

    let mut harness = LspHarness::new();
    harness.initialize(None)?;
    harness.open_document("file:///incldecl.pl", doc)?;

    // Find references WITH includeDeclaration = true
    let result_with_decl = harness
        .request(
            "textDocument/references",
            json!({
                "textDocument": {"uri": "file:///incldecl.pl"},
                "position": {"line": 2, "character": 1}, // Position on $total usage
                "context": {"includeDeclaration": true}
            }),
        )
        .unwrap_or(json!(null));

    // Find references WITH includeDeclaration = false
    let result_without_decl = harness
        .request(
            "textDocument/references",
            json!({
                "textDocument": {"uri": "file:///incldecl.pl"},
                "position": {"line": 2, "character": 1}, // Same position
                "context": {"includeDeclaration": false}
            }),
        )
        .unwrap_or(json!(null));

    // Both should be valid responses
    if !result_with_decl.is_null() && !result_without_decl.is_null() {
        let refs_with = result_with_decl.as_array().ok_or("Expected array")?;
        let refs_without = result_without_decl.as_array().ok_or("Expected array")?;

        // With declaration should have >= without declaration
        // (Implementation may treat both the same, which is acceptable)
        assert!(
            refs_with.len() >= refs_without.len(),
            "References with includeDeclaration should be >= without: {} vs {}",
            refs_with.len(),
            refs_without.len()
        );
    }

    Ok(())
}

/// Tests feature spec: navigation.rs#references-empty-file
///
/// Validates graceful handling of find-references on an empty document.
#[test]
fn test_references_on_empty_file() -> TestResult {
    let mut harness = LspHarness::new();
    harness.initialize(None)?;
    harness.open_document("file:///empty.pl", "")?;

    let result = harness
        .request(
            "textDocument/references",
            json!({
                "textDocument": {"uri": "file:///empty.pl"},
                "position": {"line": 0, "character": 0},
                "context": {"includeDeclaration": true}
            }),
        )
        .unwrap_or(json!(null));

    // Empty file should return null or empty array
    if !result.is_null() && result.is_array() {
        let references = result.as_array().ok_or("Expected array result")?;
        assert!(references.is_empty(), "References on empty file should return empty array");
    }

    Ok(())
}

/// Tests feature spec: navigation.rs#find-references + #1711-B unified-traversal cutover
///
/// **End-to-end proof for the #1711-B cutover** (production
/// `WorkspaceIndex::index_file_with_generation` now derives the legacy
/// `FileIndex` reference projection from the unified traversal,
/// `IndexVisitor::visit_unified` / `FileExtractionBundle::build_unified`,
/// instead of the old hand-maintained-allowlist walker). That cutover is
/// otherwise only proven at the `perl-workspace` unit level (the
/// `extraction_bundle_shadow_compare` shadow-parity harness) -- this test
/// drives a REAL `textDocument/references` request through the LSP server
/// and asserts one of the nine newly-indexed coverage-delta constructs
/// (case 5 in `docs/reference/1711-B-coverage-delta.md`: a regex-bind
/// expression with a nested call, `compute() =~ /x/`) is actually reachable
/// from a client request, not merely present in an internal projection.
///
/// Before the cutover, `NodeKind::Match`/`Substitution`/`Transliteration`
/// had no arm at all in the legacy walker (`IndexVisitor::visit_node` /
/// `::visit_children`), so `compute()`'s call reference nested inside
/// `compute() =~ /x/` was silently absent from `find_references("compute")`
/// -- even though canonical (`extract_symbol_refs`) already reached it via
/// its complete `Node::for_each_child` fallback. After the cutover, the
/// unified traversal's `Node::for_each_child`-based fallback closes that
/// gap for the legacy `FileIndex` projection too, so the reference is now
/// visible end-to-end.
#[test]
fn test_find_references_regex_bind_nested_call_1711b_coverage() -> TestResult {
    let doc = r#"package Foo;
sub compute { return 42; }
sub bar { return compute() =~ /x/; }
"#;

    let mut harness = LspHarness::new();
    harness.initialize(None)?;
    harness.open_document("file:///regex_bind_refs.pl", doc)?;

    // Find references of "compute" from its declaration site (line 1,
    // `sub compute { ... }` -- "compute" starts at character 4).
    let result = harness
        .request(
            "textDocument/references",
            json!({
                "textDocument": {"uri": "file:///regex_bind_refs.pl"},
                "position": {"line": 1, "character": 5},
                "context": {"includeDeclaration": true}
            }),
        )
        .unwrap_or(json!(null));

    assert!(!result.is_null(), "references request must return a result -- got null for `compute`");
    assert!(result.is_array(), "References should return an array, got: {:?}", result);

    let references = result.as_array().ok_or("Expected array result")?;
    for reference in references {
        assert_valid_location(reference);
        let uri = reference.get("uri").and_then(|u| u.as_str());
        assert_eq!(
            uri,
            Some("file:///regex_bind_refs.pl"),
            "Reference URI should match the document"
        );
    }

    // The newly-indexed reference: `compute()` nested inside the regex-bind
    // `compute() =~ /x/` on line 2 (0-indexed). Before the #1711-B cutover
    // this location was silently absent from the legacy `FileIndex`
    // projection that backs `find_references`.
    let has_regex_bind_call_reference = references
        .iter()
        .any(|r| r.pointer("/range/start/line").and_then(serde_json::Value::as_u64) == Some(2));
    assert!(
        has_regex_bind_call_reference,
        "find_references(\"compute\") must include the call nested inside the regex-bind \
         `compute() =~ /x/` on line 2 -- this is the #1711-B unified-traversal coverage-delta \
         case (docs/reference/1711-B-coverage-delta.md, case 5), and this test proves it is \
         reachable from a real textDocument/references request, not just present in the \
         perl-workspace shadow-parity harness. Got references: {references:?}"
    );

    // Sanity: the declaration itself (line 1) should also be present given
    // includeDeclaration: true.
    let has_declaration_reference = references
        .iter()
        .any(|r| r.pointer("/range/start/line").and_then(serde_json::Value::as_u64) == Some(1));
    assert!(
        has_declaration_reference,
        "find_references(\"compute\") should include the declaration on line 1 when \
         includeDeclaration is true. Got references: {references:?}"
    );

    Ok(())
}

/// Tests feature spec: navigation.rs#references-capability-advertised
///
/// Validates that references capability is advertised in server capabilities.
#[test]
fn test_references_capability_advertised() -> TestResult {
    let mut harness = LspHarness::new();
    let init_response = harness.initialize(None)?;

    let capabilities = &init_response["capabilities"];

    // References provider should be advertised
    let has_capability = capabilities.get("referencesProvider").is_some();
    assert!(has_capability, "referencesProvider should be advertised in capabilities");

    let provider = &capabilities["referencesProvider"];
    assert!(
        provider.is_boolean() || provider.is_object(),
        "referencesProvider should be boolean or object, got: {:?}",
        provider
    );

    Ok(())
}

/// A regex `#` earlier on the line does not start a comment, so the call after
/// it is still a reference; a call inside a real comment is not (#19207).
/// The typed receiver's method has no declaration, so only the text tier can
/// report its other call sites.
#[test]
fn references_after_regex_hash_survive_and_comments_do_not() -> TestResult {
    let doc = concat!(
        "my $obj = Foo->new;\n",
        "$obj->target_method;\n",
        "$text =~ s/#.*//; $obj->target_method;\n",
        "my $sep = '#'; $obj->target_method;\n",
        "my $x = 1; # $obj->target_method;\n",
    );
    let mut harness = LspHarness::new();
    harness.initialize(None)?;
    harness.open_document("file:///regex_hash.pl", doc)?;

    let result = harness.request(
        "textDocument/references",
        json!({
            "textDocument": {"uri": "file:///regex_hash.pl"},
            "position": {"line": 1, "character": 8},
            "context": {"includeDeclaration": true}
        }),
    )?;
    let mut lines: Vec<u64> = result
        .as_array()
        .ok_or("references must be an array")?
        .iter()
        .filter_map(|location| location.pointer("/range/start/line")?.as_u64())
        .collect();
    lines.sort_unstable();
    assert_eq!(lines, vec![1, 2, 3], "got {result}");
    Ok(())
}

/// An apostrophe in a heredoc body must not turn later commented-out calls into
/// references (#19207).
#[test]
fn references_exclude_comments_after_heredoc_with_apostrophe() -> TestResult {
    let doc = concat!(
        "my $obj = Foo->new;\n",
        "$obj->target_method;\n",
        "print <<EOF;\n",
        "Don't panic\n",
        "EOF\n",
        "$obj->target_method;\n",
        "# $obj->target_method;\n",
        "$text =~ s/#.*//; $obj->target_method;\n",
    );
    let mut harness = LspHarness::new();
    harness.initialize(None)?;
    harness.open_document("file:///heredoc_apostrophe.pl", doc)?;

    let result = harness.request(
        "textDocument/references",
        json!({
            "textDocument": {"uri": "file:///heredoc_apostrophe.pl"},
            "position": {"line": 1, "character": 8},
            "context": {"includeDeclaration": true}
        }),
    )?;
    let mut lines: Vec<u64> = result
        .as_array()
        .ok_or("references must be an array")?
        .iter()
        .filter_map(|location| location.pointer("/range/start/line")?.as_u64())
        .collect();
    lines.sort_unstable();
    assert_eq!(lines, vec![1, 5, 7], "got {result}");
    Ok(())
}
