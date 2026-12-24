//! Ordinary doctor must not resolve or execute retired external Critic (#9068).
//!
//! Exercise the exact public Cargo binary with an isolated PATH, executable
//! recorder controls, and a retained formatter probe. This is Unix CLI proof;
//! native Windows and installed-artifact qualification remain separate.
#![cfg(unix)]
#![deny(clippy::map_err_ignore)]

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tempfile::TempDir;

const FORMATTER_VERSION: &str = "perltidy fixture 1.0";
const RETIRED_CRITIC_LINE: &str =
    "perlcritic: retired; native Critic does not require an external executable";

struct Recorder {
    executable: PathBuf,
    marker: PathBuf,
}

impl Recorder {
    fn new(bin: &Path, name: &str, version: &str, exit_code: i32) -> Result<Self> {
        let executable = bin.join(name);
        let marker = bin.join(format!("{name}.invocations"));
        let quoted_marker = format!(
            "'{}'",
            marker.to_str().context("recorder marker is not UTF-8")?.replace('\'', "'\\''")
        );
        // Embed the marker path: child environment sanitization must not hide
        // an invocation. A parallel fork can inherit a writable descriptor even
        // if we close and rename the file before executing it (ETXTBSY), so only
        // the writer child opens the staged inode, and it exits first (#19735).
        let scratch = bin.join(format!("{name}.write"));
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {quoted_marker}\n\
             printf '%s\\n' '{version}'\nexit {exit_code}\n"
        );
        let writer = Command::new("/bin/sh")
            .args(["-c", r#"printf '%s' "$1" > "$2""#, "write-tool-recorder"])
            .arg(script)
            .arg(&scratch)
            .output()
            .context("start tool recorder writer")?;
        ensure!(
            writer.status.success(),
            "tool recorder writer exited {}: {}",
            writer.status,
            String::from_utf8_lossy(&writer.stderr)
        );
        fs::set_permissions(&scratch, fs::Permissions::from_mode(0o755))?;
        fs::rename(&scratch, &executable)?;

        // A missing interpreter, noexec mount, or nonfunctional recorder is an
        // instrument failure, never evidence of the product's non-execution.
        let output = Command::new(&executable)
            .arg("--recorder-control")
            .env("PATH", bin)
            .stdin(Stdio::null())
            .output()
            .context("execute recorder positive control")?;
        ensure!(output.status.code() == Some(exit_code), "{name} control: {}", output.status);
        ensure!(
            fs::read_to_string(&marker)? == "--recorder-control\n",
            "{name} did not record its independent positive control"
        );
        ensure!(output.stdout == format!("{version}\n").as_bytes(), "{name} control output");
        ensure!(output.stderr.is_empty(), "{name} control wrote unexpected stderr");
        fs::remove_file(&marker)?;
        Ok(Self { executable, marker })
    }
}

fn ensure_not_invoked(marker: &Path, label: &str) -> Result<()> {
    match fs::read_to_string(marker) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(invocations) => bail!("ordinary doctor invoked {label}: {invocations:?}"),
        Err(error) => Err(error).with_context(|| format!("inspect {label} invocation marker")),
    }
}

struct DoctorFixture {
    _directory: TempDir,
    bin: PathBuf,
    project: PathBuf,
    home: PathBuf,
    formatter: Recorder,
    critic_marker: PathBuf,
}

impl DoctorFixture {
    fn new() -> Result<Self> {
        let directory = tempfile::tempdir().context("create doctor fixture")?;
        // Spaces and a quote exercise the recorder's embedded-path quoting.
        let bin = directory.path().join("tool path's bin");
        let project = directory.path().join("project");
        let home = directory.path().join("home");
        fs::create_dir(&bin)?;
        fs::create_dir(&project)?;
        fs::create_dir(&home)?;
        let formatter = Recorder::new(&bin, "perltidy", FORMATTER_VERSION, 0)?;
        let critic_marker = bin.join("perlcritic.invocations");
        ensure!(!bin.join("perlcritic").try_exists()?, "absent fixture contains perlcritic");
        Ok(Self { _directory: directory, bin, project, home, formatter, critic_marker })
    }

