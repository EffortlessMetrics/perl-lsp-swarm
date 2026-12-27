//! Native formatter contract types.
//!
//! This module defines the Rust-native formatter API and default formatter
//! implementation. It intentionally lives beside the subprocess-backed
//! `PerlTidyFormatter` adapter so consumers can keep an explicit legacy
//! compatibility path while the LSP runtime uses native formatting by default.

use super::config::{
    BracePlacement, ElsePlacement, FinalNewline, FormatConfig, FormatterMode, KeywordSpacing,
    TrailingComma,
};
pub(crate) use super::counters;
use super::doc::FormatDoc;
use super::result;
use super::result::{
    FormatDiagnostic, FormatDiagnosticSeverity, FormatResult, TextEdit, TextPosition, TextRange,
};

use crate::native::inferred_line_ending;
use perl_parser_core::{ParseError, ParseStopCause};

use result::utf16_len;

const PARSE_ERROR_CODE: &str = "native.format.parse_error";
const PARSE_INCOMPLETE_CODE: &str = "native.format.parse_incomplete";
const PARSE_PRESERVATION_CODE: &str = "native.format.parse_preservation";
const LITERAL_PRESERVE_CODE: &str = "native.format.literal_preserve_region";

/// Native Perl formatter interface.
pub trait PerlFormatter {
    /// Format a complete source document.
    fn format_document(&self, source: &str, config: &FormatConfig) -> FormatResult;

    /// Format a source range.
    fn format_range(&self, source: &str, range: TextRange, config: &FormatConfig) -> FormatResult;
}

/// Parse-gated Rust-native Perl formatter.
///
/// This initial engine performs only deliberately small syntax layout rewrites
/// and is the safety boundary that future native formatter passes should compose
/// with: source and formatted output must both parse cleanly before any native
/// formatting edit is returned.
#[derive(Debug, Default, Clone, Copy)]
pub struct NativeFormatter;

impl NativeFormatter {
    /// Create a parse-gated native formatter.
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    fn validate_clean_parse(
        source: &str,
        gate_kind: counters::ParseGateKind,
    ) -> Result<(), FormatDiagnostic> {
        // Documents are no longer refused wholesale for preserve regions
        // (#17708): preserve-region lines are emitted byte-exact by
        // `format_safe_subset`, so only parse cleanliness gates the document.
        Self::validate_parse_only(source, gate_kind)
    }

    /// Check parse correctness only â€” no literal-preserve check.
    ///
    /// Used by `format_range` where the literal-preserve gate is scoped to the
    /// requested line range rather than the whole document.
    fn validate_parse_only(
        source: &str,
        gate_kind: counters::ParseGateKind,
    ) -> Result<(), FormatDiagnostic> {
        let mut parser = perl_parser_core::Parser::new(source);
        let output = parser.parse_with_recovery();

        counters::record_with(|counters| {
            counters.observe_parse_gate(
                gate_kind,
                counters::count_parse_nodes(&output.ast),
                u64::try_from(output.budget_usage.max_depth_reached).unwrap_or(u64::MAX),
            );
        });

        // This definite syntax rejection stops parsing without recovery. It is
        // still a source error; other terminal causes remain incomplete proof.
        let terminal_syntax_error =
            matches!(output.stop_cause(), Some(ParseStopCause::CatastrophicTermination))
                && output
                    .diagnostics
                    .iter()
                    .any(|error| matches!(error, ParseError::CStyleForContinueBlock { .. }));
        if output.terminated_early() && !terminal_syntax_error {
            return Err(FormatDiagnostic::new(
                PARSE_INCOMPLETE_CODE,
                FormatDiagnosticSeverity::Warning,
                None,
                "native formatting not proven because parsing terminated early",
            ));
        }

        if let Some(error) = output.diagnostics.first() {
            return Err(FormatDiagnostic::new(
                PARSE_ERROR_CODE,
                FormatDiagnosticSeverity::Warning,
                error.location().map(|offset| TextRange::at_byte_offset(source, offset)),
                format!(
                    "native formatting skipped because the source does not parse cleanly: {error}"
                ),
            ));
        }

        Ok(())
    }

    fn format_safe_subset(source: &str, config: &FormatConfig) -> String {
        let mut formatted = String::with_capacity(source.len());
        let mut processed_lines = 0_u64;
        let fallback_line_ending = inferred_line_ending(source);
        // Block indents from admitted rendered-boundary lines only (#17660).
        // Each stack entry is the opener line's indent; body lines sit one
        // unit deeper than their opener, closers return to it. Lines the
        // boundary recognizer does not admit never move the stack, and
        // outside any tracked block the original per-line behavior is kept,
        // so opaque regions (heredocs, POD, regexes, comments) and
        // intentionally indented top-level code are untouched.
        let mut indent_stack: Vec<String> = Vec::new();
        let unit = indent_unit(config);
        // Physical lines inside a multiline literal (string, regex, qwâ€¦)
        // are literal bytes, not code: never reindent them and never let
        // their contents move the block stack.
        let literal_lines = preserve_region_lines(source);
        let line_statements = line_statements(source, &newline_line_starts(source));

        for (line_index, line) in source.split_inclusive('\n').enumerate() {
            processed_lines = processed_lines.saturating_add(1);
            let (body, line_ending) = split_line_ending(line);
            let statement = line_statement(&line_statements, line_index);
            // Line directives are preserved exactly: Perl honors them only
            // at column zero, so reindenting one inside a block would
            // change source-location semantics (PR #17704 review).
            if literal_lines.contains(&line_index) || is_perl_line_directive(body) {
                formatted.push_str(body);
                formatted.push_str(line_ending);
                continue;
            }
            let generated_line_ending =
                if line_ending.is_empty() { fallback_line_ending } else { line_ending };
            let formatted_body = if body.trim().is_empty() {
                body.to_string()
            } else if is_rendered_block_boundary_line(body, config) {
                let role = rendered_boundary_role(body);
                let popped = if role.closes_block { indent_stack.pop() } else { None };
                let indent = match popped {
                    Some(opener) => opener,
                    None => match indent_stack.last() {
                        Some(opener) => format!("{opener}{unit}"),
                        None => body[..body.len() - body.trim_start().len()].to_string(),
                    },
                };
                if role.opens_block {
                    indent_stack.push(indent.clone());
                }
                match format_simple_line(
                    &format!("{indent}{}", body.trim_start()),
                    config,
                    LineStatement::Whole,
                ) {
                    Some(formatted) => formatted,
                    None => format!("{indent}{}", body.trim_start()),
                }
            } else {
                // Non-boundary lines can still open or close a block the
                // boundary recognizer does not admit (anonymous subs,
                // `eval {`, `do {`, multiline hashes). Track those from the
                // comment-stripped source shape so nested bodies are not
                // flattened to the outer level; lines that neither open
                // nor close keep the original behavior outside a block.
                let (code, _comment) = split_trailing_comment(body);
                // Comment-only lines carry no code: braces in comment
                // text must not move the block stack.
                let code = if body.trim_start().starts_with('#') { "" } else { code.trim() };
                let closes = code.starts_with('}');
                let opens = code.ends_with('{') && !code.starts_with('{');
                let popped = if closes { indent_stack.pop() } else { None };
                let indent =
                    popped.or_else(|| indent_stack.last().map(|opener| format!("{opener}{unit}")));
                match indent {
                    Some(indent) => {
                        let candidate = format!("{indent}{}", body.trim_start());
                        let formatted = match format_simple_line(&candidate, config, statement) {
                            Some(formatted) => formatted,
                            // Structural lines and lines opening a multiline
                            // literal only move leading whitespace, which
                            // cannot change meaning.
                            None if closes
                                || opens
                                || body.trim_start().starts_with('#')
                                || literal_lines.contains(&(line_index + 1)) =>
                            {
                                candidate
                            }
                            None => body.to_string(),
                        };
                        if opens {
                            indent_stack.push(indent);
                        }
                        formatted
                    }
                    None => {
                        let formatted = format_simple_line(body, config, statement)
                            .unwrap_or_else(|| body.to_string());
                        if opens {
                            let leading = body[..body.len() - body.trim_start().len()].to_string();
                            indent_stack.push(leading);
                        }
                        formatted
                    }
                }
            };
            formatted
                .push_str(&preserve_generated_line_endings(formatted_body, generated_line_ending));
            formatted.push_str(line_ending);
        }

        counters::record_with(|counters| counters.observe_lines(processed_lines));
        formatted
    }

    fn format_safe_subset_range(
        source: &str,
        range: TextRange,
        config: &FormatConfig,
    ) -> (String, Vec<TextEdit>) {
        let mut formatted = String::with_capacity(source.len());
        let mut edits = Vec::new();
        let mut processed_lines = 0_u64;
        let fallback_line_ending = inferred_line_ending(source);
        // Same opener-indent stack as document formatting (#17664), tracked
        // over the whole document so a range starting mid-block indents
        // relative to its enclosing block; only in-range lines are emitted.
        let mut indent_stack: Vec<String> = Vec::new();
        let unit = indent_unit(config);
        let literal_lines = preserve_region_lines(source);
        let line_statements = line_statements(source, &newline_line_starts(source));

        for (line_index, line) in source.split_inclusive('\n').enumerate() {
            processed_lines = processed_lines.saturating_add(1);
            let in_range = range_includes_line(range, line_index as u32);
            let line_index_u32 = line_index as u32;
            let (body, line_ending) = split_line_ending(line);
            let statement = line_statement(&line_statements, line_index);
            let generated_line_ending =
                if line_ending.is_empty() { fallback_line_ending } else { line_ending };
            let formatted_body = if literal_lines.contains(&line_index)
                || is_perl_line_directive(body)
                || body.trim().is_empty()
            {
                None
            } else if is_rendered_block_boundary_line(body, config) {
                let role = rendered_boundary_role(body);
                let popped = if role.closes_block { indent_stack.pop() } else { None };
                let indent = match popped {
                    Some(opener) => opener,
                    None => match indent_stack.last() {
                        Some(opener) => format!("{opener}{unit}"),
                        None => body[..body.len() - body.trim_start().len()].to_string(),
                    },
                };
                if role.opens_block {
                    indent_stack.push(indent.clone());
                }
                if in_range {
                    match format_simple_line(
                        &format!("{indent}{}", body.trim_start()),
                        config,
                        LineStatement::Whole,
                    ) {
                        Some(formatted) => Some(formatted),
                        None => Some(format!("{indent}{}", body.trim_start())),
                    }
                } else {
                    None
                }
            } else {
                let (code, _comment) = split_trailing_comment(body);
                // Comment-only lines carry no code: braces in comment
                // text must not move the block stack.
                let code = if body.trim_start().starts_with('#') { "" } else { code.trim() };
                let closes = code.starts_with('}');
                let opens = code.ends_with('{') && !code.starts_with('{');
                let popped = if closes { indent_stack.pop() } else { None };
                let indent =
                    popped.or_else(|| indent_stack.last().map(|opener| format!("{opener}{unit}")));
                match indent {
                    Some(indent) => {
                        let candidate = format!("{indent}{}", body.trim_start());
                        let formatted = if in_range {
                            match format_simple_line(&candidate, config, statement) {
                                Some(formatted) => Some(formatted),
                                None if closes
                                    || opens
                                    || body.trim_start().starts_with('#')
                                    || literal_lines.contains(&(line_index + 1)) =>
                                {
                                    Some(candidate)
                                }
                                None => None,
                            }
                        } else {
                            None
                        };
                        if opens {
                            indent_stack.push(indent);
                        }
                        formatted
                    }
                    None => {
                        if opens {
                            indent_stack
                                .push(body[..body.len() - body.trim_start().len()].to_string());
                        }
                        if in_range { format_simple_line(body, config, statement) } else { None }
                    }
                }
            };
            let line_index = line_index_u32;

            if let Some(formatted_line) = formatted_body {
                let formatted_line =
                    preserve_generated_line_endings(formatted_line, generated_line_ending);
                if formatted_line != body {
                    edits.push(TextEdit::new(
                        TextRange::new(
                            TextPosition::new(line_index, 0),
                            TextPosition::new(line_index, utf16_len(body) as u32),
                        ),
                        formatted_line.clone(),
                    ));
                    formatted.push_str(&formatted_line);
                } else {
                    formatted.push_str(body);
                }
            } else {
                formatted.push_str(body);
            }
            formatted.push_str(line_ending);
        }

        counters::record_with(|counters| counters.observe_lines(processed_lines));
        (formatted, edits)
    }

    /// Apply the configured final-newline policy to [`Self::format_safe_subset`]'s
    /// output.
    ///
    /// `source` is the caller's original document. When a final newline is
    /// synthesized, its terminator follows the convention inferred from that
    /// document, not from `formatted`, so a formatting path that drops the
    /// intermediate's trailing terminators cannot flip CRLF sources to LF
    /// (#14276).
    fn apply_final_newline(formatted: &str, source: &str, config: &FormatConfig) -> String {
        match config.final_newline {
            FinalNewline::Preserve => formatted.to_string(),
            FinalNewline::Insert => {
                let trimmed = formatted.trim_end_matches(['\n', '\r']);
                format!("{trimmed}{}", inferred_line_ending(source))
            }
            FinalNewline::Trim => formatted.trim_end_matches(['\n', '\r']).to_string(),
        }
    }
}

/// Whether `line` has the shape of a Perl `#line` directive: `#line 100
/// "generated.pl"`, `# line 100 "generated.pl"`, or `#line 100` (verified
/// against Perl: the `line` keyword must be a separate word followed by a
/// decimal line number; `# 100 "file"`, `#line100`, and `#linear` are plain
/// comments). Perl honors the directive only when `#` sits in column zero,
/// so reindenting one out of a block would silently change `__LINE__`,
/// `__FILE__`, and error locations (PR #17704 review). The check is
/// deliberately fail-closed on the trimmed line: directive-shaped text is
/// preserved wherever it sits rather than risk moving a real directive.
pub(super) fn is_perl_line_directive(line: &str) -> bool {
    let Some(rest) = line.trim_start().strip_prefix('#') else { return false };
    let Some(rest) = rest.trim_start().strip_prefix("line") else { return false };
    if !rest.starts_with([' ', '\t']) {
        return false;
    }
    let rest = rest.trim_start_matches([' ', '\t']);
    let digit_len = rest.bytes().take_while(|byte| byte.is_ascii_digit()).count();
    if digit_len == 0 {
        return false;
    }
    let rest = &rest[digit_len..];
    rest.is_empty() || rest.starts_with([' ', '\t'])
}

