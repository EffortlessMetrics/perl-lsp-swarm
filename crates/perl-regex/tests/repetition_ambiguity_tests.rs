//! Nested quantifiers are a risk only when a text can be split between the
//! inner and the outer repetition in more than one way (#19914).

use perl_regex::RegexValidator;

fn is_reported(pattern: &str) -> bool {
    !RegexValidator::new().analyze(pattern).facts.nested_quantifiers.is_empty()
}

#[test]
fn repetitions_with_one_possible_split_are_not_reported() {
    for pattern in [
        r"^(?:\w+:)*(\w+)$",
        r"(?:[-\w]+:)*",
        r"^\d+(?:\.\d+)*$",
        r"(?:\s+\w+)*",
        r"^(\w+(?:::\w+)*)$",
        r"(?:(\w+)\s*=\s*(\d+);)+",
        r"(?:a+d|b+c)*",
        r"(?:(?:\w+,)*;)*",
        r"(?:\w+(?:\.\w+)?;)*",
        r"(?:ab{2,3}c)+",
        r"(?x: (?: \w+ : )* ) # one split",
        r"(?i:(?:[a-z]+[0-9])*)",
        r"(?:(?=\w)\w+\b,)*",
        r#"(?:[^"\\]*\\.)*"#,
    ] {
        assert!(!is_reported(pattern), "only one split is possible in {pattern}");
    }
}

#[test]
fn repetitions_with_several_possible_splits_stay_reported() {
    for pattern in [
        // The inner part can continue in the next repetition.
        r"(a+)+",
        r"(?:\w+\s*)*",
        r"(?:\w+:?)*",
        r"(?:\s*\w+)*",
        r#"(?:[^"\\]+|\\.)*"#,
        r"(a+){2,5}",
        r"(?:a+|b+c)*",
        // The separator is matched by a neighbour.
        r"(?:[\w:]+:)*",
        r"(?:.+,)*",
        r"(?:\w+\d)*",
        // The separator is unique, but the text beside it splits several ways.
        r"(?:\s*,\s*)*",
        r"(?:\w+\d*:)*",
        // Alternatives that start alike or can both be empty.
        r"(?:a+:|ab:)*",
        r"(?:(?:a?|b?)c+)*",
        // Case-insensitive matching makes the separator part of the word.
        r"(?i)(?:[a-z]+X)*",
        // Not modelled, so not proven.
        r"(?:\w+$sep)*",
        r"(?:(\w)\w*\1)*",
        r"(?:[[:alpha:]]+:)*",
        r"(?:\w+\x3a)*",
    ] {
        assert!(is_reported(pattern), "several splits are possible in {pattern}");
    }
}
