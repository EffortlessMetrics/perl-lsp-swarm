//! Debugger output parsing: normalize, infer types, parse stack frames, parse variables.

mod scope_variables;

#[cfg(test)]
use super::stack_frame_re;
use super::{
    CachedVariable, DebugAdapter, HashMap, PerlStackParser, PerlVariableRenderer, RenderedVariable,
    Source, StackFrame, Variable, VariableParser, VariableRenderer, ansi_escape_re,
    is_internal_frame_name_and_path, prompt_re,
};
use crate::parse_origin::{DebuggerOutputOrigin, OriginatedParseInput, ParseIdentity};
use crate::stack::parse_frame_arguments;
use crate::value::PerlValue;

/// One line of perl5db's `T` report.
struct TReportCall {
    /// The called sub with its arguments, or an `eval`/`require` description.
    what: String,
    file: String,
    line: i32,
}

/// Split a `T` report into its calls, innermost first.
///
/// The text of an `eval "..."` may span several lines, so a call ends at its
/// ` called from ` tail rather than at the end of a line. Until then, a line of
/// that text may look like the start of a call.
fn t_report_calls(report: &str) -> Vec<TReportCall> {
    let mut calls = Vec::new();
    let mut open: Option<String> = None;
    for line in report.lines() {
        let start = ["$ = ", "@ = ", ". = "]
            .iter()
            .find_map(|mark| line.trim().strip_prefix(mark))
            .filter(|_| open.as_ref().is_none_or(|text| text.contains(" called from ")));
        let what = match (start, open.take()) {
            (Some(start), _) => start.to_string(),
            (None, Some(previous)) => format!("{previous}\n{line}"),
            (None, None) => continue,
        };
        match split_call_site(&what) {
            Some(call) => calls.push(call),
            None => open = Some(what),
        }
    }
    calls
}

/// Split `SUB(ARGS) called from file 'FILE' line N`.
fn split_call_site(text: &str) -> Option<TReportCall> {
    let (what, site) = text.rsplit_once(" called from file ")?;
    let (file, line) = site.rsplit_once(" line ")?;
    let file = file.strip_prefix(['\'', '`'])?.strip_suffix(['\'', '`'])?;
    let line = line.trim().parse::<i32>().ok().filter(|line| *line > 0)?;
    Some(TReportCall { what: what.to_string(), file: file.to_string(), line })
}

/// Split a called sub into its name and the text between its parentheses.
///
/// perl5db writes an anonymous sub as `main::__ANON__[FILE:LINE](ARGS)`, omits
/// the parentheses for `&sub;`, and cuts a long argument list off with `...`
/// before the closing parenthesis.
fn split_called_sub(what: &str) -> (&str, &str) {
    if what.starts_with("require ") {
        return (what, "");
    }
    let name_end = what.find(['(', '[']).unwrap_or(what.len());
    let (name, rest) = what.split_at(name_end);
    let arguments = match rest.strip_prefix('[') {
        Some(definition) => definition.split_once("](").map_or("", |(_, arguments)| arguments),
        None => rest.strip_prefix('(').unwrap_or(rest),
    };
    (name.trim_end(), arguments.strip_suffix(')').unwrap_or(arguments))
}

fn call_stack_frame(id: i32, name: &str, (path, line): (String, i32)) -> StackFrame {
    let file_name =
        std::path::Path::new(&path).file_name().and_then(|n| n.to_str()).map(ToString::to_string);
    StackFrame {
        id,
        name: name.to_string(),
        source: Source { name: file_name, path, source_reference: None },
        line,
        column: 1,
        end_line: None,
        end_column: None,
    }
}

impl DebugAdapter {
    /// Normalize debugger output lines for deterministic parsing by:
    /// - removing ANSI escape sequences
    /// - stripping all debugger prompt prefixes (e.g. `DB<1>`, `DB<2>`)
    ///
    /// A single output line from `perl -d` may contain multiple consecutive
    /// prompt tokens when the debugger processes several commands between stops
    /// (e.g. `  DB<1>   DB<2> main::(/path/file.pl:5):`). All prompts must
    /// be stripped so that the context pattern can match the tail of the line.
    pub(super) fn normalize_debugger_output_line(line: &str) -> String {
        let normalized = if let Some(re) = ansi_escape_re() {
            re.replace_all(line, "").into_owned()
        } else {
            line.to_string()
        };

        // Strip all occurrences of DB<N> prompt tokens from the line.
        let mut remaining = normalized.as_str();
        while let Some(prompt_start) = remaining.find("DB<")
            && let Some(prompt_end) = remaining[prompt_start..].find('>')
        {
            let content_start = prompt_start + prompt_end + 1;
            remaining = &remaining[content_start..];
        }

        remaining.trim().to_string()
    }

    /// Normalize one debugger output line for `x`-dump parsing.
    ///
    /// Like [`Self::normalize_debugger_output_line`] it strips ANSI escapes
    /// and `DB<N>` prompt tokens, but it preserves leading indentation: indent
    /// depth is the only signal separating a dump's top-level elements from
    /// the nested referent contents indented beneath them. Prompt tokens only
    /// ever prefix the top-level dump line, so a prompted line loses its
    /// remaining leading whitespace with them.
    pub(super) fn normalize_x_dump_line(line: &str) -> String {
        let mut normalized = if let Some(re) = ansi_escape_re() {
            re.replace_all(line, "").into_owned()
        } else {
            line.to_string()
        };

        let mut had_prompt = false;
        while let Some(prompt_start) = normalized.find("DB<")
            && let Some(prompt_end) = normalized[prompt_start..].find('>')
        {
            had_prompt = true;
            let content_start = prompt_start + prompt_end + 1;
            normalized = normalized[content_start..].to_string();
        }
        if had_prompt {
            normalized = normalized.trim_start().to_string();
        }

        normalized.trim_end().to_string()
    }

    /// Decompose one normalized `x`-dump line into `(indent, ordinal, payload)`.
    ///
    /// perl5db renders array/list elements as `<ordinal><two spaces><payload>`
    /// and nested hash entries as `<indent>'key' => payload`. Returns `None`
    /// for any other line shape so callers can reject non-dump output.
    fn x_dump_line_parts(text: &str) -> Option<(usize, Option<u64>, String)> {
        let indent = text.len() - text.trim_start_matches(' ').len();
        let rest = &text[indent..];

        if let Some(payload) = rest.strip_prefix('\'').and_then(|after_open| {
            let close = after_open.find('\'')?;
            after_open[close + 1..].strip_prefix(" => ")
        }) {
            return Some((indent, None, payload.to_string()));
        }

        let digits_end = rest.find(|character: char| !character.is_ascii_digit())?;
        if digits_end == 0 || !rest[digits_end..].starts_with("  ") {
            return None;
        }
        let ordinal = rest[..digits_end].parse::<u64>().ok()?;
        Some((indent, Some(ordinal), rest[digits_end + 2..].to_string()))
    }

    /// Reshape perl5db `x`-command dump lines into the single logical value
    /// text the evaluate response should present, with a coarse type name.
    ///
    /// perl5db's `x` renders its result as a numbered dump: one
    /// `<ordinal><two spaces><payload>` line per top-level element, with a
    /// nested referent's contents on indented follow-up lines. Presenting
    /// those lines verbatim made every scalar evaluate to an ordinal-prefixed
    /// string (`0  5` for `$a + $b`) and multi-element dumps collapse to their
    /// final dump line (`2  3` for `(1, 2, 3)`) (#17244).
    ///
    /// The reshape handles the unambiguous dump shape: a single element keeps
    /// its exact perl5db payload (`5`, `'hello'`, `undef`), and a flat
    /// multi-element dump joins as a parenthesized list (`(1, 2, 3)`).
    ///
    /// Framed input arrives through `normalize_debugger_output_line`, which
    /// trims indentation, so a dump containing nested referent contents is
    /// structurally indistinguishable from a flat dump of the same line
    /// sequence (`x [1, 2]` and `x ([1], [2])` frame identically up to their
    /// ambiguous tail). A multi-line string value is equally ambiguous:
    /// perl5db prints embedded newlines literally, so the payload's
    /// continuation lines arrive looking exactly like further dump elements
    /// (`0  'foo` / `1  bar'`). Rather than guess and fabricate a value, the
    /// reshape accepts only dumps whose every line is a strictly sequential
    /// top-level ordinal (`0, 1, 2, …`) at indent zero whose payload closes
    /// every quote it opens; any other shape declines, and the generic
    /// evaluate parse paths keep handling the output exactly as before
    /// (#5086 keeps address-preserving reference rendering a follow-up).
    pub(super) fn parse_evaluate_result_from_x_dump(lines: &[String]) -> Option<(String, String)> {
        let mut top_level: Vec<String> = Vec::new();
        for line in lines {
            let normalized = Self::normalize_x_dump_line(line);
            if normalized.trim().is_empty() {
                continue;
            }
            let (indent, ordinal, payload) = Self::x_dump_line_parts(&normalized)?;
            // A dump with nested (indented) referent contents or hash entries
            // is not unambiguously reshapable once trimmed; decline it whole.
            if indent > 0 || ordinal != Some(top_level.len() as u64) {
                return None;
            }
            // Evaluate dumps strings in the dumper's `"` mode, where every
            // control character is escaped, so a complete `"..."` payload is
            // one whole string. It is shown the way the dumper's default mode
            // showed it, except that a newline, tab or CR is now written as
            // `\n`, `\t`, `\r` instead of breaking the line (#19900).
            if payload.starts_with('"') {
                top_level.push(Self::display_dumpvar_double_quoted(&payload)?);
                continue;
            }
            // An odd number of unescaped quotes means the payload's string
            // continues on the next output line; the following lines would
            // be continuations masquerading as further elements. An escaped
            // apostrophe (it\'s) does not open a continuation.
            if Self::unescaped_single_quote_count(&payload) % 2 == 1 {
                return None;
            }
            top_level.push(payload);
        }

        match top_level.len() {
            0 => None,
            1 => {
                let payload = &top_level[0];
                Some((payload.clone(), Self::infer_debugger_value_type(payload)))
            }
            _ => Some((format!("({})", top_level.join(", ")), "array".to_string())),
        }
    }

