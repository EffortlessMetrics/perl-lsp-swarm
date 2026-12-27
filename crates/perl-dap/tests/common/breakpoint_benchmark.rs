//! Fixture and timing checks shared by the store and adapter benchmarks.

use anyhow::{Context, Result, ensure};
use std::path::Path;
use std::time::Duration;

pub const SMALL: &str = "small_file.pl";
pub const MEDIUM: &str = "medium_file.pl";
pub const LARGE: &str = "large_file.pl";
pub const BLANK_LINE: &str = "Breakpoint set on blank line";

pub fn checked_path(file: &str) -> Result<String> {
    let expected = match file {
        SMALL => 113,
        MEDIUM => 334,
        LARGE => 19_939,
        _ => anyhow::bail!("unknown breakpoint fixture {file}"),
    };
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/performance").join(file);
    let source = std::fs::read_to_string(&path)
        .with_context(|| format!("reading breakpoint fixture {}", path.display()))?;
    // A truncated prefix can still contain every requested breakpoint.
    let lines = source.lines().count();
    ensure!(lines == expected, "fixture {file}: expected {expected} lines, got {lines}");
    ensure!(source.ends_with('\n'), "fixture {file}: truncated final line (missing newline)");
    Ok(path.to_string_lossy().into_owned())
}

pub fn check_elapsed(file: &str, elapsed: Duration) -> Result<()> {
    let level = std::env::var("CARGO_PROFILE_TEST_OPT_LEVEL").ok();
    check_budget(file, level.as_deref(), elapsed)
}

pub fn check_budget(file: &str, level: Option<&str>, elapsed: Duration) -> Result<()> {
    // Only the queue's explicit opt-level 0 needs extra time to parse the large file.
    let budget =
        Duration::from_millis(if file == LARGE && level == Some("0") { 1_500 } else { 300 });
    ensure!(
        elapsed < budget,
        "{file} breakpoint operation took {elapsed:?}, expected less than {budget:?}"
    );
    Ok(())
}