    fn run_doctor(&self, json: bool) -> Result<String> {
        ensure_not_invoked(&self.critic_marker, "perlcritic before this invocation")?;
        ensure_not_invoked(&self.formatter.marker, "perltidy before this invocation")?;
        let mut command = Command::new(env!("CARGO_BIN_EXE_perllsp"));
        command
            .arg("--doctor")
            .arg(&self.project)
            .current_dir(&self.project)
            .env("PATH", &self.bin)
            .env("HOME", &self.home)
            .env_remove("PERLBREW_PERL")
            .env_remove("PERLBREW_ROOT")
            .env_remove("PLENV_VERSION")
            .env_remove("PLENV_ROOT")
            .env_remove("PERL5LIB")
            .env_remove("PERL_LSP_TIMING")
            .env_remove("PERL_LSP_LOG")
            .env_remove("RUST_LOG")
            .stdin(Stdio::null());
        if json {
            command.arg("--json");
        }
        let output = command.output().context("execute public perllsp --doctor")?;

        // Observe settled process effects before report assertions, so the
        // old behavior fails for the forbidden spawn even if its text differs.
        ensure_not_invoked(&self.critic_marker, "external perlcritic")?;
        ensure!(
            fs::read_to_string(&self.formatter.marker)? == "--version\n",
            "doctor must still execute the formatter version probe"
        );
        fs::remove_file(&self.formatter.marker)?;
        ensure!(
            output.status.success(),
            "doctor exited {}; stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        ensure!(output.stderr.is_empty(), "doctor wrote unexpected stderr");
        String::from_utf8(output.stdout).context("doctor output is not UTF-8")
    }
}

fn check_doctor(json: bool, critic_exit_code: Option<i32>) -> Result<()> {
    let fixture = DoctorFixture::new()?;
    let absent = fixture.run_doctor(json)?;
    if let Some(exit_code) = critic_exit_code {
        let critic =
            Recorder::new(&fixture.bin, "perlcritic", "external critic fixture", exit_code)?;
        ensure!(critic.executable.is_file(), "present fixture lost its executable");
        let present = fixture.run_doctor(json)?;
        ensure!(present == absent, "external Critic presence changed the ordinary doctor report");
    }

    if json {
        let report: Value = serde_json::from_str(&absent).context("parse doctor JSON")?;
        // Compare the complete object. Indexing a missing JSON key as null
        // would let an incompatible deletion of the retained row pass.
        let retired = json!({
            "binary": null,
            "source": "retired",
            "version": null,
            "error": null,
        });
        ensure!(
            report.get("perlcritic") == Some(&retired),
            "doctor must retain the explicit retired/null Critic row: {report}"
        );
        ensure!(
            report["perltidy"]["version"] == FORMATTER_VERSION,
            "doctor lost the formatter version: {report}"
        );
    } else {
        ensure!(
            absent.lines().any(|line| line == RETIRED_CRITIC_LINE),
            "doctor must explain that external Critic is retired: {absent}"
        );
        ensure!(
            !absent.contains("Install perlcritic") && !absent.contains("cpanm Perl::Critic"),
            "doctor must not recommend the retired external tool: {absent}"
        );
        ensure!(
            absent
                .lines()
                .any(|line| line.starts_with("perltidy: ") && line.contains(FORMATTER_VERSION)),
            "doctor lost the formatter version: {absent}"
        );
    }
    Ok(())
}

#[test]
fn doctor_human_retires_absent_external_critic() -> Result<()> {
    check_doctor(false, None)
}

#[test]
fn doctor_json_retires_absent_external_critic() -> Result<()> {
    check_doctor(true, None)
}

#[test]
fn doctor_human_ignores_successful_external_critic() -> Result<()> {
    check_doctor(false, Some(0))
}

#[test]
fn doctor_json_ignores_successful_external_critic() -> Result<()> {
    check_doctor(true, Some(0))
}

#[test]
fn doctor_human_ignores_failing_external_critic() -> Result<()> {
    check_doctor(false, Some(73))
}

#[test]
fn doctor_json_ignores_failing_external_critic() -> Result<()> {
    check_doctor(true, Some(73))
}
