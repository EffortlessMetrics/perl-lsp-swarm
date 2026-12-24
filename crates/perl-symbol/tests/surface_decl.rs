//! Tests for `perl-symbol-surface` SymbolDecl extraction (MVP).
//!
//! These tests validate that `extract_symbol_decls` correctly walks the AST
//! and produces `SymbolDecl` values for packages, subroutines, variables,
//! constants, and classes — without depending on `perl-parser-core`.
#![deny(clippy::map_err_ignore)] // Cohort C0 activation (#12598): census-clean on all targets; new findings move the crate to C1.

use perl_ast::{Node, NodeKind, SourceLocation};
use perl_symbol::surface::{SymbolDecl, extract_symbol_decls};
use perl_symbol::{SymbolKind, VarKind};
use perl_tdd_support::must_some;

fn loc(start: usize, end: usize) -> SourceLocation {
    SourceLocation { start, end }
}

fn named_sub(name: &str, start: usize, end: usize) -> Node {
    Node::new(
        NodeKind::Subroutine {
            name: Some(name.to_string()),
            name_span: Some(loc(start + 4, start + 4 + name.len())),
            declarator: None,
            prototype: None,
            signature: None,
            attributes: vec![],
            body: Box::new(Node::new(NodeKind::Block { statements: vec![] }, loc(end - 2, end))),
        },
        loc(start, end),
    )
}

#[test]
fn declaration_names_conditional_package_context_does_not_leak() {
    let outer = Node::new(
        NodeKind::Package { name: "Outer".into(), name_span: loc(8, 13), block: None },
        loc(0, 14),
    );
    let inner = Node::new(
        NodeKind::Package { name: "Inner".into(), name_span: loc(30, 35), block: None },
        loc(22, 36),
    );
    let conditional = Node::new(
        NodeKind::If {
            condition: Box::new(Node::new(NodeKind::Number { value: "1".into() }, loc(18, 19))),
            then_branch: Box::new(Node::new(
                NodeKind::Block { statements: vec![inner, named_sub("same", 37, 49)] },
                loc(21, 51),
            )),
            elsif_branches: vec![],
            else_branch: None,
            keyword: None,
        },
        loc(15, 51),
    );
    let root = Node::new(
        NodeKind::Program { statements: vec![outer, conditional, named_sub("same", 52, 64)] },
        loc(0, 64),
    );
    let declarations = extract_symbol_decls(&root, None);
    assert_eq!(declarations.len(), 4);
    let subs: Vec<_> = declarations.iter().filter(|d| d.kind == SymbolKind::Subroutine).collect();
    assert_eq!(subs.len(), 2);
    assert_eq!(subs[0].qualified_name, "Inner::same");
    assert_eq!(subs[0].container.as_deref(), Some("Inner"));
    assert_eq!(subs[0].anchor_span, Some((41, 45)));
    assert_eq!(subs[1].qualified_name, "Outer::same");
    assert_eq!(subs[1].container.as_deref(), Some("Outer"));
    assert_eq!(subs[1].anchor_span, Some((56, 60)));
}

fn assert_wrapper_preserves_named_argument(module: &str, call: &str) {
    let import = Node::new(
        NodeKind::Use { module: module.into(), args: vec![], has_filter_risk: false },
        loc(0, 15),
    );
    let variable = Node::new(
        NodeKind::VariableDeclaration {
            declarator: "my".into(),
            variable: Box::new(Node::new(
                NodeKind::Variable { sigil: "$".into(), name: "VALUE".into() },
                loc(25, 31),
            )),
            attributes: vec![],
            initializer: None,
        },
        loc(22, 31),
    );
    let invocation = Node::new(
        NodeKind::FunctionCall { name: call.into(), args: vec![variable, named_sub("ub", 33, 44)] },
        loc(16, 45),
    );
    let root = Node::new(NodeKind::Program { statements: vec![import, invocation] }, loc(0, 45));
    let declarations = extract_symbol_decls(&root, None);
    assert_eq!(declarations.len(), 2, "one constant wrapper and one named argument");
    assert_eq!(declarations[0].kind, SymbolKind::Constant);
    assert_eq!(declarations[0].name, "VALUE");
    assert_eq!(declarations[0].anchor_span, Some((25, 31)));
    assert_eq!(declarations[0].declarator.as_deref(), Some(call));
    assert_eq!(declarations[1].kind, SymbolKind::Subroutine);
    assert_eq!(declarations[1].name, "ub");
    assert_eq!(declarations[1].anchor_span, Some((37, 39)));
}

#[test]
fn declaration_names_const_fast_keeps_wrapper_count_and_named_argument() {
    assert_wrapper_preserves_named_argument("Const::Fast", "const");
}

#[test]
fn declaration_names_readonly_keeps_wrapper_count_and_named_argument() {
    assert_wrapper_preserves_named_argument("Readonly", "Readonly");
}

