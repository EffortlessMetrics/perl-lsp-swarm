//! Independent Perl-verified expression roles at the declaration-bound seam.
use perl_semantic_analyzer::{Parser, analysis::semantic::SemanticAnalyzer};
use perl_symbol::surface::SubroutineCalls;
use std::error::Error;

fn references(source: &str, declaration: &str) -> Result<Vec<(usize, usize)>, Box<dyn Error>> {
    let ast = Parser::new(source).parse()?;
    let position = source.find(declaration).ok_or("missing declaration")?
        + declaration.rfind('f').ok_or("missing name")?;
    let analyzer = SemanticAnalyzer::analyze_with_source(&ast, source);
    Ok(analyzer
        .find_all_references(position, false)
        .into_iter()
        .map(|span| (span.start, span.end))
        .collect())
}

#[test]
fn declared_barewords_in_expression_roles_remain_calls() -> Result<(), Box<dyn Error>> {
    let prefix = "use strict; sub f () { 1 }\n";
    // Hand-selected columns in the expression-only line. The declaration and
    // the second hash-slice occurrence cannot substitute for a missing call.
    for (tail, columns) in [
        ("f->meth;", vec![0]),
        ("require(f);", vec![8]),
        ("my %h; my $x = $h{(f)};", vec![19]),
        ("my %h; my @x = @h{f,f};", vec![18, 20]),
        ("my %h; my @x = @h{f,};", vec![18]),
        ("my %h; my $x = $h{f,};", vec![18]),
    ] {
        let source = format!("{prefix}{tail}\n");
        let expected: Vec<_> = columns
            .into_iter()
            .map(|column| (prefix.len() + column, prefix.len() + column + 1))
            .collect();
        for &(start, end) in &expected {
            assert_eq!(&source[start..end], "f", "test oracle column must name f");
        }
        assert_eq!(references(&source, "sub f")?, expected, "{source}");
    }
    Ok(())
}

#[test]
fn simple_autoquoted_names_are_not_calls_even_with_a_matching_sub() -> Result<(), Box<dyn Error>> {
    for tail in
        ["require f;", "my %h; my $x = $h{f};", "my %h; my @x = @h{f};", "my %h = (f => 1);"]
    {
        let source = format!("use strict; sub f () {{ 1 }}\n{tail}\n");
        assert!(references(&source, "sub f")?.is_empty(), "{source}");
    }
    Ok(())
}

#[test]
fn static_method_and_direct_coderef_uses_keep_the_selected_subroutine() -> Result<(), Box<dyn Error>>
{
    let declaration = "package Foo; sub f {} ";
    let method = "Foo->f(); ";
    let coderef_prefix = "my $ref = \\&";
    let source =
        format!("{declaration}{method}{coderef_prefix}Foo::f; package Bar; sub f {{}} Bar->f();");
    let method_start = declaration.len() + 5;
    let coderef_start = declaration.len() + method.len() + coderef_prefix.len();
    assert_eq!(
        references(&source, "sub f")?,
        [(method_start, method_start + 1), (coderef_start, coderef_start + 6)]
    );
    Ok(())
}

#[test]
fn forward_definition_and_our_alias_references_keep_one_binding() -> Result<(), Box<dyn Error>> {
    let source = "use v5.28; { my sub f; sub f { 1 } my $a = f; } package A; our sub g { 1 } package B; my $b = g;";
    let ast = Parser::new(source).parse()?;
    let calls = SubroutineCalls::with_source(&ast, source);
    let declarations: Vec<_> =
        calls.declarations.iter().enumerate().filter(|(_, d)| d.name == "f").collect();
    assert_eq!(declarations.len(), 2);
    assert_eq!(calls.bindings[declarations[0].0], calls.bindings[declarations[1].0]);
    let f_call = source.find("= f;").ok_or("missing f use")? + 2;
    assert_eq!(calls.references(declarations[0].0, false), [(f_call, f_call + 1)]);
    let g = calls.declarations.iter().position(|d| d.name == "g").ok_or("missing g")?;
    let g_call = source.find("= g;").ok_or("missing g use")? + 2;
    assert_eq!(calls.references(g, false), [(g_call, g_call + 1)]);
    Ok(())
}

#[test]
fn qualified_slice_key_is_an_expression() -> Result<(), Box<dyn Error>> {
    let prefix = "use strict; sub Foo::f () { 'key' } my %h; my @x = @h{";
    let source = format!("{prefix}Foo::f}};");
    assert_eq!(references(&source, "sub Foo::f")?, [(prefix.len(), prefix.len() + 6)]);
    Ok(())
}

#[test]
fn imported_or_unrelated_barewords_are_not_rejected_by_an_unrelated_local_name()
-> Result<(), Box<dyn Error>> {
    for source in [
        "use POSIX qw(SIGINT); sub Other::SIGINT {} my $value = SIGINT;",
        "use POSIX qw(SIGINT); my $value = SIGINT; sub SIGINT {}",
        "use POSIX (); my $value = POSIX::SIGINT; sub POSIX::SIGINT {}",
        "sub Other::unknown {} my $value = unknown;",
    ] {
        let ast = Parser::new(source).parse()?;
        let calls = SubroutineCalls::with_source(&ast, source);
        let expression = source.find("= ").ok_or("missing initializer")? + 2;
        assert!(
            !calls.rejects_callable_at(expression),
            "unresolved imported/external expression is not a proved negative: {source}"
        );
    }
    Ok(())
}

