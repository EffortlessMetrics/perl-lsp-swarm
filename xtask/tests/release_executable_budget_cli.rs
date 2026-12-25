//! Verify the real executable refuses an unapproved cap and never overwrites its inputs.
use anyhow::Result;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;

#[path = "support/release_executable_budget.rs"]
mod fixture;
use fixture::{ADAPTER, SERVER, TARGET, elf, topology};

#[test]
fn budget_process_writes_blocking_measurements_and_preserves_the_topology() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let manifest = root.join("topology.json");
    let receipt = root.join("nested/receipt.json");
    let bytes = serde_json::to_vec(&topology())?;
    fs::write(&manifest, &bytes)?;
    fs::write(root.join(SERVER), elf(1))?;
    fs::write(root.join(ADAPTER), elf(2))?;
    let budget = |out: &Path| {
        Command::new(env!("CARGO_BIN_EXE_release-artifact-size"))
            .args(["budget", "--target", TARGET, "--artifact-dir"])
            .arg(root)
            .arg("--topology")
            .arg(&manifest)
            .args(["--hard-cap-bytes", "999999999", "--json"])
            .arg(out)
            .output()
    };

    let measured = budget(&receipt)?;
    assert_eq!(measured.status.code(), Some(1), "{measured:?}");
    let evidence: Value = serde_json::from_slice(&fs::read(&receipt)?)?;
    assert_eq!(evidence["state"], "not_proven");
    assert_eq!(evidence["hard_cap_bytes"], Value::Null);
    assert!(evidence["claim_boundary"].as_str().is_some_and(|s| s.contains("measurement only")));
    assert!(evidence["limitations"].to_string().contains("999999999 is not cap authority"));
    assert!(!evidence["limitations"].to_string().contains("no approved external hard-cap"));
    assert_eq!(evidence["total_executable_bytes"], 256);
    assert_eq!(evidence["artifacts"][SERVER]["within_engineering_cap"], true);

    let collision = budget(&manifest)?;
    assert_eq!(collision.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&collision.stderr).contains("protected evidence source"));
    assert_eq!(fs::read(&manifest)?, bytes);

    fs::remove_file(&receipt)?;
    fs::write(&manifest, b"{")?;
    assert_eq!(budget(&receipt)?.status.code(), Some(1));
    assert!(!receipt.exists());
    Ok(())
}

#[test]
fn budget_help_explains_the_first_rc_archive_policy() -> Result<()> {
    for args in [&["--help"][..], &["budget", "--help"]] {
        let output =
            Command::new(env!("CARGO_BIN_EXE_release-artifact-size")).args(args).output()?;
        assert!(output.status.success());
        let help =
            String::from_utf8(output.stdout)?.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(help.contains("without a hard limit"), "{help}");
    }
    Ok(())
}
