//! CLI integration tests for `cargo xtask release artifact-check`.
//!
//! Unit tests for the pure helpers live inline in
//! `tasks/release_artifact_check.rs`. These tests exercise the full command
//! against real fixture archives under `tests/fixtures/release-artifacts/`.

use assert_cmd::Command;
use color_eyre::eyre::Result;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::Output;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

fn fixture(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/release-artifacts").join(rel)
}

#[test]
fn help_mentions_dist_flag() -> Result<()> {
    let output =
        Command::cargo_bin("xtask")?.args(["release", "artifact-check", "--help"]).output()?;
    assert!(output.status.success(), "help should exit 0");
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("--dist"), "help should mention --dist; got: {stdout}");
    Ok(())
}

#[test]
fn good_dist_passes() -> Result<()> {
    let output = Command::cargo_bin("xtask")?
        .args(["release", "artifact-check", "--allow-partial", "--dist"])
        .arg(fixture("good"))
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "good fixture should pass; stderr: {stderr}");
    Ok(())
}

#[test]
fn missing_dap_binary_fails() -> Result<()> {
    let output = Command::cargo_bin("xtask")?
        .args(["release", "artifact-check", "--allow-partial", "--dist"])
        .arg(fixture("bad-missing-dap"))
        .output()?;
    assert!(!output.status.success(), "missing perl-dap should fail the check");
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("perl-dap"), "failure should name the missing binary; got: {stderr}");
    Ok(())
}

#[test]
fn missing_dist_directory_errors() -> Result<()> {
    let output = Command::cargo_bin("xtask")?
        .args(["release", "artifact-check", "--dist"])
        .arg(fixture("does-not-exist"))
        .output()?;
    assert!(!output.status.success(), "nonexistent dist should error");
    Ok(())
}

#[test]
fn checksum_mismatch_fails() -> Result<()> {
    // The bad-checksum fixture's consolidated SHA256SUMS lists a wrong digest
    // for its archive; the check must flag the checksum mismatch.
    let output = Command::cargo_bin("xtask")?
        .args(["release", "artifact-check", "--allow-partial", "--dist"])
        .arg(fixture("bad-checksum"))
        .output()?;
    assert!(!output.status.success(), "a bad consolidated SHA256SUMS should fail the check");
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("checksum"), "failure should mention checksum; got: {stderr}");
    Ok(())
}

#[test]
fn version_mismatch_fails() -> Result<()> {
    // The good fixtures are version 9.9.9; demanding a different version must
    // fail with a version-mismatch violation.
    let output = Command::cargo_bin("xtask")?
        .args(["release", "artifact-check", "--allow-partial", "--version", "0.0.0", "--dist"])
        .arg(fixture("good"))
        .output()?;
    assert!(!output.status.success(), "wrong --version should fail the check");
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("version"), "failure should mention version; got: {stderr}");
    Ok(())
}

fn write_windows_dist(dist: &Path, stem: &str, prefix: &str) -> Result<()> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for binary in ["perllsp.exe", "perl-dap.exe"] {
        zip.start_file(format!("{prefix}{binary}"), options)?;
        zip.write_all(binary.as_bytes())?;
    }
    let bytes = zip.finish()?.into_inner();
    let name = format!("{stem}.zip");
    let digest = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect::<String>();
    fs::write(dist.join(&name), bytes)?;
    fs::write(dist.join("SHA256SUMS"), format!("{digest}  {name}\n"))?;
    Ok(())
}

fn check_windows_dist(dist: &Path, allow_partial: bool) -> Result<Output> {
    let mut cmd = Command::cargo_bin("xtask")?;
    cmd.args(["release", "artifact-check", "--version", "9.9.9"]);
    if allow_partial {
        cmd.arg("--allow-partial");
    }
    Ok(cmd.arg("--dist").arg(dist).output()?)
}

