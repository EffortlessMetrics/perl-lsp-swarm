//! Test parser depth limit to prevent stack overflow on deeply nested constructs
//!
//! This test verifies that the parser cleanly rejects deeply nested constructs
//! instead of crashing with a stack overflow. The parser enforces two distinct
//! guards (perl-parser-core/src/engine/parser/mod.rs:195-196): a recursion
//! budget of 128 levels (`ParseError::RecursionDepthExhausted`) and a
//! structural block-nesting limit of 512 levels (`ParseError::NestingTooDeep`).
//! Depth-limit assertions match through `ParseError::is_recursion_limit()` so
//! they stay correct whichever guard fires (#15432 P1).

use perl_parser::{ParseError, Parser};
use perl_tdd_support::must_err;

/// Test that deeply nested blocks are rejected with NestingTooDeep error
#[test]
fn parser_depth_limit_nested_blocks() {
    // Create nested blocks beyond the limit.
    //
    // Nested blocks charge only the structural guard
    // (`MAX_BLOCK_NESTING_DEPTH = 512`, perl-parser-core/src/engine/parser/mod.rs:196);
    // a statement that starts with `{` skips the recursion guard entirely, so
    // 200 levels parse cleanly. The structural guard fires at depth 513.
    let depth = 600;
    let mut code = String::new();

    // Opening braces
    for _ in 0..depth {
        code.push_str("{ ");
    }

    // Closing braces
    for _ in 0..depth {
        code.push_str("} ");
    }

    let mut parser = Parser::new(&code);
    let result = parser.parse();

    assert!(result.is_err(), "Expected error for deeply nested blocks");
    assert!(
        matches!(must_err(result), ParseError::NestingTooDeep { .. }),
        "Expected NestingTooDeep error for deeply nested blocks"
    );
}

/// Test that deeply nested parentheses in expressions are rejected
#[test]
fn parser_depth_limit_nested_parens() {
    // Create deeply nested parentheses beyond the limit
    let depth = 200;
    let mut code = String::new();

    // Opening parens
    for _ in 0..depth {
        code.push('(');
    }
    code.push_str("42");
    // Closing parens
    for _ in 0..depth {
        code.push(')');
    }

    let mut parser = Parser::new(&code);
    let result = parser.parse();

    assert!(result.is_err(), "Expected error for deeply nested parentheses");
    let error = must_err(result);
    // Parenthesized expressions are guarded by the recursion budget
    // (`MAX_RECURSION_DEPTH = 128` -> `RecursionDepthExhausted`), not by the
    // structural block guard. Match through the documented depth-limit
    // predicate (perl-parser-core/src/syntax/error/mod.rs:1633).
    assert!(
        error.is_recursion_limit(),
        "Expected a depth-limit error for deeply nested parentheses, got: {error:?}"
    );
}

/// Test that deeply nested array literals are rejected
#[test]
fn parser_depth_limit_nested_arrays() {
    // Create deeply nested arrays beyond the limit
    let depth = 200;
    let mut code = String::new();

    // Opening brackets
    for _ in 0..depth {
        code.push('[');
    }
    code.push('1');
    // Closing brackets
    for _ in 0..depth {
        code.push(']');
    }

    let mut parser = Parser::new(&code);
    let result = parser.parse();

    assert!(result.is_err(), "Expected error for deeply nested arrays");
    let error = must_err(result);
    // Array literals deliberately double-charge the recursion budget
    // (perl-parser-core/src/engine/parser/expressions/primary.rs:1165), so the
    // stop is a recursion-limit stop, not a structural nesting stop.
    assert!(
        error.is_recursion_limit(),
        "Expected a depth-limit error for deeply nested arrays, got: {error:?}"
    );
}

/// Test that reasonably nested constructs still work (well below the limit)
#[test]
fn parser_depth_limit_reasonable_nesting() {
    // Create nested blocks well below the limit (15 levels)
    // With depth limit 128 and multiple increments per level,
    // 15 levels is safely under the limit
    let depth = 15;
    let mut code = String::new();

    // Opening braces
    for _ in 0..depth {
        code.push_str("{ ");
    }

    // Closing braces
    for _ in 0..depth {
        code.push_str("} ");
    }

    let mut parser = Parser::new(&code);
    let result = parser.parse();

    assert!(result.is_ok(), "Expected success for reasonable nesting depth");
}

/// Test mixed nesting types (blocks + expressions)
#[test]
fn parser_depth_limit_mixed_nesting() {
    // Create a mix of blocks and expressions that exceeds the limit.
    // Each { ( pair adds multiple depth increments, so depth=100 should
    // quickly exceed the limit of 128 and trigger NestingTooDeep.
    let depth = 100;
    let mut code = String::new();

    for _ in 0..depth {
        code.push_str("{ (");
    }

    code.push_str("42");

    for _ in 0..depth {
        code.push_str(") }");
    }

    let mut parser = Parser::new(&code);
    let result = parser.parse();

    assert!(result.is_err(), "Expected error for mixed deep nesting");
    let error = must_err(result);
    assert!(
        error.is_recursion_limit(),
        "Expected a depth-limit error for mixed deep nesting, got: {error:?}"
    );
}

/// Test that the limit applies to control flow nesting
#[test]
fn parser_depth_limit_nested_control_flow() {
    // Create deeply nested if statements
    let depth = 200;
    let mut code = String::new();

    for _ in 0..depth {
        code.push_str("if (1) { ");
    }

    code.push_str("my $x = 1;");

    for _ in 0..depth {
        code.push_str(" }");
    }

    let mut parser = Parser::new(&code);
    let result = parser.parse();

    assert!(result.is_err(), "Expected error for deeply nested control flow");
    let error = must_err(result);
    assert!(
        error.is_recursion_limit(),
        "Expected a depth-limit error for deeply nested control flow, got: {error:?}"
    );
}

/// Test that exact limit boundary works correctly (just below limit)
#[test]
fn parser_depth_limit_boundary_below() {
    // Create nested parens just below the limit
    // With 15 parens and parse_expression + parse_primary both incrementing,
    // we get about 30 depth which is well under 128
    let depth = 15;
    let mut code = String::new();

    for _ in 0..depth {
        code.push('(');
    }
    code.push_str("42");
    for _ in 0..depth {
        code.push(')');
    }

    let mut parser = Parser::new(&code);
    let result = parser.parse();

    assert!(result.is_ok(), "Expected success for nesting just below limit");
}

/// Test that exact limit boundary fails correctly (just above limit)
#[test]
fn parser_depth_limit_boundary_above() {
    // Create nested parens that exceed the limit (100 levels)
    let depth = 200;
    let mut code = String::new();

    for _ in 0..depth {
        code.push('(');
    }
    code.push_str("42");
    for _ in 0..depth {
        code.push(')');
    }

    let mut parser = Parser::new(&code);
    let result = parser.parse();

    assert!(result.is_err(), "Expected error for nesting just above limit");
    let error = must_err(result);
    assert!(
        error.is_recursion_limit(),
        "Expected a depth-limit error for nesting just above limit, got: {error:?}"
    );
}
