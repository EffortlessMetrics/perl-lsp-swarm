use proptest::prelude::*;

const REGRESS_DIR: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/_proptest-regressions/prop_deletion");

// Include the shared utilities
include!("prop_test_utils.rs");

/// Delete whitespace between tokens that can be safely joined
pub fn delete_on_breakable(src: &str) -> String {
    let toks = lex_core_spans(src);
    if toks.is_empty() {
        return String::new();
    }

    let mut result = String::new();
    let mut starts = Vec::with_capacity(toks.len());
    let mut prev_end = 0;

    for (i, tok) in toks.iter().enumerate() {
        // Include any text before this token's start
        if tok.start > prev_end {
            let gap = &src[prev_end..tok.start];

            // Leading whitespace stays, and so does a gap that keeps tokens apart.
            if i == 0 || !gap_edit_safe(src, &toks, i - 1, &result, &starts, gap, "") {
                result.push_str(gap);
            }
        }

        // Add the token itself
        starts.push(result.len());
        result.push_str(&tok.text);
        prev_end = tok.end;
    }

    // Include any trailing text
    if prev_end < src.len() {
        result.push_str(&src[prev_end..]);
    }

    result
}

/// Inputs the random cases have failed on: one literal spans three tokens.
#[test]
fn literals_that_span_several_tokens_keep_their_gaps() {
    let texts = |s: &str| -> Vec<_> { lex_core_spans(s).into_iter().map(|t| t.text).collect() };
    for src in ["0 e-0", "0e-\t0", "a=0E+ 0", "v0\t.0", "A::: 0"] {
        assert_eq!(texts(src), texts(&delete_on_breakable(src)), "{src:?}");
    }
    for src in ["v0.0C", "a.0.a", "].0._", "$0{v0]"] {
        assert_eq!(texts(src), texts(&respace_preserving(src, " ")), "{src:?}");
    }
    assert_eq!(delete_on_breakable("( a + b )"), "(a+b)");
    assert_eq!(respace_preserving("(a+b)", " "), "( a + b )");
}

proptest! {
    #![proptest_config(parser_proptest_config(REGRESS_DIR, 256))]

    #[test]
    fn delete_preserves_core_tokens(
        s in "[a-zA-Z0-9 \t\n()\\[\\];:,.+=\\-*]+",
    ) {
        // Use simple alphanumeric and basic operators to avoid edge cases

        let before = lex_core_spans(&s);
        let deleted = delete_on_breakable(&s);
        let after = lex_core_spans(&deleted);

        // The core tokens should be the same
        prop_assert_eq!(
            before.len(),
            after.len(),
            "Token count changed: {} -> {} for input {:?} -> {:?}",
            before.len(),
            after.len(),
            s,
            deleted
        );

        for (i, (b, a)) in before.iter().zip(after.iter()).enumerate() {
            prop_assert_eq!(
                &b.text,
                &a.text,
                "Token {} text changed: {:?} -> {:?}",
                i,
                b.text,
                a.text
            );
            prop_assert_eq!(
                std::mem::discriminant(&b.kind),
                std::mem::discriminant(&a.kind),
                "Token {} type changed: {:?} -> {:?}",
                i,
                b.kind,
                a.kind
            );
        }
    }

    #[test]
    fn delete_then_respace_preserves_tokens(
        s in "[a-zA-Z0-9 \t\n()\\[\\];:,.+=\\-*]+",
        ws in r"[ \t\n]*",
    ) {
        // Use simple alphanumeric and basic operators to avoid edge cases

        // Test that deletion followed by respacing preserves token structure
        // This verifies both operations are token-preserving

        let deleted = delete_on_breakable(&s);
        let respaced = respace_preserving(&deleted, &ws);

        let deleted_toks = lex_core_spans(&deleted);
        let respaced_toks = lex_core_spans(&respaced);

        // Both should have the same tokens
        prop_assert_eq!(
            deleted_toks.len(),
            respaced_toks.len(),
            "Token count changed between deleted and respaced for input {:?} -> deleted {:?} -> respaced {:?}",
            s,
            deleted,
            respaced
        );

        for (i, (d, r)) in deleted_toks.iter().zip(respaced_toks.iter()).enumerate() {
            prop_assert_eq!(
                &d.text,
                &r.text,
                "Token {} text changed between deleted and respaced",
                i
            );
        }
    }

    #[test]
    fn delete_is_idempotent(
        s in "[a-zA-Z0-9 \t\n()\\[\\];:,.+=\\-*/!?%&|<>]+",
    ) {
        let once = delete_on_breakable(&s);
        let twice = delete_on_breakable(&once);

        prop_assert_eq!(
            once,
            twice,
            "Deleting breakable whitespace should be idempotent for input {:?}",
            s
        );
    }

    #[test]
    fn delete_preserves_leading_and_trailing_whitespace(
        lead in r"[ \t\n]{0,8}",
        body in "[a-zA-Z0-9()\\[\\];:,.+=\\-*]{1,64}",
        trail in r"[ \t\n]{0,8}",
    ) {
        let s = format!("{lead}{body}{trail}");
        let deleted = delete_on_breakable(&s);

        prop_assert!(
            deleted.starts_with(&lead),
            "Leading whitespace changed: input {:?}, output {:?}",
            s,
            deleted
        );
        prop_assert!(
            deleted.ends_with(&trail),
            "Trailing whitespace changed: input {:?}, output {:?}",
            s,
            deleted
        );
    }
}
