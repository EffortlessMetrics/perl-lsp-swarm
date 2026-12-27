//! Breakpoint validation using AST analysis
//!
//! This module provides AST-based validation for breakpoint locations.
//! It checks whether a given line number contains executable code or is
//! a non-executable location like a comment, blank line, or heredoc interior.

use super::BreakpointError;
use perl_parser::Parser;
use perl_parser::ast::{Node, NodeKind};
use perl_position_tracking::LineRecordTable;

/// Reason why a breakpoint was rejected or adjusted
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidationReason {
    /// The line is blank (whitespace only)
    BlankLine,
    /// The line contains only comments
    CommentLine,
    /// The breakpoint is inside heredoc content
    HeredocInterior,
    /// The line is inside a POD documentation section
    PodLine,
    /// The line number exceeds the file length
    LineOutOfRange,
    /// Unable to parse the source file
    ParseError,
    /// A conditional breakpoint expression is invalid
    InvalidCondition,
}

impl std::fmt::Display for ValidationReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ValidationReason::BlankLine => write!(f, "Breakpoint set on blank line"),
            ValidationReason::CommentLine => write!(f, "Breakpoint set on comment or blank line"),
            ValidationReason::HeredocInterior => write!(f, "Breakpoint set inside heredoc content"),
            ValidationReason::PodLine => write!(f, "Breakpoint set inside POD documentation"),
            ValidationReason::LineOutOfRange => write!(f, "Line number exceeds file length"),
            ValidationReason::ParseError => write!(f, "Unable to parse source file"),
            ValidationReason::InvalidCondition => {
                write!(f, "Conditional breakpoint expression is invalid")
            }
        }
    }
}

/// Result of breakpoint validation
#[derive(Debug, Clone)]
pub struct BreakpointValidation {
    /// Whether the breakpoint is valid and can be set
    pub verified: bool,
    /// The line number (may be adjusted to nearest valid line)
    pub line: i64,
    /// Column number (optional)
    pub column: Option<i64>,
    /// Reason for rejection if not verified
    pub reason: Option<ValidationReason>,
    /// Human-readable message describing the validation result
    pub message: Option<String>,
}

impl BreakpointValidation {
    /// Create a successful validation result
    pub fn verified(line: i64, column: Option<i64>) -> Self {
        Self { verified: true, line, column, reason: None, message: None }
    }

    /// Create a failed validation result
    pub fn rejected(line: i64, reason: ValidationReason) -> Self {
        let message = Some(reason.to_string());
        Self { verified: false, line, column: None, reason: Some(reason), message }
    }

    /// Create a validation result with an adjusted line
    pub fn adjusted(new_line: i64, reason: ValidationReason) -> Self {
        let message = Some(format!("{}, adjusted to line {}", reason, new_line));
        Self { verified: true, line: new_line, column: None, reason: Some(reason), message }
    }
}

/// Trait for breakpoint validation
pub trait BreakpointValidator {
    /// Validate a breakpoint at the given line number (1-based)
    fn validate(&self, line: i64) -> BreakpointValidation;

    /// Validate a breakpoint with optional column
    fn validate_with_column(&self, line: i64, column: Option<i64>) -> BreakpointValidation;

    /// Check if a line contains executable code
    fn is_executable_line(&self, line: i64) -> bool;

    /// Validate a conditional breakpoint expression
    ///
    /// Checks that the condition string is a syntactically valid Perl expression
    /// that can be used as a breakpoint condition.
    fn validate_condition(&self, line: i64, condition: &str) -> BreakpointValidation;
}

/// A byte range representing start (inclusive) and end (exclusive) offsets
#[derive(Debug, Clone, Copy)]
struct ByteRange {
    start: usize,
    end: usize,
}

/// AST-based breakpoint validator
///
/// Uses the Perl parser to build an AST and validate breakpoint locations
/// against the parsed structure.
pub struct AstBreakpointValidator {
    /// The parsed AST
    ast: Node,
    /// Canonical LF-only source rows for the exact parsed text (#10524).
    ///
    /// Perl and `perl5db` number lines by LF only, so VT, FF, bare CR, NEL,
    /// LS, and PS are row content here, never row breaks.
    lines: LineRecordTable,
    /// Original source code
    source: String,
    /// Byte ranges of POD sections (=head1 ... =cut)
    pod_regions: Vec<ByteRange>,
}

