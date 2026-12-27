//! URI classification and key normalization helpers.
//!
//! This module centralizes URI helpers that are frequently reused by LSP-facing
//! crates while keeping filesystem URI conversion concerns in `perl-uri`.

use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use url::Url;

// The legacy Windows and UNC normalizers below encode path components
// themselves instead of going through `url`, so this set must be a superset of
// `url`'s own path percent-encode set (`url::parser::PATH`): every byte `url`
// encodes in a path, this crate has to encode as well. If the two disagree, a
// legacy spelling and its canonical `file:///` spelling produce different keys
// — and that is not cosmetic: the push-diagnostics sink normalizes the
// already-normalized key a second time, so a disagreement makes the sink miss
// the open document and drop diagnostics.
//
// `url` 2.5.9 added `^` to its path set (upstream servo/rust-url PR 1140).
// `^` therefore has to be added here in the *same* change as the dependency
// bump: on 2.5.8 the canonical branch leaves `^` literal, so encoding it here
// alone would break legacy/canonical agreement in the opposite direction.
//
// `%` is the one deliberate addition beyond `url`'s set: a literal `%` in a
// filename is encoded here even though `url` leaves it alone, because a client
// that encodes that filename sends it as `%25` and `url` preserves the
// triplet.
//
// This set is a hand-maintained mirror of a private constant in `url`, so it
// can drift. `legacy_and_canonical_spellings_agree_on_every_ascii_byte` walks
// the whole ASCII byte domain and fails if `url` ever encodes a byte that this
// crate does not.
const URI_PATH_KEY_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'}');

/// Normalize a URI to a consistent key for lookups.
///
/// This function handles platform-specific differences to ensure consistent
/// lookups across different systems, particularly for Windows drive letters.
///
/// In addition to standard canonical `file:///C:/...` URIs, this also handles
/// legacy forms emitted by Notepad++ and similar editors:
/// - `file://C:\path\file.pl` (two slashes, backslashes)
/// - `C:\path\file.pl` (bare Windows path, no scheme)
///
/// Both forms are converted to `file:///c:/path/file.pl`.
#[must_use]
pub fn uri_key(uri: &str) -> String {
    let trimmed = uri.trim();

    // Try to normalize legacy Windows path forms before URL parsing, since
    // `file://C:\...` and `C:\...` are not valid URLs and fall through to the
    // else branch as-is without this pre-pass.
    if let Some(normalized) = normalize_legacy_windows_uri(trimmed) {
        return normalized;
    }

    if let Ok(parsed) = Url::parse(trimmed) {
        let mut value = parsed.as_str().to_string();

        // Canonicalize localhost file authorities (file://localhost/...) to
        // the standard local form (file:///...) so equivalent URIs map to the
        // same key.
        if parsed.scheme() == "file" && is_local_file_authority(parsed.host_str()) {
            value = local_file_uri_without_authority(&parsed);
        }

        // One file can arrive spelled several ways: VS Code sends
        // `file:///d%3A/pro%2Bj/x.pm`, while a URI built from the disk path
        // reads `file:///D:/pro+j/x.pm`. Decode escapes that do not change
        // which file is meant, so both spellings share one key (#20028).
        if parsed.scheme() == "file" {
            value = with_canonical_path_escapes(&value);
        }

        if let Some(rest) = value.strip_prefix("file:///")
            && rest.len() > 1
            && (rest.as_bytes()[1] == b':' || rest.as_bytes()[1] == b'|')
            && rest.as_bytes()[0].is_ascii_alphabetic()
        {
            let separator = if rest.as_bytes()[1] == b'|' { ":" } else { &rest[1..2] };
            return format!(
                "file:///{}{}{}",
                rest[0..1].to_ascii_lowercase(),
                separator,
                &rest[2..]
            );
        }
        value
    } else {
        trimmed.to_string()
    }
}