fn assert_wrapper_preserves_initializer(module: &str, call: &str, list: bool) {
    let variable =
        Node::new(NodeKind::Variable { sigil: "$".into(), name: "VALUE".into() }, loc(25, 31));
    let initializer = Some(Box::new(Node::new(
        NodeKind::Subroutine {
            name: None,
            name_span: None,
            declarator: None,
            prototype: None,
            signature: None,
            attributes: vec![],
            body: Box::new(Node::new(
                NodeKind::Block { statements: vec![named_sub("ub", 43, 54)] },
                loc(41, 56),
            )),
        },
        loc(37, 56),
    )));
    let declaration = if list {
        NodeKind::VariableListDeclaration {
            declarator: "my".into(),
            variables: vec![
                variable,
                Node::new(
                    NodeKind::Variable { sigil: "$".into(), name: "COUNT".into() },
                    loc(33, 39),
                ),
            ],
            attributes: vec![],
            initializer,
        }
    } else {
        NodeKind::VariableDeclaration {
            declarator: "my".into(),
            variable: Box::new(variable),
            attributes: vec![],
            initializer,
        }
    };
    let root = Node::new(
        NodeKind::Program {
            statements: vec![
                Node::new(
                    NodeKind::Use { module: module.into(), args: vec![], has_filter_risk: false },
                    loc(0, 15),
                ),
                Node::new(
                    NodeKind::FunctionCall {
                        name: call.into(),
                        args: vec![Node::new(declaration, loc(22, 56))],
                    },
                    loc(16, 57),
                ),
            ],
        },
        loc(0, 57),
    );
    let declarations = extract_symbol_decls(&root, Some("Outer"));
    let constants = if list { 2 } else { 1 };
    assert_eq!(declarations.len(), constants + 1, "wrapper constants and initializer sub only");
    assert_eq!(declarations[0].kind, SymbolKind::Constant);
    assert_eq!(declarations[0].name, "VALUE");
    assert_eq!(declarations[0].anchor_span, Some((25, 31)));
    if list {
        assert_eq!(declarations[1].kind, SymbolKind::Constant);
        assert_eq!(declarations[1].name, "COUNT");
        assert_eq!(declarations[1].anchor_span, Some((33, 39)));
    }
    let nested = &declarations[constants];
    assert_eq!(nested.kind, SymbolKind::Subroutine);
    assert_eq!(nested.name, "ub");
    assert_eq!(nested.qualified_name, "Outer::ub");
    assert_eq!(nested.container.as_deref(), Some("Outer"));
    assert_eq!(nested.full_span, (43, 54));
    assert_eq!(nested.anchor_span, Some((47, 49)));
}

#[test]
fn declaration_names_const_fast_preserves_single_initializer() {
    assert_wrapper_preserves_initializer("Const::Fast", "const", false);
}

#[test]
fn declaration_names_const_fast_preserves_list_initializer() {
    assert_wrapper_preserves_initializer("Const::Fast", "const", true);
}

#[test]
fn declaration_names_readonly_preserves_single_initializer() {
    assert_wrapper_preserves_initializer("Readonly", "Readonly", false);
}

#[test]
fn declaration_names_readonly_preserves_list_initializer() {
    assert_wrapper_preserves_initializer("Readonly", "Readonly", true);
}

// ── Package ──────────────────────────────────────────────────────────────────

#[test]
fn test_package_produces_symbol_decl() {
    // package MyApp;
    let node = Node::new(
        NodeKind::Package { name: "MyApp".to_string(), name_span: loc(8, 13), block: None },
        loc(0, 14),
    );
    let program = Node::new(NodeKind::Program { statements: vec![node] }, loc(0, 14));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 1);
    let d = &decls[0];
    assert_eq!(d.kind, SymbolKind::Package);
    assert_eq!(d.name, "MyApp");
    assert_eq!(d.qualified_name, "MyApp");
    assert_eq!(d.full_span, (0, 14));
    assert_eq!(d.anchor_span, Some((8, 13)));
    assert!(d.container.is_none());
}

// ── Subroutine ───────────────────────────────────────────────────────────────

#[test]
fn test_subroutine_produces_symbol_decl() {
    // sub greet { }
    let body = Node::new(NodeKind::Block { statements: vec![] }, loc(10, 13));
    let sub_node = Node::new(
        NodeKind::Subroutine {
            name: Some("greet".to_string()),
            name_span: Some(loc(4, 9)),
            declarator: None,
            prototype: None,
            signature: None,
            attributes: vec![],
            body: Box::new(body),
        },
        loc(0, 13),
    );
    let program = Node::new(NodeKind::Program { statements: vec![sub_node] }, loc(0, 13));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 1);
    let d = &decls[0];
    assert_eq!(d.kind, SymbolKind::Subroutine);
    assert_eq!(d.name, "greet");
    assert_eq!(d.qualified_name, "greet");
    assert_eq!(d.full_span, (0, 13));
    assert_eq!(d.anchor_span, Some((4, 9)));
    assert!(d.container.is_none());
}

#[test]
fn test_anonymous_subroutine_is_skipped() {
    // my $cb = sub { };
    let body = Node::new(NodeKind::Block { statements: vec![] }, loc(9, 12));
    let anon_sub = Node::new(
        NodeKind::Subroutine {
            name: None,
            name_span: None,
            declarator: None,
            prototype: None,
            signature: None,
            attributes: vec![],
            body: Box::new(body),
        },
        loc(0, 12),
    );
    let program = Node::new(NodeKind::Program { statements: vec![anon_sub] }, loc(0, 12));

    let decls = extract_symbol_decls(&program, None);
    assert!(decls.is_empty(), "anonymous sub should produce no SymbolDecl");
}

// ── Variable declaration ─────────────────────────────────────────────────────

#[test]
fn test_scalar_variable_declaration_produces_symbol_decl() {
    // my $count = 0;
    let var = Node::new(
        NodeKind::Variable { sigil: "$".to_string(), name: "count".to_string() },
        loc(3, 9),
    );
    let decl_node = Node::new(
        NodeKind::VariableDeclaration {
            declarator: "my".to_string(),
            variable: Box::new(var),
            attributes: vec![],
            initializer: None,
        },
        loc(0, 9),
    );
    let program = Node::new(NodeKind::Program { statements: vec![decl_node] }, loc(0, 9));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 1);
    let d = &decls[0];
    assert_eq!(d.kind, SymbolKind::Variable(VarKind::Scalar));
    assert_eq!(d.name, "count");
    assert_eq!(d.qualified_name, "count");
    assert_eq!(d.full_span, (0, 9));
    // anchor_span is the variable node span
    assert_eq!(d.anchor_span, Some((3, 9)));
}

