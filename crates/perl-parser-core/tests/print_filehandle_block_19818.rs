//! `print`/`printf`/`say` accept any expression in a filehandle block (#19818).
//!
//! Every source here was checked with `perl -c` on Perl 5.38.2.

use perl_parser_core::{Node, NodeKind, Parser};
use perl_tdd_support::{must, must_some_with};

/// Parse `source`, requiring no diagnostics and exactly one top-level statement.
fn sole_statement(source: &str) -> Node {
    let mut parser = Parser::new(source);
    let ast = must(parser.parse());
    assert!(parser.get_errors().is_empty(), "{source}\n{:?}", parser.get_errors());
    let NodeKind::Program { mut statements } = ast.into_parts().0 else {
        unreachable!("the parser always returns a program")
    };
    assert_eq!(statements.len(), 1, "message list split from its call: {source}");
    must_some_with(statements.pop(), source)
}

/// The first `print`/`printf`/`say` call as (handle, message arguments).
fn output_call(node: &Node) -> Option<(&Node, Vec<&Node>)> {
    let is_output = |name: &str| matches!(name, "print" | "printf" | "say");
    match &node.kind {
        NodeKind::IndirectCall { method, object, args } if is_output(method) => {
            Some((object, args.iter().collect()))
        }
        NodeKind::FunctionCall { name, args } if is_output(name) => {
            args.split_first().map(|(handle, rest)| (handle, rest.iter().collect()))
        }
        _ => node.children().into_iter().find_map(output_call),
    }
}

fn assert_handle_block(source: &str, message_args: usize) {
    let statement = sole_statement(source);
    let (handle, args) = must_some_with(output_call(&statement), source);
    assert!(
        matches!(handle.kind, NodeKind::Block { .. }),
        "expected a filehandle block: {source}\n{}",
        statement.to_sexp()
    );
    assert_eq!(args.len(), message_args, "{source}\n{}", statement.to_sexp());
}

#[test]
fn handle_block_accepts_any_leading_expression() {
    for handle in [
        "@ARGV ? *STDERR : *STDOUT",
        "@ARGV > 1 && $q ? *STDERR : *STDOUT",
        "@{$q} ? *STDERR : *STDOUT",
        "%ENV ? *STDERR : *STDOUT",
        "$q ? *STDERR : *STDOUT",
        "!$q ? *STDERR : *STDOUT",
        "-t STDIN ? *STDERR : *STDOUT",
        "defined $q ? *STDERR : *STDOUT",
        r"\*STDOUT",
        r"(\*STDOUT, \*STDERR)[0]",
        "get_fh()",
        "get_fh($q, 1)",
        "get_fh",
        "&get_fh",
        "Foo->fh",
        "shift->fh",
        "shift @handles",
        "STDOUT",
        "'STDOUT'",
        "get_fh() # a, b => c\n",
        r"my $out = \*STDOUT; $out",
    ] {
        for source in [
            format!("print {{ {handle} }} \"x\";"),
            format!("say {{ {handle} }} \"x\";"),
            format!("printf {{ {handle} }} \"x\";"),
            format!("print({{ {handle} }} \"x\");"),
            format!("if ($q) {{ print {{ {handle} }} \"x\" }}"),
            format!("$q and print {{ {handle} }} \"x\";"),
        ] {
            assert_handle_block(&source, 1);
        }
    }
}

#[test]
fn handle_block_keeps_the_whole_message_list() {
    for (message, count) in [
        (r#""x", "y""#, 2),
        (r#"("x", "y")"#, 1),
        (r#"join(",", @h), "\n""#, 2),
        ("map { $_ } @h", 1),
        (r#"$q . "x""#, 1),
        ("%h", 1),
        ("-1", 1),
        ("[1]", 1),
        (r#""x" || die"#, 1),
    ] {
        assert_handle_block(&format!("print {{ @ARGV ? *STDERR : *STDOUT }} {message};"), count);
        assert_handle_block(&format!("print({{ @ARGV ? *STDERR : *STDOUT }} {message});"), count);
    }
    assert_handle_block("print { @ARGV ? *STDERR : *STDOUT } \"x\" if $q;", 1);
    assert_handle_block("print { @ARGV ? *STDERR : *STDOUT } \"x\" or die;", 1);
    assert_handle_block("print { @ARGV ? *STDERR : *STDOUT } <<\"END\";\ntext\nEND\n", 1);
}

#[test]
fn leading_key_and_separator_still_make_a_hash() {
    for source in [
        "print { a => 1 };",
        "print { \"a\" => 1 };",
        "print { \"a\", 1 };",
        "print {};",
        "print({ a => 1 });",
        "print({ \"a\", 1 });",
        "print({});",
        "$q and print { a => 1 };",
    ] {
        let statement = sole_statement(source);
        let (first, rest) = must_some_with(output_call(&statement), source);
        assert!(
            matches!(first.kind, NodeKind::HashLiteral { .. }),
            "expected a hash: {source}\n{}",
            statement.to_sexp()
        );
        assert!(rest.is_empty(), "{source}");
    }
}

#[test]
fn separator_inside_a_handle_block_keeps_the_message() {
    for source in [
        "print { $a, $b } \"x\";",
        "print { $a => 1 } \"x\";",
        "print { get_fh, 1 } \"x\";",
        "print({ get_fh, 1 } \"x\");",
    ] {
        let statement = sole_statement(source);
        let (_, args) = must_some_with(output_call(&statement), source);
        assert_eq!(args.len(), 1, "{source}\n{}", statement.to_sexp());
    }
}

#[test]
fn send_braces_stay_an_ordinary_term() {
    for source in [
        "send({ %opts }->{sock}, $msg, 0);",
        "send({ $h }->{sock}, $msg, 0);",
        "send({ get_s() }->{sock}, $msg, 0);",
        "send({ %a } || {}, $msg, 0);",
        "send({ get_s() } ? $a : $b, $msg, 0);",
        "my $sent = send({ %opts }->{sock}, $msg, 0);",
    ] {
        sole_statement(source);
    }
}
