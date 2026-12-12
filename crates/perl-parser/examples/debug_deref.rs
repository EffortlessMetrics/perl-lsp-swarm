//! Output is this demo's product on stdout, so the workspace print_stdout deny is opted out here.
#![allow(clippy::print_stdout)]

use perl_parser::Parser;

fn main() {
    let input = "$hash->{key}->[0]->{sub}";
    println!("Input: {}", input);

    // Parse
    println!("\nParsing:");
    let mut parser = Parser::new(input);
    match parser.parse() {
        Ok(ast) => println!("Success: {:?}", ast),
        Err(e) => println!("Error: {}", e),
    }
}