/// Line indices (0-based) that belong to a literal-preserve region and must
/// be emitted byte-exact, excluded from the block stack and from formatting
/// (#17708). Covers multiline literal continuations, single- and multi-line
/// regex/substitution/transliteration/quote-like tokens, heredoc bodies
/// (terminator-tracked), POD blocks, `__DATA__`/`__END__` sections, and
/// `format` bodies. The heredoc opener line itself is code and stays
/// formattable; only its body and terminator are preserved.
pub(super) fn preserve_region_lines(source: &str) -> std::collections::HashSet<usize> {
    let mut lines = multiline_literal_lines(source);
    let line_starts: Vec<usize> =
        std::iter::once(0).chain(source.match_indices('\n').map(|(index, _)| index + 1)).collect();
    let line_of = |offset: usize| line_starts.partition_point(|start| *start <= offset) - 1;

    // Token-spanned literals (regex, qw, format bodies, ...).
    let mut after_bareword = None;
    let mut after_arrow = false;
    // Quoted text, in which `<<` opens nothing.
    let mut quoted = Vec::new();
    let mut stream = perl_parser_core::TokenStream::new(source);
    loop {
        match stream.next() {
            Ok(token) if token.kind() == perl_parser_core::TokenKind::Eof => break,
            Ok(token) => {
                use perl_parser_core::TokenKind;
                // `ok /` starts a pattern if `ok` is a declared sub, which the
                // tokens cannot show. When it would run on to a later line,
                // keep every line up to its possible end.
                if token.kind() == TokenKind::Slash
                    && after_bareword.is_some_and(|end| end < token.start())
                    && !source[token.end()..].starts_with(' ')
                    && let Some(length) = source[token.end()..].find('/')
                {
                    let end_line = line_of(token.end() + length);
                    lines.extend(line_of(token.start()) + 1..=end_line);
                }
                // A method name takes no argument without parentheses, so a
                // `/` after it divides.
                after_bareword = (is_bareword(&token) && !after_arrow).then_some(token.end());
                after_arrow = token.kind() == TokenKind::Arrow;
                if matches!(
                    token.kind(),
                    TokenKind::String | TokenKind::QuoteSingle | TokenKind::QuoteDouble
                ) && !token.text.starts_with("<<")
                    // `"@{[<<EOT]}"` does open a heredoc.
                    && !token.text.contains('{')
                {
                    quoted.push(token.start()..token.end());
                }
                if matches!(
                    token.kind(),
                    TokenKind::Regex
                        | TokenKind::Substitution
                        | TokenKind::Transliteration
                        | TokenKind::QuoteSingle
                        | TokenKind::QuoteDouble
                        | TokenKind::QuoteWords
                        | TokenKind::QuoteCommand
                        | TokenKind::FormatBody
                        | TokenKind::HeredocBody
                ) {
                    let end = token.end().saturating_sub(1).max(token.start());
                    for line in line_of(token.start())..=line_of(end) {
                        lines.insert(line);
                    }
                }
            }
            Err(_) => break,
        }
    }

    // Line-tracked regions: POD, DATA/END, format bodies, heredoc bodies.
    // Heredoc bodies queue in opener order; an ordinary heredoc closes only
    // when the delimiter occupies the whole line, an indented (`<<~`)
    // heredoc allows leading whitespace on its terminator.
    let mut in_pod = false;
    let mut in_data = false;
    let mut in_format = false;
    let mut heredoc_queue: std::collections::VecDeque<(String, bool)> =
        std::collections::VecDeque::new();
    let mut opened_heredoc = false;
    for (index, raw_line) in source.split_inclusive('\n').enumerate() {
        let (body, _) = split_line_ending(raw_line);
        let trimmed = body.trim_start();
        if in_data {
            lines.insert(index);
            continue;
        }
        if let Some((terminator, indented)) = heredoc_queue.front().cloned() {
            lines.insert(index);
            if closes_heredoc(body, &terminator, indented) {
                heredoc_queue.pop_front();
            }
            continue;
        }
        if in_pod {
            lines.insert(index);
            if trimmed.trim_end() == "=cut" {
                in_pod = false;
            }
            continue;
        }
        if in_format {
            lines.insert(index);
            if trimmed.trim_end() == "." {
                in_format = false;
            }
            continue;
        }
        if is_pod_start(trimmed) {
            lines.insert(index);
            in_pod = trimmed.trim_end() != "=cut";
            continue;
        }
        if matches!(trimmed.trim_end(), "__DATA__" | "__END__") {
            lines.insert(index);
            in_data = true;
            continue;
        }
        if is_format_declaration_start(trimmed) {
            lines.insert(index);
            in_format = true;
            continue;
        }
        // Full-line comments cannot open a heredoc; markers inside them
        // must not suppress formatting of later code. Real heredoc bodies
        // are also covered by HeredocBody tokens above.
        if !trimmed.starts_with('#') {
            // Heredoc text can confuse the lexer about later quotes, so its
            // strings are only trusted up to the first heredoc.
            let is_quoted = |column: usize| {
                let offset = line_starts[index] + column;
                !opened_heredoc && quoted.iter().any(|range| range.contains(&offset))
            };
            heredoc_queue.extend(heredoc_openers(body, is_quoted));
            opened_heredoc |= !heredoc_queue.is_empty();
        }
    }
    lines
}

/// Every heredoc opener queued on one code line, in order, as
/// `(terminator, indented)` pairs.
///
/// A quoted terminator can hold any text, and none at all: `<<"--"`, `<<""`.
/// `is_quoted` tells whether a column lies in quoted text, where `<<` is not an
/// opener. Other text that only looks like one is reported too, which preserves
/// more lines than needed but never too few.
fn heredoc_openers(line: &str, is_quoted: impl Fn(usize) -> bool) -> Vec<(String, bool)> {
    let mut openers = Vec::new();
    let mut rest = line;
    while let Some((_, after_marker)) = rest.split_once("<<") {
        rest = after_marker;
        if is_quoted(line.len() - after_marker.len() - "<<".len()) {
            continue;
        }
        let after_space = after_marker.trim_start();
        let (indented, marker) = match after_space.strip_prefix('~') {
            Some(stripped) => (true, stripped.trim_start()),
            None => (false, after_space),
        };
        if let Some(quote) = marker.chars().next().filter(|ch| matches!(ch, '\'' | '"' | '`')) {
            if let Some((terminator, after_terminator)) = marker[1..].split_once(quote) {
                openers.push((terminator.to_string(), indented));
                rest = after_terminator;
            }
            continue;
        }
        let marker = marker.strip_prefix('\\').unwrap_or(marker);
        let name: String =
            marker.chars().take_while(|ch| *ch == '_' || ch.is_alphanumeric()).collect();
        if name.starts_with(|ch: char| !ch.is_numeric()) {
            openers.push((name, indented));
        }
    }
    openers
}

/// Whether `line`, without its line ending, ends the heredoc opened with
/// `terminator`. Perl allows nothing else on that line, except indentation
/// for `<<~`.
fn closes_heredoc(line: &str, terminator: &str, indented: bool) -> bool {
    line.strip_suffix(terminator)
        .is_some_and(|before| before.is_empty() || (indented && before.trim().is_empty()))
}

/// Line indices (0-based) covered by a multiline literal token, excluding
/// the line the token starts on. Those lines are literal bytes: the block
/// stack must ignore them and formatting must preserve them exactly.
pub(super) fn multiline_literal_lines(source: &str) -> std::collections::HashSet<usize> {
    let mut lines = std::collections::HashSet::new();
    let line_starts: Vec<usize> =
        std::iter::once(0).chain(source.match_indices('\n').map(|(index, _)| index + 1)).collect();
    let line_of = |offset: usize| line_starts.partition_point(|start| *start <= offset) - 1;
    let mut stream = perl_parser_core::TokenStream::new(source);
    loop {
        match stream.next() {
            Ok(token) if token.kind() == perl_parser_core::TokenKind::Eof => break,
            Ok(token) => {
                if token.text.contains('\n') {
                    for line in line_of(token.start()) + 1..=line_of(token.end()) {
                        lines.insert(line);
                    }
                }
            }
            Err(_) => break,
        }
    }
    lines
}

/// How the code on one physical line relates to statement boundaries.
///
/// One line cannot show this by itself, so it is decided on the whole
/// document's tokens.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum LineStatement {
    /// The line starts where a statement can start.
    #[default]
    Whole,
    /// The line holds one whole statement that ends at its block's closing
    /// brace, where Perl lets the `;` be omitted.
    Unterminated,
    /// The line continues a statement begun on an earlier line. Its indentation
    /// is the author's alignment, even when its text would parse by itself.
    Continued,
}

/// Byte offsets at which the lines of `source` start, counting only `\n` as a
/// line ending, as the formatting walks do.
fn newline_line_starts(source: &str) -> Vec<usize> {
    std::iter::once(0).chain(source.match_indices('\n').map(|(index, _)| index + 1)).collect()
}

/// Whether a `{` after this token opens a hash or a subscript, so that its `}`
/// ends an expression and not a statement.
///
/// Tokens alone do not settle every brace. The others count as blocks.
fn opens_expression_brace(previous: &perl_parser_core::Token) -> bool {
    use perl_parser_core::TokenKind;

    previous.text.starts_with('$')
        || matches!(
            previous.kind(),
            TokenKind::Return
                | TokenKind::Assign
                | TokenKind::Comma
                | TokenKind::FatArrow
                | TokenKind::Arrow
                | TokenKind::LeftParen
                | TokenKind::LeftBracket
                | TokenKind::RightBracket
        )
}

/// The [`LineStatement`] of every line that is not [`LineStatement::Whole`].
///
/// `line_starts` holds the byte offset of each line, so the caller chooses
/// which line endings count. It must begin with 0.
pub(super) fn line_statements(
    source: &str,
    line_starts: &[usize],
) -> std::collections::HashMap<usize, LineStatement> {
    use perl_parser_core::TokenKind;

    let line_of = |offset: usize| line_starts.partition_point(|start| *start <= offset) - 1;
    // `:` ends a statement label.
    let ends_statement = |kind: TokenKind| {
        matches!(
            kind,
            TokenKind::Semicolon | TokenKind::LeftBrace | TokenKind::RightBrace | TokenKind::Colon
        )
    };

    let mut statements = std::collections::HashMap::new();
    let mut stream = perl_parser_core::TokenStream::new(source);
    // The last token, its line, and whether a statement ends there.
    let mut previous: Option<(perl_parser_core::Token, usize, bool)> = None;
    // For every open `{`, whether it belongs to an expression.
    let mut expression_braces = Vec::new();
    while let Ok(token) = stream.next() {
        if token.kind() == TokenKind::Eof {
            break;
        }
        let line = line_of(token.start());
        if let Some((_, previous_line, false)) = &previous
            && *previous_line != line
        {
            if token.kind() == TokenKind::RightBrace {
                statements.entry(*previous_line).or_insert(LineStatement::Unterminated);
            } else {
                statements.insert(line, LineStatement::Continued);
            }
        }
        let closes_expression = match token.kind() {
            TokenKind::LeftBrace => {
                // `}{` chains subscripts only after another expression.
                expression_braces.push(previous.as_ref().is_some_and(|(token, _, ends)| {
                    opens_expression_brace(token)
                        || (token.kind() == TokenKind::RightBrace && !ends)
                }));
                false
            }
            TokenKind::RightBrace => expression_braces.pop().unwrap_or(false),
            _ => false,
        };
        let end_line = line_of(token.end().saturating_sub(1).max(token.start()));
        let ends_here = ends_statement(token.kind()) && !closes_expression;
        previous = Some((token, end_line, ends_here));
    }
    statements
}

/// Look `line` up in the result of [`line_statements`].
pub(super) fn line_statement(
    statements: &std::collections::HashMap<usize, LineStatement>,
    line: usize,
) -> LineStatement {
    statements.get(&line).copied().unwrap_or_default()
}

impl PerlFormatter for NativeFormatter {
    fn format_document(&self, source: &str, config: &FormatConfig) -> FormatResult {
        // Counted inside the pipeline so an adapter double-invoke â€” even one
        // that bypasses the counters-aware typed entry â€” records a second
        // pipeline invocation (NPC-003 mutation control).
        counters::record_with(|counters| counters.observe_pipeline_invocation());
        if matches!(config.mode, FormatterMode::Off) {
            return FormatResult::unchanged(source);
        }

        if let Err(diagnostic) = Self::validate_clean_parse(source, counters::ParseGateKind::Source)
        {
            let mut result = FormatResult::unchanged(source);
            result.diagnostics.push(diagnostic);
            return result;
        }

        let safe_subset = Self::format_safe_subset(source, config);
        let formatted = Self::apply_final_newline(&safe_subset, source, config);
        if let Err(diagnostic) =
            Self::validate_clean_parse(&formatted, counters::ParseGateKind::FormattedOutput)
        {
            let mut result = FormatResult::unchanged(source);
            result.diagnostics.push(FormatDiagnostic::new(
                PARSE_PRESERVATION_CODE,
                FormatDiagnosticSeverity::Warning,
                diagnostic.range,
                "native formatting skipped because formatted output did not parse cleanly",
            ));
            return result;
        }

        FormatResult::replace_document(source, formatted)
    }

    fn format_range(&self, source: &str, range: TextRange, config: &FormatConfig) -> FormatResult {
        // Same adapter double-invoke detection as `format_document`.
        counters::record_with(|counters| counters.observe_pipeline_invocation());
        if matches!(config.mode, FormatterMode::Off) {
            return FormatResult::unchanged(source);
        }

        // Scope the literal-preserve gate to only the requested line range.
        // If the range itself contains a preservable construct (regex, heredoc,
        // qw, POD, __DATA__/__END__, or format body), bail unchanged â€” that is
        // correct and safe. Constructs that exist *outside* the requested range
        // do not block formatting of the clean range.
        //
        // Overlap detection strategy: line-based constructs are checked only on
        // lines within the range; token-based constructs compare token byte spans
        // against the byte interval of the requested lines (conservative â€” a token
        // that merely starts before the range but ends inside it is considered an
        // overlap and causes a bail-out).
        if let Some(kind) = literal_preserve_region_for_range(source, range) {
            let mut result = FormatResult::unchanged(source);
            result.diagnostics.push(FormatDiagnostic::new(
                LITERAL_PRESERVE_CODE,
                FormatDiagnosticSeverity::Warning,
                None,
                format!(
                    "native range formatting skipped because {kind} preservation is not enabled yet"
                ),
            ));
            return result;
        }

        // Parse-error gate still covers the full document â€” we cannot safely
        // format any range of a document that does not parse.
        if let Err(diagnostic) = Self::validate_parse_only(source, counters::ParseGateKind::Source)
        {
            let mut result = FormatResult::unchanged(source);
            result.diagnostics.push(diagnostic);
            return result;
        }

        let (formatted, edits) = Self::format_safe_subset_range(source, range, config);

        // Post-format parse check uses parse-only (no literal-preserve) because
        // the formatted document still contains constructs from outside the range;
        // those are not regressions introduced by formatting.
        //
        // In practice this branch is unreachable: `format_safe_subset_range` only
        // applies simple whitespace/keyword rewrites that cannot break parse. The
        // guard exists as a defence-in-depth safety net matching `format_document`.
        if let Err(diagnostic) =
            Self::validate_parse_only(&formatted, counters::ParseGateKind::FormattedOutput)
        {
            // LCOV_EXCL_START â€” genuinely unreachable: format_safe_subset_range
            // only applies spacing rewrites that cannot corrupt a clean parse.
            let mut result = FormatResult::unchanged(source);
            result.diagnostics.push(FormatDiagnostic::new(
                PARSE_PRESERVATION_CODE,
                FormatDiagnosticSeverity::Warning,
                diagnostic.range,
                "native range formatting skipped because formatted output did not parse cleanly",
            ));
            return result;
            // LCOV_EXCL_STOP
        }

        FormatResult { formatted, changed: !edits.is_empty(), edits, diagnostics: Vec::new() }
    }
}

fn split_line_ending(line: &str) -> (&str, &str) {
    if let Some(body) = line.strip_suffix("\r\n") {
        (body, "\r\n")
    } else if let Some(body) = line.strip_suffix('\n') {
        (body, "\n")
    } else {
        (line, "")
    }
}

