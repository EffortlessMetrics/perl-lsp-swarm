// Run with RUST_TEST_THREADS=2 cargo test --locked -p perl-lsp-rs --features utf16-complete \
//     --test utf16_round_trip_tests -- --test-threads=2

#[cfg(test)]
#[cfg(feature = "utf16-complete")]
mod utf16_round_trip_tests {
    use anyhow::{Context, Result, ensure};
    use perl_lsp::{LspServer, util};
    use perl_position_tracking::LineStartsCache;
    use std::ops::Range;

    // Check both directions against the fixture's byte range and the standard
    // library's UTF-16 encoding. Two wrong converters could otherwise agree.
    fn check_line(
        server: &LspServer,
        text: &str,
        line: u32,
        bytes: Range<usize>,
        expected_units: usize,
    ) -> Result<()> {
        let body = text.get(bytes.clone()).context("invalid fixture byte range")?;
        ensure!(body.encode_utf16().count() == expected_units, "wrong width for line {line}");
        for end in body.char_indices().map(|(i, _)| i).chain([body.len()]) {
            let prefix = body.get(..end).context("invalid scalar boundary")?;
            let column = u32::try_from(prefix.encode_utf16().count())?;
            let byte = bytes.start + end;
            // Check the optional result too. The server's fallback to EOF
            // could hide a refused position at the actual end of the text.
            let offset = util::position_to_offset(text, line, column);
            ensure!(
                offset == Some(byte),
                "({line}, {column}) expected byte {byte}, got {offset:?}"
            );
            let actual = server.position_to_offset(text, line, column);
            ensure!(actual == byte, "({line}, {column}) expected byte {byte}, got {actual}");
            let position = server.offset_to_position(text, byte);
            ensure!(
                position == (line, column),
                "byte {byte} expected ({line}, {column}), got {position:?}"
            );
        }
        Ok(())
    }

    // These are compatibility helpers. Invalid columns have no round trip.
    // The utility refuses, the test-only server wrapper falls back to EOF,
    // and the cached converter clamps to the nearest preceding boundary.
    fn check_invalid(
        server: &LspServer,
        text: &str,
        line: u32,
        column: u32,
        clamped_byte: usize,
    ) -> Result<()> {
        ensure!(
            util::position_to_offset(text, line, column).is_none(),
            "accepted ({line}, {column})"
        );
        let fallback = server.position_to_offset(text, line, column);
        ensure!(fallback == text.len(), "({line}, {column}) expected EOF, got byte {fallback}");
        let actual = LineStartsCache::new(text).position_to_offset(text, line, column);
        ensure!(
            actual == clamped_byte,
            "({line}, {column}) expected clamp to byte {clamped_byte}, got {actual}"
        );
        Ok(())
    }

    #[test]
    fn test_crlf_round_trip() -> Result<()> {
        let server = LspServer::new();
        let text = "my $x = 1;\r\n$x++;\r\nprint $x;";

        // CR at byte 10 ends line zero. LF at 11 reports that same
        // position, and line one starts after both bytes, at 12.
        check_line(&server, text, 0, 0..10, 10)?;
        ensure!(server.offset_to_position(text, 11) == (0, 10), "first CRLF interior");
        check_line(&server, text, 1, 12..17, 5)?;
        ensure!(server.offset_to_position(text, 18) == (1, 5), "second CRLF interior");
        check_line(&server, text, 2, 19..28, 9)?;
        check_invalid(&server, text, 0, 1000, 10)
    }

    #[test]
    fn test_emoji_round_trip() -> Result<()> {
        let server = LspServer::new();
        let text = "my $x = \"🐍\";\n";

        // The opening quote occupies column 8. The snake spans columns
        // 9..11 and bytes 9..13. Column 10 splits the surrogate pair.
        ensure!(text.get(9..13) == Some("🐍"), "snake fixture moved");
        check_line(&server, text, 0, 0..15, 13)?;
        check_invalid(&server, text, 0, 10, 9)?;
        check_line(&server, text, 1, 16..16, 0)?;

        let text_just_emoji = "🐍";
        check_line(&server, text_just_emoji, 0, 0..4, 2)?;
        check_invalid(&server, text_just_emoji, 0, 1, 0)
    }

    #[test]
    fn test_pi_symbol_round_trip() -> Result<()> {
        let server = LspServer::new();
        let text = "my $π = 3.14159;\n$π++;\n";

        // On line zero, $ occupies column 3 and π spans columns 4..5
        // and bytes 4..6. On line one, π spans columns 1..2.
        ensure!(text.get(4..6) == Some("π") && text.get(19..21) == Some("π"), "π fixture moved");
        check_line(&server, text, 0, 0..17, 16)?;
        check_line(&server, text, 1, 18..24, 5)?;
        check_line(&server, text, 2, 25..25, 0)
    }

    #[test]
    fn test_mixed_unicode_round_trip() -> Result<()> {
        let server = LspServer::new();
        let text = "my $café = \"☕\";\r\nmy $Σ = 100;\r\n";

        // The columns just after café, ☕ and Σ are 8, 13 and 5 respectively.
        check_line(&server, text, 0, 0..18, 15)?;
        check_line(&server, text, 1, 20..33, 12)?;
        check_line(&server, text, 2, 35..35, 0)?;
        for column in 16..20 {
            check_invalid(&server, text, 0, column, 18)?;
        }
        for column in 13..20 {
            check_invalid(&server, text, 1, column, 33)?;
        }
        Ok(())
    }

    #[test]
    fn test_edge_positions() -> Result<()> {
        let server = LspServer::new();
        check_line(&server, "", 0, 0..0, 0)?;
        check_line(&server, "x", 0, 0..1, 1)?;
        let text = "short";
        check_line(&server, text, 0, 0..5, 5)?;
        check_invalid(&server, text, 0, 100, 5)?;
        check_invalid(&server, text, 10, 0, 5)
    }

    #[test]
    fn test_complex_emoji_sequences() -> Result<()> {
        let server = LspServer::new();
        let text = "👨‍👩‍👧‍👦 family\n";

        // Four astral scalars and three joiners use 11 units and 25 bytes.
        // The space follows at column 11 and "family" starts at column 12.
        ensure!(text.find(" family") == Some(25), "family fixture moved");
        check_line(&server, text, 0, 0..32, 18)?;
        for (column, byte) in [(1, 0), (4, 7), (7, 14), (10, 21)] {
            check_invalid(&server, text, 0, column, byte)?;
        }
        check_line(&server, text, 1, 33..33, 0)
    }
}
