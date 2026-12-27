//! Go to definition with the cursor on `my $self` itself returns that
//! declaration, not every `my $self` in the project. Uses of a variable keep
//! going to the declaration that is in scope.

mod support;

use serde_json::json;
use support::lsp_harness::{LspHarness, TempWorkspace};

const TREE: &str = "package Tree;
our $count = 0;
my $x = 9;
sub root { my ($self) = @_; my $item = $self; return $item }
1;
";

/// Opens `source` beside `TREE`, which declares the same names. Each check is
/// (cursor line, text to put the cursor on, nth occurrence on that line,
/// expected line, expected occurrence of the same text on that line).
fn check(
    source: &str,
    checks: &[(usize, &str, usize, usize, usize)],
) -> Result<(), Box<dyn std::error::Error>> {
    let column = |line: usize, text: &str, nth: usize| {
        source
            .lines()
            .nth(line)
            .and_then(|l| l.match_indices(text).nth(nth))
            .map(|(column, _)| column)
            .ok_or_else(|| format!("no {text} number {nth} on line {line}"))
    };
    let workspace = TempWorkspace::new()?;
    let mut harness = LspHarness::new();
    workspace.write("lib/Seq.pm", source)?;
    workspace.write("lib/Tree.pm", TREE)?;
    harness.initialize_with_root(&workspace.root_uri, None)?;
    let uri = workspace.uri("lib/Seq.pm");
    harness.open(&workspace.uri("lib/Tree.pm"), TREE)?;
    harness.open(&uri, source)?;
    harness.barrier();

    for &(line, text, nth, want_line, want_nth) in checks {
        let result = harness.request(
            "textDocument/definition",
            json!({
                "textDocument": {"uri": uri},
                "position": {"line": line, "character": column(line, text, nth)? + 1}
            }),
        )?;
        let case = format!("{text} number {nth} on line {line}: {result}");
        let places: Vec<_> = result.as_array().into_iter().flatten().collect();
        assert_eq!(places.len(), 1, "{case}");
        assert_eq!(places[0]["uri"], json!(uri), "{case}");
        assert_eq!(places[0]["range"]["start"]["line"], json!(want_line), "{case}");
        let start = places[0]["range"]["start"]["character"].as_u64().ok_or("no column")?;
        assert_eq!(start, column(want_line, text, want_nth)? as u64, "{case}");
    }
    Ok(())
}

#[test]
fn cursor_on_a_declaration_returns_only_that_declaration() -> Result<(), Box<dyn std::error::Error>>
{
    check(
        "package Seq;
sub id { my ($self) = @_; return $self }
sub len { my ($self) = @_; return $self }
sub all { for my $item (@_) { print $item } }
sub two { my ($item, $self) = @_; return $item }
1;
",
        &[
            (1, "$self", 0, 1, 0),
            (2, "$self", 0, 2, 0),
            (3, "$item", 0, 3, 0),
            (4, "$item", 0, 4, 0),
            (4, "$self", 0, 4, 0),
            (1, "$self", 1, 1, 0),
            (2, "$self", 1, 2, 0),
        ],
    )
}

#[test]
fn shadowed_our_and_closure_variables_keep_their_own_declaration()
-> Result<(), Box<dyn std::error::Error>> {
    check(
        "package Seq;
our $count = 1;
my $x = 1;
sub outer {
    my $x = 2;
    my $code = sub { return $x + $count };
    { my $x = 3; print $x; }
    return $x;
}
my $y = do { my $y = 4; $y };
1;
",
        &[
            (1, "$count", 0, 1, 0),
            (2, "$x", 0, 2, 0),
            (4, "$x", 0, 4, 0),
            (5, "$x", 0, 4, 0),
            (5, "$count", 0, 1, 0),
            (6, "$x", 0, 6, 0),
            (6, "$x", 1, 6, 0),
            (7, "$x", 0, 4, 0),
            (9, "$y", 0, 9, 0),
            (9, "$y", 1, 9, 1),
        ],
    )
}