    /// Decode one complete `"..."` string written by perl5db's dumper in its
    /// double-quote mode: `\\`, `\"`, `\$`, `\@`, `\e`, `\cX` (control
    /// character X^64, `\c?` for DEL) and `\x{HHHH}` (code points above 255).
    /// Returns `None` for anything else, including a payload that does not
    /// end at its closing quote, so a cut or unknown string is never guessed.
    pub(super) fn decode_dumpvar_double_quoted(payload: &str) -> Option<String> {
        let body = payload.strip_prefix('"')?;
        let mut out = String::new();
        let mut chars = body.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '"' => return chars.next().is_none().then_some(out),
                '\\' => match chars.next()? {
                    c @ ('\\' | '"' | '$' | '@') => out.push(c),
                    'e' => out.push('\u{1b}'),
                    'c' => match chars.next()? {
                        '?' => out.push('\u{7f}'),
                        '\\' => {
                            if chars.next()? != '\\' {
                                return None;
                            }
                            out.push('\u{1c}');
                        }
                        c if ('@'..='_').contains(&c) => {
                            out.push(char::from_u32(u32::from(c) ^ 64)?);
                        }
                        _ => return None,
                    },
                    'x' => {
                        if chars.next()? != '{' {
                            return None;
                        }
                        let hex: String = chars.by_ref().take_while(|c| *c != '}').collect();
                        out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                    }
                    _ => return None,
                },
                c => out.push(c),
            }
        }
        None
    }

    /// Display text for a dumper `"..."` payload. A string with no control
    /// character keeps the single-quoted form perl5db's default mode gives
    /// (`'it\'s'`). Otherwise it stays double-quoted, with `\n`, `\t`, `\r`,
    /// `\e` and `\cX` for controls and `\$`/`\@` escaped, so the text is a
    /// Perl literal for the same string.
    pub(super) fn display_dumpvar_double_quoted(payload: &str) -> Option<String> {
        let value = Self::decode_dumpvar_double_quoted(payload)?;
        let wide = |c: char, out: &mut String| {
            // The reader already replaced a byte it could not decode with
            // U+FFFD; writing that as an escape would claim it is the value.
            if u32::from(c) > 255 && c != char::REPLACEMENT_CHARACTER {
                out.push_str(&format!("\\x{{{:04X}}}", u32::from(c)));
            } else {
                out.push(c);
            }
        };
        let mut out = String::new();
        if !value.chars().any(|c| c.is_control() && u32::from(c) < 0x80) {
            out.push('\'');
            for c in value.chars() {
                if c == '\'' || c == '\\' {
                    out.push('\\');
                }
                wide(c, &mut out);
            }
            out.push('\'');
            return Some(out);
        }
        out.push('"');
        for c in value.chars() {
            match c {
                '"' | '\\' | '$' | '@' => {
                    out.push('\\');
                    out.push(c);
                }
                '\n' => out.push_str("\\n"),
                '\t' => out.push_str("\\t"),
                '\r' => out.push_str("\\r"),
                '\u{1b}' => out.push_str("\\e"),
                '\u{7f}' => out.push_str("\\c?"),
                c if u32::from(c) < 0x20 => {
                    out.push_str("\\c");
                    let escaped = char::from_u32(u32::from(c) ^ 64).unwrap_or('?');
                    if escaped == '\\' {
                        out.push_str("\\\\");
                    } else {
                        out.push(escaped);
                    }
                }
                c => wide(c, &mut out),
            }
        }
        out.push('"');
        Some(out)
    }

    /// Count single quotes that are not escaped: a quote preceded by an
    /// even number of backslashes (including zero) is unescaped.
    fn unescaped_single_quote_count(payload: &str) -> usize {
        let mut count = 0_usize;
        let mut backslashes = 0_usize;
        for ch in payload.chars() {
            match ch {
                '\\' => backslashes += 1,
                '\'' => {
                    if backslashes.is_multiple_of(2) {
                        count += 1;
                    }
                    backslashes = 0;
                }
                _ => backslashes = 0,
            }
        }
        count
    }

    /// Infer a coarse DAP value type from literal-like debugger output.
    pub(super) fn infer_debugger_value_type(text: &str) -> String {
        if text == "undef" {
            "undef".to_string()
        } else if text.parse::<i64>().is_ok() {
            "integer".to_string()
        } else if text.parse::<f64>().is_ok() {
            "number".to_string()
        } else if text.starts_with('[') && text.ends_with(']') {
            "array".to_string()
        } else if text.starts_with('{') && text.ends_with('}') {
            "hash".to_string()
        } else {
            "string".to_string()
        }
    }

    /// Convert microcrate rendered variables into adapter-local protocol values.
    pub(super) fn rendered_to_variable(rendered: RenderedVariable) -> Variable {
        Variable {
            name: rendered.name,
            value: rendered.value,
            type_: rendered.type_name,
            variables_reference: Self::i64_to_i32_saturating(rendered.variables_reference),
            named_variables: rendered.named_variables.map(Self::i64_to_i32_saturating),
            indexed_variables: rendered.indexed_variables.map(Self::i64_to_i32_saturating),
            evaluate_name: rendered.evaluate_name,
        }
    }

    /// Determine if a variable name should appear in a given scope.
    pub(super) fn scope_allows_variable_name(scope_type: i32, name: &str) -> bool {
        match scope_type {
            // Locals
            1 => !name.contains("::"),
            // Package variables from perl5db `V Package` (unqualified names in output)
            2 => !name.is_empty(),
            // Globals/specials
            3 => {
                matches!(name, "$_" | "@ARGV" | "%ENV" | "$!" | "$@" | "$/" | "$|" | "$0" | "$^W")
                    || name.starts_with("$^")
            }
            _ => true,
        }
    }

    /// Convert parsed stack frames from `perl-dap-stack` into local DAP response frames.
    pub(super) fn parse_stack_frames_from_text(
        input: OriginatedParseInput<'_>,
    ) -> (Vec<StackFrame>, HashMap<i32, Vec<String>>) {
        let mut parser = PerlStackParser::new();
        let mut arguments = HashMap::new();
        let frames = parser
            .parse_stack_trace_originated(input)
            .into_iter()
            .map(|frame| {
                let source = frame.source.unwrap_or_default();
                let path = source.path.unwrap_or_else(|| "<unknown>".to_string());
                let name = source.name.or_else(|| {
                    std::path::Path::new(&path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(ToString::to_string)
                });
                let id = Self::i64_to_i32_saturating(frame.id);
                if !frame.arguments.is_empty() {
                    arguments.insert(id, frame.arguments);
                }
                StackFrame {
                    id,
                    name: frame.name,
                    source: Source { name, path, source_reference: None },
                    line: Self::i64_to_i32_saturating(frame.line),
                    column: Self::i64_to_i32_saturating(frame.column),
                    end_line: frame.end_line.map(Self::i64_to_i32_saturating),
                    end_column: frame.end_column.map(Self::i64_to_i32_saturating),
                }
            })
            .collect();
        (frames, arguments)
    }

    /// Filter out internal debugger and historical shim frames from user-visible stack traces.
    pub(super) fn filter_user_visible_frames(frames: Vec<StackFrame>) -> Vec<StackFrame> {
        frames
            .into_iter()
            .filter(|frame| {
                !is_internal_frame_name_and_path(&frame.name, Some(frame.source.path.as_str()))
            })
            .collect()
    }

    /// Build the call stack from perl5db's `T` report.
    ///
    /// Each report line names a sub and where that sub was *called from*, which
    /// is a position inside its caller. The report opens with the debugger's
    /// own `DB::DB` frame, called from the statement the program is suspended
    /// at. So every sub is executing at the position on the line before its
    /// own, and the position on the last line belongs to the main program,
    /// which has no line of its own (#17171, #19877).
    ///
    /// `eval` is not a function call: its line only moves the enclosing frame.
    /// Code inside `eval "..."` has no file to open, so the enclosing frame
    /// stands at the `eval` statement there.
    ///
    /// Returns `None` when the text is not such a report, and an empty list
    /// when the program is suspended outside any sub. The caller already holds
    /// the frame for that case.
    pub(super) fn parse_call_stack_from_t_report(
        input: OriginatedParseInput<'_>,
    ) -> Option<(Vec<StackFrame>, HashMap<i32, Vec<String>>)> {
        let mut calls = t_report_calls(input.text()).into_iter();
        let suspension = calls.next().filter(|call| split_called_sub(&call.what).0 == "DB::DB")?;
        let mut position = (suspension.file, suspension.line);
        // A leading frame inside the debugger's own source carries shim
        // positions, not the user's suspension point.
        if is_internal_frame_name_and_path("", Some(&position.0))
            || position.0.contains("Devel::TSPerlDAP")
        {
            return None;
        }

        let mut frames = Vec::new();
        let mut arguments = HashMap::new();
        for call in calls {
            if call.what.starts_with("eval {") {
                continue;
            }
            let called_from = (call.file, call.line);
            if call.what.starts_with("eval '") {
                position = called_from;
                continue;
            }
            let id = i32::try_from(frames.len()).unwrap_or(i32::MAX);
            let (name, raw_arguments) = split_called_sub(&call.what);
            let values = parse_frame_arguments(raw_arguments);
            if !values.is_empty() {
                arguments.insert(id, values);
            }
            frames.push(call_stack_frame(id, name, position));
            position = called_from;
        }
        if !frames.is_empty() {
            let id = i32::try_from(frames.len()).unwrap_or(i32::MAX);
            frames.push(call_stack_frame(id, "main", position));
        }
        Some((frames, arguments))
    }

    /// Parse variables from debugger output lines using microcrate parser/renderer.
    ///
    /// Rows retain the typed value captured at parse time (see
    /// [`CachedVariable`]); a request's DAP `ValueFormat` is projected from
    /// those typed facts at response time (#9588).
    pub(super) fn parse_scope_variables_from_lines(
        lines: &[String],
        variables_ref: i32,
        start: usize,
        count: usize,
        origin: DebuggerOutputOrigin,
        identity: ParseIdentity,
    ) -> (Vec<CachedVariable>, HashMap<i32, Vec<CachedVariable>>) {
        use crate::debug_adapter::var_ref::{ScopeKind, VariableReference};
        // Decode the scope kind from the variablesReference using the codec.
        // scope_variables::parse_assignments still expects i32 discriminant (1/2/3).
        // Invalid (non-Scope or None) refs return empty results — no crash.
        let scope_type = match VariableReference::decode(variables_ref) {
            Some(VariableReference::Scope { kind, .. }) => match kind {
                ScopeKind::Locals => 1_i32,
                ScopeKind::Package => 2_i32,
                ScopeKind::Globals => 3_i32,
                ScopeKind::Arguments => return (Vec::new(), HashMap::new()),
            },
            _ => return (Vec::new(), HashMap::new()),
        };
        let parsed = scope_variables::parse_assignments(lines, scope_type, origin, identity);
        let page = scope_variables::sort_and_paginate(parsed, start, count);

        let mut top_level = Vec::with_capacity(page.len());
        let mut child_cache = HashMap::new();
        for (idx, (name, value)) in page.into_iter().enumerate() {
            let child_ref = scope_variables::compute_child_reference(variables_ref, start, idx);
            let (top, cache_entry) = scope_variables::render_paged_variable(name, value, child_ref);
            top_level.push(top);
            if let Some((k, v)) = cache_entry {
                child_cache.insert(k, v);
            }
        }
        (top_level, child_cache)
    }

    /// Parse evaluate output from debugger lines into a DAP result payload.
    ///
    /// `allow_correlated_literal` may be true only when `lines` came from the
    /// begin/end markers for this exact evaluate request. The request frame is
    /// also what makes a matching assignment current rather than merely similar
    /// to an older debugger response.
    ///
    /// Returns the default (decimal) display string, the type name, and the
    /// typed value retained for response-time `ValueFormat` projection — the
    /// typed value is `None` for the correlated-literal branch, which has no
    /// typed authority and therefore never receives heuristic formatting
    /// (#9588).
    pub(super) fn parse_evaluate_result_from_lines(
        lines: &[String],
        expression: &str,
        allow_correlated_literal: bool,
        origin: DebuggerOutputOrigin,
        identity: ParseIdentity,
    ) -> Option<(String, String, Option<PerlValue>)> {
        if lines.is_empty() {
            return None;
        }

        let parser = VariableParser::new();
        let renderer = PerlVariableRenderer::new();

        for line in lines.iter().rev() {
            let normalized = Self::normalize_debugger_output_line(line);
            let text = normalized.trim();
            if text.is_empty() || prompt_re().is_some_and(|re| re.is_match(text)) {
                continue;
            }

            let input = OriginatedParseInput::new(origin, identity, text);
            if let Ok((name, value)) = parser.parse_assignment_originated(input) {
                let rendered = renderer.render(&name, &value);
                let type_name = rendered.type_name.unwrap_or_else(|| "string".to_string());
                if name == expression {
                    return Some((rendered.value, type_name, Some(value)));
                }
                continue;
            }

            if allow_correlated_literal {
                return Some((text.to_string(), Self::infer_debugger_value_type(text), None));
            }
        }

        None
    }

    /// Parse explicit debugger error lines from evaluate output.
    pub(super) fn parse_evaluate_error_from_lines(lines: &[String]) -> Option<String> {
        const ERROR_PREFIXES: &[&str] =
            &["Undefined", "Can't ", "syntax error", "Execution of ", "Use of uninitialized"];

        for line in lines.iter().rev() {
            let normalized = Self::normalize_debugger_output_line(line);
            let text = normalized.trim();
            if text.is_empty() || prompt_re().is_some_and(|re| re.is_match(text)) {
                continue;
            }

            if ERROR_PREFIXES.iter().any(|prefix| text.starts_with(prefix)) {
                return Some(format!("evaluate failed: {text}"));
            }
        }

        None
    }

    /// Refuse to derive an evaluate result from unframed debugger history.
    ///
    /// Recent output can contain an earlier response for the same expression,
    /// so even a matching assignment is not evidence for the current request.
    /// Only begin/end-framed output is accepted as an evaluate result.
    pub(super) fn parse_evaluate_result_from_output(
        &self,
        _expression: &str,
    ) -> Option<(String, String, Option<PerlValue>)> {
        None
    }

    /// Return an honest empty scope when debugger inspection is unavailable.
    ///
    /// The adapter cannot infer current package/global/lexical values merely
    /// from the requested scope kind. Returning representative `$VERSION` or
    /// `$_` values would make placeholders indistinguishable from observed
    /// debuggee state. Pagination arguments are intentionally ignored because
    /// an unavailable scope has no known page or total.
    pub(super) fn fallback_scope_variables(
        _variables_ref: i32,
        _start: usize,
        _count: usize,
    ) -> Vec<Variable> {
        Vec::new()
    }

    /// Parse stack trace output from Perl debugger "T" command
    ///
    /// AC8.2: Parse caller() + %DB::sub data from Perl debugger
    ///
    /// The Perl debugger "T" command outputs stack traces in formats like:
    /// ```text
    /// $ = main::compute_sum() called from file /app/main.pl line 15
    /// $ = main::process_data() called from file /app/main.pl line 10
    /// ```
    ///
    /// Or with frame numbers:
    /// ```text
    /// # 0 main::helper at /app/script.pl line 20
    /// # 1 Foo::bar called at /app/lib/Foo.pm line 15
    /// # 2 main::start at /app/script.pl line 5
    /// ```
    ///
    /// Returns a vector of StackFrame structs with accurate line numbers,
    /// source paths, and package-qualified function names.
    #[cfg(test)]
    pub(super) fn parse_stack_trace(output: &str) -> Vec<StackFrame> {
        let mut frames = Vec::new();
        let mut frame_id = 1;

        for line in output.lines() {
            // Try to match stack frame format
            if let Some(re) = stack_frame_re()
                && let Some(caps) = re.captures(line)
            {
                let func = caps.name("func").map(|m| m.as_str()).unwrap_or("main");
                let file = caps.name("file").map(|m| m.as_str()).unwrap_or("<unknown>");
                let line_num =
                    caps.name("line").and_then(|m| m.as_str().parse::<i32>().ok()).unwrap_or(1);

                // Extract file name from path for display
                let file_name = file.split(['/', '\\'].as_ref()).next_back().unwrap_or(file);

                frames.push(StackFrame {
                    id: frame_id,
                    name: func.to_string(),
                    source: Source {
                        name: Some(file_name.to_string()),
                        path: file.to_string(),
                        source_reference: None,
                    },
                    line: line_num,
                    column: 1, // Perl debugger doesn't provide column info by default
                    end_line: None,
                    end_column: None,
                });

                frame_id += 1;
            }
        }

        frames
    }
}

