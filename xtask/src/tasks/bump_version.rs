//! bump-version task wrapper.
//!
//! Delegates to the `perl-ci-hygiene bump-version` subcommand, which owns
//! the canonical list of version sites. This keeps the bump command and
//! the `check-version-sync` CI gate walking the same list — they cannot
//! drift because they share a module.
//!
//! Mirrors the pattern used by `check_version_sync.rs`: always run the helper
//! through Cargo so release verification cannot reuse stale local binaries.
//!
//! The bump then refreshes the committed copies generated from the files it
//! edited (#19651): the crate-local feature catalogs and the book chapters.

use crate::utils::project_root;
use color_eyre::eyre::{Context, Result, bail, eyre};
use std::path::Path;
use std::process::Command;

pub fn run(version: String) -> Result<()> {
    let root = project_root()?;
    let mut command = Command::new("cargo");
    command.args([
        "run",
        "--quiet",
        "--manifest-path",
        root.join("Cargo.toml").to_string_lossy().as_ref(),
        "-p",
        "perl-ci-hygiene",
        "--",
        "bump-version",
        &version,
    ]);

    let status = command.status().context("failed to run bump-version")?;
    if !status.success() {
        bail!("bump-version command failed");
    }

    refresh_generated_copies(&root)
}

/// Regenerate the committed copies of version-bearing files.
fn refresh_generated_copies(root: &Path) -> Result<()> {
    let report = xtask::vendored_catalog::regenerate(root)
        .map_err(|error| eyre!("regenerating vendored feature catalogs: {error}"))?;
    for file in report.files.iter().filter(|file| file.updated) {
        println!("refreshed {}", file.relative_path);
    }

    let status = Command::new("bash")
        .current_dir(root)
        .args(["scripts/ci/validate_book_copy_freshness.sh", "--refresh"])
        .status()
        .context("failed to run the book copy refresh")?;
    if !status.success() {
        bail!("book copy refresh failed");
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use color_eyre::eyre::ensure;
    use std::fs;
    use xtask::vendored_catalog::DECLARED_PROJECTIONS;

    fn fixture(book_script: &str) -> Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("features.toml"), "[meta]\nversion = \"0.2.0\"\n")?;
        for projection in DECLARED_PROJECTIONS {
            let path = dir.path().join(projection.relative_path);
            let package = path.parent().ok_or_else(|| eyre!("projection has no parent"))?;
            fs::create_dir_all(package)?;
            fs::write(package.join("Cargo.toml"), "[package]\n")?;
            fs::write(path, "[meta]\nversion = \"0.1.0\"\n")?;
        }
        fs::create_dir_all(dir.path().join("scripts/ci"))?;
        fs::write(dir.path().join("scripts/ci/validate_book_copy_freshness.sh"), book_script)?;
        Ok(dir)
    }

    #[test]
    fn refresh_updates_every_catalog_copy_and_the_book() -> Result<()> {
        let dir = fixture("printf '%s' \"$1\" > book-args\n")?;
        refresh_generated_copies(dir.path())?;
        for projection in DECLARED_PROJECTIONS {
            let copy = fs::read_to_string(dir.path().join(projection.relative_path))?;
            ensure!(copy.contains("0.2.0"), "{} is stale: {copy}", projection.relative_path);
        }
        ensure!(fs::read_to_string(dir.path().join("book-args"))? == "--refresh");
        Ok(())
    }

    #[test]
    fn a_failed_book_refresh_fails_the_bump() -> Result<()> {
        let dir = fixture("exit 1\n")?;
        let Err(error) = refresh_generated_copies(dir.path()) else {
            bail!("stale book copies were accepted");
        };
        ensure!(error.to_string().contains("book copy refresh failed"), "{error}");
        Ok(())
    }
}
