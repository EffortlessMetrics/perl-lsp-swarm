//! While the first project scan runs, hover and go to definition answer at once
//! when the open file has the answer, and still wait when it doesn't.

#![cfg(all(feature = "workspace", feature = "expose_lsp_test_api"))]

use perl_lsp::LspServer;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::Duration;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const OPEN: &str = "file:///first_scan/lib/Shop.pm";
const OTHER: &str = "file:///first_scan/lib/Shop/Price.pm";
const SOURCE: &str = "package Shop;
use Shop::Price;
sub total { return 1 }
print total();
print Shop::Price::with_tax(1);
sub price {
    return Shop::Price->new(1);
}
sub new {
    my $self = bless {};
    $self->price;
    my $price = Shop::Price->new(1);
}
1;
";

/// A server whose first scan is running, with `SOURCE` open, and a receiver that
/// hears when a request starts to wait for the scan.
fn scanning_server() -> Result<(Arc<LspServer>, Receiver<()>), Box<dyn std::error::Error>> {
    let server = Arc::new(LspServer::new());
    server.test_set_workspace_folder_uris(&["file:///first_scan"]);
    server.test_handle_did_open(Some(json!({"textDocument": {
        "uri": OPEN, "languageId": "perl", "version": 1, "text": SOURCE
    }})))?;
    server.test_index_file_in_building_state(OPEN, SOURCE)?;
    server.test_simulate_indexing_start();
    let (waiting, heard) = std::sync::mpsc::channel();
    server.test_notify_index_ready_wait_entered(waiting);
    Ok((server, heard))
}

fn at(line: u32, character: u32) -> Option<Value> {
    Some(json!({
        "textDocument": {"uri": OPEN}, "position": {"line": line, "character": character}
    }))
}

#[test]
#[serial_test::serial]
fn definition_in_the_open_file_does_not_wait() -> TestResult {
    let (server, heard) = scanning_server()?;
    let answer = server.test_handle_definition(at(3, 7))?.ok_or("no answer")?;
    assert_eq!(answer[0]["uri"], json!(OPEN), "{answer}");
    assert_eq!(answer[0]["range"]["start"]["line"], json!(2), "{answer}");
    assert!(heard.try_recv().is_err(), "definition waited for the scan");
    Ok(())
}

#[test]
#[serial_test::serial]
fn method_on_self_in_the_open_file_does_not_wait() -> TestResult {
    let (server, heard) = scanning_server()?;
    let answer = server.test_handle_definition(at(10, 13))?.ok_or("no answer")?;
    assert_eq!(answer[0]["uri"], json!(OPEN), "{answer}");
    assert_eq!(answer[0]["range"]["start"]["line"], json!(5), "{answer}");
    assert!(heard.try_recv().is_err(), "definition waited for the scan");
    Ok(())
}

#[test]
#[serial_test::serial]
fn hover_from_the_open_file_does_not_wait() -> TestResult {
    let (server, heard) = scanning_server()?;
    let answer = server.test_handle_hover(at(3, 7))?.ok_or("no answer")?;
    assert!(answer.to_string().contains("total"), "{answer}");
    assert!(heard.try_recv().is_err(), "hover waited for the scan");
    Ok(())
}

/// Ask for a definition that only another file has, finish the scan once the
/// request waits, and expect the answer from that file.
fn waits_for_other_file(line: u32, character: u32) -> TestResult {
    let (server, heard) = scanning_server()?;
    let asked = Arc::clone(&server);
    let request = std::thread::spawn(move || asked.test_handle_definition(at(line, character)));
    heard.recv_timeout(Duration::from_secs(30)).map_err(|_| "definition did not wait")?;
    server.test_index_file_in_building_state(
        OTHER,
        "package Shop::Price;\nsub with_tax { return $_[0] * 1.2 }\nsub new { return bless {} }\n1;\n",
    )?;
    server.test_simulate_indexing_complete();
    let answer = request.join().map_err(|_| "request panicked")??.ok_or("no answer")?;
    assert_eq!(answer[0]["uri"], json!(OTHER), "{answer}");
    Ok(())
}

#[test]
#[serial_test::serial]
fn definition_of_a_call_into_another_file_waits_for_the_scan() -> TestResult {
    waits_for_other_file(4, 21)
}

#[test]
#[serial_test::serial]
fn surrounding_sub_does_not_stand_in_for_a_method_in_another_file() -> TestResult {
    waits_for_other_file(6, 24)
}

#[test]
#[serial_test::serial]
fn sub_of_the_same_name_does_not_stand_in_for_a_method_in_another_file() -> TestResult {
    waits_for_other_file(11, 30)
}
