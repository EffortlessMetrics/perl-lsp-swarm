//! Tokenization utilities shared by parser-facing entry points.
//!
//! Helpers in this module identify Perl data-section markers (`__DATA__` and
//! `__END__`) using lexer tokens, so callers can safely split executable code
//! from trailing payload without matching markers embedded in strings,
//! heredocs, or POD content.

const DATA_SECTION_MARKERS: [&str; 2] = ["__DATA__", "__END__"];

fn may_contain_data_section_marker(text: &str) -> bool {
    DATA_SECTION_MARKERS.iter().any(|marker| text.contains(marker))
}

fn marker_is_unindented_line_start(source: &str, marker_start: usize) -> bool {
    marker_start == 0 || matches!(source.as_bytes().get(marker_start - 1), Some(b'\n' | b'\r'))
}

/// Find the byte offset of a __DATA__ or __END__ marker in the source text.
/// Uses the lexer to avoid false positives in heredocs/POD.
/// Returns the byte offset of the start of the marker, or None if not found.
pub fn find_data_marker_byte_lexed(s: &str) -> Option<usize> {
    // Cheap prefilter: avoid constructing the lexer when marker substrings are absent.
    if !may_contain_data_section_marker(s) {
        return None;
    }

    scan_marker(s, MarkerScanMode::Compatibility)
        .ok()
        .and_then(|scan| scan.marker.map(|token| token.start))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MarkerScanMode {
    Compatibility,
    Strict,
}

pub(super) struct MarkerObservation {
    pub marker: Option<crate::Token>,
    pub tokens_examined: usize,
}

/// The same token and physical-column rule governs both entry points. Only
/// the opt-in strict view requires evidence through the first marker or EOF.
pub(super) fn scan_marker(
    source: &str,
    mode: MarkerScanMode,
) -> Result<MarkerObservation, super::projection::ProjectionError> {
    let mut lexer = match mode {
        MarkerScanMode::Strict => crate::PerlLexer::with_body_tokens(source),
        MarkerScanMode::Compatibility => crate::PerlLexer::new(source),
    };
    observe_marker(source, mode, std::iter::from_fn(|| lexer.next_token()))
}

fn observe_marker(
    source: &str,
    mode: MarkerScanMode,
    tokens: impl Iterator<Item = crate::Token>,
) -> Result<MarkerObservation, super::projection::ProjectionError> {
    use super::projection::ProjectionError;
    use crate::TokenType;

    let mut strict = StrictMarkerState::default();
    for (index, token) in tokens.enumerate() {
        if mode == MarkerScanMode::Strict {
            strict.observe(source, &token)?;
        }
        match token.token_type {
            TokenType::DataMarker(_) if marker_is_unindented_line_start(source, token.start) => {
                return Ok(MarkerObservation { marker: Some(token), tokens_examined: index + 1 });
            }
            TokenType::EOF => {
                return Ok(MarkerObservation { marker: None, tokens_examined: index + 1 });
            }
            _ => {}
        }
    }
    Err(ProjectionError::InstrumentFailure)
}

#[derive(Default)]
struct StrictMarkerState {
    open_heredocs: usize,
    delimiter_context: DelimiterContext,
}

/// The standalone lexer lacks the parser's statement and call context.
/// Admit ambiguous slash/shift spellings only at these explicit anchors.
#[derive(Default, PartialEq, Eq)]
enum DelimiterContext {
    #[default]
    StartOfTerm,
    AfterNumber,
    Unresolved,
}

impl StrictMarkerState {
    fn observe(
        &mut self,
        source: &str,
        token: &crate::Token,
    ) -> Result<(), super::projection::ProjectionError> {
        use super::projection::ProjectionError::{
            AmbiguousLexicalState, InstrumentFailure, UnsupportedContext,
        };
        use crate::TokenType::*;

        if token.text.starts_with('/') || token.text.starts_with("<<") {
            let supported = match &token.token_type {
                RegexMatch | HeredocStart => {
                    self.delimiter_context == DelimiterContext::StartOfTerm
                }
                Division | Operator(_) => self.delimiter_context == DelimiterContext::AfterNumber,
                _ => true,
            };
            if !supported {
                return Err(UnsupportedContext);
            }
        }
        self.delimiter_context = match &token.token_type {
            Number(_) => DelimiterContext::AfterNumber,
            LeftParen | LeftBracket | Semicolon | Comma | FatComma => DelimiterContext::StartOfTerm,
            Operator(op) if matches!(&**op, "=" | "=~" | "!~") => DelimiterContext::StartOfTerm,
            _ => DelimiterContext::Unresolved,
        };
        match &token.token_type {
            Error(_) | UnknownRest => return Err(AmbiguousLexicalState),
            // Once the native lexer has entered data mode for an indented
            // marker, the remaining program can no longer be observed.
            DataMarker(_) if !marker_is_unindented_line_start(source, token.start) => {
                return Err(UnsupportedContext);
            }
            DataBody(_) => return Err(InstrumentFailure),
            HeredocStart => self.open_heredocs += 1,
            HeredocBody(_) | InterpolatedHeredocBody(_) => {
                self.open_heredocs = self.open_heredocs.checked_sub(1).ok_or(InstrumentFailure)?;
            }
            EOF | DataMarker(_) if self.open_heredocs != 0 => return Err(AmbiguousLexicalState),
            EOF if token.start != source.len() || token.end != source.len() => {
                return Err(InstrumentFailure);
            }
            Identifier(name) | Keyword(name) => {
                // The parser drives format-body mode. Qualified CORE words
                // can also hide a quote operator inside an identifier token.
                if matches!(&**name, "format" | "s" | "tr" | "y")
                    || crate::is_quote_op_word_prefix(name.as_bytes())
                    || name.starts_with("CORE::")
                    || name.starts_with("CORE'")
                {
                    return Err(UnsupportedContext);
                }
            }
            Operator(op)
                if &**op == "="
                    && marker_is_unindented_line_start(source, token.start)
                    && source.as_bytes().get(token.end).is_some_and(u8::is_ascii_alphabetic) =>
            {
                // Generic POD openers without a later =cut can surface as
                // assignment tokens. The lexer cannot disambiguate that case.
                return Err(UnsupportedContext);
            }
            // Review new token kinds before permitting them in the v1 policy.
            Division
            | RegexMatch
            | Substitution
            | Transliteration
            | QuoteRegex
            | StringLiteral
            | QuoteSingle
            | QuoteDouble(_)
            | QuoteWords
            | QuoteCommand
            | InterpolatedString(_)
            | FormatBody(_)
            | Version(_)
            | Pod
            | Number(_)
            | Operator(_)
            | LeftParen
            | RightParen
            | LeftBracket
            | RightBracket
            | LeftBrace
            | RightBrace
            | Semicolon
            | Comma
            | Colon
            | Arrow
            | FatComma
            | Whitespace
            | Newline
            | Comment(_)
            | DataMarker(_)
            | EOF => {}
        }
        Ok(())
    }
}

/// Find every stray `=cut` in `source` using the lexer's own amputation
/// decision (#18771).
///
/// A stray `=cut` is a line-initial `=cut` that opened a POD block because no
/// POD was already open; everything the block covered is documentation to the
/// lexer and parser. Because the events come from the lexer itself, `=cut`
/// sequences embedded in heredocs, strings, regexes, or POD opened by `=pod`
/// / `=head1` are excluded by construction — no text heuristic re-derives
/// that opinion.
///
/// Returns `(cut_offset, runs_to_eof)` pairs in source order, where
/// `cut_offset` is the byte offset of the line-start `=` and `runs_to_eof`
/// is `true` when no later `=cut` closed the block.
pub fn find_stray_cut_opens_lexed(s: &str) -> Vec<(usize, bool)> {
    // Cheap prefilter: avoid constructing the lexer when no `=cut` exists.
    if !s.contains("=cut") {
        return Vec::new();
    }

    use crate::{PerlLexer, TokenType};
    let mut lx = PerlLexer::new(s);
    while let Some(tok) = lx.next_token() {
        if tok.token_type == TokenType::EOF {
            break;
        }
    }
    lx.stray_cut_opens().iter().map(|event| (event.cut_offset, event.runs_to_eof)).collect()
}

/// Helper to get the code portion of text (before __DATA__/__END__)
pub fn code_slice(text: &str) -> &str {
    split_code_and_data(text).0
}

/// Split source text into executable code and optional trailing data section.
///
/// The data section starts at a lexed `__DATA__` or `__END__` marker and includes
/// the marker line itself.
pub fn split_code_and_data(text: &str) -> (&str, Option<&str>) {
    if !may_contain_data_section_marker(text) {
        return (text, None);
    }

    if let Some(marker_start) = find_data_marker_byte_lexed(text) {
        (&text[..marker_start], Some(&text[marker_start..]))
    } else {
        (text, None)
    }
}

/// Find the byte offset of a __DATA__ or __END__ marker in the source text.
/// Returns the byte offset of the start of the marker line, or None if not found.
#[deprecated(note = "Use find_data_marker_byte_lexed to avoid false positives in heredocs/POD")]
pub fn find_data_marker_byte(s: &str) -> Option<usize> {
    find_data_marker_byte_lexed(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_marker_observation_requires_an_explicit_terminal() {
        use super::super::projection::ProjectionError;
        for tokens in [vec![], vec![crate::Token::new(crate::TokenType::EOF, "", 0, 0)]] {
            assert!(matches!(
                observe_marker("1;", MarkerScanMode::Strict, tokens.into_iter()),
                Err(ProjectionError::InstrumentFailure)
            ));
        }
    }

    #[test]
    fn test_find_data_marker_lexed() {
        // No marker
        assert_eq!(find_data_marker_byte_lexed("print 'hello';\n"), None);

        // __DATA__ marker
        let src = "print 'hello';\n__DATA__\ndata here";
        assert_eq!(find_data_marker_byte_lexed(src), Some(15));

        // __END__ marker at line start
        let src2 = "code;\n__END__\ndata";
        assert_eq!(find_data_marker_byte_lexed(src2), Some(6));

        // Marker not at line start (should not match)
        let src3 = "print '__DATA__';\n";
        assert_eq!(find_data_marker_byte_lexed(src3), None);
    }

    #[test]
    fn test_may_contain_data_section_marker_prefilter() {
        assert!(!may_contain_data_section_marker("print 'hello';\n"));
        assert!(may_contain_data_section_marker("__DATA__"));
        assert!(may_contain_data_section_marker("prefix __END__ suffix"));
    }

    #[test]
    fn test_find_data_marker_handles_crlf_and_leading_whitespace() {
        let crlf_src = "print 'hello';\r\n__DATA__\r\nvalue";
        assert_eq!(find_data_marker_byte_lexed(crlf_src), Some(16));

        let indented_marker = "print 'hello';\n  __DATA__\nvalue";
        assert_eq!(find_data_marker_byte_lexed(indented_marker), None);
    }

    #[test]
    fn test_split_code_and_data_handles_crlf_line_endings() {
        let src = "print 'ok';\r\n__DATA__\r\nvalue";
        assert_eq!(split_code_and_data(src), ("print 'ok';\r\n", Some("__DATA__\r\nvalue")));
    }

    #[test]
    fn test_find_data_marker_ignores_marker_inside_regex_literal() {
        let regex = "my $re = qr/__DATA__/;\nprint 'ok';\n";
        assert_eq!(find_data_marker_byte_lexed(regex), None);
    }

    #[test]
    fn test_find_data_marker_with_cr_only_line_endings() {
        let src = "print 'hello';\r__DATA__\rpayload";
        assert_eq!(find_data_marker_byte_lexed(src), Some(15));
        assert_eq!(split_code_and_data(src), ("print 'hello';\r", Some("__DATA__\rpayload")));
    }

    #[test]
    fn test_code_slice() {
        // No marker - returns full text
        assert_eq!(code_slice("print 'hello';\n"), "print 'hello';\n");

        // With __DATA__ marker
        let src = "print 'hello';\n__DATA__\ndata here";
        assert_eq!(code_slice(src), "print 'hello';\n");

        // With __END__ marker
        let src2 = "code;\n__END__\ndata";
        assert_eq!(code_slice(src2), "code;\n");
    }

    #[test]
    fn test_split_code_and_data_prefers_first_marker() {
        let src = "print 'a';\n__DATA__\none\n__END__\ntwo";
        assert_eq!(split_code_and_data(src), ("print 'a';\n", Some("__DATA__\none\n__END__\ntwo")));
    }

    #[test]
    fn test_find_data_marker_ignores_markers_inside_heredoc_and_pod() {
        let heredoc = "my $x = <<'TXT';\n__DATA__\nTXT\nprint $x;\n";
        assert_eq!(find_data_marker_byte_lexed(heredoc), None);

        let pod = "=pod\n__END__\n=cut\nprint 'ok';\n";
        assert_eq!(find_data_marker_byte_lexed(pod), None);
    }

    #[test]
    fn stray_cut_to_eof_is_recorded_with_runs_to_eof() {
        let src = "use strict;\n=cut\ntrailing code is POD\n";
        assert_eq!(find_stray_cut_opens_lexed(src), vec![(12, true)]);
    }

    #[test]
    fn stray_cut_bounded_by_later_cut_records_runs_to_eof_false() {
        let src = "use strict;\n=cut\nhidden\n=cut\nmy $x = 1;\n";
        assert_eq!(find_stray_cut_opens_lexed(src), vec![(12, false)]);
    }

    #[test]
    fn pod_opened_block_cut_is_not_recorded() {
        let src = "use strict;\n=pod\nDocs\n=cut\nsub after { 1 }\n";
        assert_eq!(find_stray_cut_opens_lexed(src), Vec::new());
    }

    #[test]
    fn cut_inside_heredoc_is_not_recorded() {
        let src = "my $text = <<'END';\n=cut\nEND\nprint $text;\n";
        assert_eq!(find_stray_cut_opens_lexed(src), Vec::new());
    }

    #[test]
    fn cut_inside_string_is_not_recorded() {
        let src = "my $s = \"first\n=cut\nlast\";\n";
        assert_eq!(find_stray_cut_opens_lexed(src), Vec::new());
    }

    #[test]
    fn cutlery_is_not_recorded() {
        let src = "use strict;\n=cutlery\nnot a cut directive\n";
        assert_eq!(find_stray_cut_opens_lexed(src), Vec::new());
    }

    #[test]
    fn assignment_continuation_cut_is_not_recorded() {
        let src = "my $x = 1\n=cut\n";
        assert_eq!(find_stray_cut_opens_lexed(src), Vec::new());
    }

    #[test]
    fn no_cut_means_no_prefilter_scan() {
        assert_eq!(find_stray_cut_opens_lexed("print 'hello';\n"), Vec::new());
    }

    #[test]
    fn test_split_code_and_data() {
        let no_marker = "print 'hello';\n";
        assert_eq!(split_code_and_data(no_marker), (no_marker, None));

        let with_data = "print 'hello';\n__DATA__\nvalue";
        assert_eq!(split_code_and_data(with_data), ("print 'hello';\n", Some("__DATA__\nvalue")));

        let with_end = "code;\n__END__\nvalue";
        assert_eq!(split_code_and_data(with_end), ("code;\n", Some("__END__\nvalue")));
    }

    #[test]
    fn test_find_data_marker_ignores_pod_and_heredoc_content() {
        let pod = "=head1 NAME\n__DATA__\n=cut\nprint 'done';\n";
        assert_eq!(find_data_marker_byte_lexed(pod), None);

        let heredoc = "my $text = <<\"TXT\";\n__END__\nTXT\nprint $text;\n";
        assert_eq!(find_data_marker_byte_lexed(heredoc), None);
    }

    #[test]
    fn test_split_code_and_data_prefers_first_lexed_marker() {
        let src = "print 'prelude';\n__DATA__\nchunk\n__END__\nignored";
        assert_eq!(
            split_code_and_data(src),
            ("print 'prelude';\n", Some("__DATA__\nchunk\n__END__\nignored"))
        );
    }

    #[test]
    fn test_find_data_marker_uses_byte_offsets_with_unicode_prefix() {
        let src = "say '\u{1F600}';\n__DATA__\npayload";
        assert_eq!(find_data_marker_byte_lexed(src), Some(12));
        assert_eq!(split_code_and_data(src), ("say '\u{1F600}';\n", Some("__DATA__\npayload")));
    }

    #[test]
    // Allow deprecated call to verify compatibility wrapper behavior.
    #[allow(deprecated)]
    fn test_find_data_marker_deprecated_matches_lexed_helper() {
        let src = "say 1;\n__END__\ntrailer";
        assert_eq!(find_data_marker_byte(src), find_data_marker_byte_lexed(src));
    }
}