impl AstBreakpointValidator {
    /// Create a new validator for the given source code
    ///
    /// # Arguments
    ///
    /// * `source` - The Perl source code to validate against
    ///
    /// # Errors
    ///
    /// Returns an error if the source cannot be parsed.
    pub fn new(source: &str) -> Result<Self, BreakpointError> {
        let mut parser = Parser::new(source);
        let ast = parser.parse().map_err(|e| BreakpointError::ParseError(format!("{:?}", e)))?;
        let lines: LineRecordTable =
            source.parse().map_err(|e| BreakpointError::ParseError(format!("{e}")))?;
        Ok(Self::from_parts(ast, lines, source))
    }

    /// Assemble a validator from its AST and source rows for the same text.
    fn from_parts(ast: Node, lines: LineRecordTable, source: &str) -> Self {
        let pod_regions = Self::pod_regions_in(source, &lines);
        Self { ast, lines, source: source.to_string(), pod_regions }
    }

    /// The source rows every breakpoint line is resolved against.
    pub(crate) fn line_table(&self) -> &LineRecordTable {
        &self.lines
    }

    /// Scan source text for POD documentation regions.
    ///
    /// POD begins with a line matching `=<directive>` (e.g. `=head1`, `=pod`, `=over`)
    /// at column 0 (or after a newline) and ends with `=cut` on its own line.
    /// If no `=cut` is found the POD extends to EOF.
    #[cfg(test)]
    fn find_pod_regions(source: &str) -> Vec<ByteRange> {
        match source.parse::<LineRecordTable>() {
            Ok(lines) => Self::pod_regions_in(source, &lines),
            Err(_) => Vec::new(),
        }
    }

    /// POD regions found by walking the same LF-only rows as breakpoints.
    fn pod_regions_in(source: &str, lines: &LineRecordTable) -> Vec<ByteRange> {
        let mut regions = Vec::new();
        let mut pod_start: Option<usize> = None;

        for record in lines.records() {
            let line = record.content_str(source).unwrap_or_default();
            let trimmed = line.trim_end_matches('\r');
            if pod_start.is_some() {
                // We are inside a POD section -- look for =cut
                if trimmed == "=cut"
                    && let Some(start) = pod_start.take()
                {
                    regions.push(ByteRange { start, end: record.content_end_byte() });
                }
            } else if Self::is_pod_directive(trimmed) {
                pod_start = Some(record.start_byte());
            }
        }

        // If POD was never closed, extend to EOF
        if let Some(start) = pod_start {
            regions.push(ByteRange { start, end: source.len() });
        }

        regions
    }

    /// Returns `true` when `line` (already trimmed of trailing CR/LF) looks
    /// like a POD directive that opens a documentation section.
    fn is_pod_directive(line: &str) -> bool {
        // POD directives: =head1-4, =pod, =over, =back, =begin, =end, =for, =encoding, =item
        // Must start with '=' followed by a letter.
        if !line.starts_with('=') {
            return false;
        }
        let after_eq = &line[1..];
        // Must start with an ASCII letter to be a POD directive
        after_eq.starts_with(|c: char| c.is_ascii_alphabetic())
    }

    /// Check if a byte offset falls inside any POD region
    fn is_inside_pod_region(&self, byte_offset: usize) -> bool {
        self.pod_regions.iter().any(|r| byte_offset >= r.start && byte_offset < r.end)
    }

    /// Get the line range (start byte, end byte) for a given 1-based line number
    fn line_byte_range(&self, line: i64) -> Option<(usize, usize)> {
        let line_idx = usize::try_from((line - 1).max(0)).ok()?;
        let record = self.lines.record(line_idx)?;
        Some((record.start_byte(), record.separator_end_byte()))
    }

    /// Check if a line contains only comments or whitespace
    fn is_comment_or_blank_line(&self, line_start: usize, line_end: usize) -> bool {
        let line_text = &self.source[line_start..line_end.min(self.source.len())];

        // Fast path: Check if blank (only whitespace)
        if line_text.trim().is_empty() {
            return true;
        }

        // Fast path: Check if comment (starts with # after whitespace)
        if line_text.trim_start().starts_with('#') {
            return true;
        }

        // AST-based validation: Check if line contains only comment nodes
        self.has_only_comments_in_range(line_start, line_end)
    }

