//! Scan-bound and coverage proof for the heredoc anti-pattern detectors.
//!
//! Every assertion here runs through [`AntiPatternDetector::detect_all`], the
//! same entry point the LSP diagnostics provider calls. An earlier revision of
//! this file re-declared private copies of the detector regexes and asserted
//! against those copies, so it stayed green no matter what the detectors did;
//! it also probed `Regex::captures`, while production consumes the patterns
//! through `captures_iter`. Both gaps are closed here (#3597).
//!
//! Two guardrail dimensions are proved:
//!
//! * **Coverage** — the multi-line constructs that #3568's newline exclusion
//!   silently dropped are detected again, and single-line detection is unchanged.
//! * **Scan bound** — adversarial input stays linear and fast. The absolute
//!   ceilings catch a large-constant regression (notably the `{0,N}`-bounded
//!   candidate rejected in #3597, which is ~6600x slower on the dense shape);
//!   the scaling assertion catches a superlinear regression.

use perl_parser::heredoc_anti_patterns::{AntiPattern, AntiPatternDetector, Diagnostic};
use std::time::{Duration, Instant};

fn detect(code: &str) -> Vec<Diagnostic> {
    AntiPatternDetector::new().detect_all(code)
}

fn has_regex_code_block(code: &str) -> bool {
    detect(code).iter().any(|d| matches!(d.pattern, AntiPattern::RegexCodeBlockHeredoc { .. }))
}

fn has_eval_string(code: &str) -> bool {
    detect(code).iter().any(|d| matches!(d.pattern, AntiPattern::EvalStringHeredoc { .. }))
}

fn has_dynamic_delimiter(code: &str) -> bool {
    detect(code).iter().any(|d| matches!(d.pattern, AntiPattern::DynamicHeredocDelimiter { .. }))
}

/// The absolute ceilings were set for the repository's opt-level 1 profile. The
/// merge queue exports opt-level 0, where the largest scan takes 60 ms on an
/// idle machine and 240 on a busy one.
fn ceiling(limit: Duration) -> Duration {
    let unoptimized = std::env::var("CARGO_PROFILE_TEST_OPT_LEVEL").is_ok_and(|level| level == "0");
    if unoptimized { limit * 4 } else { limit }
}

/// Median of five `detect_all` runs, to keep wall-clock guardrails stable
/// under noisy shared CI runners.
fn median_detect_time(code: &str) -> Duration {
    let mut samples: Vec<Duration> = (0..5)
        .map(|_| {
            let start = Instant::now();
            let found = detect(code);
            let elapsed = start.elapsed();
            // Keep the work observable so it cannot be optimized away.
            assert!(found.len() < usize::MAX);
            elapsed
        })
        .collect();
    samples.sort_unstable();
    samples[2]
}

// ---------------------------------------------------------------------------
// Coverage: multi-line constructs restored (#3597)
// ---------------------------------------------------------------------------

#[test]
fn antip_detects_multiline_regex_code_block_heredoc() {
    // A heredoc inside a `(?{ ... })` regex code block. The construct is
    // multi-line by necessity: the heredoc body must reach its terminator.
    // #3568's `[^}\n]*` could not cross the newline, so this was undetected.
    let code = "m/pattern(?{\n    print <<'MATCH';\nMatch text\nMATCH\n})/;\n";

    assert!(
        has_regex_code_block(code),
        "multi-line heredoc inside a regex code block must be reported; \
         got {:?}",
        detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
    );
}

#[test]
fn antip_detects_nested_multiline_regex_code_block_heredoc() {
    let code = "qr/x(?{ if (1) { 1 } print <<'MATCH';\nbody\nMATCH\n})/;\n";

    assert!(
        has_regex_code_block(code),
        "a heredoc after a nested block must be reported; got {:?}",
        detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
    );
}

fn regex_code_block_count(code: &str) -> usize {
    detect(code)
        .iter()
        .filter(|d| matches!(d.pattern, AntiPattern::RegexCodeBlockHeredoc { .. }))
        .count()
}

