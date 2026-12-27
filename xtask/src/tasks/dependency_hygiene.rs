//! Dependency hygiene analysis for the perl-lsp workspace.
//!
//! Authority: issue #9364.
//!
//! Separates Cargo dependency-unused analysis from Rust source/item liveness.
//! Uses **cargo-machete** as the V1 primary instrument. cargo-udeps is removed
//! from the active hygiene path per #9364; a future PR may re-add it as a
//! scheduled advisory instrument with a discriminating fixture.
//!
//! ## Outcome vocabulary
//! - `SUCCESS`        — instrument ran cleanly, no findings
//! - `POLICY_FINDING` — one or more unused dependencies detected
//! - `NOT_PROVEN`     — instrument absent, crashed, or produced unreadable output
//! - `NOT_APPLICABLE` — reserved: scope selector excluded all targets
//!
//! ## Failure contract
//! A missing executable, unexpected exit code, or unreadable/malformed output
//! yields `NOT_PROVEN` — never zero findings. `check` and `report` never
//! install tools as a side effect.
//!
//! ## Accepted output format
//! The active command uses cargo-machete's structured `--json` output. The
//! parser accepts the documented `{}` clean result and the documented
//! `crates` result shape only; all other successful output is `NOT_PROVEN`.
//!
//! ## Proof scope
//! Unit tests cover probe classification, the shipped JSON parser, and finding
//! metadata. They do not claim to exercise filesystem write failures,
//! target/feature-specific Cargo retention, stale exception matching, legacy
//! udeps arbitration, or check/report installation side effects; those require
//! integration or hosted proof.

use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;

use chrono::Utc;
use color_eyre::eyre::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

// ─── Constants ────────────────────────────────────────────────────────────────

pub const SCHEMA_VERSION: &str = "dependency_hygiene.v1";
const INSTRUMENT_NAME: &str = "cargo-machete";
const FINDING_CODE_UNUSED_DEP: &str = "UNUSED_DEP";
const COMMAND_IDENTITY: &str = "cargo machete --json --skip-target-dir";
const OUTPUT_SUBDIR: &str = "target/dependency-hygiene";
const NATIVE_OUTPUT_FILENAME: &str = "machete-output.txt";
const REPORT_FILENAME: &str = "report.json";

// ─── Public types ─────────────────────────────────────────────────────────────

/// Subcommands for `cargo xtask dependency-hygiene`.
#[derive(Clone, Debug, clap::ValueEnum)]
pub enum DependencyHygieneMode {
    /// Fail closed on any policy finding (default).
    Check,
    /// Write a machine-readable JSON report; always exits 0.
    Report,
}

/// Typed outcome for a dependency hygiene run.
///
/// Serializes as the repository contract vocabulary:
/// `SUCCESS` | `POLICY_FINDING` | `NOT_PROVEN` | `NOT_APPLICABLE`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DependencyHygieneOutcome {
    /// Instrument ran cleanly; no findings.
    Success,
    /// Instrument ran cleanly; one or more unused dependencies found.
    PolicyFinding,
    /// Instrument unavailable, crashed, or produced unreadable output.
    NotProven,
    /// Reserved: scope selector excluded all targets.
    NotApplicable,
}

impl std::fmt::Display for DependencyHygieneOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Success => write!(f, "SUCCESS"),
            Self::PolicyFinding => write!(f, "POLICY_FINDING"),
            Self::NotProven => write!(f, "NOT_PROVEN"),
            Self::NotApplicable => write!(f, "NOT_APPLICABLE"),
        }
    }
}

/// One item-level finding from the primary instrument.
///
/// Carries all identity fields required for de-duplication, triage, and
/// exception matching. `native_output_ref` points to the saved raw output
/// for diagnostic use.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DependencyFinding {
    /// Name of the crate whose Cargo.toml declares the dependency.
    pub crate_name: String,
    /// Path to the declaring Cargo.toml (workspace-relative when possible).
    pub manifest_path: String,
    /// Name of the unused dependency as declared in Cargo.toml.
    pub dep_name: String,
    /// Dependency section ([dependencies] / [dev-dependencies] / [build-dependencies]),
    /// when derivable from instrument output. `None` for cargo-machete JSON,
    /// which does not expose this context.
    pub dep_section: Option<String>,
    /// Instrument that produced this finding.
    pub instrument: String,
    /// Version string of the instrument, when obtainable.
    pub instrument_version: Option<String>,
    /// Exact argv used; records the reproducibility identity.
    pub command_identity: String,
    /// Normalized finding code.
    pub finding_code: String,
    /// Path to the saved native output file for human diagnosis.
    pub native_output_ref: String,
    /// Known instrument limitations affecting this finding class.
    pub limitations: Vec<String>,
}

/// Remove any native output left by a previous run.
///
/// A run that never produced native output must not leave an earlier run's
/// file behind: a consumer reading a current timestamp would otherwise follow
/// `native_output_ref`-shaped paths to evidence from a different run.
fn clear_stale_native_output(root: &Path) {
    let stale = root.join(OUTPUT_SUBDIR).join(NATIVE_OUTPUT_FILENAME);
    if let Err(error) = fs::remove_file(&stale)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("[WARN] could not remove stale native output {}: {error}", stale.display());
    }
}

/// Configuration for the dependency-hygiene task.
pub struct DependencyHygieneConfig {
    pub mode: DependencyHygieneMode,
}