    /// Check if all nodes in a range are comments
    ///
    /// Note: Comments are stripped during lexing and not represented in the AST.
    /// The fast path in `is_comment_or_blank_line` handles comment detection.
    /// This function checks if there are no executable nodes in the range.
    fn has_only_comments_in_range(&self, start: usize, end: usize) -> bool {
        self.has_only_comments_in_range_node(&self.ast, start, end)
    }

    fn has_only_comments_in_range_node(&self, node: &Node, start: usize, end: usize) -> bool {
        // Check if node overlaps with line range
        if node.location.start >= end || node.location.end <= start {
            return false;
        }

        match &node.kind {
            NodeKind::Program { statements } => {
                // Get all breakpoint-eligible nodes that overlap with the line range.
                // safe_for_breakpoint() excludes compile-time constructs (Use, No),
                // __DATA__ sections, format headers, and error-recovery artifacts.
                let nodes_in_range: Vec<_> = statements
                    .iter()
                    .filter(|s| {
                        s.location.start < end
                            && s.location.end > start
                            && s.kind.safe_for_breakpoint()
                    })
                    .collect();

                // If no breakpoint-eligible AST nodes in range, treat as non-executable
                nodes_in_range.is_empty()
            }
            // Any other node type means there's executable code
            _ => false,
        }
    }

    /// Check if a byte offset is inside a heredoc interior (body content)
    fn is_inside_heredoc_interior(&self, byte_offset: usize) -> bool {
        self.is_inside_heredoc_interior_node(&self.ast, byte_offset)
    }

    #[allow(clippy::only_used_in_recursion)]
    fn is_inside_heredoc_interior_node(&self, node: &Node, byte_offset: usize) -> bool {
        // Check if this is a heredoc with a body span containing the offset
        if let NodeKind::Heredoc { body_span: Some(span), .. } = &node.kind
            && byte_offset >= span.start
            && byte_offset < span.end
        {
            return true;
        }

        // Recursively check all children
        let mut found = false;
        node.for_each_child(|child| {
            if !found && self.is_inside_heredoc_interior_node(child, byte_offset) {
                found = true;
            }
        });
        found
    }
}

impl BreakpointValidator for AstBreakpointValidator {
    fn validate(&self, line: i64) -> BreakpointValidation {
        self.validate_with_column(line, None)
    }

    fn validate_with_column(&self, line: i64, column: Option<i64>) -> BreakpointValidation {
        // Get byte range for the line
        let Some((line_start, line_end)) = self.line_byte_range(line) else {
            return BreakpointValidation::rejected(line, ValidationReason::LineOutOfRange);
        };

        // Validation 1: Inside heredoc interior
        // Check BEFORE comment/blank check because heredoc interior lines have no AST nodes
        // and would otherwise be incorrectly classified as blank/comment lines
        if self.is_inside_heredoc_interior(line_start) {
            return BreakpointValidation::rejected(line, ValidationReason::HeredocInterior);
        }

        // Validation 2: Inside POD documentation section
        // Check BEFORE comment/blank because POD lines have no AST nodes and would otherwise
        // be incorrectly classified as blank or comment lines
        if self.is_inside_pod_region(line_start) {
            return BreakpointValidation::rejected(line, ValidationReason::PodLine);
        }

        // Validation 3: Comment or blank line
        if self.is_comment_or_blank_line(line_start, line_end) {
            // Check if the line is truly blank or just a comment
            let line_text = &self.source[line_start..line_end.min(self.source.len())];
            let reason = if line_text.trim().is_empty() {
                ValidationReason::BlankLine
            } else {
                ValidationReason::CommentLine
            };
            return BreakpointValidation::rejected(line, reason);
        }

        // Breakpoint is valid
        BreakpointValidation::verified(line, column)
    }

    fn is_executable_line(&self, line: i64) -> bool {
        self.validate(line).verified
    }