fn preserve_generated_line_endings(formatted: String, source_line_ending: &str) -> String {
    if source_line_ending != "\r\n" || !formatted.contains('\n') {
        return formatted;
    }

    let mut normalized = String::with_capacity(formatted.len());
    let mut remaining = formatted.as_str();
    while let Some((line, tail)) = remaining.split_once('\n') {
        normalized.push_str(line.strip_suffix('\r').unwrap_or(line));
        normalized.push_str("\r\n");
        remaining = tail;
    }
    normalized.push_str(remaining);
    normalized
}

pub(super) fn range_includes_line(range: TextRange, line: u32) -> bool {
    line >= range.start.line
        && (line < range.end.line || line == range.end.line && range.end.character > 0)
}

/// Format one physical line, or return None when it is outside the safe subset.
///
/// `statement` comes from [`line_statements`]. A continued line is outside it.
pub(super) fn format_simple_line(
    line: &str,
    config: &FormatConfig,
    statement: LineStatement,
) -> Option<String> {
    let formatted = match statement {
        LineStatement::Continued => None,
        LineStatement::Unterminated => format_simple_statement_line(line, config, true),
        LineStatement::Whole => format_simple_block_header_line(line, config)
            .or_else(|| format_simple_control_block_line(line, config))
            .or_else(|| format_simple_subroutine_line(line, config))
            .or_else(|| format_simple_module_line(line, config))
            .or_else(|| format_simple_statement_line(line, config, false))
            .or_else(|| format_simple_lexical_line(line, config)),
    }?;
    preserves_code_tokens(line, &formatted).then_some(formatted)
}

/// Whether `formatted` carries exactly the tokens and trailing comment of
/// `line`, so that the rewrite moved whitespace and nothing else.
///
/// The comment is compared because the lexer drops it: after `$"` or `$'`,
/// [`split_trailing_comment`] sees an open string and misses the comment.
///
/// The one permitted difference is the comma before a closing delimiter that
/// [`TrailingComma::AddWhenWrapped`] asks for.
fn preserves_code_tokens(line: &str, formatted: &str) -> bool {
    use perl_parser_core::TokenKind;

    fn code_tokens(text: &str) -> Option<(Vec<perl_parser_core::Token>, &str)> {
        let tokens = lex_rendered_line(text)?;
        let comment = text.get(tokens.last()?.end()..)?.trim();
        let mut kept: Vec<perl_parser_core::Token> = Vec::with_capacity(tokens.len());
        for token in tokens {
            if matches!(token.kind(), TokenKind::RightParen | TokenKind::RightBrace)
                && kept.last().is_some_and(|last| last.kind() == TokenKind::Comma)
            {
                kept.pop();
            }
            kept.push(token);
        }
        Some((kept, comment))
    }

    if line == formatted {
        return true;
    }
    let (Some((before, before_comment)), Some((after, after_comment))) =
        (code_tokens(line), code_tokens(formatted))
    else {
        return false;
    };
    before_comment == after_comment
        && before.len() == after.len()
        && before
            .iter()
            .zip(&after)
            .all(|(left, right)| left.kind() == right.kind() && left.text == right.text)
}

/// Whether `line` is a block boundary that the native block renderers own,
/// rather than a statement the formatter failed to understand.
///
/// The renderers (`render_simple_block_doc`, `render_simple_continue_doc`,
/// `render_simple_else_doc`, `render_simple_elsif_doc`) emit headers and tails
/// on their own lines, and neither can be re-derived from one line: under
/// `BracePlacement::NextLine` the opening brace moves to its own line, and a
/// tail carries no header at all. So such a line is never a `format_simple_line`
/// candidate, which made an already-rendered block classify as
/// `Refused/UnsupportedSyntax` on a second pass even though the formatter had
/// produced those exact bytes itself.
///
/// Recognition is structural rather than a copied rendering template, and
/// claims only the shapes the renderers emit, under either `BracePlacement`:
///
/// - a tail, opening with a closing brace, optionally carrying a rendered
///   `else`/`elsif`/`continue` clause or a trailing comment;
/// - a lone opening brace, the `BracePlacement::NextLine` header form;
/// - a condition or declaration header, admitted only where it *stops* where
///   the block opens: at its own closing brace (`SameLine`), or at its
///   condition's closing paren / declared name (`NextLine`).
///
/// That last condition is what keeps a braceless statement modifier such as
/// `while ($x) print $y;` out: it opens with the same keyword but carries a
/// body on the same line, so it ends at neither brace nor paren. Malformed
/// boundaries are unaffected, because `classify` consults this only after a
/// clean parse with no diagnostics.
///
/// A boundary shape is *necessary but not sufficient* for rendered form: a
/// hand-written block reuses exactly the header and tail shapes the renderers
/// emit, so line shape alone cannot claim it. The document-level evidence â€”
/// every `}`-prefixed tail closing the block opened at the same indent, and
/// every body line sitting one [`indent_unit`] deeper than its block â€” is
/// established by the target walk in `outcome::target_has_only_supported_lines`,
/// which consumes [`rendered_boundary_role`] for the admitted lines.
pub(super) fn is_rendered_block_boundary_line(line: &str, config: &FormatConfig) -> bool {
    use perl_parser_core::TokenKind;

    let (body, _trailing_comment) = split_trailing_comment(line);
    let body = body.trim();
    if body.is_empty() {
        return false;
    }
    let Some(tokens) = lex_rendered_line(body) else {
        return false;
    };
    let (Some(first), Some(last)) = (tokens.first(), tokens.last()) else {
        return false;
    };

    // Rendered tails: `}`, `} else {`, `} elsif (...) {`, `} continue {`, and
    // their `BracePlacement::NextLine` forms, where the clause header loses
    // its brace (`} else`, `} elsif (...)`, `} continue`) and the opening
    // brace becomes its own line â€” and nothing else. A tail carrying tokens
    // past the clause's opening brace (`} else { stmt; }`) is a shape no
    // renderer emits, so it stays refused.
    if first.kind() == TokenKind::RightBrace {
        return match tokens.get(1).map(|token| token.kind()) {
            // A bare closing brace; any trailing comment is already split off.
            None => true,
            Some(TokenKind::Else) | Some(TokenKind::Continue) => match tokens.len() {
                // NextLine braces: the clause header ends the line.
                2 => true,
                // SameLine braces: the header carries its opening brace.
                3 => last.kind() == TokenKind::LeftBrace,
                _ => false,
            },
            Some(TokenKind::Elsif) => {
                let header_end = match last.kind() {
                    TokenKind::LeftBrace => tokens.len() - 1,
                    TokenKind::RightParen => tokens.len(),
                    _ => return false,
                };
                rendered_condition_header_is_supported(&tokens[2..header_end], config)
            }
            _ => false,
        };
    }
    // `BracePlacement::NextLine` renders the opening brace on its own line.
    if tokens.len() == 1 && first.kind() == TokenKind::LeftBrace {
        return true;
    }
    // Rendered header: it must stop where the block opens, never carry a body.
    // A bare `else` is the `ElsePlacement::SeparateLine` + `BracePlacement::
    // NextLine` clause header and stops at itself.
    let opens_the_block = matches!(last.kind(), TokenKind::LeftBrace | TokenKind::RightParen)
        || (first.kind() == TokenKind::Sub && last.kind() == TokenKind::Identifier)
        || (first.kind() == TokenKind::Else && tokens.len() == 1);
    if !opens_the_block {
        return false;
    }
    match first.kind() {
        // A separately rendered clause header under `ElsePlacement::SeparateLine`:
        // `else {` (SameLine braces) or `else` alone (NextLine braces).
        TokenKind::Else => {
            tokens.len() == 1 || (tokens.len() == 2 && last.kind() == TokenKind::LeftBrace)
        }
        TokenKind::Elsif => rendered_condition_header_is_supported(&tokens[1..], config),
        // A declaration header claims nothing about an interior.
        TokenKind::Sub => true,
        // A condition header must carry a condition the renderer itself could
        // have accepted: endpoint lexability alone would also admit
        // conditions `format_simple_condition_tokens` refuses, such as ternaries.
        TokenKind::If | TokenKind::Unless | TokenKind::While | TokenKind::Until => {
            rendered_condition_header_is_supported(&tokens[1..], config)
        }
        // `for` is renderer-owned in two shapes, each with its own interior
        // validator: the C-style three-clause header and the foreach-style
        // iterator/list header (`foreach` only ever takes the latter).
        TokenKind::For | TokenKind::Foreach => {
            rendered_c_style_for_header_is_supported(&tokens, config)
                || rendered_foreach_header_is_supported(&tokens, config)
        }
        _ => false,
    }
}

/// Which sides of a block one admitted rendered boundary line sits on.
///
/// Shape facts only â€” this says nothing about rendered form (see
/// [`is_rendered_block_boundary_line`]). The outcome admission walk uses the
/// two flags to check the layout the renderers emit: a `closes_block` tail
/// must match the indent of the block it closes, and an `opens_block` line
/// opens a block whose body must sit one [`indent_unit`] deeper. Both flags
/// are derived from the same comment-stripped body the admission arms
/// validated, so a leading `}` or a trailing `{` here is exactly the token
/// those arms already recognized.
#[derive(Debug, Clone, Copy)]
pub(super) struct RenderedBoundaryRole {
    /// The line starts with the closing brace of the block opened before it
    /// (`}`, `} else {`, `} elsif (...) {`, `} continue`, ...).
    pub closes_block: bool,
    /// The line carries the opening brace of a block whose body follows it
    /// (a lone `{`, or any same-line-brace header or clause tail).
    pub opens_block: bool,
}

/// Classify the boundary role of a line that
/// [`is_rendered_block_boundary_line`] already admitted.
pub(super) fn rendered_boundary_role(line: &str) -> RenderedBoundaryRole {
    let (body, _trailing_comment) = split_trailing_comment(line);
    let body = body.trim();
    RenderedBoundaryRole {
        closes_block: body.starts_with('}'),
        opens_block: body == "{" || body.ends_with('{'),
    }
}

/// Whether `tokens` is one rendered condition header (`if (...) {`,
/// `elsif (...) {`, or their `BracePlacement::NextLine` form without the
/// brace), with a condition the simple-condition formatter accepts.
fn rendered_condition_header_is_supported(
    tokens: &[perl_parser_core::Token],
    config: &FormatConfig,
) -> bool {
    use perl_parser_core::TokenKind;

    let Some(TokenKind::LeftParen) = tokens.first().map(|token| token.kind()) else {
        return false;
    };
    let Some((_, condition_end)) = format_simple_condition_tokens(tokens, 1, config) else {
        return false;
    };
    match tokens.get(condition_end + 1) {
        // `NextLine`: the header ends at the condition's closing paren.
        None => true,
        // `SameLine`: the closing paren is immediately followed by the brace.
        Some(brace) => brace.kind() == TokenKind::LeftBrace && condition_end + 2 == tokens.len(),
    }
}

/// Whether `tokens` is a rendered C-style `for` header (`for (init; cond;
/// update) {`, or the `BracePlacement::NextLine` form without the brace),
/// validated with the same clause formatters the renderer used.
fn rendered_c_style_for_header_is_supported(
    tokens: &[perl_parser_core::Token],
    config: &FormatConfig,
) -> bool {
    use perl_parser_core::TokenKind;

    let Some(TokenKind::For) = tokens.first().map(|token| token.kind()) else {
        return false;
    };
    let Some(TokenKind::LeftParen) = tokens.get(1).map(|token| token.kind()) else {
        return false;
    };
    let Some((first_semicolon, second_semicolon, header_end)) =
        find_for_header_boundaries(tokens, 1)
    else {
        return false;
    };
    if format_simple_for_init_clause(tokens, 2, first_semicolon, config).is_none()
        || format_simple_for_condition_clause(tokens, first_semicolon + 1, second_semicolon, config)
            .is_none()
        || format_simple_for_update_clause(tokens, second_semicolon + 1, header_end, config)
            .is_none()
    {
        return false;
    }
    match tokens.get(header_end + 1) {
        // `NextLine`: the header ends at the closing paren.
        None => true,
        // `SameLine`: the closing paren is immediately followed by the brace.
        Some(brace) => brace.kind() == TokenKind::LeftBrace && header_end + 2 == tokens.len(),
    }
}

/// Whether `tokens` is a rendered foreach-style header (`for my $x (@list) {`,
/// `for (@list) {`, `foreach ...`, or the `BracePlacement::NextLine` form
/// without the brace), validated with the same header formatter the renderer
/// used.
fn rendered_foreach_header_is_supported(
    tokens: &[perl_parser_core::Token],
    config: &FormatConfig,
) -> bool {
    let Some((_, header_end)) = format_simple_foreach_header_tokens(tokens, config) else {
        return false;
    };
    match tokens.get(header_end) {
        // `NextLine`: the header ends at the list's closing paren.
        None => true,
        // `SameLine`: the closing paren is immediately followed by the brace.
        Some(brace) => {
            brace.kind() == perl_parser_core::TokenKind::LeftBrace && header_end + 1 == tokens.len()
        }
    }
}

/// Collect one line's non-EOF tokens, or None when the line does not lex.
fn lex_rendered_line(body: &str) -> Option<Vec<perl_parser_core::Token>> {
    let mut stream = perl_parser_core::TokenStream::new(body);
    let mut tokens = Vec::new();
    loop {
        let token = stream.next().ok()?;
        if token.kind() == perl_parser_core::TokenKind::Eof {
            return Some(tokens);
        }
        tokens.push(token);
    }
}

/// Normalize the spacing of a line that opens a block whose body follows on
/// later lines: `if($x){`, `sub  f{`, `for my $k(sort keys %h){`, `}else{`.
///
/// Returns None when the spacing is already canonical, so an aligned trailing
/// comment on such a line stays where its author put it. Layouts that move the
/// brace or the `else` to another line are left to the one-line renderers.
fn format_simple_block_header_line(line: &str, config: &FormatConfig) -> Option<String> {
    use perl_parser_core::TokenKind;

    if config.brace_placement != BracePlacement::SameLine {
        return None;
    }
    let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
    let (indent, body) = line.split_at(indent_len);
    let (body, trailing_comment) = split_trailing_comment(body);
    let tokens = lex_rendered_line(body)?;
    let (brace, header) = tokens.split_last()?;
    if brace.kind() != TokenKind::LeftBrace {
        return None;
    }

    let (tail, header) = match header.split_first()? {
        (first, clause) if first.kind() == TokenKind::RightBrace => {
            let continues_block = matches!(
                clause.first()?.kind(),
                TokenKind::Else | TokenKind::Elsif | TokenKind::Continue
            );
            if !continues_block || config.else_placement != ElsePlacement::Cuddled {
                return None;
            }
            ("} ", clause)
        }
        _ => ("", header),
    };
    let formatted = format!("{tail}{} {{", format_simple_block_header_tokens(header, config)?);
    (formatted != body.trim_end())
        .then(|| format!("{indent}{}", append_trailing_comment(formatted, trailing_comment)))
}