/// Normalize legacy Windows URI forms to canonical `file:///c:/...` keys.
///
/// Handles:
/// - `file://C:\path\file.pl` → `file:///c:/path/file.pl`  (two-slash form)
/// - `C:\path\file.pl`        → `file:///c:/path/file.pl`  (bare path form)
///
/// Returns `None` for any URI that is not one of these legacy forms.
pub(crate) fn normalize_legacy_windows_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Strip the optional `file://` prefix (two slashes — not three).
    // A three-slash `file:///` form is already canonical and must not match here.
    let path = if let Some(rest) = strip_ascii_prefix(trimmed, "file://") {
        // Make sure we are not accidentally handling `file:///...` (three slashes).
        // After stripping `file://`, a canonical URI starts with `/` followed by
        // another `/` (the empty authority makes a third slash), so we skip it.
        if rest.starts_with('/') {
            return None;
        }
        rest
    } else {
        trimmed
    };

    // Accept malformed localhost authorities commonly emitted by some clients,
    // e.g. `file://localhost/C:\dir\file.pl`, `FILE://LOCALHOST/C:/dir/file.pl`,
    // and the backslash-delimited `file://localhost\C:\dir\file.pl` variant.
    let path = strip_localhost_authority(path).unwrap_or(path);

    normalize_windows_path_to_key(path).or_else(|| normalize_unc_path_to_key(path))
}

/// Rewrite the path escapes of a `file:` URI string into one canonical form.
///
/// A `%XX` escape is decoded when the byte is printable ASCII that `url`
/// itself leaves literal in a path, so decoding cannot change which file the
/// URI names. Escapes that do change it stay encoded: `/` and `\\` (path
/// separators), `%`, `#` and `?` (they would start an escape, a fragment or a
/// query), the other bytes of `URI_PATH_KEY_ENCODE_SET`, spaces, controls and
/// non-ASCII bytes. `percent_encoding` does not expose set membership, so the
/// list is spelled out; `canonical_escapes_keep_every_byte_the_key_set_encodes`
/// checks it against the set.
/// Kept escapes are written with upper-case hex, so `%2f` and `%2F` agree.
/// The query and fragment are left as they are.
fn with_canonical_path_escapes(uri: &str) -> String {
    let path_end = uri.find(['?', '#']).unwrap_or(uri.len());
    let (path, tail) = uri.split_at(path_end);
    if !path.contains('%') {
        return uri.to_string();
    }

    let bytes = path.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(uri.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'%'
            && let (Some(high), Some(low)) = (
                bytes.get(index + 1).and_then(|b| (*b as char).to_digit(16)),
                bytes.get(index + 2).and_then(|b| (*b as char).to_digit(16)),
            )
        {
            let decoded = (high * 16 + low) as u8;
            if escape_is_meaningful(decoded) {
                out.extend_from_slice(format!("%{decoded:02X}").as_bytes());
            } else {
                out.push(decoded);
            }
            index += 3;
            continue;
        }
        out.push(byte);
        index += 1;
    }
    // Only ASCII bytes were decoded, so the bytes stay valid UTF-8.
    let mut canonical = String::from_utf8(out).unwrap_or_else(|_| path.to_string());
    canonical.push_str(tail);
    canonical
}

/// Whether decoding `%XX` for this byte could change the file a path names.
fn escape_is_meaningful(byte: u8) -> bool {
    !byte.is_ascii_graphic()
        || matches!(byte, b'/' | b'\\')
        || matches!(byte, b'"' | b'#' | b'%' | b'<' | b'>' | b'?' | b'^' | b'`' | b'{' | b'}')
}

pub(crate) fn is_local_file_authority(host: Option<&str>) -> bool {
    matches!(host, Some("localhost") | Some("127.0.0.1") | Some("::1") | Some("[::1]"))
}

fn local_file_uri_without_authority(parsed: &Url) -> String {
    let mut value = format!("file://{}", parsed.path());
    if let Some(query) = parsed.query() {
        value.push('?');
        value.push_str(query);
    }
    if let Some(fragment) = parsed.fragment() {
        value.push('#');
        value.push_str(fragment);
    }
    value
}

fn strip_ascii_prefix<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let candidate = value.get(..prefix.len())?;
    if candidate.eq_ignore_ascii_case(prefix) { value.get(prefix.len()..) } else { None }
}

fn strip_localhost_authority(path: &str) -> Option<&str> {
    let rest = strip_ascii_prefix(path, "localhost")?;
    rest.strip_prefix('/').or_else(|| rest.strip_prefix('\\'))
}

