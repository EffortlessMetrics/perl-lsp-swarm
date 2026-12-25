//! Wave H Collapse: built binary and source format checks.
//!
//! The suite once ran `cargo build` and `cargo clippy` itself. The merge queue
//! refuses nested Cargo in a prepared test, so it could never pass there. A
//! perl-dap source change now selects those builds and that lint directly;
//! `scripts/ci/test_queue_product.py` holds the selection.
//!
//! Run with: `cargo test -p perl-dap --test wave_h_workspace_verification`

use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::Command;

#[test]
fn test_executable_binary_builds_and_starts() -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_perl-dap")).arg("--version").output()?;
    if !output.status.success() {
        return Err(format!(
            "perl-dap --version failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let version = String::from_utf8(output.stdout)?;
    assert!(version.contains(env!("CARGO_PKG_VERSION")), "unexpected version output: {version}");
    Ok(())
}

fn rust_sources(directory: &Path, found: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let path = entry?.path();
        if path.is_dir() {
            rust_sources(&path, found)?;
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            found.push(path);
        }
    }
    Ok(())
}

#[test]
fn test_formatting_is_correct() -> Result<(), Box<dyn Error>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut sources = Vec::new();
    for directory in ["src", "tests"] {
        rust_sources(&root.join(directory), &mut sources)?;
    }
    assert!(!sources.is_empty(), "no perl-dap sources found under {}", root.display());

    let output = Command::new("rustfmt")
        .current_dir(root)
        .args(["--edition", "2024", "--check"])
        .args(&sources)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "code formatting issues found:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(())
}
