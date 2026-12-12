//! Debug tokenization of &sub
//! Output is this demo's product on stdout, so the workspace print_stdout deny is opted out here.
#![allow(clippy::print_stdout)]

use perl_parser::token_stream::{TokenKind, TokenStream};

fn main() {
    let tests = vec!["&sub", "\\&sub", "&foo", "\\&foo"];

    for test in tests {
        println!("\nInput: {:?}", test);
        let mut stream = TokenStream::new(test);

        while let Ok(token) = stream.next() {
            if matches!(token.kind(), TokenKind::Eof) {
                break;
            }
            println!("  Token: {:?} = {:?}", token.kind(), token.text);
        }
    }
}