#[cfg(test)]
mod tests {
    use super::super::operation_broker::OperationBroker;
    use super::super::patterns::DEBUGGER_FRAME_POLL_MS;
    use super::super::*;
    use crate::parse_origin::{DebuggerOutputOrigin, OriginatedParseInput, ParseIdentity};
    use std::thread;
    use std::time::{Duration, Instant};

    const FIXTURE: DebuggerOutputOrigin = DebuggerOutputOrigin::FixtureOrInstrumentInput;
    const FIXTURE_IDENTITY: ParseIdentity = ParseIdentity::new();

    #[test]
    pub(super) fn test_parse_scope_variables_from_best_effort_lines()
    -> Result<(), Box<dyn std::error::Error>> {
        let lines = vec![
            "$foo = 42".to_string(),
            "@arr = (1, 2, 3)".to_string(),
            "%hash = {a => 1}".to_string(),
        ];
        let (vars, child_cache) = DebugAdapter::parse_scope_variables_from_lines(
            &lines,
            11,
            0,
            20,
            DebuggerOutputOrigin::BestEffortDebuggeeOutput,
            ParseIdentity::new(),
        );
        let names: Vec<&str> = vars.iter().map(|v| v.row.name.as_str()).collect();
        if !names.contains(&"$foo")
            || !names.contains(&"@arr")
            || !names.contains(&"%hash")
            || child_cache.is_empty()
        {
            return Err("best-effort lines lost scalar or expandable variables".into());
        }
        Ok(())
    }

