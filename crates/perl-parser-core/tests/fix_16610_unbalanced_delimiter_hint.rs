//! #16610: `--check` names the unterminated regex delimiter from the shared hint table.

use perl_parser_core::Parser;
use perl_parser_core::error::get_error_contexts;
use perl_tdd_support::must;

#[test]
fn check_context_names_the_missing_regex_delimiter() {
    // The first source is the #16610 evidence fixture; the others pin the forms
    // a scan of the raw line gets wrong.
    for (source, closing) in [
        ("use strict;\nuse warnings;\nmy $s = \"abc\";\nmy $m = $s =~ m/abc;\n", '/'),
        ("my $m = $s =~ m/abc\\/def;\n", '/'),
        ("my $x = $sum/2; my $m = $s =~ /abc;\n", '/'),
        ("my $r = qr{abc;\n", '}'),
    ] {
        let mut parser = Parser::new(source);
        must(parser.parse());
        let contexts = get_error_contexts(parser.errors(), source);
        assert!(!contexts.is_empty(), "fixture must report a parse error: {source:?}");
        for context in contexts {
            assert_eq!(
                context.suggestion.as_deref(),
                Some(
                    format!("Search pattern not terminated -- add the closing '{closing}'")
                        .as_str()
                ),
                "{source:?}"
            );
        }
    }
}

#[test]
fn regex_text_inside_a_string_is_not_reported_as_an_open_regex() {
    let source = "my $u = \"see m/\"; my $x = \"abc;\n";
    let mut parser = Parser::new(source);
    must(parser.parse());
    let contexts = get_error_contexts(parser.errors(), source);
    assert!(!contexts.is_empty(), "fixture must report a parse error");
    for context in contexts {
        assert_eq!(
            context.suggestion.as_deref(),
            Some("Check for an unclosed string, regex, or heredoc near this position")
        );
    }
}
