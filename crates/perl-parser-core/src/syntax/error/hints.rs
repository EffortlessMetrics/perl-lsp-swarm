//! Actionable parse-error hints shared by `--check`, LSP, and other consumers (#16610).

use super::ParseError;

/// Build an actionable hint for a parse error without source context.
///
/// # Arguments
///
/// * `error` - The parse error to explain.
/// * `base_message` - The message already shown for `error`; may be empty.
///
/// # Returns
///
/// A suggested fix, or `None` when no targeted hint applies.
///
/// # Examples
///
/// ```rust
/// use perl_parser_core::error::{ParseError, build_parse_error_hint};
///
/// let error = ParseError::unexpected("expression", ";", 8);
/// assert!(build_parse_error_hint(&error, "").is_some());
/// ```
#[must_use]
pub fn build_parse_error_hint(error: &ParseError, base_message: &str) -> Option<String> {
    build_parse_error_hint_with_source(error, base_message, None)
}

/// Build an actionable hint, optionally using source text for delimiter-aware messages.
///
/// # Arguments
///
/// * `error` - The parse error to explain.
/// * `base_message` - The message already shown for `error`; may be empty.
/// * `source` - The text the error was found in, when available.
///
/// # Returns
///
/// A suggested fix, or `None` when no targeted hint applies.
///
/// # Examples
///
/// ```rust
/// use perl_parser_core::error::{ParseError, build_parse_error_hint_with_source};
///
/// let source = "my $m = $s =~ m/abc;";
/// let error = ParseError::unexpected("expression", "unknown token", 14);
/// let hint = build_parse_error_hint_with_source(&error, "", Some(source));
/// assert!(hint.is_some_and(|hint| hint.contains("closing '/'")));
/// ```
#[must_use]
pub fn build_parse_error_hint_with_source(
    error: &ParseError,
    base_message: &str,
    source: Option<&str>,
) -> Option<String> {
    match error {
        ParseError::UnexpectedToken { expected, found, location, .. } => {
            if expected.contains(';') || expected.contains("semicolon") {
                return Some("Missing semicolon after statement. Add `;` here.".to_string());
            }
            if found == ";" {
                return Some(format!(
                    "A {expected} is required here -- the statement appears incomplete"
                ));
            }
            if found == "}" || found == ")" || found == "]" {
                return Some(format!("Check for a missing {expected} before '{found}'"));
            }
            if expected.contains('{') || expected.contains("block") {
                return Some(format!(
                    "Add an opening '{{' to start the block (found {found})"
                ));
            }
            if expected.contains('}') {
                return Some(
                    "Add a closing '}' -- there may be an unmatched opening '{'".to_string(),
                );
            }
            if expected.contains(')') {
                return Some(
                    "Add a closing ')' -- there may be an unmatched opening '('".to_string(),
                );
            }
            if expected.contains(']') {
                return Some(
                    "Add a closing ']' -- there may be an unmatched opening '['".to_string(),
                );
            }
            if expected.to_lowercase().contains("variable") {
                return Some(
                    "Expected a variable like `$foo`, `@bar`, or `%hash` after the declaration keyword"
                        .to_string(),
                );
            }
            if expected.contains(',') || expected.to_lowercase().contains("comma") {
                return Some(
                    "Expected `,` between list elements -- check for a missing comma".to_string(),
                );
            }
            if expected.contains("expression") && found.contains("=>") {
                return Some(
                    "'=>' (fat arrow) is not valid here; \
                     did you forget a value before it?"
                        .to_string(),
                );
            }
            if expected.contains("expression") && found.contains("->") {
                return Some(
                    "'->' (arrow) is not valid here; \
                     did you forget the object or reference before it?"
                        .to_string(),
                );
            }
            if found.contains("unknown token") {
                if let Some(source) = source
                    && let Some(regex_hint) = unterminated_regex_delimiter_hint(source, *location)
                {
                    return Some(regex_hint);
                }
                return Some(
                    "Check for an unclosed string, regex, or heredoc near this position"
                        .to_string(),
                );
            }
            None
        }
        ParseError::UnexpectedEof => Some(
            "The file ended unexpectedly -- check for unclosed delimiters or missing semicolons"
                .to_string(),
        ),
        ParseError::UnclosedDelimiter { delimiter } => {
            Some(format!("Add a matching closing '{delimiter}' to complete the literal"))
        }
        ParseError::SyntaxError { message, .. } | ParseError::Advisory { message, .. } => {
            let msg_lower = message.to_lowercase();
            let base_lower = base_message.to_lowercase();
            if msg_lower.contains("semicolon") || msg_lower.contains("missing ;") {
                Some("Add a ';' at the end of the statement".to_string())
            } else if msg_lower.contains("heredoc") || base_lower.contains("heredoc") {
                Some(
                    "Check that the heredoc terminator appears on its own line with no extra whitespace"
                        .to_string(),
                )
            } else if msg_lower.contains("unclosed") && msg_lower.contains("delimiter") {
                // An unterminated `q(...)`-style literal, not an open block.
                Some(
                    "Check for an unclosed string, regex, or heredoc near this position"
                        .to_string(),
                )
            } else if msg_lower.contains("unclosed")
                || (msg_lower.contains("block") && msg_lower.contains("expected"))
                || msg_lower.contains("missing '}'")
            {
                Some("Unclosed `{` -- check for a missing `}` to close the block".to_string())
            } else {
                None
            }
        }
        ParseError::LexerError { message } => {
            let msg_lower = message.to_lowercase();
            if msg_lower.contains("unterminated") || msg_lower.contains("unclosed") {
                Some(
                    "Check for an unclosed string, regex, or heredoc near this position"
                        .to_string(),
                )
            } else if msg_lower.contains("invalid") && msg_lower.contains("character") {
                Some(
                    "Remove or replace the invalid character -- Perl source should be valid UTF-8 or the encoding declared with 'use utf8;'"
                        .to_string(),
                )
            } else {
                None
            }
        }
        ParseError::RecursionLimit => Some(
            "The code is too deeply nested -- consider refactoring into smaller subroutines"
                .to_string(),
        ),
        ParseError::InvalidNumber { literal } => Some(format!(
            "'{literal}' is not a valid number -- check for misplaced underscores or invalid digits"
        )),
        ParseError::InvalidString => Some(
            "Check for a missing closing quote or an invalid escape sequence".to_string(),
        ),
        ParseError::InvalidRegex { .. } => Some(
            "Check the regex pattern for unmatched delimiters, invalid quantifiers, or unescaped metacharacters"
                .to_string(),
        ),
        ParseError::NestingTooDeep { .. } => Some(
            "Reduce nesting depth by extracting inner logic into named subroutines".to_string(),
        ),
        ParseError::TreeDepthExceeded { .. } => {
            Some("Split the expression into several statements".to_string())
        }
        ParseError::Cancelled | ParseError::Recovered { .. } => None,
        _ => None,
    }
}

