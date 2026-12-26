// Integration tests print diagnostic output for CI troubleshooting; this is
// not the LSP server's stdio transport, so print_stdout/print_stderr don't
// apply the way they do to production code.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use serde_json::{Value, json};
use std::time::Duration;

mod common;
use common::{
    LspServer, initialize_lsp, send_notification, send_request, send_request_with_response_timeout,
    start_lsp_server,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

// The common request helpers have already consumed the frame matching this
// ID. Reading again can yield a notification or a synthetic timeout error.
fn result_for(mut response: Value, id: u64) -> TestResult<Value> {
    if response.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || response.get("id").and_then(Value::as_u64) != Some(id)
        || response.get("method").is_some()
    {
        return Err(format!("expected JSON-RPC response to {id}: {response}").into());
    }
    if let Some(error) = response.get("error") {
        return Err(format!("request {id} failed: {error}").into());
    }
    response
        .as_object_mut()
        .and_then(|body| body.remove("result"))
        .ok_or_else(|| format!("missing result for {id}").into())
}

fn initialized_server() -> TestResult<LspServer> {
    let server = start_lsp_server();
    let init = initialize_lsp(&server);
    // The common handshake may retry with a fresh ID. It matches the response
    // to the attempt before returning it.
    let id = init.get("id").and_then(Value::as_u64).ok_or("missing initialize ID")?;
    let result = result_for(init, id)?;
    if !result.get("capabilities").is_some_and(Value::is_object) {
        return Err(format!("missing LSP capabilities: {result}").into());
    }
    Ok(server)
}

fn hover(server: &LspServer, uri: &str, line: u32, character: u32) -> TestResult {
    let request = json!({
        "jsonrpc": "2.0", "id": 100, "method": "textDocument/hover",
        "params": {"textDocument": {"uri": uri}, "position": {"line": line, "character": character}}
    });
    // A position without hover information has a successful null result.
    let _: Option<lsp_types::Hover> =
        serde_json::from_value(result_for(send_request(server, request), 100)?)?;
    Ok(())
}

fn document_symbols(
    server: &LspServer,
    uri: &str,
    id: u64,
    timeout: Option<Duration>,
) -> TestResult<Vec<String>> {
    let request = json!({
        "jsonrpc": "2.0", "id": id, "method": "textDocument/documentSymbol",
        "params": {"textDocument": {"uri": uri}}
    });
    let reply = match timeout {
        Some(limit) => send_request_with_response_timeout(server, request, limit),
        None => send_request(server, request),
    };
    let symbols = serde_json::from_value(result_for(reply, id)?)?;
    Ok(match symbols {
        lsp_types::DocumentSymbolResponse::Flat(rows) => rows.into_iter().map(|s| s.name).collect(),
        lsp_types::DocumentSymbolResponse::Nested(rows) => {
            rows.into_iter().map(|s| s.name).collect()
        }
    })
}

#[test]
fn matched_reply_requires_the_id_and_a_success_envelope() -> TestResult {
    for invalid in [
        json!({"jsonrpc":"2.0","id":1,"result":[]}),
        json!({"jsonrpc":"2.0","result":[]}),
        json!({"jsonrpc":"2.0","id":2,"method":"textDocument/publishDiagnostics","result":[]}),
        json!({"id":2,"result":[]}),
        json!({"jsonrpc":"2.0","id":2}),
        json!({"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"test harness timeout"}}),
        json!({"jsonrpc":"2.0","id":2,"result":[],"error":null}),
    ] {
        if result_for(invalid.clone(), 2).is_ok() {
            return Err(format!("accepted invalid reply: {invalid}").into());
        }
    }
    if result_for(json!({"jsonrpc":"2.0","id":2,"result":[]}), 2)? != json!([])
        || !result_for(json!({"jsonrpc":"2.0","id":100,"result":null}), 100)?.is_null()
    {
        return Err("the reply result was replaced".into());
    }
    Ok(())
}

// Helper function to compute adaptive timeout based on thread constraints (Issue #200)
fn compute_adaptive_timeout(rust_test_threads: Option<&str>) -> std::time::Duration {
    let rust_test_threads =
        rust_test_threads.and_then(|s| s.parse::<usize>().ok()).unwrap_or(usize::MAX);

    if rust_test_threads <= 2 {
        Duration::from_mins(1) // High contention
    } else if rust_test_threads <= 4 {
        Duration::from_secs(45) // Medium contention
    } else {
        Duration::from_secs(30) // Low/no contention
    }
}

// Local Unicode analysis function for testing (avoids adding test dependency)
fn analyze_unicode_complexity(text: &str) -> (usize, usize, usize) {
    let mut char_count = 0;
    let mut emoji_count = 0;
    let mut complex_char_count = 0;

    for ch in text.chars() {
        char_count += 1;

        // Count emojis and complex Unicode
        let ch_u32 = ch as u32;
        if matches!(ch_u32, 0x1F300..=0x1F9FF | 0x2600..=0x27BF) {
            emoji_count += 1;
        }

        // Count complex characters (surrogate pairs, combining marks, etc.)
        if ch_u32 > 0xFFFF || ch.len_utf8() > 2 {
            complex_char_count += 1;
        }
    }

    (char_count, emoji_count, complex_char_count)
}

/// Encoding and charset edge case tests
/// Tests handling of various character encodings and Unicode edge cases

#[test]
fn test_utf8_bom() -> TestResult {
    let server = initialized_server()?;

    // UTF-8 with BOM
    let content = String::from("\u{FEFF}#!/usr/bin/perl\nprint 'BOM test';\n");

    let uri = "file:///bom_test.pl";

    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": content
                }
            }
        }),
    );

    // Should handle BOM correctly
    document_symbols(&server, uri, 2, None)?;
    Ok(())
}