/// Convert a UNC path into canonical `file://server/share/...` key.
///
/// Handles both bare UNC paths (e.g. `\\server\share\file.pl`) and
/// legacy two-slash URI payloads (e.g. `file://\\server\share\file.pl`).
fn normalize_unc_path_to_key(path: &str) -> Option<String> {
    let without_prefix = path.strip_prefix(r"\\").or_else(|| path.strip_prefix("//"))?;
    let replaced = without_prefix.replace('\\', "/");
    let mut parts = replaced.split('/').filter(|segment| !segment.is_empty());

    let server = parts.next()?;
    let share = parts.next()?;
    let share = encode_uri_path_key_component(share);
    let rest = parts.map(encode_uri_path_key_component).collect::<Vec<_>>().join("/");

    if rest.is_empty() {
        Some(format!("file://{server}/{share}"))
    } else {
        Some(format!("file://{server}/{share}/{rest}"))
    }
}

/// Convert a Windows-style path string (with or without a drive letter) into a
/// canonical `file:///c:/...` key.  Returns `None` if `path` does not look like
/// a Windows path (i.e. does not start with `<letter>:`).
fn normalize_windows_path_to_key(path: &str) -> Option<String> {
    // Strip any leading slashes (e.g. from a `file://` prefix that had an extra `/`).
    let path = path.trim_start_matches('/');

    // Must be at least `X:\` or `X:/` to be a Windows path.
    if path.len() < 3 {
        return None;
    }

    let bytes = path.as_bytes();
    if !bytes[0].is_ascii_alphabetic() || (bytes[1] != b':' && bytes[1] != b'|') {
        return None;
    }

    // Replace backslashes with forward slashes.
    let mut normalized = path.replace('\\', "/");

    // Convert legacy drive separators (`C|`) to `C:`.
    if normalized.as_bytes().get(1) == Some(&b'|') {
        normalized.replace_range(1..2, ":");
    }

    // Ensure there is a separator after the drive colon: `C:foo` → `C:/foo`.
    if normalized.as_bytes().get(2) != Some(&b'/') {
        normalized.insert(2, '/');
    }

    // Lowercase the drive letter.
    let drive = normalized[0..1].to_ascii_lowercase();
    let path =
        normalized[3..].split('/').map(encode_uri_path_key_component).collect::<Vec<_>>().join("/");

    if path.is_empty() {
        Some(format!("file:///{drive}:/"))
    } else {
        Some(format!("file:///{drive}:/{path}"))
    }
}

fn encode_uri_path_key_component(component: &str) -> String {
    utf8_percent_encode(component, URI_PATH_KEY_ENCODE_SET).to_string()
}

/// Check if a URI uses the `file://` scheme.
#[must_use]
pub fn is_file_uri(uri: &str) -> bool {
    uri.get(..7).is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
}

/// Check if a URI uses a special scheme (not `file://`).
#[must_use]
pub fn is_special_scheme(uri: &str) -> bool {
    if let Ok(url) = Url::parse(uri) {
        url.scheme() != "file"
    } else {
        uri.get(..9).is_some_and(|p| p.eq_ignore_ascii_case("untitled:"))
            || uri.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("git:"))
            || uri.get(..16).is_some_and(|p| p.eq_ignore_ascii_case("vscode-notebook:"))
            || uri.get(..21).is_some_and(|p| p.eq_ignore_ascii_case("vscode-notebook-cell:"))
            || uri.get(..11).is_some_and(|p| p.eq_ignore_ascii_case("vscode-vfs:"))
    }
}

/// Extract the file extension from a URI-like string.
#[must_use]
pub fn uri_extension(uri: &str) -> Option<&str> {
    let path_without_query_or_fragment =
        uri.split_once(['?', '#']).map_or(uri, |(path_prefix, _)| path_prefix);
    let path_part = path_without_query_or_fragment.rsplit(['/', '\\']).next()?;
    let dot_pos = path_part.rfind('.')?;
    // A leading dot means a dotfile (e.g. `.bashrc`, `.gitignore`) — treat as
    // extensionless rather than returning the entire filename after the dot.
    if dot_pos == 0 {
        return None;
    }
    let ext = &path_part[dot_pos + 1..];
    if ext.is_empty() { None } else { Some(ext) }
}

#[cfg(test)]
mod tests {
    use super::{is_file_uri, is_special_scheme, uri_extension, uri_key};

    #[test]
    fn normalizes_uri_keys() {
        assert_eq!(uri_key("file:///tmp/test.pl"), "file:///tmp/test.pl");
        assert_eq!(uri_key("file:///C:/Users/test.pl"), "file:///c:/Users/test.pl");
    }

    #[test]
    fn normalizes_localhost_file_authority() {
        assert_eq!(uri_key("file://localhost/tmp/test.pl"), uri_key("file:///tmp/test.pl"));
        assert_eq!(
            uri_key("file://localhost/C:/Users/test.pl"),
            uri_key("file:///c:/Users/test.pl")
        );
    }

