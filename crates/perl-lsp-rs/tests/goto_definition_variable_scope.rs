//! Go to definition on a use of a variable returns the declaration in scope,
//! whatever code surrounds the use, and never a same-named variable elsewhere.

mod support;

use serde_json::json;
use support::lsp_harness::{LspHarness, TempWorkspace};

const TREE: &str = "package Tree;
sub root { my ($self, $id, @ids) = @_; return $self }
1;
";

const SEQ: &str = "package Seq;
sub other { my ($self, $id, @ids) = @_; return }
sub find {
    my ($self, $id, @ids) = @_;
    $self->throw('none') unless $id;
    foreach (@ids) {
        return 1 if $id eq $_;
    }
    my %seen = (first => $id);
    $seen{$id} = $ids[0];
    return { self => $self, id => $id };
}
1;
";

#[test]
fn uses_go_to_the_declaration_in_scope() -> Result<(), Box<dyn std::error::Error>> {
    let workspace = TempWorkspace::new()?;
    let mut harness = LspHarness::new();
    workspace.write("lib/Tree.pm", TREE)?;
    workspace.write("lib/Seq.pm", SEQ)?;
    harness.initialize_with_root(&workspace.root_uri, None)?;
    let uri = workspace.uri("lib/Seq.pm");
    harness.open(&workspace.uri("lib/Tree.pm"), TREE)?;
    harness.open(&uri, SEQ)?;
    harness.barrier();

    // (line of the use, text at the cursor, line and column of the declaration)
    for (line, text, declared) in [
        (4, "$self", (3, 8)),
        (4, "$id", (3, 15)),
        (5, "@ids", (3, 20)),
        (6, "$id", (3, 15)),
        (8, "$id", (3, 15)),
        (9, "$seen", (8, 7)),
        (9, "$id", (3, 15)),
        (9, "$ids", (3, 20)),
        (10, "$self", (3, 8)),
        (10, "$id", (3, 15)),
    ] {
        let column = SEQ.lines().nth(line).and_then(|l| l.find(text)).ok_or(text)?;
        let result = harness.request(
            "textDocument/definition",
            json!({
                "textDocument": {"uri": uri},
                "position": {"line": line, "character": column + 1}
            }),
        )?;
        let case = format!("{text} on line {line}: {result}");
        let places: Vec<_> = result.as_array().into_iter().flatten().collect();
        assert_eq!(places.len(), 1, "{case}");
        assert_eq!(places[0]["uri"], json!(uri), "{case}");
        assert_eq!(
            places[0]["range"]["start"],
            json!({"line": declared.0, "character": declared.1}),
            "{case}"
        );
    }
    Ok(())
}