#[test]
fn test_array_variable_declaration() {
    // my @items;
    let var = Node::new(
        NodeKind::Variable { sigil: "@".to_string(), name: "items".to_string() },
        loc(3, 9),
    );
    let decl_node = Node::new(
        NodeKind::VariableDeclaration {
            declarator: "my".to_string(),
            variable: Box::new(var),
            attributes: vec![],
            initializer: None,
        },
        loc(0, 9),
    );
    let program = Node::new(NodeKind::Program { statements: vec![decl_node] }, loc(0, 9));

    let decls = extract_symbol_decls(&program, None);
    assert_eq!(decls.len(), 1);
    assert_eq!(decls[0].kind, SymbolKind::Variable(VarKind::Array));
    assert_eq!(decls[0].name, "items");
}

#[test]
fn test_hash_variable_declaration() {
    // my %opts;
    let var = Node::new(
        NodeKind::Variable { sigil: "%".to_string(), name: "opts".to_string() },
        loc(3, 8),
    );
    let decl_node = Node::new(
        NodeKind::VariableDeclaration {
            declarator: "my".to_string(),
            variable: Box::new(var),
            attributes: vec![],
            initializer: None,
        },
        loc(0, 8),
    );
    let program = Node::new(NodeKind::Program { statements: vec![decl_node] }, loc(0, 8));

    let decls = extract_symbol_decls(&program, None);
    assert_eq!(decls.len(), 1);
    assert_eq!(decls[0].kind, SymbolKind::Variable(VarKind::Hash));
    assert_eq!(decls[0].name, "opts");
}

// ── Constant (use constant) ───────────────────────────────────────────────────

#[test]
fn test_use_constant_produces_symbol_decl() {
    // use constant MAX => 100;
    let use_node = Node::new(
        NodeKind::Use {
            module: "constant".to_string(),
            args: vec!["MAX".to_string(), "100".to_string()],
            has_filter_risk: false,
        },
        loc(0, 23),
    );
    let program = Node::new(NodeKind::Program { statements: vec![use_node] }, loc(0, 23));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 1);
    let d = &decls[0];
    assert_eq!(d.kind, SymbolKind::Constant);
    assert_eq!(d.name, "MAX");
    assert_eq!(d.qualified_name, "MAX");
    // anchor_span is None for use constant (no precise name span available)
    assert!(d.anchor_span.is_none());
}

#[test]
fn test_use_constant_hash_ref_style_produces_all_symbol_decls() {
    // use constant { FOO => 1, BAR => 2, BAZ => 3 };
    let use_node = Node::new(
        NodeKind::Use {
            module: "constant".to_string(),
            args: vec![
                "{".to_string(),
                "FOO".to_string(),
                "=>".to_string(),
                "1".to_string(),
                "BAR".to_string(),
                "=>".to_string(),
                "2".to_string(),
                "BAZ".to_string(),
                "=>".to_string(),
                "3".to_string(),
                "}".to_string(),
            ],
            has_filter_risk: false,
        },
        loc(0, 39),
    );
    let program = Node::new(NodeKind::Program { statements: vec![use_node] }, loc(0, 39));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 3);
    assert_eq!(decls[0].kind, SymbolKind::Constant);
    assert_eq!(decls[0].name, "FOO");
    assert_eq!(decls[1].name, "BAR");
    assert_eq!(decls[2].name, "BAZ");
}

#[test]
fn test_use_constant_qw_style_deduplicates_names() {
    // use constant qw(ONE TWO ONE);
    let use_node = Node::new(
        NodeKind::Use {
            module: "constant".to_string(),
            args: vec!["qw(ONE TWO ONE)".to_string()],
            has_filter_risk: false,
        },
        loc(0, 28),
    );
    let program = Node::new(NodeKind::Program { statements: vec![use_node] }, loc(0, 28));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 2);
    assert_eq!(decls[0].kind, SymbolKind::Constant);
    assert_eq!(decls[0].name, "ONE");
    assert_eq!(decls[1].kind, SymbolKind::Constant);
    assert_eq!(decls[1].name, "TWO");
}

#[test]
fn test_use_constant_qw_bracket_with_space_extracts_names() {
    // use constant qw [FOO BAR];  — space between `qw` and `[` is valid Perl.
    // The parser normalises the token to "qw(FOO BAR)" before storing it in
    // args; this test ensures extract_symbol_decls handles the raw spaced form
    // too, so that any future parser that stores the original token text still
    // produces correct results at the symbol level.
    for raw_arg in ["qw(FOO BAR)", "qw [FOO BAR]", "qw{FOO BAR}", "qw<FOO BAR>"] {
        let use_node = Node::new(
            NodeKind::Use {
                module: "constant".to_string(),
                args: vec![raw_arg.to_string()],
                has_filter_risk: false,
            },
            loc(0, 26),
        );
        let program = Node::new(NodeKind::Program { statements: vec![use_node] }, loc(0, 26));
        let decls = extract_symbol_decls(&program, None);
        assert_eq!(decls.len(), 2, "expected 2 constant decls for arg {raw_arg:?}");
        assert_eq!(decls[0].kind, SymbolKind::Constant);
        assert_eq!(decls[0].name, "FOO", "first name wrong for arg {raw_arg:?}");
        assert_eq!(decls[1].name, "BAR", "second name wrong for arg {raw_arg:?}");
    }
}