    fn validate_condition(&self, line: i64, condition: &str) -> BreakpointValidation {
        // First validate the line itself
        let line_result = self.validate(line);
        if !line_result.verified {
            return line_result;
        }

        // Validate the condition expression
        let trimmed = condition.trim();

        // Empty condition is always invalid
        if trimmed.is_empty() {
            return BreakpointValidation::rejected(line, ValidationReason::InvalidCondition);
        }

        // Reject conditions containing dangerous constructs that should not
        // appear in a debug-time expression evaluated on every hit.
        if Self::condition_has_dangerous_construct(trimmed) {
            return BreakpointValidation::rejected(line, ValidationReason::InvalidCondition);
        }

        // Try to parse the condition as a Perl expression.
        // We wrap it in a statement context so the parser can handle it.
        let wrapped = format!("if ({trimmed}) {{ 1; }}");
        let mut parser = Parser::new(&wrapped);
        match parser.parse() {
            Ok(_) => BreakpointValidation::verified(line, None),
            Err(_) => BreakpointValidation::rejected(line, ValidationReason::InvalidCondition),
        }
    }
}

impl AstBreakpointValidator {
    /// Detect dangerous constructs that should not be used in breakpoint conditions.
    ///
    /// Breakpoint conditions are evaluated on every hit and should be pure
    /// expressions without side effects that could alter program state.
    fn condition_has_dangerous_construct(condition: &str) -> bool {
        // System/exec calls
        if condition.contains("system(")
            || condition.contains("exec(")
            || condition.contains("qx(")
            || condition.contains("qx{")
            || condition.contains("qx/")
        {
            return true;
        }

        // Backtick command execution
        if condition.contains('`') {
            return true;
        }

        // File operations that mutate state
        if condition.contains("unlink(")
            || condition.contains("rename(")
            || condition.contains("rmdir(")
            || condition.contains("mkdir(")
        {
            return true;
        }

        // eval string (eval BLOCK is less dangerous but string eval can do anything)
        // We check for `eval "` or `eval '` or `eval $` patterns
        let eval_pattern = condition.find("eval");
        if let Some(idx) = eval_pattern {
            let after = &condition[idx + 4..];
            let after_trimmed = after.trim_start();
            // eval followed by a string/variable (not a block) is dangerous
            if after_trimmed.starts_with('"')
                || after_trimmed.starts_with('\'')
                || after_trimmed.starts_with('$')
            {
                return true;
            }
        }

        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use perl_tdd_support::must;

    #[test]
    fn test_validate_executable_line() {
        let source = "my $x = 1;\n";
        let validator = must(AstBreakpointValidator::new(source));

        let result = validator.validate(1);
        assert!(result.verified);
        assert_eq!(result.line, 1);
        assert!(result.reason.is_none());
    }

    #[test]
    fn test_validate_comment_line() {
        let source = "# This is a comment\nmy $x = 1;\n";
        let validator = must(AstBreakpointValidator::new(source));

        let result = validator.validate(1);
        assert!(!result.verified);
        assert_eq!(result.reason, Some(ValidationReason::CommentLine));
    }

    #[test]
    fn test_validate_blank_line() {
        let source = "my $x = 1;\n\nmy $y = 2;\n";
        let validator = must(AstBreakpointValidator::new(source));

        let result = validator.validate(2);
        assert!(!result.verified);
        assert_eq!(result.reason, Some(ValidationReason::BlankLine));
    }

    #[test]
    fn test_validate_line_out_of_range() {
        let source = "my $x = 1;\n";
        let validator = must(AstBreakpointValidator::new(source));

        let result = validator.validate(100);
        assert!(!result.verified);
        assert_eq!(result.reason, Some(ValidationReason::LineOutOfRange));
    }

    #[test]
    fn test_is_executable_line() {
        let source = "# comment\nmy $x = 1;\n\nmy $y = 2;\n";
        let validator = must(AstBreakpointValidator::new(source));

        assert!(!validator.is_executable_line(1)); // comment
        assert!(validator.is_executable_line(2)); // code
        assert!(!validator.is_executable_line(3)); // blank
        assert!(validator.is_executable_line(4)); // code
    }

    // -----------------------------------------------------------------------
    // POD line detection
    // -----------------------------------------------------------------------

    #[test]
    fn test_pod_head1_line_rejected() {
        let source = "my $x = 1;\n\n=head1 NAME\n\nSome pod text\n\n=cut\n\nmy $y = 2;\n";
        let validator = must(AstBreakpointValidator::new(source));

        // =head1 line
        let result = validator.validate(3);
        assert!(!result.verified);
        assert_eq!(result.reason, Some(ValidationReason::PodLine));
    }

    #[test]
    fn test_pod_body_text_rejected() {
        let source = "my $x = 1;\n\n=head1 NAME\n\nSome pod text\n\n=cut\n\nmy $y = 2;\n";
        let validator = must(AstBreakpointValidator::new(source));

        // "Some pod text" line (line 5)
        let result = validator.validate(5);
        assert!(!result.verified);
        assert_eq!(result.reason, Some(ValidationReason::PodLine));
    }

    #[test]
    fn test_pod_cut_line_rejected() {
        let source = "my $x = 1;\n\n=head1 NAME\n\nSome pod text\n\n=cut\n\nmy $y = 2;\n";
        let validator = must(AstBreakpointValidator::new(source));

        // =cut line (line 7)
        let result = validator.validate(7);
        assert!(!result.verified);
        assert_eq!(result.reason, Some(ValidationReason::PodLine));
    }

    #[test]
    fn test_code_after_pod_is_executable() {
        let source = "my $x = 1;\n\n=head1 NAME\n\nSome pod text\n\n=cut\n\nmy $y = 2;\n";
        let validator = must(AstBreakpointValidator::new(source));

        // Code before POD (line 1)
        assert!(validator.is_executable_line(1));
        // Code after POD (line 9)
        assert!(validator.is_executable_line(9));
    }

    #[test]
    fn test_pod_without_cut_extends_to_eof() {
        let source = "my $x = 1;\n=pod\nThis is pod documentation\nThat never ends\n";
        let validator = must(AstBreakpointValidator::new(source));

        assert!(validator.is_executable_line(1));
        let r2 = validator.validate(2);
        assert!(!r2.verified);
        assert_eq!(r2.reason, Some(ValidationReason::PodLine));
        let r3 = validator.validate(3);
        assert!(!r3.verified);
        assert_eq!(r3.reason, Some(ValidationReason::PodLine));
        let r4 = validator.validate(4);
        assert!(!r4.verified);
        assert_eq!(r4.reason, Some(ValidationReason::PodLine));
    }

    #[test]
    fn test_multiple_pod_sections() {
        let source = "my $a = 1;\n\n=head1 SYNOPSIS\n\nFirst section\n\n=cut\n\nmy $b = 2;\n\n=head2 METHODS\n\nSecond section\n\n=cut\n\nmy $c = 3;\n";
        let validator = must(AstBreakpointValidator::new(source));

        assert!(validator.is_executable_line(1)); // my $a = 1;
        assert_eq!(validator.validate(3).reason, Some(ValidationReason::PodLine)); // =head1
        assert_eq!(validator.validate(5).reason, Some(ValidationReason::PodLine)); // First section
        assert_eq!(validator.validate(7).reason, Some(ValidationReason::PodLine)); // =cut
        assert!(validator.is_executable_line(9)); // my $b = 2;
        assert_eq!(validator.validate(11).reason, Some(ValidationReason::PodLine)); // =head2
        assert!(validator.is_executable_line(17)); // my $c = 3;
    }

    // -----------------------------------------------------------------------
    // Conditional breakpoint validation
    // -----------------------------------------------------------------------

    #[test]
    fn test_condition_valid_comparison() {
        let source = "my $x = 1;\nmy $y = 2;\n";
        let validator = must(AstBreakpointValidator::new(source));

        let result = validator.validate_condition(1, "$x > 5");
        assert!(result.verified);
    }

    #[test]
    fn test_condition_valid_equality() {
        let source = "my $x = 1;\n";
        let validator = must(AstBreakpointValidator::new(source));

        let result = validator.validate_condition(1, "$x == 42");
        assert!(result.verified);
    }

    #[test]
    fn test_condition_valid_string_eq() {
        let source = "my $name = 'test';\n";
        let validator = must(AstBreakpointValidator::new(source));

        let result = validator.validate_condition(1, "$name eq 'hello'");
        assert!(result.verified);
    }

    #[test]
    fn test_condition_empty_rejected() {
        let source = "my $x = 1;\n";
        let validator = must(AstBreakpointValidator::new(source));

        let result = validator.validate_condition(1, "");
        assert!(!result.verified);
        assert_eq!(result.reason, Some(ValidationReason::InvalidCondition));
    }

    #[test]
    fn test_condition_whitespace_only_rejected() {
        let source = "my $x = 1;\n";
        let validator = must(AstBreakpointValidator::new(source));

        let result = validator.validate_condition(1, "   ");
        assert!(!result.verified);
        assert_eq!(result.reason, Some(ValidationReason::InvalidCondition));
    }

    #[test]
    fn test_condition_system_call_rejected() {
        let source = "my $x = 1;\n";
        let validator = must(AstBreakpointValidator::new(source));

        let result = validator.validate_condition(1, "system('rm -rf /')");
        assert!(!result.verified);
        assert_eq!(result.reason, Some(ValidationReason::InvalidCondition));
    }

    #[test]
    fn test_condition_backtick_rejected() {
        let source = "my $x = 1;\n";
        let validator = must(AstBreakpointValidator::new(source));

        let result = validator.validate_condition(1, "`ls`");
        assert!(!result.verified);
        assert_eq!(result.reason, Some(ValidationReason::InvalidCondition));
    }

    #[test]
    fn test_condition_exec_rejected() {
        let source = "my $x = 1;\n";
        let validator = must(AstBreakpointValidator::new(source));

        let result = validator.validate_condition(1, "exec('/bin/sh')");
        assert!(!result.verified);
        assert_eq!(result.reason, Some(ValidationReason::InvalidCondition));
    }

    #[test]
    fn test_condition_unlink_rejected() {
        let source = "my $x = 1;\n";
        let validator = must(AstBreakpointValidator::new(source));

        let result = validator.validate_condition(1, "unlink('/tmp/foo')");
        assert!(!result.verified);
        assert_eq!(result.reason, Some(ValidationReason::InvalidCondition));
    }

    #[test]
    fn test_condition_eval_string_rejected() {
        let source = "my $x = 1;\n";
        let validator = must(AstBreakpointValidator::new(source));

        let result = validator.validate_condition(1, "eval \"dangerous code\"");
        assert!(!result.verified);
        assert_eq!(result.reason, Some(ValidationReason::InvalidCondition));
    }

    #[test]
    fn test_condition_on_invalid_line_rejected() {
        let source = "# comment\nmy $x = 1;\n";
        let validator = must(AstBreakpointValidator::new(source));

        // Line 1 is a comment, condition cannot be set there
        let result = validator.validate_condition(1, "$x > 0");
        assert!(!result.verified);
        assert_eq!(result.reason, Some(ValidationReason::CommentLine));
    }

    #[test]
    fn test_condition_defined_check() {
        let source = "my $x = undef;\n";
        let validator = must(AstBreakpointValidator::new(source));

        let result = validator.validate_condition(1, "defined($x)");
        assert!(result.verified);
    }

    #[test]
    fn test_condition_logical_operators() {
        let source = "my $x = 1;\n";
        let validator = must(AstBreakpointValidator::new(source));

        let result = validator.validate_condition(1, "$x > 0 && $x < 100");
        assert!(result.verified);
    }

    // -----------------------------------------------------------------------
    // POD region detection internals
    // -----------------------------------------------------------------------

    #[test]
    fn test_is_pod_directive_basic() {
        assert!(AstBreakpointValidator::is_pod_directive("=head1 NAME"));
        assert!(AstBreakpointValidator::is_pod_directive("=head2 METHODS"));
        assert!(AstBreakpointValidator::is_pod_directive("=pod"));
        assert!(AstBreakpointValidator::is_pod_directive("=cut"));
        assert!(AstBreakpointValidator::is_pod_directive("=over 4"));
        assert!(AstBreakpointValidator::is_pod_directive("=back"));
        assert!(AstBreakpointValidator::is_pod_directive("=begin html"));
        assert!(AstBreakpointValidator::is_pod_directive("=end html"));
        assert!(AstBreakpointValidator::is_pod_directive("=for text"));
        assert!(AstBreakpointValidator::is_pod_directive("=encoding utf8"));
        assert!(AstBreakpointValidator::is_pod_directive("=item *"));
    }

    #[test]
    fn test_is_pod_directive_rejects_non_pod() {
        assert!(!AstBreakpointValidator::is_pod_directive("my $x = 1;"));
        assert!(!AstBreakpointValidator::is_pod_directive("# comment"));
        assert!(!AstBreakpointValidator::is_pod_directive(""));
        assert!(!AstBreakpointValidator::is_pod_directive("=123"));
        assert!(!AstBreakpointValidator::is_pod_directive("=="));
    }

    #[test]
    fn test_find_pod_regions_empty() {
        let regions = AstBreakpointValidator::find_pod_regions("my $x = 1;\n");
        assert!(regions.is_empty());
    }

    #[test]
    fn test_find_pod_regions_single_section() {
        let source = "my $x = 1;\n=head1 NAME\nTest\n=cut\nmy $y = 2;\n";
        let regions = AstBreakpointValidator::find_pod_regions(source);
        assert_eq!(regions.len(), 1);
        // The region should cover from "=head1" through "=cut"
        let text = &source[regions[0].start..regions[0].end];
        assert!(text.starts_with("=head1"));
        assert!(text.ends_with("=cut"));
    }

    #[test]
    fn test_find_pod_regions_unclosed() {
        let source = "my $x = 1;\n=pod\nSome docs\n";
        let regions = AstBreakpointValidator::find_pod_regions(source);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].end, source.len());
    }

    #[test]
    fn test_find_pod_regions_no_trailing_newline() {
        let source = "my $x = 1;\n=head1 NAME\nTest\n=cut\nmy $y = 2;";
        let regions = AstBreakpointValidator::find_pod_regions(source);
        assert_eq!(regions.len(), 1);
        let text = &source[regions[0].start..regions[0].end];
        assert!(text.starts_with("=head1"));
        assert!(text.ends_with("=cut"));
        assert!(regions[0].end <= source.len());
    }

    #[test]
    fn test_find_pod_regions_exact_offsets_with_newline() {
        let source = "line1;\n=pod\nDocs\n=cut\nline5;\n";
        let regions = AstBreakpointValidator::find_pod_regions(source);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].start, 7);
        assert_eq!(regions[0].end, 21);
        assert_eq!(&source[regions[0].start..regions[0].end], "=pod\nDocs\n=cut");
    }

    #[test]
    fn test_find_pod_regions_pod_at_eof_no_newline() {
        let source = "code;\n=pod\nDocs without trailing newline";
        let regions = AstBreakpointValidator::find_pod_regions(source);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].start, 6);
        assert_eq!(regions[0].end, source.len());
    }

    #[test]
    fn test_find_pod_regions_multiple_sections_no_trailing_newline() {
        let source = "=pod\nA\n=cut\ncode;\n=head1 B\nMore\n=cut";
        let regions = AstBreakpointValidator::find_pod_regions(source);
        assert_eq!(regions.len(), 2);
        assert_eq!(&source[regions[0].start..regions[0].end], "=pod\nA\n=cut");
        assert_eq!(&source[regions[1].start..regions[1].end], "=head1 B\nMore\n=cut");
    }

    #[test]
    fn test_find_pod_regions_empty_source() {
        assert!(AstBreakpointValidator::find_pod_regions("").is_empty());
    }
}

