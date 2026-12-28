//! Substitution replacement delimiters after a paired pattern delimiter.
//!
//! Ground truth for every spelling below was taken from the real interpreter on
//! the build host — Strawberry Perl v5.32.1 (`perl -v`) — with `perl -c` on
//! one-line scripts of the form
//! `my $x="foo"; my $y=($x=~s<pattern><replacement>); print "R=[$y] X=[$x]\n";`,
//! plus `perl -MO=Deparse` to confirm how Perl reads the operator.
//!
//! Perl accepts ANY non-whitespace replacement delimiter after a paired pattern
//! delimiter, including alphanumeric ones, which are self-delimiting:
//! `s{foo}xbarx` replaces with `bar`, and `s{foo}x}y{z}x` replaces with `}y{z}`.
//! Perl requires that replacement to be terminated by the same character, so
//! `s{foo}bar` is "Substitution replacement not terminated".
//!
//! The lenient extractor must therefore parse the accepted spellings and must
//! not fabricate parts for the rejected ones, while the strict sibling keeps
//! its existing typed-error behaviour. The change is scoped to the delimiter
//! class that was rejected outright before — alphanumeric replacement
//! delimiters; every spelling that already parsed keeps its previous lenient
//! result, including unterminated replacements under other delimiters.

use perl_parser_core::Parser;
use perl_parser_core::syntax::quote::{
    SubstitutionError, extract_substitution_parts, extract_substitution_parts_strict,
};

type TestResult = Result<(), String>;

fn parts(input: &str) -> (String, String, String) {
    extract_substitution_parts(input)
}

fn parse_clean(source: &str) -> TestResult {
    let mut parser = Parser::new(source);
    parser.parse().map_err(|error| format!("{source:?}: {error:?}"))?;
    if !parser.errors().is_empty() {
        return Err(format!("{source:?}: unexpected diagnostics {:?}", parser.errors()));
    }
    Ok(())
}

fn parse_reports_error(source: &str) -> bool {
    let mut parser = Parser::new(source);
    match parser.parse() {
        Err(_) => true,
        Ok(_) => !parser.errors().is_empty(),
    }
}

/// Spellings real Perl (v5.32.1) accepts, with the parts it substitutes.
#[test]
fn accepted_replacement_delimiters_parse() -> TestResult {
    let cases = [
        // Alphanumeric replacement delimiters are self-delimiting.
        ("s{foo}xbarx", ("foo", "bar", "")),
        ("s{foo}xbarxg", ("foo", "bar", "g")),
        ("s{foo}xbarxgx", ("foo", "bar", "gx")),
        ("s{foo}xyx", ("foo", "y", "")),
        ("s{foo}barb", ("foo", "ar", "")),
        ("s{foo}ZbarZg", ("foo", "bar", "g")),
        ("s{foo}1bar1", ("foo", "bar", "")),
        ("s{foo}9bar9", ("foo", "bar", "")),
        ("s{foo}_bar_", ("foo", "bar", "")),
        // Every paired pattern delimiter may be followed by one.
        ("s[foo]xbarx", ("foo", "bar", "")),
        ("s(foo)XbarX", ("foo", "bar", "")),
        // The replacement body is scanned to the next delimiter, not balanced.
        ("s{foo}x{bar}x", ("foo", "{bar}", "")),
        ("s{foo}x}y{z}x", ("foo", "}y{z}", "")),
        // Whitespace between the two sections is still skipped.
        ("s{foo} xbarx", ("foo", "bar", "")),
        // Existing paired and mixed spellings are unchanged.
        ("s{foo}{bar}", ("foo", "bar", "")),
        ("s{foo} {bar}", ("foo", "bar", "")),
        ("s{foo}/bar/", ("foo", "bar", "")),
        ("s{foo}{bar}g", ("foo", "bar", "g")),
    ];

    for (input, expected) in cases {
        let (pattern, replacement, modifiers) = parts(input);
        if (pattern.as_str(), replacement.as_str(), modifiers.as_str()) != expected {
            return Err(format!(
                "{input:?}: expected {expected:?}, got ({pattern:?}, {replacement:?}, {modifiers:?})"
            ));
        }
    }
    Ok(())
}