#[test]
fn test_mixed_line_endings() -> TestResult {
    let server = initialized_server()?;

    // Mix of LF, CRLF, and CR
    let content = "#!/usr/bin/perl\nprint 'line1';\r\nprint 'line2';\rprint 'line3';\n";

    let uri = "file:///mixed_endings.pl";

    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": content
                }
            }
        }),
    );

    // Line positions should be calculated correctly
    hover(&server, uri, 2, 0)
}

#[test]
fn test_unicode_normalization() -> TestResult {
    let server = initialized_server()?;

    // Different Unicode normalizations of é
    // NFC: é (single character U+00E9)
    // NFD: é (e + combining acute U+0065 U+0301)
    let content_nfc = "my $café = 'coffee';"; // NFC
    let content_nfd = "my $cafe\u{301} = 'coffee';"; // NFD

    let uri1 = "file:///nfc.pl";
    let uri2 = "file:///nfd.pl";

    // Open NFC version
    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri1,
                    "languageId": "perl",
                    "version": 1,
                    "text": content_nfc
                }
            }
        }),
    );

    // Open NFD version
    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri2,
                    "languageId": "perl",
                    "version": 1,
                    "text": content_nfd
                }
            }
        }),
    );

    document_symbols(&server, uri1, 2, None)?;
    document_symbols(&server, uri2, 3, None)?;
    Ok(())
}

#[test]
fn test_emoji_and_special_unicode() -> TestResult {
    use std::time::Instant;

    let start_time = Instant::now();
    let server = initialized_server()?;

    // Adaptive timeout based on thread constraints (Issue #200)
    let unicode_timeout =
        compute_adaptive_timeout(std::env::var("RUST_TEST_THREADS").ok().as_deref());
    let rust_test_threads = std::env::var("RUST_TEST_THREADS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(usize::MAX);

    eprintln!(
        "Using adaptive timeout: {:?} (RUST_TEST_THREADS={})",
        unicode_timeout,
        if rust_test_threads == usize::MAX {
            "unlimited".to_string()
        } else {
            rust_test_threads.to_string()
        }
    );

    // Simplified Unicode test case focused on critical symbols
    let content = r#"
# Basic emoji test
my $heart = '❤️';
my $rocket = '🚀';

# Mathematical symbols  
my $pi = 'π';
my $sum = 'Σ';

# Basic international text
my $hebrew = 'שלום';
my $arabic = 'مرحبا';

# Simple variable
my $test = 'hello';
"#;

    // Analyze Unicode complexity for instrumentation
    let (char_count, emoji_count, complex_count) = analyze_unicode_complexity(content);
    eprintln!("Unicode content analysis:");
    eprintln!("  Total characters: {}", char_count);
    eprintln!("  Emoji characters: {}", emoji_count);
    eprintln!("  Complex characters: {}", complex_count);

    let uri = "file:///unicode.pl";

    let doc_open_start = Instant::now();
    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": content
                }
            }
        }),
    );
    let doc_open_time = doc_open_start.elapsed();

    // First test a simpler request to check server responsiveness
    eprintln!("Testing server responsiveness with hover request...");
    let hover_start = Instant::now();
    hover(&server, uri, 6, 4)?;
    eprintln!("Hover request completed in {:?}", hover_start.elapsed());

    let symbol_request_start = Instant::now();
    let symbol_names = document_symbols(&server, uri, 2, Some(unicode_timeout))?;
    let total_test_time = start_time.elapsed();
    eprintln!(
        "Unicode timings: open {doc_open_time:?}, symbols {:?}, total {total_test_time:?}",
        symbol_request_start.elapsed()
    );

    // Count each declared Unicode variable once. A longer identifier containing
    // the same text must not stand in for a missing variable.
    let expected_symbols = ["$heart", "$rocket", "$pi", "$sum", "$hebrew", "$arabic"];
    let indexed = |name: &str| symbol_names.iter().any(|s| s == name);
    let count = expected_symbols.iter().filter(|name| indexed(name)).count();
    if count < 5 || !indexed("$heart") || !indexed("$rocket") {
        return Err(format!(
            "expected heart, rocket and at least five Unicode symbols, got {symbol_names:?}"
        )
        .into());
    }
    if total_test_time >= unicode_timeout {
        return Err(
            format!("Unicode test took {total_test_time:?}, limit {unicode_timeout:?}").into()
        );
    }
    Ok(())
}