#[test]
fn test_const_fast_my_scalar_produces_constant_decl() {
    let use_node = Node::new(
        NodeKind::Use { module: "Const::Fast".to_string(), args: vec![], has_filter_risk: false },
        loc(0, 16),
    );
    let variable = Node::new(
        NodeKind::Variable { sigil: "$".to_string(), name: "PI".to_string() },
        loc(26, 29),
    );
    let decl = Node::new(
        NodeKind::VariableDeclaration {
            declarator: "my".to_string(),
            variable: Box::new(variable),
            attributes: vec![],
            initializer: None,
        },
        loc(20, 29),
    );
    let expr = Node::new(
        NodeKind::FunctionCall {
            name: "const".to_string(),
            args: vec![
                decl,
                Node::new(NodeKind::Number { value: "3.14159".to_string() }, loc(33, 40)),
            ],
        },
        loc(14, 40),
    );
    let stmt = Node::new(NodeKind::ExpressionStatement { expression: Box::new(expr) }, loc(14, 40));
    let program = Node::new(NodeKind::Program { statements: vec![use_node, stmt] }, loc(0, 40));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 1);
    let decl = &decls[0];
    assert_eq!(decl.kind, SymbolKind::Constant);
    assert_eq!(decl.name, "PI");
    assert_eq!(decl.qualified_name, "PI");
    assert_eq!(decl.anchor_span, Some((26, 29)));
    assert_eq!(decl.declarator.as_deref(), Some("const"));
}

#[test]
fn test_const_fast_my_array_produces_constant_decl() {
    let use_node = Node::new(
        NodeKind::Use { module: "Const::Fast".to_string(), args: vec![], has_filter_risk: false },
        loc(0, 16),
    );
    let variable = Node::new(
        NodeKind::Variable { sigil: "@".to_string(), name: "ARRAY".to_string() },
        loc(26, 32),
    );
    let decl = Node::new(
        NodeKind::VariableDeclaration {
            declarator: "my".to_string(),
            variable: Box::new(variable),
            attributes: vec![],
            initializer: None,
        },
        loc(20, 32),
    );
    let expr = Node::new(
        NodeKind::FunctionCall {
            name: "const".to_string(),
            args: vec![decl, Node::new(NodeKind::ArrayLiteral { elements: vec![] }, loc(36, 38))],
        },
        loc(14, 38),
    );
    let stmt = Node::new(NodeKind::ExpressionStatement { expression: Box::new(expr) }, loc(14, 38));
    let program = Node::new(NodeKind::Program { statements: vec![use_node, stmt] }, loc(0, 38));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 1);
    assert_eq!(decls[0].kind, SymbolKind::Constant);
    assert_eq!(decls[0].name, "ARRAY");
    assert_eq!(decls[0].anchor_span, Some((26, 32)));
}

#[test]
fn test_readonly_my_scalar_produces_constant_decl() {
    let use_node = Node::new(
        NodeKind::Use { module: "Readonly".to_string(), args: vec![], has_filter_risk: false },
        loc(0, 13),
    );
    let variable = Node::new(
        NodeKind::Variable { sigil: "$".to_string(), name: "PI".to_string() },
        loc(23, 26),
    );
    let decl = Node::new(
        NodeKind::VariableDeclaration {
            declarator: "my".to_string(),
            variable: Box::new(variable),
            attributes: vec![],
            initializer: None,
        },
        loc(17, 26),
    );
    let expr = Node::new(
        NodeKind::FunctionCall {
            name: "Readonly".to_string(),
            args: vec![
                decl,
                Node::new(NodeKind::Number { value: "3.14159".to_string() }, loc(30, 37)),
            ],
        },
        loc(14, 37),
    );
    let stmt = Node::new(NodeKind::ExpressionStatement { expression: Box::new(expr) }, loc(14, 37));
    let program = Node::new(NodeKind::Program { statements: vec![use_node, stmt] }, loc(0, 37));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 1);
    let decl = &decls[0];
    assert_eq!(decl.kind, SymbolKind::Constant);
    assert_eq!(decl.name, "PI");
    assert_eq!(decl.qualified_name, "PI");
    assert_eq!(decl.anchor_span, Some((23, 26)));
    assert_eq!(decl.declarator.as_deref(), Some("Readonly"));
}

#[test]
fn test_readonly_hash_produces_constant_decl() {
    let use_node = Node::new(
        NodeKind::Use { module: "Readonly".to_string(), args: vec![], has_filter_risk: false },
        loc(0, 13),
    );
    let variable = Node::new(
        NodeKind::Variable { sigil: "%".to_string(), name: "HASH".to_string() },
        loc(23, 28),
    );
    let decl = Node::new(
        NodeKind::VariableDeclaration {
            declarator: "my".to_string(),
            variable: Box::new(variable),
            attributes: vec![],
            initializer: None,
        },
        loc(17, 28),
    );
    let expr = Node::new(
        NodeKind::FunctionCall {
            name: "Readonly".to_string(),
            args: vec![decl, Node::new(NodeKind::HashLiteral { pairs: vec![] }, loc(32, 34))],
        },
        loc(14, 34),
    );
    let stmt = Node::new(NodeKind::ExpressionStatement { expression: Box::new(expr) }, loc(14, 34));
    let program = Node::new(NodeKind::Program { statements: vec![use_node, stmt] }, loc(0, 34));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 1);
    assert_eq!(decls[0].kind, SymbolKind::Constant);
    assert_eq!(decls[0].name, "HASH");
    assert_eq!(decls[0].anchor_span, Some((23, 28)));
}

#[test]
fn test_readonly_our_hash_produces_constant_decl() {
    let use_node = Node::new(
        NodeKind::Use { module: "Readonly".to_string(), args: vec![], has_filter_risk: false },
        loc(0, 12),
    );
    let variable = Node::new(
        NodeKind::Variable { sigil: "%".to_string(), name: "HASH".to_string() },
        loc(24, 29),
    );
    let decl = Node::new(
        NodeKind::VariableDeclaration {
            declarator: "our".to_string(),
            variable: Box::new(variable),
            attributes: vec![],
            initializer: None,
        },
        loc(20, 29),
    );
    let expr = Node::new(
        NodeKind::FunctionCall {
            name: "Readonly".to_string(),
            args: vec![decl, Node::new(NodeKind::HashLiteral { pairs: vec![] }, loc(33, 35))],
        },
        loc(12, 35),
    );
    let stmt = Node::new(NodeKind::ExpressionStatement { expression: Box::new(expr) }, loc(12, 35));
    let program = Node::new(NodeKind::Program { statements: vec![use_node, stmt] }, loc(0, 35));

    let decls = extract_symbol_decls(&program, Some("My::Pkg"));

    assert_eq!(decls.len(), 1);
    let decl = &decls[0];
    assert_eq!(decl.kind, SymbolKind::Constant);
    assert_eq!(decl.name, "HASH");
    assert_eq!(decl.qualified_name, "My::Pkg::HASH");
    assert_eq!(decl.declarator.as_deref(), Some("Readonly"));
}