/// Name the missing closing delimiter of an unterminated match pattern.
///
/// The lexer reports an unterminated `m//`, `qr//` or bare `//` as one unknown
/// token that starts at the operator, so only the text at the error location is
/// evidence. Text elsewhere on the line (an operator inside a string, a
/// division) is not. Unterminated `s///`, `tr///` and `y///` arrive as their
/// own syntax errors and never reach this helper.
fn unterminated_regex_delimiter_hint(source: &str, location: usize) -> Option<String> {
    let literal = source.get(location..)?;
    let opening = if literal.starts_with('/') {
        '/'
    } else {
        literal
            .strip_prefix("qr")
            .or_else(|| literal.strip_prefix('m'))?
            .chars()
            .next()
            .filter(|c| !c.is_alphanumeric() && *c != '_' && !c.is_whitespace())?
    };
    let closing = match opening {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        '<' => '>',
        other => other,
    };
    Some(format!("Search pattern not terminated -- add the closing '{closing}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regex_family_literal_at_the_error_names_its_closing_delimiter() {
        for (literal, expected) in [
            ("m/abc;", "Search pattern not terminated -- add the closing '/'"),
            (r"m/abc\/def;", "Search pattern not terminated -- add the closing '/'"),
            ("/abc;", "Search pattern not terminated -- add the closing '/'"),
            ("qr{abc;", "Search pattern not terminated -- add the closing '}'"),
        ] {
            let source = format!("my $é = $s =~ {literal}\n");
            let location = source.len() - literal.len() - 1;
            assert_eq!(
                unterminated_regex_delimiter_hint(&source, location).as_deref(),
                Some(expected),
                "{literal}"
            );
        }
    }

    #[test]
    fn operator_text_away_from_the_error_is_not_a_regex() {
        let source = "my $u = \"http://m/x\"; my $é = $sum/2; my $x = \"abc;\n";
        let string_start = source.rfind('"').unwrap_or_default();
        assert_eq!(unterminated_regex_delimiter_hint(source, string_start), None);
        // Out-of-range and mid-character offsets are refused, not sliced.
        assert_eq!(unterminated_regex_delimiter_hint(source, source.len() + 9), None);
        let inside_char = source.find('é').unwrap_or_default() + 1;
        assert_eq!(unterminated_regex_delimiter_hint(source, inside_char), None);
        assert_eq!(unterminated_regex_delimiter_hint("my_sub;", 0), None);
    }

    #[test]
    fn unclosed_quote_operator_is_not_described_as_an_open_block() {
        let error =
            ParseError::syntax("Unclosed q delimiter in string operator before end of file", 8);
        assert_eq!(
            build_parse_error_hint(&error, "").as_deref(),
            Some("Check for an unclosed string, regex, or heredoc near this position")
        );
    }

    #[test]
    fn expected_closing_brace_keeps_its_hint() {
        let error = ParseError::unexpected("'}'", "end of input", 3);
        assert_eq!(
            build_parse_error_hint(&error, "").as_deref(),
            Some("Add a closing '}' -- there may be an unmatched opening '{'")
        );
    }

    #[test]
    fn too_deep_expression_suggests_splitting_it() {
        let error = ParseError::TreeDepthExceeded { depth: 1025, max_depth: 1024, location: 8 };
        assert_eq!(
            build_parse_error_hint(&error, "").as_deref(),
            Some("Split the expression into several statements")
        );
    }
}
