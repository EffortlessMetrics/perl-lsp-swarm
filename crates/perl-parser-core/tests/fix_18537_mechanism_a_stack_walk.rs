//! Issue #18537 mechanism A: recursive `contains_heredoc` / `contains_left_shift`
//! walks on left-deep binary trees overflowed small stacks during statement
//! terminator handling. These inputs must complete without process abort.

use perl_parser_core::{ParseError, Parser};
use perl_tdd_support::must_with;
use std::thread;

const ONE_MIB_STACK: usize = 1024 * 1024;
const DEEP_TERMS: usize = 20_000;

fn build_add_chain(terms: usize) -> String {
    let mut expr = String::from("1");
    for _ in 1..terms {
        expr.push_str("+1");
    }
    format!("my $x = {};", expr)
}

/// The chain is parsed to its end, so the statement-terminator walks run on the
/// full tree, and is then refused as too deep for recursive consumers.
fn assert_refused_on_one_mib_stack(source: &str, operators: usize) -> Result<(), String> {
    let source = source.to_owned();
    let handle = thread::Builder::new()
        .stack_size(ONE_MIB_STACK)
        .spawn(move || Parser::new(&source).parse())
        .map_err(|e| format!("failed to spawn parser thread: {e}"))?;
    match handle.join() {
        // Program, declaration, one level per operator, and the operand.
        Ok(Err(ParseError::TreeDepthExceeded { depth, .. })) if depth == operators + 3 => Ok(()),
        Ok(other) => Err(format!("expected a depth refusal, got {:?}", other.err())),
        Err(_) => Err("parser thread aborted (likely stack overflow)".into()),
    }
}

#[test]
fn deep_add_chain_does_not_abort_on_statement_terminator_walk() {
    must_with(
        assert_refused_on_one_mib_stack(&build_add_chain(DEEP_TERMS), DEEP_TERMS - 1),
        "left-deep addition chain must not overflow the stack",
    );
}

#[test]
fn deep_dot_chain_does_not_abort_on_statement_terminator_walk() {
    let mut expr = String::from("'a'");
    for _ in 0..DEEP_TERMS {
        expr.push_str(" . 'b'");
    }
    let source = format!("my $x = {};", expr);
    must_with(
        assert_refused_on_one_mib_stack(&source, DEEP_TERMS),
        "left-deep concatenation chain must not overflow the stack",
    );
}

#[test]
fn deep_and_chain_does_not_abort_on_statement_terminator_walk() {
    let mut expr = String::from("1");
    for _ in 0..DEEP_TERMS {
        expr.push_str(" && 1");
    }
    let source = format!("my $x = {};", expr);
    must_with(
        assert_refused_on_one_mib_stack(&source, DEEP_TERMS),
        "left-deep logical-and chain must not overflow the stack",
    );
}

#[test]
fn deep_identifier_left_shift_and_chain_does_not_abort_on_statement_terminator_walk() {
    let mut expr = String::from("foo << 1");
    for _ in 0..DEEP_TERMS {
        expr.push_str(" && 1");
    }
    let source = format!("my $x = {};", expr);
    must_with(
        assert_refused_on_one_mib_stack(&source, DEEP_TERMS + 1),
        "identifier-left-shift with deep && chain must not overflow the stack",
    );
}