    #[test]
    fn normalizes_loopback_file_authority() {
        assert_eq!(uri_key("file://127.0.0.1/tmp/test.pl"), uri_key("file:///tmp/test.pl"));
        assert_eq!(uri_key("file://[::1]/tmp/test.pl"), uri_key("file:///tmp/test.pl"));
    }

    #[test]
    fn preserves_non_local_file_authority() {
        assert_eq!(uri_key("file://server/share/test.pl"), "file://server/share/test.pl");
    }

    #[test]
    fn preserves_invalid_uri_values() {
        assert_eq!(uri_key("not-a-uri"), "not-a-uri");
    }

    #[test]
    fn normalizes_surrounding_whitespace_before_keying() {
        assert_eq!(uri_key("  file:///tmp/test.pl\n"), "file:///tmp/test.pl");
        assert_eq!(
            uri_key(" \tfile:///C:/Users/dev/trimmed.pl\n"),
            "file:///c:/Users/dev/trimmed.pl"
        );
        assert_eq!(uri_key("\tfile:///C:/Users/dev/test.pl  "), "file:///c:/Users/dev/test.pl");
        assert_eq!(uri_key("  not-a-uri  "), "not-a-uri");
    }

    #[test]
    fn normalizes_legacy_notepadpp_file_uri_two_slashes() {
        // Notepad++ LSP client emits `file://C:\...` (two slashes, backslashes).
        assert_eq!(uri_key(r"file://C:\Users\dev\example.pl"), "file:///c:/Users/dev/example.pl");
        assert_eq!(
            uri_key(r"file://D:\projects\MyApp\script.pl"),
            "file:///d:/projects/MyApp/script.pl"
        );
    }

    #[test]
    fn normalizes_bare_windows_path() {
        // Some editors send a bare `C:\...` path with no scheme at all.
        assert_eq!(uri_key(r"C:\Users\dev\plain_path.pl"), "file:///c:/Users/dev/plain_path.pl");
        assert_eq!(uri_key(r"c:\users\dev\lowercase.pl"), "file:///c:/users/dev/lowercase.pl");
    }

    #[test]
    fn normalizes_windows_drive_paths_without_directory_separator() {
        assert_eq!(uri_key(r"C:relative\script.pl"), "file:///c:/relative/script.pl");
        assert_eq!(uri_key("file://D:relative/script.pl"), "file:///d:/relative/script.pl");
    }

    #[test]
    fn normalizes_legacy_file_uri_two_slashes_forward_slash() {
        // Some clients emit `file://C:/...` (two slashes, forward slashes) instead of
        // the canonical three-slash form.  The pre-pass handles both backslash and
        // forward-slash variants of the two-slash form.
        assert_eq!(uri_key("file://C:/Users/dev/example.pl"), "file:///c:/Users/dev/example.pl");
        assert_eq!(
            uri_key("file://D:/projects/MyApp/script.pl"),
            "file:///d:/projects/MyApp/script.pl"
        );
    }

    #[test]
    fn normalizes_legacy_windows_drive_pipe_separator() {
        assert_eq!(uri_key("file:///C|/Users/dev/example.pl"), "file:///c:/Users/dev/example.pl");
        assert_eq!(
            uri_key(r"file://D|\projects\MyApp\script.pl"),
            "file:///d:/projects/MyApp/script.pl"
        );
    }

    #[test]
    fn normalizes_legacy_localhost_windows_uri_variants() {
        assert_eq!(
            uri_key(r"file://localhost/C:\Users\dev\example.pl"),
            "file:///c:/Users/dev/example.pl"
        );
        assert_eq!(
            uri_key("file://localhost/C:/Users/dev/example.pl"),
            "file:///c:/Users/dev/example.pl"
        );
        assert_eq!(
            uri_key(r"file://LOCALHOST/D:\projects\myapp\script.pl"),
            "file:///d:/projects/myapp/script.pl"
        );
    }

    #[test]
    fn normalizes_case_insensitive_legacy_file_scheme() {
        assert_eq!(uri_key(r"FILE://C:\Users\dev\example.pl"), "file:///c:/Users/dev/example.pl");
        assert_eq!(
            uri_key("File://D:/projects/MyApp/script.pl"),
            "file:///d:/projects/MyApp/script.pl"
        );
    }

