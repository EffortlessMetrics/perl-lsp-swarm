//! Debug :: tokenization
//! Output is this demo's product on stdout, so the workspace print_stdout deny is opted out here.
#![allow(clippy::print_stdout)]

use perl_parser::{TokenKind, TokenStream};

fn main() {
    let code = "Test::Module";
    println!("Code: {}", code);
    println!("\nParser tokens:");

    let mut stream = TokenStream::new(code);
    loop {
        match stream.next() {
            Ok(token) => {
                println!("  Token: {:?} '{}' (kind={:?})", token, token.text, token.kind());
                if token.kind() == TokenKind::Eof {
                    break;
                }
            }
            Err(e) => {
                println!("  Error: {}", e);
                break;
            }
        }
    }
}