/// Complete result of one dependency hygiene run.
///
/// Field shape mirrors `.ci/receipts/schemas/dependency-hygiene.schema.json`.
#[derive(Debug, Serialize, Deserialize)]
pub struct DependencyHygieneResult {
    pub schema_version: String,
    pub timestamp: String,
    pub outcome: DependencyHygieneOutcome,
    /// Populated when outcome is NOT_PROVEN or NOT_APPLICABLE.
    pub outcome_detail: Option<String>,
    pub findings: Vec<DependencyFinding>,
    pub instrument_version: Option<String>,
    /// Path to this run's saved native output. `None` when the instrument
    /// produced no native output, so the field never points at an earlier run.
    pub native_output_ref: Option<String>,
    pub command_identity: String,
}

// ─── Public entry point ───────────────────────────────────────────────────────

/// Entry point called from `xtask` main dispatch.
pub fn run(config: DependencyHygieneConfig) -> Result<()> {
    let root = crate::utils::project_root()?;
    std::env::set_current_dir(&root).context("Failed to change to project root")?;

    println!("[INFO] cargo xtask dependency-hygiene (authority: #9364)");
    println!("[INFO] Primary instrument: {INSTRUMENT_NAME}");
    println!("[INFO] Mode: {:?}", config.mode);
    println!();

    let result = gather_findings(&root);

    println!("[INFO] Outcome: {}", result.outcome);
    if let Some(ref detail) = result.outcome_detail {
        println!("[INFO] Detail: {detail}");
    }
    println!("[INFO] Findings: {}", result.findings.len());
    println!();

    match config.mode {
        DependencyHygieneMode::Check => run_check(result),
        DependencyHygieneMode::Report => run_report(&root, result),
    }
}

// ─── Internal: gather findings ────────────────────────────────────────────────

fn gather_findings(root: &Path) -> DependencyHygieneResult {
    // 1. Probe cargo-machete; fail-closed on absence or probe error.
    let version = match probe_machete_version() {
        ProbeOutcome::Available(v) => v,
        ProbeOutcome::NotInstalled(msg) => {
            return not_proven(root, format!("cargo-machete not installed: {msg}"), None);
        }
        ProbeOutcome::MalformedOutput(msg) => {
            return not_proven(
                root,
                format!("cargo-machete installed but probe returned unexpected output: {msg}"),
                None,
            );
        }
        ProbeOutcome::ProbeFailed(msg) => {
            return not_proven(root, format!("cargo-machete probe failed: {msg}"), None);
        }
    };

    // 2. Ensure output directory exists.
    let output_dir = root.join(OUTPUT_SUBDIR);
    if let Err(e) = fs::create_dir_all(&output_dir) {
        return not_proven(
            root,
            format!("cannot create output directory {}: {e}", output_dir.display()),
            Some(version),
        );
    }

    // 3. Record the command identity.
    let command_identity = COMMAND_IDENTITY.to_string();
    let native_path = output_dir.join(NATIVE_OUTPUT_FILENAME);
    let native_ref = native_path.to_string_lossy().into_owned();

    // 4. Run cargo-machete. Never install tools as a side effect.
    let output = match Command::new("cargo")
        .args(["machete", "--json", "--skip-target-dir"])
        .current_dir(root)
        .output()
    {
        Err(e) => {
            return not_proven(
                root,
                format!("failed to execute `{command_identity}`: {e}"),
                Some(version),
            );
        }
        Ok(o) => o,
    };

    // 5. Save native output unconditionally for diagnosis.
    let combined = format!(
        "--- stdout ---\n{}\n--- stderr ---\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    if let Err(e) = fs::write(&native_path, &combined) {
        return not_proven(
            root,
            format!("cannot write native output to {}: {e}", native_path.display()),
            Some(version),
        );
    }

    // 6. Validate exit code.
    //    cargo-machete contract: 0 = clean, 1 = found unused deps, other = error.
    let exit_code = output.status.code();
    match exit_code {
        Some(0) | Some(1) => {} // expected exit codes
        other => {
            return DependencyHygieneResult {
                schema_version: SCHEMA_VERSION.to_owned(),
                timestamp: Utc::now().to_rfc3339(),
                outcome: DependencyHygieneOutcome::NotProven,
                outcome_detail: Some(format!(
                    "cargo-machete exited with unexpected code {other:?}; \
                     native output saved to {native_ref}"
                )),
                findings: vec![],
                instrument_version: Some(version),
                native_output_ref: Some(native_ref),
                command_identity,
            };
        }
    }

    // 7. Parse structured stdout and require an output shape that matches the
    // selected cargo-machete contract. Stderr is retained above but is not
    // parsed as data because diagnostics are not the JSON result.
    let findings = match classify_machete_output(
        exit_code,
        &String::from_utf8_lossy(&output.stdout),
        &native_ref,
        &version,
        &command_identity,
    ) {
        Ok(f) => f,
        Err(parse_err) => {
            return DependencyHygieneResult {
                schema_version: SCHEMA_VERSION.to_owned(),
                timestamp: Utc::now().to_rfc3339(),
                outcome: DependencyHygieneOutcome::NotProven,
                outcome_detail: Some(format!(
                    "failed to parse cargo-machete output: {parse_err}; \
                 native output saved to {native_ref}"
                )),
                findings: vec![],
                instrument_version: Some(version),
                native_output_ref: Some(native_ref),
                command_identity,
            };
        }
    };

    // 8. `classify_machete_output` owns the exit-1/no-findings invariant and
    //    has already rejected that case as a parse error above.
    let outcome = if findings.is_empty() {
        DependencyHygieneOutcome::Success
    } else {
        DependencyHygieneOutcome::PolicyFinding
    };

    DependencyHygieneResult {
        schema_version: SCHEMA_VERSION.to_owned(),
        timestamp: Utc::now().to_rfc3339(),
        outcome,
        outcome_detail: None,
        findings,
        instrument_version: Some(version),
        native_output_ref: Some(native_ref),
        command_identity,
    }
}

