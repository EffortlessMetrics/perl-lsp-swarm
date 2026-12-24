//! Executable controls for the small UX receipt command used after the gate run.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use tempfile::TempDir;

const SHA: &str = "409ddc8a14f01758b1686ac39363a93eeb446d8b";

fn receipt_binary() -> Result<PathBuf> {
    let runtime = std::env::var_os("CARGO_BIN_EXE_ux-regression-receipt").map(PathBuf::from);
    if let Some(compiled) = option_env!("CARGO_BIN_EXE_ux-regression-receipt") {
        let path = PathBuf::from(compiled);
        ensure!(runtime.as_ref().is_none_or(|value| value == &path), "conflicting receipt binary");
        return Ok(path);
    }
    // A compiler wrapper may omit hyphenated environment keys. The prepared
    // executor independently binds and guards the companion from Cargo JSON.
    // Only accept that runtime binding inside this harness's build root.
    let root = option_env!("QUEUE_PRODUCT_ROOT").context("missing compiled worker root")?;
    let target = std::env::var_os("CARGO_TARGET_DIR").context("missing private target")?;
    prepared_receipt(Path::new(root), Path::new(&target), runtime.as_deref())
}

fn prepared_receipt(root: &Path, target: &Path, runtime: Option<&Path>) -> Result<PathBuf> {
    ensure!(root.is_absolute() && target == root.join("target"), "unexpected private target");
    let expected = target.join("debug/ux-regression-receipt");
    ensure!(runtime == Some(expected.as_path()), "missing or substituted receipt binary");
    ensure!(
        expected.is_file() && expected.canonicalize()? == expected,
        "missing or aliased receipt binary"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            expected.metadata()?.permissions().mode() & 0o111 != 0,
            "receipt is not executable"
        );
    }
    Ok(expected)
}

#[test]
#[cfg(unix)]
fn prepared_receipt_requires_the_exact_worker_output() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let temp = TempDir::new()?;
    let root = temp.path().canonicalize()?;
    let target = root.join("target");
    let expected = target.join("debug/ux-regression-receipt");
    fs::create_dir_all(target.join("debug"))?;
    ensure!(prepared_receipt(&root, &target, None).is_err());
    ensure!(prepared_receipt(&root, &target, Some(&expected)).is_err());
    fs::write(&expected, b"fixture")?;
    fs::set_permissions(&expected, fs::Permissions::from_mode(0o600))?;
    ensure!(prepared_receipt(&root, &target, Some(&expected)).is_err());
    fs::set_permissions(&expected, fs::Permissions::from_mode(0o700))?;
    ensure!(prepared_receipt(&root, &target, Some(&expected))? == expected);
    ensure!(prepared_receipt(&root, &root, Some(&expected)).is_err());
    let foreign = root.join("other");
    fs::rename(&expected, &foreign)?;
    ensure!(prepared_receipt(&root, &target, Some(&foreign)).is_err());
    symlink(&foreign, &expected)?;
    ensure!(prepared_receipt(&root, &target, Some(&expected)).is_err());
    Ok(())
}

fn emit(root: &Path) -> Result<std::process::Output> {
    Ok(Command::new(receipt_binary()?)
        .args([
            "--input",
            root.join("ux.log").to_str().ok_or_else(|| anyhow::anyhow!("log path"))?,
            "--receipt",
            root.join("ux.json").to_str().ok_or_else(|| anyhow::anyhow!("receipt path"))?,
            "--exit-status-file",
            root.join("ux.exit").to_str().ok_or_else(|| anyhow::anyhow!("exit path"))?,
            "--sha",
            SHA,
        ])
        .output()?)
}

#[test]
fn passing_run_emits_exact_subject_nonblocking_receipt() -> Result<()> {
    let temp = TempDir::new()?;
    fs::write(temp.path().join("ux.log"), "running 1 test\ntest result: ok. 1 passed; 0 failed\n")?;
    fs::write(temp.path().join("ux.exit"), "0\n")?;
    let output = emit(temp.path())?;
    ensure!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    ensure!(
        output.stdout
            == format!("Wrote UX regression receipt: {}\n", temp.path().join("ux.json").display())
                .as_bytes(),
        "unexpected receipt-path stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let value: Value = serde_json::from_slice(&fs::read(temp.path().join("ux.json"))?)?;
    ensure!(value["schema_version"] == 2);
    ensure!(value["sha"] == SHA);
    ensure!(value["result"] == "pass");
    ensure!(value["blocking"] == false);
    ensure!(value["merge_action"] == "merge_allowed");
    Ok(())
}

#[test]
fn no_receipt_path_prints_the_json_payload() -> Result<()> {
    let temp = TempDir::new()?;
    fs::write(temp.path().join("ux.log"), "running 1 test\ntest result: ok. 1 passed; 0 failed\n")?;
    fs::write(temp.path().join("ux.exit"), "0\n")?;
    let output = Command::new(receipt_binary()?)
        .args([
            "--input",
            temp.path().join("ux.log").to_str().ok_or_else(|| anyhow::anyhow!("log path"))?,
            "--exit-status-file",
            temp.path().join("ux.exit").to_str().ok_or_else(|| anyhow::anyhow!("exit path"))?,
            "--sha",
            SHA,
        ])
        .output()?;
    ensure!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let value: Value = serde_json::from_slice(&output.stdout)?;
    ensure!(value["sha"] == SHA);
    ensure!(value["result"] == "pass");
    ensure!(output.stdout.ends_with(b"\n"));
    ensure!(!temp.path().join("ux.json").exists());
    Ok(())
}

#[test]
fn nonzero_exit_cannot_turn_an_earlier_green_summary_into_pass() -> Result<()> {
    let temp = TempDir::new()?;
    fs::write(temp.path().join("ux.log"), "test result: ok. 1 passed; 0 failed\n")?;
    fs::write(temp.path().join("ux.exit"), "101\n")?;
    let output = emit(temp.path())?;
    ensure!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let value: Value = serde_json::from_slice(&fs::read(temp.path().join("ux.json"))?)?;
    ensure!(value["result"] == "fail");
    ensure!(value["blocking"] == true);
    ensure!(value["merge_action"] != "merge_allowed");
    Ok(())
}

#[test]
fn missing_log_or_status_and_malformed_status_emit_no_receipt() -> Result<()> {
    for missing in ["log", "status", "malformed_status"] {
        let temp = TempDir::new()?;
        if missing != "log" {
            fs::write(temp.path().join("ux.log"), "test result: ok. 1 passed; 0 failed\n")?;
        }
        if missing == "malformed_status" {
            fs::write(temp.path().join("ux.exit"), "not-an-exit-code\n")?;
        } else if missing != "status" {
            fs::write(temp.path().join("ux.exit"), "0\n")?;
        }
        let output = emit(temp.path())?;
        ensure!(!output.status.success(), "{missing} unexpectedly succeeded");
        ensure!(output.stdout.is_empty(), "{missing} emitted stdout before failing");
        ensure!(!temp.path().join("ux.json").exists(), "{missing} emitted a receipt");
    }
    Ok(())
}
