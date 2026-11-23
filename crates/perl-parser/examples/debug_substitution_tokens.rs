//! Debug substitution tokenization
//! Output is this demo's product on stdout, so the workspace print_stdout deny is opted out here.
#![allow(clippy::print_stdout)]

use perl_lexer::{PerlLexer, TokenType};

fn main() {
    let tests = vec!["s/foo/bar/", "$str =~ s/old/new/", "tr/a-z/A-Z/", "$str =~ tr/a-z/A-Z/"];

    for test in tests {
        println!("\nCode: {}", test);
        let mut lexer = PerlLexer::new(test);
        println!("Tokens:");

        while let Some(token) = lexer.next_token() {
            println!("  {:?}", token);
            if token.token_type == TokenType::EOF {
                break;
            }
        }
    }
}
