//! Heredoc collector and processor for Perl.
//!
//! This module handles the logic of collecting heredoc content from source code,
//! dealing with indentation stripping (`<<~`), and line termination.

use perl_position_tracking::ByteSpan;
use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::Arc;

pub use perl_position_tracking::ByteSpan as Span;

/// Quoting style used in a heredoc declaration.
#[derive(Debug, Copy, Clone)]
pub enum QuoteKind {
    /// Bare identifier (e.g., `<<EOF`), interpolates like double-quoted.
    Unquoted,
    /// Single-quoted (e.g., `<<'EOF'`), no interpolation.
    Single,
    /// Double-quoted (e.g., `<<"EOF"`), interpolates variables and escapes.
    Double,
    /// Backtick (e.g., `<<`EOF``), command execution.
    Backtick,
}

/// Declaration info captured at parse time.
#[derive(Debug, Clone)]
pub struct PendingHeredoc {
    /// Exact terminator token that ends this heredoc.
    pub label: Arc<str>,
    /// True for indented heredocs (`<<~`), allows leading whitespace before terminator.
    pub allow_indent: bool,
    /// Quoting style determining interpolation behavior.
    pub quote: QuoteKind,
    /// Source span of the heredoc declaration (e.g., `<<EOF`).
    pub decl_span: ByteSpan,
    /// Byte offset of the first physical line following this declaration.
    ///
    /// A later argument in the same expression may be parsed after this
    /// heredoc's terminator, so this cannot be derived from statement completion.
    pub body_start: usize,
    // Optional: add your node id here if convenient for AST attachment.
    // pub node_id: NodeId,
}

/// Collected content. Each segment is a line after indent stripping (no CR/LF).
#[derive(Debug)]
pub struct HeredocContent {
    /// Individual line spans after indent stripping, excluding line terminators.
    pub segments: Vec<ByteSpan>,
    /// Span from start of first segment to end of last segment (empty span if no content).
    pub full_span: ByteSpan,
    /// Whether the heredoc was correctly terminated by its label.
    pub terminated: bool,
}

/// Cooperative cancellation observed while collecting heredoc bodies.
///
/// The parser maps this to [`crate::ParseError::Cancelled`] and records
/// [`crate::ParseStopCause::Cancelled`]; it is never charged as budget
/// exhaustion (#7291 / #13786).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeredocCollectInterrupt {
    /// An external cancellation flag was set during collection.
    ///
    /// `next_offset` is the collector's monotone cursor when the probe fired, so
    /// the parser can charge partial scan bytes before surfacing `Cancelled`.
    Cancelled { next_offset: usize },
}

/// Result of collecting one or more heredocs from source.
#[derive(Debug)]
pub struct CollectionResult {
    /// Collected heredoc contents in FIFO order, aligned to pending declarations.
    pub contents: Vec<HeredocContent>,
    /// Whether each heredoc terminator was found (aligned to `contents`).
    pub terminators_found: Vec<bool>,
    /// Byte offset immediately after the final terminator newline.
    pub next_offset: usize,
}

/// Collects all pending heredocs from source starting at the given offset.
///
/// Processes heredocs in FIFO order, returning their contents and the byte offset
/// after the final terminator.
pub fn collect_all(
    src: &[u8],
    mut offset: usize,
    mut pending: VecDeque<PendingHeredoc>,
) -> CollectionResult {
    let mut results = Vec::with_capacity(pending.len());
    let mut terminators_found = Vec::with_capacity(pending.len());
    while let Some(hd) = pending.pop_front() {
        let (content, off2, found) = collect_one(src, offset, &hd);
        results.push(content);
        terminators_found.push(found);
        offset = off2;
    }
    CollectionResult { contents: results, terminators_found, next_offset: offset }
}

