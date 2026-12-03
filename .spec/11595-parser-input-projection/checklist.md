# Qualification

- Exercise lexical geometry and revision through the public strict lexer boundary using independently authored source/ranges.
- Run the existing split and marker consumers' compatibility tests. Existing live LSP handlers retain their own adoption and publication owners.
- Exercise prefix and unrelated-output substitution through the real parser and public snapshot constructor. Preserve those controls for the producer owner.
- Bind P05 to the immutable source producer once #7302/#7304 export their accepted document and canonical revision. Identical bytes in two roots and a later generation must reject cross-binding.
- Bind P07 to the sealed parser invocation once #7001/#7022/#7072 export the joined authorities. A content or AST equality check cannot distinguish two identical invocations.
- Review the candidate and recheck the protected PR route before integration. No holder, live adapter, cache, semantic, readiness, publication or work-avoidance claim follows from lexical derivation.

## Reproduction

On the predecessor c0f1524410e458fc11ecfcec447d89f3155cb3bd, copy operation_controls.rs from this packet into crates/perl-parser/tests/. Run the following after the matching cargo-admitted preflight:

    scripts/cargo-admitted test -p perl-parser --profile agent --locked --no-default-features --features incremental --test operation_controls

The genuine prefix control passed. Both intended refusal assertions failed: validate_against accepted the full-document relabel and accepted a different equal-length program's AST. This file intentionally targets the predecessor's public API. It lives outside the ordinary candidate suite.

For the lexical candidate run:

    scripts/cargo-admitted test -p perl-lexer --profile agent --locked --lib --test parser_input_projection --test focused_regression_contracts

The integration vectors specify the expected geometry and an independently computed SHA-256. Negative and retention controls cover non-code text, changed policy/header, payload-only changes, missing authority and explicit EOF. Unknown source identity and unavailable full content revision remain producer-bound test gaps.

The companion #7001 branch is agent/7001-snapshot-output-binding. For the two-branch check, combine the two reviewed commits in a disposable worktree, copy joined_controls.rs from this packet into crates/perl-parser/tests/ and run:

    scripts/cargo-admitted test -p perl-parser --profile agent --locked --no-default-features --features incremental --test joined_controls

This exercises the real lexer and parser snapshot APIs. It checks that the native operation accepts its own projected bytes, refuses the complete document, and refuses different bytes of equal length. A second invocation with identical bytes, AST and configuration must reject the first invocation's ID. This does not provide a validation receipt, work receipt or accepted document subject.