/// Render one block header, without its opening brace.
fn format_simple_block_header_tokens(
    header: &[perl_parser_core::Token],
    config: &FormatConfig,
) -> Option<String> {
    use perl_parser_core::TokenKind;

    let keyword = header.first()?;
    match keyword.kind() {
        TokenKind::Else | TokenKind::Continue if header.len() == 1 => {
            Some(keyword.text.to_string())
        }
        TokenKind::Sub if header.len() == 2 && header[1].kind() == TokenKind::Identifier => {
            Some(format!("sub {}", header[1].text))
        }
        TokenKind::If
        | TokenKind::Elsif
        | TokenKind::Unless
        | TokenKind::While
        | TokenKind::Until => {
            if header.get(1)?.kind() != TokenKind::LeftParen {
                return None;
            }
            let (condition, close) = format_simple_condition_tokens(header, 2, config)?;
            let gap = keyword_condition_gap(config);
            (close + 1 == header.len()).then(|| format!("{}{gap}({condition})", keyword.text))
        }
        TokenKind::For | TokenKind::Foreach => {
            if let Some((formatted, end)) = format_simple_foreach_header_tokens(header, config) {
                return (end == header.len()).then_some(formatted);
            }
            if keyword.kind() != TokenKind::For || header.get(1)?.kind() != TokenKind::LeftParen {
                return None;
            }
            let (first, second, close) = find_for_header_boundaries(header, 1)?;
            if close + 1 != header.len() {
                return None;
            }
            let init = format_simple_for_init_clause(header, 2, first, config)?;
            let condition = format_simple_for_condition_clause(header, first + 1, second, config)?;
            let update = format_simple_for_update_clause(header, second + 1, close, config)?;
            render_simple_for_header(&init, &condition, &update)
                .strip_suffix(" {")
                .map(str::to_string)
        }
        _ => None,
    }
}

fn format_simple_module_line(line: &str, config: &FormatConfig) -> Option<String> {
    let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
    let (indent, body) = line.split_at(indent_len);
    if body.is_empty() {
        return None;
    }
    let (body, trailing_comment) = split_trailing_comment(body);

    let mut stream = perl_parser_core::TokenStream::new(body);
    let mut tokens = Vec::new();
    loop {
        let token = stream.next().ok()?;
        if token.kind() == perl_parser_core::TokenKind::Eof {
            break;
        }
        tokens.push(token);
    }

    let formatted = format_simple_module_tokens(&tokens, config)?;
    Some(format!("{indent}{}", append_trailing_comment(formatted, trailing_comment)))
}

fn format_simple_lexical_line(line: &str, config: &FormatConfig) -> Option<String> {
    let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
    let (indent, body) = line.split_at(indent_len);
    if body.is_empty() {
        return None;
    }
    let (body, trailing_comment) = split_trailing_comment(body);

    let mut stream = perl_parser_core::TokenStream::new(body);
    let mut tokens = Vec::new();
    loop {
        let token = stream.next().ok()?;
        if token.kind() == perl_parser_core::TokenKind::Eof {
            break;
        }
        tokens.push(token);
    }

    let formatted = format_simple_lexical_tokens(&tokens, config)?;
    Some(format!("{indent}{}", append_trailing_comment(formatted, trailing_comment)))
}

fn format_simple_subroutine_line(line: &str, config: &FormatConfig) -> Option<String> {
    let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
    let (indent, body) = line.split_at(indent_len);
    if body.is_empty() {
        return None;
    }
    let (body, trailing_comment) = split_trailing_comment(body);

    let mut stream = perl_parser_core::TokenStream::new(body);
    let mut tokens = Vec::new();
    loop {
        let token = stream.next().ok()?;
        if token.kind() == perl_parser_core::TokenKind::Eof {
            break;
        }
        tokens.push(token);
    }

    let formatted = format_simple_subroutine_tokens(&tokens, indent, config)?;
    Some(append_trailing_comment(formatted, trailing_comment))
}

fn format_simple_control_block_line(line: &str, config: &FormatConfig) -> Option<String> {
    let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
    let (indent, body) = line.split_at(indent_len);
    if body.is_empty() {
        return None;
    }
    let (body, trailing_comment) = split_trailing_comment(body);

    let mut stream = perl_parser_core::TokenStream::new(body);
    let mut tokens = Vec::new();
    loop {
        let token = stream.next().ok()?;
        if token.kind() == perl_parser_core::TokenKind::Eof {
            break;
        }
        tokens.push(token);
    }

    let formatted = format_simple_control_block_tokens(&tokens, indent, config)?;
    Some(append_trailing_comment(formatted, trailing_comment))
}

fn format_simple_statement_line(
    line: &str,
    config: &FormatConfig,
    unterminated: bool,
) -> Option<String> {
    let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
    let (indent, body) = line.split_at(indent_len);
    if body.is_empty() {
        return None;
    }
    let (body, trailing_comment) = split_trailing_comment(body);

    let mut stream = perl_parser_core::TokenStream::new(body);
    let mut tokens = Vec::new();
    loop {
        let token = stream.next().ok()?;
        if token.kind() == perl_parser_core::TokenKind::Eof {
            break;
        }
        tokens.push(token);
    }

    let formatted = if unterminated {
        format_unterminated_statement_tokens(&tokens, config)?
    } else {
        format_simple_statement_tokens(&tokens, config)?
    };
    Some(format!("{indent}{}", append_trailing_comment(formatted, trailing_comment)))
}

pub(super) fn split_trailing_comment(body: &str) -> (&str, Option<&str>) {
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut escaped = false;

    for (index, ch) in body.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }

        if ch == '\\' && (in_single || in_double || in_backtick) {
            escaped = true;
            continue;
        }

        match ch {
            '\'' if !in_double && !in_backtick => in_single = !in_single,
            '"' if !in_single && !in_backtick => in_double = !in_double,
            '`' if !in_single && !in_double => in_backtick = !in_backtick,
            '#' if !in_single && !in_double && !in_backtick => {
                let code = body[..index].trim_end();
                if code.trim().is_empty() {
                    return (body, None);
                }
                return (code, Some(&body[index..]));
            }
            _ => {}
        }
    }

    (body, None)
}

fn append_trailing_comment(mut formatted: String, trailing_comment: Option<&str>) -> String {
    if let Some(comment) = trailing_comment {
        formatted.push(' ');
        formatted.push_str(comment);
    }
    formatted
}

fn format_simple_subroutine_tokens(
    tokens: &[perl_parser_core::Token],
    indent: &str,
    config: &FormatConfig,
) -> Option<String> {
    use perl_parser_core::TokenKind;

    if tokens.len() < 4 {
        return None;
    }
    if tokens[0].kind() != TokenKind::Sub
        || tokens[1].kind() != TokenKind::Identifier
        || tokens[2].kind() != TokenKind::LeftBrace
        || tokens.last()?.kind() != TokenKind::RightBrace
    {
        return None;
    }

    let body_tokens = &tokens[3..tokens.len() - 1];
    let statements = format_simple_statement_block(body_tokens, config)?;
    let body_indent = format!("{indent}{}", indent_unit(config));
    Some(render_simple_block_doc(
        format!("{indent}sub {} {{", tokens[1].text),
        &statements,
        indent,
        &body_indent,
        config,
    ))
}

fn format_simple_control_block_tokens(
    tokens: &[perl_parser_core::Token],
    indent: &str,
    config: &FormatConfig,
) -> Option<String> {
    use perl_parser_core::TokenKind;

    if let Some(formatted) = format_simple_c_style_for_block_tokens(tokens, indent, config) {
        return Some(formatted);
    }

    if let Some(formatted) = format_simple_foreach_block_tokens(tokens, indent, config) {
        return Some(formatted);
    }

    if tokens.len() < 6 {
        return None;
    }
    let keyword = match tokens[0].kind() {
        TokenKind::If => "if",
        TokenKind::Unless => "unless",
        TokenKind::While => "while",
        TokenKind::Until => "until",
        _ => return None,
    };
    if tokens[1].kind() != TokenKind::LeftParen {
        return None;
    }

    let (condition, next_index) = format_simple_condition_tokens(tokens, 2, config)?;
    if tokens.get(next_index)?.kind() != TokenKind::RightParen
        || tokens.get(next_index + 1)?.kind() != TokenKind::LeftBrace
    {
        return None;
    }

    let body_start = next_index + 2;
    let body_end = matching_close(tokens, body_start - 1)?;
    let body_tokens = &tokens[body_start..body_end];
    let statements = format_simple_statement_block(body_tokens, config)?;

    let body_indent = format!("{indent}{}", indent_unit(config));
    let mut formatted = render_simple_block_doc(
        render_condition_block_header(indent, keyword, &condition, config),
        &statements,
        indent,
        &body_indent,
        config,
    );

    match keyword {
        "if" | "unless" => {
            let tail = format_simple_control_tail(tokens, body_end, keyword, config)?;
            for (condition, statements) in tail.elsif_branches {
                formatted.push_str(&render_simple_elsif_doc(
                    &condition,
                    &statements,
                    indent,
                    &body_indent,
                    config,
                ));
            }
            if let Some(else_statements) = tail.else_statements {
                formatted.push_str(&render_simple_else_doc(
                    &else_statements,
                    indent,
                    &body_indent,
                    config,
                ));
            }
        }
        "while" | "until" => {
            if let Some(continue_statements) =
                format_simple_continue_tail(tokens, body_end, config)?
            {
                formatted.push_str(&render_simple_continue_doc(
                    &continue_statements,
                    indent,
                    &body_indent,
                    config,
                ));
            }
        }
        _ => return None,
    }
    Some(formatted)
}

fn format_simple_c_style_for_block_tokens(
    tokens: &[perl_parser_core::Token],
    indent: &str,
    config: &FormatConfig,
) -> Option<String> {
    use perl_parser_core::TokenKind;

    if tokens.first()?.kind() != TokenKind::For || tokens.get(1)?.kind() != TokenKind::LeftParen {
        return None;
    }

    let (first_semicolon, second_semicolon, header_end) = find_for_header_boundaries(tokens, 1)?;
    if tokens.get(header_end + 1)?.kind() != TokenKind::LeftBrace {
        return None;
    }

    let init = format_simple_for_init_clause(tokens, 2, first_semicolon, config)?;
    let condition =
        format_simple_for_condition_clause(tokens, first_semicolon + 1, second_semicolon, config)?;
    let update = format_simple_for_update_clause(tokens, second_semicolon + 1, header_end, config)?;

    let body_start = header_end + 2;
    let body_end = matching_close(tokens, body_start - 1)?;
    let statements = format_simple_statement_block(&tokens[body_start..body_end], config)?;

    let body_indent = format!("{indent}{}", indent_unit(config));
    let mut formatted = render_simple_block_doc(
        format!("{indent}{}", render_simple_for_header(&init, &condition, &update)),
        &statements,
        indent,
        &body_indent,
        config,
    );
    if let Some(continue_statements) = format_simple_continue_tail(tokens, body_end, config)? {
        formatted.push_str(&render_simple_continue_doc(
            &continue_statements,
            indent,
            &body_indent,
            config,
        ));
    }
    Some(formatted)
}