#[test]
fn test_variable_declaration_with_attributes_is_unwrapped() {
    // my $count :shared;
    let inner = Node::new(
        NodeKind::Variable { sigil: "$".to_string(), name: "count".to_string() },
        loc(3, 9),
    );
    let wrapped = Node::new(
        NodeKind::VariableWithAttributes { variable: Box::new(inner), attributes: vec![] },
        loc(3, 9),
    );
    let decl_node = Node::new(
        NodeKind::VariableDeclaration {
            declarator: "my".to_string(),
            variable: Box::new(wrapped),
            attributes: vec![],
            initializer: None,
        },
        loc(0, 9),
    );
    let program = Node::new(NodeKind::Program { statements: vec![decl_node] }, loc(0, 9));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 1);
    let decl = &decls[0];
    assert_eq!(decl.kind, SymbolKind::Variable(VarKind::Scalar));
    assert_eq!(decl.name, "count");
    assert_eq!(decl.anchor_span, Some((3, 9)));
}

// ── Class (Perl 5.38+) ────────────────────────────────────────────────────────

#[test]
fn test_class_produces_symbol_decl() {
    // class Point { }
    let body = Node::new(NodeKind::Block { statements: vec![] }, loc(12, 15));
    let class_node = Node::new(
        NodeKind::Class {
            name: "Point".to_string(),
            name_span: None,
            parents: vec![],
            body: Box::new(body),
        },
        loc(0, 15),
    );
    let program = Node::new(NodeKind::Program { statements: vec![class_node] }, loc(0, 15));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 1);
    let d = &decls[0];
    assert_eq!(d.kind, SymbolKind::Class);
    assert_eq!(d.name, "Point");
    assert_eq!(d.qualified_name, "Point");
    assert_eq!(d.full_span, (0, 15));
    // Class has no name_span field in AST, so anchor_span is None
    assert!(d.anchor_span.is_none());
}

#[test]
fn test_format_produces_symbol_decl() {
    // format REPORT =
    // .
    let format_node = Node::new(
        NodeKind::Format { name: "REPORT".to_string(), name_span: None, body: "@<<<".to_string() },
        loc(0, 18),
    );
    let program = Node::new(NodeKind::Program { statements: vec![format_node] }, loc(0, 18));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 1);
    let d = &decls[0];
    assert_eq!(d.kind, SymbolKind::Format);
    assert_eq!(d.name, "REPORT");
    assert_eq!(d.qualified_name, "REPORT");
    assert_eq!(d.full_span, (0, 18));
    assert!(d.anchor_span.is_none());
}

#[test]
fn test_labeled_statement_produces_label_decl_and_walks_inner_statement() -> Result<(), String> {
    // LOOP: sub inner { }
    let sub_body = Node::new(NodeKind::Block { statements: vec![] }, loc(15, 18));
    let sub_node = Node::new(
        NodeKind::Subroutine {
            name: Some("inner".to_string()),
            name_span: Some(loc(10, 15)),
            declarator: None,
            prototype: None,
            signature: None,
            attributes: vec![],
            body: Box::new(sub_body),
        },
        loc(6, 18),
    );
    let labeled = Node::new(
        NodeKind::LabeledStatement { label: "LOOP".to_string(), statement: Box::new(sub_node) },
        loc(0, 18),
    );
    let program = Node::new(NodeKind::Program { statements: vec![labeled] }, loc(0, 18));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 2);

    let label_decl =
        decls.iter().find(|d| d.kind == SymbolKind::Label).ok_or("expected label decl")?;
    assert_eq!(label_decl.name, "LOOP");
    assert_eq!(label_decl.qualified_name, "LOOP");
    assert!(label_decl.anchor_span.is_none());

    let sub_decl = decls
        .iter()
        .find(|d| d.kind == SymbolKind::Subroutine)
        .ok_or("expected inner subroutine decl")?;
    assert_eq!(sub_decl.name, "inner");
    Ok(())
}

#[test]
fn test_label_inside_package_is_not_package_qualified() -> Result<(), String> {
    // Perl labels are lexically scoped, not stored in the package stash.
    // `goto LOOP` never resolves as `Foo::LOOP`.
    // package Foo; LOOP: while (1) { last LOOP; }
    let body = Node::new(NodeKind::Block { statements: vec![] }, loc(30, 32));
    let while_node = Node::new(
        NodeKind::While {
            keyword: None,
            condition: Box::new(Node::new(
                NodeKind::Number { value: "1".to_string() },
                loc(25, 26),
            )),
            body: Box::new(body),
            continue_block: None,
        },
        loc(20, 32),
    );
    let labeled = Node::new(
        NodeKind::LabeledStatement { label: "LOOP".to_string(), statement: Box::new(while_node) },
        loc(14, 32),
    );
    let pkg_node = Node::new(
        NodeKind::Package { name: "Foo".to_string(), name_span: loc(8, 11), block: None },
        loc(0, 14),
    );
    let program = Node::new(NodeKind::Program { statements: vec![pkg_node, labeled] }, loc(0, 32));

    let decls = extract_symbol_decls(&program, None);

    let label_decl =
        decls.iter().find(|d| d.kind == SymbolKind::Label).ok_or("expected label decl")?;
    assert_eq!(label_decl.name, "LOOP");
    // Labels are lexically scoped — qualified_name must NOT be "Foo::LOOP"
    assert_eq!(label_decl.qualified_name, "LOOP", "label must not be package-qualified");
    assert_eq!(
        label_decl.container.as_deref(),
        Some("Foo"),
        "container should reflect enclosing package"
    );
    Ok(())
}

