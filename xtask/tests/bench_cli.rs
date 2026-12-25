use anyhow::Result;
use assert_cmd::cargo::cargo_bin_cmd;
use std::fs;
use tempfile::TempDir;

/// The queue refuses nested Cargo builds from a prepared test, so this stands in
/// for `cargo`. It records its arguments and answers like a benchmark run.
#[cfg(unix)]
#[test]
fn test_benchmark_saves_output_only_on_success() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = TempDir::new()?;
    let bin_dir = temp_dir.path().join("bin");
    fs::create_dir(&bin_dir)?;
    let cargo = bin_dir.join("cargo");
    fs::write(
        &cargo,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > cargo-args\necho 'dummy bench ran'\n\
         echo 'dummy bench note' >&2\nexit \"$FAKE_CARGO_STATUS\"\n",
    )?;
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755))?;
    let mut search = vec![bin_dir];
    search.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()));
    let search = std::env::join_paths(search)?;

    let output_path = temp_dir.path().join("bench_output.txt");
    let bench = |status: &str| {
        let mut cmd = cargo_bin_cmd!("xtask");
        cmd.current_dir(temp_dir.path())
            .env("PATH", &search)
            .env("FAKE_CARGO_STATUS", status)
            .args(["bench", "--name", "dummy", "--save", "--output"])
            .arg(&output_path)
            .assert()
    };

    bench("7").failure();
    assert!(!output_path.exists(), "a failed benchmark must not leave a saved result");

    bench("0").success();
    let arguments = fs::read_to_string(temp_dir.path().join("cargo-args"))?;
    assert_eq!(arguments.lines().collect::<Vec<_>>(), ["bench", "--bench", "dummy"]);
    let contents = fs::read_to_string(&output_path)?;
    assert_eq!(contents, "dummy bench ran\ndummy bench note\n");

    Ok(())
}

/// Windows cannot run the script above and is never a queue worker, so it runs a
/// real benchmark.
#[cfg(windows)]
#[test]
fn test_benchmark_saves_output() -> Result<()> {
    // Create a temporary cargo project with a simple benchmark
    let temp_dir = TempDir::new()?;
    fs::write(
        temp_dir.path().join("Cargo.toml"),
        "[package]\nname = \"bench_test\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[[bench]]\nname = \"dummy\"\nharness = false\n",
    )?;
    let benches_dir = temp_dir.path().join("benches");
    fs::create_dir(&benches_dir)?;
    fs::write(benches_dir.join("dummy.rs"), "fn main() { println!(\"dummy bench ran\"); }")?;

    // Run the xtask bench command and verify it succeeds
    let output_path = temp_dir.path().join("bench_output.txt");
    let mut cmd = cargo_bin_cmd!("xtask");
    cmd.current_dir(temp_dir.path())
        .args(["bench", "--name", "dummy", "--save", "--output"])
        .arg(&output_path)
        .assert()
        .success();

    // Ensure the output file was created and contains bench output
    let contents = fs::read_to_string(&output_path)?;
    assert!(contents.contains("dummy bench ran"));

    Ok(())
}