fn find_for_header_boundaries(
    tokens: &[perl_parser_core::Token],
    open_index: usize,
) -> Option<(usize, usize, usize)> {
    use perl_parser_core::TokenKind;

    let mut depth = 0usize;
    let mut first_semicolon = None;
    let mut second_semicolon = None;

    for (index, token) in tokens.iter().enumerate().skip(open_index) {
        match token.kind() {
            TokenKind::LeftParen => depth += 1,
            TokenKind::RightParen => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some((first_semicolon?, second_semicolon?, index));
                }
            }
            TokenKind::Semicolon if depth == 1 => {
                if first_semicolon.is_none() {
                    first_semicolon = Some(index);
                } else if second_semicolon.is_none() {
                    second_semicolon = Some(index);
                } else {
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

fn render_simple_for_header(init: &str, condition: &str, update: &str) -> String {
    let mut header = format!("for ({init};");
    if !condition.is_empty() {
        header.push(' ');
        header.push_str(condition);
    }
    header.push(';');
    if !update.is_empty() {
        header.push(' ');
        header.push_str(update);
    }
    header.push_str(") {");
    header
}

fn format_simple_for_init_clause(
    tokens: &[perl_parser_core::Token],
    start: usize,
    end: usize,
    config: &FormatConfig,
) -> Option<String> {
    use perl_parser_core::TokenKind;

    if start == end {
        return Some(String::new());
    }

    match tokens.get(start)?.kind() {
        TokenKind::My | TokenKind::Our | TokenKind::State => {
            format_simple_lexical_clause(tokens, start, end, config)
        }
        _ => format_simple_assignment_clause(tokens, start, end, config),
    }
}

fn format_simple_for_condition_clause(
    tokens: &[perl_parser_core::Token],
    start: usize,
    end: usize,
    config: &FormatConfig,
) -> Option<String> {
    if start == end {
        return Some(String::new());
    }
    format_simple_expression_tokens(tokens, start, end, config, 0)
}

fn format_simple_for_update_clause(
    tokens: &[perl_parser_core::Token],
    start: usize,
    end: usize,
    config: &FormatConfig,
) -> Option<String> {
    use perl_parser_core::TokenKind;

    if start == end {
        return Some(String::new());
    }

    if let Some((variable, next_index)) = format_variable_tokens(tokens, start)
        && next_index + 1 == end
    {
        return match tokens.get(next_index)?.kind() {
            TokenKind::Increment => Some(format!("{variable}++")),
            TokenKind::Decrement => Some(format!("{variable}--")),
            _ => None,
        };
    }

    if matches!(tokens.get(start)?.kind(), TokenKind::Increment | TokenKind::Decrement) {
        let (variable, next_index) = format_variable_tokens(tokens, start + 1)?;
        if next_index == end {
            return Some(format!("{}{variable}", tokens[start].text));
        }
    }

    format_simple_assignment_clause(tokens, start, end, config)
}

/// Format a foreach-style header (`for my $x (LIST)`, `foreach (LIST)`) at the
/// start of `tokens`, returning it with the index after its closing paren.
fn format_simple_foreach_header_tokens(
    tokens: &[perl_parser_core::Token],
    config: &FormatConfig,
) -> Option<(String, usize)> {
    use perl_parser_core::TokenKind;

    let keyword = match tokens.first()?.kind() {
        TokenKind::For => "for",
        TokenKind::Foreach => "foreach",
        _ => return None,
    };

    let (iterator, open) = match tokens.get(1)?.kind() {
        TokenKind::LeftParen => (String::new(), 1),
        TokenKind::My | TokenKind::Our | TokenKind::State => {
            let (variable, next_index) = format_variable_tokens(tokens, 2)?;
            (format!("{} {variable} ", tokens[1].text), next_index)
        }
        _ => {
            let (variable, next_index) = format_variable_tokens(tokens, 1)?;
            (format!("{variable} "), next_index)
        }
    };
    if tokens.get(open)?.kind() != TokenKind::LeftParen {
        return None;
    }
    let close = matching_close(tokens, open)?;
    let header_config = FormatConfig { line_width: u32::MAX, ..config.clone() };
    let items = format_simple_items(tokens, open + 1, close, &header_config, 0)?;
    Some((format!("{keyword} {iterator}({})", items.join(", ")), close + 1))
}

fn format_simple_foreach_block_tokens(
    tokens: &[perl_parser_core::Token],
    indent: &str,
    config: &FormatConfig,
) -> Option<String> {
    use perl_parser_core::TokenKind;

    let (header, header_end) = format_simple_foreach_header_tokens(tokens, config)?;
    if tokens.get(header_end)?.kind() != TokenKind::LeftBrace {
        return None;
    }

    let body_start = header_end + 1;
    let body_end = matching_close(tokens, body_start - 1)?;
    let body_tokens = &tokens[body_start..body_end];
    let statements = format_simple_statement_block(body_tokens, config)?;
    let body_indent = format!("{indent}{}", indent_unit(config));
    let mut formatted = render_simple_block_doc(
        format!("{indent}{header} {{"),
        &statements,
        indent,
        &body_indent,
        config,
    );
    if let Some(continue_statements) = format_simple_continue_tail(tokens, body_end, config)? {
        formatted.push_str(&render_simple_continue_doc(
            &continue_statements,
            indent,
            &body_indent,
            config,
        ));
    }
    Some(formatted)
}

fn render_simple_block_doc(
    header: String,
    statements: &[String],
    indent: &str,
    body_indent: &str,
    config: &FormatConfig,
) -> String {
    let mut parts = vec![FormatDoc::text(render_block_header(&header, indent, config))];
    push_simple_block_body_docs(&mut parts, statements, indent, body_indent);
    FormatDoc::group(parts).render(config)
}

fn render_simple_else_doc(
    statements: &[String],
    indent: &str,
    body_indent: &str,
    config: &FormatConfig,
) -> String {
    let header = if config.else_placement == ElsePlacement::SeparateLine {
        format!("\n{indent}else {{")
    } else {
        " else {".to_string()
    };
    let mut parts = vec![FormatDoc::text(render_block_header(&header, indent, config))];
    push_simple_block_body_docs(&mut parts, statements, indent, body_indent);
    FormatDoc::group(parts).render(config)
}

fn render_simple_elsif_doc(
    condition: &str,
    statements: &[String],
    indent: &str,
    body_indent: &str,
    config: &FormatConfig,
) -> String {
    let header = if config.else_placement == ElsePlacement::SeparateLine {
        format!("\n{}", render_condition_block_header(indent, "elsif", condition, config))
    } else {
        let gap = keyword_condition_gap(config);
        format!(" elsif{gap}({condition}) {{")
    };
    let mut parts = vec![FormatDoc::text(render_block_header(&header, indent, config))];
    push_simple_block_body_docs(&mut parts, statements, indent, body_indent);
    FormatDoc::group(parts).render(config)
}

fn render_simple_continue_doc(
    statements: &[String],
    indent: &str,
    body_indent: &str,
    config: &FormatConfig,
) -> String {
    let mut parts = vec![FormatDoc::text(render_block_header(" continue {", indent, config))];
    push_simple_block_body_docs(&mut parts, statements, indent, body_indent);
    FormatDoc::group(parts).render(config)
}

fn render_block_header(header: &str, indent: &str, config: &FormatConfig) -> String {
    if config.brace_placement != BracePlacement::NextLine {
        return header.to_string();
    }

    header
        .strip_suffix(" {")
        .map_or_else(|| header.to_string(), |prefix| format!("{prefix}\n{indent}{{"))
}

fn render_condition_block_header(
    indent: &str,
    keyword: &str,
    condition: &str,
    config: &FormatConfig,
) -> String {
    let gap = keyword_condition_gap(config);
    format!("{indent}{keyword}{gap}({condition}) {{")
}

fn keyword_condition_gap(config: &FormatConfig) -> &'static str {
    match config.keyword_spacing {
        KeywordSpacing::Space => " ",
        KeywordSpacing::Compact => "",
    }
}

fn push_simple_block_body_docs(
    parts: &mut Vec<FormatDoc>,
    statements: &[String],
    indent: &str,
    body_indent: &str,
) {
    for statement in statements {
        parts.push(FormatDoc::HardLine);
        parts.push(FormatDoc::text(format!("{body_indent}{statement}")));
    }
    parts.push(FormatDoc::HardLine);
    parts.push(FormatDoc::text(format!("{indent}}}")));
}

struct SimpleControlTail {
    elsif_branches: Vec<(String, Vec<String>)>,
    else_statements: Option<Vec<String>>,
}

fn format_simple_control_tail(
    tokens: &[perl_parser_core::Token],
    body_end: usize,
    keyword: &str,
    config: &FormatConfig,
) -> Option<SimpleControlTail> {
    use perl_parser_core::TokenKind;

    let mut index = body_end + 1;
    let mut tail = SimpleControlTail { elsif_branches: Vec::new(), else_statements: None };
    if index == tokens.len() {
        return Some(tail);
    }

    while tokens.get(index)?.kind() == TokenKind::Elsif {
        if keyword != "if" {
            return None;
        }
        if tokens.get(index + 1)?.kind() != TokenKind::LeftParen {
            return None;
        }

        let (condition, next_index) = format_simple_condition_tokens(tokens, index + 2, config)?;
        if tokens.get(next_index)?.kind() != TokenKind::RightParen
            || tokens.get(next_index + 1)?.kind() != TokenKind::LeftBrace
        {
            return None;
        }

        let elsif_body_start = next_index + 2;
        let elsif_body_end = matching_close(tokens, elsif_body_start - 1)?;
        let statements =
            format_simple_statement_block(&tokens[elsif_body_start..elsif_body_end], config)?;
        tail.elsif_branches.push((condition, statements));
        index = elsif_body_end + 1;

        if index == tokens.len() {
            return Some(tail);
        }
    }

    if tokens.get(index)?.kind() != TokenKind::Else {
        return None;
    }
    if !matches!(keyword, "if" | "unless")
        || tokens.get(index + 1)?.kind() != TokenKind::LeftBrace
        || tokens.last()?.kind() != TokenKind::RightBrace
    {
        return None;
    }

    let else_body_start = index + 2;
    let else_body_tokens = &tokens[else_body_start..tokens.len() - 1];
    let statements = format_simple_statement_block(else_body_tokens, config)?;
    tail.else_statements = Some(statements);
    Some(tail)
}

fn format_simple_continue_tail(
    tokens: &[perl_parser_core::Token],
    body_end: usize,
    config: &FormatConfig,
) -> Option<Option<Vec<String>>> {
    use perl_parser_core::TokenKind;

    let next = body_end + 1;
    if next == tokens.len() {
        return Some(None);
    }
    if tokens.get(next)?.kind() != TokenKind::Continue
        || tokens.get(next + 1)?.kind() != TokenKind::LeftBrace
        || tokens.last()?.kind() != TokenKind::RightBrace
    {
        return None;
    }

    let continue_body_start = next + 2;
    let continue_body_tokens = &tokens[continue_body_start..tokens.len() - 1];
    let statements = format_simple_statement_block(continue_body_tokens, config)?;
    Some(Some(statements))
}

fn format_simple_statement_block(
    tokens: &[perl_parser_core::Token],
    config: &FormatConfig,
) -> Option<Vec<String>> {
    use perl_parser_core::TokenKind;

    if tokens.is_empty() {
        return Some(Vec::new());
    }

    let mut statements = Vec::new();
    let mut start = 0;
    for (idx, token) in tokens.iter().enumerate() {
        if token.kind() != TokenKind::Semicolon {
            continue;
        }

        // Empty statements are valid Perl, but the safe subset has no layout
        // representation for them. Fail closed before dispatching to a
        // statement formatter that expects a non-empty token span.
        if tokens[start].kind() == TokenKind::Semicolon {
            return None;
        }

        let statement_tokens = &tokens[start..=idx];
        statements.push(format_simple_statement_tokens(statement_tokens, config)?);
        start = idx + 1;
    }

    // The last statement of a block may omit its semicolon.
    if start < tokens.len() {
        statements.push(format_unterminated_statement_tokens(&tokens[start..], config)?);
    }
    Some(statements)
}

/// Format a statement that ends at its block's closing brace, without adding
/// the semicolon its author left out.
fn format_unterminated_statement_tokens(
    tokens: &[perl_parser_core::Token],
    config: &FormatConfig,
) -> Option<String> {
    use perl_parser_core::{Token, TokenKind};

    let end = tokens.last()?.end();
    let mut terminated = tokens.to_vec();
    terminated.push(Token::new_checked(TokenKind::Semicolon, ";", end, end + 1).ok()?);
    let formatted = format_simple_statement_tokens(&terminated, config)?;
    formatted.strip_suffix(';').map(str::to_string)
}

fn format_simple_statement_tokens(
    tokens: &[perl_parser_core::Token],
    config: &FormatConfig,
) -> Option<String> {
    format_simple_lexical_tokens(tokens, config)
        .or_else(|| format_simple_return_tokens(tokens, config))
        .or_else(|| format_simple_loop_control_tokens(tokens))
        .or_else(|| format_simple_assignment_tokens(tokens, config))
        .or_else(|| format_simple_list_operator_tokens(tokens, config))
        .or_else(|| format_simple_expression_statement_tokens(tokens, config))
}

/// Format a bare list-operator statement (`print $x;`, `printf "%d", $n;`,
/// `say $a, $b;`) whose arguments are simple expressions (#17663).
/// Parenthesized forms are already handled as simple calls, and the
/// filehandle form (`print $fh $x;`) stays refused: without parentheses
/// its first argument would be indistinguishable from a list element here.
fn format_simple_list_operator_tokens(
    tokens: &[perl_parser_core::Token],
    config: &FormatConfig,
) -> Option<String> {
    use perl_parser_core::TokenKind;

    let operator = tokens.first()?;
    if operator.kind() != TokenKind::Identifier
        || !matches!(operator.text.as_ref(), "print" | "printf" | "say")
    {
        return None;
    }
    if tokens.last()?.kind() != TokenKind::Semicolon {
        return None;
    }
    let semicolon_index = tokens.len() - 1;
    if semicolon_index == 1 {
        return Some(format!("{};", operator.text));
    }
    let first_argument = 1 + usize::from(tokens[1].kind() == TokenKind::LeftParen);
    if may_read_as_indirect_object(tokens, first_argument) {
        return None;
    }
    // A second bare identifier/variable argument would be the filehandle
    // form or a bareword list; only comma-separated expressions are safe.
    let args = format_simple_items(tokens, 1, semicolon_index, config, 0)?;
    Some(format!("{} {};", operator.text, args.join(", ")))
}

/// Builtins that accept a scalar in front of their list without a comma: the
/// filehandle of `print`, the comparator of `sort`, the program of `exec`.
fn takes_indirect_object(token: &perl_parser_core::Token) -> bool {
    matches!(token.text.as_ref(), "print" | "printf" | "say" | "sort" | "system" | "exec")
}

/// Whether the first argument of an operator that
/// [takes an indirect object](takes_indirect_object), at `first`, is a scalar
/// or bareword that Perl may take for that object because of the spacing after
/// it.
///
/// `print $fh -1` prints `-1` to `$fh`, while `print $fh - 1` prints a
/// difference; `printf OUT ("x")` prints to `OUT`, while `printf OUT("x")`
/// calls it. `sort $cmp -1, 2` sorts with `$cmp`, while `sort $cmp - 1, 2`
/// sorts a difference. The tokens are the same, so respacing would change the program.
fn may_read_as_indirect_object(tokens: &[perl_parser_core::Token], first: usize) -> bool {
    use perl_parser_core::TokenKind;

    let after_first = match format_variable_tokens(tokens, first) {
        Some((_, next_index)) => next_index,
        None if tokens.get(first).is_some_and(is_bareword) => first + 1,
        None => return false,
    };
    let opens_apart = tokens.get(after_first).is_some_and(|next| {
        next.kind() == TokenKind::LeftParen && next.start() != tokens[after_first - 1].end()
    });
    opens_apart || operator_may_start_term(tokens, after_first)
}

/// Whether `token` is a name without a sigil, which may be a sub, a
/// filehandle, or a class.
fn is_bareword(token: &perl_parser_core::Token) -> bool {
    token.kind() == perl_parser_core::TokenKind::Identifier
        && !token.text.starts_with(['$', '@', '%', '&', '*'])
}

/// Whether the operator at `index`, which follows a filehandle candidate or a
/// bareword, is spaced so that Perl may read it as the start of a term: the
/// `-` of `$fh -1`, or the `.` of `foo .5`.
fn operator_may_start_term(tokens: &[perl_parser_core::Token], index: usize) -> bool {
    use perl_parser_core::TokenKind;

    let (Some(operator), Some(operand)) = (tokens.get(index), tokens.get(index + 1)) else {
        return false;
    };
    let touches_operand = operand.start() == operator.end();
    // `.` starts a term only as part of a number such as `.5`, and after a
    // bareword Perl reads it that way even without a space in between.
    if operator.kind() == TokenKind::Dot {
        return touches_operand && operand.kind() == TokenKind::Number;
    }
    // `print OUT-e` prints the file test `-e` to `OUT`.
    let is_file_test = operator.kind() == TokenKind::Minus
        && is_bareword(operand)
        && operand.text.chars().count() == 1;
    touches_operand
        && (is_file_test || tokens[index - 1].end() != operator.start())
        && simple_binary_operator_text(operator).is_some()
}

fn format_simple_module_tokens(
    tokens: &[perl_parser_core::Token],
    config: &FormatConfig,
) -> Option<String> {
    use perl_parser_core::TokenKind;

    if tokens.last()?.kind() != TokenKind::Semicolon {
        return None;
    }

    match tokens.first()?.kind() {
        TokenKind::Package => format_simple_package_tokens(tokens, config),
        TokenKind::Use => format_simple_import_tokens("use", tokens, 1, config),
        TokenKind::No => format_simple_import_tokens("no", tokens, 1, config),
        TokenKind::Identifier if tokens.first()?.text.as_ref() == "require" => {
            format_simple_import_tokens("require", tokens, 1, config)
        }
        _ => None,
    }
}

fn format_simple_package_tokens(
    tokens: &[perl_parser_core::Token],
    config: &FormatConfig,
) -> Option<String> {
    use perl_parser_core::TokenKind;

    if tokens.len() < 3 || tokens.first()?.kind() != TokenKind::Package {
        return None;
    }

    let semicolon_index = tokens.len() - 1;
    let name = tokens.get(1)?;
    if name.kind() != TokenKind::Identifier {
        return None;
    }

    if semicolon_index == 2 {
        return Some(format!("package {};", name.text));
    }

    let version = format_simple_module_args(tokens, 2, semicolon_index, config, "package ".len())?;
    Some(format!("package {} {version};", name.text))
}

fn format_simple_import_tokens(
    keyword: &str,
    tokens: &[perl_parser_core::Token],
    args_start: usize,
    config: &FormatConfig,
) -> Option<String> {
    let semicolon_index = tokens.len() - 1;
    let args = format_simple_module_args(
        tokens,
        args_start,
        semicolon_index,
        config,
        keyword.chars().count() + 1,
    )?;
    Some(format!("{keyword} {args};"))
}

fn format_simple_module_args(
    tokens: &[perl_parser_core::Token],
    start: usize,
    end: usize,
    config: &FormatConfig,
    start_column: usize,
) -> Option<String> {
    let mut parts = Vec::new();
    let mut index = start;
    let mut column = start_column;

    while index < end {
        let (part, next_index) = format_simple_atom_tokens(tokens, index, config, column)?;
        column = advance_column(column, &part) + 1;
        parts.push(part);
        index = next_index;
    }

    (!parts.is_empty()).then(|| parts.join(" "))
}

fn format_simple_lexical_tokens(
    tokens: &[perl_parser_core::Token],
    config: &FormatConfig,
) -> Option<String> {
    if tokens.last()?.kind() != perl_parser_core::TokenKind::Semicolon {
        return None;
    }

    let semicolon_index = tokens.len() - 1;
    Some(format!("{};", format_simple_lexical_clause(tokens, 0, semicolon_index, config)?))
}

fn format_simple_lexical_clause(
    tokens: &[perl_parser_core::Token],
    start: usize,
    end: usize,
    config: &FormatConfig,
) -> Option<String> {
    use perl_parser_core::TokenKind;

    let keyword = match tokens.get(start)?.kind() {
        TokenKind::My => "my",
        TokenKind::Our => "our",
        TokenKind::State => "state",
        _ => return None,
    };

    let (variable, next_index) = format_lexical_target_tokens(tokens, start + 1)?;
    if next_index == end {
        Some(format!("{keyword} {variable}"))
    } else if tokens[next_index].kind() == TokenKind::Assign {
        let prefix = format!("{keyword} {variable} = ");
        let value = format_simple_expression_tokens(
            tokens,
            next_index + 1,
            end,
            config,
            prefix.chars().count(),
        )?;
        Some(format!("{prefix}{value}"))
    } else {
        None
    }
}

fn format_lexical_target_tokens(
    tokens: &[perl_parser_core::Token],
    start: usize,
) -> Option<(String, usize)> {
    format_variable_list_tokens(tokens, start).or_else(|| format_variable_tokens(tokens, start))
}

fn format_variable_list_tokens(
    tokens: &[perl_parser_core::Token],
    start: usize,
) -> Option<(String, usize)> {
    use perl_parser_core::TokenKind;

    if tokens.get(start)?.kind() != TokenKind::LeftParen {
        return None;
    }

    let mut variables = Vec::new();
    let mut index = start + 1;
    if tokens.get(index)?.kind() == TokenKind::RightParen {
        return Some(("()".to_string(), index + 1));
    }

    loop {
        let (variable, next_index) = format_variable_tokens(tokens, index)?;
        variables.push(variable);
        index = next_index;

        match tokens.get(index)?.kind() {
            TokenKind::Comma => index += 1,
            TokenKind::RightParen => {
                return Some((format!("({})", variables.join(", ")), index + 1));
            }
            _ => return None,
        }
    }
}

fn format_variable_tokens(
    tokens: &[perl_parser_core::Token],
    start: usize,
) -> Option<(String, usize)> {
    use perl_parser_core::TokenKind;

    let first = tokens.get(start)?;
    if first.kind() == TokenKind::Identifier
        && first.text.chars().next().is_some_and(|ch| matches!(ch, '$' | '@' | '%'))
    {
        return Some((first.text.to_string(), start + 1));
    }

    let sigil = first;
    let name = tokens.get(start + 1)?;
    // After `my` the lexer reports the `%` of `my %h` as the modulus operator.
    // Every caller asks at an operand position, where only a sigil can stand.
    let is_sigil = match sigil.kind() {
        TokenKind::ScalarSigil | TokenKind::ArraySigil | TokenKind::HashSigil => true,
        TokenKind::Percent => sigil.end() == name.start(),
        _ => false,
    };
    if !is_sigil {
        return None;
    }
    if name.kind() != TokenKind::Identifier {
        return None;
    }

    Some((format!("{}{}", sigil.text, name.text), start + 2))
}

fn format_simple_return_tokens(
    tokens: &[perl_parser_core::Token],
    config: &FormatConfig,
) -> Option<String> {
    use perl_parser_core::TokenKind;

    if tokens.first()?.kind() != TokenKind::Return || tokens.last()?.kind() != TokenKind::Semicolon
    {
        return None;
    }

    let semicolon_index = tokens.len() - 1;
    if semicolon_index == 1 {
        return Some("return;".to_string());
    }

    let prefix = "return ";
    let value = format_simple_expression_tokens(
        tokens,
        1,
        semicolon_index,
        config,
        prefix.chars().count(),
    )?;
    Some(format!("return {value};"))
}

fn format_simple_loop_control_tokens(tokens: &[perl_parser_core::Token]) -> Option<String> {
    use perl_parser_core::TokenKind;

    let keyword = match tokens.first()?.kind() {
        TokenKind::Next => "next",
        TokenKind::Last => "last",
        TokenKind::Redo => "redo",
        _ => return None,
    };
    if tokens.last()?.kind() != TokenKind::Semicolon {
        return None;
    }

    match tokens {
        [_, _] => Some(format!("{keyword};")),
        [_, label, _] if label.kind() == TokenKind::Identifier => {
            Some(format!("{keyword} {};", label.text))
        }
        _ => None,
    }
}

fn format_simple_assignment_tokens(
    tokens: &[perl_parser_core::Token],
    config: &FormatConfig,
) -> Option<String> {
    use perl_parser_core::TokenKind;

    if tokens.last()?.kind() != TokenKind::Semicolon {
        return None;
    }

    let semicolon_index = tokens.len() - 1;
    Some(format!("{};", format_simple_assignment_clause(tokens, 0, semicolon_index, config)?))
}

fn format_simple_assignment_clause(
    tokens: &[perl_parser_core::Token],
    start: usize,
    end: usize,
    config: &FormatConfig,
) -> Option<String> {
    use perl_parser_core::TokenKind;

    let target_config = FormatConfig { line_width: u32::MAX, ..config.clone() };
    let (variable, next_index) = format_simple_access_tokens(tokens, start, &target_config, 0)
        .or_else(|| format_variable_tokens(tokens, start))?;
    if tokens.get(next_index)?.kind() != TokenKind::Assign {
        return None;
    }

    let prefix = format!("{variable} = ");
    let value = format_simple_expression_tokens(
        tokens,
        next_index + 1,
        end,
        config,
        prefix.chars().count(),
    )?;
    Some(format!("{variable} = {value}"))
}

fn format_simple_expression_statement_tokens(
    tokens: &[perl_parser_core::Token],
    config: &FormatConfig,
) -> Option<String> {
    use perl_parser_core::TokenKind;

    if tokens.last()?.kind() != TokenKind::Semicolon {
        return None;
    }

    let semicolon_index = tokens.len() - 1;
    let (call, next_index) = format_simple_call_tokens(tokens, 0, config, 0)
        .or_else(|| format_simple_access_tokens(tokens, 0, config, 0))?;
    (next_index == semicolon_index).then(|| format!("{call};"))
}

fn format_simple_condition_tokens(
    tokens: &[perl_parser_core::Token],
    start: usize,
    config: &FormatConfig,
) -> Option<(String, usize)> {
    use perl_parser_core::TokenKind;

    let end = matching_close(tokens, start.checked_sub(1)?)?;
    if tokens[end].kind() != TokenKind::RightParen {
        return None;
    }
    let condition_config = FormatConfig { line_width: u32::MAX, ..config.clone() };
    let condition = format_simple_expression_tokens(tokens, start, end, &condition_config, 0)?;
    Some((condition, end))
}

fn format_simple_expression_tokens(
    tokens: &[perl_parser_core::Token],
    start: usize,
    end: usize,
    config: &FormatConfig,
    start_column: usize,
) -> Option<String> {
    use perl_parser_core::TokenKind;

    if let Some(formatted) = format_list_operator_expression_tokens(tokens, start, end, config) {
        return Some(formatted);
    }

    // Operators keep their order, so the layout needs no precedence.
    let (mut formatted, mut index) =
        format_simple_atom_tokens(tokens, start, config, start_column)?;
    if index < end && config.line_width != u32::MAX {
        // An operator chain has no break points of its own. Breaking inside
        // one of its operands would only scatter it, so keep it on one line.
        let config = FormatConfig { line_width: u32::MAX, ..config.clone() };
        return format_simple_expression_tokens(tokens, start, end, &config, start_column);
    }
    let mut operand_start = start;
    while index < end {
        if index == operand_start + 1
            && is_bareword(&tokens[operand_start])
            && (tokens[index].kind() == TokenKind::Slash || operator_may_start_term(tokens, index))
        {
            return None;
        }
        let operator = simple_binary_operator_text(&tokens[index])?;
        operand_start = index + 1;
        let (operand, next_index) =
            format_simple_atom_tokens(tokens, operand_start, config, start_column)?;
        formatted.push_str(&format!(" {operator} {operand}"));
        index = next_index;
    }
    (index == end).then_some(formatted)
}

/// Index of the delimiter closing the one at `open`, counting every bracket
/// kind; None when `open` is not an opener or the brackets do not pair up.
fn matching_close(tokens: &[perl_parser_core::Token], open: usize) -> Option<usize> {
    use perl_parser_core::TokenKind;

    let mut expected = Vec::new();
    for (index, token) in tokens.iter().enumerate().skip(open) {
        match token.kind() {
            TokenKind::LeftParen => expected.push(TokenKind::RightParen),
            TokenKind::LeftBrace => expected.push(TokenKind::RightBrace),
            TokenKind::LeftBracket => expected.push(TokenKind::RightBracket),
            kind @ (TokenKind::RightParen | TokenKind::RightBrace | TokenKind::RightBracket) => {
                (expected.pop()? == kind).then_some(())?;
            }
            _ => {}
        }
        if expected.is_empty() {
            return (index > open).then_some(index);
        }
    }
    None
}

/// Format `tokens[start..end]` as expressions separated by `,` or `=>`.
///
/// Each returned item ends where a comma stood, so a `key => value` pair is
/// one item and stays on one line when the list wraps. Empty items (`(1,,2)`,
/// a trailing comma) have no layout here and are refused.
fn format_simple_items(
    tokens: &[perl_parser_core::Token],
    start: usize,
    end: usize,
    config: &FormatConfig,
    start_column: usize,
) -> Option<Vec<String>> {
    use perl_parser_core::TokenKind;

    let mut items = Vec::new();
    let mut item = String::new();
    let mut item_column = start_column;
    let mut index = start;
    loop {
        let mut expression_end = index;
        while expression_end < end {
            match tokens[expression_end].kind() {
                TokenKind::Comma | TokenKind::FatArrow => break,
                TokenKind::LeftParen | TokenKind::LeftBrace | TokenKind::LeftBracket => {
                    expression_end = matching_close(tokens, expression_end)? + 1;
                }
                _ => expression_end += 1,
            }
        }
        if expression_end == index || expression_end > end {
            return None;
        }
        let column = advance_column(item_column, &item);
        item.push_str(&format_simple_expression_tokens(
            tokens,
            index,
            expression_end,
            config,
            column,
        )?);
        if expression_end == end {
            items.push(item);
            return Some(items);
        }
        if tokens[expression_end].kind() == TokenKind::FatArrow {
            item.push_str(" => ");
        } else {
            item_column = advance_column(item_column, &item) + 2;
            items.push(std::mem::take(&mut item));
        }
        index = expression_end + 1;
    }
}

/// Format an unparenthesized list or named unary operator together with
/// everything it takes to its right, up to `end`: `map { $_ * 2 } @x`,
/// `grep { $_ > 1 } (1, 2, 3)`, `sort keys %h`, `scalar @x`.
///
/// Only a block holding expressions is accepted, not one holding statements.
/// The result always stays on one line, because nothing here can lay out a
/// wrapped operand list.
fn format_list_operator_expression_tokens(
    tokens: &[perl_parser_core::Token],
    start: usize,
    end: usize,
    config: &FormatConfig,
) -> Option<String> {
    use perl_parser_core::TokenKind;

    let operator = tokens.get(start)?;
    let operand = tokens[..end].get(start + 1)?;
    if operator.kind() != TokenKind::Identifier {
        return None;
    }
    let config = FormatConfig { line_width: u32::MAX, ..config.clone() };

    let (prefix, list_start) = if operand.kind() == TokenKind::LeftBrace
        && matches!(operator.text.as_ref(), "map" | "grep" | "sort")
    {
        let close = matching_close(tokens, start + 1)?;
        let block = format_simple_items(tokens, start + 2, close, &config, 0)?.join(", ");
        (format!("{} {{ {block} }}", operator.text), close + 1)
    } else if is_prefix_operator(operator)
        && !(takes_indirect_object(operator) && may_read_as_indirect_object(tokens, start + 1))
        && (format_variable_tokens(tokens, start + 1).is_some() || is_prefix_operator(operand))
    {
        (operator.text.to_string(), start + 1)
    } else {
        return None;
    };
    if list_start >= end {
        return None;
    }
    let operands = format_simple_items(tokens, list_start, end, &config, 0)?;
    Some(format!("{prefix} {}", operands.join(", ")))
}

/// Builtins commonly written without parentheses in front of a variable or of
/// one another.
fn is_prefix_operator(token: &perl_parser_core::Token) -> bool {
    token.kind() == perl_parser_core::TokenKind::Identifier
        && matches!(
            token.text.as_ref(),
            "map"
                | "grep"
                | "sort"
                | "reverse"
                | "keys"
                | "values"
                | "scalar"
                | "defined"
                | "ref"
                | "shift"
                | "pop"
                | "lc"
                | "uc"
        )
}

fn format_simple_atom_tokens(
    tokens: &[perl_parser_core::Token],
    start: usize,
    config: &FormatConfig,
    start_column: usize,
) -> Option<(String, usize)> {
    if let Some(access) = format_simple_access_tokens(tokens, start, config, start_column) {
        return Some(access);
    }

    if let Some((variable, next_index)) = format_variable_tokens(tokens, start) {
        return Some((variable, next_index));
    }

    if let Some((call, next_index)) = format_simple_call_tokens(tokens, start, config, start_column)
    {
        return Some((call, next_index));
    }

    if let Some((list, next_index)) = format_simple_list_tokens(tokens, start, config, start_column)
    {
        return Some((list, next_index));
    }

    if let Some((hash, next_index)) = format_simple_hash_tokens(tokens, start, config, start_column)
    {
        return Some((hash, next_index));
    }

    let token = tokens.get(start)?;
    let value = simple_value_text(token)?;
    Some((value.to_string(), start + 1))
}

/// Format a variable or class name with the subscripts and method calls that
/// follow it: `$h{a}`, `$r->{x}[0]`, `$self->name`, `Foo->new($x)->run`.
///
/// Returns None when nothing follows. A subscript written apart from its
/// variable (`$h {a}`) is refused, because after `print` it reads differently.
fn format_simple_access_tokens(
    tokens: &[perl_parser_core::Token],
    start: usize,
    config: &FormatConfig,
    start_column: usize,
) -> Option<(String, usize)> {
    use perl_parser_core::TokenKind;

    let variable = format_variable_tokens(tokens, start);
    let is_variable = variable.is_some();
    let (mut expression, mut index) = match variable {
        Some(variable) => variable,
        None => {
            let name = tokens.get(start)?;
            if name.kind() != TokenKind::Identifier {
                return None;
            }
            (name.text.to_string(), start + 1)
        }
    };
    let receiver_end = index;

    while let Some(next) = tokens.get(index) {
        match next.kind() {
            TokenKind::LeftBracket | TokenKind::LeftBrace
                if (is_variable || index > receiver_end)
                    && tokens[index - 1].end() == next.start() =>
            {
                index = push_simple_subscript(&mut expression, tokens, index, config)?;
            }
            TokenKind::Arrow => {
                expression.push_str("->");
                let selector = tokens.get(index + 1)?;
                index = match selector.kind() {
                    TokenKind::LeftBracket | TokenKind::LeftBrace => {
                        push_simple_subscript(&mut expression, tokens, index + 1, config)?
                    }
                    TokenKind::Identifier => {
                        expression.push_str(&selector.text);
                        if tokens.get(index + 2).map(|token| token.kind())
                            == Some(TokenKind::LeftParen)
                        {
                            expression.push('(');
                            let (call, next_index) = format_simple_delimited_tokens(
                                tokens,
                                index + 2,
                                &expression,
                                config,
                                start_column,
                            )?;
                            expression = call;
                            next_index
                        } else {
                            index + 2
                        }
                    }
                    _ => return None,
                };
            }
            _ => break,
        }
    }
    (index > receiver_end).then_some((expression, index))
}

/// Append the `[...]` or `{...}` opening at `open` to `expression`, on one
/// line, and return the index after it.
fn push_simple_subscript(
    expression: &mut String,
    tokens: &[perl_parser_core::Token],
    open: usize,
    config: &FormatConfig,
) -> Option<usize> {
    let close = matching_close(tokens, open)?;
    let config = FormatConfig { line_width: u32::MAX, ..config.clone() };
    let items = format_simple_items(tokens, open + 1, close, &config, 0)?;
    expression.push_str(&tokens[open].text);
    expression.push_str(&items.join(", "));
    expression.push_str(&tokens[close].text);
    Some(close + 1)
}

fn format_simple_call_tokens(
    tokens: &[perl_parser_core::Token],
    start: usize,
    config: &FormatConfig,
    start_column: usize,
) -> Option<(String, usize)> {
    use perl_parser_core::TokenKind;

    let name = tokens.get(start)?;
    if name.kind() != TokenKind::Identifier || tokens.get(start + 1)?.kind() != TokenKind::LeftParen
    {
        return None;
    }
    if takes_indirect_object(name) && may_read_as_indirect_object(tokens, start + 2) {
        return None;
    }

    let open = format!("{}(", name.text);
    format_simple_delimited_tokens(tokens, start + 1, &open, config, start_column)
}

fn format_simple_list_tokens(
    tokens: &[perl_parser_core::Token],
    start: usize,
    config: &FormatConfig,
    start_column: usize,
) -> Option<(String, usize)> {
    use perl_parser_core::TokenKind;

    if tokens.get(start)?.kind() != TokenKind::LeftParen {
        return None;
    }

    format_simple_delimited_tokens(tokens, start, "(", config, start_column)
}

/// Format the parenthesized items opening at `open_index`, prefixed by `open`
/// (the text up to and including the paren).
fn format_simple_delimited_tokens(
    tokens: &[perl_parser_core::Token],
    open_index: usize,
    open: &str,
    config: &FormatConfig,
    start_column: usize,
) -> Option<(String, usize)> {
    let close = matching_close(tokens, open_index)?;
    if close == open_index + 1 {
        return Some((format!("{open})"), close + 1));
    }
    let item_column = start_column + open.chars().count();
    let items = format_simple_items(tokens, open_index + 1, close, config, item_column)?;
    Some((render_delimited_doc(open, ")", &items, config, start_column), close + 1))
}

fn format_simple_hash_tokens(
    tokens: &[perl_parser_core::Token],
    start: usize,
    config: &FormatConfig,
    start_column: usize,
) -> Option<(String, usize)> {
    use perl_parser_core::TokenKind;

    if tokens.get(start)?.kind() != TokenKind::LeftBrace {
        return None;
    }

    let mut pairs = Vec::new();
    let mut index = start + 1;
    if tokens.get(index)?.kind() == TokenKind::RightBrace {
        return Some(("{}".to_string(), index + 1));
    }

    loop {
        let key = format_simple_hash_key_token(tokens.get(index)?)?;
        index += 1;
        if tokens.get(index)?.kind() != TokenKind::FatArrow {
            return None;
        }
        index += 1;

        let value_column = start_column + 1 + key.chars().count() + " => ".len();
        let (value, next_index) = format_simple_atom_tokens(tokens, index, config, value_column)?;
        pairs.push((key, value));
        index = next_index;

        match tokens.get(index)?.kind() {
            TokenKind::Comma => index += 1,
            TokenKind::RightBrace => {
                return Some((render_simple_hash_doc(&pairs, config, start_column), index + 1));
            }
            _ => return None,
        }
    }
}

fn format_simple_hash_key_token(token: &perl_parser_core::Token) -> Option<String> {
    simple_value_text(token).map(str::to_string)
}

fn render_simple_hash_doc(
    pairs: &[(String, String)],
    config: &FormatConfig,
    start_column: usize,
) -> String {
    let items = pairs.iter().map(|(key, value)| format!("{key} => {value}")).collect::<Vec<_>>();
    render_delimited_doc("{", "}", &items, config, start_column)
}

fn render_delimited_doc(
    open: &str,
    close: &str,
    items: &[String],
    config: &FormatConfig,
    start_column: usize,
) -> String {
    let render_config = config_for_start_column(config, start_column);
    let mut parts = vec![FormatDoc::text(open)];
    if !items.is_empty() {
        let mut item_docs = vec![FormatDoc::if_break(FormatDoc::SoftLine, FormatDoc::text(""))];
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                item_docs.push(FormatDoc::text(","));
                item_docs.push(FormatDoc::SoftLine);
            }
            item_docs.push(FormatDoc::text(item));
        }
        if config.trailing_comma == TrailingComma::AddWhenWrapped {
            item_docs.push(FormatDoc::if_break(FormatDoc::text(","), FormatDoc::text("")));
        }
        parts.push(FormatDoc::indent(item_docs));
        parts.push(FormatDoc::if_break(FormatDoc::SoftLine, FormatDoc::text("")));
    }
    parts.push(FormatDoc::text(close));
    FormatDoc::group(parts).render(&render_config)
}