/// Collect queued heredocs from the physical line following each declaration.
///
/// Perl permits a later heredoc declaration to appear after an earlier heredoc
/// terminator while the surrounding call or list expression remains open. A
/// declaration on the same physical line still consumes the next body in FIFO
/// order, while a declaration on a later line resets collection to that line.
pub fn collect_at_declaration_offsets(
    src: &[u8],
    pending: VecDeque<PendingHeredoc>,
) -> CollectionResult {
    // The never-interrupting probe's error type is uninhabited, so the
    // compiler proves this path total rather than a runtime `unreachable!`.
    let Ok(result) = collect_at_declaration_offsets_with_probe(src, pending, never_interrupt);
    result
}

/// Probe step for a caller with a cancellation source: interrupt at the
/// collector's cursor when `cancelled` is set, otherwise continue.
pub(crate) fn interrupt_if_cancelled(
    cancelled: bool,
    next_offset: usize,
) -> Result<(), HeredocCollectInterrupt> {
    if cancelled { Err(HeredocCollectInterrupt::Cancelled { next_offset }) } else { Ok(()) }
}

/// Probe for callers with no cancellation source. Its error type is
/// [`Infallible`], so a collection driven by it cannot be interrupted.
fn never_interrupt(_next_offset: usize) -> Result<(), Infallible> {
    Ok(())
}

/// Like [`collect_at_declaration_offsets`], but polls `probe` before each
/// physical line while scanning bodies and before each queued declaration.
///
/// The probe receives the collector's monotone cursor and returns `Err` to
/// interrupt; that error is returned unchanged. A caller with a cancellation
/// source maps it to [`HeredocCollectInterrupt`]; a caller without one passes
/// an [`Infallible`] probe and needs no unreachable arm.
pub(crate) fn collect_at_declaration_offsets_with_probe<F, E>(
    src: &[u8],
    mut pending: VecDeque<PendingHeredoc>,
    mut probe: F,
) -> Result<CollectionResult, E>
where
    F: FnMut(usize) -> Result<(), E>,
{
    let mut results = Vec::with_capacity(pending.len());
    let mut terminators_found = Vec::with_capacity(pending.len());
    let mut next_offset = pending.front().map_or(0, |heredoc| heredoc.body_start);

    while let Some(hd) = pending.pop_front() {
        probe(next_offset)?;
        let body_start = next_offset.max(hd.body_start);
        let (content, offset, found) = collect_one_probed(src, body_start, &hd, &mut probe)?;
        results.push(content);
        terminators_found.push(found);
        next_offset = offset;
    }

    Ok(CollectionResult { contents: results, terminators_found, next_offset })
}

/// Reads content lines until `label` matches after optional leading whitespace.
/// For `<<~`, capture the terminator's leading whitespace as the indent baseline
/// and strip the longest common BYTE prefix on each content line.
/// CRLF is normalized **only** for terminator comparison; content spans exclude
/// CR and LF bytes by construction.
fn collect_one(src: &[u8], off: usize, hd: &PendingHeredoc) -> (HeredocContent, usize, bool) {
    let Ok(collected) = collect_one_probed(src, off, hd, &mut never_interrupt);
    collected
}

