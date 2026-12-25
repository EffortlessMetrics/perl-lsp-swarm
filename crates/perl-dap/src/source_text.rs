//! Reading Perl source files whose encoding is not declared.

use std::path::Path;

/// Read a Perl source file as text: UTF-8 when it is valid, otherwise Latin-1.
///
/// Perl runs files that are not UTF-8, so the debugger must read them too
/// (#19901). Mapping each byte to one character never fails and keeps every
/// line and column where Perl sees it. UTF-16 is refused by name: its lines
/// cannot be matched to the ones perl5db holds.
pub(crate) fn read_source_text(path: impl AsRef<Path>) -> std::io::Result<String> {
    let bytes = std::fs::read(path)?;
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "UTF-16 source files are not supported; save the file as UTF-8",
        ));
    }
    Ok(String::from_utf8(bytes)
        .unwrap_or_else(|error| error.into_bytes().into_iter().map(char::from).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_is_kept_and_other_bytes_are_latin1() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("a.pl");
        for (bytes, text) in [
            ("caf\u{e9} \u{263a}\r\n1;\n".as_bytes(), "caf\u{e9} \u{263a}\r\n1;\n"),
            (b"caf\xe9\r\n\x851;\n".as_slice(), "caf\u{e9}\r\n\u{85}1;\n"),
        ] {
            std::fs::write(&path, bytes)?;
            assert_eq!(read_source_text(&path)?, text);
        }
        for bytes in [b"\xff\xfe1\0", b"\xfe\xff\x001"] {
            std::fs::write(&path, bytes)?;
            let error = read_source_text(&path).err().map(|error| error.to_string());
            assert!(error.is_some_and(|error| error.contains("UTF-16")));
        }
        assert!(read_source_text(directory.path().join("missing.pl")).is_err());
        Ok(())
    }
}