    #[test]
    pub(super) fn test_parse_scope_variables_are_sorted_for_stability()
    -> Result<(), Box<dyn std::error::Error>> {
        let lines = vec!["$zeta = 1".to_string(), "$alpha = 2".to_string(), "$mid = 3".to_string()];

        let (vars, _child_cache) = DebugAdapter::parse_scope_variables_from_lines(
            &lines,
            11,
            0,
            20,
            FIXTURE,
            FIXTURE_IDENTITY,
        );
        let names = vars.iter().map(|v| v.row.name.as_str()).collect::<Vec<_>>();
        assert_eq!(names, vec!["$alpha", "$mid", "$zeta"]);
        Ok(())
    }

    #[test]
    pub(super) fn test_parse_scope_variables_child_refs_stable_across_pages()
    -> Result<(), Box<dyn std::error::Error>> {
        let lines = vec![
            "@alpha = (1, 2)".to_string(),
            "@beta = (3, 4)".to_string(),
            "@gamma = (5, 6)".to_string(),
        ];

        let (page_one, page_one_children) = DebugAdapter::parse_scope_variables_from_lines(
            &lines,
            11,
            0,
            1,
            FIXTURE,
            FIXTURE_IDENTITY,
        );
        let (page_two, page_two_children) = DebugAdapter::parse_scope_variables_from_lines(
            &lines,
            11,
            1,
            1,
            FIXTURE,
            FIXTURE_IDENTITY,
        );

        let first_ref = page_one
            .first()
            .map(|variable| variable.row.variables_reference)
            .ok_or("expected first page variable")?;
        let second_ref = page_two
            .first()
            .map(|variable| variable.row.variables_reference)
            .ok_or("expected second page variable")?;

        assert_ne!(first_ref, second_ref, "paged variables must not reuse child references");
        assert!(page_one_children.contains_key(&first_ref));
        assert!(page_two_children.contains_key(&second_ref));
        Ok(())
    }