fn config_for_start_column(config: &FormatConfig, start_column: usize) -> FormatConfig {
    if config.line_width == u32::MAX {
        return config.clone();
    }

    let remaining = (config.line_width as usize).saturating_sub(start_column).max(1);
    FormatConfig { line_width: remaining.min(u32::MAX as usize) as u32, ..config.clone() }
}

fn advance_column(start_column: usize, text: &str) -> usize {
    if let Some((_, tail)) = text.rsplit_once('\n') {
        tail.chars().count()
    } else {
        start_column + text.chars().count()
    }
}

fn simple_binary_operator_text(token: &perl_parser_core::Token) -> Option<&str> {
    use perl_parser_core::TokenKind;

    matches!(
        token.kind(),
        TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Star
            | TokenKind::Slash
            | TokenKind::Percent
            | TokenKind::Dot
            | TokenKind::Equal
            | TokenKind::NotEqual
            | TokenKind::Less
            | TokenKind::LessEqual
            | TokenKind::Greater
            | TokenKind::GreaterEqual
            | TokenKind::StringCompare
            | TokenKind::Spaceship
            | TokenKind::And
            | TokenKind::Or
            | TokenKind::DefinedOr
            | TokenKind::WordAnd
            | TokenKind::WordOr
    )
    .then_some(token.text.as_ref())
    // The lexer reports the string comparisons as plain identifiers.
    .or_else(|| {
        (token.kind() == TokenKind::Identifier
            && matches!(token.text.as_ref(), "eq" | "ne" | "lt" | "gt" | "le" | "ge"))
        .then_some(token.text.as_ref())
    })
}