/// Construct a NOT_PROVEN result for a run that produced no native output.
///
/// Any native output left by an earlier run is removed first, and
/// `native_output_ref` is `None`, so the result cannot attribute a previous
/// run's evidence to this one.
fn not_proven(root: &Path, reason: String, version: Option<String>) -> DependencyHygieneResult {
    clear_stale_native_output(root);
    DependencyHygieneResult {
        schema_version: SCHEMA_VERSION.to_owned(),
        timestamp: Utc::now().to_rfc3339(),
        outcome: DependencyHygieneOutcome::NotProven,
        outcome_detail: Some(reason),
        findings: vec![],
        instrument_version: version,
        native_output_ref: None,
        command_identity: COMMAND_IDENTITY.to_string(),
    }
}

// ─── Mode dispatch ────────────────────────────────────────────────────────────

fn run_check(result: DependencyHygieneResult) -> Result<()> {
    for finding in &result.findings {
        println!(
            "[FINDING] {}: unused dependency `{}` in {}",
            finding.crate_name, finding.dep_name, finding.manifest_path,
        );
    }

    match result.outcome {
        DependencyHygieneOutcome::Success => {
            println!("[SUCCESS] dependency-hygiene: no unused dependencies found");
            Ok(())
        }
        DependencyHygieneOutcome::PolicyFinding => {
            println!(
                "[FAIL] dependency-hygiene: {} unused dependency finding(s); \
                 fix or add a scoped exception with owner and reason",
                result.findings.len()
            );
            bail!("dependency-hygiene: POLICY_FINDING")
        }
        DependencyHygieneOutcome::NotProven => {
            let detail = result.outcome_detail.as_deref().unwrap_or("(no detail)");
            bail!("dependency-hygiene: NOT_PROVEN — {detail}")
        }
        DependencyHygieneOutcome::NotApplicable => {
            println!("[INFO] dependency-hygiene: NOT_APPLICABLE — no targets in scope");
            Ok(())
        }
    }
}

fn run_report(root: &Path, result: DependencyHygieneResult) -> Result<()> {
    let output_dir = root.join(OUTPUT_SUBDIR);
    fs::create_dir_all(&output_dir).context("Failed to create output directory for report")?;

    let report_path = output_dir.join(REPORT_FILENAME);
    let json =
        serde_json::to_string_pretty(&result).context("Failed to serialize hygiene result")?;
    fs::write(&report_path, &json)
        .with_context(|| format!("Failed to write report to {}", report_path.display()))?;

    println!("[INFO] Report: {}", report_path.display());
    println!("{json}");
    Ok(())
}

// ─── cargo-machete probe ──────────────────────────────────────────────────────

/// Result of probing for cargo-machete availability.
#[derive(Debug, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// cargo-machete is available; version string captured.
    Available(String),
    /// cargo is on PATH but the machete subcommand is not registered.
    NotInstalled(String),
    /// Instrument is present but probe output is not a version line (e.g. analysis banner).
    MalformedOutput(String),
    /// Probe command could not be executed (spawn failure or unexpected error).
    ProbeFailed(String),
}

const MACHETE_INSTALL_HINT: &str = "install with: cargo install cargo-machete --locked";

/// Probe for cargo-machete: prefer the standalone binary, then fall back to the cargo subcommand.
pub fn probe_machete_version() -> ProbeOutcome {
    probe_machete_version_with("cargo-machete", "cargo")
}

fn probe_machete_version_with(standalone: &str, cargo: &str) -> ProbeOutcome {
    match probe_machete_binary(standalone) {
        ProbeOutcome::NotInstalled(_) => probe_machete_with_cargo(cargo),
        other => other,
    }
}

/// Probe by running `{binary} --version` (direct cargo-machete invocation).
///
/// Public for unit testing with a fake instrument binary.
pub fn probe_machete_binary(binary: &str) -> ProbeOutcome {
    let output = match Command::new(binary).arg("--version").output() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return ProbeOutcome::NotInstalled(MACHETE_INSTALL_HINT.to_string());
        }
        Err(e) => {
            return ProbeOutcome::ProbeFailed(format!("spawn of `{binary}` failed: {e}"));
        }
        Ok(o) => o,
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    classify_probe_output(output.status.code(), stdout.trim(), stderr.trim())
}