#[test]
fn method_and_ampersand_anchors_skip_comments_and_whitespace() -> Result<(), Box<dyn Error>> {
    let prefix = "package Foo; sub f {} package main; Foo-> # f is next\n ";
    let source = format!("{prefix}f();");
    assert_eq!(references(&source, "sub f")?, [(prefix.len(), prefix.len() + 1)]);

    for call_prefix in ["& ", "my $g = \\ & ", "& # f in comment\n "] {
        let prefix = format!("sub f {{}}\n{call_prefix}");
        let source = format!("{prefix}f;");
        assert_eq!(references(&source, "sub f")?, [(prefix.len(), prefix.len() + 1)]);
    }
    Ok(())
}

#[test]
fn external_package_relation_requires_static_identity() -> Result<(), Box<dyn Error>> {
    let source = "use Parity;\nParity::calc();\nParity::calc();\nOther::calc();\n";
    let ast = Parser::new(source).parse()?;
    let calls = SubroutineCalls::with_source(&ast, source);
    assert_eq!(calls.external_package_references("Parity::calc"), Some(vec![(12, 24), (28, 40)]));
    for source in [
        "use Parity; calc();",
        "use Parity; my $value = Parity::calc;",
        "my $object; $object->calc();",
        "package Parity; sub calc {} calc();",
    ] {
        let ast = Parser::new(source).parse()?;
        let calls = SubroutineCalls::with_source(&ast, source);
        assert_eq!(
            calls.external_package_references("Parity::calc"),
            None,
            "imports, dynamic receivers, and competing definitions are not exact external identity: {source}"
        );
    }
    Ok(())
}

#[test]
fn dynamic_method_unknown_keeps_the_existing_semantic_fallback() -> Result<(), Box<dyn Error>> {
    let prefix = "sub f {}\nmy $object = bless {}, 'main';\n$object->";
    let source = format!("{prefix}f();\n");
    let ast = Parser::new(&source).parse()?;
    let calls = SubroutineCalls::with_source(&ast, &source);
    let binding = calls.binding_at(4).ok_or("missing f binding")?;
    assert!(calls.has_unknown_references(binding));
    assert!(
        calls.references(binding, false).is_empty(),
        "the lower static relation does not infer an object's type"
    );
    assert_eq!(references(&source, "sub f")?, [(prefix.len(), prefix.len() + 1)]);
    Ok(())
}

#[test]
fn mixed_known_calls_and_dynamic_fallback_keep_the_selected_binding() -> Result<(), Box<dyn Error>>
{
    let source = "use v5.28;\nsub f {}\nmy $known = f;\nmy $object = bless {}, 'main';\n$object->f();\nf($object->f());\n{ my sub f {} my $inside = f(); &f(); my $ref = \\&f(); }\npackage Other; sub f {} f();\n";
    let ast = Parser::new(source).parse()?;
    let analyzer = SemanticAnalyzer::analyze_with_source(&ast, source);
    let declaration = source.find("sub f").ok_or("missing declaration")? + 4;
    let known = source.find("= f;").ok_or("missing known call")? + 2;
    let method = source.find("->f()").ok_or("missing method")? + 2;
    let outer = source.find("f($object->f())").ok_or("missing outer call")?;
    let nested_method = outer + "f($object->".len();
    let lexical = source.find("my sub f").ok_or("missing lexical")? + 7;
    let lexical_call = source.find("= f();").ok_or("missing lexical call")? + 2;
    let lexical_amp = source.find("&f()").ok_or("missing lexical ampersand call")? + 1;
    let lexical_coderef = source.find("\\&f()").ok_or("missing lexical coderef call")? + 2;
    for query in [declaration, known] {
        for include in [false, true] {
            let mut expected = vec![
                (known, known + 1),
                (method, method + 1),
                (outer, outer + 1),
                (nested_method, nested_method + 1),
            ];
            if include {
                expected.push((declaration, declaration + 1));
            }
            expected.sort_unstable();
            let actual: Vec<_> = analyzer
                .find_all_references(query, include)
                .into_iter()
                .map(|span| (span.start, span.end))
                .collect();
            assert_eq!(
                actual, expected,
                "package binding query {query}, includeDeclaration={include}"
            );
        }
    }
    for query in [lexical, lexical_call, lexical_amp, lexical_coderef] {
        let actual: Vec<_> = analyzer
            .find_all_references(query, false)
            .into_iter()
            .map(|span| (span.start, span.end))
            .collect();
        assert_eq!(
            actual,
            [
                (lexical_call, lexical_call + 1),
                (lexical_amp, lexical_amp + 1),
                (lexical_coderef, lexical_coderef + 1)
            ],
            "lexical query {query} must not acquire package or dynamic-method references"
        );
    }
    Ok(())
}