#[test]
fn antip_heredoc_body_braces_do_not_suppress_the_block() {
    // Braces in heredoc *text* are data, not Perl block structure. Before the
    // body mask, a lone `{` inflated the brace depth, the outer `(?{ ... })`
    // never closed, and the diagnostic vanished from valid code (#14352).
    for (label, code) in [
        ("unmatched open brace", "qr/x(?{ print <<'M';\ntext with { brace\nM\n})/;\n"),
        ("unmatched close brace", "qr/x(?{ print <<'M';\ntext with } brace\nM\n})/;\n"),
        ("bare delimiter", "qr/x(?{ print <<M;\nhas { brace\nM\n})/;\n"),
        ("double-quoted delimiter", "qr/x(?{ print <<\"M\";\nhas { brace\nM\n})/;\n"),
        // Perl's indented form is `<<~`; there is no `<<-` heredoc in Perl.
        ("indented delimiter", "qr/x(?{ print <<~'M';\n  has { brace\n  M\n})/;\n"),
        ("stacked delimiters", "qr/x(?{ print <<'A', <<'B';\n{ a\nA\n{ b\nB\n})/;\n"),
    ] {
        assert!(
            has_regex_code_block(code),
            "{label}: a brace in heredoc text must not suppress the diagnostic; got {:?}",
            detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }
}

#[test]
fn antip_malformed_block_does_not_blind_the_rest_of_the_file() {
    // The scan stops at an unmatched outer block to stay linear, so an
    // unbalanced brace in heredoc data used to disable detection for every
    // later block in the file, not just its own (#14352).
    let code = "qr/x(?{ print <<'M';\n{ unbalanced\nM\n})/;\nqr/y(?{ print <<'N';\nok\nN\n})/;\n";

    assert_eq!(
        regex_code_block_count(code),
        2,
        "both blocks must be reported; got {:?}",
        detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
    );
}

#[test]
fn antip_heredoc_body_does_not_fabricate_a_regex_code_block() {
    // The opposite direction: a `}` in heredoc text could close a block that
    // was never opened, and body text resembling `(?{ … <<` could be read as
    // an opener. Masking the body has to close both directions, not just the
    // suppression one.
    for (label, code) in [
        ("body closes then opens", "my $t = <<'M';\n} (?{ x << y }\nM\nprint $t;\n"),
        ("body opener only", "print <<'M';\n} (?{ a << b }\nM\n"),
        ("indented body opener", "print <<~'M';\n  } (?{ a << b }\n  M\n"),
    ] {
        assert_eq!(
            regex_code_block_count(code),
            0,
            "{label}: heredoc text must not fabricate a code block; got {:?}",
            detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }

    // Control: the mask must not swallow a real block that merely follows one.
    assert!(
        has_regex_code_block(
            "print <<'M';\n} (?{ a << b }\nM\nqr/y(?{ print <<'N';\nok\nN\n})/;\n"
        ),
        "a real block after a masked body must still be reported"
    );
}

#[test]
fn antip_long_filehandle_block_does_not_fabricate_from_body_text() {
    // A braced filehandle is admitted as a term position however long it is, so
    // its heredoc body is masked and body text is never scanned as code.
    //
    // This was a real defect, not a coverage gap. An earlier revision capped the
    // backward brace match at a 256-byte budget; past that the declaration was
    // not admitted, the body stayed visible, and its text fabricated a PL804 on
    // valid Perl — the direction #14352 exists to close. The length sweep spans
    // that former budget so a reintroduced cap fails here rather than silently
    // returning a fabricated diagnostic.
    for handle_len in [8, 200, 300, 2000] {
        let long_handle = "a".repeat(handle_len);
        let code = format!("print {{ $fh_{long_handle} }} <<'M';\n}} (?{{ a << b }}\nM\n");

        assert_eq!(
            regex_code_block_count(&code),
            0,
            "handle length {handle_len}: a braced filehandle block must mask its heredoc body \
             regardless of length; body text fabricated {:?}",
            detect(&code).iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }

    // Positive control: the admission must still be real detection rather than
    // blanket suppression. The same long block with a genuine code-block
    // construct *outside* any heredoc body still reports.
    let long_handle = "a".repeat(300);
    let reachable = format!(
        "print {{ $fh_{long_handle} }} <<'M';\nbody\nM\nqr/x(?{{ print <<'N';\nn\nN\n}})/;\n"
    );
    assert_eq!(
        regex_code_block_count(&reachable),
        1,
        "a long filehandle block must not blank code after its terminator; got {:?}",
        detect(&reachable).iter().map(|d| &d.message).collect::<Vec<_>>()
    );
}

#[test]
fn antip_unmatched_closing_brace_is_not_a_filehandle_block() {
    // Removing the byte budget must not turn *every* `}` into an admitted
    // filehandle. A `}` with no matching `{` anywhere in the file is not a
    // block, so the `<<` after it is a left shift and masks nothing — the
    // construct on the following line stays visible.
    let unmatched = "} <<FOO;\nqr/x(?{ print <<'N';\nn\nN\n})/;\n";

    assert_eq!(
        regex_code_block_count(unmatched),
        1,
        "an unmatched `}}` must not be admitted as a filehandle block; got {:?}",
        detect(unmatched).iter().map(|d| &d.message).collect::<Vec<_>>()
    );
}

#[test]
fn antip_body_mask_never_outruns_a_proven_terminator() {
    // The mask blanks bodies, and blanking is what hides constructs from the
    // detector, so a `<<WORD` that is not really a heredoc must cost nothing.
    // Masking to end-of-file on a declaration whose terminator never appears
    // would turn one misread token into a file-wide blind spot.
    for (label, code) in [
        ("left shift, no terminator", "my $x = 1<<FOO;\nqr/y(?{ print <<'N';\nok\nN\n})/;\n"),
        (
            "unterminated heredoc before a block",
            "print <<'GONE';\nnever closed\nqr/y(?{ print <<'N';\nok\nN\n})/;\n",
        ),
        (
            "stacked pair, only the first terminates",
            "print <<'A', <<'GONE';\na\nA\nqr/y(?{ print <<'N';\nok\nN\n})/;\n",
        ),
    ] {
        assert!(
            has_regex_code_block(code),
            "{label}: an unterminated declaration must not blank the rest of the file; got {:?}",
            detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }
}

#[test]
fn antip_body_mask_handles_crlf_terminators() {
    // A CRLF file ends the terminator line with `\r`. Comparing the raw line
    // against the delimiter never matches there, so every heredoc read as
    // unterminated — which, with the fail-safe above, silently degrades to no
    // masking at all rather than to a wrong answer. Both directions are
    // asserted: the body must still be masked, and detection must still work.
    let cascade = "qr/x(?{ print <<'M';\r\n{ unbalanced\r\nM\r\n})/;\r\nqr/y(?{ print <<'N';\r\nok\r\nN\r\n})/;\r\n";
    assert_eq!(
        regex_code_block_count(cascade),
        2,
        "CRLF bodies must be masked so a brace in one body cannot blind the next block; got {:?}",
        detect(cascade).iter().map(|d| &d.message).collect::<Vec<_>>()
    );

    let indented = "qr/x(?{ print <<~'M';\r\n  has { brace\r\n  M\r\n})/;\r\n";
    assert!(
        has_regex_code_block(indented),
        "an indented CRLF heredoc body must be masked too; got {:?}",
        detect(indented).iter().map(|d| &d.message).collect::<Vec<_>>()
    );

    // `<<~` permits indentation before the terminator but nothing after it.
    // `perl -c` 5.38 rejects `  M   ` as a terminator, so this line is body
    // text; ending the body there would expose the brace that follows.
    let trailing = "qr/x(?{ print <<~'M';\n  body\n  M   \n  has { brace\n  M\n})/;\n";
    assert!(
        has_regex_code_block(trailing),
        "trailing space after an indented delimiter must not terminate the body; got {:?}",
        detect(trailing).iter().map(|d| &d.message).collect::<Vec<_>>()
    );

    // Exactly one CR is stripped, not a run of them. `M\r\r` is a body line,
    // not the terminator. Ending the body there would leave the rest of the
    // real body unmasked, so the brace *after* it — which is what makes this
    // fixture discriminating — would again skew the block's brace depth.
    let doubled = "qr/x(?{ print <<'M';\r\nplain text\r\nM\r\r\nhas { brace\r\nM\r\n})/;\r\n";
    assert!(
        has_regex_code_block(doubled),
        "a line with two CRs must not terminate the heredoc; got {:?}",
        detect(doubled).iter().map(|d| &d.message).collect::<Vec<_>>()
    );
}

/// Scan work in the *body-mask* pass must stay linear too.
///
/// `antip_scan_work_scales_linearly` cannot cover this: its `(?{<<` input has
/// no newline and no delimiter, so `heredoc_body_ranges` returns immediately.
/// The shape that stresses the mask is many declarations over many lines, and
/// the worst case is declarations that never terminate — a line-walking
/// implementation rescans to end of file for each one. Measured at 4000
/// declarations, that walk costs ~53 ms against ~5 ms for the indexed
/// traversal, and the gap widens with input size.
#[test]
fn antip_body_mask_work_scales_linearly() {
    for (label, unit) in [("unterminated", "print <<A;\n"), ("terminated", "print <<A;\nx\nA\n")] {
        let small = unit.repeat(1000);
        let large = unit.repeat(4000);

        let small_time = median_detect_time(&small).as_nanos().max(1);
        let large_time = median_detect_time(&large).as_nanos().max(1);

        let ratio = large_time / small_time;
        assert!(
            ratio <= 8,
            "{label}: body-mask work grew {}x over a 4x input increase ({}ns -> {}ns); \
             expected roughly linear",
            ratio,
            small_time,
            large_time
        );
    }
}

#[test]
fn antip_left_shift_is_not_a_heredoc_declaration() {
    // Perl decides heredoc-vs-left-shift by *position*, not by how the
    // delimiter is spelled. Verified against `perl -c` 5.38: `1<<FOO`,
    // `$y<<FOO` and `f()<<FOO` all compile with no `FOO` line anywhere, while
    // `print <<FOO` and `my $t = <<FOO` fail with "Can't find string
    // terminator". So a `<<` after a complete term is a shift, and masking a
    // body for it blanks live code.
    //
    // Each fixture puts a matching terminator line *after* a real diagnostic,
    // which is the only shape where a wrong answer is observable: the fail-safe
    // already covers a shift whose operand never reappears.
    const BLOCK: &str = "qr/y(?{ print <<'N';\nok\nN\n})/;\n";
    for (label, declaration, terminator) in [
        ("adjacent bare", "my $x = 1<<FOO;\n", "FOO\n"),
        ("spaced bare", "my $x = 1 << FOO;\n", "FOO\n"),
        ("spaced single-quoted", "my $x = 1 << 'FOO';\n", "FOO\n"),
        ("spaced backtick", "my $x = 1 << `date`;\n", "date\n"),
        ("adjacent backslash", "my $x = 1 <<\\FOO;\n", "FOO\n"),
        ("variable operand", "my $x = $y<<FOO;\n", "FOO\n"),
        ("call result operand", "my $x = f()<<FOO;\n", "FOO\n"),
        ("index result operand", "my $x = $a[0]<<FOO;\n", "FOO\n"),
        // Qualified and dereferencing operands. `perl -c` 5.38 reads every one
        // of these as a shift: a qualified name resolves to a value rather than
        // opening an argument list, and a method call is a complete term.
        ("qualified variable", "my $x = $Foo::bar<<FOO;\n", "FOO\n"),
        ("qualified bareword", "my $x = Foo::CONST<<FOO;\n", "FOO\n"),
        ("method call", "my $x = $obj->method<<FOO;\n", "FOO\n"),
        ("class method call", "my $x = Foo->m<<FOO;\n", "FOO\n"),
        ("hash deref operand", "my $x = $obj->{k}<<FOO;\n", "FOO\n"),
        // The negative controls for the filehandle and `CORE::` admissions
        // below: a brace group or a qualified name only reaches term position
        // through a list operator, never on its own.
        ("hash subscript operand", "my $x = $h{k}<<FOO;\n", "FOO\n"),
        ("grouped operand", "my $x = ($y)<<FOO;\n", "FOO\n"),
        ("nullary CORE builtin", "my $x = CORE::time<<FOO;\n", "FOO\n"),
        // An indirect filehandle slot holds a scalar, a block or a bareword —
        // never an array, hash or code sigil. `perl -c` 5.38 reads all three of
        // these as shifts even though a list operator introduces them, so the
        // filehandle admission must not key on "any sigil".
        ("array after print", "print @a<<FOO;\n", "FOO\n"),
        ("hash after print", "print %h<<FOO;\n", "FOO\n"),
        ("code sigil after print", "print &f<<FOO;\n", "FOO\n"),
    ] {
        let code = format!("{declaration}{BLOCK}{terminator}");
        assert!(
            has_regex_code_block(&code),
            "{label}: a left shift must not mask the lines after it; got {:?}",
            detect(&code).iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }

    // Opposite direction: term position really is still treated as a heredoc,
    // so the check above cannot pass by disabling the mask altogether. Each of
    // these carries a brace in its body that would suppress the diagnostic if
    // the body were left unmasked.
    //
    // The filehandle and `CORE::` rows are the ones that distinguish a rule
    // keyed on syntax from one keyed on what Perl actually does: `perl -c` 5.38
    // reads `print $fh <<M`, `print {$fh} <<M` and `CORE::print <<M` as
    // heredocs even though the token before `<<` is a variable, a `}`, and a
    // qualified name respectively — the three shapes the shift rows above
    // reject.
    for (label, code) in [
        ("statement start", "print <<'M';\nhas { brace\nM\nqr/y(?{ print <<'N';\nok\nN\n})/;\n"),
        ("after assignment", "qr/x(?{ my $t = <<'M';\nhas { brace\nM\n})/;\n"),
        ("after a comma", "qr/x(?{ print $a, <<'M';\nhas { brace\nM\n})/;\n"),
        ("inside a call", "qr/x(?{ f(<<'M');\nhas { brace\nM\n})/;\n"),
        ("indirect filehandle", "qr/x(?{ print $fh <<'M';\nhas { brace\nM\n})/;\n"),
        ("block filehandle", "qr/x(?{ print {$fh} <<'M';\nhas { brace\nM\n})/;\n"),
        ("printf filehandle", "qr/x(?{ printf $fh <<'M';\nhas { brace\nM\n})/;\n"),
        ("say filehandle", "qr/x(?{ say $fh <<'M';\nhas { brace\nM\n})/;\n"),
        ("bareword filehandle", "qr/x(?{ print STDERR <<'M';\nhas { brace\nM\n})/;\n"),
        ("braced scalar filehandle", "qr/x(?{ print ${fh} <<'M';\nhas { brace\nM\n})/;\n"),
        // A filehandle block may be written across lines. Its opening `{` is
        // resolved by one forward brace-stack pass over the source, so a block
        // spanning newlines is admitted at any length — no byte budget, and no
        // backwards scan to bound.
        ("block filehandle across lines", "qr/x(?{ print {\n$fh\n} <<'M';\nhas { brace\nM\n})/;\n"),
        ("CORE-qualified list op", "qr/x(?{ CORE::print <<'M';\nhas { brace\nM\n})/;\n"),
        ("CORE::say", "qr/x(?{ CORE::say <<'M';\nhas { brace\nM\n})/;\n"),
    ] {
        assert!(
            has_regex_code_block(code),
            "{label}: a term-position heredoc body must still be masked; got {:?}",
            detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }
}

#[test]
fn antip_eval_inside_a_heredoc_body_does_not_seed_a_diagnostic() {
    // PL805's detector scans raw source, and `mask_non_code_regions` does not
    // blank heredoc bodies — this PR's own PL804 repair established that. So
    // eval-shaped *data* in a heredoc body reached the eval origin check as if
    // it were code, and reported an eval that never executes.
    for (label, code) in [
        ("single-line eval in body", "my $doc = <<'TEXT';\neval 'print <<EOF;';\nTEXT\n"),
        (
            "multi-line eval in body",
            "my $doc = <<'TEXT';\neval 'print <<\"EOF\";\nbody\nEOF\n';\nTEXT\n",
        ),
        ("indented body", "my $doc = <<~'TEXT';\n  eval 'print <<EOF;';\n  TEXT\n"),
    ] {
        assert!(
            !has_eval_string(code),
            "{label}: heredoc text must not seed PL805; got {:?}",
            detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }

    // Control: a real eval string is still reported, before and after a body.
    assert!(
        has_eval_string("my $doc = <<'TEXT';\ndata\nTEXT\neval 'print <<\"E\";\nbody\nE\n';\n"),
        "a real eval after a heredoc body must still be reported"
    );
}

#[test]
fn antip_body_mask_covers_every_heredoc_delimiter_spelling() {
    // Perl spells a heredoc delimiter five ways. A spelling the mask does not
    // recognise leaves its body live, and a brace in that body suppresses the
    // very diagnostic the body sits inside.
    for (label, code) in [
        ("bare", "qr/x(?{ print <<M;\nhas { brace\nM\n})/;\n"),
        ("single-quoted", "qr/x(?{ print <<'M';\nhas { brace\nM\n})/;\n"),
        ("double-quoted", "qr/x(?{ print <<\"M\";\nhas { brace\nM\n})/;\n"),
        ("backtick", "qr/x(?{ print <<`CMD`;\nhas { brace\nCMD\n})/;\n"),
        ("backslash-escaped", "qr/x(?{ print <<\\LAB;\nhas { brace\nLAB\n})/;\n"),
        ("numeric", "qr/x(?{ print <<123;\nhas { brace\n123\n})/;\n"),
        ("indented numeric", "qr/x(?{ print <<~123;\nhas { brace\n  123\n})/;\n"),
    ] {
        assert!(
            has_regex_code_block(code),
            "{label}: this delimiter spelling must be masked; got {:?}",
            detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }
}

#[test]
fn antip_detects_multiline_eval_string_heredoc() {
    // An eval string declaring a heredoc must span newlines to reach the
    // terminator, so `[^\n']*` dropped every real occurrence.
    let code = "eval 'print <<\"EVAL\";\nbody text\nEVAL\n';\n";

    assert!(
        has_eval_string(code),
        "multi-line heredoc inside an eval string must be reported; got {:?}",
        detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
    );
}

#[test]
fn antip_dynamic_delimiter_keeps_its_newline_horizon() {
    // Deliberately NOT widened. A dynamic delimiter has no reason to span
    // newlines, so crossing them would only add false positives on multi-line
    // left shifts (see `antip_multiline_left_shift_is_not_a_dynamic_delimiter`)
    // without recovering any real detection.
    let code = "my $content = <<${\nVARNAME};\n";

    assert!(
        !has_dynamic_delimiter(code),
        "dynamic delimiter must not cross a newline; got {:?}",
        detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
    );
}

// ---------------------------------------------------------------------------
// Coverage regression guards: single-line detection is unchanged
// ---------------------------------------------------------------------------

#[test]
fn antip_still_detects_single_line_constructs() {
    assert!(has_regex_code_block("m/a(?{b<<'X'})c/;\n"), "single-line regex code block");
    assert!(has_eval_string("eval 'print <<EOF;';\n"), "single-line eval string");
    assert!(has_dynamic_delimiter("my $x = <<${FOO_BAR};\n"), "single-line dynamic delimiter");
    assert!(has_dynamic_delimiter("my $x = <<$delimiter;\n"), "bare scalar delimiter");
}

// ---------------------------------------------------------------------------
// Negative controls
// ---------------------------------------------------------------------------

#[test]
fn antip_reports_nothing_on_ordinary_perl() {
    // Negative control for the whole suite: if this ever fires, the positive
    // assertions above prove nothing.
    let code = "use strict;\nuse warnings;\n\nsub add {\n    my ($a, $b) = @_;\n    return $a + $b;\n}\n\nprint add(1, 2), \"\\n\";\n";

    let found = detect(code);
    assert!(
        found.is_empty(),
        "ordinary Perl must produce no anti-pattern diagnostics; got {:?}",
        found.iter().map(|d| &d.message).collect::<Vec<_>>()
    );
}

#[test]
fn antip_ignores_constructs_inside_comments_and_strings() {
    // `mask_non_code_regions` blanks these before the scan. Widening the
    // character classes must not let a commented or quoted construct through.
    let code = "# my $x = <<${NAME};\nmy $s = \"a <<${NAME} b\";\n";

    let found = detect(code);
    assert!(
        found.is_empty(),
        "commented and quoted constructs must not be reported; got {:?}",
        found.iter().map(|d| &d.message).collect::<Vec<_>>()
    );
}

#[test]
fn antip_eval_fragment_in_a_comment_does_not_seed_a_match() {
    // The eval detector must scan raw source, because masking would blank the
    // contents of the very quoted string it needs to look inside. It therefore
    // checks each match origin against the masked view instead. Without that
    // check, an `eval '` fragment in a comment joins unrelated later lines.
    let code = "# eval '\nmy $x = 1 << 2;\nmy $s = 'ok';\n";

    assert!(
        !has_eval_string(code),
        "an eval fragment inside a comment must not be reported; got {:?}",
        detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
    );

    // Same origin check on one line, and inside a string literal.
    assert!(!has_eval_string("# eval 'x<<y';\n"), "commented eval must not be reported");
    assert!(
        !has_eval_string("my $s = \"eval 'x<<y'\";\n"),
        "an eval fragment inside a string literal must not be reported"
    );
}

#[test]
fn antip_widened_branches_are_masked_inside_comments_and_strings() {
    // `antip_ignores_constructs_inside_comments_and_strings` only exercises the
    // dynamic-delimiter pattern, which this PR does not widen. These are the
    // equivalent controls for the two branches that *were* widened, so a
    // regression in either direction cannot ship green.
    for (label, code) in [
        // Eval: a commented `eval '` bridging to a later quoted string.
        ("eval bridging from a comment", "# eval '\nmy $s = 'a <<'B';\n';\n"),
        // Eval: origin inside a string literal rather than a comment.
        ("eval inside a string literal", "my $s = \"eval 'x<<y'\";\n"),
        // Regex code block anchored in a comment, closing on a later line.
        ("regex code block from a comment", "# (?{ some\n<<'X' })c\n"),
    ] {
        let found = detect(code);
        assert!(
            found.is_empty(),
            "{label}: masked region must not seed a diagnostic; got {:?}",
            found.iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }
}

#[test]
fn antip_eval_keyword_is_not_matched_as_an_identifier_suffix() {
    // Without a leading `\b`, `myeval '...<<...'` matched at the `eval` suffix
    // and reported PL805 on a valid custom-function call.
    assert!(!has_eval_string("myeval 'print <<EOF;';\n"), "single-line custom eval-like call");
    assert!(
        !has_eval_string("myeval 'print <<\"E\";\nbody\nE\n';\n"),
        "multi-line custom eval-like call"
    );

    // `\b` alone still admits a package-qualified call, because `:` is not a
    // word character. Those are calls to some other function of that name.
    assert!(!has_eval_string("Foo::eval 'print <<EOF;';\n"), "package-qualified eval");
    assert!(!has_eval_string("Foo::Bar::eval 'print <<EOF;';\n"), "deeply qualified eval");
    assert!(
        !has_eval_string("Foo::eval 'print <<\"E\";\nbody\nE\n';\n"),
        "multi-line package-qualified eval"
    );

    // The real keyword still reports, including under its explicit spellings.
    assert!(has_eval_string("eval 'print <<EOF;';\n"), "bare eval must still be reported");
    assert!(
        has_eval_string("my $r = eval 'print <<EOF;';\n"),
        "eval after an assignment must still be reported"
    );
    assert!(
        has_eval_string("sub f { eval 'print <<EOF;'; }\n"),
        "eval inside a block must still be reported"
    );
    assert!(
        has_eval_string("CORE::eval 'print <<EOF;';\n"),
        "CORE::eval names the builtin explicitly and must still be reported"
    );

    // `CORE::GLOBAL::` is the override slot, not the builtin: calling it by name
    // invokes a user-defined replacement, so it belongs with `Foo::eval`.
    assert!(
        !has_eval_string("CORE::GLOBAL::eval 'print <<EOF;';\n"),
        "CORE::GLOBAL::eval is a user override, not the builtin"
    );

    // A method call names user-defined code, so it belongs with `Foo::eval`
    // too. The backward path scan stops at `>` and leaves an empty qualifier,
    // which would otherwise fall through to "builtin". Perl requires parens
    // for a method call's arguments, so `->eval '...'` is not valid source;
    // these shapes reach the detector as half-typed or unparseable text, which
    // is exactly what a lint over raw source sees in an editor buffer.
    assert!(!has_eval_string("$obj->eval 'print <<EOF;';\n"), "object method eval");
    assert!(!has_eval_string("Foo->eval 'print <<EOF;';\n"), "class method eval");
    assert!(
        !has_eval_string("$obj->eval 'print <<\"E\";\nbody\nE\n';\n"),
        "multi-line object method eval"
    );
    // The arrow may be spaced off the name, which puts whitespace rather than
    // `>` at the end of the scanned prefix.
    assert!(!has_eval_string("$obj -> eval 'print <<EOF;';\n"), "spaced arrow method eval");
    assert!(!has_eval_string("Foo::Bar->eval 'print <<EOF;';\n"), "qualified class method eval");

    // A fat comma also ends in `>` but introduces the builtin in argument
    // position. Rejecting on a bare trailing `>` would lose this true positive.
    assert!(
        has_eval_string("my %h = (k => eval 'print <<EOF;');\n"),
        "eval after a fat comma is the builtin and must still be reported"
    );
}

#[test]
fn antip_left_shift_in_regex_code_block_is_not_a_heredoc() {
    // PL804 (#13836): `<<` is also Perl's left-shift operator. A shift inside
    // a `(?{ ... })` block declares no heredoc, on one line or several.
    for (label, code) in [
        ("single-line shift by a literal", "m/a(?{ $v = 1 << 3 })c/;\n"),
        ("multi-line shift by a literal", "m/a(?{\n    $v = 1 << 3;\n})c/;\n"),
        ("shift by a variable", "m/a(?{ $v = $y << 2 })c/;\n"),
        ("spelled-out shift operand", "m/a(?{ $v = 1<<FOO })c/;\n"),
        ("postponed block shift", "m/a(??{ $v = 1 << 3 })c/;\n"),
        ("postfix increment shift", "m/a(?{ $v++ <<FOO })c/;\n"),
        ("postfix decrement shift", "m/a(?{ $v-- <<FOO })c/;\n"),
        ("postfix increment adjacent shift", "m/a(?{ $v++<<FOO })c/;\n"),
        ("postfix increment quoted shift", "m/a(?{ $v++ <<'FOO' })c/;\n"),
        ("postfix increment numeric shift", "m/a(?{ $v++ <<3 })c/;\n"),
    ] {
        assert!(
            !has_regex_code_block(code),
            "{label}: a left shift must not be reported as PL804; got {:?}",
            detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }

    // Positive controls: every heredoc spelling still fires.
    for (label, code) in [
        ("dynamic delimiter", "m/a(?{ print <<$var; })c/;\n"),
        ("indented heredoc", "qr/x(?{ print <<~EOF;\nbody\nEOF\n})/;\n"),
        ("spaced double-quoted heredoc", "qr/x(?{ print << \"EOF\";\nbody\nEOF\n})/;\n"),
        ("single-quoted heredoc", "m/a(?{ print <<'EOF'; })c/;\n"),
    ] {
        assert!(
            has_regex_code_block(code),
            "{label}: a heredoc must still be reported as PL804; got {:?}",
            detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }
}

#[test]
fn antip_left_shift_in_eval_string_is_not_a_heredoc() {
    // PL805 (#13836): the eval twin of the regex-code-block shift.
    for (label, code) in [
        ("single-line shift by a literal", "eval '$v = 1 << 3;';\n"),
        ("multi-line shift by a literal", "eval '$v = 1 << 3;\n$v = 2 << 4;';\n"),
        ("shift by a variable", "eval '$v = $y << 2;';\n"),
        ("spelled-out shift operand", "eval '$v = 1<<FOO;';\n"),
        ("double-quoted eval shift", "eval \"$v = 1 << 3;\";\n"),
        ("postfix increment shift", "eval '$v++ <<FOO;';\n"),
        ("postfix decrement shift", "eval '$v-- <<FOO;';\n"),
        ("postfix increment adjacent shift", "eval '$v++<<FOO;';\n"),
        ("postfix increment quoted shift", "eval \"$v++ <<'FOO';\";\n"),
        ("postfix increment numeric shift", "eval '$v++ <<3;';\n"),
    ] {
        assert!(
            !has_eval_string(code),
            "{label}: a left shift must not be reported as PL805; got {:?}",
            detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }

    // Positive controls: every heredoc spelling still fires.
    for (label, code) in [
        ("dynamic delimiter", "eval 'print <<$var;';\n"),
        ("indented heredoc", "eval 'print <<~EOF;\nbody\nEOF\n';\n"),
        ("spaced double-quoted heredoc", "eval 'print << \"EOF\";\nbody\nEOF\n';\n"),
        ("bare heredoc", "eval 'print <<EOF;';\n"),
    ] {
        assert!(
            has_eval_string(code),
            "{label}: a heredoc must still be reported as PL805; got {:?}",
            detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }
}

#[test]
fn antip_numeric_heredoc_delimiter_is_detected_and_numeric_shift_is_not() {
    // Perl admits purely numeric (and digit-led) heredoc delimiters:
    // verified on perl 5.42, `print <<123;`, `print <<~123;` and
    // `print <<123abc;` all read lines until the delimiter line.
    for (label, code) in [
        ("eval numeric heredoc", "eval 'print <<123;\nbody\n123\n';\n"),
        ("eval indented numeric heredoc", "eval 'print <<~123;\n  body\n  123\n';\n"),
    ] {
        assert!(
            has_eval_string(code),
            "{label}: a numeric heredoc must be reported as PL805; got {:?}",
            detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }
    for (label, code) in [
        ("regex numeric heredoc", "qr/x(?{ print <<123;\nbody\n123\n})/;\n"),
        ("regex indented numeric heredoc", "qr/x(?{ print <<~123;\n  body\n  123\n})/;\n"),
    ] {
        assert!(
            has_regex_code_block(code),
            "{label}: a numeric heredoc must be reported as PL804; got {:?}",
            detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }

    // A numeric left shift in term-operand position is not a heredoc, in
    // either detector, adjacent or spaced.
    for (label, code) in [
        ("eval spaced numeric shift", "eval '$v = 1 << 3;';\n"),
        ("eval adjacent numeric shift", "eval '$v = 1<<3;';\n"),
        ("eval adjacent numeric shift operand", "eval '$v = 1 <<123;';\n"),
        ("eval variable numeric shift", "eval '$v = $y <<123;';\n"),
    ] {
        assert!(
            !has_eval_string(code),
            "{label}: a left shift must not be reported as PL805; got {:?}",
            detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }
    for (label, code) in [
        ("regex spaced numeric shift", "m/a(?{ $v = 1 << 3 })c/;\n"),
        ("regex adjacent numeric shift", "m/a(?{ $v = 1<<3 })c/;\n"),
        ("regex adjacent numeric shift operand", "m/a(?{ $v = 1 <<123 })c/;\n"),
        ("regex variable numeric shift", "m/a(?{ $v = $y <<123 })c/;\n"),
    ] {
        assert!(
            !has_regex_code_block(code),
            "{label}: a left shift must not be reported as PL804; got {:?}",
            detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }

    // The body of a top-level numeric heredoc is text, not code: a `(?{ })`
    // block spelled inside it must not fabricate PL804. This pins that the
    // shared declaration pattern also feeds the heredoc body mask.
    let body_is_text = "print <<123;\nqr/x(?{ print <<EOF })/\n123\n";
    assert!(
        !has_regex_code_block(body_is_text),
        "a numeric heredoc body must be masked as text; got {:?}",
        detect(body_is_text).iter().map(|d| &d.message).collect::<Vec<_>>()
    );
}

#[test]
fn antip_multiline_left_shift_is_not_a_dynamic_delimiter() {
    // `1 << ${...}` is a left shift of a scalar dereference, not a heredoc.
    // Keeping the dynamic-delimiter newline horizon keeps this out.
    let code = "my $x = 1 << ${\nfoo};\n";

    assert!(
        !has_dynamic_delimiter(code),
        "a multi-line left shift must not be reported as a dynamic delimiter; got {:?}",
        detect(code).iter().map(|d| &d.message).collect::<Vec<_>>()
    );
}

#[test]
fn antip_unterminated_constructs_do_not_match() {
    // The scan bound comes from each negated class excluding its own
    // terminator, so an unterminated construct must simply not match rather
    // than run to end of file. This is the property that replaces the `\n`
    // horizon; if it regresses, the guardrails below lose their meaning.
    let never_closed = format!("m/x(?{{{}<<{}", "a".repeat(4096), "b".repeat(4096));
    assert!(
        !has_regex_code_block(&never_closed),
        "an unclosed regex code block must not be reported"
    );

    let unclosed_eval = format!("eval '{}<<{}", "a".repeat(4096), "b".repeat(4096));
    assert!(!has_eval_string(&unclosed_eval), "an unclosed eval string must not be reported");
}

// ---------------------------------------------------------------------------
// Scan bound
// ---------------------------------------------------------------------------

/// Dense candidate starts that never close — the shape that forces the engine
/// to consider every start position.
///
/// Measured on current main at 40 KB: ~0.1 ms for the shipped patterns and
/// ~582 ms for the rejected `{0,2000}`-bounded candidate. The 150 ms ceiling
/// sits far above the former and well below the latter, so it discriminates
/// without flaking on a slow runner.
#[test]
fn antip_dense_unclosed_input_stays_bounded() {
    let code = "(?{<<".repeat(8000);
    assert_eq!(code.len(), 40_000);

    let elapsed = median_detect_time(&code);

    assert!(
        elapsed < ceiling(Duration::from_millis(150)),
        "detect_all took {:?} on 40KB of dense unclosed candidates",
        elapsed
    );
}

/// The same bound where the constructs actually close, so `captures_iter`
/// performs many successive searches — the case the `regex` crate documents as
/// `O(m*n^2)` in the general worst case.
#[test]
fn antip_many_matches_stay_bounded() {
    let code = "m/a(?{b<<'X'})c/;\n".repeat(4000);

    let elapsed = median_detect_time(&code);

    assert!(
        elapsed < ceiling(Duration::from_millis(150)),
        "detect_all took {:?} on 4000 matching constructs",
        elapsed
    );
}

/// Scan work must stay linear in input size. A superlinear regression shows up
/// here even if the absolute ceilings above are still met.
#[test]
fn antip_scan_work_scales_linearly() {
    let small = "(?{<<".repeat(4000);
    let large = "(?{<<".repeat(16_000);
    assert_eq!(large.len(), small.len() * 4);

    let small_time = median_detect_time(&small).as_nanos().max(1);
    let large_time = median_detect_time(&large).as_nanos().max(1);

    // Quadratic growth over a 4x input would be ~16x. Allow 8x for constant
    // overhead and runner noise; that still separates linear from quadratic.
    let ratio = large_time / small_time;
    assert!(
        ratio <= 8,
        "detect_all grew {}x over a 4x input increase ({}ns -> {}ns); expected roughly linear",
        ratio,
        small_time,
        large_time
    );
}

/// A realistic file must not regress.
#[test]
fn antip_normal_file_performance() {
    let mut code = String::new();
    for i in 0..1000 {
        code.push_str(&format!("sub routine_{i} {{ my $x = {i}; }} # line {i}\n"));
    }

    let elapsed = median_detect_time(&code);

    assert!(
        elapsed < Duration::from_millis(100),
        "detect_all took {:?} on a 1000-line file; expected <100ms",
        elapsed
    );
}

#[test]
fn antip_postponed_opener_detected_and_linear_on_production_seam() {
    // #14390 intent, carried across the #3597 rewrite of the detection seam:
    // the postponed opener `(??{` is reported like `(?{`, and adversarial
    // unclosed input stays fast through `detect_all` itself rather than
    // through a private copy of a pattern.
    assert!(
        has_regex_code_block("m/a(??{b<<'X'})c/"),
        "postponed code block heredoc must be reported"
    );

    let pathological = format!("{}{}", "(??{", "a".repeat(5000));
    let start = Instant::now();
    let _ = detect(&pathological);
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(50),
        "postponed-opener scan took {elapsed:?} on 5KB unclosed input; expected linear behavior"
    );
}

#[test]
fn antip_triple_question_opener_is_not_a_code_block() {
    // `(???{` is not valid Perl opener syntax. #14390 pinned this against the
    // old regex static; the opener scan must keep the same discipline while
    // `(?{` keeps being detected.
    assert!(!has_regex_code_block("m/a(???{b<<'X'})c/"));
    assert!(has_regex_code_block("m/a(?{b<<'X'})c/"));
}