    #[test]
    fn normalizes_backslash_delimited_localhost_authority() {
        assert_eq!(
            uri_key(r"file://localhost\C:\Users\dev\example.pl"),
            "file:///c:/Users/dev/example.pl"
        );
        assert_eq!(
            uri_key(r"FILE://LocalHost\D:\projects\myapp\script.pl"),
            "file:///d:/projects/myapp/script.pl"
        );
    }

    #[test]
    fn canonical_file_uri_three_slashes_unchanged_by_legacy_pass() {
        // Canonical `file:///c:/...` must NOT be double-processed by the legacy pass.
        assert_eq!(uri_key("file:///c:/Users/dev/example.pl"), "file:///c:/Users/dev/example.pl");
        assert_eq!(uri_key("file:///C:/Users/dev/example.pl"), "file:///c:/Users/dev/example.pl");
    }

    #[test]
    fn normalizes_legacy_unc_windows_path() {
        assert_eq!(uri_key(r"\\server\share\folder\file.pl"), "file://server/share/folder/file.pl");
        assert_eq!(
            uri_key(r"file://\\server\share\folder\file.pl"),
            "file://server/share/folder/file.pl"
        );
    }

    #[test]
    fn percent_encodes_legacy_windows_drive_key_segments() {
        assert_eq!(
            uri_key(r"C:\Users\dev\path with spaces\name#frag?.pl"),
            "file:///c:/Users/dev/path%20with%20spaces/name%23frag%3F.pl"
        );
        assert_eq!(
            uri_key("file://D:/projects/ümlaut/module%.pm"),
            "file:///d:/projects/%C3%BCmlaut/module%25.pm"
        );
    }

    #[test]
    fn percent_encodes_legacy_unc_key_segments() {
        assert_eq!(
            uri_key(r"\\server\shared docs\folder#1\file?.pl"),
            "file://server/shared%20docs/folder%231/file%3F.pl"
        );
    }

    /// `url` 2.5.9 added `^` to its own path percent-encode set (upstream
    /// servo/rust-url PR 1140). The legacy Windows and UNC normalizers encode
    /// with this crate's own set, so both branches must agree on `^`: when they
    /// disagree, a legacy spelling and its canonical `file:///` spelling map to
    /// different keys, and the push-diagnostics sink — which normalizes the
    /// already-normalized key a second time — misses the open document.
    #[test]
    fn caret_in_path_agrees_between_legacy_and_canonical_spellings() {
        assert_eq!(uri_key(r"file://C:\dir\foo^bar.pl"), uri_key("file:///C:/dir/foo^bar.pl"));
        assert_eq!(
            uri_key(r"\\server\share\foo^bar.pl"),
            uri_key("file://server/share/foo^bar.pl")
        );
    }

    /// The legacy Windows and UNC normalizers encode path components with this
    /// crate's own set, while the canonical branch relies on `url`'s own path
    /// percent-encode set. The two must agree on every byte: when they
    /// disagree, a legacy spelling and its canonical `file:///` spelling map to
    /// different keys, and the push-diagnostics sink — which normalizes the
    /// already-normalized key a second time — misses the open document.
    ///
    /// `url = "2.5.9"` is a caret requirement, so it admits any later `url`
    /// 2.x, and `.github/dependabot.yml` proposes cargo bumps weekly. The
    /// 2.5.9 bump itself widened `url`'s path set by one byte, so a future
    /// widening has to be detected rather than merely avoided. This test walks
    /// the whole ASCII byte domain so that a byte `url` starts encoding but
    /// this crate does not fails the build instead of silently splitting the
    /// key space.
    ///
    /// Bytes excluded, with the reason each cannot reach the comparison:
    /// - `\t`, `\n`, `\r`: `url` strips these from the input before parsing.
    /// - `#`, `?`: delimit the fragment and the query, so they never reach a
    ///   parsed path.
    /// - `/`, `\`: structural separators in both branches, not encoded bytes.
    /// - `%`: the one deliberate asymmetry — this crate encodes a literal `%`
    ///   in a filesystem path while `url` preserves existing percent triplets.
    ///   `percent_encodes_legacy_windows_drive_key_segments` covers that case.
    #[test]
    fn legacy_and_canonical_spellings_agree_on_every_ascii_byte() {
        for byte in 0u8..=0x7f {
            let ch = byte as char;
            if matches!(ch, '\t' | '\n' | '\r' | '#' | '%' | '?' | '/' | '\\') {
                continue;
            }

            let legacy = format!(r"file://C:\dir\foo{ch}bar.pl");
            let canonical = format!("file:///C:/dir/foo{ch}bar.pl");
            assert_eq!(
                uri_key(&legacy),
                uri_key(&canonical),
                "legacy and canonical spellings disagree on byte {byte:#04x}"
            );

            let legacy_unc = format!(r"\\server\share\foo{ch}bar.pl");
            let canonical_unc = format!("file://server/share/foo{ch}bar.pl");
            assert_eq!(
                uri_key(&legacy_unc),
                uri_key(&canonical_unc),
                "legacy and canonical UNC spellings disagree on byte {byte:#04x}"
            );
        }
    }

