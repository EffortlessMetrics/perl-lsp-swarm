//! Parser for Perl debugger stack trace output.
//!
//! This module provides utilities for parsing stack trace output from the Perl debugger
//! into structured [`StackFrame`] representations.

use super::{Source, StackFrame, StackFramePresentationHint};
use crate::parse_origin::{OriginatedParseError, OriginatedParseInput};
use regex::Regex;
use std::sync::LazyLock;
use thiserror::Error;

/// Errors that can occur during stack trace parsing.
#[derive(Debug, Error)]
pub enum StackParseError {
    /// The input format was not recognized.
    #[error("unrecognized stack frame format: {0}")]
    UnrecognizedFormat(String),

    /// A regex pattern failed to compile.
    #[error("regex error: {0}")]
    RegexError(#[from] regex::Error),
}

/// Classifiable portion of [`StackParseError`].
///
/// [`StackParseError::UnrecognizedFormat`] is intentionally absent. That
/// variant is classified only after the caller wraps it with
/// [`crate::parse_origin::OriginatedParseInput`].
#[derive(Debug, Clone, Copy)]
pub enum FixedOriginStackParseError<'a> {
    /// Internal constant regex failed to compile — adapter bug.
    RegexError(&'a regex::Error),
}

impl StackParseError {
    /// Returns the fixed-origin view when the variant does not depend on parse mode.
    #[must_use]
    pub fn as_fixed_origin(&self) -> Option<FixedOriginStackParseError<'_>> {
        match self {
            Self::RegexError(error) => Some(FixedOriginStackParseError::RegexError(error)),
            Self::UnrecognizedFormat(_) => None,
        }
    }
}

// Compiled regex patterns for stack trace parsing.
// These patterns are extracted from the perl-dap debug_adapter.rs implementation.
// Stored as Results to avoid panics; compile failure treated as "no match".

/// Pattern for parsing context information from debugger output.
/// Matches formats like:
/// - `Package::func(file.pl:42):`
/// - `main::(script.pl):42:`
static CONTEXT_RE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    // File paths may contain spaces, parentheses, and `:` (including a Windows
    // drive prefix). Lazy `.+?` expands to the final `:<line>` delimiter, mirroring
    // `debug_adapter/patterns.rs::context_re`.
    Regex::new(
        r"^(?:(?P<func>[A-Za-z_][\w:]*+?)(?:::)?(?:\((?P<file>.+?):(?P<line>\d+)\):?|__ANON__)|main::(?:\((?P<file2_paren>.+?)\)|(?P<file2>.+?)):(?P<line2>\d+):?)",
    )
});

/// Pattern for parsing standard stack frame output.
/// Matches formats like:
/// - `  @ = Package::func called from file 'path/file.pl' line 42`
/// - `  #0  main::foo at script.pl line 10`
static STACK_FRAME_RE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r"^\s*#?\s*(?P<frame>\d+)?\s+(?P<func>[A-Za-z_][\w:]*+?)(?:\s+called)?\s+at\s+(?P<file>.+?)\s+line\s+(?P<line>\d+)",
    )
});

/// Pattern for Perl debugger 'T' command output (verbose backtrace).
/// Matches formats like:
/// - `$ = My::Module::method(arg1, arg2) called from file `/path/file.pm' line 123`
static VERBOSE_FRAME_RE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r"^\s*[\$\@\.]\s*=\s*(?P<func>[A-Za-z_][\w:]*+?)\((?P<args>.*)\)\s+called\s+from\s+file\s+[`'](?P<file>[^'`]+)[`']\s+line\s+(?P<line>\d+)",
    )
});

/// Pattern for simple 'T' command format.
/// Matches formats like:
/// - `. = My::Module::method() called from '-e' line 1`
static SIMPLE_FRAME_RE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r"^\s*[\$\@\.]\s*=\s*(?P<func>[A-Za-z_][\w:]*+?)\s*\(\)\s+called\s+from\s+[`'](?P<file>[^'`]+)[`']\s+line\s+(?P<line>\d+)",
    )
});