#[test]
fn test_surrogate_pairs() -> TestResult {
    let server = initialized_server()?;

    // Emojis that use surrogate pairs in UTF-16
    let content = r#"
my $emoji1 = '😀'; # U+1F600
my $emoji2 = '🏴󠁧󠁢󠁥󠁮󠁧󠁿'; # England flag with tags
my $emoji3 = '👨‍👩‍👧‍👦'; # Family with ZWJ sequences
"#;

    let uri = "file:///surrogates.pl";

    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": content
                }
            }
        }),
    );

    // Position calculation with surrogate pairs
    // After emoji
    hover(&server, uri, 1, 14)
}

#[test]
fn test_invalid_utf8_sequences() -> TestResult {
    let server = initialized_server()?;

    // Valid UTF-8 with comments about invalid sequences
    let content = r#"
# Invalid UTF-8 sequences (as comments):
# \xFF\xFE - not valid UTF-8
# \xC0\x80 - overlong encoding
# \xED\xA0\x80 - surrogate half

use utf8;
my $text = "valid utf-8 only";
"#;

    let uri = "file:///invalid_utf8.pl";

    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": content
                }
            }
        }),
    );

    // Should handle gracefully
    document_symbols(&server, uri, 2, None)?;
    Ok(())
}

#[test]
fn test_encoding_pragma() -> TestResult {
    let server = initialized_server()?;

    // Perl encoding pragmas
    let content = r#"
use utf8;
use encoding 'utf8';
use encoding 'latin1';

my $unicode = '日本語';
my $latin = 'café';
"#;

    let uri = "file:///encoding_pragma.pl";

    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": content
                }
            }
        }),
    );

    // Should recognize encoding pragmas
    document_symbols(&server, uri, 2, None)?;
    Ok(())
}

#[test]
fn test_grapheme_clusters() -> TestResult {
    let server = initialized_server()?;

    // Complex grapheme clusters
    let content = r#"
# Complex grapheme clusters
my $flag = '🏳️‍🌈'; # Rainbow flag
my $family = '👨‍👩‍👧‍👦'; # Family
my $technologist = '👩‍💻'; # Woman technologist
my $kiss = '👨‍❤️‍💋‍👨'; # Kiss

# Combining diacritics
my $combined = 'e̊⃝'; # Multiple combining marks
"#;

    let uri = "file:///graphemes.pl";

    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": content
                }
            }
        }),
    );

    // Character positions with grapheme clusters
    hover(&server, uri, 2, 10)
}

#[test]
fn test_zero_width_characters() -> TestResult {
    let server = initialized_server()?;

    // Zero-width characters that can cause issues
    let content = format!(
        "my $text = 'a{}b{}c{}d';",
        '\u{200B}', // Zero-width space
        '\u{200C}', // Zero-width non-joiner
        '\u{200D}'  // Zero-width joiner
    );

    let uri = "file:///zero_width.pl";

    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": content
                }
            }
        }),
    );

    // Should handle zero-width characters
    document_symbols(&server, uri, 2, None)?;
    Ok(())
}

#[test]
fn test_bidi_text() -> TestResult {
    let server = initialized_server()?;

    // Bidirectional text
    let content = r#"
# Mixed LTR and RTL text
my $mixed = 'Hello שלום World עולם';
my $arabic = 'Hello مرحبا بالعالم World';

# RTL override characters (escaped for safety)
my $override = '\u{200F}RTL override\u{200F}';
my $embed = '\u{202A}LTR embed\u{202A}';
"#;

    let uri = "file:///bidi.pl";

    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": content
                }
            }
        }),
    );

    // Should handle bidi text
    hover(&server, uri, 2, 15)
}

