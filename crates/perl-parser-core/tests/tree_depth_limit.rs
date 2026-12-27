//! No input may produce a tree too deep for its recursive consumers, and no
//! input may overflow the parser's own stack.
//!
//! Optimized, every parse here runs on a 2 MiB thread, the default for a Rust
//! thread. An overflow aborts the whole test process.

use perl_parser_core::{Node, NodeKind, ParseError, ParseStopCause, Parser};
use std::thread;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// The merge queue tests without optimization, where frames are several times
/// larger: the parser then overflows 4 MiB but not 8 MiB.
const PARSER_STACK: usize = if cfg!(debug_assertions) { 8 * 1024 * 1024 } else { 2 * 1024 * 1024 };
const MAX_TREE_DEPTH: usize = 1024;

fn on_parser_stack<T: Send + 'static>(
    run: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Box<dyn std::error::Error>> {
    let worker = thread::Builder::new().stack_size(PARSER_STACK).spawn(run)?;
    worker.join().map_err(|_| "parser thread panicked".into())
}

fn parse(source: String) -> Result<Result<Node, ParseError>, Box<dyn std::error::Error>> {
    on_parser_stack(move || {
        let mut parser = Parser::new(&source);
        let ast = parser.parse()?;
        match parser.errors().first() {
            Some(error) => Err(error.clone()),
            None => Ok(ast),
        }
    })
}

fn depth(root: &Node) -> usize {
    let mut deepest = 0;
    let mut stack = vec![(root, 1)];
    while let Some((node, level)) = stack.pop() {
        deepest = deepest.max(level);
        stack.extend(node.children().into_iter().map(|child| (child, level + 1)));
    }
    deepest
}

fn chain(operator: &str, terms: usize) -> String {
    format!("my $x = {};", vec!["$v"; terms].join(operator))
}

#[test]
fn a_chain_is_refused_exactly_beyond_the_limit() -> TestResult {
    // Program, declaration, then one level per operator and one for the operand.
    let longest = MAX_TREE_DEPTH - 2;
    let ast = parse(chain(" . ", longest))??;
    assert_eq!(depth(&ast), MAX_TREE_DEPTH);

    let refused = parse(chain(" . ", longest + 1))?;
    assert_eq!(
        refused.err(),
        Some(ParseError::TreeDepthExceeded {
            depth: MAX_TREE_DEPTH + 1,
            max_depth: MAX_TREE_DEPTH,
            location: "my $x = ".len(),
        })
    );
    Ok(())
}

#[test]
fn every_looping_operator_family_is_bounded() -> TestResult {
    for operator in [
        " . ", " + ", " * ", " << ", " & ", " | ", " ^ ", " && ", " || ", " // ", " and ", " or ",
        " xor ", " x ",
    ] {
        let result = parse(chain(operator, 50_000))?;
        assert!(
            matches!(result, Err(ParseError::TreeDepthExceeded { .. })),
            "{operator:?}: {:?}",
            result.err()
        );
    }
    Ok(())
}

#[test]
fn a_refused_tree_is_reported_as_a_resource_limit() -> TestResult {
    let output = on_parser_stack(|| Parser::new(&chain(" . ", 5_000)).parse_with_recovery())?;
    assert!(matches!(
        output.stop_cause(),
        Some(ParseStopCause::NestingOrDepthBudgetExhausted { limit: MAX_TREE_DEPTH, .. })
    ));
    assert_eq!(output.diagnostics.len(), 1);
    assert!(output.diagnostics[0].is_recursion_limit());
    Ok(())
}

#[test]
fn self_nesting_constructs_hit_a_limit_instead_of_the_stack() -> TestResult {
    let n = 5_000;
    let nest = |open: &str, close: &str| format!("{}1{};", open.repeat(n), close.repeat(n));
    for (name, source) in [
        ("blocks", nest("{", "}")),
        ("assignments", nest("$a = ", "")),
        ("logical assignments", nest("$a ||= ", "")),
        ("then-branches", nest("$a ? ", " : 1")),
        ("else-branches", nest("$a ? 1 : ", "")),
        ("returns", nest("return ", "")),
        ("typeglob bodies", nest("*{", "}")),
        ("assigned typeglob bodies", format!("{}$x{} = 1;", "*{".repeat(n), "}".repeat(n))),
        ("an assigned typeglob's chain", format!("*{{{}}} = 1;", vec!["$v"; n].join(" . "))),
    ] {
        let result = parse(source)?;
        assert!(
            result.as_ref().is_err_and(ParseError::is_recursion_limit),
            "{name}: {:?}",
            result.err()
        );
    }
    Ok(())
}