fn collect_one_probed<F, E>(
    src: &[u8],
    mut off: usize,
    hd: &PendingHeredoc,
    probe: &mut F,
) -> Result<(HeredocContent, usize, bool), E>
where
    F: FnMut(usize) -> Result<(), E>,
{
    #[derive(Debug)]
    struct Line {
        start: usize,
        end_no_eol: usize,
    } // [start, end_no_eol)

    let mut raw_lines: Vec<Line> = Vec::new();
    let mut baseline_indent: Vec<u8> = Vec::new();
    let mut after_terminator_off = off;
    let mut found = false;

    // Note: Use < not <= to avoid infinite loop at EOF (next_line_bounds returns same offset at EOF)
    while off < src.len() {
        probe(off)?;
        let (ls, le, next) = next_line_bounds(src, off);
        let line = &src[ls..le];

        // For terminator: ignore leading spaces/tabs; ignore trailing CR.
        let (lead_ws, rest) = split_leading_ws(line);
        let rest_no_cr = strip_trailing_cr(rest);

        if rest_no_cr == hd.label.as_bytes() {
            if hd.allow_indent {
                baseline_indent.clear();
                baseline_indent.extend_from_slice(&line[..lead_ws]);
            } else {
                baseline_indent.clear();
            }
            after_terminator_off = next;
            found = true;
            break;
        }

        raw_lines.push(Line { start: ls, end_no_eol: le });
        off = next;
    }

    let segments: Vec<ByteSpan> = raw_lines
        .iter()
        .map(|ln| {
            if baseline_indent.is_empty() {
                ByteSpan { start: ln.start, end: ln.end_no_eol }
            } else {
                let bytes = &src[ln.start..ln.end_no_eol];
                let strip = common_prefix_len(bytes, &baseline_indent);
                ByteSpan { start: ln.start + strip, end: ln.end_no_eol }
            }
        })
        .collect();

    let full_span = match (segments.first(), segments.last()) {
        (Some(f), Some(l)) => ByteSpan { start: f.start, end: l.end },
        _ => ByteSpan { start: off, end: off }, // empty heredoc
    };

    if !found {
        // Unterminated; return what we have (upstream should report a syntax error)
        return Ok((HeredocContent { segments, full_span, terminated: false }, off, false));
    }

    Ok((HeredocContent { segments, full_span, terminated: true }, after_terminator_off, true))
}

/// (line_start, line_end_excluding_newline, next_offset_after_newline)
/// Treats "\r\n" as one newline; "\n" also supported. EOF without newline ok.
fn next_line_bounds(src: &[u8], mut off: usize) -> (usize, usize, usize) {
    let start = off;
    while off < src.len() && src[off] != b'\n' && src[off] != b'\r' {
        off += 1;
    }
    let end_no_eol = off;
    if off < src.len() {
        if src[off] == b'\r' {
            off += 1;
            if off < src.len() && src[off] == b'\n' {
                off += 1;
            }
        } else if src[off] == b'\n' {
            off += 1;
        }
    }
    (start, end_no_eol, off)
}

/// Splits a byte slice into leading whitespace length and the remainder.
fn split_leading_ws(s: &[u8]) -> (usize, &[u8]) {
    let mut i = 0;
    while i < s.len() && (s[i] == b' ' || s[i] == b'\t') {
        i += 1;
    }
    (i, &s[i..])
}

/// For label comparison only, drop a trailing '\r' (CRLF normalization).
fn strip_trailing_cr(s: &[u8]) -> &[u8] {
    if s.last().copied() == Some(b'\r') { &s[..s.len() - 1] } else { s }
}