/// #10524: breakpoint rows follow the canonical LF-only source geometry.
///
/// Perl itself (and `perl5db`, which binds `b LINE`) numbers source lines by
/// LF only. VT, FF, bare CR, NEL, LS, and PS are ordinary content, so a row
/// that holds one of them must not shift every later breakpoint line.
#[cfg(test)]
mod lf_source_line_tests {
    use super::*;
    use perl_tdd_support::must;

    /// Separators Ropey treats as line breaks but Perl does not.
    const NON_LF_BREAKS: &[(&str, &str)] = &[
        ("form feed", "\u{000C}"),
        ("vertical tab", "\u{000B}"),
        ("bare CR", "\r"),
        ("NEL", "\u{0085}"),
        ("line separator", "\u{2028}"),
        ("paragraph separator", "\u{2029}"),
    ];

    #[test]
    fn non_lf_separator_on_its_own_row_does_not_shift_later_breakpoints() {
        for (name, sep) in NON_LF_BREAKS {
            // The separator sits inside a comment row, so Ropey would split that
            // row in two while Perl keeps one row.
            let source = format!("my $a = 1;\n# a{sep}# b\nmy $b = 2;\nprint $b;\n");
            let validator = must(AstBreakpointValidator::new(&source));
            // Perl line 3 is `my $b = 2;` and line 4 is `print $b;`.
            assert!(validator.validate(3).verified, "{name}: line 3 is code");
            assert!(validator.validate(4).verified, "{name}: line 4 is code");
            // Line 2 is one comment row containing the separator.
            assert!(!validator.validate(2).verified, "{name}: line 2 is not code");
            // The empty terminal row after the final LF exists (unlike
            // `str::lines()`), and nothing lies past it.
            assert_eq!(
                validator.validate(5).reason,
                Some(ValidationReason::BlankLine),
                "{name}: line 5 is the empty row after the final LF"
            );
            // Five LF rows: four lines plus the empty row after the final LF.
            assert_eq!(
                validator.validate(6).reason,
                Some(ValidationReason::LineOutOfRange),
                "{name}: no extra rows are invented"
            );
        }
    }