#[test]
fn test_confusable_characters() -> TestResult {
    let server = initialized_server()?;

    // Visually similar but different characters
    let content = r#"
# Latin vs Cyrillic (look similar but different)
my $latin = 'scope';    # Latin letters
my $cyrillic = 'ѕсоре'; # Cyrillic letters that look like Latin

# Greek letters that look like Latin
my $greek = 'Αlpha';    # A is Greek Alpha
my $pi_var = 'π';       # Greek pi

# Confusable punctuation
my $regular_quote = "'test'";
my $smart_quotes = "'test'"; # Smart quotes
my $backticks = '`test`';
"#;

    let uri = "file:///confusable.pl";

    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": content
                }
            }
        }),
    );

    // Should distinguish confusable characters
    document_symbols(&server, uri, 2, None)?;
    Ok(())
}

#[test]
fn test_private_use_area() -> TestResult {
    let server = initialized_server()?;

    // Private Use Area characters
    let content = r#"
# Private Use Area (U+E000 to U+F8FF)
my $pua1 = '';  # U+E000
my $pua2 = '';  # U+F8FF

# Supplementary Private Use Area
my $spua = '󰀀';  # U+F0000
"#;

    let uri = "file:///pua.pl";

    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": content
                }
            }
        }),
    );

    // Should handle PUA characters
    document_symbols(&server, uri, 2, None)?;
    Ok(())
}

#[test]
fn test_long_unicode_identifiers() -> TestResult {
    let server = initialized_server()?;

    // Very long Unicode identifiers
    let content = r#"
# Long Unicode variable names
my $很长的中文变量名称用于测试解析器的处理能力 = 1;
my $محتوى_طويل_جدا_باللغة_العربية_لاختبار_المعالج = 2;
my $очень_длинное_имя_переменной_на_русском_языке = 3;
my $πολύ_μεγάλο_όνομα_μεταβλητής_στα_ελληνικά = 4;

# Mixed scripts in identifiers
my $mixed_中文_english_العربية_русский = 5;
"#;

    let uri = "file:///long_unicode.pl";

    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": content
                }
            }
        }),
    );

    // Should handle long Unicode identifiers
    document_symbols(&server, uri, 2, None)?;
    Ok(())
}

#[test]
fn test_unicode_in_regex() -> TestResult {
    let server = initialized_server()?;

    // Unicode in regular expressions
    let content = r#"
# Unicode regex patterns
if ($text =~ /[一-龯]/) { } # Chinese characters
if ($text =~ /\p{Script=Arabic}/) { } # Arabic script
if ($text =~ /\p{Emoji}/) { } # Emoji property
if ($text =~ /\X/) { } # Extended grapheme cluster

# Unicode boundaries
if ($text =~ /\b\w+\b/u) { } # Unicode word boundaries
if ($text =~ /^.$/) { } # Single grapheme

# Unicode case folding
if ($text =~ /café/i) { } # Case insensitive with accents
"#;

    let uri = "file:///unicode_regex.pl";

    send_notification(
        &server,
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "perl",
                    "version": 1,
                    "text": content
                }
            }
        }),
    );

    // Should handle Unicode in regex
    document_symbols(&server, uri, 2, None)?;
    Ok(())
}

#[test]
fn test_adaptive_timeout_calculation() -> TestResult {
    // Test the adaptive timeout logic (Issue #200 regression test)
    // This is a unit test that doesn't require LSP server startup

    // Simulate different thread constraints
    let test_cases = vec![
        (Some("1"), Duration::from_mins(1)),  // High contention
        (Some("2"), Duration::from_mins(1)),  // High contention
        (Some("3"), Duration::from_secs(45)), // Medium contention
        (Some("4"), Duration::from_secs(45)), // Medium contention
        (Some("5"), Duration::from_secs(30)), // Low contention
        (Some("8"), Duration::from_secs(30)), // Low contention
        (None, Duration::from_secs(30)),      // Unlimited (default)
    ];

    for (threads_env, expected_timeout) in test_cases {
        let actual_timeout = compute_adaptive_timeout(threads_env);

        if actual_timeout != expected_timeout {
            return Err(format!(
                "RUST_TEST_THREADS={threads_env:?}: expected {expected_timeout:?}, got {actual_timeout:?}"
            )
            .into());
        }

        eprintln!(
            "✓ Adaptive timeout test passed for RUST_TEST_THREADS={:?}: {:?}",
            threads_env, actual_timeout
        );
    }

    Ok(())
}