    /// VS Code escapes characters that the disk-path spelling leaves literal,
    /// so the two must share a key or one file is indexed twice (#20028).
    #[test]
    fn escaped_and_literal_spellings_of_one_file_share_a_key() {
        let same = [
            ("file:///tmp/pro%2Bj/lib/Lib.pm", "file:///tmp/pro+j/lib/Lib.pm"),
            ("file:///d%3A/work/caller.pl", "file:///D:/work/caller.pl"),
            ("file:///c%3a/work/caller.pl", "file:///c:/work/caller.pl"),
            ("file:///tmp/a%40b%3Dc%2Cd%26e%24f/x.pl", "file:///tmp/a@b=c,d&e$f/x.pl"),
            ("file:///tmp/%7Euser/%28x%29/x.pl", "file:///tmp/~user/(x)/x.pl"),
            ("file://localhost/tmp/pro%2bj/x.pl", "file:///tmp/pro+j/x.pl"),
            ("file:///tmp/sp%20ace/x.pl", "file:///tmp/sp ace/x.pl"),
            ("file:///tmp/%e2%82%ac/x.pl", "file:///tmp/%E2%82%AC/x.pl"),
        ];
        for (escaped, literal) in same {
            assert_eq!(uri_key(escaped), uri_key(literal), "{escaped} vs {literal}");
            assert_eq!(uri_key(&uri_key(escaped)), uri_key(escaped), "{escaped} is not idempotent");
        }
        assert_eq!(uri_key("file:///d%3A/work/caller.pl"), "file:///d:/work/caller.pl");
    }

    /// Escapes that change which file is meant must survive the key.
    #[test]
    fn escapes_that_change_the_file_stay_encoded() {
        let different = [
            ("file:///tmp/a%2Fb.pl", "file:///tmp/a/b.pl"),
            ("file:///tmp/a%5Cb.pl", "file:///tmp/a/b.pl"),
            ("file:///tmp/a%2525b.pl", "file:///tmp/a%25b.pl"),
            ("file:///tmp/a%23b.pl", "file:///tmp/a"),
            ("file:///tmp/a%3Fb.pl", "file:///tmp/a"),
        ];
        for (escaped, other) in different {
            assert_ne!(uri_key(escaped), uri_key(other), "{escaped} merged with {other}");
        }
        assert_eq!(uri_key("file:///tmp/a%2fb.pl"), "file:///tmp/a%2Fb.pl");
        assert_eq!(uri_key("file:///tmp/a%25b.pl"), "file:///tmp/a%25b.pl");
        assert_eq!(uri_key("file:///tmp/a%23b.pl"), "file:///tmp/a%23b.pl");
        assert_eq!(uri_key("file:///tmp/a%3fb.pl"), "file:///tmp/a%3Fb.pl");
        // Only `file:` paths are rewritten; other schemes keep their escapes.
        assert_eq!(uri_key("untitled:Untitled%2B1"), "untitled:Untitled%2B1");
        assert_eq!(uri_key("https://example.com/a%2Bb"), "https://example.com/a%2Bb");
        // The query and fragment are not part of the path.
        assert_eq!(uri_key("file:///tmp/a.pl?x%2By#y%2Bz"), "file:///tmp/a.pl?x%2By#y%2Bz");
    }

