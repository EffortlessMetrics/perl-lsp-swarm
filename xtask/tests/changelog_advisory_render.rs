//! Offline qualification of the advisory CLI (#19198). On Linux x86_64, set
//! `CHANGIE_ARCHIVE` to a local copy of `changie_1.25.0_linux_amd64.tar.gz`.
//! The workflow owns its version and SHA-256. Preflight and run the strict proof
//! using the same checkout and environment.
//!
//! ```sh
//! scripts/cargo-admitted --preflight test -p xtask --test changelog_advisory_render --profile agent --locked -- --include-ignored
//! scripts/cargo-admitted test -p xtask --test changelog_advisory_render --profile agent --locked -- --include-ignored
//! ```

use anyhow::{Context, Result, ensure};
use serde_yaml_ng::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const HISTORIES: [&str; 2] = ["CHANGELOG.md", "vscode-extension/CHANGELOG.md"];

fn check_history_paths(root: &Path) -> Result<()> {
    let config: Value = serde_yaml_ng::from_slice(&fs::read(root.join(".changie.yaml"))?)?;
    let projects =
        config.get("projects").and_then(Value::as_sequence).context("missing fixture projects")?;
    // The dry-run can print the right note even when its public destination is absent.
    for (key, history) in ["product", "vscode"].into_iter().zip(HISTORIES) {
        let project =
            projects.iter().find(|project| project.get("key").and_then(Value::as_str) == Some(key));
        ensure!(
            project.and_then(|p| p.get("changelog")).and_then(Value::as_str) == Some(history),
            "expected {key} changelog path {history}"
        );
    }
    Ok(())
}

fn fixture(root: &Path) -> Result<()> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).parent().context("repository root")?;
    for name in [
        ".changie.yaml",
        ".changes/header.tpl.md",
        ".changes/samples/product-example.yaml",
        ".changes/samples/vscode-example.yaml",
        "policy/changelog.toml",
    ]
    .into_iter()
    .chain(HISTORIES)
    {
        let path = root.join(name);
        fs::create_dir_all(path.parent().context("fixture directory")?)?;
        fs::copy(source.join(name), path)?;
    }
    check_history_paths(root)?;
    fs::create_dir(root.join(".changes/unreleased"))?;
    let fragment = ".changes/unreleased/product-3768-Added-000000.yaml";
    fs::copy(root.join(".changes/samples/product-example.yaml"), root.join(fragment))?;
    fs::write(root.join("changed.txt"), fragment)?;
    Ok(())
}

fn check(root: &Path, path: &Path, args: &[&str]) -> Result<Output> {
    let history = || {
        HISTORIES.iter().map(|name| fs::read(root.join(name))).collect::<std::io::Result<Vec<_>>>()
    };
    let before = history()?;
    let output = xtask::git_environment::isolate(Command::new(env!("CARGO_BIN_EXE_xtask")))
        .args(["changelog", "check", "--root"])
        .arg(root)
        .args(args)
        .current_dir(root)
        .env_remove("CHANGELOG_PR_BODY")
        .env("PATH", path)
        .output()?;
    ensure!(history()? == before, "advisory command changed a public history file");
    Ok(output)
}

fn success(output: Output) -> Result<String> {
    ensure!(output.status.success(), "command failed: {output:?}");
    Ok(String::from_utf8(output.stdout)?)
}

