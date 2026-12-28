//! Exercise Windows document identity even on hosts without a drive-letter path.

#[test]
fn pulled_resolver_toggle_preserves_path_case_after_drive_normalization()
-> Result<(), Box<dyn std::error::Error>> {
    // Open outside the folder. The resolver toggle refreshes fallback consumers
    // too, and a synthetic /C:/ root would have different ownership from /c:/ on Unix.
    let temp = tempfile::tempdir()?;
    let doc = "file:///C:/Users/RUNNER~1/Work%20Tree/main.pl";
    let refresh_uri = "file:///c:/Users/RUNNER~1/Work%20Tree/main.pl";
    super::check_pulled_resolver_toggle(temp.path(), doc, refresh_uri)
}