/// Plain blocks spend no recursion depth, so every `*{...}` body must count the
/// blocks already open around it. Otherwise each one allows another 192.
#[test]
fn typeglob_bodies_share_the_block_limit_of_the_blocks_around_them() -> TestResult {
    let limit = 192;
    let outer = limit / 2;
    for tail in ["", " = 1"] {
        let nested = |inner: usize| {
            let body = format!("{}$x;{}", "{".repeat(inner), "}".repeat(inner));
            format!("{}*{{{body}}}{tail};{}", "{".repeat(outer), "}".repeat(outer))
        };

        // A block is not a supported typeglob body, so this may be a syntax
        // error, but it is within the limit.
        let allowed = parse(nested(limit - outer))?;
        assert!(
            !allowed.as_ref().is_err_and(ParseError::is_recursion_limit),
            "{tail:?}: {:?}",
            allowed.err()
        );

        let refused = parse(nested(limit - outer + 1))?;
        assert_eq!(
            refused.err(),
            Some(ParseError::NestingTooDeep { depth: limit + 1, max_depth: limit }),
            "{tail:?}"
        );
    }

    // Each construct alone stays inside its own limit here; together they would
    // hold about 3,800 blocks on the stack.
    let levels = 20;
    let open = format!("{}*{{", "{".repeat(190));
    let close = format!("}}{}", "}".repeat(190));
    let result = parse(format!("{}$x{}", open.repeat(levels), close.repeat(levels)))?;
    assert!(result.as_ref().is_err_and(ParseError::is_recursion_limit), "{:?}", result.err());
    Ok(())
}

#[test]
fn long_else_chains_parse_and_stay_right_associative() -> TestResult {
    let arms = 400;
    let source: String = (0..arms).map(|i| format!("$x == {i} ? 'v{i}' : ")).collect();
    let ast = parse(format!("{source} 'last';"))??;

    let NodeKind::Program { statements } = &ast.kind else { return Err("not a program".into()) };
    let NodeKind::ExpressionStatement { expression } = &statements[0].kind else {
        return Err("not an expression statement".into());
    };
    let mut node: &Node = expression;
    let mut seen = 0;
    while let NodeKind::Ternary { then_expr, else_expr, .. } = &node.kind {
        let NodeKind::String { value, .. } = &then_expr.kind else {
            return Err(format!("arm {seen} lost its value").into());
        };
        assert_eq!(value.trim_matches('\''), format!("v{seen}"));
        assert_eq!(node.location.end, ast.location.end - 1);
        node = else_expr;
        seen += 1;
    }
    assert_eq!(seen, arms);
    Ok(())
}

/// `perl -MO=Deparse,-p` prints `(($c ? 1 : 2), ($d ? 3 : 4))`. Nesting the rest
/// of the list in the else-branch made tree depth grow with list length.
#[test]
fn a_ternary_leaves_the_rest_of_the_list_to_the_list() -> TestResult {
    let ast = parse("my @a = ($c ? 1 : 2, $d ? 3 : 4, 5);".to_owned())??;
    let mut stack = vec![&ast];
    let mut lists = Vec::new();
    while let Some(node) = stack.pop() {
        if let NodeKind::ArrayLiteral { elements } = &node.kind {
            lists.push(elements.iter().map(|e| e.kind.kind_name()).collect::<Vec<_>>());
        }
        stack.extend(node.children());
    }
    assert_eq!(lists, [["Ternary", "Ternary", "Number"]]);

    let pairs = "$k => $c ? 1 : 2, ".repeat(5_000);
    assert!(depth(&parse(format!("my %h = ({pairs});"))??) < 10);
    Ok(())
}

/// `perl -MO=Deparse,-p` prints `(($c ? $x : 'key'), 5)`.
#[test]
fn a_bareword_else_branch_before_a_fat_arrow_is_quoted() -> TestResult {
    let ast = parse("my %h = ($c ? $x : key => 5);".to_owned())??;
    let mut stack = vec![&ast];
    while let Some(node) = stack.pop() {
        if let NodeKind::Ternary { else_expr, .. } = &node.kind {
            assert!(
                matches!(&else_expr.kind, NodeKind::String { value, .. } if value == "key"),
                "{:?}",
                else_expr.kind.kind_name()
            );
            return Ok(());
        }
        stack.extend(node.children());
    }
    Err("no ternary in the tree".into())
}

/// The chain is refused by the nested parser of the typeglob body. Recovering
/// around it would return a partial tree for a file reported as not analyzed.
#[test]
fn a_refused_typeglob_body_refuses_the_whole_file() -> TestResult {
    let glob = format!("*{{{}}}", vec!["$v"; 1_100].join(" . "));
    for source in [
        format!("my $a = 1; {glob} = 1; my $b = 2;"),
        format!("my $a = 1; {glob}; my $b = 2;"),
        format!("sub f {{ my $a = 1; {glob} = 1; }} my $b = 2;"),
        format!("use feature 'switch'; given ($a) {{ {glob} = 1; }} my $b = 2;"),
        format!("my $h = {{ {glob} => 1 }}; my $b = 2;"),
    ] {
        let refused = on_parser_stack(move || Parser::new(&source).parse().err())?;
        assert!(
            matches!(refused, Some(ParseError::TreeDepthExceeded { .. })),
            "a tree was returned, or another error: {refused:?}"
        );
    }
    Ok(())
}