/// Pattern for bare 'T' command frames without an argument list.
/// Matches formats like:
/// - `@ = DB::DB called from file 'script.pl' line 9`
/// - `$ = main called from file `script.pl' line 13`
///
/// perl5db's `T` report prints the debugger's own `DB::DB` frame — and any
/// argument-less user frame — without the `(...)` argument list that
/// VERBOSE_FRAME_RE and SIMPLE_FRAME_RE require (#17171). The frame's
/// `called from` position is the line execution is actually suspended on,
/// which the first *user* frame of the same report lacks.
static BARE_FRAME_RE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r"^\s*[\$\@\.]\s*=\s*(?P<func>[A-Za-z_][\w:]*+?)\s+called\s+from\s+(?:file\s+)?[`'](?P<file>[^'`]+)[`']\s+line\s+(?P<line>\d+)",
    )
});

/// Pattern for eval context in stack traces.
/// Matches formats like:
/// - `(eval 10)[/path/file.pm:42]`
static EVAL_CONTEXT_RE: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"^\(eval\s+(?P<eval_num>\d+)\)\[(?P<file>.+?):(?P<line>\d+)\]"));

/// Pattern for extracting a best-effort function name from stack-like lines
/// that do not include source location information.
static UNKNOWN_FRAME_NAME_RE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:#\s*\d+\s+)?(?:[\$\@\.]\s*=\s*)?(?P<func>[A-Za-z_][\w:]*+?)\b")
});

// Accessor functions for regexes
fn context_re() -> Option<&'static Regex> {
    CONTEXT_RE.as_ref().ok()
}
fn stack_frame_re() -> Option<&'static Regex> {
    STACK_FRAME_RE.as_ref().ok()
}
fn verbose_frame_re() -> Option<&'static Regex> {
    VERBOSE_FRAME_RE.as_ref().ok()
}
fn simple_frame_re() -> Option<&'static Regex> {
    SIMPLE_FRAME_RE.as_ref().ok()
}
fn bare_frame_re() -> Option<&'static Regex> {
    BARE_FRAME_RE.as_ref().ok()
}
fn eval_context_re() -> Option<&'static Regex> {
    EVAL_CONTEXT_RE.as_ref().ok()
}
fn unknown_frame_name_re() -> Option<&'static Regex> {
    UNKNOWN_FRAME_NAME_RE.as_ref().ok()
}

/// Split a verbose debugger argument list without breaking nested expressions or quotes.
pub(crate) fn parse_frame_arguments(raw: &str) -> Vec<String> {
    let mut arguments = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut escaped = false;
    let mut nesting = 0_u32;

    for character in raw.chars() {
        if escaped {
            current.push(character);
            escaped = false;
            continue;
        }

        if quote.is_some() && character == '\\' {
            current.push(character);
            escaped = true;
            continue;
        }

        if let Some(active_quote) = quote {
            current.push(character);
            if character == active_quote {
                quote = None;
            }
            continue;
        }

        match character {
            '\'' | '"' => {
                quote = Some(character);
                current.push(character);
            }
            '(' | '[' | '{' => {
                nesting = nesting.saturating_add(1);
                current.push(character);
            }
            ')' | ']' | '}' => {
                nesting = nesting.saturating_sub(1);
                current.push(character);
            }
            ',' if nesting == 0 => {
                let argument = current.trim();
                if !argument.is_empty() {
                    arguments.push(argument.to_string());
                }
                current.clear();
            }
            _ => current.push(character),
        }
    }

    let argument = current.trim();
    if !argument.is_empty() {
        arguments.push(argument.to_string());
    }

    arguments
}

