//! Strict-substitution error regression bank.
//!
//! Companion to `quote_substitution_regression_bank`-style coverage: asserts the
//! structured `SubstitutionError` surface of `extract_substitution_parts_strict`,
//! and in particular that `SubstitutionError::InvalidDelimiter` reaches parity
//! with its sibling `TransliterationError::InvalidDelimiter` (issue #2823).
use perl_parser::quote_parser::{SubstitutionError, extract_substitution_parts_strict};

#[test]
fn substitution_regression_bank_valid_cases() {
    let cases = [
        ("s/a/b/", ("a", "b", "")),
        ("s/foo/bar/gi", ("foo", "bar", "gi")),
        ("s{pattern}{replacement}", ("pattern", "replacement", "")),
        ("s[foo]{bar}r", ("foo", "bar", "r")),
        // '#' is a valid non-paired, non-alphanumeric delimiter
        ("s#a#b#", ("a", "b", "")),
        // whitespace between `s` and a paired delimiter is allowed
        ("s {a}{b}", ("a", "b", "")),
        // A Unicode-alphanumeric replacement delimiter after a paired pattern
        // delimiter is legal and self-delimiting (#5938), as in real Perl.
        ("s{foo}αbarα", ("foo", "bar", "")),
    ];

    for (input, expected) in cases {
        let actual = extract_substitution_parts_strict(input);
        assert_eq!(
            actual,
            Ok((expected.0.to_string(), expected.1.to_string(), expected.2.to_string())),
            "unexpected strict parse for {input:?}"
        );
    }
}

#[test]
fn substitution_regression_bank_strict_errors() {
    let cases = [
        ("s/foo/bar/z", SubstitutionError::InvalidModifier('z')),
        // Alphanumeric delimiter after `s` is invalid (Perl forbids it), mirroring
        // `tr a/b/` -> TransliterationError::InvalidDelimiter('a').
        ("sabcXbarX", SubstitutionError::InvalidDelimiter('a')),
        // Paired search delimiter followed by an alphanumeric replacement delimiter
        // is legal and self-delimiting (#5938): `b` opens a replacement body that
        // never closes, so the error is the missing closing delimiter.
        ("s{foo}bar", SubstitutionError::MissingClosingDelimiter),
        // Unicode-alphanumeric delimiters right after `s` are rejected too: the
        // predicate uses full `is_alphanumeric()` to match the lexer's own
        // delimiter gate, keeping the strict parser's notion of a valid opening
        // delimiter aligned with the lexer.
        ("sαaαbα", SubstitutionError::InvalidDelimiter('α')),
        ("s/foo/bar", SubstitutionError::MissingClosingDelimiter),
        ("s{foo}{bar", SubstitutionError::MissingClosingDelimiter),
        ("s", SubstitutionError::MissingDelimiter),
    ];

    for (input, expected) in cases {
        let actual = extract_substitution_parts_strict(input);
        assert_eq!(actual, Err(expected), "expected strict error for {input:?}");
    }
}