#[test]
fn missing_renderer_reports_optional_sample_routing() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    fixture(tmp.path())?;
    let empty = tempfile::tempdir()?;
    let text = success(check(tmp.path(), empty.path(), &["--self-test"])?)?;
    ensure!(text.contains("changie not on PATH; skipping sample render (advisory)"), "{text}");
    ensure!(!text.contains("sample render for"), "{text}");
    let text = success(check(tmp.path(), empty.path(), &["--changed-files", "changed.txt"])?)?;
    ensure!(text.contains("changie not on PATH; skipping render validation (advisory)"), "{text}");
    ensure!(!text.contains("rendered OK"), "{text}");
    Ok(())
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn install_official_renderer(archive_path: Option<&std::ffi::OsStr>) -> Result<tempfile::TempDir> {
    use flate2::read::GzDecoder;
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    use std::os::unix::fs::PermissionsExt;

    let workflow: Value =
        serde_yaml_ng::from_str(include_str!("../../.github/workflows/changelog-advisory.yml"))?;
    let pin = workflow.get("env").context("missing workflow pins")?;
    let archive = fs::read(archive_path.context("set CHANGIE_ARCHIVE")?)?;
    let checksum = pin
        .get("CHANGIE_LINUX_AMD64_SHA256")
        .and_then(Value::as_str)
        .context("missing archive pin")?;
    let mut actual = String::new();
    for byte in Sha256::digest(&archive) {
        write!(actual, "{byte:02x}")?;
    }
    ensure!(actual == checksum, "archive differs from the workflow pin");
    let bin = tempfile::tempdir()?;
    let installed = bin.path().join("changie");
    let mut tar = tar::Archive::new(GzDecoder::new(archive.as_slice()));
    for entry in tar.entries()? {
        let mut entry = entry?;
        if entry.path()?.as_ref() == Path::new("changie") && entry.header().entry_type().is_file() {
            entry.unpack(&installed)?;
            fs::set_permissions(&installed, fs::Permissions::from_mode(0o555))?;
            break;
        }
    }
    let version =
        pin.get("CHANGIE_VERSION").and_then(Value::as_str).context("missing version pin")?;
    let actual = success(Command::new(&installed).arg("--version").output()?)?;
    ensure!(actual.trim() == format!("changie version v{version}"), "{actual}");
    Ok(bin)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn unbound_or_unverified_archive_cannot_qualify() -> Result<()> {
    let missing = install_official_renderer(None).err().context("accepted an unbound tool")?;
    ensure!(missing.to_string().contains("set CHANGIE_ARCHIVE"), "{missing}");
    let wrong = tempfile::NamedTempFile::new()?;
    fs::write(wrong.path(), b"unverified archive")?;
    let mismatch = install_official_renderer(Some(wrong.path().as_os_str()))
        .err()
        .context("accepted an unverified tool")?;
    ensure!(mismatch.to_string().contains("archive differs from the workflow pin"), "{mismatch}");
    Ok(())
}

/// `oxfmt --check` wants one blank line around each heading and one final
/// newline. The batch text goes into the extension changelog it checks (#4347).
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn batch_is_markdown_the_extension_formatter_accepts(root: &Path, bin: &Path) -> Result<()> {
    let sample = fs::read_to_string(root.join(".changes/samples/product-example.yaml"))?;
    let second_kind = sample.replace("kind: Added", "kind: Fixed");
    ensure!(second_kind != sample, "the sample no longer has kind Added");
    let second = root.join(".changes/unreleased/second-kind.yaml");
    fs::write(&second, second_kind)?;
    let text = success(
        Command::new(bin.join("changie"))
            .args(["batch", "v9.8.7", "--project", "product", "--dry-run", "--keep"])
            .current_dir(root)
            .output()?,
    )?;
    fs::remove_file(second)?;

    ensure!(text.starts_with("## [9.8.7] - Unreleased\n\n### "), "{text}");
    ensure!(text.ends_with('\n') && !text.ends_with("\n\n"), "{text:?}");
    ensure!(!text.contains("\n\n\n"), "{text:?}");
    let lines: Vec<&str> = text.lines().collect();
    let headings: Vec<usize> =
        lines.iter().enumerate().filter(|(_, l)| l.starts_with('#')).map(|(i, _)| i).collect();
    ensure!(headings.len() == 4, "expected a version, a component and two kinds: {text}");
    for index in headings {
        let before = index.checked_sub(1).and_then(|i| lines.get(i));
        ensure!(before.is_none_or(|line| line.is_empty()), "no blank line before: {text}");
        ensure!(lines.get(index + 1) == Some(&""), "no blank line after: {text}");
    }
    Ok(())
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "issue #19198 requires CHANGIE_ARCHIVE from the pinned official Linux amd64 release"]
fn official_renderer_exercises_the_advisory_cli() -> Result<()> {
    let bin = install_official_renderer(std::env::var_os("CHANGIE_ARCHIVE").as_deref())?;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fixture(root)?;
    let self_test = || check(root, bin.path(), &["--self-test"]);
    let text = success(self_test()?)?;
    for project in ["product", "vscode"] {
        ensure!(
            text.contains(&format!(
                "sample render for `{project}` produced a PR-linked change line"
            )),
            "{text}"
        );
    }

    // Exercise the disposition route that previously passed only when Changie was absent.
    let text = success(check(root, bin.path(), &["--changed-files", "changed.txt"])?)?;
    ensure!(text.contains("`changie batch --project product --dry-run` rendered OK"), "{text}");

    batch_is_markdown_the_extension_formatter_accepts(root, bin.path())?;

    // A setup skip still exits 0. It must never count as a successful render.
    let header = root.join(".changes/header.tpl.md");
    let original_header = fs::read(&header)?;
    fs::remove_file(&header)?;
    let text = success(self_test()?)?;
    ensure!(
        text.contains("temp workspace setup failed") && !text.contains("sample render for"),
        "{text}"
    );

    fs::write(header, original_header)?;
    let config = root.join(".changie.yaml");
    let mut invalid: Value = serde_yaml_ng::from_slice(&fs::read(&config)?)?;
    let mut missing_path = invalid.clone();
    let product = missing_path
        .get_mut("projects")
        .and_then(Value::as_sequence_mut)
        .context("fixture projects")?
        .iter_mut()
        .find(|p| p.get("key").and_then(Value::as_str) == Some("product"))
        .context("product project")?;
    product.as_mapping_mut().context("product mapping")?.remove("changelog");
    fs::write(&config, serde_yaml_ng::to_string(&missing_path)?)?;
    let error = check_history_paths(root).err().context("missing public output was accepted")?;
    ensure!(error.to_string().contains("expected product changelog path CHANGELOG.md"), "{error}");

    let instrument_failure = |expected: &str| -> Result<()> {
        let output = self_test()?;
        ensure!(
            output.status.code() == Some(2)
                && String::from_utf8_lossy(&output.stderr).contains(expected),
            "expected an instrument error containing {expected}, got {output:?}"
        );
        Ok(())
    };

    // The validator accepts this path, but Changie cannot open its input directory.
    let mut missing_input = invalid.clone();
    *missing_input.get_mut("changesDir").context("fixture changesDir")? = "missing-dir".into();
    fs::write(&config, serde_yaml_ng::to_string(&missing_input)?)?;
    instrument_failure("missing-dir/unreleased")?;

    *invalid.get_mut("changeFormat").context("fixture changeFormat")? =
        "{{.MissingProperty}}".into();
    fs::write(&config, serde_yaml_ng::to_string(&invalid)?)?;
    instrument_failure("MissingProperty")?;

    fs::write(config, "projects: [")?;
    instrument_failure(".changie.yaml")
}