// ── Container tracking ────────────────────────────────────────────────────────

#[test]
fn test_subroutine_inside_package_has_container() -> Result<(), String> {
    // package Foo; sub bar { }
    let body = Node::new(NodeKind::Block { statements: vec![] }, loc(18, 21));
    let sub_node = Node::new(
        NodeKind::Subroutine {
            name: Some("bar".to_string()),
            name_span: Some(loc(14, 17)),
            declarator: None,
            prototype: None,
            signature: None,
            attributes: vec![],
            body: Box::new(body),
        },
        loc(13, 21),
    );
    let pkg_node = Node::new(
        NodeKind::Package { name: "Foo".to_string(), name_span: loc(8, 11), block: None },
        loc(0, 12),
    );
    let program = Node::new(NodeKind::Program { statements: vec![pkg_node, sub_node] }, loc(0, 21));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 2);
    // Package decl has no container
    let pkg_decl =
        decls.iter().find(|d| d.kind == SymbolKind::Package).ok_or("expected Package decl")?;
    assert!(pkg_decl.container.is_none());

    // Sub decl uses current package context
    let sub_decl = decls
        .iter()
        .find(|d| d.kind == SymbolKind::Subroutine)
        .ok_or("expected Subroutine decl")?;
    assert_eq!(sub_decl.container.as_deref(), Some("Foo"));
    assert_eq!(sub_decl.qualified_name, "Foo::bar");
    Ok(())
}

// ── Nested block walking ──────────────────────────────────────────────────────

#[test]
fn test_subroutine_inside_package_block() -> Result<(), String> {
    // package Foo { sub baz { } }
    let inner_body = Node::new(NodeKind::Block { statements: vec![] }, loc(20, 23));
    let inner_sub = Node::new(
        NodeKind::Subroutine {
            name: Some("baz".to_string()),
            name_span: Some(loc(16, 19)),
            declarator: None,
            prototype: None,
            signature: None,
            attributes: vec![],
            body: Box::new(inner_body),
        },
        loc(15, 24),
    );
    let pkg_block = Node::new(NodeKind::Block { statements: vec![inner_sub] }, loc(11, 25));
    let pkg_node = Node::new(
        NodeKind::Package {
            name: "Foo".to_string(),
            name_span: loc(8, 11),
            block: Some(Box::new(pkg_block)),
        },
        loc(0, 25),
    );
    let program = Node::new(NodeKind::Program { statements: vec![pkg_node] }, loc(0, 25));

    let decls = extract_symbol_decls(&program, None);

    // Should include both the Package decl and the Subroutine inside
    assert_eq!(decls.len(), 2);
    let sub_decl = decls
        .iter()
        .find(|d| d.kind == SymbolKind::Subroutine)
        .ok_or("expected Subroutine decl")?;
    assert_eq!(sub_decl.name, "baz");
    assert_eq!(sub_decl.container.as_deref(), Some("Foo"));
    assert_eq!(sub_decl.qualified_name, "Foo::baz");
    Ok(())
}

// ── Declarator tracking ───────────────────────────────────────────────────────

#[test]
fn test_our_variable_has_declarator() {
    // our $VERSION = '1.0';
    let var = Node::new(
        NodeKind::Variable { sigil: "$".to_string(), name: "VERSION".to_string() },
        loc(4, 12),
    );
    let decl_node = Node::new(
        NodeKind::VariableDeclaration {
            declarator: "our".to_string(),
            variable: Box::new(var),
            attributes: vec![],
            initializer: None,
        },
        loc(0, 12),
    );
    let program = Node::new(NodeKind::Program { statements: vec![decl_node] }, loc(0, 12));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 1);
    assert_eq!(decls[0].declarator.as_deref(), Some("our"));
}

#[test]
fn test_my_variable_has_declarator() {
    // my $x = 42;
    let var =
        Node::new(NodeKind::Variable { sigil: "$".to_string(), name: "x".to_string() }, loc(3, 5));
    let decl_node = Node::new(
        NodeKind::VariableDeclaration {
            declarator: "my".to_string(),
            variable: Box::new(var),
            attributes: vec![],
            initializer: None,
        },
        loc(0, 5),
    );
    let program = Node::new(NodeKind::Program { statements: vec![decl_node] }, loc(0, 5));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 1);
    assert_eq!(decls[0].declarator.as_deref(), Some("my"));
}

#[test]
fn test_state_variable_has_declarator() {
    // state $count = 0;
    let var = Node::new(
        NodeKind::Variable { sigil: "$".to_string(), name: "count".to_string() },
        loc(6, 12),
    );
    let decl_node = Node::new(
        NodeKind::VariableDeclaration {
            declarator: "state".to_string(),
            variable: Box::new(var),
            attributes: vec![],
            initializer: None,
        },
        loc(0, 12),
    );
    let program = Node::new(NodeKind::Program { statements: vec![decl_node] }, loc(0, 12));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 1);
    assert_eq!(decls[0].declarator.as_deref(), Some("state"));
}

#[test]
fn test_local_variable_has_declarator() {
    // local $x = 1;
    let var =
        Node::new(NodeKind::Variable { sigil: "$".to_string(), name: "x".to_string() }, loc(6, 8));
    let decl_node = Node::new(
        NodeKind::VariableDeclaration {
            declarator: "local".to_string(),
            variable: Box::new(var),
            attributes: vec![],
            initializer: None,
        },
        loc(0, 8),
    );
    let program = Node::new(NodeKind::Program { statements: vec![decl_node] }, loc(0, 8));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 1);
    assert_eq!(decls[0].declarator.as_deref(), Some("local"));
}