/// Probe using an explicit cargo binary path and the `machete --version` subcommand shape.
///
/// Public for unit testing with an alternative (or non-existent) binary.
pub fn probe_machete_with_cargo(cargo: &str) -> ProbeOutcome {
    let output = match Command::new(cargo).args(["machete", "--version"]).output() {
        Err(e) => return ProbeOutcome::ProbeFailed(format!("spawn of `{cargo}` failed: {e}")),
        Ok(o) => o,
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    classify_probe_output(output.status.code(), stdout.trim(), stderr.trim())
}

/// True when stdout looks like a `--version` line, not cargo-machete's analysis banner.
pub fn is_version_shaped_probe_stdout(stdout: &str) -> bool {
    let line = stdout.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        return false;
    }
    if line.contains("Analyzing dependencies") || line.contains("Done!") {
        return false;
    }
    let token = line.split_whitespace().last().unwrap_or(line);
    token.chars().next().is_some_and(|c| c.is_ascii_digit())
        && token.chars().all(|c| c.is_ascii_digit() || c == '.')
}

/// Classify a probe exit code + captured output into a `ProbeOutcome`.
///
/// Public for unit testing with crafted inputs.
pub fn classify_probe_output(exit_code: Option<i32>, stdout: &str, stderr: &str) -> ProbeOutcome {
    if exit_code == Some(0) {
        if is_version_shaped_probe_stdout(stdout) {
            return ProbeOutcome::Available(
                stdout.lines().next().unwrap_or(stdout).trim().to_string(),
            );
        }
        let detail =
            if stdout.is_empty() { "empty stdout".to_string() } else { stdout.to_string() };
        return ProbeOutcome::MalformedOutput(detail);
    }

    // cargo returns exit 101 with "no such command" on missing subcommands.
    if stderr.contains("no such command")
        || stderr.contains("no such subcommand")
        || stderr.contains("Unknown command")
    {
        return ProbeOutcome::NotInstalled(MACHETE_INSTALL_HINT.to_string());
    }

    if looks_like_machete_analysis_banner(stdout, stderr) {
        return ProbeOutcome::MalformedOutput(combined_probe_output(stdout, stderr));
    }

    ProbeOutcome::ProbeFailed(combined_probe_output(stdout, stderr))
}

fn looks_like_machete_analysis_banner(stdout: &str, stderr: &str) -> bool {
    stdout.contains("Analyzing dependencies") || stderr.contains("Analyzing dependencies")
}

fn combined_probe_output(stdout: &str, stderr: &str) -> String {
    match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout.to_string(),
        (true, false) => stderr.to_string(),
        (false, false) => format!("{stdout}; {stderr}"),
    }
}

// ─── Structured cargo-machete output ─────────────────────────────────────────

/// One crate entry from cargo-machete's documented JSON output.
#[derive(Debug, Deserialize)]
struct MacheteJsonCrate {
    package_name: String,
    manifest_path: String,
    unused: Vec<String>,
    ignored_used: Vec<String>,
}