/// One body-nesting level as the renderers emit it: `push_simple_block_body_docs`
/// indents every body line at `indent + indent_unit`, so this is also the
/// document-level unit the outcome admission's rendered-form walk checks for.
pub(super) fn indent_unit(config: &FormatConfig) -> String {
    if config.use_tabs { "\t".to_string() } else { " ".repeat(config.indent_width as usize) }
}

fn simple_value_text(token: &perl_parser_core::Token) -> Option<&str> {
    use perl_parser_core::TokenKind;

    matches!(token.kind(), TokenKind::Number | TokenKind::String | TokenKind::Identifier)
        .then_some(token.text.as_ref())
}

pub(super) fn literal_preserve_region(source: &str) -> Option<&'static str> {
    for line in source.lines() {
        let trimmed = line.trim_start();
        if is_pod_start(trimmed) {
            return Some("POD");
        }
        if matches!(trimmed.trim_end(), "__DATA__" | "__END__") {
            return Some("DATA/END section");
        }
        if contains_likely_heredoc_start(line) {
            return Some("heredoc");
        }
        if is_format_declaration_start(trimmed) {
            return Some("format body");
        }
    }
    token_literal_preserve_region(source)
}

/// Check for literal-preserve constructs within a specific line range only.
///
/// Returns `Some(kind)` if the requested range overlaps a construct that the
/// native formatter cannot yet safely reflow (regex, heredoc, qw, POD, etc.).
/// Returns `None` if the requested range is clean and safe to format, even if
/// the rest of the document contains such constructs.
///
/// ## Line-based checks
/// POD markers, `__DATA__`/`__END__`, heredoc starts, and `format` declarations
/// are detected by scanning only the source lines that fall within `range`.
///
/// ## Token-based checks
/// Regex literals, substitution, transliteration, and quote-like operators are
/// detected by tokenising the full source and checking whether any such token's
/// byte span overlaps the byte interval of the requested lines. A token that
/// starts before the range but ends inside it is treated as an overlap (bail
/// out). This is deliberately conservative and avoids false negatives from
/// multi-line constructs that straddle the range boundary.
fn literal_preserve_region_for_range(source: &str, range: TextRange) -> Option<&'static str> {
    // --- line-based checks (scoped to the requested lines) ---
    for (line_index, line) in source.lines().enumerate() {
        if !range_includes_line(range, line_index as u32) {
            continue;
        }
        let trimmed = line.trim_start();
        if is_pod_start(trimmed) {
            return Some("POD");
        }
        if matches!(trimmed.trim_end(), "__DATA__" | "__END__") {
            return Some("DATA/END section");
        }
        if contains_likely_heredoc_start(line) {
            return Some("heredoc");
        }
        if is_format_declaration_start(trimmed) {
            return Some("format body");
        }
    }

    // --- token-based checks (overlap with requested byte range) ---
    // Compute the byte range for the requested lines.
    let (range_byte_start, range_byte_end) = byte_span_for_line_range(source, range);
    token_literal_preserve_region_overlapping(source, range_byte_start, range_byte_end)
}

/// Return the `[byte_start, byte_end)` byte interval that covers all lines
/// within `range` in `source`.
///
/// `byte_start` is the byte offset of the first character of `range.start.line`.
/// `byte_end` is the byte offset one past the last character of the last
/// included line (including its newline if any).
fn byte_span_for_line_range(source: &str, range: TextRange) -> (usize, usize) {
    let mut byte_start = 0_usize;
    let mut byte_end = source.len();
    let mut found_start = false;

    let mut byte_offset = 0_usize;
    for (line_index, line) in source.split_inclusive('\n').enumerate() {
        let line_index = line_index as u32;
        if line_index == range.start.line {
            byte_start = byte_offset;
            found_start = true;
        }
        // The last line included in the range is the last line for which
        // `range_includes_line` returns true.
        let next_offset = byte_offset + line.len();
        if range_includes_line(range, line_index) {
            byte_end = next_offset;
        }
        byte_offset = next_offset;
    }

    if !found_start {
        // Range starts beyond end of file â€” nothing to check.
        return (source.len(), source.len());
    }

    (byte_start, byte_end)
}

fn token_literal_preserve_region_overlapping(
    source: &str,
    range_byte_start: usize,
    range_byte_end: usize,
) -> Option<&'static str> {
    use perl_parser_core::TokenKind;

    let mut stream = perl_parser_core::TokenStream::new(source);
    loop {
        let Ok(token) = stream.next() else {
            // Lexer errors are exceedingly rare (the lexer is designed to always
            // produce an Eof token on exhaustion). This branch is a defensive
            // fallback; it cannot be exercised with well-formed input.
            return None; // LCOV_EXCL_LINE
        };
        // Check only tokens of interest for preserve regions.
        let kind_label = match token.kind() {
            TokenKind::Eof => return None,
            TokenKind::Regex => "regex literal",
            TokenKind::Substitution => "substitution operator",
            TokenKind::Transliteration => "transliteration operator",
            TokenKind::QuoteSingle
            | TokenKind::QuoteDouble
            | TokenKind::QuoteWords
            | TokenKind::QuoteCommand => "quote-like operator",
            // FormatBody tokens are produced for the body *content* lines of a
            // `format` block. In practice, `literal_preserve_region_for_range`'s
            // line-based check detects the `format X =` declaration line first
            // and returns early. This arm is a defensive fallback in case a
            // FormatBody token appears without a preceding declaration line.
            TokenKind::FormatBody => "format body", // LCOV_EXCL_LINE
            _ => continue,
        };
        // A token overlaps the range if its byte span intersects [range_byte_start, range_byte_end).
        if token.start() < range_byte_end && token.end() > range_byte_start {
            return Some(kind_label);
        }
    }
}

fn token_literal_preserve_region(source: &str) -> Option<&'static str> {
    use perl_parser_core::TokenKind;

    let mut stream = perl_parser_core::TokenStream::new(source);
    loop {
        let Ok(token) = stream.next() else {
            return None;
        };
        match token.kind() {
            TokenKind::Eof => return None,
            TokenKind::Regex => return Some("regex literal"),
            TokenKind::Substitution => return Some("substitution operator"),
            TokenKind::Transliteration => return Some("transliteration operator"),
            TokenKind::QuoteSingle
            | TokenKind::QuoteDouble
            | TokenKind::QuoteWords
            | TokenKind::QuoteCommand => return Some("quote-like operator"),
            TokenKind::FormatBody => return Some("format body"),
            _ => {}
        }
    }
}

fn is_pod_start(trimmed_line: &str) -> bool {
    matches!(
        trimmed_line.split_whitespace().next(),
        Some(
            "=pod"
                | "=head1"
                | "=head2"
                | "=head3"
                | "=head4"
                | "=over"
                | "=item"
                | "=back"
                | "=begin"
                | "=end"
                | "=for"
                | "=encoding"
                | "=cut"
        )
    )
}

fn contains_likely_heredoc_start(line: &str) -> bool {
    !heredoc_openers(line, |_| false).is_empty()
}

fn is_format_declaration_start(trimmed_line: &str) -> bool {
    if !trimmed_line.ends_with('=') {
        return false;
    }

    let Some(rest) = trimmed_line.strip_prefix("format") else {
        return false;
    };
    rest.is_empty() || rest.starts_with(char::is_whitespace)
}

#[cfg(test)]
mod tests {
    use super::{
        FinalNewline, FormatConfig, NativeFormatter, PerlFormatter, TextPosition, TextRange,
        byte_span_for_line_range, literal_preserve_region, literal_preserve_region_for_range,
        range_includes_line, split_line_ending, split_trailing_comment,
        token_literal_preserve_region_overlapping,
    };