#[test]
fn test_our_vs_my_declarations_are_distinguished() -> Result<(), String> {
    // our $GLOBAL = 1; my $local = 2;
    let var_our = Node::new(
        NodeKind::Variable { sigil: "$".to_string(), name: "GLOBAL".to_string() },
        loc(4, 11),
    );
    let decl_our = Node::new(
        NodeKind::VariableDeclaration {
            declarator: "our".to_string(),
            variable: Box::new(var_our),
            attributes: vec![],
            initializer: None,
        },
        loc(0, 11),
    );

    let var_my = Node::new(
        NodeKind::Variable { sigil: "$".to_string(), name: "local".to_string() },
        loc(16, 22),
    );
    let decl_my = Node::new(
        NodeKind::VariableDeclaration {
            declarator: "my".to_string(),
            variable: Box::new(var_my),
            attributes: vec![],
            initializer: None,
        },
        loc(13, 22),
    );

    let program = Node::new(NodeKind::Program { statements: vec![decl_our, decl_my] }, loc(0, 22));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 2);

    let our_decl = decls.iter().find(|d| d.name == "GLOBAL").ok_or("expected GLOBAL decl")?;
    assert_eq!(our_decl.declarator.as_deref(), Some("our"), "GLOBAL should have 'our' declarator");

    let my_decl = decls.iter().find(|d| d.name == "local").ok_or("expected local decl")?;
    assert_eq!(my_decl.declarator.as_deref(), Some("my"), "local should have 'my' declarator");

    Ok(())
}

#[test]
fn test_our_variables_in_list_declaration_have_declarator() -> Result<(), String> {
    // our ($FOO, $BAR);
    let var_foo = Node::new(
        NodeKind::Variable { sigil: "$".to_string(), name: "FOO".to_string() },
        loc(5, 9),
    );
    let var_bar = Node::new(
        NodeKind::Variable { sigil: "$".to_string(), name: "BAR".to_string() },
        loc(11, 15),
    );
    let decl_node = Node::new(
        NodeKind::VariableListDeclaration {
            declarator: "our".to_string(),
            variables: vec![var_foo, var_bar],
            attributes: vec![],
            initializer: None,
        },
        loc(0, 16),
    );
    let program = Node::new(NodeKind::Program { statements: vec![decl_node] }, loc(0, 16));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 2);
    for d in &decls {
        assert_eq!(
            d.declarator.as_deref(),
            Some("our"),
            "expected 'our' declarator for {} but got {:?}",
            d.name,
            d.declarator
        );
    }
    Ok(())
}

#[test]
fn test_non_variable_decls_have_no_declarator() {
    // sub greet { }
    let body = Node::new(NodeKind::Block { statements: vec![] }, loc(10, 13));
    let sub_node = Node::new(
        NodeKind::Subroutine {
            name: Some("greet".to_string()),
            name_span: Some(loc(4, 9)),
            declarator: None,
            prototype: None,
            signature: None,
            attributes: vec![],
            body: Box::new(body),
        },
        loc(0, 13),
    );
    let program = Node::new(NodeKind::Program { statements: vec![sub_node] }, loc(0, 13));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(decls.len(), 1);
    assert!(
        decls[0].declarator.is_none(),
        "subroutines should have no declarator, got {:?}",
        decls[0].declarator
    );
}

// ── SymbolDecl structural properties ─────────────────────────────────────────

#[test]
fn test_symbol_decl_derives() {
    let d = SymbolDecl {
        kind: SymbolKind::Subroutine,
        name: "foo".to_string(),
        qualified_name: "Foo::foo".to_string(),
        full_span: (0, 10),
        anchor_span: Some((4, 7)),
        container: Some("Foo".to_string()),
        declarator: None,
    };
    // Must be Clone, Debug, PartialEq
    let d2 = d.clone();
    assert_eq!(d, d2);
    let _ = format!("{:?}", d);
}

// ── NestedVariableList in extract_symbol_decls ───────────────────────────────

#[test]
fn test_nested_varlist_inner_vars_are_extracted() {
    // Regression test for #1362: variables inside a NestedVariableList (e.g. the
    // ($b, $c) group in `my ($a, ($b, $c))`) must be registered as SymbolDecls.
    // Before the fix, variable_decl_from_node returned None for NestedVariableList
    // items, so $b and $c were silently dropped from the workspace symbol index.
    let var_a =
        Node::new(NodeKind::Variable { sigil: "$".to_string(), name: "a".to_string() }, loc(4, 6));
    let var_b =
        Node::new(NodeKind::Variable { sigil: "$".to_string(), name: "b".to_string() }, loc(9, 11));
    let var_c = Node::new(
        NodeKind::Variable { sigil: "$".to_string(), name: "c".to_string() },
        loc(13, 15),
    );
    let nested = Node::new(NodeKind::NestedVariableList { items: vec![var_b, var_c] }, loc(8, 16));
    let decl_node = Node::new(
        NodeKind::VariableListDeclaration {
            declarator: "my".to_string(),
            variables: vec![var_a, nested],
            attributes: vec![],
            initializer: None,
        },
        loc(0, 18),
    );
    let program = Node::new(NodeKind::Program { statements: vec![decl_node] }, loc(0, 18));

    let decls = extract_symbol_decls(&program, None);

    // All three variables must be registered: $a, $b, $c.
    assert_eq!(
        decls.len(),
        3,
        "expected 3 decls for $a, $b, $c but got {}: {:?}",
        decls.len(),
        decls.iter().map(|d| &d.name).collect::<Vec<_>>()
    );
    let names: Vec<&str> = decls.iter().map(|d| d.name.as_str()).collect();
    assert!(names.contains(&"a"), "missing $a in {:?}", names);
    assert!(names.contains(&"b"), "missing $b in {:?}", names);
    assert!(names.contains(&"c"), "missing $c in {:?}", names);
}