/// Parser for Perl debugger stack trace output.
///
/// This parser converts text output from the Perl debugger's stack trace
/// commands (`T`, `y`, etc.) into structured [`StackFrame`] representations.
#[derive(Debug, Default)]
pub struct PerlStackParser {
    /// Whether to include frames with no source location
    include_unknown_frames: bool,
    /// Whether to assign IDs automatically
    auto_assign_ids: bool,
    /// Starting ID used to reset auto-assignment for each new trace.
    starting_id: i64,
    /// Starting ID for auto-assignment
    next_id: i64,
}

impl PerlStackParser {
    /// Creates a new stack parser with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self { include_unknown_frames: false, auto_assign_ids: true, starting_id: 1, next_id: 1 }
    }

    /// Sets whether to include frames with no source location.
    #[must_use]
    pub fn with_unknown_frames(mut self, include: bool) -> Self {
        self.include_unknown_frames = include;
        self
    }

    /// Sets whether to auto-assign frame IDs.
    #[must_use]
    pub fn with_auto_ids(mut self, auto: bool) -> Self {
        self.auto_assign_ids = auto;
        self
    }

    /// Sets the starting ID for auto-assignment.
    #[must_use]
    pub fn with_starting_id(mut self, id: i64) -> Self {
        self.starting_id = id;
        self.next_id = id;
        self
    }

    /// Parses a single originated stack-frame line.
    ///
    /// Origin is taken from `input`; this method does not inspect the payload
    /// text to choose a category.
    ///
    /// # Errors
    ///
    /// Returns [`StackParseError::UnrecognizedFormat`] wrapped with the
    /// supplied origin when the line matches no known frame grammar.
    pub fn parse_frame_originated(
        &mut self,
        input: OriginatedParseInput<'_>,
        id: i64,
    ) -> Result<StackFrame, OriginatedParseError<StackParseError>> {
        self.parse_frame(input.text(), id).ok_or_else(|| {
            input.attach(StackParseError::UnrecognizedFormat(input.text().to_string()))
        })
    }

    /// Parses a single stack frame line.
    ///
    /// # Arguments
    ///
    /// * `line` - A line from stack trace output
    /// * `id` - The frame ID to assign (ignored if auto_assign_ids is true)
    ///
    /// # Returns
    ///
    /// A parsed [`StackFrame`] if the line matches a known format.
    pub fn parse_frame(&mut self, line: &str, id: i64) -> Option<StackFrame> {
        let line = line.trim();

        // Try verbose backtrace format first
        if let Some(caps) = verbose_frame_re().and_then(|re| re.captures(line)) {
            return self.build_frame_from_captures(&caps, id, true);
        }

        // Try simple frame format
        if let Some(caps) = simple_frame_re().and_then(|re| re.captures(line)) {
            return self.build_frame_from_captures(&caps, id, false);
        }

        // Try bare frame format (no argument list)
        if let Some(caps) = bare_frame_re().and_then(|re| re.captures(line)) {
            return self.build_frame_from_captures(&caps, id, false);
        }

        // Try standard stack frame format
        if let Some(caps) = stack_frame_re().and_then(|re| re.captures(line)) {
            return self.build_frame_from_captures(&caps, id, false);
        }

        // Try context format
        if let Some(caps) = context_re().and_then(|re| re.captures(line)) {
            return self.build_frame_from_context(&caps, id);
        }

        // Try eval context
        if let Some(caps) = eval_context_re().and_then(|re| re.captures(line)) {
            return self.build_eval_frame(&caps, id);
        }

        if self.include_unknown_frames && Self::looks_like_frame(line) {
            return Some(self.build_unknown_frame(line, id));
        }

        None
    }

    fn resolve_frame_id(&mut self, provided_id: i64) -> i64 {
        if self.auto_assign_ids {
            let id = self.next_id;
            self.next_id += 1;
            id
        } else {
            provided_id
        }
    }

    /// Builds a frame from regex captures.
    fn build_frame_from_captures(
        &mut self,
        caps: &regex::Captures<'_>,
        provided_id: i64,
        has_args: bool,
    ) -> Option<StackFrame> {
        let func = caps.name("func")?.as_str();
        let file = caps.name("file")?.as_str();
        let line_str = caps.name("line")?.as_str();
        let line: i64 = line_str.parse().ok()?;

        // Use frame number from capture if available, otherwise use provided/auto ID
        let id = if self.auto_assign_ids {
            self.resolve_frame_id(provided_id)
        } else if let Some(frame_num) = caps.name("frame") {
            frame_num.as_str().parse().unwrap_or(provided_id)
        } else {
            provided_id
        };

        let source = Source::new(file);
        let arguments = if has_args {
            caps.name("args").map_or_else(Vec::new, |value| parse_frame_arguments(value.as_str()))
        } else {
            Vec::new()
        };
        let frame = StackFrame::new(id, func, Some(source), line).with_arguments(arguments);

        Some(frame)
    }

    /// Builds a frame from context regex captures.
    fn build_frame_from_context(
        &mut self,
        caps: &regex::Captures<'_>,
        provided_id: i64,
    ) -> Option<StackFrame> {
        // Get function name, defaulting to "main" if not present
        let func = caps.name("func").map_or("main", |m| m.as_str());

        // Get file from either capture group
        let file = caps
            .name("file")
            .or_else(|| caps.name("file2_paren"))
            .or_else(|| caps.name("file2"))?
            .as_str();

        // Reject blank/whitespace-only file captures (e.g. "main:: :42:")
        if file.trim().is_empty() {
            return None;
        }

        // Get line from either capture group
        let line_str = caps.name("line").or_else(|| caps.name("line2"))?.as_str();
        let line: i64 = line_str.parse().ok()?;

        let id = self.resolve_frame_id(provided_id);

        let source = Source::new(file);
        let frame = StackFrame::new(id, func, Some(source), line);

        Some(frame)
    }

    /// Builds an eval frame from regex captures.
    fn build_eval_frame(
        &mut self,
        caps: &regex::Captures<'_>,
        provided_id: i64,
    ) -> Option<StackFrame> {
        let eval_num = caps.name("eval_num")?.as_str();
        let file = caps.name("file")?.as_str();
        let line_str = caps.name("line")?.as_str();
        let line: i64 = line_str.parse().ok()?;

        let id = self.resolve_frame_id(provided_id);

        let name = format!("(eval {})", eval_num);
        let source = Source::new(file).with_origin("eval");
        let frame = StackFrame::new(id, name, Some(source), line)
            .with_presentation_hint(StackFramePresentationHint::Label);

        Some(frame)
    }

    /// Builds a best-effort frame for stack-like lines missing source location.
    fn build_unknown_frame(&mut self, line: &str, provided_id: i64) -> StackFrame {
        let id = self.resolve_frame_id(provided_id);

        let name = unknown_frame_name_re()
            .and_then(|re| re.captures(line))
            .and_then(|caps| caps.name("func"))
            .map(|m| m.as_str().to_string())
            .unwrap_or_else(|| "<unknown>".to_string());

        StackFrame::new(id, name, None, 0)
    }

    /// Parses originated multi-line stack trace output.
    ///
    /// Unrecognized lines are skipped, matching [`Self::parse_stack_trace`].
    /// Each skipped line still crosses the origin boundary so callers can
    /// classify it separately without changing the success set.
    pub fn parse_stack_trace_originated(
        &mut self,
        input: OriginatedParseInput<'_>,
    ) -> Vec<StackFrame> {
        // Reset auto-ID counter for new trace
        if self.auto_assign_ids {
            self.next_id = self.starting_id;
        }

        input
            .text()
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                if line.is_empty() {
                    return None;
                }
                self.parse_frame_originated(input.with_text(line), 0).ok()
            })
            .collect()
    }

    /// Parses multi-line stack trace output.
    ///
    /// # Arguments
    ///
    /// * `output` - Multi-line debugger output from 'T' command
    ///
    /// # Returns
    ///
    /// A vector of parsed stack frames, ordered from innermost to outermost.
    pub fn parse_stack_trace(&mut self, output: &str) -> Vec<StackFrame> {
        // Reset auto-ID counter for new trace
        if self.auto_assign_ids {
            self.next_id = self.starting_id;
        }

        let frames: Vec<StackFrame> = output
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                if line.is_empty() {
                    return None;
                }
                self.parse_frame(line, 0)
            })
            .collect();

        frames
    }

    /// Parses context information from a debugger prompt line.
    ///
    /// This is useful for determining the current execution position
    /// from the debugger's status output.
    ///
    /// # Arguments
    ///
    /// * `line` - A line containing context information
    ///
    /// # Returns
    ///
    /// A tuple of (function, file, line) if parsed successfully.
    pub fn parse_context(&self, line: &str) -> Option<(String, String, i64)> {
        let line = line.trim();
        if let Some(caps) = context_re().and_then(|re| re.captures(line)) {
            let func_raw = caps.name("func").map_or("main", |m| m.as_str());
            let func = func_raw.strip_suffix("::").unwrap_or(func_raw).to_string();
            let file = caps
                .name("file")
                .or_else(|| caps.name("file2_paren"))
                .or_else(|| caps.name("file2"))?
                .as_str()
                .to_string();
            // Reject blank/whitespace-only file captures (e.g. "main:: :42:")
            if file.trim().is_empty() {
                return None;
            }
            let line_str = caps.name("line").or_else(|| caps.name("line2"))?.as_str();
            let line: i64 = line_str.parse().ok()?;

            return Some((func, file, line));
        }

        None
    }

    /// Determines if a line looks like a stack frame.
    ///
    /// This can be used for filtering lines before full parsing.
    #[must_use]
    pub fn looks_like_frame(line: &str) -> bool {
        let line = line.trim();
        let sigil_assignment_like = |sigil| line.starts_with(sigil) && line.contains(" = ");
        let hash_frame_like = line.strip_prefix('#').is_some_and(|rest| {
            rest.trim_start().chars().next().is_some_and(|c| c.is_ascii_digit())
        });

        // Check for common patterns
        line.contains(" at ") && line.contains(" line ")
            || line.contains(" called from ")
            || sigil_assignment_like('$')
            || sigil_assignment_like('@')
            || sigil_assignment_like('.')
            || hash_frame_like
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_standard_frame() {
        use perl_tdd_support::must_some;
        let mut parser = PerlStackParser::new();
        let line = "  #0  main::foo at script.pl line 10";
        let frame = must_some(parser.parse_frame(line, 0));
        assert_eq!(frame.name, "main::foo");
        assert_eq!(frame.line, 10);
        assert_eq!(frame.file_path(), Some("script.pl"));
    }

    #[test]
    fn test_parse_verbose_frame() {
        use perl_tdd_support::must_some;
        let mut parser = PerlStackParser::new();
        let line =
            "$ = My::Module::method('arg1', 'arg2') called from file `/lib/My/Module.pm' line 42";
        let frame = must_some(parser.parse_frame(line, 0));
        assert_eq!(frame.name, "My::Module::method");
        assert_eq!(frame.line, 42);
        assert_eq!(frame.file_path(), Some("/lib/My/Module.pm"));
        assert_eq!(frame.arguments, vec!["'arg1'", "'arg2'"]);
    }

    #[test]
    fn test_parse_verbose_frame_preserves_nested_and_quoted_arguments() {
        use perl_tdd_support::must_some;
        let mut parser = PerlStackParser::new();
        let line =
            "$ = main::run(foo($value, {x => [1, 2]}), \")\") called from file `script.pl' line 7";
        let frame = must_some(parser.parse_frame(line, 0));
        assert_eq!(frame.arguments, vec!["foo($value, {x => [1, 2]})", "\")\""]);
    }

    #[test]
    fn test_parse_simple_frame() {
        use perl_tdd_support::must_some;
        let mut parser = PerlStackParser::new();
        let line = ". = main::run() called from '-e' line 1";
        let frame = must_some(parser.parse_frame(line, 0));
        assert_eq!(frame.name, "main::run");
        assert_eq!(frame.line, 1);
    }

    #[test]
    fn test_parse_context_with_package() {
        use perl_tdd_support::must_some;
        let mut parser = PerlStackParser::new();
        // Use the standard frame format which is well-supported
        let line = "  #0  My::Package::subname at file.pl line 25";
        let frame = must_some(parser.parse_frame(line, 0));
        assert_eq!(frame.name, "My::Package::subname");
        assert_eq!(frame.line, 25);
    }

    #[test]
    fn test_parse_context_main() {
        use perl_tdd_support::must_some;
        let mut parser = PerlStackParser::new();
        let line = "main::(script.pl):42:";
        let frame = must_some(parser.parse_frame(line, 0));
        assert_eq!(frame.name, "main");
        assert_eq!(frame.line, 42);
    }

    #[test]
    fn test_parse_context_main_with_spaces_in_file() {
        use perl_tdd_support::must_some;
        let mut parser = PerlStackParser::new();
        let line = "main::(script with space.pl):42:";
        let frame = must_some(parser.parse_frame(line, 0));
        assert_eq!(frame.name, "main");
        assert_eq!(frame.line, 42);
        assert_eq!(frame.file_path(), Some("script with space.pl"));
    }

    #[test]
    fn test_parse_context_main_without_parentheses_allows_spaces_in_file() {
        use perl_tdd_support::must_some;
        let mut parser = PerlStackParser::new();
        let line = "main::script with space.pl:42:";
        let frame = must_some(parser.parse_frame(line, 0));
        assert_eq!(frame.name, "main");
        assert_eq!(frame.line, 42);
        assert_eq!(frame.file_path(), Some("script with space.pl"));
    }

    #[test]
    fn test_parse_eval_context() {
        use perl_tdd_support::must_some;
        let mut parser = PerlStackParser::new();
        let line = "(eval 10)[/path/to/file.pm:42]";
        let frame = must_some(parser.parse_frame(line, 0));
        assert!(frame.name.contains("eval 10"));
        assert_eq!(frame.line, 42);
        assert!(frame.source.as_ref().is_some_and(|s| s.is_eval()));
    }

    #[test]
    fn test_parse_context_windows_drive_letter_in_parens() {
        use perl_tdd_support::must_some;
        let parser = PerlStackParser::new();
        let (func, file, line) = must_some(parser.parse_context(r"main::(C:\proj\script.pl:10):"));
        assert_eq!(func, "main");
        assert_eq!(file, r"C:\proj\script.pl");
        assert_eq!(line, 10);
    }

    #[test]
    fn test_parse_context_package_func_windows_drive_path() {
        use perl_tdd_support::must_some;
        let parser = PerlStackParser::new();
        let (func, file, line) = must_some(parser.parse_context(r"Foo::bar(C:\x\y.pm:3):"));
        assert_eq!(func, "Foo::bar");
        assert_eq!(file, r"C:\x\y.pm");
        assert_eq!(line, 3);
    }

    #[test]
    fn test_parse_eval_context_windows_drive_path() {
        use perl_tdd_support::must_some;
        let mut parser = PerlStackParser::new();
        let frame = must_some(parser.parse_frame(r"(eval 4)[C:\proj\s.pl:25]", 0));
        assert!(frame.name.contains("eval 4"));
        assert_eq!(frame.line, 25);
        assert_eq!(frame.file_path(), Some(r"C:\proj\s.pl"));
    }

    #[test]
    fn test_parse_stack_trace_multi_line() {
        let mut parser = PerlStackParser::new();
        let output = r#"
$ = My::Module::foo() called from file `/lib/My/Module.pm' line 10
$ = My::Module::bar() called from file `/lib/My/Module.pm' line 20
$ = main::run() called from file `script.pl' line 5
"#;

        let frames = parser.parse_stack_trace(output);

        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].name, "My::Module::foo");
        assert_eq!(frames[1].name, "My::Module::bar");
        assert_eq!(frames[2].name, "main::run");

        // Check IDs are sequential
        assert_eq!(frames[0].id, 1);
        assert_eq!(frames[1].id, 2);
        assert_eq!(frames[2].id, 3);
    }

    #[test]
    fn test_parse_bare_t_frame_without_argument_list() {
        use perl_tdd_support::must_some;
        let mut parser = PerlStackParser::new();
        // perl5db's `T` prints the debugger's own frame — and argument-less
        // user frames — without a `(...)` argument list (#17171).
        let frame = must_some(
            parser.parse_frame("@ = DB::DB called from file 'F:/dbg/hello.pl' line 9", 0),
        );
        assert_eq!(frame.name, "DB::DB");
        assert_eq!(frame.line, 9);
        assert_eq!(frame.file_path(), Some("F:/dbg/hello.pl"));
    }

    #[test]
    fn test_parse_bare_t_frame_with_backquoted_file_and_no_args() {
        use perl_tdd_support::must_some;
        let mut parser = PerlStackParser::new();
        let frame =
            must_some(parser.parse_frame("$ = main called from file `script.pl' line 13", 0));
        assert_eq!(frame.name, "main");
        assert_eq!(frame.line, 13);
        assert_eq!(frame.file_path(), Some("script.pl"));
    }

    #[test]
    fn test_parse_stack_trace_multi_line_with_debugger_frame() {
        let mut parser = PerlStackParser::new();
        // A suspension inside a called sub: the debugger frame carries the
        // suspension line, the user frame carries only the caller line.
        let output = r#"
@ = DB::DB called from file 'hello.pl' line 9
$ = main::add(2, 3) called from file 'hello.pl' line 12
"#;
        let frames = parser.parse_stack_trace(output);
        assert_eq!(frames.len(), 2, "both T frames must parse: {frames:?}");
        assert_eq!(frames[0].name, "DB::DB");
        assert_eq!(frames[0].line, 9);
        assert_eq!(frames[1].name, "main::add");
        assert_eq!(frames[1].line, 12);
        assert_eq!(
            frames[1].arguments,
            vec!["2".to_string(), "3".to_string()],
            "verbose frames keep their argument capture"
        );
    }

    #[test]
    fn test_parse_context_method() {
        use perl_tdd_support::must_some;
        let parser = PerlStackParser::new();

        // The context regex expects formats like:
        // Package::func::(file.pm:100): or main::(file.pm):100:
        let result = must_some(parser.parse_context("main::(file.pm):100:"));

        let (func, file, line) = result;
        assert_eq!(func, "main");
        assert_eq!(file, "file.pm");
        assert_eq!(line, 100);
    }

    #[test]
    fn test_parse_context_trims_surrounding_whitespace() {
        use perl_tdd_support::must_some;
        let parser = PerlStackParser::new();
        let (func, file, line) = must_some(parser.parse_context("  main::(file.pm):100:  "));
        assert_eq!(func, "main");
        assert_eq!(file, "file.pm");
        assert_eq!(line, 100);
    }

    #[test]
    fn test_looks_like_frame() {
        assert!(PerlStackParser::looks_like_frame("  #0  main::foo at script.pl line 10"));
        assert!(PerlStackParser::looks_like_frame("# 0  main::foo at script.pl line 10"));
        assert!(PerlStackParser::looks_like_frame("$ = foo() called from file 'x' line 1"));
        assert!(!PerlStackParser::looks_like_frame("some random text"));
        assert!(!PerlStackParser::looks_like_frame(""));
    }

    #[test]
    fn test_auto_id_assignment() {
        let mut parser = PerlStackParser::new().with_starting_id(100);

        let frame1 = parser.parse_frame("  #0  main::foo at a.pl line 1", 0);
        let frame2 = parser.parse_frame("  #1  main::bar at b.pl line 2", 0);

        assert_eq!(frame1.map(|f| f.id), Some(100));
        assert_eq!(frame2.map(|f| f.id), Some(101));
    }

    #[test]
    fn test_parse_stack_trace_respects_custom_starting_id() {
        let mut parser = PerlStackParser::new().with_starting_id(42);
        let output = "  #0  main::foo at a.pl line 1\n  #1  main::bar at b.pl line 2";

        let frames = parser.parse_stack_trace(output);

        assert_eq!(frames.first().map(|f| f.id), Some(42));
        assert_eq!(frames.get(1).map(|f| f.id), Some(43));
    }

    #[test]
    fn test_parse_stack_trace_resets_to_custom_starting_id_between_calls() {
        let mut parser = PerlStackParser::new().with_starting_id(7);
        let output = "  #0  main::foo at a.pl line 1";

        let first = parser.parse_stack_trace(output);
        let second = parser.parse_stack_trace(output);

        assert_eq!(first.first().map(|f| f.id), Some(7));
        assert_eq!(second.first().map(|f| f.id), Some(7));
    }

    #[test]
    fn test_manual_id_assignment() {
        let mut parser = PerlStackParser::new().with_auto_ids(false);

        let frame = parser.parse_frame("  #5  main::foo at a.pl line 1", 0);

        // Should use the frame number from the capture
        assert_eq!(frame.map(|f| f.id), Some(5));
    }

    #[test]
    fn test_manual_id_assignment_for_context_and_eval_frames() {
        use perl_tdd_support::must_some;
        let mut parser = PerlStackParser::new().with_auto_ids(false);

        let context = must_some(parser.parse_frame("main::(script.pl):42:", 77));
        let eval = must_some(parser.parse_frame("(eval 10)[/path/to/file.pm:42]", 88));

        assert_eq!(context.id, 77);
        assert_eq!(eval.id, 88);
    }

    #[test]
    fn test_parse_unrecognized() {
        let mut parser = PerlStackParser::new();

        let frame = parser.parse_frame("this is not a stack frame", 0);
        assert!(frame.is_none());
    }

    #[test]
    fn test_parse_unknown_frame_when_enabled() {
        use perl_tdd_support::must_some;
        let mut parser = PerlStackParser::new().with_unknown_frames(true);

        let frame = must_some(parser.parse_frame("#2 DB::DB", 42));
        assert_eq!(frame.name, "DB::DB");
        assert_eq!(frame.line, 0);
        assert!(frame.source.is_none());
        assert_eq!(frame.id, 1);
    }

    #[test]
    fn test_parse_unknown_frame_when_disabled() {
        let mut parser = PerlStackParser::new();
        assert!(parser.parse_frame("#2 DB::DB", 42).is_none());
    }

    #[test]
    fn test_parse_stack_trace_includes_unknown_when_enabled() {
        let mut parser = PerlStackParser::new().with_unknown_frames(true);
        let output = r#"
#0 DB::DB
  #1  main::foo at script.pl line 10
"#;

        let frames = parser.parse_stack_trace(output);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].name, "DB::DB");
        assert_eq!(frames[1].name, "main::foo");
    }

    #[test]
    fn test_parse_standard_frame_with_space_in_file_path() {
        use perl_tdd_support::must_some;
        let mut parser = PerlStackParser::new();
        let line = "  #0  main::foo at /tmp/My Project/script.pl line 10";
        let frame = must_some(parser.parse_frame(line, 0));
        assert_eq!(frame.name, "main::foo");
        assert_eq!(frame.line, 10);
        assert_eq!(frame.file_path(), Some("/tmp/My Project/script.pl"));
    }
}
