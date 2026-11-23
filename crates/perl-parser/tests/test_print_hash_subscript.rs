// Intentional stdout diagnostics: progress/timing output for this standalone test binary.
#![allow(clippy::print_stdout)]

use perl_parser::Parser;
use perl_tdd_support::must_with;

#[test]
fn print_hash_subscript_not_indirect_call() {
    let code = "print $config{host};";
    let mut parser = Parser::new(code);
    let ast = must_with(parser.parse(), "parse failed");
    let sexp = ast.to_sexp();

    println!("Code: {}", code);
    println!("S-expr: {}", sexp);

    assert!(
        !sexp.contains("indirect_call"),
        "print $config{{host}} was misparsed as indirect_call"
    );
}

#[test]
fn print_array_subscript_not_indirect_call() {
    let code = "print $array[0];";
    let mut parser = Parser::new(code);
    let ast = must_with(parser.parse(), "parse failed");
    let sexp = ast.to_sexp();

    println!("Code: {}", code);
    println!("S-expr: {}", sexp);

    assert!(!sexp.contains("indirect_call"), "print $array[0] was misparsed as indirect_call");
}

#[test]
fn print_legitimate_indirect_call() {
    let code = r#"print $fh "text";"#;
    let mut parser = Parser::new(code);
    let ast = must_with(parser.parse(), "parse failed");
    let sexp = ast.to_sexp();

    println!("Code: {}", code);
    println!("S-expr: {}", sexp);

    // This SHOULD contain indirect_call
    assert!(sexp.contains("indirect_call"), "print $fh \"text\" should be indirect_call");
}