/// Returns the length of the common byte prefix between two slices.
fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut i = 0;
    while i < n && a[i] == b[i] {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Arc;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn pending(label: &str, allow_indent: bool) -> PendingHeredoc {
        pending_at(label, allow_indent, 0)
    }

    fn pending_at(label: &str, allow_indent: bool, body_start: usize) -> PendingHeredoc {
        PendingHeredoc {
            label: Arc::from(label),
            allow_indent,
            quote: QuoteKind::Unquoted,
            decl_span: ByteSpan { start: 0, end: 0 },
            body_start,
        }
    }

    fn slice(src: &[u8], span: ByteSpan) -> Result<&str, Box<dyn std::error::Error>> {
        Ok(std::str::from_utf8(&src[span.start..span.end])?)
    }

    #[test]
    fn collect_all_consumes_heredocs_in_fifo_order() -> TestResult {
        let src = b"one\nEOF\ntwo\nBAR\nrest";
        let mut pending_docs = VecDeque::new();
        pending_docs.push_back(pending("EOF", false));
        pending_docs.push_back(pending("BAR", false));

        let result = collect_all(src, 0, pending_docs);

        assert_eq!(result.terminators_found, vec![true, true]);
        assert_eq!(result.contents.len(), 2);
        assert_eq!(slice(src, result.contents[0].segments[0])?, "one");
        assert_eq!(slice(src, result.contents[1].segments[0])?, "two");
        assert_eq!(result.next_offset, 16);

        Ok(())
    }

    #[test]
    fn declaration_offsets_empty_pending_returns_zero_offset() {
        let result = collect_at_declaration_offsets(b"source", VecDeque::new());

        assert!(result.contents.is_empty());
        assert!(result.terminators_found.is_empty());
        assert_eq!(result.next_offset, 0);
    }

    #[test]
    fn declaration_offsets_same_line_heredocs_remain_fifo_aligned() -> TestResult {
        let src = b"a\nA\nb\nB\n";
        let mut pending_docs = VecDeque::new();
        pending_docs.push_back(pending_at("A", false, 0));
        pending_docs.push_back(pending_at("B", false, 0));

        let result = collect_at_declaration_offsets(src, pending_docs);

        assert_eq!(result.terminators_found, vec![true, true]);
        assert_eq!(slice(src, result.contents[0].segments[0])?, "a");
        assert_eq!(slice(src, result.contents[1].segments[0])?, "b");
        Ok(())
    }

    #[test]
    fn declaration_offsets_later_declaration_resets_collection_start() -> TestResult {
        let src = b"a\nA\n    << 'B'\nb\nB\n";
        let mut pending_docs = VecDeque::new();
        pending_docs.push_back(pending_at("A", false, 0));
        pending_docs.push_back(pending_at("B", false, 15));

        let result = collect_at_declaration_offsets(src, pending_docs);

        assert_eq!(result.terminators_found, vec![true, true]);
        assert_eq!(slice(src, result.contents[0].segments[0])?, "a");
        assert_eq!(slice(src, result.contents[1].segments[0])?, "b");
        Ok(())
    }

    #[test]
    fn declaration_offsets_unterminated_first_heredoc_cascades_to_eof() {
        let mut pending_docs = VecDeque::new();
        pending_docs.push_back(pending_at("A", false, 0));
        pending_docs.push_back(pending_at("B", false, 0));

        let result = collect_at_declaration_offsets(b"body\n", pending_docs);

        assert_eq!(result.terminators_found, vec![false, false]);
        assert!(!result.contents[0].terminated);
        assert!(!result.contents[1].terminated);
        assert_eq!(result.next_offset, 5);
    }

    #[test]
    fn collect_all_strips_indented_heredoc_baseline_from_content_segments() -> TestResult {
        let src = b"    first\n  second\n  EOF\nafter";
        let mut pending_docs = VecDeque::new();
        pending_docs.push_back(pending("EOF", true));

        let result = collect_all(src, 0, pending_docs);
        let content = &result.contents[0];

        assert_eq!(result.terminators_found, vec![true]);
        assert!(content.terminated);
        assert_eq!(slice(src, content.segments[0])?, "  first");
        assert_eq!(slice(src, content.segments[1])?, "second");
        assert_eq!(content.full_span, ByteSpan { start: 2, end: 18 });
        assert_eq!(result.next_offset, 25);

        Ok(())
    }

    #[test]
    fn collect_all_matches_crlf_terminators_without_including_line_endings() -> TestResult {
        let src = b"alpha\r\nEOF\r\nafter";
        let mut pending_docs = VecDeque::new();
        pending_docs.push_back(pending("EOF", false));

        let result = collect_all(src, 0, pending_docs);
        let content = &result.contents[0];

        assert_eq!(result.terminators_found, vec![true]);
        assert_eq!(slice(src, content.segments[0])?, "alpha");
        assert_eq!(content.full_span, ByteSpan { start: 0, end: 5 });
        assert_eq!(result.next_offset, 12);

        Ok(())
    }

    #[test]
    fn collect_all_reports_unterminated_content_and_stops_at_eof() -> TestResult {
        let src = b"alpha\nbeta";
        let mut pending_docs = VecDeque::new();
        pending_docs.push_back(pending("EOF", false));

        let result = collect_all(src, 0, pending_docs);
        let content = &result.contents[0];

        assert_eq!(result.terminators_found, vec![false]);
        assert!(!content.terminated);
        assert_eq!(content.segments.len(), 2);
        assert_eq!(slice(src, content.segments[0])?, "alpha");
        assert_eq!(slice(src, content.segments[1])?, "beta");
        assert_eq!(result.next_offset, src.len());

        Ok(())
    }

    #[test]
    fn collect_all_with_no_pending_docs_returns_empty_result_at_start_offset() {
        let pending_docs = VecDeque::new();

        let result = collect_all(b"content that should not be scanned", 7, pending_docs);

        assert!(result.contents.is_empty());
        assert!(result.terminators_found.is_empty());
        assert_eq!(result.next_offset, 7);
    }

    #[test]
    fn collect_all_accepts_standalone_cr_line_endings() -> TestResult {
        let src = b"alpha\rbeta\rEOF\rafter";
        let mut pending_docs = VecDeque::new();
        pending_docs.push_back(pending("EOF", false));

        let result = collect_all(src, 0, pending_docs);
        let content = &result.contents[0];

        assert_eq!(result.terminators_found, vec![true]);
        assert_eq!(content.segments.len(), 2);
        assert_eq!(slice(src, content.segments[0])?, "alpha");
        assert_eq!(slice(src, content.segments[1])?, "beta");
        assert_eq!(result.next_offset, 15);

        Ok(())
    }

    #[test]
    fn collect_all_strips_only_shared_indent_prefix() -> TestResult {
        let src = b"\tpartial-tab\n  spaces-only\n\t  full-prefix\n\t  EOF\nafter";
        let mut pending_docs = VecDeque::new();
        pending_docs.push_back(pending("EOF", true));

        let result = collect_all(src, 0, pending_docs);
        let content = &result.contents[0];

        assert_eq!(result.terminators_found, vec![true]);
        assert_eq!(content.segments.len(), 3);
        assert_eq!(slice(src, content.segments[0])?, "partial-tab");
        assert_eq!(slice(src, content.segments[1])?, "  spaces-only");
        assert_eq!(slice(src, content.segments[2])?, "full-prefix");

        Ok(())
    }

    #[test]
    fn collect_all_reports_empty_unterminated_heredoc_at_eof() {
        let mut pending_docs = VecDeque::new();
        pending_docs.push_back(pending("EOF", false));

        let result = collect_all(b"", 0, pending_docs);
        let content = &result.contents[0];

        assert_eq!(result.terminators_found, vec![false]);
        assert!(!content.terminated);
        assert!(content.segments.is_empty());
        assert_eq!(content.full_span, ByteSpan { start: 0, end: 0 });
        assert_eq!(result.next_offset, 0);
    }

    #[test]
    fn collect_all_preserves_spaces_when_indent_is_not_allowed() -> TestResult {
        let src = b"  content\nEOF\n";
        let mut pending_docs = VecDeque::new();
        pending_docs.push_back(pending("EOF", false));

        let result = collect_all(src, 0, pending_docs);

        assert_eq!(slice(src, result.contents[0].segments[0])?, "  content");
        assert_eq!(result.contents[0].full_span, ByteSpan { start: 0, end: 9 });

        Ok(())
    }
    // Fixture for the probe contract: `A` collects from offset 0; `B` is
    // declared on a later line, so its body starts at 8 while the collector's
    // cursor after `A` is 5. That gap separates the per-declaration probe
    // argument (the pre-update cursor, 5) from the per-line argument (8).
    const PROBE_SRC: &[u8] = b"a1\nA\nb1\nb2\nB\n";

    fn probe_fixture() -> VecDeque<PendingHeredoc> {
        VecDeque::from([pending_at("A", false, 0), pending_at("B", false, 8)])
    }

    /// Runs the probed collector with a probe that interrupts on its
    /// `interrupt_at`-th call (0-based), recording every cursor it was given.
    fn run_probe(
        interrupt_at: Option<usize>,
    ) -> (Result<CollectionResult, HeredocCollectInterrupt>, Vec<usize>) {
        let mut seen = Vec::new();
        let result =
            collect_at_declaration_offsets_with_probe(PROBE_SRC, probe_fixture(), |next_offset| {
                seen.push(next_offset);
                if Some(seen.len() - 1) == interrupt_at {
                    Err(HeredocCollectInterrupt::Cancelled { next_offset })
                } else {
                    Ok(())
                }
            });
        (result, seen)
    }

    #[test]
    fn probe_receives_the_declaration_cursor_then_each_line_offset() -> TestResult {
        let (result, seen) = run_probe(None);

        // probe(next_offset) before each declaration, probe(off) before each line.
        assert_eq!(seen, vec![0, 0, 3, 5, 8, 11]);
        let Ok(collected) = result else {
            return Err("a probe that never interrupts must collect".into());
        };
        assert_eq!(collected.next_offset, PROBE_SRC.len());
        assert_eq!(collected.terminators_found, vec![true, true]);
        assert_eq!(slice(PROBE_SRC, collected.contents[0].segments[0])?, "a1");
        assert_eq!(slice(PROBE_SRC, collected.contents[1].segments[0])?, "b2");
        Ok(())
    }

    #[test]
    fn probe_interrupt_before_a_declaration_reports_the_pre_update_cursor() {
        let (result, seen) = run_probe(Some(3));

        assert_eq!(seen, vec![0, 0, 3, 5]);
        assert_eq!(result.err(), Some(HeredocCollectInterrupt::Cancelled { next_offset: 5 }));
    }

    #[test]
    fn probe_interrupt_inside_a_body_reports_that_line_offset() {
        let (result, seen) = run_probe(Some(4));

        assert_eq!(seen, vec![0, 0, 3, 5, 8]);
        assert_eq!(result.err(), Some(HeredocCollectInterrupt::Cancelled { next_offset: 8 }));
    }

    #[test]
    fn interrupt_if_cancelled_carries_the_cursor_only_when_cancelled() {
        assert_eq!(interrupt_if_cancelled(false, 8), Ok(()));
        assert_eq!(
            interrupt_if_cancelled(true, 8),
            Err(HeredocCollectInterrupt::Cancelled { next_offset: 8 })
        );
        assert_eq!(
            interrupt_if_cancelled(true, 5),
            Err(HeredocCollectInterrupt::Cancelled { next_offset: 5 })
        );
    }

    #[test]
    fn infallible_collectors_match_the_never_interrupting_probe() -> TestResult {
        assert_eq!(never_interrupt(5), Ok(()));

        let public = collect_at_declaration_offsets(PROBE_SRC, probe_fixture());
        let (probed, _) = run_probe(None);
        let Ok(probed) = probed else {
            return Err("a probe that never interrupts must collect".into());
        };
        assert_eq!(public.next_offset, probed.next_offset);
        assert_eq!(public.terminators_found, probed.terminators_found);
        assert_eq!(public.contents.len(), probed.contents.len());
        for (left, right) in public.contents.iter().zip(&probed.contents) {
            assert_eq!(left.segments, right.segments);
            assert_eq!(left.full_span, right.full_span);
        }

        let (content, next, found) = collect_one(PROBE_SRC, 0, &pending("A", false));
        assert_eq!((next, found), (5, true));
        assert_eq!(slice(PROBE_SRC, content.segments[0])?, "a1");
        Ok(())
    }
}