fn check_windows_server_member(target: &str) -> Result<()> {
    let dist = tempfile::tempdir()?;
    let stem = format!("perllsp-9.9.9-{target}");
    write_windows_dist(dist.path(), &stem, &format!("{stem}/"))?;

    let nested = check_windows_dist(dist.path(), true)?;
    assert!(nested.status.success(), "{target}: {}", String::from_utf8_lossy(&nested.stderr));

    let incomplete = check_windows_dist(dist.path(), false)?;
    let stderr = String::from_utf8(incomplete.stderr)?;
    assert!(!incomplete.status.success(), "{target}: a one-target dist is incomplete");
    assert!(stderr.contains("no archive found for target `x86_64-unknown-linux-gnu`"), "{stderr}");

    // Same archive name and binary payloads. Rewrite the checksum for the flat layout.
    write_windows_dist(dist.path(), &stem, "")?;
    let flat = check_windows_dist(dist.path(), true)?;
    let stderr = String::from_utf8(flat.stderr)?.replace('\\', "/");
    let expected = format!("{stem}/perllsp.exe");
    assert!(!flat.status.success(), "{target}: flat ZIP passed with --allow-partial");
    assert!(stderr.contains(&expected), "{target}: expected missing member {expected}: {stderr}");
    Ok(())
}

#[test]
fn windows_server_member_x64() -> Result<()> {
    check_windows_server_member("x86_64-pc-windows-msvc")
}

#[test]
fn windows_server_member_arm64() -> Result<()> {
    check_windows_server_member("aarch64-pc-windows-msvc")
}

/// Rewrite a passing x64 ZIP and return the validator's refusal.
fn refusal_after(mutate: impl FnOnce(&mut Vec<u8>)) -> Result<String> {
    let dist = tempfile::tempdir()?;
    let stem = "perllsp-9.9.9-x86_64-pc-windows-msvc";
    write_windows_dist(dist.path(), stem, &format!("{stem}/"))?;
    let name = format!("{stem}.zip");
    let mut bytes = fs::read(dist.path().join(&name))?;
    mutate(&mut bytes);
    let digest = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect::<String>();
    fs::write(dist.path().join(&name), bytes)?;
    fs::write(dist.path().join("SHA256SUMS"), format!("{digest}  {name}\n"))?;
    let output = check_windows_dist(dist.path(), true)?;
    assert!(!output.status.success(), "a damaged Windows ZIP passed");
    Ok(String::from_utf8(output.stderr)?)
}

/// Offset of the nth central-directory record.
fn central_record(bytes: &[u8], nth: usize) -> usize {
    let mut found = bytes.windows(4).enumerate().filter(|(_, w)| *w == b"PK\x01\x02");
    found.nth(nth).map(|(at, _)| at).unwrap_or(bytes.len())
}

#[test]
fn windows_server_member_must_be_one_regular_file() -> Result<()> {
    // DOS directory attribute on perllsp.exe.
    let directory = refusal_after(|zip| {
        let record = central_record(zip, 0);
        zip[record + 38] |= 0x10;
    })?;
    assert!(directory.contains("expected a regular file for Windows server member"), "{directory}");

    // Unix symlink mode on perllsp.exe.
    let symlink = refusal_after(|zip| {
        let record = central_record(zip, 0);
        zip[record + 40..record + 42].copy_from_slice(&0o120777u16.to_le_bytes());
    })?;
    assert!(symlink.contains("expected a regular file for Windows server member"), "{symlink}");

    // A second record with the server's name, counted by the end record.
    let duplicate = refusal_after(|zip| {
        let (first, second) = (central_record(zip, 0), central_record(zip, 1));
        let record = zip[first..second].to_vec();
        zip.splice(second..second, record);
        let end = zip.len() - 22;
        zip[end + 8] += 1;
        zip[end + 10] += 1;
    })?;
    assert!(duplicate.contains("duplicate Windows server member"), "{duplicate}");

    // The end record hides the last member.
    let hidden = refusal_after(|zip| {
        let end = zip.len() - 22;
        zip[end + 10] -= 1;
    })?;
    assert!(hidden.contains("inconsistent ZIP central directory"), "{hidden}");
    Ok(())
}