    /// For every ASCII byte, the escaped spelling and the spelling `url`
    /// builds from the literal byte share a key, unless the byte is one whose
    /// escape changes the path. This ties the spelled-out list in
    /// `escape_is_meaningful` to the bytes `url` itself encodes.
    #[test]
    fn canonical_escapes_keep_every_byte_the_key_set_encodes() {
        for byte in 0u8..=0x7f {
            let ch = byte as char;
            let escaped = uri_key(&format!("file:///tmp/foo%{byte:02X}bar.pl"));
            if matches!(ch, '/' | '\\' | '%' | '#' | '?') || !ch.is_ascii_graphic() {
                assert!(escaped.contains(&format!("%{byte:02X}")), "byte {byte:#04x}: {escaped}");
                continue;
            }
            let literal = uri_key(&format!("file:///tmp/foo{ch}bar.pl"));
            assert_eq!(escaped, literal, "byte {byte:#04x}");
        }
    }

    /// The push-diagnostics sink looks a document up by re-normalizing a key
    /// that was already normalized once (see
    /// `crates/perl-lsp-rs/src/runtime/diagnostics_sink.rs`). A key that is not
    /// idempotent under `uri_key` therefore fails that lookup and the
    /// document's push diagnostics are dropped.
    #[test]
    fn uri_key_is_idempotent_for_caret_paths() {
        let legacy = uri_key(r"file://C:\dir\foo^bar.pl");
        assert_eq!(uri_key(&legacy), legacy);

        let unc = uri_key(r"\\server\share\foo^bar.pl");
        assert_eq!(uri_key(&unc), unc);
    }

    #[test]
    fn bare_incomplete_unc_paths_remain_unmodified() {
        assert_eq!(uri_key(r"\\server"), r"\\server");
    }

    #[test]
    fn normalizes_legacy_unc_share_roots() {
        assert_eq!(uri_key(r"\\server\share"), "file://server/share");
        assert_eq!(uri_key(r"file://\\server\share"), "file://server/share");
    }

    #[test]
    fn linux_paths_not_treated_as_windows() {
        // Linux absolute paths like `/home/user/file.pl` must not be misidentified
        // as Windows paths (index-1 byte is not `:`).
        assert_eq!(uri_key("/home/user/file.pl"), "/home/user/file.pl");
        assert_eq!(uri_key("file:///home/user/file.pl"), "file:///home/user/file.pl");
    }

    #[test]
    fn detects_file_uris() {
        assert!(is_file_uri("file:///tmp/test.pl"));
        assert!(is_file_uri("file://localhost/tmp/test.pl"));
        assert!(is_file_uri("FILE:///tmp/test.pl"));
        assert!(!is_file_uri("file:test.pl"));
        assert!(!is_file_uri("https://example.com"));
    }

    #[test]
    fn detects_special_schemes() {
        assert!(is_special_scheme("untitled:Untitled-1"));
        assert!(is_special_scheme("git:/foo/bar"));
        assert!(is_special_scheme("vscode-notebook-cell:/nb.ipynb#cell-id"));
        assert!(!is_special_scheme("file:///tmp/test.pl"));
    }

    #[test]
    fn detects_special_schemes_case_insensitive_fallback() {
        // Invalid URIs can still be recognized by prefix fallback, regardless of case.
        assert!(is_special_scheme("UNTITLED:Untitled-1"));
        assert!(is_special_scheme("GIT:relative/path"));
        assert!(is_special_scheme("VSCODE-NOTEBOOK-CELL:bad uri"));
    }

    #[test]
    fn detects_all_special_scheme_fallback_prefixes() {
        assert!(is_special_scheme("VSCODE-NOTEBOOK:invalid notebook uri"));
        assert!(is_special_scheme("VSCODE-VFS:invalid vfs uri"));
    }

    #[test]
    fn extracts_extensions() {
        assert_eq!(uri_extension("file:///tmp/test.pl"), Some("pl"));
        assert_eq!(uri_extension("file:///tmp/archive.tar.gz"), Some("gz"));
        assert_eq!(uri_extension("file:///tmp.with.dots/test"), None);
        assert_eq!(uri_extension("file:///tmp/file.pl?query=1"), Some("pl"));
        assert_eq!(uri_extension("file:///tmp/file.pl#L10/permalink"), Some("pl"));
        assert_eq!(uri_extension(r"C:\tmp\file.pl"), Some("pl"));
        assert_eq!(uri_extension(r"C:\Users\.bashrc"), None);
        assert_eq!(uri_extension(r"C:\Users\.gitignore"), None);
        assert_eq!(uri_extension("file:///tmp/trailing-dot."), None);
        assert_eq!(uri_extension("file:///tmp/file.pm/"), None);
        assert_eq!(uri_extension("file:///tmp/no-extension"), None);
    }
}