/// Parse and classify cargo-machete's documented JSON result.
///
/// The current tool emits `{}` for a clean run and a `crates` array when it
/// has results. `ignored_used` is accepted and deliberately does not create a
/// finding: it is tool-native suppression metadata, not an unused dependency.
/// The parser rejects every other top-level shape so an exit-0 diagnostic or
/// future incompatible format cannot become `SUCCESS` with zero findings.
pub fn classify_machete_output(
    exit_code: Option<i32>,
    stdout: &str,
    native_ref: &str,
    instrument_version: &str,
    command_identity: &str,
) -> Result<Vec<DependencyFinding>, String> {
    let value: serde_json::Value = serde_json::from_str(stdout)
        .map_err(|error| format!("cargo-machete JSON is malformed: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "cargo-machete JSON result is not an object".to_string())?;

    if object.is_empty() {
        return Ok(Vec::new());
    }

    if object.len() != 1 || !object.contains_key("crates") {
        return Err("cargo-machete JSON result must be {} or contain only crates".to_string());
    }

    let crates_value = object
        .get("crates")
        .ok_or_else(|| "cargo-machete JSON result is missing crates".to_string())?;
    if !crates_value.is_array() {
        return Err("cargo-machete JSON crates must be an array".to_string());
    }

    let crates: Vec<MacheteJsonCrate> = serde_json::from_value(crates_value.clone())
        .map_err(|error| format!("cargo-machete JSON crate entry is malformed: {error}"))?;

    let mut findings = Vec::new();
    for crate_result in crates {
        if crate_result.package_name.trim().is_empty() {
            return Err("cargo-machete JSON package_name must not be empty".to_string());
        }
        if crate_result.manifest_path.trim().is_empty() {
            return Err("cargo-machete JSON manifest_path must not be empty".to_string());
        }
        for dependency in crate_result.ignored_used.iter().chain(&crate_result.unused) {
            if !is_valid_dep_name(dependency) {
                return Err(format!(
                    "cargo-machete JSON contains invalid dependency name `{dependency}`"
                ));
            }
        }

        for dependency in crate_result.unused {
            findings.push(DependencyFinding {
                crate_name: crate_result.package_name.clone(),
                manifest_path: crate_result.manifest_path.clone(),
                dep_name: dependency,
                dep_section: None,
                instrument: INSTRUMENT_NAME.to_string(),
                instrument_version: Some(instrument_version.to_string()),
                command_identity: command_identity.to_string(),
                finding_code: FINDING_CODE_UNUSED_DEP.to_string(),
                native_output_ref: native_ref.to_string(),
                limitations: standard_limitations(),
            });
        }
    }

    if exit_code == Some(1) && findings.is_empty() {
        return Err("cargo-machete exited 1 without unused dependencies".to_string());
    }

    Ok(findings)
}

/// Standard limitation strings for cargo-machete findings.
fn standard_limitations() -> Vec<String> {
    vec![
        "cargo-machete may flag dependencies used only in proc-macros or build scripts".to_string(),
        "cargo-machete JSON does not expose dependency section or target/feature context"
            .to_string(),
    ]
}

/// Return `true` if the string looks like a valid Cargo dependency name.
///
/// Cargo dep names consist of alphanumeric characters, hyphens, and
/// underscores only.
///
/// Public for unit testing.
pub fn is_valid_dep_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_')
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use perl_tdd_support::{must_err_with, must_some_with, must_with};

    const REAL_MACHETE_OUTPUT: &str =
        include_str!("../../tests/fixtures/dependency-hygiene/machete-findings.json");
    const MALFORMED_MACHETE_OUTPUT: &str =
        include_str!("../../tests/fixtures/dependency-hygiene/machete-malformed.json");
    const MISSING_UNUSED_MACHETE_OUTPUT: &str =
        include_str!("../../tests/fixtures/dependency-hygiene/machete-missing-unused.json");
    const MISSING_IGNORED_USED_MACHETE_OUTPUT: &str =
        include_str!("../../tests/fixtures/dependency-hygiene/machete-missing-ignored-used.json");
    const MACHETE_NATIVE_REF: &str = "target/machete-output.txt";
    const MACHETE_VERSION: &str = "cargo-machete 0.9.2";

    #[track_caller]
    fn serialize_outcome(outcome: &DependencyHygieneOutcome) -> String {
        must_with(serde_json::to_string(outcome), "serialize outcome")
    }

    #[track_caller]
    fn deserialize_outcome(json: &str) -> DependencyHygieneOutcome {
        must_with(serde_json::from_str(json), "deserialize outcome")
    }

    #[track_caller]
    fn classify_documented_json(exit_code: Option<i32>, stdout: &str) -> Vec<DependencyFinding> {
        must_with(
            classify_machete_output(
                exit_code,
                stdout,
                MACHETE_NATIVE_REF,
                MACHETE_VERSION,
                COMMAND_IDENTITY,
            ),
            "documented cargo-machete JSON should parse",
        )
    }

    #[track_caller]
    fn classify_documented_clean_json(stdout: &str) -> Vec<DependencyFinding> {
        must_with(
            classify_machete_output(
                Some(0),
                stdout,
                MACHETE_NATIVE_REF,
                MACHETE_VERSION,
                COMMAND_IDENTITY,
            ),
            "documented clean JSON should parse",
        )
    }

    #[track_caller]
    fn classify_closed(exit_code: Option<i32>, stdout: &str, context: &'static str) -> String {
        must_err_with(
            classify_machete_output(
                exit_code,
                stdout,
                MACHETE_NATIVE_REF,
                MACHETE_VERSION,
                COMMAND_IDENTITY,
            ),
            context,
        )
    }

    #[track_caller]
    fn first_finding(findings: &[DependencyFinding]) -> &DependencyFinding {
        must_some_with(findings.first(), "fixture finding")
    }

    // ── Outcome display ───────────────────────────────────────────────────────

    #[test]
    fn test_outcome_display_success() {
        assert_eq!(DependencyHygieneOutcome::Success.to_string(), "SUCCESS");
    }

    #[test]
    fn test_outcome_display_policy_finding() {
        assert_eq!(DependencyHygieneOutcome::PolicyFinding.to_string(), "POLICY_FINDING");
    }

    #[test]
    fn test_outcome_display_not_proven() {
        assert_eq!(DependencyHygieneOutcome::NotProven.to_string(), "NOT_PROVEN");
    }

    #[test]
    fn test_outcome_display_not_applicable() {
        assert_eq!(DependencyHygieneOutcome::NotApplicable.to_string(), "NOT_APPLICABLE");
    }

    fn sample_hygiene_result() -> DependencyHygieneResult {
        DependencyHygieneResult {
            schema_version: SCHEMA_VERSION.to_owned(),
            timestamp: "2026-11-02T12:00:00+00:00".to_owned(),
            outcome: DependencyHygieneOutcome::Success,
            outcome_detail: None,
            findings: vec![],
            instrument_version: Some(MACHETE_VERSION.to_owned()),
            native_output_ref: Some(MACHETE_NATIVE_REF.to_owned()),
            command_identity: COMMAND_IDENTITY.to_owned(),
        }
    }

    #[test]
    fn schema_version_is_project_wide_string_field() {
        const EXPECTED: &str = "dependency_hygiene.v1";
        let result = sample_hygiene_result();
        assert_eq!(result.schema_version, EXPECTED);

        let rendered = must_with(serde_json::to_value(&result), "serialize hygiene result");
        let object = rendered.as_object().expect("hygiene result is a JSON object");
        assert_eq!(
            object.get("schema_version").and_then(serde_json::Value::as_str),
            Some(EXPECTED),
            "serialized report must expose schema_version as a string for project-wide consumers",
        );
        assert!(
            object.get("schema_version").and_then(serde_json::Value::as_u64).is_none(),
            "schema_version must not serialize as a JSON number (legacy u32 drift)",
        );
    }

    #[test]
    fn deserialize_rejects_legacy_numeric_schema_version() {
        let legacy = format!(
            r#"{{
                "schema_version": 1,
                "timestamp": "2026-11-02T12:00:00+00:00",
                "outcome": "SUCCESS",
                "outcome_detail": null,
                "findings": [],
                "instrument_version": null,
                "native_output_ref": null,
                "command_identity": "{COMMAND_IDENTITY}"
            }}"#
        );
        let parsed = serde_json::from_str::<DependencyHygieneResult>(&legacy);
        assert!(
            parsed.is_err(),
            "legacy numeric schema_version must not deserialize into String field (D1 / #15324)"
        );
    }

    // ── JSON serialization round-trip ─────────────────────────────────────────

    #[test]
    fn test_outcome_serializes_to_screaming_snake_case() {
        assert_eq!(serialize_outcome(&DependencyHygieneOutcome::Success), "\"SUCCESS\"");
        assert_eq!(
            serialize_outcome(&DependencyHygieneOutcome::PolicyFinding),
            "\"POLICY_FINDING\""
        );
        assert_eq!(serialize_outcome(&DependencyHygieneOutcome::NotProven), "\"NOT_PROVEN\"");
        assert_eq!(
            serialize_outcome(&DependencyHygieneOutcome::NotApplicable),
            "\"NOT_APPLICABLE\""
        );
    }

    #[test]
    fn test_outcome_round_trips_via_json() {
        for outcome in [
            DependencyHygieneOutcome::Success,
            DependencyHygieneOutcome::PolicyFinding,
            DependencyHygieneOutcome::NotProven,
            DependencyHygieneOutcome::NotApplicable,
        ] {
            let json = serialize_outcome(&outcome);
            let decoded = deserialize_outcome(&json);
            assert_eq!(outcome, decoded);
        }
    }

    // ── Probe classification — negative control #1: machete missing ───────────

    #[test]
    fn test_classify_probe_missing_tool_no_such_command() {
        let outcome = classify_probe_output(Some(101), "", "error: no such command: `machete`");
        assert_eq!(
            outcome,
            ProbeOutcome::NotInstalled(
                "install with: cargo install cargo-machete --locked".to_string()
            )
        );
    }

    #[test]
    fn test_classify_probe_missing_tool_no_such_subcommand() {
        let outcome = classify_probe_output(Some(101), "", "error: no such subcommand: `machete`");
        assert!(matches!(outcome, ProbeOutcome::NotInstalled(_)));
    }

    #[test]
    fn test_classify_probe_available() {
        let outcome = classify_probe_output(Some(0), "cargo-machete 0.7.0", "");
        assert_eq!(outcome, ProbeOutcome::Available("cargo-machete 0.7.0".to_string()));
    }

    #[test]
    fn test_classify_probe_available_empty_version() {
        let outcome = classify_probe_output(Some(0), "", "");
        assert!(matches!(outcome, ProbeOutcome::MalformedOutput(_)));
    }

    #[test]
    fn test_classify_probe_analysis_banner_exit_two_is_malformed_not_install_hint() {
        let stdout = "Analyzing dependencies of crates in machete,--version...";
        let outcome = classify_probe_output(Some(2), stdout, "");
        assert!(matches!(outcome, ProbeOutcome::MalformedOutput(_)));
        if let ProbeOutcome::MalformedOutput(msg) = outcome {
            assert!(!msg.contains("cargo install"));
        }
    }

    #[test]
    fn test_is_version_shaped_probe_stdout_rejects_banner() {
        assert!(!is_version_shaped_probe_stdout(
            "Analyzing dependencies of crates in machete,--version..."
        ));
        assert!(is_version_shaped_probe_stdout("0.9.2"));
        assert!(is_version_shaped_probe_stdout("cargo-machete 0.9.2"));
    }

    #[test]
    fn test_probe_machete_binary_with_fake_banner_script() {
        let dir =
            std::env::temp_dir().join(format!("dep-hygiene-fake-machete-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let script = dir.join("fake-cargo-machete");
        fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' 'Analyzing dependencies of crates in machete,--version...'\nexit 2\n",
        )
        .expect("write fake probe script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
                .expect("chmod fake probe script");
        }
        let outcome = probe_machete_binary(script.to_str().expect("utf8 path"));
        assert!(
            matches!(outcome, ProbeOutcome::MalformedOutput(_)),
            "fake banner probe must fail closed as malformed, got {outcome:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_probe_machete_version_uses_real_binary_when_installed() -> Result<()> {
        // The optional real-tool check must never ask the host Cargo for a
        // missing subcommand. Exercise that fallback separately below.
        match Command::new("cargo-machete").arg("--version").output() {
            Ok(_) => {
                let outcome = probe_machete_version();
                if !matches!(outcome, ProbeOutcome::Available(_)) {
                    bail!("expected Available when cargo-machete is on PATH, got {outcome:?}");
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let outcome = probe_machete_binary("cargo-machete");
                if outcome != ProbeOutcome::NotInstalled(MACHETE_INSTALL_HINT.to_owned()) {
                    bail!("missing standalone tool was incorrectly classified: {outcome:?}");
                }
            }
            Err(e) => return Err(e).context("check installed cargo-machete"),
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn missing_standalone_uses_only_the_machete_version_subcommand() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let standalone = dir.path().join("cargo-machete");
        let cargo = dir.path().join("cargo");
        fs::write(
            &cargo,
            "#!/bin/sh\n[ \"$#\" -eq 2 ] && [ \"$1\" = machete ] && [ \"$2\" = --version ] || exit 96\necho 'cargo-machete 0.9.2'\n",
        )?;
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o700))?;
        let probe = || -> Result<ProbeOutcome> {
            use color_eyre::eyre::ContextCompat;
            Ok(probe_machete_version_with(
                standalone.to_str().context("non-UTF-8 standalone path")?,
                cargo.to_str().context("non-UTF-8 fake Cargo path")?,
            ))
        };
        let fallback = probe()?;
        if fallback != ProbeOutcome::Available("cargo-machete 0.9.2".to_owned()) {
            bail!("missing standalone did not use the exact Cargo fallback: {fallback:?}");
        }

        // A bad instrument must stay visible even with a working fallback.
        fs::write(&standalone, "#!/bin/sh\necho 'Analyzing dependencies'\n")?;
        fs::set_permissions(&standalone, fs::Permissions::from_mode(0o700))?;
        let malformed = probe()?;
        if !matches!(malformed, ProbeOutcome::MalformedOutput(_)) {
            bail!("malformed standalone was masked: {malformed:?}");
        }
        Ok(())
    }

    #[test]
    fn test_classify_current_json_finding_fixture() {
        let findings = classify_documented_json(Some(1), REAL_MACHETE_OUTPUT);
        let finding = first_finding(&findings);

        assert_eq!(findings.len(), 1);
        assert_eq!(finding.crate_name, "fixture-crate");
        assert_eq!(finding.manifest_path, "crates/fixture-crate/Cargo.toml");
        assert_eq!(finding.dep_name, "unused-dependency");
        assert_eq!(finding.dep_section, None);
        assert_eq!(finding.command_identity, COMMAND_IDENTITY);
    }

    #[test]
    fn test_json_finding_has_required_metadata() {
        let findings = classify_documented_json(Some(1), REAL_MACHETE_OUTPUT);

        assert_eq!(findings.len(), 1, "fixture declares exactly one unused dependency");
        let finding = first_finding(&findings);
        assert!(!finding.crate_name.is_empty(), "crate_name must not be empty");
        assert!(!finding.manifest_path.is_empty(), "manifest_path must not be empty");
        assert!(!finding.dep_name.is_empty(), "dep_name must not be empty");
        assert!(!finding.instrument.is_empty(), "instrument must not be empty");
        assert_eq!(
            finding.instrument_version.as_deref(),
            Some("cargo-machete 0.9.2"),
            "finding must carry the probed instrument version"
        );
        assert!(!finding.command_identity.is_empty(), "command_identity must not be empty");
        assert_eq!(
            finding.finding_code, FINDING_CODE_UNUSED_DEP,
            "JSON unused entries must carry the unused-dependency finding code"
        );
        assert!(!finding.native_output_ref.is_empty(), "native_output_ref must not be empty");
        assert!(!finding.limitations.is_empty(), "limitations must be documented");
    }

    #[test]
    fn test_json_findings_document_false_positive_limitation() {
        let findings = classify_documented_json(Some(1), REAL_MACHETE_OUTPUT);

        assert_eq!(findings.len(), 1, "fixture declares exactly one unused dependency");
        assert!(
            first_finding(&findings)
                .limitations
                .iter()
                .any(|limitation| limitation.contains("proc-macro")
                    || limitation.contains("build script")),
            "limitations must document false-positive risk from macros/build scripts"
        );
    }

    #[test]
    fn test_json_findings_attribute_to_primary_instrument() {
        let findings = classify_documented_json(Some(1), REAL_MACHETE_OUTPUT);

        assert!(!findings.is_empty(), "fixture must produce at least one finding to attribute");
        for finding in &findings {
            assert_eq!(
                finding.instrument, INSTRUMENT_NAME,
                "all parsed findings must attribute to cargo-machete"
            );
        }
    }

    #[test]
    fn test_json_ignored_used_does_not_create_findings() {
        let stdout = r#"{"crates":[{"package_name":"fixture-crate",
            "manifest_path":"crates/fixture-crate/Cargo.toml",
            "unused":[],"ignored_used":["suppressed-dependency"]}]}"#;
        let findings = classify_documented_json(Some(0), stdout);

        assert!(
            findings.is_empty(),
            "ignored_used is tool-native suppression metadata, not an unused dependency"
        );
    }

    #[test]
    fn test_classify_current_json_clean_result() {
        let findings = classify_documented_clean_json("{}");

        assert!(findings.is_empty(), "documented clean `{{}}` result must yield no findings");
    }

    #[test]
    fn test_malformed_exit_zero_json_is_not_proven() {
        let _ = classify_closed(
            Some(0),
            MALFORMED_MACHETE_OUTPUT,
            "malformed exit-0 output must fail closed",
        );
    }

    #[test]
    fn test_missing_unused_field_is_not_proven() {
        let _ = classify_closed(
            Some(0),
            MISSING_UNUSED_MACHETE_OUTPUT,
            "missing unused must fail closed",
        );
    }

    #[test]
    fn test_missing_ignored_used_field_is_not_proven() {
        let _ = classify_closed(
            Some(0),
            MISSING_IGNORED_USED_MACHETE_OUTPUT,
            "missing ignored_used must fail closed",
        );
    }

    #[test]
    fn test_unrecognized_exit_zero_json_is_not_proven() {
        let _ = classify_closed(
            Some(0),
            "{\"diagnostic\":\"clean\"}",
            "unrecognized exit-0 output must fail closed",
        );
    }

    /// Negative control #1 (variant): probe with a non-existent binary → NOT_PROVEN path.
    #[test]
    fn test_probe_with_nonexistent_binary_is_not_available() {
        let outcome = probe_machete_with_cargo("/nonexistent/cargo-binary-that-does-not-exist");
        // spawn fails → ProbeFailed; tool can never be Available.
        assert!(
            !matches!(outcome, ProbeOutcome::Available(_)),
            "a missing binary must not resolve to Available (got {outcome:?})"
        );
    }

    // ── Probe classification — negative control #2: unexpected exit code ──────

    #[test]
    fn test_classify_probe_unexpected_exit_code_two() {
        let outcome = classify_probe_output(Some(2), "", "some unexpected error text");
        assert!(matches!(outcome, ProbeOutcome::ProbeFailed(_)));
    }

    #[test]
    fn test_classify_probe_signal_kill_no_exit_code() {
        let outcome = classify_probe_output(None, "", "killed by signal");
        assert!(matches!(outcome, ProbeOutcome::ProbeFailed(_)));
    }

    // ── Non-finding line classification ───────────────────────────────────────

    // ── Summary line after findings must not create a ghost dep ───────────────

    // ── Dependency name validation ─────────────────────────────────────────────

    #[test]
    fn test_valid_dep_names() {
        assert!(is_valid_dep_name("serde"));
        assert!(is_valid_dep_name("tokio-util"));
        assert!(is_valid_dep_name("serde_json"));
        assert!(is_valid_dep_name("my-crate-123"));
        assert!(is_valid_dep_name("Abc123"));
    }

    #[test]
    fn test_invalid_dep_names() {
        assert!(!is_valid_dep_name(""));
        assert!(!is_valid_dep_name("has space"));
        assert!(!is_valid_dep_name("has/slash"));
        assert!(!is_valid_dep_name("has.dot"));
        assert!(!is_valid_dep_name("has@at"));
    }

    // ── Manifest path extraction ───────────────────────────────────────────────

    // ── Crate name extraction ─────────────────────────────────────────────────

    // ── Finding metadata completeness ──────────────────────────────────────────

    // ── Negative control #6: intentional retention via tool-native ignores ─────

    // Documents the mechanism for intentionally retained dependencies.
    //
    // cargo-machete supports `.cargo-machete.toml` per-crate ignore files
    // as its official exception mechanism. Suppression does not occur in
    // this module — it occurs upstream in the tool configuration.
    // The limitation text in each finding documents the false-positive risk.
    // ── Primary instrument attribution ─────────────────────────────────────────

    // Every parsed finding identifies the primary cargo-machete instrument.
    // This does not exercise a cargo-udeps subprocess or override path.
    // ── Missing-tool probe classification ─────────────────────────────────────

    /// A missing probe binary is never treated as an available instrument.
    /// This unit test does not exercise check/report subprocess side effects.
    #[test]
    fn test_missing_probe_binary_is_not_available() {
        let outcome = probe_machete_with_cargo("/nonexistent/binary");
        assert!(
            !matches!(outcome, ProbeOutcome::Available(_)),
            "a missing binary must not become Available"
        );
    }

    #[test]
    fn dependency_hygiene_converted_must_wrappers_carry_track_caller() {
        let src = include_str!("dependency_hygiene.rs");
        let mut failures = Vec::new();
        for helper in [
            "fn serialize_outcome(",
            "fn deserialize_outcome(",
            "fn classify_documented_json(",
            "fn classify_documented_clean_json(",
            "fn classify_closed(",
            "fn first_finding(",
        ] {
            let Some(idx) = src.find(helper) else {
                failures.push(format!("missing wrapper {helper}"));
                continue;
            };
            let preceding = src.get(..idx).unwrap_or("");
            let last_attr_line =
                preceding.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("");
            if last_attr_line.trim() != "#[track_caller]" {
                failures.push(format!(
                    "{helper} is not immediately preceded by #[track_caller] (found {last_attr_line:?})"
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    #[should_panic(expected = "must: deserialize outcome:")]
    fn dependency_hygiene_converted_deserialize_still_fails_when_json_is_invalid() {
        let _ = deserialize_outcome("{");
    }

    #[test]
    #[should_panic(expected = "must: documented cargo-machete JSON should parse:")]
    fn dependency_hygiene_converted_classify_still_fails_when_json_is_malformed() {
        let _ = classify_documented_json(Some(0), MALFORMED_MACHETE_OUTPUT);
    }

    #[test]
    #[should_panic(expected = "must: documented clean JSON should parse:")]
    fn dependency_hygiene_converted_clean_classify_still_fails_when_json_is_malformed() {
        let _ = classify_documented_clean_json(MALFORMED_MACHETE_OUTPUT);
    }

    #[test]
    #[should_panic(expected = "must_err: malformed exit-0 output must fail closed:")]
    fn dependency_hygiene_converted_err_assertion_still_fails_when_json_parses() {
        let _ = classify_closed(
            Some(1),
            REAL_MACHETE_OUTPUT,
            "malformed exit-0 output must fail closed",
        );
    }

    #[test]
    #[should_panic(expected = "must_some: fixture finding:")]
    fn dependency_hygiene_converted_first_finding_still_fails_when_findings_are_empty() {
        let _ = first_finding(&[]);
    }
}
