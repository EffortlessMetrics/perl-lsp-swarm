//! Go to definition on a subroutine or method signature parameter, and on
//! its uses, answers with that parameter, never with a same-named `my`
//! elsewhere in the file or the project. A use of a list-declared `my ($self)`
//! likewise stays on its own declaration when the file has one scalar
//! `my $self` in another sub.

mod support;

use serde_json::{Value, json};
use support::lsp_harness::{LspHarness, TempWorkspace};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const OTHER: &str = "package Other;
sub run { my ($self, $item) = @_; return $item }
1;
";

const SOURCE: &str = "package Seq;
use v5.36;
sub sig ($self, $item, @rest) { return $self->go($item, @rest) }
sub opt ($self, $item = $self->default) { return $item }
sub uni { my $note = \"日本語\"; my $self = 1; my $item = 2; return $self + $item }
my $code = sub ($item) { return $item };
sub lst { my ($self) = @_; return $self }
my $outer = 1; sub dflt ($outer = $outer) { return $outer }
1;
";

/// (cursor line, text, occurrence on that line) -> (line, occurrence) of the
/// expected declaration, in `SOURCE`.
const CASES: &[(usize, &str, usize, usize, usize)] = &[
    (2, "$self", 0, 2, 0),
    (2, "$item", 0, 2, 0),
    (2, "@rest", 0, 2, 0),
    (2, "$self", 1, 2, 0),
    (2, "$item", 1, 2, 0),
    (2, "@rest", 1, 2, 0),
    (3, "$self", 0, 3, 0),
    (3, "$item", 0, 3, 0),
    (3, "$self", 1, 3, 0),
    (3, "$item", 1, 3, 0),
    (4, "$self", 0, 4, 0),
    (4, "$self", 1, 4, 0),
    (5, "$item", 0, 5, 0),
    (5, "$item", 1, 5, 0),
    (6, "$self", 1, 6, 0),
    // Perl reads the outer `$outer` in a parameter's own default.
    (7, "$outer", 2, 7, 0),
    (7, "$outer", 3, 7, 1),
];

fn utf16_column(line: &str, text: &str, nth: usize) -> Result<(usize, usize), String> {
    let byte =
        line.match_indices(text).nth(nth).map(|(at, _)| at).ok_or(format!("no {text} #{nth}"))?;
    Ok((byte, line[..byte].encode_utf16().count()))
}

#[test]
fn signature_parameters_and_their_uses_answer_the_parameter() -> TestResult {
    let workspace = TempWorkspace::new()?;
    workspace.write("lib/Seq.pm", SOURCE)?;
    workspace.write("lib/Other.pm", OTHER)?;
    let mut harness = LspHarness::new();
    harness.initialize_with_root(&workspace.root_uri, None)?;
    let uri = workspace.uri("lib/Seq.pm");
    harness.open(&workspace.uri("lib/Other.pm"), OTHER)?;
    harness.open(&uri, SOURCE)?;
    harness.barrier();

    let lines: Vec<&str> = SOURCE.lines().collect();
    let mut failures = Vec::new();
    for &(line, text, nth, want_line, want_nth) in CASES {
        let (_, column) = utf16_column(lines[line], text, nth)?;
        let result = harness.request(
            "textDocument/definition",
            json!({
                "textDocument": {"uri": uri},
                "position": {"line": line, "character": column + 1}
            }),
        )?;
        let (_, want_column) = utf16_column(lines[want_line], text, want_nth)?;
        let places: Vec<&Value> = result.as_array().into_iter().flatten().collect();
        let ok = places.len() == 1
            && places[0]["uri"] == json!(uri)
            && places[0]["range"]["start"]["line"] == json!(want_line)
            && places[0]["range"]["start"]["character"] == json!(want_column);
        if !ok {
            failures.push(format!("{text} #{nth} on line {line}: {result}"));
        }
    }
    assert!(failures.is_empty(), "wrong answers:\n{}", failures.join("\n"));
    Ok(())
}