    #[test]
    fn non_lf_separator_inside_a_code_row_keeps_the_row_whole() {
        for (name, sep) in NON_LF_BREAKS {
            // A comment containing the separator, then code on the same LF row
            // would be wrong Perl; instead put code before the separator.
            let source = format!("my $a = 1;{sep}# tail\nprint $a;\n");
            let validator = must(AstBreakpointValidator::new(&source));
            assert!(validator.validate(1).verified, "{name}: line 1 starts with code");
            assert!(validator.validate(2).verified, "{name}: line 2 is code");
            assert_eq!(
                validator.validate(4).reason,
                Some(ValidationReason::LineOutOfRange),
                "{name}: the separator does not add a row"
            );
        }
    }

    #[test]
    fn pod_after_a_form_feed_row_still_rejects_by_lf_row() {
        let source = "my $a = 1;\n\u{000C}\n=pod\n\ntext\n\n=cut\n\nprint $a;\n";
        let validator = must(AstBreakpointValidator::new(source));
        assert_eq!(validator.validate(5).reason, Some(ValidationReason::PodLine));
        assert!(validator.validate(9).verified, "line 9 is `print $a;`");
    }

    /// Owner control: the validator resolves rows only through the table it
    /// was given. A deliberately wrong table that splits the form-feed byte
    /// into its own row (the Ropey geometry) must move the verdicts with it,
    /// so a second private line scanner cannot hide behind matching output.
    #[test]
    fn rows_come_from_the_supplied_line_table() {
        use perl_position_tracking::{LineRecord, SeparatorKind};

        let source = "my $a = 1;\n\u{000C}my $b = 2;\n";
        let canonical: LineRecordTable = must(source.parse());
        assert_eq!(canonical.line_count(), 3);

        // Byte 11 is the form feed; pretend it ends a row.
        let wrong = must(LineRecordTable::try_from_records(
            source.len(),
            vec![
                must(LineRecord::new(0, 10, 11, SeparatorKind::Lf)),
                must(LineRecord::new(11, 11, 12, SeparatorKind::Lf)),
                must(LineRecord::new(12, 22, 23, SeparatorKind::Lf)),
                must(LineRecord::new(23, 23, 23, SeparatorKind::None)),
            ],
        ));

        let ast = must(Parser::new(source).parse());
        let real = AstBreakpointValidator::from_parts(ast.clone(), canonical, source);
        let fake = AstBreakpointValidator::from_parts(ast, wrong, source);

        assert!(real.validate(2).verified, "canonical: line 2 holds `my $b`");
        assert!(!fake.validate(2).verified, "wrong table: line 2 is only the form feed");
        assert!(fake.validate(3).verified, "wrong table: `my $b` moved to line 3");
        assert_eq!(real.validate(4).reason, Some(ValidationReason::LineOutOfRange));
    }
}