/// Spellings real Perl (v5.32.1) rejects with "Substitution replacement not
/// terminated". These all open an alphanumeric replacement delimiter that
/// never comes back. The lenient extractor has no error channel, so it reports
/// the all-empty tuple it already uses for a token it cannot parse — it must
/// not invent a replacement or modifiers out of the unterminated text.
#[test]
fn rejected_unterminated_replacements_report_no_parts() -> TestResult {
    let cases = ["s{foo}bar", "s{foo}xbar", "s{foo} b a r ", "s{foo}x{bar}", "s{foo}x}{bar}"];

    for input in cases {
        let (pattern, replacement, modifiers) = parts(input);
        if !(pattern.is_empty() && replacement.is_empty() && modifiers.is_empty()) {
            return Err(format!(
                "{input:?}: Perl rejects this spelling, but the extractor returned \
                 ({pattern:?}, {replacement:?}, {modifiers:?})"
            ));
        }
    }
    Ok(())
}

/// Spellings the lenient extractor already handled keep their behaviour: a
/// token with no replacement section at all is still reported pattern-only,
/// and an unterminated replacement under a non-alphanumeric delimiter still
/// yields its lenient body (`s{{}}{{}` is pinned this way in perl-parser).
#[test]
fn existing_lenient_shapes_are_unchanged() -> TestResult {
    let cases = [
        ("s{old}", ("old", "", "")),
        ("s//", ("", "", "")),
        ("s/a/b/g", ("a", "b", "g")),
        ("s#a#b#gi", ("a", "b", "gi")),
        ("s{old}{new}gi", ("old", "new", "gi")),
        ("s(old)(new)ge", ("old", "new", "ge")),
        ("s{a{b}c}{x{y}z}", ("a{b}c", "x{y}z", "")),
        ("s{test{deep{nested}deep}test}{repl}", ("test{deep{nested}deep}test", "repl", "")),
        ("s{{}}{{}", ("{}", "{}", "")),
        ("s{foo}{bar", ("foo", "bar", "")),
        ("s{foo}/bar", ("foo", "bar", "")),
    ];

    for (input, expected) in cases {
        let (pattern, replacement, modifiers) = parts(input);
        if (pattern.as_str(), replacement.as_str(), modifiers.as_str()) != expected {
            return Err(format!(
                "{input:?}: expected {expected:?}, got ({pattern:?}, {replacement:?}, {modifiers:?})"
            ));
        }
    }
    Ok(())
}

/// The strict sibling is untouched: it already accepts alphanumeric replacement
/// delimiters and keeps its typed errors for the rest.
#[test]
fn strict_sibling_behaviour_is_unchanged() -> TestResult {
    let accepted = [
        ("s{foo}xbarx", ("foo", "bar", "")),
        ("s{foo}xbarxg", ("foo", "bar", "g")),
        ("s{foo}{bar}", ("foo", "bar", "")),
    ];
    for (input, expected) in accepted {
        let actual = extract_substitution_parts_strict(input);
        let expected = Ok((expected.0.to_string(), expected.1.to_string(), expected.2.to_string()));
        if actual != expected {
            return Err(format!("{input:?}: expected {expected:?}, got {actual:?}"));
        }
    }

    let rejected = [
        ("s{foo}bar", SubstitutionError::MissingClosingDelimiter),
        ("s{foo}x{bar}", SubstitutionError::MissingClosingDelimiter),
        ("s{foo}{bar", SubstitutionError::MissingClosingDelimiter),
        ("sabcXbarX", SubstitutionError::InvalidDelimiter('a')),
        ("s", SubstitutionError::MissingDelimiter),
    ];
    for (input, expected) in rejected {
        let actual = extract_substitution_parts_strict(input);
        if actual != Err(expected.clone()) {
            return Err(format!("{input:?}: expected Err({expected:?}), got {actual:?}"));
        }
    }
    Ok(())
}

/// End-to-end through the parser, which uses the strict sibling.
#[test]
fn parser_accepts_and_rejects_the_verified_spellings() -> TestResult {
    for source in [r#"$x =~ s{foo}xbarx;"#, r#"$x =~ s{foo}xbarxg;"#, r#"$x =~ s[foo]xbarx;"#] {
        parse_clean(source)?;
    }
    for source in [r#"$x =~ s{foo}bar;"#, r#"$x =~ s{foo}x{bar};"#] {
        if !parse_reports_error(source) {
            return Err(format!("{source:?}: Perl rejects this spelling, parser reported nothing"));
        }
    }
    Ok(())
}