    #[test]
    pub(super) fn test_capture_framed_debugger_output_isolated_by_marker()
    -> Result<(), Box<dyn std::error::Error>> {
        let adapter = DebugAdapter::new();
        adapter.push_recent_output_line_for_test("noise");
        adapter.push_recent_output_line_for_test(r#""DAP_BEGIN_100""#);
        adapter.push_recent_output_line_for_test("$a = 1");
        adapter.push_recent_output_line_for_test(r#""DAP_END_100""#);
        adapter.push_recent_output_line_for_test(r#""DAP_BEGIN_200""#);
        adapter.push_recent_output_line_for_test("$b = 2");
        adapter.push_recent_output_line_for_test(r#""DAP_END_200""#);

        let lines = adapter
            .capture_framed_debugger_output("DAP_BEGIN_200", "DAP_END_200", 200)
            .ok_or("expected framed output for marker 200")?;
        assert_eq!(lines, vec!["$b = 2".to_string()]);
        Ok(())
    }

    #[test]
    pub(super) fn test_capture_framed_debugger_output_handles_partial_marker_arrival()
    -> Result<(), Box<dyn std::error::Error>> {
        let adapter = DebugAdapter::new();
        let recent_output = adapter.recent_output.clone();
        let producer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(DEBUGGER_FRAME_POLL_MS * 2));
            let mut output = lock_or_recover(&recent_output, "test_partial_marker.recent_output");
            DebugAdapter::append_recent_output_line_locked(&mut output, r#""DAP_BEGIN_300""#);
            DebugAdapter::append_recent_output_line_locked(&mut output, "interleaved noise");
            DebugAdapter::append_recent_output_line_locked(&mut output, "$captured = 42");
            DebugAdapter::append_recent_output_line_locked(&mut output, r#""DAP_END_300""#);
        });

        let lines = adapter
            .capture_framed_debugger_output("DAP_BEGIN_300", "DAP_END_300", 500)
            .ok_or("expected framed output for delayed markers")?;
        producer.join().map_err(|_| "producer thread panicked")?;
        assert_eq!(lines, vec!["interleaved noise".to_string(), "$captured = 42".to_string()]);
        Ok(())
    }

    #[test]
    pub(super) fn test_capture_framed_debugger_output_timeout_without_end_marker() {
        let adapter = DebugAdapter::new();
        adapter.push_recent_output_line_for_test(r#""DAP_BEGIN_500""#);
        adapter.push_recent_output_line_for_test("$value = 1");

        let start = Instant::now();
        let capture = adapter.capture_framed_debugger_output("DAP_BEGIN_500", "DAP_END_500", 1);
        assert!(capture.is_none(), "capture should timeout without end marker");
        assert!(start.elapsed() >= Duration::from_millis(DEBUGGER_QUERY_WAIT_MS));
    }

    #[test]
    pub(super) fn test_framed_capture_marker_scan_microbenchmark() {
        let mut lines = Vec::with_capacity(RECENT_OUTPUT_MAX_LINES);
        let mut raw_lines = Vec::with_capacity(RECENT_OUTPUT_MAX_LINES);
        for idx in 0..(RECENT_OUTPUT_MAX_LINES - 4) {
            let raw = format!("DB<1> noise line {idx}");
            lines.push(RecentOutputLine {
                id: idx as u64 + 1,
                normalized: DebugAdapter::normalize_debugger_output_line(&raw),
            });
            raw_lines.push(raw);
        }
        let begin_id = RECENT_OUTPUT_MAX_LINES as u64 - 3;
        lines.push(RecentOutputLine { id: begin_id, normalized: r#""DAP_BEGIN_900""#.to_string() });
        lines.push(RecentOutputLine { id: begin_id + 1, normalized: "$x = 1".to_string() });
        lines.push(RecentOutputLine { id: begin_id + 2, normalized: "$y = 2".to_string() });
        lines.push(RecentOutputLine {
            id: begin_id + 3,
            normalized: r#""DAP_END_900""#.to_string(),
        });

        raw_lines.extend([
            r#""DAP_BEGIN_900""#.to_string(),
            "$x = 1".to_string(),
            "$y = 2".to_string(),
            r#""DAP_END_900""#.to_string(),
        ]);
        let iterations = 300;
        let full_scan_start = Instant::now();
        for _ in 0..iterations {
            let normalized = raw_lines
                .iter()
                .map(|line| DebugAdapter::normalize_debugger_output_line(line))
                .collect::<Vec<_>>();
            let _ = normalized.iter().rposition(|line| line.contains("DAP_BEGIN_900")).and_then(
                |begin_idx| {
                    normalized[begin_idx + 1..]
                        .iter()
                        .position(|line| line.contains("DAP_END_900"))
                        .map(|end_rel| normalized[begin_idx + 1..begin_idx + 1 + end_rel].len())
                },
            );
        }
        let full_scan_elapsed = full_scan_start.elapsed();

        let incremental_start = Instant::now();
        for _ in 0..iterations {
            let mut saw_begin = false;
            for line in &lines {
                if !saw_begin {
                    if OperationBroker::line_contains_full_marker(&line.normalized, "DAP_BEGIN_900")
                    {
                        saw_begin = true;
                    }
                } else if OperationBroker::line_contains_full_marker(
                    &line.normalized,
                    "DAP_END_900",
                ) {
                    break;
                }
            }
        }
        let incremental_elapsed = incremental_start.elapsed();

        assert!(incremental_elapsed < full_scan_elapsed);
    }

    #[test]
    pub(super) fn test_stack_trace_returns_empty_without_live_session()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut adapter = DebugAdapter::new();
        adapter.push_recent_output_line_for_test("# 0 main::compute at /tmp/script.pl line 20");
        adapter.push_recent_output_line_for_test("# 1 Foo::process called at /tmp/Foo.pm line 15");

        let response = adapter.handle_request(1, "stackTrace", Some(json!({"threadId": 1})));
        match response {
            DapMessage::Response { success, body, .. } => {
                assert!(success);
                let body = body.ok_or("missing stackTrace body")?;
                let frames = body
                    .get("stackFrames")
                    .and_then(|v| v.as_array())
                    .ok_or("missing stackFrames")?;
                assert!(frames.is_empty());
            }
            _ => return Err("expected stackTrace response".into()),
        }
        Ok(())
    }

    #[test]
    pub(super) fn unframed_evaluate_does_not_reuse_matching_assignment() {
        let adapter = DebugAdapter::new();
        adapter.push_recent_output_line_for_test("$result = 123");
        assert!(adapter.parse_evaluate_result_from_output("$result").is_none());
    }

    #[test]
    pub(super) fn unframed_evaluate_does_not_consume_unrelated_output() {
        let adapter = DebugAdapter::new();
        adapter.push_recent_output_line_for_test("debuggee says hello");
        assert!(adapter.parse_evaluate_result_from_output("$result").is_none());
    }

    #[test]
    pub(super) fn framed_evaluate_accepts_correlated_literal_output()
    -> Result<(), Box<dyn std::error::Error>> {
        let lines = vec!["42".to_string()];
        let (value, ty, typed) = DebugAdapter::parse_evaluate_result_from_lines(
            &lines,
            "$result",
            true,
            FIXTURE,
            FIXTURE_IDENTITY,
        )
        .ok_or("framed literal should be accepted")?;
        assert_eq!(value, "42");
        assert_eq!(ty, "integer");
        // A correlated literal carries no typed authority: hex formatting must
        // never heuristically parse it (#9588).
        assert!(typed.is_none(), "literal branch must not retain typed authority");
        Ok(())
    }

    #[test]
    pub(super) fn framed_evaluate_requires_exact_assignment_name() {
        let lines = vec!["$result_extra = 123".to_string()];
        assert!(
            DebugAdapter::parse_evaluate_result_from_lines(
                &lines,
                "$result",
                false,
                FIXTURE,
                FIXTURE_IDENTITY
            )
            .is_none()
        );
    }

    /// perl5db's `x` renders a scalar as `0  <payload>`; the evaluate response
    /// must present the payload, not the dump ordinal prefix (#17244).
    #[test]
    pub(super) fn x_dump_scalar_strips_ordinal_prefix() {
        let lines = vec!["0  5".to_string()];
        assert_eq!(
            DebugAdapter::parse_evaluate_result_from_x_dump(&lines),
            Some(("5".to_string(), "integer".to_string()))
        );

        // Live framed shape: the debugger prompt rides the first dump line.
        let prompted = vec!["  DB<29> 0  1024".to_string()];
        assert_eq!(
            DebugAdapter::parse_evaluate_result_from_x_dump(&prompted),
            Some(("1024".to_string(), "integer".to_string()))
        );
    }

    /// A complete payload whose apostrophe is escaped (it\'s) does not open
    /// a continuation, so the reshape accepts it instead of declining to
    /// the generic fallback (#17244).
    #[test]
    pub(super) fn x_dump_accepts_escaped_apostrophe_payload() {
        let lines = vec!["0  'it\\'s'".to_string()];
        assert_eq!(
            DebugAdapter::parse_evaluate_result_from_x_dump(&lines),
            Some(("'it\\'s'".to_string(), "string".to_string()))
        );
    }

    /// A multi-element `x` dump must join into one faithful list rendering,
    /// not collapse to its final dump line (`2  3` for `(1,2,3)`) (#17244).
    #[test]
    pub(super) fn x_dump_list_joins_top_level_elements() {
        let lines = vec!["0  1".to_string(), "1  2".to_string(), "2  3".to_string()];
        assert_eq!(
            DebugAdapter::parse_evaluate_result_from_x_dump(&lines),
            Some(("(1, 2, 3)".to_string(), "array".to_string()))
        );

        let prompted = vec!["  DB<3> 0  1".to_string(), "1  2".to_string(), "2  3".to_string()];
        assert_eq!(
            DebugAdapter::parse_evaluate_result_from_x_dump(&prompted),
            Some(("(1, 2, 3)".to_string(), "array".to_string()))
        );
    }

    /// A dump carrying nested referent contents cannot be reshaped from
    /// framed input: `normalize_debugger_output_line` trims indentation, so
    /// `x [1, 2]` and `x ([1], [2])` frame identically up to their ambiguous
    /// tail. The reshape declines the whole dump and the generic parse paths
    /// keep the pre-#17244 behavior instead of fabricating a value (#17244).
    #[test]
    pub(super) fn x_dump_declines_nested_referent_contents() {
        // Framed shape: indentation already trimmed upstream.
        let arrayref =
            vec!["0  ARRAY(0x2035db81a48)".to_string(), "0  1".to_string(), "1  2".to_string()];
        assert_eq!(DebugAdapter::parse_evaluate_result_from_x_dump(&arrayref), None);

        // Nested hash entries ('key' => payload) are referent contents too.
        let hashref = vec!["0  HASH(0x1b7481614e8)".to_string(), "'a' => 1".to_string()];
        assert_eq!(DebugAdapter::parse_evaluate_result_from_x_dump(&hashref), None);

        // Raw shape with indent preserved: nested lines decline as well.
        let indented =
            vec!["0  ARRAY(0x557f8a9c)".to_string(), "   0  1".to_string(), "   1  2".to_string()];
        assert_eq!(DebugAdapter::parse_evaluate_result_from_x_dump(&indented), None);
    }

    /// perl5db prints embedded newlines literally, so a multi-line string
    /// value's continuation lines arrive looking exactly like further dump
    /// elements (`0  'foo` / `1  bar'`). An unterminated quote declines the
    /// reshape so the string is never fabricated into an array (#17244).
    #[test]
    pub(super) fn x_dump_declines_multiline_string_payloads() {
        // Live shape of `x $ml` for $ml = "foo\n1  bar" (perl5db 1.82).
        let multiline = vec!["0  'foo".to_string(), "1  bar'".to_string()];
        assert_eq!(DebugAdapter::parse_evaluate_result_from_x_dump(&multiline), None);

        // A multi-line element inside a list declines too.
        let list_with_multiline =
            vec!["0  'foo".to_string(), "1  bar'".to_string(), "2  5".to_string()];
        assert_eq!(DebugAdapter::parse_evaluate_result_from_x_dump(&list_with_multiline), None);
    }

    /// #19900: with the dumper in `"` mode, a string holding newlines is one
    /// dump line, and evaluate shows the whole value, not its last fragment.
    #[test]
    pub(super) fn x_dump_shows_whole_multiline_string_in_double_quote_mode() {
        let one = |line: &str| DebugAdapter::parse_evaluate_result_from_x_dump(&[line.to_string()]);
        assert_eq!(
            one(r#"0  "ab\cJcd\cJ""#),
            Some((r#""ab\ncd\n""#.to_string(), "string".to_string()))
        );
        assert_eq!(one(r#"0  "\cJ\cJ""#), Some((r#""\n\n""#.to_string(), "string".to_string())));
        // A string with no control character keeps the default-mode form.
        assert_eq!(one(r#"0  "hello""#), Some(("'hello'".to_string(), "string".to_string())));
        assert_eq!(
            one(r#"0  "it's \$5 \@x \"q\"""#),
            Some((r#"'it\'s $5 @x "q"'"#.to_string(), "string".to_string()))
        );
        assert_eq!(one("0  42"), Some(("42".to_string(), "integer".to_string())));
        let list = vec![r#"0  1"#.to_string(), r#"1  "x\cJy""#.to_string()];
        assert_eq!(
            DebugAdapter::parse_evaluate_result_from_x_dump(&list),
            Some((r#"(1, "x\ny")"#.to_string(), "array".to_string()))
        );
        // A payload that does not end at its closing quote, or an unknown
        // escape, is not guessed at.
        assert_eq!(one(r#"0  "ab"#), None);
        assert_eq!(one(r#"0  "ab"c""#), None);
        assert_eq!(one(r#"0  "a\qb""#), None);
        // The mark the reader leaves for an undecodable byte stays a mark.
        assert_eq!(
            one("0  \"caf\u{FFFD}\""),
            Some(("'caf\u{FFFD}'".to_string(), "string".to_string()))
        );
    }

    /// The decoder is checked against perl's own dumper: every string printed
    /// by `dumpvar::stringify` in `"` mode decodes back to the original.
    #[test]
    pub(super) fn dumpvar_double_quote_decoding_round_trips_under_perl()
    -> Result<(), Box<dyn std::error::Error>> {
        if std::process::Command::new("perl").arg("-e").arg("1").output().is_err() {
            return Ok(());
        }
        let values: Vec<String> = vec![
            "ab\ncd\n".into(),
            "\n\n".into(),
            "it's $5 @x \"q\"\nend".into(),
            "a\tb\r".into(),
            "\u{1b}[1m\u{7f}\u{1c}\u{0}".into(),
            "back\\slash \\c".into(),
            "smile \u{263A}\n".into(),
            "caf\u{e9}".into(),
            "plain".into(),
            "".into(),
        ];
        let script = r#"
            binmode STDOUT, ':utf8'; require 'dumpvar.pl'; $dumpvar::tick = '"';
            local $/; my $in = <STDIN>; utf8::decode($in);
            for my $v (split /<<SEP>>/, $in, -1) { print dumpvar::stringify($v), "\n" }
        "#;
        let mut child = std::process::Command::new("perl")
            .arg("-e")
            .arg(script)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        {
            use std::io::Write as _;
            let mut stdin = child.stdin.take().ok_or("perl stdin")?;
            stdin.write_all(values.join("<<SEP>>").as_bytes())?;
        }
        let output = child.wait_with_output()?;
        assert!(output.status.success());
        let printed = String::from_utf8(output.stdout)?.replace("\r\n", "\n");
        let lines: Vec<&str> = printed.lines().collect();
        assert_eq!(lines.len(), values.len(), "one dump line per value: {printed}");
        for (line, value) in lines.iter().zip(&values) {
            assert_eq!(
                DebugAdapter::decode_dumpvar_double_quoted(line).as_deref(),
                Some(value.as_str()),
                "dumper wrote {line}"
            );
            let shown = DebugAdapter::display_dumpvar_double_quoted(line).ok_or("display")?;
            assert!(!shown.contains('\n'), "shown on one line: {shown}");
        }
        Ok(())
    }

    /// Quoted string payloads keep their exact perl5db rendering; `undef` and
    /// floats keep their coarse types after the prefix strip (#17244).
    #[test]
    pub(super) fn x_dump_payload_types_follow_stripped_text() {
        let quoted = vec!["0  'hello'".to_string()];
        assert_eq!(
            DebugAdapter::parse_evaluate_result_from_x_dump(&quoted),
            Some(("'hello'".to_string(), "string".to_string()))
        );

        let undef = vec!["0  undef".to_string()];
        assert_eq!(
            DebugAdapter::parse_evaluate_result_from_x_dump(&undef),
            Some(("undef".to_string(), "undef".to_string()))
        );

        let float = vec!["0  3.14".to_string()];
        assert_eq!(
            DebugAdapter::parse_evaluate_result_from_x_dump(&float),
            Some(("3.14".to_string(), "number".to_string()))
        );
    }

    /// Lines that are not an `x` dump must leave the reshape so the generic
    /// evaluate parse paths keep handling them unchanged (#17244).
    #[test]
    pub(super) fn x_dump_reshape_rejects_non_dump_lines() {
        // Bare literal (the pre-#17244 correlated-literal shape).
        let bare = vec!["42".to_string()];
        assert_eq!(DebugAdapter::parse_evaluate_result_from_x_dump(&bare), None);

        // perl5db renders empty structures without an ordinal.
        let empty = vec!["   empty array".to_string()];
        assert_eq!(DebugAdapter::parse_evaluate_result_from_x_dump(&empty), None);

        // Assignment-shaped read-back output belongs to the `p` path.
        let assignment = vec!["$x = 5".to_string()];
        assert_eq!(DebugAdapter::parse_evaluate_result_from_x_dump(&assignment), None);

        // A dump always opens at ordinal 0.
        let shifted = vec!["1  2".to_string(), "2  3".to_string()];
        assert_eq!(DebugAdapter::parse_evaluate_result_from_x_dump(&shifted), None);

        // A non-sequential top-level ordinal is not an `x` dump.
        let gap = vec!["0  1".to_string(), "5  2".to_string()];
        assert_eq!(DebugAdapter::parse_evaluate_result_from_x_dump(&gap), None);

        // Prompt-only or empty frames carry no result.
        assert_eq!(DebugAdapter::parse_evaluate_result_from_x_dump(&[]), None);
        let prompts = vec!["  DB<3>".to_string(), "".to_string()];
        assert_eq!(DebugAdapter::parse_evaluate_result_from_x_dump(&prompts), None);
    }

    /// `setVariable` / `setExpression` send `p {name} = {value}` then `p {name}` and read
    /// the framed output back. They must correlate against the variable they set: an empty
    /// subject matches no assignment, and the `continue` guarding the literal branch then
    /// discards the result entirely, failing both operations outright (#7275).
    #[test]
    pub(super) fn framed_read_back_accepts_assignment_for_the_named_subject()
    -> Result<(), Box<dyn std::error::Error>> {
        let lines = vec!["$x = 5".to_string()];

        let (value, _, typed) = DebugAdapter::parse_evaluate_result_from_lines(
            &lines,
            "$x",
            true,
            FIXTURE,
            FIXTURE_IDENTITY,
        )
        .ok_or("read-back for the named subject should be accepted")?;
        assert_eq!(value, "5");
        // The assignment branch retains typed authority for formatting (#9588).
        assert!(
            matches!(typed, Some(crate::value::PerlValue::Integer(5))),
            "assignment read-back must retain typed integer authority, got {typed:?}"
        );

        // The regression this guards: an empty subject yields nothing for the same output.
        assert!(
            DebugAdapter::parse_evaluate_result_from_lines(
                &lines,
                "",
                true,
                FIXTURE,
                FIXTURE_IDENTITY
            )
            .is_none(),
            "an empty subject must not be how set-variable read-back is correlated"
        );
        Ok(())
    }

    #[test]
    pub(super) fn framed_evaluate_rejects_expression_only_in_assignment_value() {
        let lines = vec![r#"$message = \"$result\""#.to_string()];
        assert!(
            DebugAdapter::parse_evaluate_result_from_lines(
                &lines,
                "$result",
                false,
                FIXTURE,
                FIXTURE_IDENTITY
            )
            .is_none()
        );
    }

    #[test]
    pub(super) fn unframed_evaluate_rejects_correlated_literal_without_request_frame() {
        let lines = vec!["42".to_string()];
        assert!(
            DebugAdapter::parse_evaluate_result_from_lines(
                &lines,
                "$result",
                false,
                FIXTURE,
                FIXTURE_IDENTITY
            )
            .is_none()
        );
    }

    #[test]
    pub(super) fn unavailable_scope_fallback_is_empty_for_every_scope_kind()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::debug_adapter::var_ref::{ScopeKind, VariableReference};

        for kind in
            [ScopeKind::Locals, ScopeKind::Package, ScopeKind::Globals, ScopeKind::Arguments]
        {
            let wire = VariableReference::Scope { frame_id: 1, kind }
                .encode()
                .ok_or("scope should encode")?;
            assert!(DebugAdapter::fallback_scope_variables(wire, 0, 10).is_empty());
        }
        Ok(())
    }

    /// Helper to create a test stack frame
    pub(super) fn make_test_frame(id: i32, name: &str, path: &str, line: i32) -> StackFrame {
        StackFrame {
            id,
            name: name.to_string(),
            source: Source {
                name: Some(path.split('/').next_back().unwrap_or(path).to_string()),
                path: path.to_string(),
                source_reference: None,
            },
            line,
            column: 1,
            end_line: None,
            end_column: None,
        }
    }

    /// Test helper: Filter frames using the same logic as handle_stack_trace (AC8.2.1)
    pub(super) fn filter_internal_frames(frames: Vec<StackFrame>) -> Vec<StackFrame> {
        DebugAdapter::filter_user_visible_frames(frames)
    }

    #[test]
    pub(super) fn test_stack_frame_filtering_removes_db_frames() {
        let frames = vec![
            make_test_frame(1, "main::hello", "/app/hello.pl", 10),
            make_test_frame(2, "DB::DB", "/usr/share/perl/5.34/perl5db.pl", 100),
            make_test_frame(3, "Foo::bar", "/app/lib/Foo.pm", 25),
        ];
        let filtered = filter_internal_frames(frames);
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].name, "main::hello");
        assert_eq!(filtered[1].name, "Foo::bar");
    }

    #[test]
    pub(super) fn test_stack_frame_filtering_removes_shim_frames() {
        let frames = vec![
            make_test_frame(1, "Devel::TSPerlDAP::init", "/shim/TSPerlDAP.pm", 50),
            make_test_frame(2, "main::run", "/app/script.pl", 5),
            make_test_frame(3, "Devel::TSPerlDAP::handle_break", "/shim/TSPerlDAP.pm", 200),
            make_test_frame(4, "Utils::process", "/app/lib/Utils.pm", 42),
        ];
        let filtered = filter_internal_frames(frames);
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].name, "main::run");
        assert_eq!(filtered[1].name, "Utils::process");
    }

    #[test]
    pub(super) fn test_stack_frame_filtering_removes_perl5db_source() {
        let frames = vec![
            make_test_frame(1, "main::start", "/app/main.pl", 1),
            make_test_frame(2, "some_internal", "/usr/lib/perl5/perl5db.pl", 999),
            make_test_frame(3, "App::process", "/app/lib/App.pm", 100),
        ];
        let filtered = filter_internal_frames(frames);
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].name, "main::start");
        assert_eq!(filtered[1].name, "App::process");
    }

    #[test]
    pub(super) fn test_stack_frame_filtering_mixed_internal_frames() {
        let frames = vec![
            make_test_frame(1, "main::hello", "/app/hello.pl", 10),
            make_test_frame(2, "DB::sub", "/usr/share/perl/5.34/perl5db.pl", 2000),
            make_test_frame(3, "Foo::bar", "/app/lib/Foo.pm", 25),
            make_test_frame(4, "Devel::TSPerlDAP::step", "/shim/TSPerlDAP.pm", 150),
            make_test_frame(5, "DB::breakpoint", "/some/other/path.pm", 50),
            make_test_frame(6, "Baz::qux", "/app/lib/Baz.pm", 75),
            make_test_frame(7, "custom_handler", "/usr/lib/perl5/perl5db.pl", 1500),
        ];
        let filtered = filter_internal_frames(frames);
        assert_eq!(filtered.len(), 3);
        assert_eq!(filtered[0].name, "main::hello");
        assert_eq!(filtered[1].name, "Foo::bar");
        assert_eq!(filtered[2].name, "Baz::qux");
    }

    #[test]
    pub(super) fn test_stack_frame_filtering_preserves_order() {
        let frames = vec![
            make_test_frame(1, "A::first", "/a.pm", 1),
            make_test_frame(2, "DB::internal", "/perl5db.pl", 100),
            make_test_frame(3, "B::second", "/b.pm", 2),
            make_test_frame(4, "Devel::TSPerlDAP::shim", "/shim.pm", 50),
            make_test_frame(5, "C::third", "/c.pm", 3),
        ];
        let filtered = filter_internal_frames(frames);
        assert_eq!(filtered.len(), 3);
        assert_eq!(filtered[0].name, "A::first");
        assert_eq!(filtered[1].name, "B::second");
        assert_eq!(filtered[2].name, "C::third");
    }

    #[test]
    pub(super) fn test_stack_frame_filtering_all_internal() {
        let frames = vec![
            make_test_frame(1, "DB::main", "/perl5db.pl", 1),
            make_test_frame(2, "Devel::TSPerlDAP::init", "/shim.pm", 10),
            make_test_frame(3, "DB::sub", "/perl5db.pl", 50),
        ];
        let filtered = filter_internal_frames(frames);
        assert!(filtered.is_empty(), "Expected empty stack after filtering all internal frames");
    }

    #[test]
    pub(super) fn test_stack_frame_filtering_no_internal() {
        let frames = vec![
            make_test_frame(1, "main::start", "/app/main.pl", 1),
            make_test_frame(2, "Lib::helper", "/app/lib/Lib.pm", 50),
            make_test_frame(3, "Utils::format", "/app/lib/Utils.pm", 100),
        ];
        let filtered = filter_internal_frames(frames);
        assert_eq!(filtered.len(), 3);
        assert_eq!(filtered[0].name, "main::start");
        assert_eq!(filtered[1].name, "Lib::helper");
        assert_eq!(filtered[2].name, "Utils::format");
    }

    #[test]
    pub(super) fn test_stack_frame_filtering_empty_input() {
        let frames: Vec<StackFrame> = Vec::new();
        let filtered = filter_internal_frames(frames);
        assert!(filtered.is_empty());
    }

    #[test]
    pub(super) fn test_parse_stack_trace_simple_call_chain() {
        let output = r#"# 0 main::compute_sum at /app/script.pl line 20
# 1 Foo::process called at /app/lib/Foo.pm line 15
# 2 main::start at /app/script.pl line 5"#;
        let frames = DebugAdapter::parse_stack_trace(output);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].id, 1);
        assert_eq!(frames[0].name, "main::compute_sum");
        assert_eq!(frames[0].source.path, "/app/script.pl");
        assert_eq!(frames[0].line, 20);
        assert_eq!(frames[0].source.name, Some("script.pl".to_string()));
        assert_eq!(frames[1].id, 2);
        assert_eq!(frames[1].name, "Foo::process");
        assert_eq!(frames[1].source.path, "/app/lib/Foo.pm");
        assert_eq!(frames[1].line, 15);
        assert_eq!(frames[2].id, 3);
        assert_eq!(frames[2].name, "main::start");
        assert_eq!(frames[2].source.path, "/app/script.pl");
        assert_eq!(frames[2].line, 5);
    }

    #[test]
    pub(super) fn test_parse_verbose_stack_frame_returns_argument_map() {
        let output = "$ = main::run($value, [1, 2], \"a,b\") called from file `script.pl' line 7";
        let input = OriginatedParseInput::new(FIXTURE, ParseIdentity::new(), output);
        let (frames, arguments) = DebugAdapter::parse_stack_frames_from_text(input);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].id, 1);
        assert_eq!(frames[0].name, "main::run");
        assert_eq!(
            arguments.get(&1),
            Some(&vec!["$value".to_string(), "[1, 2]".to_string(), "\"a,b\"".to_string()])
        );
    }

    fn call_stack(report: &str) -> Option<Vec<(String, String, i32)>> {
        let input = OriginatedParseInput::new(FIXTURE, ParseIdentity::new(), report);
        let (frames, _) = DebugAdapter::parse_call_stack_from_t_report(input)?;
        Some(frames.into_iter().map(|f| (f.name, f.source.path, f.line)).collect())
    }

    fn expected(frames: &[(&str, &str, i32)]) -> Option<Vec<(String, String, i32)>> {
        Some(frames.iter().map(|(n, p, l)| (n.to_string(), p.to_string(), *l)).collect())
    }

    /// #19877: each position belongs to the caller, and the main program is
    /// the outermost frame. The callers live in different files.
    #[test]
    fn t_report_positions_belong_to_the_calling_frame() {
        assert_eq!(
            call_stack(
                "@ = DB::DB called from file '/w/lib/My/Mod.pm' line 6\n\
                 $ = My::Mod::twice(21) called from file '/w/main.pl' line 7\n\
                 . = main::middle(2) called from file '/w/main.pl' line 9"
            ),
            expected(&[
                ("My::Mod::twice", "/w/lib/My/Mod.pm", 6),
                ("main::middle", "/w/main.pl", 7),
                ("main", "/w/main.pl", 9),
            ])
        );
    }

    /// A call the parser cannot name must not shift its position onto the wrong
    /// frame, so anonymous subs, `&sub;` calls and cut-off arguments all count.
    #[test]
    fn t_report_keeps_anonymous_bare_and_truncated_calls() {
        assert_eq!(
            call_stack(
                "@ = DB::DB called from file 'm.pl' line 2\n\
                 $ = main::long('a^Jb', 'yyy... called from file 'm.pl' line 3\n\
                 $ = main::bare called from file 'm.pl' line 4\n\
                 . = main::__ANON__[m (1).pl:9](9, ref(HASH)) called from file 'm.pl' line 5\n\
                 . = require 'My/Mod.pm' called from file 'm.pl' line 6"
            ),
            expected(&[
                ("main::long", "m.pl", 2),
                ("main::bare", "m.pl", 3),
                ("main::__ANON__", "m.pl", 4),
                ("require 'My/Mod.pm'", "m.pl", 5),
                ("main", "m.pl", 6),
            ])
        );
        let anonymous = "main::__ANON__[m (1).pl:9](9, ref(HASH))";
        assert_eq!(super::split_called_sub(anonymous), ("main::__ANON__", "9, ref(HASH)"));
    }

    #[test]
    fn t_report_folds_eval_into_the_enclosing_frame() {
        assert_eq!(
            call_stack(
                "@ = DB::DB called from file 'm.pl' line 2\n\
                 . = main::inner(5) called from file '(eval 9)[m.pl:11]' line 1\n\
                 . = eval 'inner(5);\n1' called from file 'm.pl' line 11\n\
                 . = main::mid() called from file 'm.pl' line 16\n\
                 $ = eval {...} called from file 'm.pl' line 15"
            ),
            expected(&[
                ("main::inner", "m.pl", 2),
                ("main::mid", "m.pl", 11),
                ("main", "m.pl", 16),
            ])
        );
    }

    /// A line of the evaluated text can look like the start of a call. A call
    /// whose position cannot be read must still not hide the ones after it.
    #[test]
    fn t_report_starts_a_call_only_after_the_previous_one_ended() {
        assert_eq!(
            call_stack(
                "@ = DB::DB called from file 'm.pl' line 2\n\
                 . = main::inner(5) called from file '(eval 9)[m.pl:11]' line 4\n\
                 $ = eval 'my $t = q(\n$ = payload\n);\ninner(5)' called from file 'm.pl' line 11\n\
                 . = main::odd() called from file 'm.pl' line 0\n\
                 . = main::mid() called from file 'm.pl' line 16"
            ),
            expected(&[
                ("main::inner", "m.pl", 2),
                ("main::mid", "m.pl", 11),
                ("main", "m.pl", 16),
            ])
        );
    }

    /// Only a leading `DB::DB` call from user source describes a suspension.
    #[test]
    fn t_report_requires_a_leading_debugger_frame_over_user_source() {
        let report = |what: &str, file: &str| {
            call_stack(&format!(
                "@ = {what} called from file '{file}' line 9\n\
                 $ = main::add(1) called from file 'm.pl' line 12"
            ))
        };
        assert_eq!(
            report("DB::DB", "F:/dbg/hello.pl"),
            expected(&[("main::add", "F:/dbg/hello.pl", 9), ("main", "m.pl", 12)])
        );
        assert_eq!(report("Devel::TSPerlDAP::handle_break", "F:/dbg/hello.pl"), None);
        assert_eq!(report("DB::DB", "/usr/lib/perl5/perl5db.pl"), None);
        assert_eq!(report("main::sub", "F:/dbg/hello.pl"), None);
        assert_eq!(call_stack("@ = DB::DB called from file 'm.pl' line 9"), Some(Vec::new()));
    }

    #[test]
    pub(super) fn test_parse_stack_trace_multi_file_packages() {
        let output = r#"# 0 Utils::Helper::validate at /app/lib/Utils/Helper.pm line 42
# 1 Data::Processor::transform called at /app/lib/Data/Processor.pm line 120
# 2 Controller::API::handle_request at /app/controller/API.pm line 78
# 3 main::dispatch called at /app/app.pl line 10"#;
        let frames = DebugAdapter::parse_stack_trace(output);
        assert_eq!(frames.len(), 4);
        assert_eq!(frames[0].name, "Utils::Helper::validate");
        assert_eq!(frames[1].name, "Data::Processor::transform");
        assert_eq!(frames[2].name, "Controller::API::handle_request");
        assert_eq!(frames[3].name, "main::dispatch");
        assert!(frames[0].source.path.contains("Utils/Helper.pm"));
        assert!(frames[1].source.path.contains("Data/Processor.pm"));
        assert!(frames[2].source.path.contains("controller/API.pm"));
        assert!(frames[3].source.path.contains("app.pl"));
    }

    #[test]
    pub(super) fn test_parse_stack_trace_recursive_calls() {
        let output = r#"# 0 main::factorial at /app/math.pl line 5
# 1 main::factorial called at /app/math.pl line 6
# 2 main::factorial called at /app/math.pl line 6
# 3 main::factorial called at /app/math.pl line 6
# 4 main::compute at /app/math.pl line 10"#;
        let frames = DebugAdapter::parse_stack_trace(output);
        assert_eq!(frames.len(), 5);
        assert_eq!(frames[0].name, "main::factorial");
        assert_eq!(frames[1].name, "main::factorial");
        assert_eq!(frames[2].name, "main::factorial");
        assert_eq!(frames[3].name, "main::factorial");
        assert_eq!(frames[4].name, "main::compute");
        assert_eq!(frames[0].id, 1);
        assert_eq!(frames[1].id, 2);
        assert_eq!(frames[2].id, 3);
        assert_eq!(frames[3].id, 4);
        assert_eq!(frames[4].id, 5);
    }

    #[test]
    pub(super) fn test_parse_stack_trace_anonymous_subs() {
        let output = r#"# 0 main::__ANON__ at /app/callback.pl line 15
# 1 Utils::map called at /app/lib/Utils.pm line 42
# 2 main::process_items at /app/callback.pl line 10"#;
        let frames = DebugAdapter::parse_stack_trace(output);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].name, "main::__ANON__");
        assert_eq!(frames[1].name, "Utils::map");
        assert_eq!(frames[2].name, "main::process_items");
    }

    #[test]
    pub(super) fn test_parse_stack_trace_windows_paths() {
        let output = r#"# 0 main::test at C:\workspace\script.pl line 10
# 1 Foo::bar called at C:\workspace\lib\Foo.pm line 25"#;
        let frames = DebugAdapter::parse_stack_trace(output);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].source.path, r"C:\workspace\script.pl");
        assert_eq!(frames[0].source.name, Some("script.pl".to_string()));
        assert_eq!(frames[1].source.path, r"C:\workspace\lib\Foo.pm");
        assert_eq!(frames[1].source.name, Some("Foo.pm".to_string()));
    }

    #[test]
    pub(super) fn test_parse_stack_trace_with_space_in_paths() {
        let output = r#"# 0 main::test at /tmp/My Project/script.pl line 10
# 1 Foo::bar called at C:\Work Files\lib\Foo.pm line 25"#;
        let frames = DebugAdapter::parse_stack_trace(output);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].source.path, "/tmp/My Project/script.pl");
        assert_eq!(frames[0].source.name, Some("script.pl".to_string()));
        assert_eq!(frames[1].source.path, r"C:\Work Files\lib\Foo.pm");
        assert_eq!(frames[1].source.name, Some("Foo.pm".to_string()));
    }

    #[test]
    pub(super) fn test_parse_stack_trace_empty_output() {
        assert!(DebugAdapter::parse_stack_trace("").is_empty());
    }

    #[test]
    pub(super) fn test_parse_stack_trace_malformed_output() {
        assert!(DebugAdapter::parse_stack_trace("Random output\nDB<1>").is_empty());
    }

    #[test]
    pub(super) fn test_parse_and_filter_stack_trace() {
        let output = r#"# 0 main::user_func at /app/script.pl line 10
# 1 DB::DB called at /usr/share/perl/5.34/perl5db.pl line 100
# 2 Foo::process at /app/lib/Foo.pm line 25
# 3 Devel::TSPerlDAP::handle_break called at /shim/TSPerlDAP.pm line 50
# 4 main::start at /app/script.pl line 5"#;
        let frames = DebugAdapter::parse_stack_trace(output);
        assert_eq!(frames.len(), 5, "stack parsing must retain all frames before filtering");
        let filtered = filter_internal_frames(frames);
        assert_eq!(filtered.len(), 3);
        assert_eq!(filtered[0].name, "main::user_func");
        assert_eq!(filtered[1].name, "Foo::process");
        assert_eq!(filtered[2].name, "main::start");
    }

    #[test]
    pub(super) fn test_normalize_strips_single_db_prompt() {
        assert_eq!(
            DebugAdapter::normalize_debugger_output_line("DB<1> main::(/path/file.pl:5):"),
            "main::(/path/file.pl:5):"
        );
    }

    #[test]
    pub(super) fn test_normalize_strips_multiple_db_prompts() {
        assert_eq!(
            DebugAdapter::normalize_debugger_output_line(
                "  DB<1>   DB<2> main::(/path/file.pl:5):"
            ),
            "main::(/path/file.pl:5):"
        );
    }

    #[test]
    pub(super) fn test_normalize_strips_high_prompt_number() {
        assert_eq!(DebugAdapter::normalize_debugger_output_line("DB<100> $x = 42"), "$x = 42");
    }

    #[test]
    pub(super) fn test_normalize_no_prompt_passthrough() {
        assert_eq!(
            DebugAdapter::normalize_debugger_output_line("  main::(/path/file.pl:5):"),
            "main::(/path/file.pl:5):"
        );
    }

    #[test]
    pub(super) fn test_normalize_unclosed_prompt_passthrough() {
        assert_eq!(DebugAdapter::normalize_debugger_output_line("DB<incomplete"), "DB<incomplete");
    }

    #[test]
    pub(super) fn test_normalize_three_prompts_in_sequence() {
        assert_eq!(
            DebugAdapter::normalize_debugger_output_line("DB<1> DB<2> DB<3> my $x = 10;"),
            "my $x = 10;"
        );
    }

    #[test]
    fn test_stack_trace_does_not_use_snapshot_in_degraded_path()
    -> Result<(), Box<dyn std::error::Error>> {
        let adapter = DebugAdapter::new();
        adapter.seed_session_for_test()?;

        let stale_frame =
            StackFrame::new(1, "old_func".to_string(), Source::new("/old/file.pl"), 5);
        adapter.inject_stack_frames_for_test(vec![stale_frame]);
        adapter.push_recent_output_line_for_test("main::(/test/file1.pl:4):");
        adapter.push_recent_output_line_for_test("main::(/test/file2.pl:5):");

        let response = adapter.handle_stack_trace(1, 1, Some(json!({"threadId": 1})));
        match response {
            DapMessage::Response { body: Some(body), .. } => {
                if let Ok(trace_response) =
                    serde_json::from_value::<crate::protocol::StackTraceResponseBody>(body)
                {
                    assert!(
                        trace_response.stack_frames.is_empty()
                            || trace_response.stack_frames.len() == 1
                    );
                }
            }
            _ => return Err("Expected response with body".into()),
        }
        Ok(())
    }

    #[test]
    pub(super) fn test_fallback_scope_variables_deep_frame_is_empty()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::debug_adapter::var_ref::{ScopeKind, VariableReference};

        let scope_ref = VariableReference::Scope { frame_id: 10_000, kind: ScopeKind::Locals };
        let scope_wire = scope_ref.encode().ok_or("Scope{frame_id:10_000} should encode")?;
        assert_eq!(scope_wire, 100_001);
        assert!(DebugAdapter::fallback_scope_variables(scope_wire, 0, 10).is_empty());
        Ok(())
    }
}