#[test]
fn test_deeply_nested_varlist_vars_are_extracted() {
    // Three-level nesting: my ($a, ($b, ($c, $d))) -- all four vars must be extracted.
    let var_c = Node::new(
        NodeKind::Variable { sigil: "$".to_string(), name: "c".to_string() },
        loc(14, 16),
    );
    let var_d = Node::new(
        NodeKind::Variable { sigil: "$".to_string(), name: "d".to_string() },
        loc(18, 20),
    );
    let inner_nested =
        Node::new(NodeKind::NestedVariableList { items: vec![var_c, var_d] }, loc(13, 21));
    let var_b =
        Node::new(NodeKind::Variable { sigil: "$".to_string(), name: "b".to_string() }, loc(9, 11));
    let outer_nested =
        Node::new(NodeKind::NestedVariableList { items: vec![var_b, inner_nested] }, loc(8, 22));
    let var_a =
        Node::new(NodeKind::Variable { sigil: "$".to_string(), name: "a".to_string() }, loc(4, 6));
    let decl_node = Node::new(
        NodeKind::VariableListDeclaration {
            declarator: "my".to_string(),
            variables: vec![var_a, outer_nested],
            attributes: vec![],
            initializer: None,
        },
        loc(0, 24),
    );
    let program = Node::new(NodeKind::Program { statements: vec![decl_node] }, loc(0, 24));

    let decls = extract_symbol_decls(&program, None);

    assert_eq!(
        decls.len(),
        4,
        "expected 4 decls for $a, $b, $c, $d but got {}: {:?}",
        decls.len(),
        decls.iter().map(|d| &d.name).collect::<Vec<_>>()
    );
}

// ── Bare-block package scoping (perlmod block scope) ─────────────────────────

/// A `package` declared inside a *bare* `{ ... }` block is scoped to that block
/// (perlmod: a package declaration's scope runs to the end of the enclosing
/// block). It must NOT leak its package context to siblings after the block.
///
/// ```perl
/// package Foo;
/// {
///     package Bar;
///     sub helper { 1 }
/// }
/// sub after { 1 }   # belongs to Foo, not Bar
/// ```
#[test]
fn test_bare_block_package_does_not_leak_to_siblings() {
    // package Foo;
    let pkg_foo = Node::new(
        NodeKind::Package { name: "Foo".to_string(), name_span: loc(8, 11), block: None },
        loc(0, 12),
    );

    // Inside the bare block: package Bar; sub helper { }
    let pkg_bar = Node::new(
        NodeKind::Package { name: "Bar".to_string(), name_span: loc(22, 25), block: None },
        loc(14, 26),
    );
    let helper_body = Node::new(NodeKind::Block { statements: vec![] }, loc(42, 45));
    let helper = Node::new(
        NodeKind::Subroutine {
            name: Some("helper".to_string()),
            name_span: Some(loc(31, 37)),
            declarator: None,
            prototype: None,
            signature: None,
            attributes: vec![],
            body: Box::new(helper_body),
        },
        loc(27, 45),
    );
    let bare_block = Node::new(NodeKind::Block { statements: vec![pkg_bar, helper] }, loc(13, 47));

    // sub after { } — sibling after the bare block, still under Foo
    let after_body = Node::new(NodeKind::Block { statements: vec![] }, loc(58, 61));
    let after = Node::new(
        NodeKind::Subroutine {
            name: Some("after".to_string()),
            name_span: Some(loc(52, 57)),
            declarator: None,
            prototype: None,
            signature: None,
            attributes: vec![],
            body: Box::new(after_body),
        },
        loc(48, 61),
    );

    let program =
        Node::new(NodeKind::Program { statements: vec![pkg_foo, bare_block, after] }, loc(0, 61));

    let decls = extract_symbol_decls(&program, None);

    let helper_decl = must_some(decls.iter().find(|d| d.name == "helper"));
    assert_eq!(
        helper_decl.container.as_deref(),
        Some("Bar"),
        "sub helper is inside the bare block's `package Bar` and must belong to Bar",
    );

    let after_decl = must_some(decls.iter().find(|d| d.name == "after"));
    assert_eq!(
        after_decl.container.as_deref(),
        Some("Foo"),
        "sub after follows the bare block, so `package Bar` must NOT leak — it belongs to Foo",
    );
    assert_eq!(
        after_decl.qualified_name, "Foo::after",
        "after's qualified name must reflect Foo, not the leaked Bar",
    );
}

#[test]
fn test_qualified_local_variable_takes_named_package_as_container() {
    // package A; local $B::C::x; local $::y;
    let qualified = Node::new(
        NodeKind::Variable { sigil: "$".to_string(), name: "B::C::x".to_string() },
        loc(17, 25),
    );
    let main_qualified = Node::new(
        NodeKind::Variable { sigil: "$".to_string(), name: "::y".to_string() },
        loc(33, 37),
    );
    let local = |variable: Node, end: usize| {
        Node::new(
            NodeKind::VariableDeclaration {
                declarator: "local".to_string(),
                variable: Box::new(variable),
                attributes: vec![],
                initializer: None,
            },
            loc(11, end),
        )
    };
    let program = Node::new(
        NodeKind::Program { statements: vec![local(qualified, 25), local(main_qualified, 37)] },
        loc(0, 38),
    );

    let decls = extract_symbol_decls(&program, Some("A"));

    assert_eq!(decls.len(), 2);
    assert_eq!(decls[0].name, "x");
    assert_eq!(decls[0].container.as_deref(), Some("B::C"));
    assert_eq!(decls[0].qualified_name, "B::C::x");
    assert_eq!(decls[1].name, "y");
    assert_eq!(decls[1].container.as_deref(), Some("main"));
    assert_eq!(decls[1].qualified_name, "main::y");
}