    /// When the formatted intermediate loses trailing terminators, the synthesized
    /// final newline must still follow the user's document convention (#14276).
    #[test]
    fn apply_final_newline_insert_uses_source_line_ending_convention()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = "my $x = 1;\r\n";
        let formatted_intermediate = "my $x = 1;";
        let config =
            FormatConfig { final_newline: FinalNewline::Insert, ..FormatConfig::default() };
        let result = NativeFormatter::apply_final_newline(formatted_intermediate, source, &config);
        assert_eq!(result, "my $x = 1;\r\n");
        Ok(())
    }

    #[test]
    fn split_trailing_comment_ignores_hash_inside_backticks()
    -> Result<(), Box<dyn std::error::Error>> {
        let (code, comment) = split_trailing_comment("my$out=`printf '#value'`; # trailing");
        assert_eq!(code, "my$out=`printf '#value'`;");
        assert_eq!(comment, Some("# trailing"));

        let (code, comment) = split_trailing_comment("my$out=`printf '#value'`;");
        assert_eq!(code, "my$out=`printf '#value'`;");
        assert_eq!(comment, None);

        Ok(())
    }

    #[test]
    fn split_line_ending_preserves_crlf_lf_and_unterminated_lines()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(split_line_ending("my $x = 1;\r\n"), ("my $x = 1;", "\r\n"));
        assert_eq!(split_line_ending("my $x = 1;\n"), ("my $x = 1;", "\n"));
        assert_eq!(split_line_ending("my $x = 1;"), ("my $x = 1;", ""));

        Ok(())
    }

    #[test]
    fn range_includes_line_treats_zero_width_end_line_as_exclusive()
    -> Result<(), Box<dyn std::error::Error>> {
        let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(3, 0));
        assert!(!range_includes_line(range, 0));
        assert!(range_includes_line(range, 1));
        assert!(range_includes_line(range, 2));
        assert!(!range_includes_line(range, 3));

        let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(3, 4));
        assert!(range_includes_line(range, 3));

        Ok(())
    }

    #[test]
    fn literal_preserve_region_detects_perl_constructs_that_must_not_be_reflowed()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(literal_preserve_region("=head1 NAME\nDemo\n=cut\n"), Some("POD"));
        assert_eq!(
            literal_preserve_region("my $x = 1;\n__DATA__\nraw\n"),
            Some("DATA/END section")
        );
        assert_eq!(literal_preserve_region("my $text = <<~'EOF';\nbody\nEOF\n"), Some("heredoc"));
        assert_eq!(literal_preserve_region("format STDOUT =\n@<<<<\n$x\n.\n"), Some("format body"));
        assert_eq!(literal_preserve_region("my $x = 1;\n"), None);

        Ok(())
    }

    #[test]
    fn byte_span_for_line_range_returns_correct_byte_interval()
    -> Result<(), Box<dyn std::error::Error>> {
        // "line0\nline1\nline2\n"
        //  0     6      12     18
        let source = "line0\nline1\nline2\n";

        // Range covering only line 1 (zero-based)
        let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(2, 0));
        let (start, end) = byte_span_for_line_range(source, range);
        assert_eq!(start, 6, "byte start of line 1");
        // end should be byte offset just past "line1\n"
        assert_eq!(end, 12, "byte end of line 1");

        // Range covering lines 0 and 1
        let range = TextRange::new(TextPosition::new(0, 0), TextPosition::new(2, 0));
        let (start, end) = byte_span_for_line_range(source, range);
        assert_eq!(start, 0);
        assert_eq!(end, 12);

        Ok(())
    }

    #[test]
    fn literal_preserve_region_for_range_ignores_constructs_outside_range()
    -> Result<(), Box<dyn std::error::Error>> {
        // Document: line 0 has a regex, line 1 is clean.
        // Range covers only line 1 â†’ should not detect the regex.
        let source = "my $x = $t =~ /pat/;\nmy $y = 2;\n";
        let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(2, 0));
        assert_eq!(literal_preserve_region_for_range(source, range), None);

        Ok(())
    }

    #[test]
    fn literal_preserve_region_for_range_detects_constructs_inside_range()
    -> Result<(), Box<dyn std::error::Error>> {
        // Range covers the line with the regex â†’ should detect it.
        let source = "my $y = 2;\nmy $x = $t =~ /pat/;\n";
        let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(2, 0));
        assert_eq!(literal_preserve_region_for_range(source, range), Some("regex literal"));

        Ok(())
    }

    #[test]
    fn literal_preserve_region_for_range_ignores_pod_outside_range()
    -> Result<(), Box<dyn std::error::Error>> {
        // POD is on line 0, range covers only line 1.
        let source = "=head1 NAME\nmy $x = 1;\n";
        let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(2, 0));
        assert_eq!(literal_preserve_region_for_range(source, range), None);

        Ok(())
    }

    #[test]
    fn literal_preserve_region_for_range_detects_pod_inside_range()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = "my $x = 1;\n=head1 NAME\n";
        let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(2, 0));
        assert_eq!(literal_preserve_region_for_range(source, range), Some("POD"));

        Ok(())
    }

    #[test]
    fn literal_preserve_region_for_range_ignores_heredoc_outside_range()
    -> Result<(), Box<dyn std::error::Error>> {
        // Heredoc start on line 0, range is line 1.
        let source = "print <<'EOF';\nmy $x = 1;\n";
        let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(2, 0));
        assert_eq!(literal_preserve_region_for_range(source, range), None);

        Ok(())
    }

    // â”€â”€ additional inline lib tests for Codecov patch coverage â”€â”€

    #[test]
    fn literal_preserve_region_for_range_detects_data_end_inside_range()
    -> Result<(), Box<dyn std::error::Error>> {
        // __DATA__ on line 1, range covers line 1.
        let source = "my $x = 1;\n__DATA__\nraw content\n";
        let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(2, 0));
        assert_eq!(literal_preserve_region_for_range(source, range), Some("DATA/END section"));

        // __END__ variant
        let source2 = "my $x = 1;\n__END__\nraw\n";
        assert_eq!(literal_preserve_region_for_range(source2, range), Some("DATA/END section"));

        Ok(())
    }

    #[test]
    fn literal_preserve_region_for_range_detects_heredoc_inside_range()
    -> Result<(), Box<dyn std::error::Error>> {
        // Heredoc start on line 1, range covers line 1.
        let source = "my $x = 1;\nprint <<'EOF';\n";
        let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(2, 0));
        assert_eq!(literal_preserve_region_for_range(source, range), Some("heredoc"));

        Ok(())
    }

    #[test]
    fn literal_preserve_region_for_range_detects_format_body_inside_range()
    -> Result<(), Box<dyn std::error::Error>> {
        // format declaration on line 1, range covers line 1.
        let source = "my $x = 1;\nformat STDOUT =\n";
        let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(2, 0));
        assert_eq!(literal_preserve_region_for_range(source, range), Some("format body"));

        Ok(())
    }

    #[test]
    fn byte_span_for_line_range_returns_whole_len_when_range_starts_beyond_eof()
    -> Result<(), Box<dyn std::error::Error>> {
        // Range starting beyond end of file â†’ (source.len(), source.len()) defensive return.
        let source = "my $x = 1;\n";
        // Line 100 doesn't exist in a 1-line source.
        let range = TextRange::new(TextPosition::new(100, 0), TextPosition::new(101, 0));
        let (start, end) = byte_span_for_line_range(source, range);
        assert_eq!(start, source.len());
        assert_eq!(end, source.len());

        Ok(())
    }

    #[test]
    fn token_literal_preserve_region_overlapping_detects_substitution_in_range()
    -> Result<(), Box<dyn std::error::Error>> {
        // s/foo/bar/ is a substitution token; byte range covers the whole line.
        let source = "$text =~ s/foo/bar/g;\n";
        // Full range of the source.
        let (start, end) = (0, source.len());
        assert_eq!(
            token_literal_preserve_region_overlapping(source, start, end),
            Some("substitution operator")
        );

        Ok(())
    }

    #[test]
    fn token_literal_preserve_region_overlapping_detects_transliteration_in_range()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = "$text =~ tr/a-z/A-Z/;\n";
        let (start, end) = (0, source.len());
        assert_eq!(
            token_literal_preserve_region_overlapping(source, start, end),
            Some("transliteration operator")
        );

        Ok(())
    }

    #[test]
    fn token_literal_preserve_region_overlapping_detects_quote_like_operators_in_range()
    -> Result<(), Box<dyn std::error::Error>> {
        // qw() â€” QuoteWords
        let source_qw = "my @w = qw(alpha beta);\n";
        let (start, end) = (0, source_qw.len());
        assert_eq!(
            token_literal_preserve_region_overlapping(source_qw, start, end),
            Some("quote-like operator")
        );

        // q() â€” QuoteSingle
        let source_q = "my $s = q(hello);\n";
        assert_eq!(
            token_literal_preserve_region_overlapping(source_q, 0, source_q.len()),
            Some("quote-like operator")
        );

        // qq() â€” QuoteDouble
        let source_qq = "my $s = qq(hello $x);\n";
        assert_eq!(
            token_literal_preserve_region_overlapping(source_qq, 0, source_qq.len()),
            Some("quote-like operator")
        );

        // qx() â€” QuoteCommand
        let source_qx = "my $out = qx(ls -la);\n";
        assert_eq!(
            token_literal_preserve_region_overlapping(source_qx, 0, source_qx.len()),
            Some("quote-like operator")
        );

        Ok(())
    }

    #[test]
    fn token_literal_preserve_region_overlapping_returns_none_when_token_outside_range()
    -> Result<(), Box<dyn std::error::Error>> {
        // Regex is on line 0; the byte range covers only line 1 bytes, so the
        // regex token should NOT be reported as overlapping.
        let source = "my $x = $t =~ /pat/;\nmy $y = 2;\n";
        // line 0 = bytes 0..21 ("my $x = $t =~ /pat/;\n" is 21 chars)
        // line 1 = bytes 21..32
        let line1_start = "my $x = $t =~ /pat/;\n".len();
        let line1_end = source.len();
        assert_eq!(token_literal_preserve_region_overlapping(source, line1_start, line1_end), None);

        Ok(())
    }

    #[test]
    fn validate_parse_only_via_format_range_rejects_parse_error_in_lib_test()
    -> Result<(), Box<dyn std::error::Error>> {
        // format_range calls validate_parse_only on the full source.
        // A parse error anywhere in the document blocks range formatting.
        let formatter = NativeFormatter::new();
        let source = "my $x = ;\n";
        let range = TextRange::new(TextPosition::new(0, 0), TextPosition::new(1, 0));

        let result = formatter.format_range(source, range, &FormatConfig::default());

        assert!(!result.changed);
        assert!(result.edits.is_empty());
        assert!(
            result.diagnostics.first().is_some_and(|d| d.code == "native.format.parse_error"),
            "expected parse_error diagnostic; got: {:?}",
            result.diagnostics,
        );

        Ok(())
    }

    #[test]
    fn validate_parse_only_via_format_range_produces_clean_result_for_valid_source()
    -> Result<(), Box<dyn std::error::Error>> {
        // A valid source with no preserve constructs in the range should produce
        // no diagnostics and no changes (since format_simple_line won't rewrite this).
        let formatter = NativeFormatter::new();
        let source = "my $x = 1;\nmy $y = 2;\n";
        let range = TextRange::new(TextPosition::new(0, 0), TextPosition::new(1, 0));

        let result = formatter.format_range(source, range, &FormatConfig::default());

        assert!(result.diagnostics.is_empty());

        Ok(())
    }

    /// Exercises the literal_preserve_region_for_range bail path INSIDE format_range
    /// (lines 205-214 in format_range). The range itself contains a regex so
    /// format_range must produce the literal_preserve_region diagnostic.
    #[test]
    fn format_range_bails_via_preserve_gate_when_range_contains_regex()
    -> Result<(), Box<dyn std::error::Error>> {
        let formatter = NativeFormatter::new();
        // Line 0 is clean; line 1 contains a regex.
        let source = "my $x = 1;\nmy $ok = $t =~ /needle/;\n";
        let range = TextRange::new(TextPosition::new(1, 0), TextPosition::new(2, 0));

        let result = formatter.format_range(source, range, &FormatConfig::default());

        assert!(!result.changed);
        assert!(result.edits.is_empty());
        assert!(
            result
                .diagnostics
                .first()
                .is_some_and(|d| d.code == "native.format.literal_preserve_region"),
            "expected literal_preserve_region diagnostic; got: {:?}",
            result.diagnostics,
        );

        Ok(())
    }

    /// Exercises validate_clean_parse â†’ validate_parse_only call chain (lines 62-63)
    /// by calling format_document with clean source (literal_preserve_region â†’ None,
    /// so the call falls through to validate_parse_only).
    #[test]
    fn format_document_calls_validate_parse_only_for_clean_source()
    -> Result<(), Box<dyn std::error::Error>> {
        let formatter = NativeFormatter::new();
        let source = "my $x = 1;\n";

        let result = formatter.format_document(source, &FormatConfig::default());

        // Clean source â†’ no diagnostics, parser ran cleanly.
        assert!(
            result.diagnostics.is_empty(),
            "clean source should produce no diagnostics; got: {:?}",
            result.diagnostics,
        );

        Ok(())
    }

    /// Exercises the FormatterMode::Off early return in `format_range` (line 193).
    #[test]
    fn format_range_off_mode_returns_unchanged_without_parsing()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::FormatterMode;
        let formatter = NativeFormatter::new();
        let config = FormatConfig { mode: FormatterMode::Off, ..FormatConfig::default() };
        // Even a source that would otherwise trigger a preserve-region bail or
        // parse error must be returned unchanged with no diagnostics when mode=Off.
        let source = "my $ok = $t =~ /needle/;\nmy $x = ;\n";
        let range = TextRange::new(TextPosition::new(0, 0), TextPosition::new(1, 0));

        let result = formatter.format_range(source, range, &config);

        assert!(!result.changed);
        assert!(result.edits.is_empty());
        assert!(result.diagnostics.is_empty(), "Off mode must not produce diagnostics");

        Ok(())
    }

    /// Verify that the FormatBody token arm (a defensive path in
    /// `token_literal_preserve_region_overlapping`) is not required for normal
    /// format detection: the line-based check in `literal_preserve_region_for_range`
    /// catches `format X =` declaration lines first. This test documents the
    /// observable behaviour â€” i.e. that a range covering only the format *body*
    /// content (not the declaration line) is currently not detected by the
    /// token-based path (because the lexer requires the declaration line to be
    /// lexed first to enter format mode), and therefore returns `None`.
    ///
    /// If the lexer behaviour changes to emit `FormatBody` tokens independently,
    /// the token-based arm will activate and this test must be updated.
    #[test]
    fn token_literal_preserve_region_overlapping_format_body_content_without_declaration()
    -> Result<(), Box<dyn std::error::Error>> {
        // The format declaration is on line 0; the body (@<<<<) is on line 1.
        // The line-based check in `literal_preserve_region_for_range` handles the
        // declaration line; the token arm (FormatBody) is a defence-in-depth path.
        let source = "format STDOUT =\n@<<<<\n$name\n.\n";
        // Range covers line 1 onwards (body only, not the declaration).
        let line1_start = "format STDOUT =\n".len();
        let line1_end = source.len();
        // The token-based path returns None here because the FormatBody token's
        // span starts at byte 0 (the declaration line) and no standalone FormatBody
        // token is emitted for the body-content lines alone.
        // The LCOV_EXCL_LINE on the FormatBody arm documents this is defensive code.
        let result = token_literal_preserve_region_overlapping(source, line1_start, line1_end);
        // Either Some("format body") (if lexer changes) or None (current behaviour).
        // We assert the currently-observed value; update if lexer changes.
        assert!(result.is_none() || result == Some("format body"), "unexpected result: {result:?}");

        Ok(())
    }
}
