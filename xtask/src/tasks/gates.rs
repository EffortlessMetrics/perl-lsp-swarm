//! Gate execution harness for CI gates
//!
//! This module implements a structured gate runner that:
//! - Reads gate definitions from `.ci/gate-policy.yaml`
//! - Executes gates with proper environment setup
//! - Captures timing, output, and status for each gate
//! - Generates receipts following the receipt.schema.json format
//!
//! # Usage
//!
//! ```bash
//! cargo xtask gates                    # Run all merge_gate tier
//! cargo xtask gates --tier pr-fast     # Run pr_fast tier only
//! cargo xtask gates --gate fmt         # Run single gate
//! cargo xtask gates --list             # List available gates
//! cargo xtask gates --receipt          # Output receipt to stdout
//! cargo xtask gates --diff baseline.json  # Compare against baseline
//! ```

use chrono::{DateTime, Utc};
use color_eyre::eyre::{Context, Result, bail, eyre};
use console::{Style, Term};
use duct::cmd;
use indicatif::{ProgressBar, ProgressStyle};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;
use std::time::Instant;

use crate::tasks::change_set::{self, ArtifactIdentity};
use crate::tasks::ci_scope::{self, ScopeOutput};
use crate::tasks::git_context::git_stdout_with_worktree_fallback;
use crate::utils::project_root;
use xtask::cargo_target_census::{
    SelectedTargetAccounting, TargetCensus, account_selected_targets,
    census_test_targets_from_reader,
};

pub mod disposition;
mod first_failure;
mod planning_types;
#[cfg(not(windows))]
mod posix_shell;
pub mod route_profile;
mod routed_result_adapter;

pub use first_failure::{is_cargo_test_command, parse_first_failure};

use planning_types::{GatePlan, PackageTargetIndex, PlannedGate, SkippedGate};

// =============================================================================
// CLI Types
// =============================================================================

/// Gate tier for filtering
#[derive(Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum GateTier {
    /// Sub-30s staged-tree hygiene checks, run before commit (issue #3786)
    Commit,
    /// Fast checks for every PR iteration (~1-2 min)
    PrFast,
    /// Full verification before merge (~3-8 min)
    MergeGate,
    /// Scheduled comprehensive tests (~15-60 min)
    Nightly,
    /// All tiers combined
    All,
}

impl std::fmt::Display for GateTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GateTier::Commit => write!(f, "commit"),
            GateTier::PrFast => write!(f, "pr_fast"),
            GateTier::MergeGate => write!(f, "merge_gate"),
            GateTier::Nightly => write!(f, "nightly"),
            GateTier::All => write!(f, "all"),
        }
    }
}

/// Output format for gate results
#[derive(Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum OutputFormat {
    /// Human-readable terminal output (default)
    Human,
    /// JSON receipt format
    Json,
    /// Minimal summary for CI logs
    Summary,
}

// =============================================================================
// Gate Policy Schema (from .ci/gate-policy.yaml)
// =============================================================================
// Note: Some fields are parsed for future use (budgets, matrix, etc.)
// and are intentionally unused in the current implementation.

/// Top-level gate policy configuration
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct GatePolicy {
    pub schema_version: u32,
    pub global: GlobalSettings,
    pub tiers: HashMap<String, TierDefinition>,
    pub gates: Vec<GateDefinition>,
    #[serde(default)]
    pub flake_policy: Option<FlakePolicy>,
    #[serde(default)]
    pub audit: Option<AuditConfig>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct GlobalSettings {
    pub default_timeout_seconds: u64,
    #[serde(default)]
    pub artifact_retention_days: u32,
    #[serde(default)]
    pub default_retry_count: u32,
    #[serde(default)]
    pub environment: HashMap<String, String>,
    #[serde(default)]
    pub toolchain: Option<ToolchainConfig>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct ToolchainConfig {
    pub msrv: Option<String>,
    #[serde(default)]
    pub components: Vec<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct TierDefinition {
    pub description: String,
    pub target_duration_seconds: u64,
    pub enforcement: String,
    #[serde(default)]
    pub trigger: Vec<serde_yaml_ng::Value>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct GateDefinition {
    pub name: String,
    pub tier: String,
    pub description: String,
    #[serde(default = "default_true")]
    pub required: bool,
    pub command: String,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub retry_count: u32,
    #[serde(default)]
    pub budgets: Option<GateBudgets>,
    #[serde(default)]
    pub quarantine: bool,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub matrix: Option<serde_yaml_ng::Value>,
    #[serde(default)]
    pub planning: Option<GatePlanningConfig>,
    /// Policy-typed early exit (#13698): when this required gate ends in a
    /// blocking status (fail/timeout/error), the runner records every remaining
    /// planned gate as a typed `skip` row ("saved work") and stops before them.
    /// The gate itself stays required and blocking, so the run is still red and
    /// the receipt is still produced. Distinct from the CLI `--fail-fast` flag,
    /// whose run-wide semantics this field does not touch.
    #[serde(default)]
    pub short_circuit: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct GatePlanningConfig {
    pub role: GatePlanningRole,
    #[serde(default)]
    pub packages: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatePlanningRole {
    AlwaysOn,
    RustScoped,
    RustFallback,
    RustPackageScoped,
    Static,
}

impl std::fmt::Display for GatePlanningRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GatePlanningRole::AlwaysOn => write!(f, "always_on"),
            GatePlanningRole::RustScoped => write!(f, "rust_scoped"),
            GatePlanningRole::RustFallback => write!(f, "rust_fallback"),
            GatePlanningRole::RustPackageScoped => write!(f, "rust_package_scoped"),
            GatePlanningRole::Static => write!(f, "static"),
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_timeout() -> u64 {
    300
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct GateBudgets {
    pub max_duration_ms: Option<u64>,
    pub max_warnings: Option<u32>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct FlakePolicy {
    pub max_retries: u32,
    pub auto_quarantine_threshold: u32,
    pub quarantine_duration_days: u32,
    /// Declared source of truth for quarantined items; consumed by the
    /// `gate_disposition.v1` resolver (#10176) instead of a hardcoded path.
    #[serde(default)]
    pub debt_ledger_path: Option<String>,
    #[serde(default)]
    pub quarantined_gates: Vec<QuarantinedGate>,
    #[serde(default)]
    pub known_flaky_patterns: Vec<FlakyPattern>,
}

/// Hard safety ceiling for automatic gate retries. The checked-in flake
/// policy may tighten this limit, but cannot raise it without a code review.
const MAX_GATE_RETRIES: u32 = 2;

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct QuarantinedGate {
    pub gate: String,
    pub reason: String,
    pub quarantined_at: String,
    pub issue: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct FlakyPattern {
    pub pattern: String,
    pub reason: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct AuditConfig {
    pub receipt_path: String,
    pub log_directory: String,
    pub retention_days: u32,
}

// =============================================================================
// Receipt Schema (from .ci/receipt.schema.json)
// =============================================================================

/// Schema version emitted by the `gates` producer. Must match the consumer's
/// expected value in `ci_explain::SUPPORTED_SCHEMA_VERSION`; a mismatch causes
/// every freshly-emitted receipt to be rejected at load time (#15337).
pub const GATES_RECEIPT_SCHEMA_VERSION: &str = "gates.v1";

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Receipt {
    pub schema_version: String,
    pub metadata: ReceiptMetadata,
    pub gates: Vec<GateResult>,
    pub summary: ReceiptSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_receipt: Option<AgentReceipt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_config: Option<DiffConfig>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AgentReceipt {
    pub sha: String,
    pub is_latest: bool,
    pub tier: String,
    pub scope: AgentScope,
    pub selected_lanes: Vec<AgentLane>,
    pub failures: Vec<AgentFailure>,
    pub suggested_next_actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<AgentPlanReceipt>,
    /// `git write-tree` OID of the staged tree this run inspected. Only
    /// populated for `GateTier::Commit` runs (issue #3786) — the action
    /// packet's proof that every check keyed off the exact staged artifact,
    /// not the working tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_tree_oid: Option<String>,
    /// Non-blocking commit-tier findings (`ADVISORY` / `CLASSIFICATION
    /// REQUIRED` / `NOT PROVEN` — see `commit_checks::Posture`). Blocking
    /// findings stay in `failures` above; this list is always empty for
    /// non-commit tiers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advisories: Vec<AgentAdvisory>,
}

/// One non-blocking commit-tier finding, following the same result/why
/// /affected/fix/rerun/what-remains shape as a blocking [`AgentFailure`]
/// (`docs/reference/GUIDANCE_STYLE.md` §4/§5).
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AgentAdvisory {
    pub lane: String,
    /// `"CLASSIFICATION REQUIRED"` | `"ADVISORY"` | `"NOT PROVEN"` — never
    /// `"BLOCKED"` (those are [`AgentFailure`]s instead).
    pub posture: String,
    pub summary: String,
    /// Why this finding matters (`CheckReport.why`) — the reasoning half of
    /// the GUIDANCE_STYLE §4 shape. Without it a consumer sees *that*
    /// something was flagged but not *why*, defeating the "generous about
    /// how to proceed" half of the shape `AgentFailure.summary` already
    /// preserves for blocking findings.
    pub why: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub affected: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    pub rerun: String,
    pub what_remains: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct AgentScope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_class: Option<String>,
    pub direct_crates: Vec<String>,
    pub reverse_deps: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub architecture_wideners: Vec<String>,
    pub risk_tags: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AgentPlanReceipt {
    pub base: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_class: Option<String>,
    pub scope_ok: bool,
    pub fallback_used: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    pub package_args: Vec<String>,
    pub selected: Vec<AgentPlannedGate>,
    pub skipped: Vec<AgentSkippedGate>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AgentPlannedGate {
    pub name: String,
    pub role: GatePlanningRole,
    pub reason: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AgentSkippedGate {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<GatePlanningRole>,
    pub reason: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AgentLane {
    pub name: String,
    pub reason: String,
    pub status: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AgentFailure {
    pub lane: String,
    pub summary: String,
    pub repro: String,
    /// `"BLOCKED"` for every non-commit-tier failure (the only posture that
    /// path could ever mean); a commit-tier failure carries whatever
    /// `commit_checks::Posture` it was flagged with (always `"BLOCKED"` in
    /// V1 — only `Posture::Blocked` fails a commit-tier gate).
    #[serde(default = "default_blocked_posture")]
    pub posture: String,
    /// Affected files/packages, when the check identified them (commit-tier
    /// only; empty for the generic pr_fast/merge_gate path).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub affected: Vec<String>,
    /// A single mechanical fix command, when the repair is unambiguous
    /// (commit-tier only; `repro` above remains the generic rerun command
    /// for every tier).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

fn default_blocked_posture() -> String {
    "BLOCKED".to_string()
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ReceiptMetadata {
    pub timestamp: String,
    pub git_sha: String,
    pub git_sha_short: String,
    pub git_branch: String,
    pub git_dirty: bool,
    pub toolchain: ToolchainInfo,
    pub platform: PlatformInfo,
    pub environment: EnvironmentInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ToolchainInfo {
    pub rustc_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rustc_channel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rustc_semver: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cargo_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nix_version: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PlatformInfo {
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    pub arch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_cores: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_gb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_wsl: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct EnvironmentInfo {
    #[serde(rename = "type")]
    pub env_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ci_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ci_run_id: Option<String>,
    /// Provider retry attempt for the same CI run id. Together with
    /// `ci_run_id` and the receipt subject SHA this distinguishes reruns.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ci_run_attempt: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ci_run_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nix_shell: Option<bool>,
}

/// First failing test extracted from `cargo test` output.
///
/// Populated only when a `cargo test`-class gate exits non-zero.
/// Used by followers and curators to repair without re-running gates locally.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct FirstFailure {
    /// Full test path, e.g. `module::submod::tests::test_name`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test: Option<String>,
    /// Panic location as `file:line`, e.g. `src/lib.rs:42`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    /// Panic / assertion message (first non-empty line after the `panicked at` line)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Process exit code
    pub exit_code: i32,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct GateResult {
    pub gate_name: String,
    pub tier: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    pub duration_ms: u64,
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics: Option<GateMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<Vec<String>>,
    /// First failing test details for `cargo test`-class gates that exit non-zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_failure: Option<FirstFailure>,
    /// Selected-target accounting for a routed test sweep (#17151): how many
    /// test targets the paired compile gate built, how many this gate actually
    /// executed, and how many were built but never executed. The two censuses
    /// are cargo's own `Executable`/`Running` reports, so a truncated sweep is
    /// a countable population in the receipt instead of an invisible absence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_target_accounting: Option<SelectedTargetAccounting>,
    /// Whether the runner observed this gate's command actually start.
    /// In-process dispatches always start their closure; the shell path
    /// knows whether the child spawned before a failure. Consumed by the
    /// routed adapter (#9156, review thread FC-ADAPTER-ERROR-FLATTEN) so a
    /// post-start `error` is never published as never-started; it is a
    /// runner fact, not a receipt contract field, so it is not serialized.
    #[serde(default, skip_serializing)]
    pub command_started: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct GateMetrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests_total: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests_passed: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests_failed: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests_skipped: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests_ignored: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warnings_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errors_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_peak_mb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_checked: Option<u32>,
    /// For `cargo test`-class gates: `Some(true)` when the log shows the
    /// standard test-binary marker (`running N tests` or a `test result:`
    /// summary line), `Some(false)` when the command was a cargo test but no
    /// such marker was ever produced (compile-only budget spent — the shape
    /// #11797 asks the receipt to make explicit), `None` for non-test gates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_execution_reached: Option<bool>,
    /// Per-attempt reach evidence for cargo test gates. Attempt ordinals make
    /// missing or duplicate rows invalid; `None` means the full attempt log
    /// could not be read and therefore must not be reported as compile-only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub test_execution_reached_attempts: Vec<TestExecutionAttemptEvidence>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct TestExecutionAttemptEvidence {
    pub attempt: u32,
    /// `Some(true)` reached libtest, `Some(false)` is a measured compile-only
    /// attempt, and `None` is instrumentation-unknown.
    pub test_execution_reached: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ReceiptSummary {
    pub total_gates: u32,
    pub passed: u32,
    pub failed: u32,
    pub skipped: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<u32>,
    pub total_duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier_results: Option<HashMap<String, TierSummary>>,
    pub overall_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocking_failures: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aggregate_metrics: Option<AggregateMetrics>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct TierSummary {
    pub total: u32,
    pub passed: u32,
    pub failed: u32,
    pub skipped: u32,
    pub duration_ms: u64,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct AggregateMetrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tests: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tests_passed: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tests_failed: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_warnings: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_memory_mb: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct DiffConfig {
    pub comparable_fields: Vec<String>,
    pub ignored_fields: Vec<String>,
    pub threshold_fields: HashMap<String, f64>,
}

// =============================================================================
// Diff Result Types
// =============================================================================

#[derive(Debug, Serialize)]
pub struct DiffResult {
    pub baseline_timestamp: String,
    pub current_timestamp: String,
    pub gates_added: Vec<String>,
    pub gates_removed: Vec<String>,
    pub status_changes: Vec<StatusChange>,
    pub metric_changes: Vec<MetricChange>,
    pub overall_regression: bool,
}

#[derive(Debug, Serialize)]
pub struct StatusChange {
    pub gate_name: String,
    pub old_status: String,
    pub new_status: String,
    pub is_regression: bool,
}

#[derive(Debug, Serialize)]
pub struct MetricChange {
    pub gate_name: String,
    pub metric_name: String,
    pub old_value: f64,
    pub new_value: f64,
    pub delta_percent: f64,
    pub exceeds_threshold: bool,
}

// =============================================================================
// Gate Runner Implementation
// =============================================================================

/// Configuration for the gate runner
pub struct GateRunnerConfig {
    pub tier: GateTier,
    pub gate_policy: Option<PathBuf>,
    pub gate_filter: Option<String>,
    pub base_ref: Option<String>,
    /// Optional immutable CI subject receipt for scope-aware planning.
    pub subject: Option<PathBuf>,
    pub output_format: OutputFormat,
    pub emit_receipt: bool,
    pub receipt_path: Option<PathBuf>,
    pub diff_baseline: Option<PathBuf>,
    pub list_only: bool,
    /// Explain the typed profile expansion and governed gate denominator
    /// (`ci_route_profile.v1`, issue #10178) instead of running gates.
    pub explain_denominator: bool,
    /// Explain the typed gate lifecycle disposition authority
    /// (`gate_disposition.v1`, issue #10176) instead of running gates.
    pub explain_disposition: bool,
    pub fail_fast: bool,
    /// For future parallel execution support
    #[allow(dead_code)]
    pub parallel: bool,
    pub verbose: bool,
    /// Optional published `ci_route_plan.v1` (#10179). When set, the runner
    /// consumes and validates the canonical plan/row identity before any
    /// execution and emits one normalized, durably published
    /// `routed_gate_result.v1` (#9156) per executed planned `run` row under
    /// `target/receipts/routed-results/`. Unset keeps legacy behavior so
    /// current workflow topology is unchanged.
    pub route_plan_path: Option<PathBuf>,
    /// Explicit opt-in that this run inspects the STAGED tree (`git
    /// write-tree`), never the working tree (issue #3786). Required for
    /// `GateTier::Commit` — see `run()`'s early validation — so an agent
    /// that forgets the flag gets a guided error instead of silently
    /// checking the wrong artifact.
    pub staged: bool,
}

impl Default for GateRunnerConfig {
    fn default() -> Self {
        Self {
            tier: GateTier::MergeGate,
            gate_policy: None,
            gate_filter: None,
            base_ref: None,
            subject: None,
            output_format: OutputFormat::Human,
            emit_receipt: false,
            receipt_path: None,
            diff_baseline: None,
            list_only: false,
            explain_denominator: false,
            explain_disposition: false,
            fail_fast: false,
            parallel: false,
            verbose: false,
            route_plan_path: None,
            staged: false,
        }
    }
}

/// Cooperative exclusion for gates invocations sharing fixed receipt/log paths.
/// External cleanup tools do not participate; callers must order them separately.
struct GateInvocationLease {
    path: PathBuf,
    token: String,
}

impl GateInvocationLease {
    fn acquire(root: &Path) -> Result<Self> {
        Self::acquire_initialized(root, |file, token| {
            std::io::Write::write_all(file, token.as_bytes())?;
            file.as_file().sync_all()?;
            Ok(())
        })
    }

    fn acquire_initialized(
        root: &Path,
        initialize: impl FnOnce(&mut tempfile::NamedTempFile, &str) -> Result<()>,
    ) -> Result<Self> {
        fs::create_dir_all(root.join("target"))?;
        let path = root.join("target/.gate-invocation-active");
        let token = format!(
            "{}:{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        );
        // Initialize under tempfile's owned identity before atomically claiming
        // the sentinel. An initialization failure cannot strand an active lease.
        let mut file = tempfile::NamedTempFile::new_in(root.join("target"))?;
        initialize(&mut file, &token)?;
        file.persist_noclobber(&path).map_err(|error| eyre!(
            "Gate invocation already active or retained for owner verification: {}: {}. Before manual recovery verify ALL owned writers have settled, verify retained owner identity and preserve logs/receipts; PID absence alone is insufficient.", path.display(), error.error))?;
        Ok(Self { path, token })
    }
}

impl Drop for GateInvocationLease {
    fn drop(&mut self) {
        // Never reclaim a replacement or an unreadable/stale owner's sentinel.
        if fs::read_to_string(&self.path).is_ok_and(|token| token == self.token) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Main entry point for gate execution
pub fn run(config: GateRunnerConfig) -> Result<()> {
    let root = project_root()?;
    std::env::set_current_dir(&root).context("Failed to change to project root")?;

    // Load gate policy
    let policy_path = config
        .gate_policy
        .clone()
        .map(|path| if path.is_absolute() { path } else { root.join(path) })
        .unwrap_or_else(|| root.join(".ci/gate-policy.yaml"));
    let policy = load_policy_for_inspection(&policy_path)?;

    // Commit-tier checks are only correct against the exact staged tree
    // (`git write-tree`) — never the working tree (issue #3786). See
    // `staged_guard_violation`'s doc comment for exactly which paths this
    // catches (it's more than just `--tier commit`).
    if let Some(message) = staged_guard_violation(&policy, &config)? {
        bail!(message);
    }

    // Handle list mode against the static policy catalog. Dynamic PR-fast scope
    // planning is run only for actual execution/diff receipts.
    if config.list_only {
        let gates = filter_gates(&policy, &config)?;
        return list_gates(&gates, &policy);
    }

    // Explain mode prints the typed profile expansion (`ci_route_profile.v1`,
    // issue #10178): the requested profile's included native tiers, the
    // complete governed denominator, and the accounted exclusions. Like
    // `--list`, this never executes a gate. It expands the *selected*
    // policy — `--gate-policy <path>` is honored, never silently replaced
    // by the checked-in default.
    if config.explain_denominator {
        let profile = route_profile::RequestedProfile::from_gate_tier(&config.tier);
        let mut expansion = route_profile::expand(&policy, profile, config.gate_filter.as_deref());
        expansion.policy_source_path = policy_path.display().to_string();
        println!("{}", expansion.format_explanation());
        return Ok(());
    }

    // Explain mode prints the typed lifecycle disposition authority
    // (`gate_disposition.v1`, issue #10176): for every governed gate, the
    // current lifecycle, resolution, and the closed reason any row is
    // expired or invalid. Like `--list`, this never executes a gate.
    if config.explain_disposition {
        let authority = disposition::resolve_with_policy_path(&root, &policy_path)?;
        println!("{}", authority.format_explanation());
        return Ok(());
    }

    // Build the executable plan. PR-fast uses the shared xtask runner plus
    // ci-scope planning so local `just pr-fast` and CI execute the same lane
    // decisions instead of duplicating shell/YAML logic.
    let plan = plan_gates(&root, &policy, &config)?;

    // Hold through paired census, output and receipt publication, including diff
    // execution. Read-only list/explain paths above never acquire ownership.
    let _invocation_lease = GateInvocationLease::acquire(&root)?;

    // Handle diff mode
    if let Some(baseline_path) = &config.diff_baseline {
        let baseline = load_receipt(baseline_path)?;
        let current = run_gate_plan(&plan, &policy, &config)?;
        let diff = compare_receipts(&baseline, &current)?;
        return output_diff(&diff, &config);
    }

    // Run gates
    let receipt = run_gate_plan(&plan, &policy, &config)?;

    // Output results
    output_results(&receipt, &config)?;

    // Write receipt if requested
    if config.emit_receipt {
        let receipt_path = config
            .receipt_path
            .clone()
            .unwrap_or_else(|| root.join("target/receipts/receipt.json"));
        write_receipt(&receipt, &receipt_path)?;
    }

    // Exit with appropriate code
    if has_blocking_failures(&receipt) {
        bail!("One or more required gates failed, timed out, or errored");
    }

    Ok(())
}

/// Load gate policy from YAML file
pub(crate) fn load_policy_for_inspection(path: &Path) -> Result<GatePolicy> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("Failed to read gate policy from {}", path.display()))?;
    let policy: GatePolicy = serde_yaml_ng::from_str(&content)
        .with_context(|| format!("Failed to parse gate policy from {}", path.display()))?;
    validate_retry_policy(&policy)?;
    Ok(policy)
}

fn validate_retry_policy(policy: &GatePolicy) -> Result<()> {
    let configured_limit =
        policy.flake_policy.as_ref().map_or(MAX_GATE_RETRIES, |flake| flake.max_retries);
    if configured_limit > MAX_GATE_RETRIES {
        bail!(
            "flake_policy.max_retries {} exceeds the supported safety ceiling {}",
            configured_limit,
            MAX_GATE_RETRIES
        );
    }
    for gate in &policy.gates {
        if gate.retry_count > configured_limit {
            bail!(
                "gate '{}' retry_count {} exceeds flake_policy.max_retries {}",
                gate.name,
                gate.retry_count,
                configured_limit
            );
        }
    }
    Ok(())
}

/// Filter gates based on tier and gate name filter
fn filter_gates(policy: &GatePolicy, config: &GateRunnerConfig) -> Result<Vec<GateDefinition>> {
    let mut gates: Vec<GateDefinition> = policy.gates.clone();

    // Filter by specific gate name
    if let Some(gate_name) = &config.gate_filter {
        if !gates.iter().any(|gate| gate.name == *gate_name) {
            bail!("No gate found with name '{}'", gate_name);
        }
        let selected =
            route_profile::named_gate_ids(policy, gate_name).map_err(|message| eyre!(message))?;
        if selected.iter().any(|name| !gates.iter().any(|gate| gate.name == *name)) {
            bail!("Named gate prerequisite missing for '{}'", gate_name);
        }
        gates.retain(|g| selected.contains(&g.name.as_str()));
        if gates.is_empty() {
            bail!("No gate found with name '{}'", gate_name);
        }
        return Ok(gates);
    }

    // Filter by tier
    match config.tier {
        GateTier::Commit => {
            gates.retain(|g| g.tier == "commit");
        }
        GateTier::PrFast => {
            gates.retain(|g| g.tier == "pr_fast");
        }
        GateTier::MergeGate => {
            // merge_gate includes pr_fast gates plus merge_gate gates
            gates.retain(|g| g.tier == "pr_fast" || g.tier == "merge_gate");
        }
        GateTier::Nightly => {
            // nightly includes all tiers
            // Keep all gates
        }
        GateTier::All => {
            // Keep all gates
        }
    }

    // Sort by tier priority (commit first — earliest boundary — then
    // pr_fast, then merge_gate, then nightly)
    gates.sort_by_key(|g| match g.tier.as_str() {
        "commit" => 0,
        "pr_fast" => 1,
        "merge_gate" => 2,
        "nightly" => 3,
        "release" => 4,
        _ => 5,
    });

    Ok(gates)
}

/// Tiers `plan_gates`'s `MergeGate` arm adds on top of `pr_fast` — shared
/// with [`selects_commit_tier_gate`] below so the guard's notion of "what
/// will actually run" can never drift from what `plan_gates` really
/// selects. `filter_gates`'s tier-match arms (used for `--list` display)
/// are a *different, independently-listed* notion and must NOT be reused
/// here — see the `Nightly` case below, where they diverge for real.
const MERGE_GATE_EXTRA_TIERS: &[&str] = &["merge_gate"];
/// Tiers `plan_gates`'s `Nightly` arm adds on top of `pr_fast`.
/// Deliberately excludes `"commit"` *and* `"release"` — nightly is a
/// scheduled deep-testing tier, not "every gate regardless of tier"
/// (`filter_gates`'s own `Nightly` arm comment claims "includes all tiers",
/// which is true for `--list`'s display purposes but was never true of what
/// `plan_gates` actually executes; conflating the two was the root cause of
/// a real regression — `--tier nightly` started hard-requiring `--staged`
/// even though nightly never selects a commit-tier gate).
const NIGHTLY_EXTRA_TIERS: &[&str] = &["merge_gate", "nightly"];

/// Would this run's gate selection — as `plan_gates` will *actually*
/// execute it, not as `filter_gates` lists it for `--list` — include a
/// commit-tier gate? Used by the `--staged` guard in [`run`] so the
/// requirement fires on every path that can reach a commit-tier gate
/// (`--tier commit`, `--gate <commit-tier-gate-name>`, `--tier all`, which
/// `plan_gates`'s `All` arm genuinely does select every gate for) and does
/// NOT fire on a path that can't (`--tier nightly`, which excludes
/// `commit`).
fn selects_commit_tier_gate(policy: &GatePolicy, config: &GateRunnerConfig) -> Result<bool> {
    // `--gate <name>` bypasses tier entirely in both `filter_gates` and
    // `plan_gates` — check the named gate directly rather than going
    // through either tier-selection path. An unknown name resolves to
    // `false` here (no violation) and surfaces its own "no gate found"
    // error later from the real `filter_gates`/`plan_gates` call — the
    // guard's job is only "would this proceed against a commit-tier gate
    // without --staged", not gate-name validation.
    if let Some(gate_name) = &config.gate_filter {
        let selected =
            route_profile::named_gate_ids(policy, gate_name).map_err(|message| eyre!(message))?;
        return Ok(policy
            .gates
            .iter()
            .any(|gate| selected.contains(&gate.name.as_str()) && gate.tier == "commit"));
    }

    Ok(match config.tier {
        GateTier::Commit => true,
        // A commit-tier gate's `tier` field is literally `"commit"`, so it
        // can never be selected by `gates_for_tier(policy, "pr_fast")` —
        // pr_fast's base selection structurally excludes it regardless of
        // policy content.
        GateTier::PrFast => false,
        GateTier::MergeGate => MERGE_GATE_EXTRA_TIERS.contains(&"commit"),
        GateTier::Nightly => NIGHTLY_EXTRA_TIERS.contains(&"commit"),
        // `extend_plan_with_non_pr_fast_static_gates` adds every gate whose
        // tier isn't "pr_fast" — i.e. truly everything the policy defines,
        // so the real policy content (not a hard-coded set) is the correct
        // oracle here.
        GateTier::All => policy.gates.iter().any(|gate| gate.tier == "commit"),
    })
}

/// The `--staged` guard's decision, factored out of [`run`] as a pure
/// function (no filesystem/cwd side effects) so it's directly testable —
/// `run()` itself has real side effects (`std::env::set_current_dir`, a real
/// policy-file read) that no other test in this module calls end-to-end for
/// exactly that reason.
///
/// Returns `Some(error message)` when this config would select a
/// commit-tier gate without `--staged`: by `--tier commit`, by naming a
/// commit-tier gate directly via `--gate <name>` (`filter_gates`'s gate-name
/// path ignores `--tier` entirely — a bare `--gate staged_tree_identity`
/// must be caught the same way as `--tier commit`), or by `--tier all`
/// (`plan_gates`'s `All` arm genuinely selects every gate regardless of
/// tier). `--tier nightly` is *not* one of these paths — `NIGHTLY_EXTRA_TIERS`
/// is `merge_gate` + `nightly` only, deliberately excluding `commit` — see
/// [`selects_commit_tier_gate`], the single source of truth this function
/// defers to. `--list`, `--explain-denominator`, and `--explain-disposition`
/// are exempt: none ever executes a gate.
/// executes a gate. `None` means the run may proceed.
fn staged_guard_violation(
    policy: &GatePolicy,
    config: &GateRunnerConfig,
) -> Result<Option<String>> {
    if config.staged || config.list_only || config.explain_denominator || config.explain_disposition
    {
        return Ok(None);
    }
    if !selects_commit_tier_gate(policy, config)? {
        return Ok(None);
    }
    Ok(Some(format!(
        "commit-tier gates require --staged: they inspect the staged tree (`git write-tree`), \
         never the working tree. Run: `cargo xtask gates --tier commit --staged`{}.",
        config
            .gate_filter
            .as_deref()
            .map(|name| format!(
                " (or, to run just that gate, `cargo xtask gates --gate {name} --staged`)"
            ))
            .unwrap_or_default()
    )))
}

/// `git write-tree` OID for the current index, when the run was invoked with
/// `--staged` (issue #3786). Failing to resolve it (e.g. an unmerged index)
/// surfaces as a real error rather than silently omitting the identity a
/// commit-tier receipt is supposed to be keyed on.
fn resolve_staged_tree_oid(root: &Path, config: &GateRunnerConfig) -> Result<Option<String>> {
    if !config.staged {
        return Ok(None);
    }
    Ok(Some(super::staged::staged_tree_oid(root)?))
}

fn plan_gates(root: &Path, policy: &GatePolicy, config: &GateRunnerConfig) -> Result<GatePlan> {
    let subject_scope = config
        .subject
        .as_deref()
        .map(|path| ci_scope::scope_from_subject(root, path))
        .transpose()?;
    let base = subject_scope
        .as_ref()
        .map(|scope| scope.base.clone())
        .or_else(|| config.base_ref.clone())
        .unwrap_or_else(|| select_scope_base(root));
    let staged_tree_oid = resolve_staged_tree_oid(root, config)?;

    if config.gate_filter.is_some() {
        let filtered = filter_gates(policy, config)?;
        if filtered.iter().any(|gate| {
            gate.tier == "pr_fast"
                && gate
                    .planning
                    .as_ref()
                    .is_some_and(|planning| planning.role == GatePlanningRole::RustScoped)
        }) {
            // A named scoped gate needs the same package rendering and skip /
            // fallback decisions as the full tier. Static filtering leaves
            // {package_args} unresolved, even with an immutable subject.
            let mut plan =
                plan_pr_fast_gates(root, gates_for_tier(policy, "pr_fast"), base, subject_scope)?;
            let selected = route_profile::named_gate_ids(
                policy,
                config.gate_filter.as_deref().unwrap_or_default(),
            )
            .map_err(|message| eyre!(message))?;
            plan.selected.retain(|row| selected.contains(&row.gate.name.as_str()));
            plan.skipped.retain(|row| selected.contains(&row.name.as_str()));
            plan.tier = config.tier.clone();
            plan.staged_tree_oid = staged_tree_oid;
            return Ok(plan);
        }
        return Ok(static_gate_plan(config.tier.clone(), base, filtered, staged_tree_oid));
    }

    match config.tier {
        GateTier::Commit => Ok(static_gate_plan(
            GateTier::Commit,
            base,
            gates_for_tier(policy, "commit"),
            staged_tree_oid,
        )),
        GateTier::PrFast => {
            let mut plan = plan_pr_fast_gates(
                root,
                gates_for_tier(policy, "pr_fast"),
                base,
                subject_scope.clone(),
            )?;
            // `plan_pr_fast_gates` always returns `staged_tree_oid: None` (it
            // has no reason to know about `--staged` on its own) — every
            // arm here must re-thread it, otherwise `--tier nightly
            // --staged`/`--tier all --staged` silently drop the identity a
            // transitively-selected commit-tier gate actually ran against.
            plan.staged_tree_oid = staged_tree_oid;
            Ok(plan)
        }
        GateTier::MergeGate => {
            let mut plan = plan_pr_fast_gates(
                root,
                gates_for_tier(policy, "pr_fast"),
                base,
                subject_scope.clone(),
            )?;
            plan.tier = GateTier::MergeGate;
            extend_plan_with_static_tiers(&mut plan, policy, MERGE_GATE_EXTRA_TIERS);
            plan.staged_tree_oid = staged_tree_oid;
            Ok(plan)
        }
        GateTier::Nightly => {
            let mut plan = plan_pr_fast_gates(
                root,
                gates_for_tier(policy, "pr_fast"),
                base,
                subject_scope.clone(),
            )?;
            plan.tier = GateTier::Nightly;
            extend_plan_with_static_tiers(&mut plan, policy, NIGHTLY_EXTRA_TIERS);
            plan.staged_tree_oid = staged_tree_oid;
            Ok(plan)
        }
        GateTier::All => {
            let mut plan =
                plan_pr_fast_gates(root, gates_for_tier(policy, "pr_fast"), base, subject_scope)?;
            plan.tier = GateTier::All;
            extend_plan_with_non_pr_fast_static_gates(&mut plan, policy);
            plan.staged_tree_oid = staged_tree_oid;
            Ok(plan)
        }
    }
}

fn static_gate_plan(
    tier: GateTier,
    base: String,
    gates: Vec<GateDefinition>,
    staged_tree_oid: Option<String>,
) -> GatePlan {
    let selected = gates.into_iter().map(static_gate).collect();

    GatePlan {
        tier,
        base,
        scope: None,
        scope_ok: true,
        fallback_used: false,
        fallback_reason: None,
        package_args: Vec::new(),
        selected,
        skipped: Vec::new(),
        staged_tree_oid,
    }
}

fn gates_for_tier(policy: &GatePolicy, tier: &str) -> Vec<GateDefinition> {
    policy.gates.iter().filter(|gate| gate.tier == tier).cloned().collect()
}

fn extend_plan_with_static_tiers(plan: &mut GatePlan, policy: &GatePolicy, tiers: &[&str]) {
    let tier_set: HashSet<&str> = tiers.iter().copied().collect();
    plan.selected.extend(
        policy
            .gates
            .iter()
            .filter(|gate| tier_set.contains(gate.tier.as_str()))
            .cloned()
            .map(static_gate),
    );
}

fn extend_plan_with_non_pr_fast_static_gates(plan: &mut GatePlan, policy: &GatePolicy) {
    plan.selected.extend(
        policy.gates.iter().filter(|gate| gate.tier != "pr_fast").cloned().map(static_gate),
    );
}

fn static_gate(gate: GateDefinition) -> PlannedGate {
    PlannedGate {
        role: gate
            .planning
            .as_ref()
            .map(|planning| planning.role)
            .unwrap_or(GatePlanningRole::Static),
        reason: "selected by static policy filter".to_string(),
        gate,
    }
}

/// Plan PR-fast from policy planning roles plus ci-scope output.
fn plan_pr_fast_gates(
    root: &Path,
    gates: Vec<GateDefinition>,
    base: String,
    subject_scope: Option<ScopeOutput>,
) -> Result<GatePlan> {
    let scope_result = match subject_scope {
        Some(scope) => Ok(scope),
        None => compute_scope_output(root, &base),
    };
    let scope = match scope_result {
        Ok(scope) => scope,
        Err(err) => {
            let reason =
                format!("ci-scope failed for base '{base}'; falling back to rust_fallback gates");
            eprintln!("warning: {reason}: {err:#}");
            return build_pr_fast_plan_from_scope_with_targets(
                GateTier::PrFast,
                base,
                gates,
                None,
                false,
                true,
                Some(reason),
                None,
            );
        }
    };

    let non_rust_diff = is_unowned_non_rust_diff(&scope);
    let fallback_used = !non_rust_diff && selected_package_names(&scope).is_empty();
    let fallback_reason = if fallback_used {
        Some("ci-scope produced no package scope for a Rust-relevant diff".to_string())
    } else {
        None
    };

    let target_index = if !non_rust_diff && !fallback_used {
        match load_package_target_index(root) {
            Ok(index) => Some(index),
            Err(err) => {
                let reason =
                    "cargo metadata target indexing failed; falling back to rust_fallback gates"
                        .to_string();
                eprintln!("warning: {reason}: {err:#}");
                return build_pr_fast_plan_from_scope_with_targets(
                    GateTier::PrFast,
                    base,
                    gates,
                    Some(scope),
                    true,
                    true,
                    Some(reason),
                    None,
                );
            }
        }
    } else {
        None
    };

    build_pr_fast_plan_from_scope_with_targets(
        GateTier::PrFast,
        base,
        gates,
        Some(scope),
        true,
        fallback_used,
        fallback_reason,
        target_index.as_ref(),
    )
}

#[cfg(test)]
fn build_pr_fast_plan_from_scope(
    tier: GateTier,
    base: String,
    gates: Vec<GateDefinition>,
    scope: Option<ScopeOutput>,
    scope_ok: bool,
    fallback_used: bool,
    fallback_reason: Option<String>,
) -> Result<GatePlan> {
    build_pr_fast_plan_from_scope_with_targets(
        tier,
        base,
        gates,
        scope,
        scope_ok,
        fallback_used,
        fallback_reason,
        None,
    )
}

fn build_pr_fast_plan_from_scope_with_targets(
    tier: GateTier,
    base: String,
    gates: Vec<GateDefinition>,
    scope: Option<ScopeOutput>,
    scope_ok: bool,
    fallback_used: bool,
    fallback_reason: Option<String>,
    target_index: Option<&PackageTargetIndex>,
) -> Result<GatePlan> {
    let non_rust_diff = scope.as_ref().is_some_and(is_unowned_non_rust_diff);
    let package_names = scope.as_ref().map(selected_package_names).unwrap_or_default();
    let package_args = package_args_from_names(&package_names);

    let mut selected = Vec::new();
    let mut skipped = Vec::new();

    for gate in gates {
        let role = pr_fast_role(&gate)?;
        match role {
            GatePlanningRole::AlwaysOn => {
                selected.push(PlannedGate {
                    role,
                    reason: "always-on pr_fast gate".to_string(),
                    gate,
                });
            }
            GatePlanningRole::RustScoped => {
                if fallback_used {
                    skipped.push(SkippedGate {
                        name: gate.name,
                        role: Some(role),
                        reason: fallback_reason
                            .clone()
                            .unwrap_or_else(|| "rust fallback selected".to_string()),
                    });
                } else if non_rust_diff {
                    skipped.push(SkippedGate {
                        name: gate.name,
                        role: Some(role),
                        reason: scope_skip_reason(scope.as_ref()),
                    });
                } else {
                    let gate_package_names =
                        package_names_for_gate(&gate, &package_names, target_index);
                    let gate_package_args = package_args_from_names(&gate_package_names);
                    if gate_package_args.is_empty() {
                        skipped.push(SkippedGate {
                            name: gate.name.clone(),
                            role: Some(role),
                            reason: no_eligible_package_reason(&gate),
                        });
                    } else {
                        selected.push(PlannedGate {
                            role,
                            reason: format!(
                                "scope selected packages: {}",
                                gate_package_names.join(", ")
                            ),
                            gate: render_package_args(gate, &gate_package_args)?,
                        });
                    }
                }
            }
            GatePlanningRole::RustFallback => {
                if fallback_used {
                    selected.push(PlannedGate {
                        role,
                        reason: fallback_reason
                            .clone()
                            .unwrap_or_else(|| "rust fallback selected".to_string()),
                        gate,
                    });
                } else if non_rust_diff {
                    skipped.push(SkippedGate {
                        name: gate.name,
                        role: Some(role),
                        reason: scope_skip_reason(scope.as_ref()),
                    });
                } else {
                    skipped.push(SkippedGate {
                        name: gate.name,
                        role: Some(role),
                        reason: "rust scoped plan selected".to_string(),
                    });
                }
            }
            GatePlanningRole::RustPackageScoped => {
                if fallback_used {
                    selected.push(PlannedGate {
                        role,
                        reason: fallback_reason
                            .clone()
                            .unwrap_or_else(|| "rust fallback selected".to_string()),
                        gate,
                    });
                } else if let Some(reason) = package_scoped_reason(&gate, &package_names) {
                    selected.push(PlannedGate { role, reason, gate });
                } else {
                    skipped.push(SkippedGate {
                        name: gate.name.clone(),
                        role: Some(role),
                        reason: package_scoped_skip_reason(&gate, scope.as_ref()),
                    });
                }
            }
            GatePlanningRole::Static => {
                bail!(
                    "Gate '{}' in pr_fast must declare planning.role; static is not valid for pr_fast planning",
                    gate.name
                );
            }
        }
    }

    Ok(GatePlan {
        tier,
        base,
        scope,
        scope_ok,
        fallback_used,
        fallback_reason,
        package_args,
        selected,
        skipped,
        // pr_fast/merge_gate/nightly/all planning never runs against a
        // staged tree — that identity is commit-tier-only (issue #3786).
        staged_tree_oid: None,
    })
}

fn pr_fast_role(gate: &GateDefinition) -> Result<GatePlanningRole> {
    gate.planning.as_ref().map(|planning| planning.role).ok_or_else(|| {
        color_eyre::eyre::eyre!("Gate '{}' in pr_fast is missing planning.role", gate.name)
    })
}

/// Filename class can skip Rust proof only when ci-scope selected no owner.
/// Policy/fixture inputs can be non-Rust while their contracts belong to Rust packages.
fn is_unowned_non_rust_diff(scope: &ScopeOutput) -> bool {
    (matches!(scope.diff_class.as_str(), "prose_only" | "docs_as_code" | "ci_config")
        || (scope.diff_class == "mixed"
            && ci_scope::is_known_non_rust_composition(&scope.changed_files)))
        && selected_package_names(scope).is_empty()
}

#[cfg(test)]
#[path = "gates/non_rust_composition_tests.rs"]
mod non_rust_composition_tests;

fn scope_skip_reason(scope: Option<&ScopeOutput>) -> String {
    let diff_class = scope.map(|scope| scope.diff_class.as_str()).unwrap_or("unknown");
    format!("Rust lanes skipped because diff_class={diff_class}")
}

fn selected_package_names(scope: &ScopeOutput) -> Vec<String> {
    let mut package_names: Vec<String> = scope
        .direct_crates
        .iter()
        .map(|entry| entry.name.clone())
        .chain(scope.reverse_dep_closure.iter().map(|entry| entry.name.clone()))
        .chain(scope.architecture_wideners.iter().map(|entry| entry.name.clone()))
        .collect();
    package_names.sort();
    package_names.dedup();
    package_names
}

fn package_args_from_names(package_names: &[String]) -> Vec<String> {
    package_names.iter().flat_map(|name| ["-p".to_string(), name.clone()]).collect()
}

fn render_package_args(
    mut gate: GateDefinition,
    package_args: &[String],
) -> Result<GateDefinition> {
    if !gate.command.contains("{package_args}") {
        bail!(
            "Gate '{}' has planning.role=rust_scoped but its command has no {{package_args}} placeholder",
            gate.name
        );
    }
    gate.command = gate.command.replace("{package_args}", &package_args.join(" "));
    Ok(gate)
}

fn load_package_target_index(root: &Path) -> Result<PackageTargetIndex> {
    let metadata_raw = cmd("cargo", ["metadata", "--format-version=1", "--no-deps"])
        .dir(root)
        .read()
        .context("Failed to load cargo metadata for package target planning")?;
    let metadata: serde_json::Value =
        serde_json::from_str(&metadata_raw).context("Failed to parse cargo metadata JSON")?;

    let mut index = PackageTargetIndex::default();
    let packages = metadata
        .get("packages")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| color_eyre::eyre::eyre!("cargo metadata JSON missing packages array"))?;

    for package in packages {
        let Some(name) = package.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let has_lib =
            package.get("targets").and_then(serde_json::Value::as_array).is_some_and(|targets| {
                targets.iter().any(|target| {
                    target
                        .get("kind")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|kinds| kinds.iter().any(|kind| kind.as_str() == Some("lib")))
                })
            });
        if has_lib {
            index.lib_packages.insert(name.to_string());
        }
    }

    Ok(index)
}

fn package_names_for_gate(
    gate: &GateDefinition,
    package_names: &[String],
    target_index: Option<&PackageTargetIndex>,
) -> Vec<String> {
    if gate_requires_lib(gate)
        && let Some(index) = target_index
    {
        return package_names.iter().filter(|name| index.has_lib(name)).cloned().collect();
    }
    package_names.to_vec()
}

fn no_eligible_package_reason(gate: &GateDefinition) -> String {
    if gate_requires_lib(gate) {
        "no ci-scope selected packages have a lib target for this gate".to_string()
    } else {
        "no ci-scope package arguments available".to_string()
    }
}

fn gate_requires_lib(gate: &GateDefinition) -> bool {
    gate.command.split_whitespace().any(|part| part == "--lib")
}

fn package_scoped_reason(gate: &GateDefinition, package_names: &[String]) -> Option<String> {
    let packages = gate.planning.as_ref()?.packages.as_slice();
    let matched: Vec<String> = packages
        .iter()
        .filter(|package| package_names.iter().any(|name| name == *package))
        .cloned()
        .collect();
    if matched.is_empty() {
        None
    } else {
        Some(format!("package-scoped gate matched {}", matched.join(", ")))
    }
}

fn package_scoped_skip_reason(gate: &GateDefinition, scope: Option<&ScopeOutput>) -> String {
    if scope.is_some_and(is_unowned_non_rust_diff) {
        return scope_skip_reason(scope);
    }
    let packages =
        gate.planning.as_ref().map(|planning| planning.packages.join(", ")).unwrap_or_default();
    if packages.is_empty() {
        "package-scoped gate has no configured packages".to_string()
    } else {
        format!("selected packages did not include {packages}")
    }
}

/// List available gates
fn list_gates(gates: &[GateDefinition], policy: &GatePolicy) -> Result<()> {
    let mut term = Term::stdout();
    let bold = Style::new().bold();
    let dim = Style::new().dim();

    writeln!(term, "{}", bold.apply_to("Available Gates"))?;
    writeln!(term, "{}", "=".repeat(60))?;
    writeln!(term)?;

    // Group by tier
    let mut by_tier: HashMap<&str, Vec<&GateDefinition>> = HashMap::new();
    for gate in gates {
        by_tier.entry(gate.tier.as_str()).or_default().push(gate);
    }

    for tier_name in &["commit", "pr_fast", "merge_gate", "nightly", "release"] {
        if let Some(tier_gates) = by_tier.get(tier_name) {
            let tier_def = policy.tiers.get(*tier_name);
            let tier_desc = tier_def.map(|t| t.description.as_str()).unwrap_or("Unknown tier");

            writeln!(
                term,
                "{} {}",
                bold.apply_to(tier_name),
                dim.apply_to(format!("({})", tier_desc))
            )?;
            writeln!(term, "{}", "-".repeat(60))?;

            for gate in tier_gates {
                let required_indicator = if gate.required { "*" } else { " " };
                let quarantine_indicator = if gate.quarantine { " [Q]" } else { "" };
                writeln!(
                    term,
                    "  {}{} {}{}",
                    required_indicator,
                    bold.apply_to(&gate.name),
                    dim.apply_to(&gate.description),
                    quarantine_indicator
                )?;
            }
            writeln!(term)?;
        }
    }

    writeln!(term, "{}", dim.apply_to("* = required gate, [Q] = quarantined"))?;

    Ok(())
}

/// Run a planned set of gates and collect results.
fn run_gate_plan(
    plan: &GatePlan,
    policy: &GatePolicy,
    config: &GateRunnerConfig,
) -> Result<Receipt> {
    let root = project_root()?;
    let start_time = Instant::now();
    let timestamp: DateTime<Utc> = Utc::now();

    // Collect metadata
    let metadata = collect_metadata(timestamp)?;

    // Create log directory
    let log_dir = root.join("target/receipts/logs");
    fs::create_dir_all(&log_dir).context("Failed to create log directory")?;

    // #9156: consume and validate the canonical plan/row identity BEFORE any
    // gate executes — subject, selection symmetry, and row execution
    // identity are bound to this invocation here — then emit exactly one
    // normalized result per planned `run` row. Unset keeps legacy behavior
    // (topology unchanged).
    let routed_gate_plan = config
        .route_plan_path
        .as_deref()
        .map(|plan_path| -> Result<(xtask::ci_route_plan::CiRoutePlanV1, PathBuf)> {
            let compiled = routed_result_adapter::load_compiled_plan(plan_path)?;
            // A commit-tier run requires --staged with a staged index, which
            // the route plan's clean-tree binding refuses — the two contracts
            // cannot both hold, so routed commit runs are refused explicitly
            // instead of being silently restricted to a trivial empty index
            // (review thread FC-STAGED-CLEAN-TREE).
            if matches!(config.tier, GateTier::Commit) {
                bail!(
                    "--route-plan does not support --tier commit: commit tier requires --staged \
                     with a staged index, which the route plan's clean-tree binding refuses; \
                     run commit tier without --route-plan"
                );
            }
            let actual_head_sha = cmd!("git", "rev-parse", "HEAD")
                .dir(&root)
                .read()
                .map_err(|error| eyre!("resolving HEAD to bind the route plan subject: {error}"))?
                .trim()
                .to_string();
            routed_result_adapter::ensure_plan_subject_matches_invocation(
                &compiled,
                &actual_head_sha,
            )?;
            let subject_path = config.subject.as_deref().ok_or_else(|| {
                eyre!(
                    "--route-plan requires --subject so the complete immutable subject \
                     digest can be rebound before execution"
                )
            })?;
            routed_result_adapter::ensure_plan_subject_matches_receipt(
                &compiled,
                subject_path,
                &root,
            )?;
            let tracked_status =
                cmd!("git", "status", "--porcelain=v1").dir(&root).read().map_err(|error| {
                    eyre!("checking the execution tree for route-plan binding: {error}")
                })?;
            routed_result_adapter::ensure_execution_tree_is_clean(&tracked_status)?;
            let selected_gates: Vec<&GateDefinition> =
                plan.selected.iter().map(|planned| &planned.gate).collect();
            routed_result_adapter::ensure_plan_covers_selection(
                &compiled,
                &selected_gates,
                config.verbose,
            )?;
            // Resolve the runner's actual selection base exactly the way
            // `plan_gates` resolves it (subject scope, then --base, then the
            // ambient scope default), and require the plan to match it
            // unconditionally: skipping the comparison when --base is absent
            // would let a foreign-base plan publish under selection
            // authority that did not govern the run (review threads P1
            // timing / FC-SELECTION-BASE-OPTIONAL-SKIP).
            let subject_scope_for_base = config
                .subject
                .as_deref()
                .map(|path| ci_scope::scope_from_subject(&root, path))
                .transpose()?;
            let selection_base = subject_scope_for_base
                .as_ref()
                .map(|scope| scope.base.clone())
                .or_else(|| config.base_ref.clone())
                .unwrap_or_else(|| select_scope_base(&root));
            let resolved_base = cmd!(
                "git",
                "rev-parse",
                "--verify",
                format!("{selection_base}^{{commit}}")
            )
            .dir(&root)
            .read()
            .map(|sha| sha.trim().to_string())
            .map_err(|error| {
                eyre!(
                    "resolving the selection base {selection_base} to bind the route plan: {error}"
                )
            })?;
            routed_result_adapter::ensure_plan_authority_matches_invocation(
                &compiled,
                &config.tier,
                &resolved_base,
                |revision| {
                    cmd!("git", "rev-parse", "--verify", format!("{revision}^{{commit}}"))
                        .dir(&root)
                        .stderr_null()
                        .read()
                        .ok()
                        .map(|sha| sha.trim().to_string())
                },
            )?;
            let output_dir = root.join(routed_result_adapter::ROUTED_RESULTS_DIR);
            fs::create_dir_all(&output_dir).context("Failed to create routed-results directory")?;
            Ok((compiled, output_dir))
        })
        .transpose()?;
    let routed_hosted_identity = if routed_gate_plan.is_some() {
        routed_result_adapter::collect_hosted_identity()?
    } else {
        None
    };

    // Run each gate
    let mut results: Vec<GateResult> = Vec::new();
    let mut tier_summaries: HashMap<String, TierSummary> = HashMap::new();

    let spinner = if config.output_format == OutputFormat::Human {
        let pb = ProgressBar::new(plan.selected.len() as u64);
        pb.set_style(
            ProgressStyle::default_bar()
                .template("{spinner:.green} [{bar:40.cyan/blue}] {pos}/{len} {wide_msg}")
                .unwrap_or_else(|_| ProgressStyle::default_bar())
                .progress_chars("#>-"),
        );
        Some(pb)
    } else {
        None
    };

    for (idx, planned_gate) in plan.selected.iter().enumerate() {
        let gate = &planned_gate.gate;
        if routed_gate_plan.is_some() {
            let status =
                cmd!("git", "status", "--porcelain=v1").dir(&root).read().map_err(|error| {
                    eyre!("checking the execution tree before the next route-plan gate: {error}")
                })?;
            routed_result_adapter::ensure_execution_tree_is_clean(&status)?;
        }
        emit_gate_begin(gate);
        if let Some(ref pb) = spinner {
            pb.set_position(idx as u64);
            pb.set_message(format!("Running {}...", gate.name));
        }

        let mut result =
            run_single_gate(gate, policy, &log_dir, config, plan.staged_tree_oid.as_deref())?;
        // #17151: account for every selected test target before the result is
        // published, so a sweep that stopped early is a countable population in
        // the receipt rather than an invisible absence.
        attach_selected_target_accounting(&mut result, &results, &log_dir);
        emit_gate_end(gate, &result);

        // One executed planned `run` row -> one normalized result (#9156).
        // A quarantined gate is selected but never executes, so it has no
        // planned run row and no result to attribute.
        if let Some((compiled, output_dir)) = &routed_gate_plan
            && !routed_result_adapter::is_quarantine_skipped(gate, config.verbose)
        {
            routed_result_adapter::emit_planned_run_row_result(
                compiled,
                gate,
                &result,
                &root,
                &root.join("target/receipts"),
                output_dir,
                routed_hosted_identity.clone(),
            )
            .with_context(|| format!("normalized routed-gate result failed for {}", gate.name))?;
        }

        // Update tier summary
        let tier_summary = tier_summaries.entry(gate.tier.clone()).or_default();
        tier_summary.total += 1;
        tier_summary.duration_ms += result.duration_ms;
        match result.status.as_str() {
            "pass" => tier_summary.passed += 1,
            "fail" => tier_summary.failed += 1,
            "skip" => tier_summary.skipped += 1,
            _ => {}
        }

        // Print result in human mode
        if let Some(ref pb) = spinner {
            let status_icon = match result.status.as_str() {
                "pass" => "PASS",
                "fail" => "FAIL",
                "skip" => "SKIP",
                "timeout" => "TIME",
                _ => "ERR",
            };
            pb.println(format!(
                "[{:>4}] {} ({:.1}s)",
                status_icon,
                gate.name,
                result.duration_ms as f64 / 1000.0
            ));
        }

        // Check for fail-fast
        if config.fail_fast && is_blocking_gate_status(&result.status) && gate.required {
            if let Some(ref pb) = spinner {
                pb.finish_with_message("Gate failed, stopping (fail-fast mode)");
            }
            results.push(result);
            break;
        }

        // Policy-typed short-circuit (#13698): a failed required gate that
        // declares `short_circuit: true` stops the remaining plan, because no
        // later gate can change the run's red disposition — the remaining work
        // is recorded as typed skip rows (saved work) instead of vanishing from
        // the receipt. Receipts, logs, and the blocking failure are all still
        // produced; nothing becomes advisory and no timeout moved.
        //
        // Scoped to pr_fast plans (#14409 review): merge-gate and nightly
        // plans inherit the focused pr_fast gates, but their remaining tiers
        // are the independent backstop evidence for those runs, so a focused
        // pr_fast failure must let them execute instead of retiring them as
        // skip rows.
        if plan.tier == GateTier::PrFast
            && gate.short_circuit
            && is_blocking_gate_status(&result.status)
            && gate.required
        {
            // The failing gate keeps its plan-order receipt row first; the
            // remaining planned gates follow as typed saved-work rows.
            results.push(result);
            let saved_count = plan.selected.len() - idx - 1;
            for remaining in &plan.selected[idx + 1..] {
                let skip_result = GateResult {
                    gate_name: remaining.gate.name.clone(),
                    tier: remaining.gate.tier.clone(),
                    status: "skip".to_string(),
                    required: Some(remaining.gate.required),
                    duration_ms: 0,
                    command: remaining.gate.command.clone(),
                    exit_code: None,
                    output_summary: Some(format!(
                        "not run: short-circuited by failed required gate '{}'",
                        gate.name
                    )),
                    log_path: None,
                    metrics: None,
                    artifacts: None,
                    first_failure: None,
                    selected_target_accounting: None,
                    // The retired gate's command never started (#13698).
                    command_started: false,
                };
                let tier_summary = tier_summaries.entry(skip_result.tier.clone()).or_default();
                tier_summary.total += 1;
                tier_summary.skipped += 1;
                if let Some(ref pb) = spinner {
                    pb.println(format!(
                        "[{:>4}] {} (short-circuited)",
                        "SKIP", skip_result.gate_name
                    ));
                }
                results.push(skip_result);
            }
            if let Some(ref pb) = spinner {
                pb.finish_with_message(format!(
                    "Gate {} failed; short-circuited {} remaining gate(s)",
                    gate.name, saved_count
                ));
            }
            break;
        }

        results.push(result);
    }

    if let Some(ref pb) = spinner {
        pb.finish_and_clear();
    }

    // Build summary
    let total_duration_ms = start_time.elapsed().as_millis() as u64;
    let passed = results.iter().filter(|r| r.status == "pass").count() as u32;
    let failed = results.iter().filter(|r| r.status == "fail").count() as u32;
    let skipped = results.iter().filter(|r| r.status == "skip").count() as u32;
    let timeout = results.iter().filter(|r| r.status == "timeout").count() as u32;
    let error = results.iter().filter(|r| r.status == "error").count() as u32;

    let blocking_failures = blocking_failure_gate_names(&results);
    let overall_status = determine_overall_status(failed, &blocking_failures);

    let summary = ReceiptSummary {
        total_gates: results.len() as u32,
        passed,
        failed,
        skipped,
        timeout: if timeout > 0 { Some(timeout) } else { None },
        error: if error > 0 { Some(error) } else { None },
        total_duration_ms,
        tier_results: if tier_summaries.is_empty() { None } else { Some(tier_summaries) },
        overall_status: overall_status.to_string(),
        blocking_failures: if blocking_failures.is_empty() {
            None
        } else {
            Some(blocking_failures)
        },
        aggregate_metrics: None, // Could aggregate test counts etc.
    };
    let agent_receipt = Some(build_agent_receipt(&root, &results, plan));

    Ok(Receipt {
        schema_version: GATES_RECEIPT_SCHEMA_VERSION.to_string(),
        metadata,
        gates: results,
        summary,
        agent_receipt,
        diff_config: None,
    })
}

fn emit_gate_begin(gate: &GateDefinition) {
    println!(
        "BEGIN gate={} timeout={} command={}",
        gate.name,
        gate.timeout_seconds,
        gate.command.trim()
    );
}

/// #17151: account for every test target the sweep selected.
///
/// The compile-only sibling gate enumerates the test targets cargo built for
/// this sweep (`Executable` lines) and this gate's log enumerates the ones
/// cargo actually ran (`Running` lines). Comparing cargo's own two censuses
/// accounts for every selected target: the difference is the population a
/// truncated sweep skipped.
///
/// A gate that publishes a healthy sweep it did not perform is the masking this
/// control exists to prevent, so an incomplete sweep that would otherwise be
/// published as `pass` is published as `fail` with the skipped population
/// named. An incomplete sweep that is already `fail` keeps its status — there
/// the accounting adds attribution, not a second verdict.
fn attach_selected_target_accounting(
    result: &mut GateResult,
    completed: &[GateResult],
    log_dir: &Path,
) {
    // Only this routed gate declares the paired census contract. Missing
    // evidence must not certify a healthy sweep, nor affect unrelated gates.
    if result.gate_name != "unit_routed_full" || !result.command_started {
        return;
    }
    let accounting = (|| {
        let build = completed.iter().find(|gate| {
            gate.gate_name == "unit_routed_full_build"
                && gate.status == "pass"
                && gate.command.trim_end().strip_suffix(" --no-run")
                    == Some(result.command.trim_end())
        })?;
        let build_census = read_gate_target_census(log_dir, &build.gate_name)?;
        let run_census = read_gate_target_census(log_dir, &result.gate_name)?;
        account_selected_targets(build_census, run_census)
    })();
    let Some(accounting) = accounting else {
        if result.status == "pass" {
            result.status = "fail".to_string();
            if let Some(metrics) = result.metrics.as_mut() {
                metrics.tests_total = None;
                metrics.tests_passed = None;
                metrics.tests_failed = None;
                metrics.tests_ignored = None;
            }
            result.output_summary = Some(
                "selected-target accounting unavailable: missing or invalid paired census"
                    .to_string(),
            );
        }
        return;
    };
    if !accounting.complete && result.status == "pass" {
        result.status = "fail".to_string();
        if let Some(metrics) = result.metrics.as_mut() {
            metrics.tests_total = None;
            metrics.tests_passed = None;
            metrics.tests_failed = None;
            metrics.tests_ignored = None;
        }
        result.output_summary = Some(format!(
            "incomplete test sweep: {}; the gate reported a healthy sweep it did not perform",
            accounting.summary()
        ));
    }
    result.selected_target_accounting = Some(accounting);
}

/// Read one gate's cargo test-target census from its complete on-disk log.
///
/// The stdout retained for the receipt is truncated to the last
/// [`MAX_GATE_OUTPUT_BYTES`], so the census is streamed from the whole file:
/// a truncated log would undercount the executed population and report a
/// complete sweep as skipped.
fn read_gate_target_census(log_dir: &Path, gate_name: &str) -> Option<TargetCensus> {
    let log_path = log_dir.join(format!("{gate_name}.log"));
    let file = fs::File::open(&log_path).ok()?;
    let reader = std::io::BufReader::new(file);
    census_test_targets_from_reader(reader).ok()
}

fn emit_gate_end(gate: &GateDefinition, result: &GateResult) {
    let exit = result.exit_code.map_or_else(|| "none".to_string(), |code| code.to_string());
    println!(
        "END gate={} status={} exit={} duration_ms={}",
        gate.name, result.status, exit, result.duration_ms
    );
}

/// Phase-1 agent-facing receipt shape contract (Issue #5020):
/// keep this as a stable, minimal JSON slice consumed by CI artifacts.
fn build_agent_receipt(root: &Path, results: &[GateResult], plan: &GatePlan) -> AgentReceipt {
    let scope_output = plan.scope.clone();
    let gate_status_by_name: HashMap<String, String> =
        results.iter().map(|result| (result.gate_name.clone(), result.status.clone())).collect();
    let selected_lanes = scope_output
        .as_ref()
        .map(|scope| {
            let standard = scope.selected_lanes.iter().map(|lane| {
                let explanation = scope.explanations.get(&lane.lane).cloned().unwrap_or_default();
                let reason = if explanation.is_empty() {
                    lane.reason.clone()
                } else {
                    format!("{} — {}", lane.reason, explanation)
                };
                AgentLane {
                    name: lane.lane.clone(),
                    reason,
                    status: gate_status_by_name
                        .get(&lane.lane)
                        .cloned()
                        .unwrap_or_else(|| "not_run".to_string()),
                }
            });
            let heavy = scope.selected_heavy_lanes.iter().map(|lane| AgentLane {
                name: lane.lane.clone(),
                reason: lane.reason.clone(),
                status: gate_status_by_name
                    .get(&lane.lane)
                    .cloned()
                    .unwrap_or_else(|| "not_run".to_string()),
            });
            standard.chain(heavy).collect()
        })
        .unwrap_or_default();
    let (failures, next_actions) = failure_guidance(results);
    let advisories = commit_advisories(results);
    let sha = git_stdout_with_worktree_fallback(root, &["rev-parse", "HEAD"]).unwrap_or_default();
    let is_latest = is_latest_commit(root);

    let scope = if let Some(scope) = scope_output {
        AgentScope {
            diff_class: Some(scope.diff_class),
            direct_crates: scope.direct_crates.into_iter().map(|entry| entry.name).collect(),
            reverse_deps: scope.reverse_dep_closure.into_iter().map(|entry| entry.name).collect(),
            architecture_wideners: scope
                .architecture_wideners
                .into_iter()
                .map(|entry| entry.name)
                .collect(),
            risk_tags: scope.risk_tags,
        }
    } else {
        AgentScope::default()
    };

    AgentReceipt {
        sha,
        is_latest,
        tier: plan.tier.to_string(),
        scope,
        selected_lanes,
        failures,
        suggested_next_actions: next_actions,
        plan: Some(agent_plan_receipt(plan)),
        staged_tree_oid: plan.staged_tree_oid.clone(),
        advisories,
    }
}

/// Non-blocking commit-tier findings (`CLASSIFICATION REQUIRED` / `ADVISORY`
/// / `NOT PROVEN`) recovered from `GateResult.output_summary` via
/// [`super::commit_checks::parse_report`]. Blocking findings are already
/// covered by `failure_guidance` above — this only picks up the postures
/// that passed the gate but still have something worth surfacing.
fn commit_advisories(results: &[GateResult]) -> Vec<AgentAdvisory> {
    results
        .iter()
        .filter(|result| result.tier == "commit")
        .filter_map(|result| {
            let report =
                result.output_summary.as_deref().and_then(super::commit_checks::parse_report)?;
            if report.posture.is_blocking() {
                return None;
            }
            Some(AgentAdvisory {
                lane: result.gate_name.clone(),
                posture: report.posture.label().to_string(),
                summary: report.result,
                why: report.why,
                affected: report.affected,
                fix: report.fix,
                rerun: report.rerun,
                what_remains: report.what_remains,
            })
        })
        .collect()
}

fn agent_plan_receipt(plan: &GatePlan) -> AgentPlanReceipt {
    AgentPlanReceipt {
        base: plan.base.clone(),
        diff_class: plan.scope.as_ref().map(|scope| scope.diff_class.clone()),
        scope_ok: plan.scope_ok,
        fallback_used: plan.fallback_used,
        fallback_reason: plan.fallback_reason.clone(),
        package_args: plan.package_args.clone(),
        selected: plan
            .selected
            .iter()
            .map(|planned| AgentPlannedGate {
                name: planned.gate.name.clone(),
                role: planned.role,
                reason: planned.reason.clone(),
            })
            .collect(),
        skipped: plan
            .skipped
            .iter()
            .map(|skipped| AgentSkippedGate {
                name: skipped.name.clone(),
                role: skipped.role,
                reason: skipped.reason.clone(),
            })
            .collect(),
    }
}

fn failure_guidance(results: &[GateResult]) -> (Vec<AgentFailure>, Vec<String>) {
    let failures: Vec<AgentFailure> = results
        .iter()
        .filter(|result| is_blocking_gate_status(&result.status) && result.required.unwrap_or(true))
        .map(|result| {
            let base_summary =
                format!("Gate '{}' ended with status '{}'", result.gate_name, result.status);
            // Augment summary with first_failure details when available
            let summary = match &result.first_failure {
                Some(ff) => {
                    let mut parts = vec![base_summary];
                    if let Some(test) = &ff.test {
                        parts.push(format!("  test:  {}", test));
                    }
                    if let Some(site) = &ff.site {
                        parts.push(format!("  site:  {}", site));
                    }
                    if let Some(msg) = &ff.message {
                        parts.push(format!("  msg:   {}", msg));
                    }
                    parts.join("\n")
                }
                None => base_summary,
            };

            // Commit-tier gates carry a structured CheckReport behind a
            // marker line in output_summary (see commit_checks::CheckReport
            // ::render) — recover it to enrich the failure with posture,
            // affected files, and a mechanical fix when one exists. Every
            // other gate simply has no marker, so `report` is `None` and
            // this falls back to the generic summary/posture unchanged.
            let report =
                result.output_summary.as_deref().and_then(super::commit_checks::parse_report);
            // `result.command` for a commit-tier gate is the internal
            // dispatch string `cargo xtask commit-check <name>` — matched
            // by prefix inside run_single_gate, never a real CLI subcommand
            // — so using it verbatim as a "reproduce this" instruction
            // would tell an agent to run something that doesn't exist.
            // `CheckReport.rerun` is always the real, CLI-invocable command
            // (`cargo xtask gates --tier commit --staged --gate <name>`),
            // so prefer it whenever a report is available.
            let repro = match &report {
                Some(r) => r.rerun.clone(),
                None => format!("{} # gate={}", result.command, result.gate_name),
            };
            AgentFailure {
                lane: result.gate_name.clone(),
                summary: match &report {
                    Some(r) => format!("{} — {}", r.result, r.why),
                    None => summary,
                },
                repro,
                posture: report
                    .as_ref()
                    .map(|r| r.posture.label().to_string())
                    .unwrap_or_else(default_blocked_posture),
                affected: report.as_ref().map(|r| r.affected.clone()).unwrap_or_default(),
                fix: report.and_then(|r| r.fix),
            }
        })
        .collect();
    let next_actions = if failures.is_empty() {
        vec!["No blocking failures detected. Proceed with review or merge flow.".to_string()]
    } else {
        failures
            .iter()
            .map(|failure| {
                // Reuse the already-correct `repro` rather than
                // reconstructing `cargo xtask gates --gate <lane>` here —
                // that reconstruction is wrong for two real cases: a
                // commit-tier gate needs `--staged` (the bug this fixes),
                // and a rust_scoped pr_fast gate needs `--base` to resolve
                // `{package_args}` (see the placeholder guard in
                // run_single_gate) — `repro` already accounts for both.
                format!(
                    "Reproduce and fix gate '{}' locally, then rerun: {}",
                    failure.lane, failure.repro
                )
            })
            .collect()
    };
    (failures, next_actions)
}

fn is_latest_commit(root: &Path) -> bool {
    // In detached HEAD (PR runs), @{upstream} fails with "HEAD does not point to a branch".
    // Suppress stderr so that message does not leak into CI output.
    let upstream = match git_stdout_with_worktree_fallback(
        root,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{upstream}"],
    ) {
        Ok(value) => value,
        Err(_) => return true,
    };
    let head = git_stdout_with_worktree_fallback(root, &["rev-parse", "HEAD"]).ok();
    let upstream_sha = git_stdout_with_worktree_fallback(root, &["rev-parse", &upstream]).ok();
    match (head, upstream_sha) {
        (Some(head), Some(upstream_sha)) => head.trim() == upstream_sha.trim(),
        _ => true,
    }
}

/// Compute the receipt scope for an already-resolved `base` ref.
///
/// The changed-path diff is delegated to `change_set::resolve_change_set`
/// (#3985 Slice 2) instead of a private `git diff --name-only {base}...HEAD`
/// call — `base` here is always a concrete, already-existing ref (resolved
/// by [`select_scope_base`]), so `resolve_change_set`'s `base != "auto"`
/// arm tries it first and returns it unchanged; the shared resolver's
/// two-dot fallback is a strict safety-net addition (unreachable for any
/// ancestor-related base, which every `select_scope_base` candidate is).
/// `ci_scope::classify_files`/`ScopeOutput` remain the untouched
/// classification brain.
fn compute_scope_output(root: &Path, base: &str) -> Result<ScopeOutput> {
    let identity =
        ArtifactIdentity::CommitRange { base: base.to_string(), head: "HEAD".to_string() };
    let resolved = change_set::resolve_change_set(identity, root)
        .with_context(|| format!("Failed to read changed files for base '{base}'"))?;
    let changed_files = resolved.changed_paths;
    let head_sha = resolved
        .head_sha
        .ok_or_else(|| eyre!("resolve_change_set did not resolve a head SHA for CommitRange"))?;

    let metadata_raw = cmd("cargo", ["metadata", "--format-version=1", "--no-deps"])
        .dir(root)
        .read()
        .context("Failed to load cargo metadata for agent receipt scope")?;
    let metadata: serde_json::Value =
        serde_json::from_str(&metadata_raw).context("Failed to parse cargo metadata JSON")?;

    let workspace_root = root.to_string_lossy().replace('\\', "/");
    let mut scope = ci_scope::classify_files(&changed_files, &metadata, &workspace_root)?;
    scope.base = base.to_string();
    scope.head_sha = head_sha;
    scope.changed_files = changed_files;
    Ok(scope)
}

/// Resolve the base ref used for PR-fast scope computation.
///
/// The CI-context-specific candidates (`CI_SCOPE_BASE`, `GITHUB_BASE_REF`)
/// stay local to this function — they are not part of the generic
/// mechanical chain `change_set::resolve_change_set` owns. Once those are
/// exhausted, the generic main-first fallback chain (previously a private
/// `["origin/master", "origin/main", "origin/HEAD", "master", "main",
/// "HEAD~1"]` copy here) is delegated to the shared resolver (#3985 Slice
/// 2) via `base: "auto"`, dropping the stale `origin/master`/`master`
/// candidates the shared resolver deliberately never tries. `origin/master`
/// does not exist on this remote (verified in `change_set.rs`'s module
/// docs), so on the live repository this candidate list already resolved
/// to `origin/main` before this change and still does — see the parity
/// test in `change_set.rs`. Falls back to `"HEAD"` (not an error) when
/// nothing resolves, matching the prior behavior of this function.
fn select_scope_base(root: &Path) -> String {
    let env_candidates = [
        std::env::var("CI_SCOPE_BASE").ok(),
        std::env::var("GITHUB_BASE_REF").ok().map(|name| format!("origin/{name}")),
        std::env::var("GITHUB_BASE_REF").ok(),
    ];
    for candidate in env_candidates.into_iter().flatten() {
        // Suppress stderr: in shallow clones "HEAD~1" does not exist and git prints
        // "fatal: Needed a single revision" to stderr, polluting CI output.
        let exists =
            cmd("git", ["rev-parse", "--verify", &candidate]).dir(root).stderr_null().run().is_ok();
        if exists {
            return candidate;
        }
    }

    let identity =
        ArtifactIdentity::CommitRange { base: "auto".to_string(), head: "HEAD".to_string() };
    match change_set::resolve_change_set(identity, root) {
        Ok(resolved) => match resolved.identity {
            ArtifactIdentity::CommitRange { base, .. } => base,
            ArtifactIdentity::StagedTree { .. } => "HEAD".to_string(),
        },
        Err(_) => "HEAD".to_string(),
    }
}

/// Gate-policy command string routed to the in-process `check-version-sync`
/// task instead of a subprocess.
///
/// Spawning `bash scripts/check-version-sync.sh` from inside `xtask` starts a
/// nested `cargo xtask` build, which in turn started a second nested
/// `cargo run -p perl-ci-hygiene` build — two extra Cargo invocations
/// contending for the same target-dir lock as the `xtask` process already
/// holding it. The in-process branch calls the identical terminal function
/// (`perl_ci_hygiene::version_sync::check`) with the repo root, so the check
/// itself is unchanged.
///
/// `.ci/gate-policy.yaml` must spell the command exactly this way or the
/// branch silently stops matching and the nested build returns. That binding
/// is enforced by `version_sync_gate_command_matches_gate_policy`.
const VERSION_SYNC_GATE_COMMAND: &str = "bash scripts/check-version-sync.sh";

/// Run a single gate and capture its result
fn run_single_gate(
    gate: &GateDefinition,
    policy: &GatePolicy,
    log_dir: &std::path::Path,
    config: &GateRunnerConfig,
    staged_tree_oid: Option<&str>,
) -> Result<GateResult> {
    let start = Instant::now();
    let log_path = log_dir.join(format!("{}.log", gate.name));

    // Apply global environment variables
    for (key, value) in &policy.global.environment {
        // SAFETY: Single-threaded xtask binary
        unsafe {
            std::env::set_var(key, value);
        }
    }

    // Determine timeout
    let timeout_secs = gate.timeout_seconds;
    // Note: timeout enforcement could be added using process timeout

    // Execute command
    let command = gate.command.trim();

    // Guard: detect unresolved {package_args} placeholder. This happens when
    // a rust_scoped gate is invoked via --gate <name> without --base (the static
    // gate plan path does not call render_package_args). Passing the literal string
    // "{package_args}" to cargo test would be silently treated as a test-name filter,
    // running zero tests and exiting 0 — a false-pass that defeats the gate entirely.
    if command.contains("{package_args}") {
        bail!(
            "Gate '{}' command still contains '{{package_args}}' placeholder — \
             this gate has planning.role=rust_scoped and must be run via \
             `cargo xtask gates --tier pr-fast --base <ref>` (not --gate) so that \
             ci-scope can resolve the package set. \
             Running with an unresolved placeholder would silently pass with zero tests.",
            gate.name
        );
    }

    // Handle quarantined gates
    if gate.quarantine && !config.verbose {
        // Skip quarantined gates unless verbose mode
        return Ok(GateResult {
            gate_name: gate.name.clone(),
            tier: gate.tier.clone(),
            status: "skip".to_string(),
            required: Some(gate.required),
            duration_ms: 0,
            command: command.to_string(),
            exit_code: None,
            output_summary: Some("Quarantined - skipped".to_string()),
            log_path: None,
            metrics: None,
            artifacts: None,
            first_failure: None,
            selected_target_accounting: None,
            command_started: false,
        });
    }

    if command == "cargo xtask fmt --check" {
        return run_internal_xtask_gate(gate, &log_path, command, start, || {
            super::fmt::run(true, None)
        });
    }

    if command == "cargo xtask fmt" {
        return run_internal_xtask_gate(gate, &log_path, command, start, || {
            super::fmt::run(false, None)
        });
    }

    if command == VERSION_SYNC_GATE_COMMAND {
        return run_internal_xtask_gate(gate, &log_path, command, start, || {
            super::check_version_sync::run()
        });
    }

    if command == "just ci-publish-closure" || command == "cargo xtask publish-closure" {
        return run_internal_xtask_gate(gate, &log_path, command, start, || {
            super::publish_closure::run(None)
        });
    }

    if command == "just ci-publish-manifest-check"
        || command == "cargo xtask publish-manifest-check"
    {
        return run_internal_xtask_gate(gate, &log_path, command, start, || {
            super::publish_manifest_check::run()
        });
    }

    if command == "just ci-layer-check" || command == "cargo xtask layer-check" {
        return run_internal_xtask_gate(gate, &log_path, command, start, || {
            super::layer_check::run()
        });
    }

    if command == "just ci-published-crate-count" || command == "cargo xtask published-crate-count"
    {
        return run_internal_xtask_gate(gate, &log_path, command, start, || {
            super::count_ratchet::run()
        });
    }

    if command
        == "cargo build --release -p perllsp --bin perllsp --locked && cargo xtask smoke inline-completion --binary target/release/perllsp"
    {
        return run_internal_xtask_gate(gate, &log_path, command, start, || {
            cmd("cargo", ["build", "--release", "-p", "perllsp", "--bin", "perllsp", "--locked"])
                .run()
                .context("Failed to build release perllsp binary for inline-completion smoke")?;
            super::inline_completion_smoke::run(PathBuf::from("target/release/perllsp"))
        });
    }

    if command
        == "cargo xtask inline-completion-quality --receipt target/receipts/inline-completion-quality.json"
    {
        return run_internal_xtask_gate(gate, &log_path, command, start, || {
            super::inline_completion_quality::run(PathBuf::from(
                "target/receipts/inline-completion-quality.json",
            ))
        });
    }

    // Commit-tier staged checks (issue #3786): `.ci/gate-policy.yaml` names
    // each one `cargo xtask commit-check <name>`. Dispatched in-process
    // (like the internal gates above) rather than shelled out, so the
    // 9-check tier stays well inside its sub-30s budget.
    if let Some(check_name) = command.strip_prefix("cargo xtask commit-check ") {
        let check_name = check_name.trim().to_string();
        // Pass the OID `plan_gates` already captured (not re-derived here)
        // so the check inspects the exact snapshot the receipt records —
        // see `commit_checks::run_named_check`'s doc comment.
        let staged_tree_oid = staged_tree_oid.map(str::to_string);
        return run_internal_commit_check(gate, &log_path, command, start, || {
            super::commit_checks::run_named_check(&check_name, staged_tree_oid.as_deref())
        });
    }

    let execution = run_shell_command_with_retries(
        command,
        &log_path,
        timeout_secs,
        gate.retry_count,
        policy.flake_policy.as_ref().map_or(MAX_GATE_RETRIES, |flake| flake.max_retries),
        &gate.name,
    );
    let duration_ms = start.elapsed().as_millis() as u64;

    match execution {
        Ok(execution) => {
            let status = if execution.timed_out {
                "timeout".to_string()
            } else if execution.exit_code == 0 {
                "pass".to_string()
            } else {
                "fail".to_string()
            };

            // Extract output summary (last 10 lines or error message)
            let output_summary = extract_output_summary(&execution.stdout, 10);

            // Parse metrics if this is a test gate. Whether the test binary
            // was reached (#11797) is orthogonal to whether the summary was
            // parseable: a compile-timeout for a cargo test command produces
            // no summary at all but still deserves an explicit false in the
            // receipt so a reviewer can tell it from an intra-test hang.
            // A retained summary describes only one observed test binary. On failure or
            // timeout, publishing its counts can claim zero failures despite a later
            // failing binary. Keep execution evidence below, not partial numeric totals.
            //
            // The parsed evidence comes from the gate's complete on-disk log,
            // not from the retained stdout tail: `read_gate_output` keeps only
            // the last 4 MiB, and a routed sweep's log grows with the number of
            // selected targets (#17151), so the tail can be missing the sweep's
            // first failure and most of its per-target summaries entirely.
            let complete_log = if (status == "pass" && gate.tags.contains(&"test".to_string()))
                || (status == "fail" && is_cargo_test_command(command))
            {
                read_complete_gate_log(&log_path)
            } else {
                None
            };
            let parsed_output = complete_log.as_deref().unwrap_or(&execution.stdout);
            let mut metrics = if status == "pass" && gate.tags.contains(&"test".to_string()) {
                complete_log.as_deref().and_then(parse_test_metrics)
            } else {
                None
            };
            // Scan the gate's full on-disk log rather than the retained
            // stdout tail: `read_gate_output` keeps only the last 4 MiB, so
            // an early `running N tests` preamble can scroll out of the tail
            // before an intra-test hang produces any summary footer, which
            // would misclassify the hang as a compile-only overrun.
            if let Some(reached) = execution
                .test_execution_reached_attempts
                .last()
                .and_then(|evidence| evidence.test_execution_reached)
            {
                metrics.get_or_insert_with(GateMetrics::default).test_execution_reached =
                    Some(reached);
            }
            if !execution.test_execution_reached_attempts.is_empty() {
                metrics.get_or_insert_with(GateMetrics::default).test_execution_reached_attempts =
                    execution.test_execution_reached_attempts.clone();
            }

            // For failing cargo test gates, extract the first failure details
            let first_failure = if status == "fail" && is_cargo_test_command(command) {
                parse_first_failure(parsed_output, execution.exit_code)
            } else {
                None
            };

            Ok(GateResult {
                gate_name: gate.name.clone(),
                tier: gate.tier.clone(),
                status,
                required: Some(gate.required),
                duration_ms,
                command: command.to_string(),
                exit_code: Some(execution.exit_code),
                output_summary: Some(output_summary),
                log_path: Some(format!("logs/{}.log", gate.name)),
                metrics,
                artifacts: if gate.artifacts.is_empty() {
                    None
                } else {
                    Some(gate.artifacts.clone())
                },
                first_failure,
                selected_target_accounting: None,
                command_started: true,
            })
        }
        Err(e) => {
            let duration_ms = start.elapsed().as_millis() as u64;
            let metrics = if e.test_execution_reached_attempts.is_empty() {
                None
            } else {
                let test_execution_reached = e
                    .test_execution_reached_attempts
                    .last()
                    .and_then(|evidence| evidence.test_execution_reached);
                Some(GateMetrics {
                    test_execution_reached,
                    test_execution_reached_attempts: e.test_execution_reached_attempts.clone(),
                    ..GateMetrics::default()
                })
            };
            Ok(GateResult {
                gate_name: gate.name.clone(),
                tier: gate.tier.clone(),
                status: "error".to_string(),
                required: Some(gate.required),
                duration_ms,
                command: command.to_string(),
                exit_code: None,
                output_summary: Some(format!("Execution error: {}", e)),
                log_path: log_path.exists().then(|| format!("logs/{}.log", gate.name)),
                metrics,
                artifacts: None,
                first_failure: None,
                selected_target_accounting: None,
                // The shell failure carries whether the child spawned before
                // the failure, so a post-start error is never published as
                // never-started (review thread FC-ADAPTER-ERROR-FLATTEN).
                command_started: e.child_started,
            })
        }
    }
}

#[derive(Debug)]
pub(crate) struct ShellExecutionResult {
    pub(crate) stdout: String,
    pub(crate) exit_code: i32,
    pub(crate) timed_out: bool,
    pub(crate) test_execution_reached_attempts: Vec<TestExecutionAttemptEvidence>,
}

#[derive(Debug)]
struct ShellExecutionFailure {
    message: String,
    test_execution_reached_attempts: Vec<TestExecutionAttemptEvidence>,
    /// Whether the child process spawned before the failure: pre-spawn
    /// configuration or spawn errors never started the command, while
    /// post-spawn wait/trailer failures did (review thread
    /// FC-ADAPTER-ERROR-FLATTEN).
    child_started: bool,
}

impl ShellExecutionFailure {
    fn new(
        error: GateShellError,
        test_execution_reached_attempts: Vec<TestExecutionAttemptEvidence>,
    ) -> Self {
        Self {
            message: format!("{:#}", error.report),
            test_execution_reached_attempts,
            child_started: error.child_started,
        }
    }

    fn message(message: String) -> Self {
        Self { message, test_execution_reached_attempts: Vec::new(), child_started: false }
    }
}

impl std::fmt::Display for ShellExecutionFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

/// Run a gate command, retrying only when an attempt is killed by the
/// watchdog (`timed_out`), up to `retry_count` additional attempts.
///
/// Why timeouts only, and why this is not masking (#10023): the four
/// observed race-family gates (`unit_lsp_full` 420s, `unit_parser_stack_full`
/// 180s, `inline_completion_registration`/`core` 150s, `unit_dap_support_full`
/// 300s) all failed with exit 124 at the exact budget while their captured
/// logs held compiler warnings and zero test output — the budget was
/// consumed by a cold-cache dependency rebuild, not by a test. Genuine test
/// hangs remain bounded by the in-test ceilings (e.g. the parse-worker
/// barrier's 1-minute labeled assert, #3812), so a watchdog timeout retried
/// once is a compile-overrun remedy, not a hang hider. A non-zero test
/// exit (`fail`) is never retried — a real assertion failure must stay red.
///
/// Each attempt truncates the gate log; when more than one attempt ran, a
/// trailer records the attempt count and the receipt retains bounded per-attempt
/// test-binary reach evidence so earlier compile-only attempts are not erased.
fn run_shell_command_with_retries(
    command: &str,
    log_path: &Path,
    timeout_secs: u64,
    retry_count: u32,
    configured_retry_limit: u32,
    gate_name: &str,
) -> std::result::Result<ShellExecutionResult, ShellExecutionFailure> {
    if configured_retry_limit > MAX_GATE_RETRIES {
        return Err(ShellExecutionFailure::message(format!(
            "configured retry limit {configured_retry_limit} exceeds supported safety ceiling {MAX_GATE_RETRIES}"
        )));
    }
    if retry_count > configured_retry_limit {
        return Err(ShellExecutionFailure::message(format!(
            "gate {gate_name} retry_count {retry_count} exceeds configured limit {configured_retry_limit}"
        )));
    }
    let total_attempts = retry_count.checked_add(1).ok_or_else(|| {
        ShellExecutionFailure::message(format!(
            "gate {gate_name} retry_count overflows the attempt count"
        ))
    })?;
    let mut attempt = 1u32;
    let mut timeouts_seen = 0u32;
    let mut test_execution_reached_attempts = Vec::new();
    loop {
        let mut execution = run_shell_command_with_timeout(command, log_path, timeout_secs)
            .map_err(|error| {
                ShellExecutionFailure::new(error, test_execution_reached_attempts.clone())
            })?;
        if is_cargo_test_command(command) {
            test_execution_reached_attempts
                .push(attempt_reach_evidence(attempt, command, log_path));
        }
        if execution.timed_out {
            timeouts_seen += 1;
            let trailer = append_retry_trailer(
                log_path,
                gate_name,
                attempt,
                total_attempts,
                "watchdog timeout",
            )
            .map_err(|error| ShellExecutionFailure {
                message: format!("{error:#}"),
                test_execution_reached_attempts: test_execution_reached_attempts.clone(),
                // The command executed (it timed out); only its log trailer
                // write failed (review thread FC-ADAPTER-ERROR-FLATTEN).
                child_started: true,
            })?;
            execution.stdout.push_str(&trailer);
            // A watchdog does not erase an assertion failure already emitted by
            // this attempt. Preserve its timeout status/log instead of retrying
            // into a misleading green receipt. Unreadable evidence also refuses
            // a retry for Cargo test commands.
            let retryable = attempt < total_attempts
                && (!is_cargo_test_command(command)
                    || read_complete_gate_log(log_path).is_some_and(|output| {
                        !observed_test_failure(&output, execution.exit_code)
                    }));
            if attempt < total_attempts && retryable {
                eprintln!(
                    "gate {gate_name} timed out after {timeout_secs}s on attempt {attempt}; \
                     retrying ({}/{total_attempts})",
                    attempt + 1
                );
                attempt += 1;
                continue;
            }
        } else if timeouts_seen > 0 {
            // `run_shell_command_with_timeout` reads the log back as `stdout`
            // before this trailer exists, so mirror it into the returned
            // stdout — the receipt's output summary must show the retry. The
            // label reflects the FINAL attempt's own outcome: a nonzero exit
            // after an earlier timeout is still a failure, never "passed".
            let outcome = if execution.exit_code == 0 {
                "passed after earlier watchdog timeout(s)".to_string()
            } else {
                format!("exited {} after earlier watchdog timeout(s)", execution.exit_code)
            };
            let trailer =
                append_retry_trailer(log_path, gate_name, attempt, total_attempts, &outcome)
                    .map_err(|error| ShellExecutionFailure {
                        message: format!("{error:#}"),
                        test_execution_reached_attempts: test_execution_reached_attempts.clone(),
                        // The command executed; only its log trailer write
                        // failed (review thread FC-ADAPTER-ERROR-FLATTEN).
                        child_started: true,
                    })?;
            execution.stdout.push_str(&trailer);
        }
        execution.test_execution_reached_attempts = test_execution_reached_attempts;
        return Ok(execution);
    }
}

fn observed_test_failure(output: &str, exit_code: i32) -> bool {
    parse_first_failure(output, exit_code).is_some()
        || output.lines().any(|line| {
            let plain = console::strip_ansi_codes(line);
            let line = plain.trim_start();
            line.starts_with("error: test failed, to rerun pass")
                || line.starts_with("error: process didn't exit successfully")
                || (line.starts_with("test result:")
                    && extract_number(line, "failed").is_some_and(|count| count > 0))
        })
}

fn attempt_reach_evidence(
    attempt: u32,
    command: &str,
    log_path: &Path,
) -> TestExecutionAttemptEvidence {
    let test_execution_reached = log_reaches_test_execution(command, log_path).ok().flatten();
    TestExecutionAttemptEvidence { attempt, test_execution_reached }
}

/// Append an attempt trailer to the gate log. Each fresh attempt truncates
/// the file, so the trailer on the FINAL attempt's log is the only durable
/// record of the retry history that produced it.
fn append_retry_trailer(
    log_path: &Path,
    gate_name: &str,
    attempt: u32,
    total_attempts: u32,
    outcome: &str,
) -> Result<String> {
    use std::io::Write as _;
    let mut file = fs::OpenOptions::new().append(true).open(log_path).with_context(|| {
        format!("Failed to open gate log for retry trailer: {}", log_path.display())
    })?;
    let trailer =
        format!("\n==== gate {gate_name} attempt {attempt}/{total_attempts}: {outcome} ====\n");
    file.write_all(trailer.as_bytes()).context("Failed to write gate log retry trailer")?;
    Ok(trailer)
}

const MAX_GATE_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;

/// Run one shell command under the watchdog, truncating-and-reading the log.
///
/// `pub(crate)` so the `lsp_smoke` atomic child harness (#8063) reuses the
/// exact per-child timeout semantics the gate runner enforces (GNU `timeout`
/// wrapping plus the Rust watchdog backstop) instead of a second, drifting
/// implementation.
/// Shell execution failure carrying whether the child process had spawned
/// when the error occurred: pre-spawn errors (log setup, spawn) never
/// started the command, post-spawn errors (wait) did. The routed adapter
/// binds this start state so a post-start `error` is never published as
/// never-started (review thread FC-ADAPTER-ERROR-FLATTEN).
#[derive(Debug)]
pub(crate) struct GateShellError {
    pub(crate) report: color_eyre::Report,
    pub(crate) child_started: bool,
}

impl From<GateShellError> for color_eyre::Report {
    fn from(error: GateShellError) -> Self {
        error.report
    }
}

impl std::fmt::Display for GateShellError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{:#}", self.report)
    }
}

pub(crate) fn run_shell_command_with_timeout(
    command: &str,
    log_path: &Path,
    timeout_secs: u64,
) -> Result<ShellExecutionResult, GateShellError> {
    run_shell_command_with_timeout_in(command, log_path, timeout_secs, None)
}

/// [`run_shell_command_with_timeout`] with an optional working directory for
/// the spawned shell (#8063): behavior children execute the prebuilt test
/// binary from the package directory cargo would have used, so direct
/// execution stays environment-equivalent to `cargo test`.
pub(crate) fn run_shell_command_with_timeout_in(
    command: &str,
    log_path: &Path,
    timeout_secs: u64,
    current_dir: Option<&Path>,
) -> Result<ShellExecutionResult, GateShellError> {
    // Everything before a successful spawn is a pre-start error: the command
    // never ran.
    let child_started = false;
    let log_file = fs::File::create(log_path)
        .with_context(|| format!("Failed to create log file: {}", log_path.display()))
        .map_err(|report| GateShellError { report, child_started })?;
    let log_file_err = log_file
        .try_clone()
        .with_context(|| format!("Failed to clone log file handle: {}", log_path.display()))
        .map_err(|report| GateShellError { report, child_started })?;

    let mut process = shell_command_process(command, timeout_secs);
    // Test fixtures select their own repositories. Hook-local Git inputs must
    // not redirect their init/config/index operations into the real checkout.
    // Keep the parent's context, and preserve it for staged commit-check gates.
    if is_cargo_test_command(command) {
        process = crate::git_environment::isolate(process);
    }
    if let Some(dir) = current_dir {
        process.current_dir(dir);
    }
    let mut child = process
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_file_err))
        .spawn()
        .with_context(|| format!("Failed to spawn gate command: {command}"))
        .map_err(|report| GateShellError { report, child_started })?;

    // From here on the child exists: any failure is post-start.
    let child_started = true;
    let start = Instant::now();
    let mut last_heartbeat = start;
    let timeout = shell_command_watchdog_timeout(timeout_secs);

    // Poll until the process exits or the deadline elapses.
    // Capture exit_code inside the loop so the timed-out branch never calls
    // wait() a second time (which would be a double-wait and returns an error
    // on Windows). Synthetic exit code 124 follows the GNU timeout(1) convention.
    let (watchdog_timed_out, exit_code) = loop {
        if let Some(status) = child
            .try_wait()
            .context("Failed waiting on gate process")
            .map_err(|report| GateShellError { report, child_started })?
        {
            break (false, status.code().unwrap_or(-1));
        }
        if start.elapsed() >= timeout {
            terminate_shell_command(&mut child);
            child.wait().ok();
            break (true, 124_i32);
        }
        if last_heartbeat.elapsed() >= Duration::from_secs(30) {
            println!(
                "gate command still running elapsed_ms={} timeout_seconds={}",
                start.elapsed().as_millis(),
                timeout_secs
            );
            last_heartbeat = Instant::now();
        }
        thread::sleep(Duration::from_millis(100));
    };

    let timed_out = watchdog_timed_out || exit_code == 124;
    println!(
        "gate command exited exit_code={} timed_out={} elapsed_ms={} log_path={}",
        exit_code,
        timed_out,
        start.elapsed().as_millis(),
        log_path.display()
    );

    let stdout = read_gate_output(log_path);

    Ok(ShellExecutionResult {
        stdout,
        exit_code,
        timed_out,
        test_execution_reached_attempts: Vec::new(),
    })
}

fn read_gate_output(log_path: &Path) -> String {
    let metadata = match fs::metadata(log_path) {
        Ok(metadata) => metadata,
        Err(_) => return String::new(),
    };

    if metadata.len() <= MAX_GATE_OUTPUT_BYTES {
        return fs::read_to_string(log_path).unwrap_or_default();
    }

    let tail_start = metadata.len().saturating_sub(MAX_GATE_OUTPUT_BYTES);
    let mut file = match fs::File::open(log_path) {
        Ok(file) => file,
        Err(_) => return String::new(),
    };

    if file.seek(SeekFrom::Start(tail_start)).is_err() {
        return String::new();
    }

    let mut bytes = Vec::with_capacity(MAX_GATE_OUTPUT_BYTES as usize);
    if file.read_to_end(&mut bytes).is_err() {
        return String::new();
    }

    let mut tail = String::from_utf8_lossy(&bytes).into_owned();
    if tail_start > 0
        && let Some(first_newline) = tail.find('\n')
    {
        tail = tail[first_newline + 1..].to_string();
    }

    format!(
        "[gate log truncated to last {} bytes of {}]\n{}",
        MAX_GATE_OUTPUT_BYTES,
        metadata.len(),
        tail
    )
}

/// Read a gate's complete on-disk log.
///
/// [`read_gate_output`] deliberately keeps only the last
/// [`MAX_GATE_OUTPUT_BYTES`], which is the right shape for a *summary*. It is
/// the wrong shape for the receipt's parsed evidence: a routed sweep's log
/// grows with the number of selected targets (#17151), so the tail can be
/// missing the sweep's first failure and most of its per-target summaries.
///
/// Undecodable bytes are replaced rather than rejected: a gate log can carry
/// arbitrary subprocess bytes, and losing the whole log over one bad byte
/// would publish less evidence than the runner actually observed.
fn read_complete_gate_log(log_path: &Path) -> Option<String> {
    let bytes = fs::read(log_path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(windows)]
fn shell_command_process(command: &str, _timeout_secs: u64) -> Command {
    let mut cmd = Command::new("cmd");
    cmd.args(["/C", command]);
    cmd
}

#[cfg(not(windows))]
pub(crate) use posix_shell::shell_command_process;

#[cfg(windows)]
fn terminate_shell_command(child: &mut Child) {
    // Kill the whole tree: the gate command runs under `cmd /C`, whose
    // cargo/rustc grandchildren survive a plain kill() of the shell and keep
    // holding target/ locks a retry attempt would then contend with
    // (#11825 review). taskkill /T walks the descendants; /F forces.
    let pid = child.id().to_string();
    Command::new("taskkill")
        .args(["/PID", &pid, "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok();
    child.kill().ok();
}

#[cfg(not(windows))]
fn terminate_shell_command(child: &mut Child) {
    let process_group = format!("-{}", child.id());
    Command::new("kill").args(["-TERM", &process_group]).status().ok();
    thread::sleep(Duration::from_secs(1));
    Command::new("kill").args(["-KILL", &process_group]).status().ok();
    child.kill().ok();
}

#[cfg(windows)]
fn shell_command_watchdog_timeout(timeout_secs: u64) -> Duration {
    Duration::from_secs(timeout_secs)
}

#[cfg(not(windows))]
const SHELL_WATCHDOG_GRACE_SECONDS: u64 = 75;

#[cfg(not(windows))]
fn shell_command_watchdog_timeout(timeout_secs: u64) -> Duration {
    Duration::from_secs(timeout_secs.saturating_add(SHELL_WATCHDOG_GRACE_SECONDS))
}

fn run_internal_xtask_gate(
    gate: &GateDefinition,
    log_path: &std::path::Path,
    command: &str,
    start: Instant,
    f: impl FnOnce() -> Result<()>,
) -> Result<GateResult> {
    let result = f();
    let duration_ms = start.elapsed().as_millis() as u64;

    let (status, output_summary) = match result {
        Ok(()) => ("pass".to_string(), "Executed internally via xtask task dispatch".to_string()),
        Err(err) => ("fail".to_string(), format!("Internal xtask execution failed: {err:#}")),
    };

    if let Err(err) = fs::write(log_path, output_summary.as_bytes()) {
        eprintln!("Warning: Failed to write log file: {}", err);
    }

    Ok(GateResult {
        gate_name: gate.name.clone(),
        tier: gate.tier.clone(),
        status,
        required: Some(gate.required),
        duration_ms,
        command: command.to_string(),
        exit_code: None,
        output_summary: Some(output_summary),
        log_path: Some(format!("logs/{}.log", gate.name)),
        metrics: None,
        artifacts: if gate.artifacts.is_empty() { None } else { Some(gate.artifacts.clone()) },
        first_failure: None,
        selected_target_accounting: None,
        // The in-process closure ran: even a "fail" or "error" outcome here
        // is post-start activity (review thread FC-ADAPTER-ERROR-FLATTEN).
        command_started: true,
    })
}

/// Like [`run_internal_xtask_gate`], but for a commit-tier check that
/// returns a [`super::commit_checks::CommitCheckOutcome`] instead of a bare
/// `Result<()>`. Only `Posture::Blocked` fails the gate (V1 is
/// advisory-first — see `commit_checks` module docs); every other posture
/// still records its full [`super::commit_checks::CheckReport`] in
/// `output_summary` (human text + a `COMMIT_CHECK_REPORT_JSON:` marker line)
/// so `build_agent_receipt` can recover it for the action packet without a
/// second execution path.
fn run_internal_commit_check(
    gate: &GateDefinition,
    log_path: &std::path::Path,
    command: &str,
    start: Instant,
    f: impl FnOnce() -> Result<super::commit_checks::CommitCheckOutcome>,
) -> Result<GateResult> {
    use super::commit_checks::CommitCheckOutcome;

    let outcome = f();
    let duration_ms = start.elapsed().as_millis() as u64;

    let (status, output_summary) = match outcome {
        Ok(CommitCheckOutcome::Pass(summary)) => ("pass".to_string(), summary),
        Ok(CommitCheckOutcome::Flagged(report)) => {
            let status = if report.posture.is_blocking() { "fail" } else { "pass" };
            match report.render() {
                Ok(rendered) => (status.to_string(), rendered),
                // A genuine render failure is an instrument problem, not a
                // check finding — surface it the same way an Err from the
                // check itself would be, rather than losing the report.
                Err(render_err) => (
                    "error".to_string(),
                    format!(
                        "Internal xtask execution failed: CheckReport render error: {render_err:#}"
                    ),
                ),
            }
        }
        Err(err) => ("error".to_string(), format!("Internal xtask execution failed: {err:#}")),
    };

    if let Err(err) = fs::write(log_path, output_summary.as_bytes()) {
        eprintln!("Warning: Failed to write log file: {}", err);
    }

    Ok(GateResult {
        gate_name: gate.name.clone(),
        tier: gate.tier.clone(),
        status,
        required: Some(gate.required),
        duration_ms,
        command: command.to_string(),
        exit_code: None,
        output_summary: Some(output_summary),
        log_path: Some(format!("logs/{}.log", gate.name)),
        metrics: None,
        artifacts: if gate.artifacts.is_empty() { None } else { Some(gate.artifacts.clone()) },
        first_failure: None,
        selected_target_accounting: None,
        // The in-process closure ran: even an "error" outcome here (render
        // failure, check error) is post-start activity (review thread
        // FC-ADAPTER-ERROR-FLATTEN).
        command_started: true,
    })
}

/// Collect system metadata for the receipt
fn collect_metadata(timestamp: DateTime<Utc>) -> Result<ReceiptMetadata> {
    // Git info
    let git_sha = cmd!("git", "rev-parse", "HEAD")
        .read()
        .unwrap_or_else(|_| "UNVERIFIED".to_string())
        .trim()
        .to_string();

    let git_sha_short =
        if git_sha.len() >= 7 { git_sha[..7].to_string() } else { "UNVERIF".to_string() };

    // In a detached HEAD (GitHub Actions PR runs check out by SHA), `git rev-parse
    // --abbrev-ref HEAD` returns the literal string "HEAD" rather than a branch name.
    // Prefer the CI environment variable that carries the real source branch name.
    let git_branch = std::env::var("GITHUB_HEAD_REF")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("GITHUB_REF_NAME").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| {
            cmd!("git", "rev-parse", "--abbrev-ref", "HEAD")
                .read()
                .unwrap_or_else(|_| "unknown".to_string())
                .trim()
                .to_string()
        });

    let git_dirty =
        cmd!("git", "status", "--porcelain").read().map(|s| !s.trim().is_empty()).unwrap_or(false);

    // Toolchain info
    let rustc_version = cmd!("rustc", "--version")
        .read()
        .unwrap_or_else(|_| "unknown".to_string())
        .trim()
        .to_string();

    let rustc_semver = rustc_version.split_whitespace().nth(1).map(|s| s.to_string());

    let rustc_channel = rustc_version
        .split_whitespace()
        .nth(2)
        .and_then(|s| {
            if s.starts_with('(') {
                s.strip_prefix('(').and_then(|s| s.strip_suffix(')'))
            } else {
                Some(s)
            }
        })
        .map(|s| s.to_string());

    let cargo_version = cmd!("cargo", "--version").read().ok().map(|s| s.trim().to_string());

    let nix_version = cmd!("nix", "--version").read().ok().map(|s| s.trim().to_string());

    // Platform info
    let os = std::env::consts::OS.to_string();
    let arch = std::env::consts::ARCH.to_string();

    #[cfg(target_os = "linux")]
    let os_version = { cmd!("uname", "-r").read().ok().map(|s| s.trim().to_string()) };

    #[cfg(not(target_os = "linux"))]
    let os_version: Option<String> = None;

    let is_wsl = os_version
        .as_ref()
        .map(|v| v.to_lowercase().contains("microsoft") || v.to_lowercase().contains("wsl"))
        .unwrap_or(false);

    let cpu_cores = std::thread::available_parallelism().map(|p| p.get() as u32).ok();

    // Memory (Linux only for now)
    #[cfg(target_os = "linux")]
    let memory_gb = {
        fs::read_to_string("/proc/meminfo").ok().and_then(|content| {
            content
                .lines()
                .find(|l| l.starts_with("MemTotal:"))
                .and_then(|l| l.split_whitespace().nth(1).and_then(|s| s.parse::<u64>().ok()))
                .map(|kb| kb as f64 / 1024.0 / 1024.0)
        })
    };

    #[cfg(not(target_os = "linux"))]
    let memory_gb = None;

    // Environment detection
    let env_type = if std::env::var("CI").is_ok() || std::env::var("GITHUB_ACTIONS").is_ok() {
        "ci".to_string()
    } else {
        "local".to_string()
    };

    let ci_provider = if std::env::var("GITHUB_ACTIONS").is_ok() {
        Some("github-actions".to_string())
    } else {
        None
    };

    let ci_run_id = std::env::var("GITHUB_RUN_ID").ok();
    let ci_run_attempt = std::env::var("GITHUB_RUN_ATTEMPT")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|attempt| *attempt > 0);

    let ci_run_url = ci_run_id.as_ref().and_then(|run_id| {
        std::env::var("GITHUB_REPOSITORY")
            .ok()
            .map(|repo| format!("https://github.com/{}/actions/runs/{}", repo, run_id))
    });

    let pr_number = std::env::var("GITHUB_EVENT_NUMBER").ok().and_then(|s| s.parse().ok());

    let nix_shell = std::env::var("IN_NIX_SHELL").is_ok();

    let trigger = std::env::var("CI_TRIGGER").ok().or_else(|| {
        if env_type == "ci" { Some("ci-pr".to_string()) } else { Some("manual".to_string()) }
    });

    Ok(ReceiptMetadata {
        timestamp: timestamp.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        git_sha,
        git_sha_short,
        git_branch,
        git_dirty,
        toolchain: ToolchainInfo {
            rustc_version,
            rustc_channel,
            rustc_semver,
            cargo_version,
            node_version: None,
            nix_version,
        },
        platform: PlatformInfo { os, os_version, arch, cpu_cores, memory_gb, is_wsl: Some(is_wsl) },
        environment: EnvironmentInfo {
            env_type,
            ci_provider,
            ci_run_id,
            ci_run_attempt,
            ci_run_url,
            pr_number,
            nix_shell: Some(nix_shell),
        },
        trigger,
    })
}

/// Extract summary from command output
fn extract_output_summary(output: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let start = if lines.len() > max_lines { lines.len() - max_lines } else { 0 };
    lines[start..].join("\n")
}

/// Parse test metrics from cargo test output
fn parse_test_metrics(output: &str) -> Option<GateMetrics> {
    let mut passed = 0u32;
    let mut failed = 0u32;
    let mut ignored = 0u32;
    let mut found = false;
    for line in output.lines() {
        let plain = console::strip_ansi_codes(line);
        if plain.trim_start().starts_with("test result:") {
            passed = passed.checked_add(extract_number(&plain, "passed")?)?;
            failed = failed.checked_add(extract_number(&plain, "failed")?)?;
            ignored = ignored.checked_add(extract_number(&plain, "ignored")?)?;
            found = true;
        }
    }
    if !found {
        return None;
    }
    Some(GateMetrics {
        tests_total: Some(passed.checked_add(failed)?.checked_add(ignored)?),
        tests_passed: Some(passed),
        tests_failed: Some(failed),
        tests_ignored: Some(ignored),
        ..GateMetrics::default()
    })
}

/// For a `cargo test`-class gate, report whether the captured log ever
/// crossed from compilation into test-binary execution. Returns `Some(true)`
/// when a `running N tests` marker or a `test result:` summary line is
/// present, `Some(false)` when the command was a cargo test invocation but
/// neither marker appears (the compile-overrun signature #11797 asks the
/// receipt to distinguish from a real test failure), and `None` when the
/// gate was not a cargo test invocation and the distinction does not apply.
///
/// The string variant scans exactly the output it is handed; the receipt
/// wires `log_reaches_test_execution` first so the verdict covers the full
/// final-attempt log rather than its retained tail. When retries ran, this
/// reflects the final recorded attempt: each retry truncates the gate log,
/// The companion `test_execution_reached_attempts` metric retains the bounded
/// in-order evidence for every attempt.
///
/// The "running N tests" line is the libtest harness's own preamble printed
/// once the linked test binary starts executing; a compile timeout — even
/// one whose Cargo output includes an unrelated occurrence of the word
/// "running" — will not produce that line. `test result:` is the harness
/// footer; either marker alone proves the binary was reached.
///
/// The receipt path streams the full log through [`log_reaches_test_execution`];
/// this string variant is retained for unit tests of the in-memory scan.
#[cfg(test)]
fn parse_test_execution_reached(command: &str, output: &str) -> Option<bool> {
    if !is_cargo_test_command(command) {
        return None;
    }
    Some(output.lines().any(is_test_binary_execution_marker))
}

/// `parse_test_execution_reached` against a gate's complete on-disk log.
///
/// The retained stdout handed to the string variant is truncated to the last
/// [`MAX_GATE_OUTPUT_BYTES`] by `read_gate_output`; a libtest preamble that
/// scrolled past that boundary before a hang would otherwise be reported as
/// `Some(false)` (compile-only overrun) even though the binary ran. This
/// streams the whole file line by line so the verdict never depends on how
/// much output followed the marker. Read failures are errors rather than
/// `false`: missing instrumentation cannot become compile-only evidence.
fn log_reaches_test_execution(command: &str, log_path: &Path) -> Result<Option<bool>> {
    if !is_cargo_test_command(command) {
        return Ok(None);
    }
    let file = fs::File::open(log_path)
        .with_context(|| format!("Failed to open gate log {}", log_path.display()))?;
    let reader = std::io::BufReader::new(file);
    // Gate logs can contain arbitrary subprocess bytes. Invalid UTF-8 lines
    // are skipped without ending the scan, but actual I/O failure leaves the
    // attempt unknown.
    for line in reader.lines() {
        match line {
            Ok(line) if is_test_binary_execution_marker(&line) => return Ok(Some(true)),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Failed while scanning gate log {}", log_path.display())
                });
            }
        }
    }
    Ok(Some(false))
}

/// A single line from cargo test output that proves the libtest binary
/// began executing: either the harness preamble `running N tests` (any
/// non-negative N, including 0 for empty binaries) or the summary footer
/// `test result:`.
fn is_test_binary_execution_marker(line: &str) -> bool {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("running") {
        // Require whitespace after `running`, then an integer and the exact
        // libtest noun. This accepts repeated spaces/tabs while rejecting
        // near-misses such as `running 4 testing` or `running4 tests`.
        if !rest.chars().next().is_some_and(char::is_whitespace) {
            return false;
        }
        let mut fields = rest.split_whitespace();
        let Some(count_token) = fields.next() else {
            return false;
        };
        let Some(test_token) = fields.next() else {
            return false;
        };
        return count_token.chars().all(|c| c.is_ascii_digit())
            && matches!(test_token, "test" | "tests")
            && fields.next().is_none();
    }
    trimmed.starts_with("test result:")
}

fn extract_number(line: &str, suffix: &str) -> Option<u32> {
    let pattern = format!(" {}", suffix);
    line.find(&pattern).and_then(|idx| {
        // Look backwards for the number
        let before = &line[..idx];
        before.split_whitespace().last().and_then(|s| s.parse().ok())
    })
}

/// Output results in the requested format
fn output_results(receipt: &Receipt, config: &GateRunnerConfig) -> Result<()> {
    match config.output_format {
        OutputFormat::Human => output_human(receipt),
        OutputFormat::Json => output_json(receipt),
        OutputFormat::Summary => output_summary(receipt),
    }
}

fn output_human(receipt: &Receipt) -> Result<()> {
    let mut term = Term::stdout();
    let bold = Style::new().bold();
    let green = Style::new().green();
    let red = Style::new().red();
    let yellow = Style::new().yellow();
    let dim = Style::new().dim();

    writeln!(term)?;
    writeln!(term, "{}", "=".repeat(60))?;
    writeln!(term, "{}", bold.apply_to("Gate Execution Summary"))?;
    writeln!(term, "{}", "=".repeat(60))?;
    writeln!(term)?;

    // Metadata
    writeln!(term, "{} {}", bold.apply_to("Git:"), receipt.metadata.git_sha_short)?;
    writeln!(term, "{} {}", bold.apply_to("Branch:"), receipt.metadata.git_branch)?;
    writeln!(term, "{} {}", bold.apply_to("Rust:"), receipt.metadata.toolchain.rustc_version)?;
    writeln!(term)?;

    // Results by tier
    if let Some(ref tier_results) = receipt.summary.tier_results {
        for tier in &["pr_fast", "merge_gate", "nightly"] {
            if let Some(summary) = tier_results.get(*tier) {
                let status_style = if summary.failed > 0 { red.clone() } else { green.clone() };
                writeln!(
                    term,
                    "{}: {} passed, {} failed, {} skipped ({:.1}s)",
                    bold.apply_to(tier),
                    status_style.apply_to(summary.passed),
                    status_style.apply_to(summary.failed),
                    dim.apply_to(summary.skipped),
                    summary.duration_ms as f64 / 1000.0
                )?;
            }
        }
        writeln!(term)?;
    }

    // #17151: publish the selected-target accounting for every gate that
    // carries one, so a sweep that skipped targets is visible in the receipt
    // output and not only in the JSON artifact.
    for gate in &receipt.gates {
        let Some(accounting) = gate.selected_target_accounting.as_ref() else {
            continue;
        };
        writeln!(
            term,
            "{}: {} — {}",
            bold.apply_to("Selected targets"),
            gate.gate_name,
            accounting.summary()
        )?;
    }

    // Overall status
    let status_style = match receipt.summary.overall_status.as_str() {
        "pass" => green.clone(),
        "fail" => red.clone(),
        "partial" => yellow,
        _ => dim.clone(),
    };

    writeln!(
        term,
        "{}: {}",
        bold.apply_to("Overall"),
        status_style.apply_to(receipt.summary.overall_status.to_uppercase())
    )?;
    writeln!(
        term,
        "{}: {:.1}s",
        bold.apply_to("Total time"),
        receipt.summary.total_duration_ms as f64 / 1000.0
    )?;

    if let Some(ref failures) = receipt.summary.blocking_failures
        && !failures.is_empty()
    {
        writeln!(term)?;
        writeln!(term, "{}", red.apply_to("Blocking failures:"))?;
        // Build a lookup from gate name to GateResult so we can print first_failure details
        let gate_by_name: HashMap<&str, &GateResult> =
            receipt.gates.iter().map(|g| (g.gate_name.as_str(), g)).collect();
        for gate_name in failures {
            let exit_code_str = gate_by_name
                .get(gate_name.as_str())
                .and_then(|g| g.exit_code)
                .map(|c| format!(" (exit {})", c))
                .unwrap_or_default();
            writeln!(term, "  - {}{}", gate_name, exit_code_str)?;
            // Print first_failure details if available
            if let Some(ff) =
                gate_by_name.get(gate_name.as_str()).and_then(|g| g.first_failure.as_ref())
            {
                if let Some(ref test) = ff.test {
                    writeln!(term, "      test:   {}", test)?;
                }
                if let Some(ref site) = ff.site {
                    writeln!(term, "      site:   {}", site)?;
                }
                if let Some(ref msg) = ff.message {
                    writeln!(term, "      msg:    {}", msg)?;
                }
                if let Some(gate) = gate_by_name.get(gate_name.as_str()) {
                    writeln!(term, "      repro:  {}", gate.command)?;
                }
            }
        }
    }

    writeln!(term)?;
    writeln!(term, "{}", "=".repeat(60))?;

    Ok(())
}

fn output_json(receipt: &Receipt) -> Result<()> {
    let json = serde_json::to_string_pretty(receipt)?;
    println!("{}", json);
    Ok(())
}

fn output_summary(receipt: &Receipt) -> Result<()> {
    println!(
        "[{}] {}/{} passed in {:.1}s",
        receipt.summary.overall_status.to_uppercase(),
        receipt.summary.passed,
        receipt.summary.total_gates,
        receipt.summary.total_duration_ms as f64 / 1000.0
    );
    Ok(())
}

/// Write receipt to file
fn write_receipt(receipt: &Receipt, path: &PathBuf) -> Result<()> {
    validate_attempt_histories(receipt)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(receipt)?;
    fs::write(path, json)?;
    eprintln!("Receipt written to: {}", path.display());
    Ok(())
}

/// Load existing receipt for comparison
fn load_receipt(path: &PathBuf) -> Result<Receipt> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("Failed to read baseline receipt from {}", path.display()))?;
    let receipt: Receipt = serde_json::from_str(&content)
        .with_context(|| format!("Failed to parse baseline receipt from {}", path.display()))?;
    validate_attempt_histories(&receipt)?;
    Ok(receipt)
}

fn validate_attempt_histories(receipt: &Receipt) -> Result<()> {
    for gate in &receipt.gates {
        let Some(metrics) = &gate.metrics else {
            continue;
        };
        if metrics.test_execution_reached_attempts.len() > (MAX_GATE_RETRIES + 1) as usize {
            bail!(
                "gate '{}' has {} attempt-evidence rows; maximum is {}",
                gate.gate_name,
                metrics.test_execution_reached_attempts.len(),
                MAX_GATE_RETRIES + 1
            );
        }
        for (index, evidence) in metrics.test_execution_reached_attempts.iter().enumerate() {
            let expected = u32::try_from(index)
                .ok()
                .and_then(|value| value.checked_add(1))
                .ok_or_else(|| eyre!("attempt-evidence index overflow"))?;
            if evidence.attempt != expected {
                bail!(
                    "gate '{}' attempt-evidence row {} declares attempt {}; ordinals must be contiguous from 1",
                    gate.gate_name,
                    expected,
                    evidence.attempt
                );
            }
        }
        if let Some(final_attempt) = metrics.test_execution_reached_attempts.last()
            && metrics.test_execution_reached != final_attempt.test_execution_reached
        {
            bail!(
                "gate '{}' legacy final-attempt evidence {:?} contradicts typed final row {:?}",
                gate.gate_name,
                metrics.test_execution_reached,
                final_attempt.test_execution_reached
            );
        }
    }
    Ok(())
}

/// Compare two receipts and generate diff
fn compare_receipts(baseline: &Receipt, current: &Receipt) -> Result<DiffResult> {
    let baseline_gates: HashMap<&str, &GateResult> =
        baseline.gates.iter().map(|g| (g.gate_name.as_str(), g)).collect();

    let current_gates: HashMap<&str, &GateResult> =
        current.gates.iter().map(|g| (g.gate_name.as_str(), g)).collect();

    // Find added gates
    let gates_added: Vec<String> = current_gates
        .keys()
        .filter(|k| !baseline_gates.contains_key(*k))
        .map(|k| k.to_string())
        .collect();

    // Find removed gates
    let gates_removed: Vec<String> = baseline_gates
        .keys()
        .filter(|k| !current_gates.contains_key(*k))
        .map(|k| k.to_string())
        .collect();

    // Find status changes
    let mut status_changes = Vec::new();
    for (name, current_gate) in &current_gates {
        if let Some(baseline_gate) = baseline_gates.get(name)
            && baseline_gate.status != current_gate.status
        {
            let is_regression = baseline_gate.status == "pass" && current_gate.status == "fail";
            status_changes.push(StatusChange {
                gate_name: name.to_string(),
                old_status: baseline_gate.status.clone(),
                new_status: current_gate.status.clone(),
                is_regression,
            });
        }
    }

    // Find metric changes across all tracked gate metrics.
    let mut metric_changes = Vec::new();
    for (name, current_gate) in &current_gates {
        if let (Some(_baseline_gate), Some(current_metrics), Some(baseline_metrics)) = (
            baseline_gates.get(name),
            &current_gate.metrics,
            baseline_gates.get(name).and_then(|g| g.metrics.as_ref()),
        ) {
            push_metric_change(
                &mut metric_changes,
                name,
                "tests_total",
                baseline_metrics.tests_total.map(f64::from),
                current_metrics.tests_total.map(f64::from),
            );
            push_metric_change(
                &mut metric_changes,
                name,
                "tests_passed",
                baseline_metrics.tests_passed.map(f64::from),
                current_metrics.tests_passed.map(f64::from),
            );
            push_metric_change(
                &mut metric_changes,
                name,
                "tests_failed",
                baseline_metrics.tests_failed.map(f64::from),
                current_metrics.tests_failed.map(f64::from),
            );
            push_metric_change(
                &mut metric_changes,
                name,
                "tests_skipped",
                baseline_metrics.tests_skipped.map(f64::from),
                current_metrics.tests_skipped.map(f64::from),
            );
            push_metric_change(
                &mut metric_changes,
                name,
                "tests_ignored",
                baseline_metrics.tests_ignored.map(f64::from),
                current_metrics.tests_ignored.map(f64::from),
            );
            push_metric_change(
                &mut metric_changes,
                name,
                "warnings_count",
                baseline_metrics.warnings_count.map(f64::from),
                current_metrics.warnings_count.map(f64::from),
            );
            push_metric_change(
                &mut metric_changes,
                name,
                "errors_count",
                baseline_metrics.errors_count.map(f64::from),
                current_metrics.errors_count.map(f64::from),
            );
            push_metric_change(
                &mut metric_changes,
                name,
                "coverage_percent",
                baseline_metrics.coverage_percent,
                current_metrics.coverage_percent,
            );
            push_metric_change(
                &mut metric_changes,
                name,
                "memory_peak_mb",
                baseline_metrics.memory_peak_mb,
                current_metrics.memory_peak_mb,
            );
            push_metric_change(
                &mut metric_changes,
                name,
                "files_checked",
                baseline_metrics.files_checked.map(f64::from),
                current_metrics.files_checked.map(f64::from),
            );
        }
    }

    let overall_regression = status_changes.iter().any(|c| c.is_regression);

    Ok(DiffResult {
        baseline_timestamp: baseline.metadata.timestamp.clone(),
        current_timestamp: current.metadata.timestamp.clone(),
        gates_added,
        gates_removed,
        status_changes,
        metric_changes,
        overall_regression,
    })
}

fn push_metric_change(
    metric_changes: &mut Vec<MetricChange>,
    gate_name: &str,
    metric_name: &str,
    old: Option<f64>,
    new: Option<f64>,
) {
    let (Some(old_value), Some(new_value)) = (old, new) else {
        return;
    };
    if (old_value - new_value).abs() < f64::EPSILON {
        return;
    }

    let delta_percent = if old_value.abs() < f64::EPSILON {
        if new_value.abs() < f64::EPSILON { 0.0 } else { 100.0 }
    } else {
        ((new_value - old_value) / old_value) * 100.0
    };

    metric_changes.push(MetricChange {
        gate_name: gate_name.to_string(),
        metric_name: metric_name.to_string(),
        old_value,
        new_value,
        delta_percent,
        exceeds_threshold: delta_percent.abs() > 10.0,
    });
}

/// Output diff results
fn output_diff(diff: &DiffResult, config: &GateRunnerConfig) -> Result<()> {
    if config.output_format == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(diff)?);
        return Ok(());
    }

    let mut term = Term::stdout();
    let bold = Style::new().bold();
    let green = Style::new().green();
    let red = Style::new().red();
    let yellow = Style::new().yellow();

    writeln!(term, "{}", bold.apply_to("Receipt Comparison"))?;
    writeln!(term, "{}", "=".repeat(60))?;
    writeln!(term, "Baseline: {}", diff.baseline_timestamp)?;
    writeln!(term, "Current:  {}", diff.current_timestamp)?;
    writeln!(term)?;

    if !diff.gates_added.is_empty() {
        writeln!(term, "{}", green.apply_to("Gates Added:"))?;
        for gate in &diff.gates_added {
            writeln!(term, "  + {}", gate)?;
        }
        writeln!(term)?;
    }

    if !diff.gates_removed.is_empty() {
        writeln!(term, "{}", red.apply_to("Gates Removed:"))?;
        for gate in &diff.gates_removed {
            writeln!(term, "  - {}", gate)?;
        }
        writeln!(term)?;
    }

    if !diff.status_changes.is_empty() {
        writeln!(term, "{}", bold.apply_to("Status Changes:"))?;
        for change in &diff.status_changes {
            let indicator = if change.is_regression {
                red.apply_to("REGRESSION")
            } else {
                green.apply_to("IMPROVEMENT")
            };
            writeln!(
                term,
                "  {} {}: {} -> {}",
                indicator, change.gate_name, change.old_status, change.new_status
            )?;
        }
        writeln!(term)?;
    }

    if !diff.metric_changes.is_empty() {
        writeln!(term, "{}", bold.apply_to("Metric Changes:"))?;
        for change in &diff.metric_changes {
            let delta_str = if change.delta_percent > 0.0 {
                format!("+{:.1}%", change.delta_percent)
            } else {
                format!("{:.1}%", change.delta_percent)
            };
            let style = if change.exceeds_threshold { yellow.clone() } else { Style::new() };
            writeln!(
                term,
                "  {} [{}]: {} -> {} ({})",
                change.gate_name,
                change.metric_name,
                change.old_value,
                change.new_value,
                style.apply_to(delta_str)
            )?;
        }
    }

    writeln!(term)?;
    if diff.overall_regression {
        writeln!(term, "{}", red.apply_to("OVERALL: REGRESSION DETECTED"))?;
    } else {
        writeln!(term, "{}", green.apply_to("OVERALL: No regressions"))?;
    }

    Ok(())
}

/// Check if there are any blocking failures
fn has_blocking_failures(receipt: &Receipt) -> bool {
    receipt.summary.blocking_failures.as_ref().map(|f| !f.is_empty()).unwrap_or(false)
}

fn is_blocking_gate_status(status: &str) -> bool {
    matches!(status, "fail" | "timeout" | "error")
}

fn blocking_failure_gate_names(results: &[GateResult]) -> Vec<String> {
    results
        .iter()
        .filter(|result| result.required.unwrap_or(true) && is_blocking_gate_status(&result.status))
        .map(|result| result.gate_name.clone())
        .collect()
}

fn determine_overall_status(failed: u32, blocking_failures: &[String]) -> &'static str {
    if blocking_failures.is_empty() { if failed > 0 { "partial" } else { "pass" } } else { "fail" }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    use perl_tdd_support::{must_err_with, must_some_with, must_with};
    use serde::Serialize;
    use serde::de::DeserializeOwned;
    use tempfile::{TempDir, tempdir};

    use color_eyre::eyre::{Context, Result, bail};

    use super::{
        DiffResult, FirstFailure, GateDefinition, GateMetrics, GatePlanningConfig,
        GatePlanningRole, GatePolicy, GateResult, GateRunnerConfig, GateTier, GlobalSettings,
        MAX_GATE_OUTPUT_BYTES, MAX_GATE_RETRIES, MetricChange, OutputFormat, PackageTargetIndex,
        Receipt, TestExecutionAttemptEvidence, VERSION_SYNC_GATE_COMMAND,
        attach_selected_target_accounting, attempt_reach_evidence, blocking_failure_gate_names,
        build_agent_receipt, build_pr_fast_plan_from_scope,
        build_pr_fast_plan_from_scope_with_targets, commit_advisories, compare_receipts,
        determine_overall_status, extend_plan_with_non_pr_fast_static_gates,
        extend_plan_with_static_tiers, extract_output_summary, failure_guidance, filter_gates,
        is_blocking_gate_status, is_cargo_test_command, is_latest_commit,
        load_policy_for_inspection, load_receipt, log_reaches_test_execution, output_diff,
        parse_first_failure, parse_test_execution_reached, parse_test_metrics, plan_gates,
        read_complete_gate_log, read_gate_output, run_gate_plan, run_internal_commit_check,
        run_internal_xtask_gate, run_shell_command_with_retries, run_shell_command_with_timeout,
        run_single_gate, selects_commit_tier_gate, shell_command_watchdog_timeout,
        staged_guard_violation, static_gate_plan, validate_attempt_histories, write_receipt,
    };
    use crate::tasks::ci_scope::{
        ArchWidener, DirectCrate, HeavyLaneEntry, LaneDecisions, LaneEntry, PlatformOverrides,
        RevDepCrate, ScopeOutput,
    };
    use crate::tasks::commit_checks::{CheckReport, CommitCheckOutcome, Posture};

    fn gate_result(name: &str, status: &str, required: bool) -> GateResult {
        GateResult {
            gate_name: name.to_string(),
            tier: "pr_fast".to_string(),
            status: status.to_string(),
            required: Some(required),
            duration_ms: 1,
            command: "true".to_string(),
            exit_code: Some(0),
            output_summary: None,
            log_path: None,
            metrics: None,
            artifacts: None,
            first_failure: None,
            selected_target_accounting: None,
            command_started: status != "skip",
        }
    }

    fn pr_gate(name: &str, role: GatePlanningRole, command: &str) -> GateDefinition {
        GateDefinition {
            name: name.to_string(),
            tier: "pr_fast".to_string(),
            description: name.to_string(),
            required: true,
            command: command.to_string(),
            timeout_seconds: 30,
            retry_count: 0,
            budgets: None,
            quarantine: false,
            tags: Vec::new(),
            artifacts: Vec::new(),
            matrix: None,
            planning: Some(GatePlanningConfig { role, packages: Vec::new() }),
            short_circuit: false,
        }
    }

    fn tier_gate(name: &str, tier: &str, command: &str) -> GateDefinition {
        GateDefinition {
            tier: tier.to_string(),
            planning: None,
            ..pr_gate(name, GatePlanningRole::Static, command)
        }
    }

    fn policy_with_gates(gates: Vec<GateDefinition>) -> GatePolicy {
        GatePolicy {
            schema_version: 1,
            global: GlobalSettings {
                default_timeout_seconds: 30,
                artifact_retention_days: 0,
                default_retry_count: 0,
                environment: HashMap::new(),
                toolchain: None,
            },
            tiers: HashMap::new(),
            gates,
            flake_policy: None,
            audit: None,
        }
    }

    #[track_caller]
    fn write_gate_log(path: &Path, contents: impl AsRef<[u8]>, context: &str) {
        must_with(std::fs::write(path, contents), context);
    }

    #[track_caller]
    fn required_test_metrics(output: &str) -> GateMetrics {
        must_some_with(parse_test_metrics(output), "cargo test summary should parse")
    }

    #[track_caller]
    fn required_first_failure(output: &str, exit_code: i32, context: &str) -> FirstFailure {
        must_some_with(parse_first_failure(output, exit_code), context)
    }

    #[track_caller]
    fn deserialize_json<T: DeserializeOwned>(json: &str, context: &str) -> T {
        must_with(serde_json::from_str(json), context)
    }

    #[track_caller]
    fn serialize_json<T: Serialize>(value: &T, context: &str) -> String {
        must_with(serde_json::to_string(value), context)
    }

    #[track_caller]
    fn compare_receipts_ok(baseline: &Receipt, current: &Receipt) -> DiffResult {
        must_with(compare_receipts(baseline, current), "compare receipts should succeed")
    }

    #[track_caller]
    fn required_metric_change<'a>(diff: &'a DiffResult, name: &str) -> &'a MetricChange {
        must_some_with(metric_change_for(diff, name), format_args!("{name} metric should exist"))
    }

    fn package_pr_gate(name: &str, packages: Vec<String>) -> GateDefinition {
        GateDefinition {
            planning: Some(GatePlanningConfig {
                role: GatePlanningRole::RustPackageScoped,
                packages,
            }),
            ..pr_gate(name, GatePlanningRole::RustPackageScoped, "cargo test -p perl-token")
        }
    }

    fn scope_output(
        diff_class: &str,
        direct: &[&str],
        reverse: &[&str],
        wideners: &[&str],
    ) -> ScopeOutput {
        ScopeOutput {
            schema_version: 2,
            base: "origin/master".to_string(),
            head_sha: "head".to_string(),
            changed_files: Vec::new(),
            diff_class: diff_class.to_string(),
            direct_crates: direct
                .iter()
                .map(|name| DirectCrate { name: (*name).to_string(), reason: "direct".to_string() })
                .collect(),
            reverse_dep_closure: reverse
                .iter()
                .map(|name| RevDepCrate {
                    name: (*name).to_string(),
                    reason: "reverse".to_string(),
                })
                .collect(),
            architecture_wideners: wideners
                .iter()
                .map(|name| ArchWidener { name: (*name).to_string(), rule: "widener".to_string() })
                .collect(),
            risk_tags: Vec::new(),
            platform_overrides: PlatformOverrides::default(),
            selected_lanes: Vec::new(),
            selected_heavy_lanes: Vec::new(),
            lanes: LaneDecisions::default(),
            explanations: BTreeMap::new(),
        }
    }

    fn selected_gate_names(plan: &super::GatePlan) -> Vec<String> {
        plan.selected.iter().map(|planned| planned.gate.name.clone()).collect()
    }

    fn skipped_gate_names(plan: &super::GatePlan) -> Vec<String> {
        plan.skipped.iter().map(|skipped| skipped.name.clone()).collect()
    }

    // Git exports these selectors to hooks. Fixture commands must discover their
    // own repository, and production functions under test need the same clean
    // child context. Never change this process's environment: tests run in parallel.
    const HOOK_GIT_SELECTORS: &[&str] = &[
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_OBJECT_DIRECTORY",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_GRAFT_FILE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_REPLACE_REF_BASE",
        "GIT_PREFIX",
        "GIT_INTERNAL_SUPER_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_COMMON_DIR",
        "GIT_QUARANTINE_PATH",
    ];
    const GIT_FIXTURE_CHILD: &str = "XTASK_GATES_GIT_FIXTURE_CHILD";

    fn is_git_config_parameter_key(key: &std::ffi::OsStr) -> bool {
        let key = key.to_string_lossy().to_ascii_uppercase();
        key.starts_with("GIT_CONFIG_KEY_") || key.starts_with("GIT_CONFIG_VALUE_")
    }

    fn clear_fixture_git_selectors(command: &mut Command) {
        for name in HOOK_GIT_SELECTORS {
            command.env_remove(name);
        }
        for (key, _) in std::env::vars_os() {
            if is_git_config_parameter_key(&key) {
                command.env_remove(key);
            }
        }
    }

    fn has_fixture_git_selectors() -> bool {
        HOOK_GIT_SELECTORS.iter().any(|name| std::env::var_os(name).is_some())
            || std::env::vars_os().any(|(key, _)| is_git_config_parameter_key(&key))
    }

    fn fixture_git_command(repo: &Path) -> Command {
        let mut command = Command::new("git");
        command.current_dir(repo);
        clear_fixture_git_selectors(&mut command);
        command
    }

    fn fixture_child_completed(success: bool, stdout: &str, test_name: &str) -> bool {
        let completion = format!("GATES_GIT_FIXTURE_COMPLETE:{test_name}");
        success
            && stdout.lines().any(|line| line.trim() == "running 1 test")
            && stdout.contains("test result: ok. 1 passed; 0 failed;")
            && stdout.lines().any(|line| line.trim() == completion)
    }

    fn isolated_fixture_test<F>(full_test_name: &str, body: F) -> Result<()>
    where
        F: FnOnce() -> Result<()>,
    {
        // module_path includes the crate name; libtest's exact names do not.
        let test_name = full_test_name.split_once("::").map_or(full_test_name, |(_, name)| name);
        if let Some(marker) = std::env::var_os(GIT_FIXTURE_CHILD) {
            if marker != test_name || has_fixture_git_selectors() {
                bail!("fixture child has an unexpected marker or inherited Git selectors");
            }
            body()?;
            std::io::Write::write_all(
                &mut std::io::stdout(),
                format!("\nGATES_GIT_FIXTURE_COMPLETE:{test_name}\n").as_bytes(),
            )?;
            return Ok(());
        }

        let config = tempdir()?;
        let mut child = Command::new(std::env::current_exe()?);
        clear_fixture_git_selectors(&mut child);
        let output = child
            .args(["--exact", test_name, "--nocapture", "--test-threads=1"])
            .env(GIT_FIXTURE_CHILD, test_name)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_SYSTEM")
            .env("GIT_CONFIG_GLOBAL", config.path().join("empty-global-config"))
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !fixture_child_completed(output.status.success(), &stdout, test_name) {
            bail!(
                "isolated fixture child {test_name} did not complete exactly one test: {}\n{}\n{}",
                output.status,
                stdout,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    #[test]
    fn git_fixture_child_protocol_requires_completed_exact_test() {
        let complete = "running 1 test\nGATES_GIT_FIXTURE_COMPLETE:fixture\ntest result: ok. 1 passed; 0 failed;";
        assert!(fixture_child_completed(true, complete, "fixture"));
        assert!(!fixture_child_completed(false, complete, "fixture"));
        assert!(!fixture_child_completed(true, complete, "different_fixture"));
        assert!(!fixture_child_completed(
            true,
            "running 0 tests\ntest result: ok. 0 passed; 0 failed;",
            "fixture"
        ));
        assert!(!fixture_child_completed(
            true,
            "running 1 test\ntest result: ok. 1 passed; 0 failed;",
            "fixture"
        ));
    }

    #[test]
    fn fixture_git_selectors_cover_installed_git_contract() -> Result<()> {
        let repo = tempdir()?;
        let output =
            fixture_git_command(repo.path()).args(["rev-parse", "--local-env-vars"]).output()?;
        assert!(output.status.success(), "Git must expose its hook-local environment contract");
        let names = String::from_utf8(output.stdout)?;
        assert!(!names.trim().is_empty(), "an empty selector contract is not proof");
        for name in names.lines() {
            assert!(
                HOOK_GIT_SELECTORS.contains(&name),
                "unhandled Git hook-local selector: {name}"
            );
        }
        Ok(())
    }

    fn run_git(repo: &Path, args: &[&str]) -> color_eyre::eyre::Result<String> {
        let output = fixture_git_command(repo).args(args).output()?;
        if !output.status.success() {
            color_eyre::eyre::bail!("git {:?} failed with status {}", args, output.status);
        }
        Ok(String::from_utf8(output.stdout)?)
    }

    fn fixture_snapshot(root: &Path) -> Result<BTreeMap<std::path::PathBuf, Vec<u8>>> {
        let mut files = BTreeMap::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                let path = entry.path();
                if entry.file_type()?.is_dir() {
                    pending.push(path);
                } else {
                    files.insert(path.strip_prefix(root)?.to_path_buf(), fs::read(path)?);
                }
            }
        }
        Ok(files)
    }

    const GATE_CONTEXT_ROOT: &str = "XTASK_GATE_CONTEXT_PROBE_ROOT";
    const GATE_CONTEXT_MODE: &str = "XTASK_GATE_CONTEXT_PROBE_MODE";
    const GATE_CONTEXT_TEST: &str =
        "tasks::gates::tests::test_gate_children_isolate_git_and_preserve_staged_context";
    const GATE_CONTEXT_PROBE: &str = "tasks::gates::tests::gate_context_child_probe";

    // Only the exactly selected fake-Cargo child performs this probe. Its raw
    // Git commands intentionally do not use the new Git helper: the gate's
    // process boundary, rather than fixture implementation, must isolate them.
    #[test]
    fn gate_context_child_probe() -> Result<()> {
        use color_eyre::eyre::ensure;
        let Some(root) = std::env::var_os(GATE_CONTEXT_ROOT) else {
            return Ok(());
        };
        let root = std::path::PathBuf::from(root);
        let caller = root.join("caller");
        let mode = std::env::var(GATE_CONTEXT_MODE)?;
        if mode == "staged" {
            ensure!(
                std::env::var_os("GIT_INDEX_FILE").as_deref()
                    == Some(caller.join(".git/index").as_os_str()),
                "staged gate lost its caller index"
            );
            let output = Command::new("git").args(["write-tree"]).current_dir(&caller).output()?;
            ensure!(output.status.success());
            ensure!(
                String::from_utf8(output.stdout)?.trim()
                    == fs::read_to_string(root.join("staged-tree"))?,
                "staged gate selected a different index"
            );
        } else {
            let foreign = root.join("foreign");
            fs::create_dir(&foreign)?;
            for args in [vec!["init", "--quiet"], vec!["config", "user.name", "Foreign Fixture"]] {
                let output = Command::new("git").args(&args).current_dir(&foreign).output()?;
                ensure!(output.status.success(), "raw fixture Git {args:?} failed");
            }
            let output = Command::new("git")
                .args(["rev-parse", "--show-toplevel"])
                .current_dir(&foreign)
                .output()?;
            ensure!(output.status.success());
            let observed = std::path::PathBuf::from(String::from_utf8(output.stdout)?.trim());
            ensure!(observed.canonicalize()? == foreign.canonicalize()?, "wrong fixture root");
            ensure!(std::env::var_os("GIT_INDEX_FILE").is_none(), "test retained hook index");
        }
        fs::write(root.join("probe-complete"), mode)?;
        Ok(())
    }

    #[test]
    fn test_gate_children_isolate_git_and_preserve_staged_context() -> Result<()> {
        use color_eyre::eyre::ensure;
        if let Some(root) = std::env::var_os(GATE_CONTEXT_ROOT) {
            let root = std::path::PathBuf::from(root);
            let command = fs::read_to_string(root.join("command"))?;
            let mode = std::env::var(GATE_CONTEXT_MODE)?;
            let log_path = root.join("gate.log");
            let exit = if mode == "baseline" {
                // Controlled wrong implementation: the same native process
                // factory without the test-environment boundary.
                let log = fs::File::create(&log_path)?;
                let status = super::shell_command_process(&command, 30)
                    .current_dir(root.join("commands"))
                    .stdout(std::process::Stdio::from(log.try_clone()?))
                    .stderr(std::process::Stdio::from(log))
                    .status()?;
                status.code().ok_or_else(|| color_eyre::eyre::eyre!("probe exited by signal"))?
            } else {
                let execution = super::run_shell_command_with_timeout_in(
                    &command,
                    &log_path,
                    30,
                    Some(&root.join("commands")),
                )
                .map_err(|error| error.report)?;
                ensure!(!execution.timed_out, "probe timed out");
                execution.exit_code
            };
            fs::write(root.join("exit-code"), exit.to_string())?;
            fs::write(root.join("driver-complete"), "done")?;
            return Ok(());
        }

        for mode in ["baseline", "test", "chained", "staged"] {
            let temp = tempdir()?;
            let root = temp.path();
            let caller = root.join("caller");
            fs::create_dir(&caller)?;
            run_git(&caller, &["init", "--quiet"])?;
            run_git(&caller, &["config", "user.name", "Caller Guardian"])?;
            run_git(&caller, &["config", "user.email", "caller@example.invalid"])?;
            run_git(&caller, &["config", "core.hooksPath", ".git/fixture-hooks"])?;
            fs::write(caller.join("value.txt"), "base\n")?;
            run_git(&caller, &["add", "."])?;
            run_git(&caller, &["commit", "--quiet", "-m", "caller"])?;
            fs::write(caller.join("value.txt"), "staged\n")?;
            run_git(&caller, &["add", "."])?;
            fs::write(root.join("staged-tree"), run_git(&caller, &["write-tree"])?.trim())?;
            fs::write(caller.join("value.txt"), "unstaged\n")?;
            fs::write(caller.join("untracked.txt"), "unique content\n")?;
            let before = fixture_snapshot(&caller)?;
            let commands = root.join("commands");
            fs::create_dir(&commands)?;
            let executable = std::env::current_exe()?;
            #[cfg(windows)]
            let cargo = {
                fs::write(
                    commands.join("cargo.cmd"),
                    format!(
                        "@echo off\r\n\"{}\" --exact {GATE_CONTEXT_PROBE} --nocapture\r\nexit /b %ERRORLEVEL%\r\n",
                        executable.display()
                    ),
                )?;
                ".\\cargo.cmd"
            };
            #[cfg(not(windows))]
            let cargo = {
                use std::os::unix::fs::PermissionsExt;
                let path = commands.join("cargo");
                let quoted = executable.to_string_lossy().replace('\'', "'\\''");
                fs::write(
                    &path,
                    format!(
                        "#!/bin/sh\nexec '{quoted}' --exact {GATE_CONTEXT_PROBE} --nocapture\n"
                    ),
                )?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
                "./cargo"
            };
            let command = if mode == "staged" {
                format!("{cargo} xtask commit-check staged_tree_identity")
            } else if mode == "chained" {
                #[cfg(windows)]
                let setup = "cmd /C exit 0";
                #[cfg(not(windows))]
                let setup = "true";
                format!("{setup} && {cargo} test")
            } else {
                format!("{cargo} test")
            };
            fs::write(root.join("command"), command)?;
            let mut driver = Command::new(&executable);
            driver.args(["--exact", GATE_CONTEXT_TEST, "--nocapture"]);
            driver = crate::git_environment::isolate(driver);
            driver
                .env(GATE_CONTEXT_ROOT, root)
                .env(GATE_CONTEXT_MODE, mode)
                .env("GIT_DIR", caller.join(".git"))
                .env("GIT_COMMON_DIR", caller.join(".git"))
                .env("GIT_WORK_TREE", &caller)
                .env("GIT_INDEX_FILE", caller.join(".git/index"));
            let output = driver.output()?;
            ensure!(
                output.status.success(),
                "{mode}: driver failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            ensure!(root.join("driver-complete").is_file(), "{mode}: driver did not execute");
            let exit = fs::read_to_string(root.join("exit-code"))?;
            if mode == "baseline" {
                ensure!(exit != "0", "wrong implementation unexpectedly passed");
                ensure!(fixture_snapshot(&caller)? != before, "negative control was vacuous");
                eprintln!("controlled wrong boundary failed and changed disposable caller config");
            } else {
                ensure!(
                    exit == "0",
                    "{mode}: gate failed: {}",
                    fs::read_to_string(root.join("gate.log"))?
                );
                ensure!(fixture_snapshot(&caller)? == before, "{mode}: caller changed");
                ensure!(root.join("probe-complete").is_file(), "{mode}: probe did not execute");
            }
        }
        Ok(())
    }

    #[test]
    fn gates_display_names_match_policy_schema_values() -> color_eyre::eyre::Result<()> {
        assert_eq!(GateTier::PrFast.to_string(), "pr_fast");
        assert_eq!(GateTier::MergeGate.to_string(), "merge_gate");
        assert_eq!(GateTier::Nightly.to_string(), "nightly");
        assert_eq!(GateTier::All.to_string(), "all");

        assert_eq!(GatePlanningRole::AlwaysOn.to_string(), "always_on");
        assert_eq!(GatePlanningRole::RustScoped.to_string(), "rust_scoped");
        assert_eq!(GatePlanningRole::RustFallback.to_string(), "rust_fallback");
        assert_eq!(GatePlanningRole::RustPackageScoped.to_string(), "rust_package_scoped");
        assert_eq!(GatePlanningRole::Static.to_string(), "static");
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn watchdog_timeout_includes_process_cleanup_grace() {
        assert_eq!(
            shell_command_watchdog_timeout(720),
            std::time::Duration::from_secs(795),
            "the Linux watchdog's 75-second TERM/KILL grace must be included in \
             the Rust backstop after the declared execution window"
        );
    }

    #[cfg(windows)]
    #[test]
    fn watchdog_timeout_has_no_unix_cleanup_grace() {
        assert_eq!(shell_command_watchdog_timeout(720), std::time::Duration::from_secs(720));
    }

    #[test]
    fn gates_filter_prefers_explicit_gate_over_tier() -> color_eyre::eyre::Result<()> {
        let policy = policy_with_gates(vec![
            tier_gate("fmt", "pr_fast", "true"),
            tier_gate("nightly-heavy", "nightly", "true"),
        ]);
        let config = GateRunnerConfig {
            tier: GateTier::PrFast,
            gate_filter: Some("nightly-heavy".to_string()),
            ..GateRunnerConfig::default()
        };

        let gates = filter_gates(&policy, &config)?;

        assert_eq!(
            gates.iter().map(|gate| gate.name.as_str()).collect::<Vec<_>>(),
            vec!["nightly-heavy"]
        );
        Ok(())
    }

    #[test]
    fn gates_filter_reports_unknown_explicit_gate() -> color_eyre::eyre::Result<()> {
        let policy = policy_with_gates(vec![tier_gate("fmt", "pr_fast", "true")]);
        let config = GateRunnerConfig {
            gate_filter: Some("missing".to_string()),
            ..GateRunnerConfig::default()
        };

        let Err(error) = filter_gates(&policy, &config) else {
            color_eyre::eyre::bail!("missing gate should fail");
        };

        assert!(error.to_string().contains("No gate found with name 'missing'"));
        Ok(())
    }

    #[test]
    fn gates_filter_orders_merge_gate_policy_by_execution_priority() -> color_eyre::eyre::Result<()>
    {
        let policy = policy_with_gates(vec![
            tier_gate("release", "release", "true"),
            tier_gate("nightly", "nightly", "true"),
            tier_gate("merge", "merge_gate", "true"),
            tier_gate("fmt", "pr_fast", "true"),
            tier_gate("unknown", "experimental", "true"),
        ]);
        let merge_config =
            GateRunnerConfig { tier: GateTier::MergeGate, ..GateRunnerConfig::default() };
        let nightly_config =
            GateRunnerConfig { tier: GateTier::Nightly, ..GateRunnerConfig::default() };

        let merge_gates = filter_gates(&policy, &merge_config)?;
        let nightly_gates = filter_gates(&policy, &nightly_config)?;

        assert_eq!(
            merge_gates.iter().map(|gate| gate.name.as_str()).collect::<Vec<_>>(),
            vec!["fmt", "merge"]
        );
        assert_eq!(
            nightly_gates.iter().map(|gate| gate.name.as_str()).collect::<Vec<_>>(),
            vec!["fmt", "merge", "nightly", "release", "unknown"]
        );
        Ok(())
    }

    // -----------------------------------------------------------------
    // staged_guard_violation / selects_commit_tier_gate (issue #3786):
    // the --staged requirement must fire on every path that can reach a
    // commit-tier gate, not only `--tier commit`.
    // -----------------------------------------------------------------

    fn policy_with_commit_and_pr_fast_gates() -> GatePolicy {
        policy_with_gates(vec![
            tier_gate("staged_tree_identity", "commit", "cargo xtask commit-check x"),
            // `plan_pr_fast_gates` (the real path `plan_gates`-level tests
            // below exercise) requires every pr_fast gate to declare
            // planning.role — a bare `tier_gate` (planning: None) makes it
            // bail with "missing planning.role" before reaching the
            // Nightly/All arms this fixture exists to prove.
            pr_gate("fmt", GatePlanningRole::AlwaysOn, "cargo xtask fmt --check"),
        ])
    }

    #[test]
    fn staged_guard_violation_fires_for_tier_commit_without_staged() -> color_eyre::eyre::Result<()>
    {
        let policy = policy_with_commit_and_pr_fast_gates();
        let config = GateRunnerConfig { tier: GateTier::Commit, ..GateRunnerConfig::default() };

        let violation = staged_guard_violation(&policy, &config)?;

        let message =
            violation.ok_or_else(|| color_eyre::eyre::eyre!("expected a --staged violation"))?;
        assert!(message.contains("--staged"));
        Ok(())
    }

    #[test]
    fn staged_guard_violation_fires_for_gate_name_selecting_a_commit_tier_gate()
    -> color_eyre::eyre::Result<()> {
        // The exact bypass a reviewer confirmed: `--gate <commit-tier-gate>`
        // with the default tier and no `--staged` must be caught the same
        // way as `--tier commit` is, because `filter_gates`'s gate-name
        // path ignores `--tier` entirely.
        let policy = policy_with_commit_and_pr_fast_gates();
        let config = GateRunnerConfig {
            tier: GateTier::MergeGate, // default-ish tier, deliberately not Commit
            gate_filter: Some("staged_tree_identity".to_string()),
            ..GateRunnerConfig::default()
        };

        let violation = staged_guard_violation(&policy, &config)?;

        let message = violation.ok_or_else(|| {
            color_eyre::eyre::eyre!(
                "expected --gate staged_tree_identity (without --staged) to violate the guard"
            )
        })?;
        assert!(message.contains("--staged"));
        assert!(
            message.contains("--gate staged_tree_identity"),
            "message should name the targeted rerun for this specific gate: {message}"
        );
        Ok(())
    }

    #[test]
    fn staged_guard_violation_allows_gate_name_selecting_a_non_commit_gate()
    -> color_eyre::eyre::Result<()> {
        let policy = policy_with_commit_and_pr_fast_gates();
        let config = GateRunnerConfig {
            gate_filter: Some("fmt".to_string()),
            ..GateRunnerConfig::default()
        };

        assert!(staged_guard_violation(&policy, &config)?.is_none());
        Ok(())
    }

    #[test]
    fn staged_guard_violation_none_when_staged_flag_is_set() -> color_eyre::eyre::Result<()> {
        let policy = policy_with_commit_and_pr_fast_gates();
        let config = GateRunnerConfig {
            tier: GateTier::Commit,
            staged: true,
            ..GateRunnerConfig::default()
        };

        assert!(staged_guard_violation(&policy, &config)?.is_none());
        Ok(())
    }

    #[test]
    fn staged_guard_violation_none_in_list_only_mode() -> color_eyre::eyre::Result<()> {
        let policy = policy_with_commit_and_pr_fast_gates();
        let config = GateRunnerConfig {
            tier: GateTier::Commit,
            list_only: true,
            ..GateRunnerConfig::default()
        };

        assert!(staged_guard_violation(&policy, &config)?.is_none());
        Ok(())
    }

    #[test]
    fn staged_guard_violation_none_in_explain_denominator_mode() -> color_eyre::eyre::Result<()> {
        // `--explain-denominator` is as read-only as `--list`: it prints the
        // `ci_route_profile.v1` expansion (#10178) and never executes a gate,
        // so even `--tier all` must not demand `--staged` from it.
        let policy = policy_with_commit_and_pr_fast_gates();
        let config = GateRunnerConfig {
            tier: GateTier::All,
            explain_denominator: true,
            ..GateRunnerConfig::default()
        };

        assert!(staged_guard_violation(&policy, &config)?.is_none());
        Ok(())
    }

    #[test]
    fn staged_guard_violation_none_in_explain_disposition_mode() -> color_eyre::eyre::Result<()> {
        // `--explain-disposition` is as read-only as `--list`: it prints the
        // `gate_disposition.v1` authority (#10176) and never executes a
        // gate, so even `--tier all` must not demand `--staged` from it
        // (review finding: the guard previously fired on explain runs).
        let policy = policy_with_commit_and_pr_fast_gates();
        let config = GateRunnerConfig {
            tier: GateTier::All,
            explain_disposition: true,
            ..GateRunnerConfig::default()
        };

        assert!(staged_guard_violation(&policy, &config)?.is_none());
        Ok(())
    }

    #[test]
    fn staged_guard_violation_none_for_nightly_tier_which_never_selects_commit_gates()
    -> color_eyre::eyre::Result<()> {
        // Regression test for a real send-back: an earlier version of this
        // guard was built on `filter_gates`'s "nightly keeps all gates"
        // notion, which is a *display-only* listing used for `--list` and
        // diverges from what `plan_gates`'s `Nightly` arm actually selects
        // (`NIGHTLY_EXTRA_TIERS` — merge_gate + nightly, never commit).
        // That divergence made `cargo xtask gates --tier nightly` (which
        // `just gates nightly` runs without `--staged`) hard-fail even
        // though nightly runs zero commit-tier gates.
        let policy = policy_with_commit_and_pr_fast_gates();
        let config = GateRunnerConfig { tier: GateTier::Nightly, ..GateRunnerConfig::default() };

        assert!(
            staged_guard_violation(&policy, &config)?.is_none(),
            "--tier nightly must not require --staged: it never selects a commit-tier gate"
        );
        Ok(())
    }

    #[test]
    fn staged_guard_violation_fires_for_all_tier_which_genuinely_includes_commit_gates()
    -> color_eyre::eyre::Result<()> {
        // Unlike Nightly, `GateTier::All`'s `plan_gates` arm
        // (`extend_plan_with_non_pr_fast_static_gates`) really does select
        // every gate regardless of tier, so this one must still require
        // `--staged`.
        let policy = policy_with_commit_and_pr_fast_gates();
        let config = GateRunnerConfig { tier: GateTier::All, ..GateRunnerConfig::default() };

        assert!(staged_guard_violation(&policy, &config)?.is_some());
        Ok(())
    }

    #[test]
    fn staged_guard_violation_none_for_a_tier_without_any_commit_gate()
    -> color_eyre::eyre::Result<()> {
        let policy = policy_with_commit_and_pr_fast_gates();
        let config = GateRunnerConfig { tier: GateTier::PrFast, ..GateRunnerConfig::default() };

        assert!(staged_guard_violation(&policy, &config)?.is_none());
        Ok(())
    }

    #[test]
    fn selects_commit_tier_gate_matches_plan_gates_real_tier_composition()
    -> color_eyre::eyre::Result<()> {
        // The authoritative contract: `selects_commit_tier_gate` must agree
        // with what `plan_gates` actually selects for every tier, not with
        // `filter_gates`'s independently-listed notion (see the Nightly
        // case above, where the two genuinely differ).
        let policy = policy_with_commit_and_pr_fast_gates();
        let for_tier = |tier: GateTier| GateRunnerConfig { tier, ..GateRunnerConfig::default() };

        assert!(selects_commit_tier_gate(&policy, &for_tier(GateTier::Commit))?);
        assert!(!selects_commit_tier_gate(&policy, &for_tier(GateTier::PrFast))?);
        assert!(!selects_commit_tier_gate(&policy, &for_tier(GateTier::MergeGate))?);
        assert!(!selects_commit_tier_gate(&policy, &for_tier(GateTier::Nightly))?);
        assert!(selects_commit_tier_gate(&policy, &for_tier(GateTier::All))?);
        Ok(())
    }

    #[test]
    fn plan_gates_nightly_tier_never_selects_a_commit_tier_gate() -> color_eyre::eyre::Result<()> {
        // Exercises the real `plan_gates()` entry point (not the isolated
        // `staged_guard_violation` fixture) so a future edit to
        // `extend_plan_with_static_tiers`/`NIGHTLY_EXTRA_TIERS` that
        // reintroduces "commit" into nightly's selection fails here even if
        // `selects_commit_tier_gate` weren't kept in sync.
        let policy = policy_with_commit_and_pr_fast_gates();
        let config = GateRunnerConfig {
            tier: GateTier::Nightly,
            base_ref: Some("origin/main".to_string()),
            ..GateRunnerConfig::default()
        };
        let root = crate::utils::project_root()?;

        let plan = plan_gates(&root, &policy, &config)?;
        let names = selected_gate_names(&plan);

        assert!(
            !names.iter().any(|name| name == "staged_tree_identity"),
            "GateTier::Nightly must never select a commit-tier gate: {names:?}"
        );
        Ok(())
    }

    #[test]
    fn plan_gates_all_tier_selects_the_commit_tier_gate() -> color_eyre::eyre::Result<()> {
        let policy = policy_with_commit_and_pr_fast_gates();
        let config = GateRunnerConfig {
            tier: GateTier::All,
            base_ref: Some("origin/main".to_string()),
            ..GateRunnerConfig::default()
        };
        let root = crate::utils::project_root()?;

        let plan = plan_gates(&root, &policy, &config)?;
        let names = selected_gate_names(&plan);

        assert!(
            names.iter().any(|name| name == "staged_tree_identity"),
            "GateTier::All must select every gate, including commit-tier ones: {names:?}"
        );
        Ok(())
    }

    #[test]
    fn plan_pr_fast_gates_falls_back_broadly_when_explicit_base_does_not_resolve()
    -> color_eyre::eyre::Result<()> {
        // #3985 Slice 2 review (PR #4153): before the strict-base fix in
        // `change_set::resolve_base_ref`, an unresolvable EXPLICIT
        // `--base`/`$CI_SCOPE_BASE` (threaded through here as
        // `GateRunnerConfig.base_ref`, which bypasses `select_scope_base`
        // entirely — see `plan_gates`) silently substituted one of
        // `change_set::BASE_CANDIDATES` (typically `origin/main`) instead
        // of surfacing an `Err` that `plan_pr_fast_gates` catches to
        // trigger its `rust_fallback` safety net. That meant PR-fast
        // silently narrowed its scope to whatever the substituted base
        // happened to diff, instead of falling back to the safe broad
        // plan. This test proves the fix: an explicit base that cannot
        // resolve must produce the broad `rust_fallback` plan — not a
        // silently-narrowed scope computed against a substituted base.
        //
        // Mutation-checked: reverting the `resolve_base_ref` strict-base
        // fix (letting an explicit base fall through to
        // `BASE_CANDIDATES`) turns this test red — `clippy_scoped` gets
        // selected (a real, narrowed scope against the substituted base)
        // instead of skipped, and `scope_ok`/`fallback_used` flip to
        // `true`/`false`.
        let policy = policy_with_gates(vec![
            pr_gate(
                "clippy_scoped",
                GatePlanningRole::RustScoped,
                "cargo clippy -p {package_args}",
            ),
            pr_gate("clippy_fallback", GatePlanningRole::RustFallback, "cargo clippy --workspace"),
        ]);
        let config = GateRunnerConfig {
            tier: GateTier::PrFast,
            base_ref: Some("origin/definitely-not-a-real-ref-3985-slice2-parity".to_string()),
            ..GateRunnerConfig::default()
        };
        let root = crate::utils::project_root()?;

        let plan = plan_gates(&root, &policy, &config)?;

        assert!(!plan.scope_ok, "an unresolvable explicit base must NOT produce a valid scope");
        assert!(
            plan.fallback_used,
            "an unresolvable explicit base must trigger the broad rust_fallback plan"
        );
        let reason = plan
            .fallback_reason
            .as_deref()
            .ok_or_else(|| color_eyre::eyre::eyre!("expected a fallback reason"))?;
        assert!(
            reason.contains("ci-scope failed"),
            "fallback reason should explain the ci-scope failure, got: {reason}"
        );

        let selected_names = selected_gate_names(&plan);
        assert!(
            selected_names.iter().any(|name| name == "clippy_fallback"),
            "the broad rust_fallback gate must be selected: {selected_names:?}"
        );
        assert!(
            !selected_names.iter().any(|name| name == "clippy_scoped"),
            "the narrow rust_scoped gate must NOT be selected on an unresolvable explicit \
             base (that would mean the scope was silently narrowed instead of the safety \
             net firing): {selected_names:?}"
        );
        Ok(())
    }

    #[test]
    fn gate_policy_deserializes_gate_defaults() -> color_eyre::eyre::Result<()> {
        let yaml = r#"
schema_version: 1
global:
  default_timeout_seconds: 30
tiers: {}
gates:
  - name: fmt
    tier: pr_fast
    description: format
    command: cargo fmt --check
"#;

        let policy: GatePolicy = serde_yaml_ng::from_str(yaml)?;
        let gate = policy.gates.first().ok_or_else(|| color_eyre::eyre::eyre!("missing gate"))?;

        assert_eq!(policy.schema_version, 1);
        assert_eq!(policy.global.default_timeout_seconds, 30);
        assert_eq!(policy.global.artifact_retention_days, 0);
        assert_eq!(policy.global.default_retry_count, 0);
        assert!(policy.global.environment.is_empty());
        assert!(policy.global.toolchain.is_none());
        assert!(policy.flake_policy.is_none());
        assert!(policy.audit.is_none());

        assert_eq!(gate.name, "fmt");
        assert!(gate.required);
        assert_eq!(gate.timeout_seconds, 300);
        assert_eq!(gate.retry_count, 0);
        assert!(gate.budgets.is_none());
        assert!(!gate.quarantine);
        assert!(gate.tags.is_empty());
        assert!(gate.artifacts.is_empty());
        assert!(gate.matrix.is_none());
        assert!(gate.planning.is_none());
        Ok(())
    }

    #[test]
    fn gate_policy_deserializes_structured_policy_fields() -> color_eyre::eyre::Result<()> {
        let yaml = r##"
schema_version: 1
global:
  default_timeout_seconds: 45
  artifact_retention_days: 5
  default_retry_count: 2
  environment:
    RUST_LOG: debug
  toolchain:
    msrv: "1.95.0"
    components:
      - rustfmt
      - clippy
tiers:
  pr_fast:
    description: fast PR gates
    target_duration_seconds: 60
    enforcement: required
    trigger:
      - pull_request
gates:
  - name: clippy_scoped
    tier: pr_fast
    description: scoped clippy
    required: false
    command: cargo clippy --locked
    timeout_seconds: 90
    retry_count: 1
    budgets:
      max_duration_ms: 1234
      max_warnings: 7
    quarantine: true
    tags:
      - rust
      - lint
    artifacts:
      - target/receipts/clippy.json
    matrix:
      os:
        - ubuntu-latest
    planning:
      role: rust_package_scoped
      packages:
        - xtask
flake_policy:
  max_retries: 2
  auto_quarantine_threshold: 3
  quarantine_duration_days: 14
  quarantined_gates:
    - gate: clippy_scoped
      reason: intermittent runner failure
      quarantined_at: "2026-06-19"
      issue: "#123"
  known_flaky_patterns:
    - pattern: timeout
      reason: slow host
audit:
  receipt_path: target/receipts/gates.json
  log_directory: target/logs
  retention_days: 10
"##;

        let policy: GatePolicy = serde_yaml_ng::from_str(yaml)?;
        let toolchain = policy
            .global
            .toolchain
            .as_ref()
            .ok_or_else(|| color_eyre::eyre::eyre!("missing toolchain"))?;
        let tier = policy
            .tiers
            .get("pr_fast")
            .ok_or_else(|| color_eyre::eyre::eyre!("missing pr_fast tier"))?;
        let gate = policy.gates.first().ok_or_else(|| color_eyre::eyre::eyre!("missing gate"))?;
        let budgets =
            gate.budgets.as_ref().ok_or_else(|| color_eyre::eyre::eyre!("missing budgets"))?;
        let planning =
            gate.planning.as_ref().ok_or_else(|| color_eyre::eyre::eyre!("missing planning"))?;
        let flake_policy = policy
            .flake_policy
            .as_ref()
            .ok_or_else(|| color_eyre::eyre::eyre!("missing flake policy"))?;
        let quarantine = flake_policy
            .quarantined_gates
            .first()
            .ok_or_else(|| color_eyre::eyre::eyre!("missing quarantined gate"))?;
        let flaky = flake_policy
            .known_flaky_patterns
            .first()
            .ok_or_else(|| color_eyre::eyre::eyre!("missing flaky pattern"))?;
        let audit =
            policy.audit.as_ref().ok_or_else(|| color_eyre::eyre::eyre!("missing audit"))?;

        assert_eq!(policy.global.artifact_retention_days, 5);
        assert_eq!(policy.global.default_retry_count, 2);
        assert_eq!(policy.global.environment.get("RUST_LOG").map(String::as_str), Some("debug"));
        assert_eq!(toolchain.msrv.as_deref(), Some("1.95.0"));
        assert_eq!(toolchain.components, vec!["rustfmt", "clippy"]);

        assert_eq!(tier.description, "fast PR gates");
        assert_eq!(tier.target_duration_seconds, 60);
        assert_eq!(tier.enforcement, "required");
        assert_eq!(tier.trigger.len(), 1);

        assert_eq!(gate.name, "clippy_scoped");
        assert!(!gate.required);
        assert_eq!(gate.timeout_seconds, 90);
        assert_eq!(gate.retry_count, 1);
        assert_eq!(budgets.max_duration_ms, Some(1234));
        assert_eq!(budgets.max_warnings, Some(7));
        assert!(gate.quarantine);
        assert_eq!(gate.tags, vec!["rust", "lint"]);
        assert_eq!(gate.artifacts, vec!["target/receipts/clippy.json"]);
        assert!(gate.matrix.is_some());
        assert_eq!(planning.role, GatePlanningRole::RustPackageScoped);
        assert_eq!(planning.packages, vec!["xtask"]);

        assert_eq!(flake_policy.max_retries, 2);
        assert_eq!(flake_policy.auto_quarantine_threshold, 3);
        assert_eq!(flake_policy.quarantine_duration_days, 14);
        assert_eq!(quarantine.gate, "clippy_scoped");
        assert_eq!(quarantine.issue.as_deref(), Some("#123"));
        assert_eq!(flaky.pattern, "timeout");
        assert_eq!(flaky.reason, "slow host");
        assert_eq!(audit.receipt_path, "target/receipts/gates.json");
        assert_eq!(audit.log_directory, "target/logs");
        assert_eq!(audit.retention_days, 10);
        Ok(())
    }

    #[test]
    fn load_policy_for_inspection_reads_yaml_file() -> color_eyre::eyre::Result<()> {
        let tmp = tempdir()?;
        let policy_path = tmp.path().join("gate-policy.yaml");
        fs::write(
            &policy_path,
            r#"
schema_version: 1
global:
  default_timeout_seconds: 30
tiers: {}
gates:
  - name: fmt
    tier: pr_fast
    description: format
    command: cargo fmt --check
"#,
        )?;

        let policy = load_policy_for_inspection(&policy_path)?;
        let gate = policy.gates.first().ok_or_else(|| color_eyre::eyre::eyre!("missing gate"))?;

        assert_eq!(policy.schema_version, 1);
        assert_eq!(policy.gates.len(), 1);
        assert_eq!(gate.name, "fmt");
        Ok(())
    }

    #[test]
    fn load_policy_for_inspection_reports_missing_file() -> color_eyre::eyre::Result<()> {
        let tmp = tempdir()?;
        let policy_path = tmp.path().join("missing-gate-policy.yaml");

        let Err(error) = load_policy_for_inspection(&policy_path) else {
            color_eyre::eyre::bail!("missing policy file should fail");
        };

        let message = error.to_string();
        assert!(message.contains("Failed to read gate policy"));
        assert!(message.contains("missing-gate-policy.yaml"));
        Ok(())
    }

    #[test]
    fn load_policy_for_inspection_reports_yaml_parse_error() -> color_eyre::eyre::Result<()> {
        let tmp = tempdir()?;
        let policy_path = tmp.path().join("gate-policy.yaml");
        fs::write(&policy_path, "schema_version: [")?;

        let Err(error) = load_policy_for_inspection(&policy_path) else {
            color_eyre::eyre::bail!("malformed policy should fail");
        };

        let message = error.to_string();
        assert!(message.contains("Failed to parse gate policy"));
        assert!(message.contains("gate-policy.yaml"));
        Ok(())
    }

    #[test]
    fn pr_fast_prose_only_keeps_always_on_and_skips_rust_lanes() -> color_eyre::eyre::Result<()> {
        let gates = vec![
            pr_gate("fmt", GatePlanningRole::AlwaysOn, "cargo xtask fmt --check"),
            pr_gate("clippy_scoped", GatePlanningRole::RustScoped, "cargo clippy {package_args}"),
            pr_gate("unit_core", GatePlanningRole::RustFallback, "cargo test -p perl-parser"),
        ];

        let plan = build_pr_fast_plan_from_scope(
            GateTier::PrFast,
            "origin/master".to_string(),
            gates,
            Some(scope_output("prose_only", &[], &[], &[])),
            true,
            false,
            None,
        )?;

        assert_eq!(selected_gate_names(&plan), vec!["fmt"]);
        assert_eq!(skipped_gate_names(&plan), vec!["clippy_scoped", "unit_core"]);
        assert!(!plan.fallback_used);
        assert!(plan.skipped.iter().all(|gate| gate.reason.contains("diff_class=prose_only")));
        Ok(())
    }

    #[test]
    fn pr_fast_code_diff_selects_scoped_rust_lanes_with_full_package_scope()
    -> color_eyre::eyre::Result<()> {
        let gates = vec![
            pr_gate("fmt", GatePlanningRole::AlwaysOn, "cargo xtask fmt --check"),
            pr_gate(
                "clippy_scoped",
                GatePlanningRole::RustScoped,
                "cargo clippy --locked {package_args} -- -D warnings",
            ),
            pr_gate(
                "unit_scoped",
                GatePlanningRole::RustScoped,
                "cargo test --locked --lib {package_args}",
            ),
            pr_gate(
                "check_tests_scoped",
                GatePlanningRole::RustScoped,
                "cargo check --locked --tests {package_args}",
            ),
            pr_gate("clippy_core", GatePlanningRole::RustFallback, "cargo clippy -p perl-parser"),
        ];

        let plan = build_pr_fast_plan_from_scope(
            GateTier::PrFast,
            "origin/master".to_string(),
            gates,
            Some(scope_output("code", &["perl-parser"], &["perl-lsp-rs"], &["perl-dap"])),
            true,
            false,
            None,
        )?;

        assert_eq!(
            selected_gate_names(&plan),
            vec!["fmt", "clippy_scoped", "unit_scoped", "check_tests_scoped"]
        );
        assert_eq!(
            plan.package_args,
            vec!["-p", "perl-dap", "-p", "perl-lsp-rs", "-p", "perl-parser"]
        );
        assert_eq!(skipped_gate_names(&plan), vec!["clippy_core"]);
        let clippy = plan
            .selected
            .iter()
            .find(|planned| planned.gate.name == "clippy_scoped")
            .ok_or_else(|| color_eyre::eyre::eyre!("missing clippy_scoped plan"))?;
        assert!(clippy.gate.command.contains("-p perl-parser"));
        assert!(clippy.gate.command.contains("-p perl-lsp-rs"));
        assert!(clippy.gate.command.contains("-p perl-dap"));
        Ok(())
    }

    #[test]
    fn scoped_gate_filter_preserves_full_tier_scope_and_dispositions()
    -> color_eyre::eyre::Result<()> {
        for scenario in ["code", "prose", "missing-metadata"] {
            let repo = isolated_git_repo_with_origin_main()?;
            let root = repo.path();
            if scenario != "missing-metadata" {
                fs::create_dir_all(root.join("crates/smoke-probe/src"))?;
                fs::write(
                    root.join("Cargo.toml"),
                    "[workspace]\nmembers = [\"crates/smoke-probe\"]\nresolver = \"2\"\n",
                )?;
                fs::write(
                    root.join("crates/smoke-probe/Cargo.toml"),
                    "[package]\nname = \"smoke-probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                )?;
                fs::write(root.join("crates/smoke-probe/src/lib.rs"), "pub fn probe() {}\n")?;
                run_git(root, &["add", "."])?;
                run_git(root, &["commit", "--quiet", "-m", "workspace fixture"])?;
                run_git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
            }
            let changed =
                if scenario == "code" { "crates/smoke-probe/src/lib.rs" } else { "README.md" };
            fs::write(root.join(changed), "// changed\n")?;
            run_git(root, &["add", "."])?;
            run_git(root, &["commit", "--quiet", "-m", "subject change"])?;
            let mut policy = policy_with_gates(vec![
                pr_gate("fmt", GatePlanningRole::AlwaysOn, "cargo xtask fmt --check"),
                pr_gate(
                    "unit_routed_full_build",
                    GatePlanningRole::RustScoped,
                    "cargo test --locked --tests {package_args} --no-run",
                ),
                pr_gate(
                    "unit_routed_full",
                    GatePlanningRole::RustScoped,
                    "cargo test --locked --tests {package_args}",
                ),
                pr_gate(
                    "unit_core",
                    GatePlanningRole::RustFallback,
                    "cargo test --workspace --lib",
                ),
            ]);
            policy.tiers.insert(
                "pr_fast".into(),
                super::TierDefinition {
                    description: "fixture".into(),
                    target_duration_seconds: 30,
                    enforcement: "required".into(),
                    trigger: Vec::new(),
                },
            );
            let mut config = GateRunnerConfig {
                tier: GateTier::PrFast,
                base_ref: Some("origin/main".to_string()),
                ..GateRunnerConfig::default()
            };
            let full = plan_gates(root, &policy, &config)?;
            config.gate_filter = Some("unit_routed_full_build".to_string());
            let filtered = plan_gates(root, &policy, &config)?;
            let expected: Vec<_> = full
                .selected
                .iter()
                .filter(|row| row.gate.name == "unit_routed_full_build")
                .map(|row| &row.gate.command)
                .collect();
            assert_eq!(
                filtered.selected.iter().map(|row| &row.gate.command).collect::<Vec<_>>(),
                expected,
                "{scenario}"
            );
            assert_eq!(filtered.package_args, full.package_args, "{scenario}");
            assert_eq!(filtered.fallback_used, full.fallback_used, "{scenario}");
            assert_eq!(filtered.scope_ok, full.scope_ok, "{scenario}");
            config.gate_filter = Some("unit_routed_full".to_string());
            let runtime = plan_gates(root, &policy, &config)?;
            let expansion = super::route_profile::expand(
                &policy,
                super::route_profile::RequestedProfile::PrFast,
                Some("unit_routed_full"),
            );
            assert_eq!(expansion.resolution, super::route_profile::ExpansionResolution::Complete);
            assert_eq!(
                expansion.denominator,
                vec!["unit_routed_full".to_string(), "unit_routed_full_build".to_string()]
            );
            let mut missing = policy.clone();
            missing.gates.retain(|gate| gate.name != "unit_routed_full_build");
            assert!(plan_gates(root, &missing, &config).is_err());
            let invalid = super::route_profile::expand(
                &missing,
                super::route_profile::RequestedProfile::PrFast,
                Some("unit_routed_full"),
            );
            assert_eq!(invalid.resolution, super::route_profile::ExpansionResolution::Invalid);
            assert!(
                invalid
                    .detail
                    .as_deref()
                    .is_some_and(|message| message.contains("unit_routed_full_build is missing"))
            );
            for case in ["cross-tier", "reversed"] {
                let mut invalid_policy = policy.clone();
                if case == "cross-tier" {
                    invalid_policy.gates[1].tier = "commit".into();
                } else {
                    invalid_policy.gates.swap(1, 2);
                }
                assert!(plan_gates(root, &invalid_policy, &config).is_err());
                assert!(super::staged_guard_violation(&invalid_policy, &config).is_err());
                assert_eq!(
                    super::route_profile::expand(
                        &invalid_policy,
                        super::route_profile::RequestedProfile::PrFast,
                        Some("unit_routed_full")
                    )
                    .resolution,
                    super::route_profile::ExpansionResolution::Invalid
                );
            }

            let expected_pair: Vec<_> = full
                .selected
                .iter()
                .filter(|row| {
                    matches!(row.gate.name.as_str(), "unit_routed_full_build" | "unit_routed_full")
                })
                .map(|row| (&row.gate.name, &row.gate.command))
                .collect();
            assert_eq!(
                runtime
                    .selected
                    .iter()
                    .map(|row| (&row.gate.name, &row.gate.command))
                    .collect::<Vec<_>>(),
                expected_pair
            );
            assert_eq!(runtime.package_args, full.package_args);
            if scenario == "code" {
                assert_eq!(
                    selected_gate_names(&runtime),
                    vec!["unit_routed_full_build", "unit_routed_full"]
                );
            } else {
                assert_eq!(
                    skipped_gate_names(&runtime),
                    vec!["unit_routed_full_build", "unit_routed_full"]
                );
            }

            if scenario == "code" {
                assert_eq!(filtered.package_args, vec!["-p", "smoke-probe"]);
                assert_eq!(selected_gate_names(&filtered), vec!["unit_routed_full_build"]);
                assert!(!filtered.selected[0].gate.command.contains("{package_args}"));
            } else {
                assert!(filtered.selected.is_empty(), "no empty scope may widen to workspace");
                assert_eq!(skipped_gate_names(&filtered), vec!["unit_routed_full_build"]);
                assert_eq!(
                    filtered.skipped[0].reason,
                    full.skipped
                        .iter()
                        .find(|row| row.name == "unit_routed_full_build")
                        .ok_or_else(|| color_eyre::eyre::eyre!("missing skipped build row"))?
                        .reason
                );
            }
        }
        Ok(())
    }

    #[test]
    fn explicit_gate_filter_uses_static_plan_without_ci_scope() -> color_eyre::eyre::Result<()> {
        let policy = policy_with_gates(vec![
            pr_gate("fmt", GatePlanningRole::AlwaysOn, "cargo xtask fmt --check"),
            tier_gate("clippy_full", "merge_gate", "cargo clippy --workspace"),
        ]);
        let config = GateRunnerConfig {
            tier: GateTier::All,
            gate_filter: Some("clippy_full".to_string()),
            base_ref: Some("origin/main".to_string()),
            ..GateRunnerConfig::default()
        };

        let plan = plan_gates(Path::new("."), &policy, &config)?;

        assert_eq!(plan.tier, GateTier::All);
        assert_eq!(plan.base, "origin/main");
        assert!(plan.scope.is_none(), "filtered static gate plans must not run ci-scope");
        assert!(plan.scope_ok);
        assert!(!plan.fallback_used);
        assert!(plan.package_args.is_empty());
        assert_eq!(selected_gate_names(&plan), vec!["clippy_full"]);
        assert_eq!(plan.selected[0].role, GatePlanningRole::Static);
        assert_eq!(plan.selected[0].reason, "selected by static policy filter");
        Ok(())
    }

    /// Spin up a throwaway git repo with one commit and a synthetic
    /// `origin/main` remote-tracking ref. The fixture mirrors the live
    /// repo shape that `plan_gates` expects (`base_ref: "origin/main"`
    /// resolves via `change_set::resolve_base_ref`, and the second pass at
    /// `gates.rs:1619` calls `git rev-parse --verify origin/main^{commit}`)
    /// without touching the live project index — see issue #15413:
    /// running `git write-tree` against the real index races against
    /// parallel tests' transient `git add`/`rm` locks and flakes ~1/8.
    fn isolated_git_repo_with_origin_main() -> Result<tempfile::TempDir> {
        let dir = tempfile::tempdir().context("failed to create temp repo dir")?;
        let root = dir.path();
        for args in [
            vec!["init", "--quiet"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test"],
            vec!["config", "core.fileMode", "false"],
        ] {
            let status = fixture_git_command(root)
                .args(&args)
                .status()
                .with_context(|| format!("failed to run git {args:?}"))?;
            if !status.success() {
                bail!("git {args:?} failed in isolated repo setup");
            }
        }
        // Stage one file and commit so `git write-tree` returns a non-empty
        // tree and `origin/main^{commit}` resolves to a real commit. Without
        // a commit, `change_set::resolve_base_ref` rejects `origin/main`
        // (see #3985 Slice 2 review), and the second-pass
        // `rev-parse --verify origin/main^{commit}` would also fail.
        std::fs::write(root.join("seed.txt"), "seed\n")
            .context("failed to write seed file in isolated repo")?;
        for args in [vec!["add", "seed.txt"], vec!["commit", "--quiet", "-m", "seed"]] {
            let status = fixture_git_command(root)
                .args(&args)
                .status()
                .with_context(|| format!("failed to run git {args:?}"))?;
            if !status.success() {
                bail!("git {args:?} failed in isolated repo setup");
            }
        }
        // Synthesize `refs/remotes/origin/main` at HEAD so `git rev-parse
        // --verify origin/main` succeeds without actually setting up a
        // remote. The real repository has this because it is a clone of
        // `origin`; tests must mirror that exact shape because
        // `change_set::resolve_base_ref` only accepts explicit bases that
        // exist (issue #3985: no silent substitution).
        let head = String::from_utf8(
            fixture_git_command(root)
                .args(["rev-parse", "HEAD"])
                .output()
                .context("failed to run git rev-parse HEAD")?
                .stdout,
        )
        .context("git rev-parse HEAD output was not UTF-8")?;
        let head = head.trim();
        let status = fixture_git_command(root)
            .args(["update-ref", "refs/remotes/origin/main", head])
            .status()
            .context("failed to run git update-ref for origin/main")?;
        if !status.success() {
            bail!("git update-ref refs/remotes/origin/main failed");
        }
        Ok(dir)
    }

    #[test]
    fn plan_gates_threads_staged_tree_oid_into_non_commit_tiers() -> color_eyre::eyre::Result<()> {
        isolated_fixture_test(
            concat!(module_path!(), "::plan_gates_threads_staged_tree_oid_into_non_commit_tiers"),
            || {
                // Regression for a deep-review P1 on PR #4016: `plan_pr_fast_gates`
                // always returns `staged_tree_oid: None` on its own (it has no
                // reason to know about `--staged`), so `--tier merge_gate/nightly
                // /all --staged` must re-thread the resolved OID after calling it —
                // otherwise a transitively-selected commit-tier gate (`nightly`/
                // `all` keep every gate regardless of tier) runs against the exact
                // staged tree, but the receipt's `staged_tree_oid` silently stays
                // `None`, losing the very identity `--staged` was supposed to prove.
                //
                // Runs against an isolated git repo (issue #15413): the prior
                // implementation called `git write-tree` against the live project
                // root, which races against transient `git index.lock` files held
                // by parallel tests and flakes ~1/8 in clean-main runs. Production
                // `staged_tree_oid` must keep surfacing a persistent lock as a real
                // error — the fix lives in the test, not in the production path.
                let policy = policy_with_gates(vec![
                    pr_gate("fmt", GatePlanningRole::AlwaysOn, "cargo xtask fmt --check"),
                    tier_gate(
                        "staged_tree_identity",
                        "commit",
                        "cargo xtask commit-check staged_tree_identity",
                    ),
                ]);
                let config = GateRunnerConfig {
                    tier: GateTier::All,
                    base_ref: Some("origin/main".to_string()),
                    staged: true,
                    ..GateRunnerConfig::default()
                };
                let repo = isolated_git_repo_with_origin_main()?;
                let root = repo.path();

                let plan = plan_gates(root, &policy, &config)?;

                assert!(
                    plan.staged_tree_oid.is_some(),
                    "--staged must thread the tree OID into the plan for --tier all, not only \
                 --tier commit"
                );
                Ok(())
            },
        )
    }

    /// Confirms the isolated-repo helper resolves the exact refs `plan_gates`
    /// will probe. Regression guard for #15413: if the helper ever stops
    /// publishing `origin/main` (or stops committing), the test above will
    /// flake at `change_set::resolve_base_ref` — this test names that seam so
    /// the fix is local.
    #[test]
    fn isolated_repo_helper_publishes_origin_main_and_seed_commit() -> color_eyre::eyre::Result<()>
    {
        isolated_fixture_test(
            concat!(module_path!(), "::isolated_repo_helper_publishes_origin_main_and_seed_commit"),
            || {
                let repo = isolated_git_repo_with_origin_main()?;
                let root = repo.path();

                let head_exists = fixture_git_command(root)
                    .args(["rev-parse", "--verify", "HEAD"])
                    .status()
                    .context("failed to run git rev-parse HEAD")?
                    .success();
                assert!(head_exists, "isolated repo must have a HEAD commit");

                let origin_main_exists = fixture_git_command(root)
                    .args(["rev-parse", "--verify", "--quiet", "origin/main"])
                    .status()
                    .context("failed to run git rev-parse origin/main")?
                    .success();
                assert!(
                    origin_main_exists,
                    "isolated repo must synthesize refs/remotes/origin/main so \
                 change_set::resolve_base_ref accepts the explicit base"
                );

                let head_oid = String::from_utf8(
                    fixture_git_command(root)
                        .args(["rev-parse", "HEAD"])
                        .output()
                        .context("failed to run git rev-parse HEAD for OID")?
                        .stdout,
                )
                .context("git rev-parse HEAD output was not UTF-8")?;
                let origin_main_oid = String::from_utf8(
                    fixture_git_command(root)
                        .args(["rev-parse", "--verify", "origin/main"])
                        .output()
                        .context("failed to run git rev-parse origin/main for OID")?
                        .stdout,
                )
                .context("git rev-parse origin/main output was not UTF-8")?;
                assert_eq!(
                    head_oid.trim(),
                    origin_main_oid.trim(),
                    "origin/main must point at the seeded commit"
                );

                // And the staged-tree OID query itself must succeed against the
                // isolated repo -- this is the exact call site the original flake
                // hit via the live project index.
                let staged_tree = super::super::staged::staged_tree_oid(root)?;
                assert!(
                    !staged_tree.is_empty(),
                    "staged_tree_oid must return a non-empty OID against the isolated repo"
                );
                Ok(())
            },
        )
    }

    #[test]
    fn pr_fast_scope_failure_preserves_always_on_and_uses_fallback() -> color_eyre::eyre::Result<()>
    {
        let gates = vec![
            pr_gate("fmt", GatePlanningRole::AlwaysOn, "cargo xtask fmt --check"),
            pr_gate("clippy_scoped", GatePlanningRole::RustScoped, "cargo clippy {package_args}"),
            pr_gate("clippy_core", GatePlanningRole::RustFallback, "cargo clippy -p perl-parser"),
            pr_gate("unit_core", GatePlanningRole::RustFallback, "cargo test -p perl-parser"),
        ];

        let plan = build_pr_fast_plan_from_scope(
            GateTier::PrFast,
            "origin/master".to_string(),
            gates,
            None,
            false,
            true,
            Some("scope failed".to_string()),
        )?;

        assert_eq!(selected_gate_names(&plan), vec!["fmt", "clippy_core", "unit_core"]);
        assert_eq!(skipped_gate_names(&plan), vec!["clippy_scoped"]);
        assert!(!plan.scope_ok);
        assert!(plan.fallback_used);
        assert_eq!(plan.fallback_reason.as_deref(), Some("scope failed"));
        Ok(())
    }

    #[test]
    fn vscode_types_inputs_reach_routed_fence_test() -> color_eyre::eyre::Result<()> {
        let root = crate::utils::project_root()?;
        let policy = load_policy_for_inspection(&root.join(".ci/gate-policy.yaml"))?;
        let gate = policy
            .gates
            .iter()
            .find(|gate| gate.name == "unit_routed_full")
            .cloned()
            .ok_or_else(|| color_eyre::eyre::eyre!("missing routed test gate"))?;
        let metadata = serde_json::json!({
            "packages": [{"name": "xtask", "id": "xtask 0.1.0",
                "manifest_path": "/workspace/xtask/Cargo.toml"}],
            "resolve": {"nodes": [{"id": "xtask 0.1.0", "deps": []}]}
        });
        for (file, selected) in [
            ("vscode-extension/package.json", true),
            (".github/dependabot.yml", true),
            ("vscode-extension/README.md", false),
            ("vscode-extension/tsconfig.json", false),
        ] {
            let scope = crate::tasks::ci_scope::classify_files(
                &[file.to_string()],
                &metadata,
                "/workspace",
            )?;
            let plan = build_pr_fast_plan_from_scope(
                GateTier::PrFast,
                "origin/main".to_string(),
                vec![gate.clone()],
                Some(scope),
                true,
                false,
                None,
            )?;
            assert_eq!(!plan.selected.is_empty(), selected, "wrong routing for {file}");
            if selected {
                assert!(
                    plan.selected[0].gate.command.contains("--tests -p xtask"),
                    "{file} must run xtask integration tests, including the types fence"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn pr_fast_non_rust_owned_inputs_reach_routed_integration_tests() -> color_eyre::eyre::Result<()>
    {
        let root = crate::utils::project_root()?;
        let policy = load_policy_for_inspection(&root.join(".ci/gate-policy.yaml"))?;
        let gate = policy
            .gates
            .iter()
            .find(|gate| gate.name == "unit_routed_full")
            .cloned()
            .ok_or_else(|| color_eyre::eyre::eyre!("missing routed test gate"))?;
        assert!(gate.required, "the routed integration cohort must remain required in its tier");
        let metadata = serde_json::json!({
            "packages": [{"name": "xtask", "id": "xtask 0.1.0",
                "manifest_path": "/workspace/xtask/Cargo.toml"}],
            "resolve": {"nodes": [{"id": "xtask 0.1.0", "deps": []}]}
        });
        for file in [
            ".ci/gate-policy.yaml",
            ".ci/policies/required-checks.toml",
            ".ci/schemas/ci-route-plan.v1.schema.json",
        ] {
            let scope = crate::tasks::ci_scope::classify_files(
                &[file.to_string()],
                &metadata,
                "/workspace",
            )?;
            assert_eq!(scope.diff_class, "ci_config", "the input remains non-Rust: {file}");
            assert_eq!(
                super::selected_package_names(&scope),
                vec!["xtask"],
                "owner missing: {file}"
            );
            let plan = super::plan_pr_fast_gates(
                &root,
                vec![gate.clone()],
                "origin/main".to_string(),
                Some(scope),
            )?;
            assert_eq!(selected_gate_names(&plan), vec!["unit_routed_full"], "lost proof: {file}");
            assert!(
                plan.selected[0].gate.command.contains("--tests -p xtask"),
                "{file} must execute its owner's integration contracts"
            );
            assert!(!plan.fallback_used, "explicit owner must not select broad fallback: {file}");
        }
        Ok(())
    }

    #[test]
    fn pr_fast_owned_non_rust_bin_only_input_uses_target_metadata() -> color_eyre::eyre::Result<()>
    {
        let root = crate::utils::project_root()?;
        let policy = load_policy_for_inspection(&root.join(".ci/gate-policy.yaml"))?;
        let gates: Vec<_> = policy
            .gates
            .into_iter()
            .filter(|gate| matches!(gate.name.as_str(), "unit_scoped" | "unit_routed_full"))
            .collect();
        assert_eq!(gates.len(), 2, "both library and integration selectors must be present");
        let metadata = serde_json::json!({
            "packages": [{"name": "perl-core-test-runner", "id": "perl-core-test-runner 0.1.0",
                "manifest_path": "/workspace/crates/perl-core-test-runner/Cargo.toml"}],
            "resolve": {"nodes": [{"id": "perl-core-test-runner 0.1.0", "deps": []}]}
        });
        let scope = crate::tasks::ci_scope::classify_files(
            &["crates/perl-core-test-runner/tests/fixtures/selector_input.json".to_string()],
            &metadata,
            "/workspace",
        )?;
        assert_eq!(scope.diff_class, "docs_as_code");
        assert_eq!(super::selected_package_names(&scope), vec!["perl-core-test-runner"]);

        // A partial repair that honors ownership but omits target indexing
        // wrongly selects --lib for this package, which has only bin targets.
        let without_metadata = build_pr_fast_plan_from_scope(
            GateTier::PrFast,
            "origin/main".to_string(),
            gates.clone(),
            Some(scope.clone()),
            true,
            false,
            None,
        )?;
        assert!(selected_gate_names(&without_metadata).contains(&"unit_scoped".to_string()));

        let plan = super::plan_pr_fast_gates(&root, gates, "origin/main".to_string(), Some(scope))?;
        assert_eq!(selected_gate_names(&plan), vec!["unit_routed_full"]);
        assert!(plan.selected[0].gate.command.contains("--tests -p perl-core-test-runner"));
        assert_eq!(skipped_gate_names(&plan), vec!["unit_scoped"]);
        assert!(plan.skipped[0].reason.contains("no ci-scope selected packages have a lib target"));
        assert!(!plan.fallback_used);
        Ok(())
    }

    #[test]
    fn pr_fast_docs_as_code_keeps_always_on_and_skips_rust_lanes() -> color_eyre::eyre::Result<()> {
        let gates = vec![
            pr_gate("fmt", GatePlanningRole::AlwaysOn, "cargo xtask fmt --check"),
            pr_gate("clippy_scoped", GatePlanningRole::RustScoped, "cargo clippy {package_args}"),
            pr_gate("unit_core", GatePlanningRole::RustFallback, "cargo test -p perl-parser"),
        ];

        let plan = build_pr_fast_plan_from_scope(
            GateTier::PrFast,
            "origin/master".to_string(),
            gates,
            Some(scope_output("docs_as_code", &[], &[], &[])),
            true,
            false,
            None,
        )?;

        assert_eq!(selected_gate_names(&plan), vec!["fmt"]);
        assert_eq!(skipped_gate_names(&plan), vec!["clippy_scoped", "unit_core"]);
        assert!(!plan.fallback_used);
        assert!(plan.skipped.iter().all(|gate| gate.reason.contains("diff_class=docs_as_code")));
        Ok(())
    }

    #[test]
    fn pr_fast_ci_config_keeps_always_on_and_skips_rust_lanes() -> color_eyre::eyre::Result<()> {
        let gates = vec![
            pr_gate("fmt", GatePlanningRole::AlwaysOn, "cargo xtask fmt --check"),
            pr_gate("clippy_scoped", GatePlanningRole::RustScoped, "cargo clippy {package_args}"),
            pr_gate("unit_core", GatePlanningRole::RustFallback, "cargo test -p perl-parser"),
        ];

        let plan = build_pr_fast_plan_from_scope(
            GateTier::PrFast,
            "origin/master".to_string(),
            gates,
            Some(scope_output("ci_config", &[], &[], &[])),
            true,
            false,
            None,
        )?;

        assert_eq!(selected_gate_names(&plan), vec!["fmt"]);
        assert_eq!(skipped_gate_names(&plan), vec!["clippy_scoped", "unit_core"]);
        assert!(!plan.fallback_used);
        assert!(plan.skipped.iter().all(|gate| gate.reason.contains("diff_class=ci_config")));
        Ok(())
    }

    #[test]
    fn pr_fast_code_diff_with_empty_package_set_uses_fallback() -> color_eyre::eyre::Result<()> {
        let gates = vec![
            pr_gate("fmt", GatePlanningRole::AlwaysOn, "cargo xtask fmt --check"),
            pr_gate("clippy_scoped", GatePlanningRole::RustScoped, "cargo clippy {package_args}"),
            pr_gate("clippy_core", GatePlanningRole::RustFallback, "cargo clippy -p perl-parser"),
        ];

        let plan = build_pr_fast_plan_from_scope(
            GateTier::PrFast,
            "origin/master".to_string(),
            gates,
            Some(scope_output("code", &[], &[], &[])),
            true,
            true,
            Some("ci-scope produced no package scope for a Rust-relevant diff".to_string()),
        )?;

        assert_eq!(selected_gate_names(&plan), vec!["fmt", "clippy_core"]);
        assert_eq!(skipped_gate_names(&plan), vec!["clippy_scoped"]);
        assert!(plan.fallback_used);
        Ok(())
    }

    #[test]
    fn pr_fast_package_scoped_gate_runs_only_when_package_selected() -> color_eyre::eyre::Result<()>
    {
        let gates = vec![
            pr_gate("fmt", GatePlanningRole::AlwaysOn, "cargo xtask fmt --check"),
            package_pr_gate("perl_token_leaf_contract", vec!["perl-token".to_string()]),
        ];

        let selected_plan = build_pr_fast_plan_from_scope(
            GateTier::PrFast,
            "origin/master".to_string(),
            gates.clone(),
            Some(scope_output("code", &["perl-token"], &[], &[])),
            true,
            false,
            None,
        )?;
        assert_eq!(selected_gate_names(&selected_plan), vec!["fmt", "perl_token_leaf_contract"]);

        let skipped_plan = build_pr_fast_plan_from_scope(
            GateTier::PrFast,
            "origin/master".to_string(),
            gates,
            Some(scope_output("code", &["perl-parser"], &[], &[])),
            true,
            false,
            None,
        )?;
        assert_eq!(selected_gate_names(&skipped_plan), vec!["fmt"]);
        assert_eq!(skipped_gate_names(&skipped_plan), vec!["perl_token_leaf_contract"]);
        Ok(())
    }

    #[test]
    fn pr_fast_package_scoped_gate_runs_on_scope_failure() -> color_eyre::eyre::Result<()> {
        let gates = vec![
            pr_gate("fmt", GatePlanningRole::AlwaysOn, "cargo xtask fmt --check"),
            package_pr_gate("perl_token_leaf_contract", vec!["perl-token".to_string()]),
            pr_gate("unit_core", GatePlanningRole::RustFallback, "cargo test -p perl-parser"),
        ];

        let plan = build_pr_fast_plan_from_scope(
            GateTier::PrFast,
            "origin/master".to_string(),
            gates,
            None,
            false,
            true,
            Some("scope failed".to_string()),
        )?;

        assert_eq!(
            selected_gate_names(&plan),
            vec!["fmt", "perl_token_leaf_contract", "unit_core"]
        );
        assert!(plan.fallback_used);
        Ok(())
    }

    #[test]
    fn pr_fast_lib_scoped_gate_filters_packages_without_lib_targets() -> color_eyre::eyre::Result<()>
    {
        let gates = vec![
            pr_gate(
                "unit_scoped",
                GatePlanningRole::RustScoped,
                "cargo test --locked --lib {package_args}",
            ),
            pr_gate(
                "check_tests_scoped",
                GatePlanningRole::RustScoped,
                "cargo check --locked --tests {package_args}",
            ),
        ];
        let target_index =
            PackageTargetIndex { lib_packages: HashSet::from(["perl-parser".to_string()]) };

        let plan = build_pr_fast_plan_from_scope_with_targets(
            GateTier::PrFast,
            "origin/master".to_string(),
            gates,
            Some(scope_output("code", &["perl-parser", "xtask"], &[], &[])),
            true,
            false,
            None,
            Some(&target_index),
        )?;

        let Some(unit) = plan.selected.iter().find(|planned| planned.gate.name == "unit_scoped")
        else {
            color_eyre::eyre::bail!("missing unit_scoped plan");
        };
        assert!(unit.gate.command.contains("-p perl-parser"));
        assert!(!unit.gate.command.contains("-p xtask"));

        let Some(check_tests) =
            plan.selected.iter().find(|planned| planned.gate.name == "check_tests_scoped")
        else {
            color_eyre::eyre::bail!("missing check_tests_scoped plan");
        };
        assert!(check_tests.gate.command.contains("-p perl-parser"));
        assert!(check_tests.gate.command.contains("-p xtask"));
        Ok(())
    }

    #[test]
    fn pr_fast_lib_scoped_gate_skips_when_no_selected_package_has_lib_target()
    -> color_eyre::eyre::Result<()> {
        let gates = vec![pr_gate(
            "unit_scoped",
            GatePlanningRole::RustScoped,
            "cargo test --locked --lib {package_args}",
        )];
        let target_index = PackageTargetIndex { lib_packages: HashSet::new() };

        let plan = build_pr_fast_plan_from_scope_with_targets(
            GateTier::PrFast,
            "origin/master".to_string(),
            gates,
            Some(scope_output("code", &["xtask"], &[], &[])),
            true,
            false,
            None,
            Some(&target_index),
        )?;

        assert!(plan.selected.is_empty());
        assert_eq!(skipped_gate_names(&plan), vec!["unit_scoped"]);
        assert_eq!(
            plan.skipped[0].reason,
            "no ci-scope selected packages have a lib target for this gate"
        );
        assert_eq!(plan.package_args, vec!["-p", "xtask"]);
        Ok(())
    }

    #[test]
    fn pr_fast_package_scoped_gate_reports_missing_configured_packages()
    -> color_eyre::eyre::Result<()> {
        let gates = vec![package_pr_gate("empty_package_gate", Vec::new())];

        let plan = build_pr_fast_plan_from_scope(
            GateTier::PrFast,
            "origin/master".to_string(),
            gates,
            Some(scope_output("code", &["xtask"], &[], &[])),
            true,
            false,
            None,
        )?;

        assert!(plan.selected.is_empty());
        assert_eq!(skipped_gate_names(&plan), vec!["empty_package_gate"]);
        assert_eq!(plan.skipped[0].reason, "package-scoped gate has no configured packages");
        Ok(())
    }

    #[test]
    fn pr_fast_code_diff_package_args_include_direct_crates() -> color_eyre::eyre::Result<()> {
        let gates = vec![pr_gate(
            "clippy_scoped",
            GatePlanningRole::RustScoped,
            "cargo clippy --locked {package_args}",
        )];

        let plan = build_pr_fast_plan_from_scope(
            GateTier::PrFast,
            "origin/master".to_string(),
            gates,
            Some(scope_output("code", &["perl-parser"], &[], &[])),
            true,
            false,
            None,
        )?;

        assert_eq!(plan.package_args, vec!["-p", "perl-parser"]);
        Ok(())
    }

    #[test]
    fn pr_fast_code_diff_package_args_include_reverse_dependencies() -> color_eyre::eyre::Result<()>
    {
        let gates = vec![pr_gate(
            "clippy_scoped",
            GatePlanningRole::RustScoped,
            "cargo clippy --locked {package_args}",
        )];

        let plan = build_pr_fast_plan_from_scope(
            GateTier::PrFast,
            "origin/master".to_string(),
            gates,
            Some(scope_output("code", &[], &["perl-lsp-rs"], &[])),
            true,
            false,
            None,
        )?;

        assert_eq!(plan.package_args, vec!["-p", "perl-lsp-rs"]);
        Ok(())
    }

    #[test]
    fn pr_fast_code_diff_package_args_include_architecture_wideners() -> color_eyre::eyre::Result<()>
    {
        let gates = vec![pr_gate(
            "clippy_scoped",
            GatePlanningRole::RustScoped,
            "cargo clippy --locked {package_args}",
        )];

        let plan = build_pr_fast_plan_from_scope(
            GateTier::PrFast,
            "origin/master".to_string(),
            gates,
            Some(scope_output("code", &[], &[], &["perl-dap"])),
            true,
            false,
            None,
        )?;

        assert_eq!(plan.package_args, vec!["-p", "perl-dap"]);
        Ok(())
    }

    #[test]
    fn pr_fast_policy_planning_roles_are_complete() -> color_eyre::eyre::Result<()> {
        let root = crate::utils::project_root()?;
        let policy_path = root.join(".ci/gate-policy.yaml");
        let policy = load_policy_for_inspection(&policy_path)?;

        for gate in policy.gates.iter().filter(|gate| gate.tier == "pr_fast") {
            let Some(planning) = &gate.planning else {
                color_eyre::eyre::bail!("pr_fast gate '{}' missing planning.role", gate.name);
            };
            if planning.role == GatePlanningRole::Static {
                color_eyre::eyre::bail!(
                    "pr_fast gate '{}' must not use planning.role=static",
                    gate.name
                );
            }
            if planning.role == GatePlanningRole::RustScoped
                && !gate.command.contains("{package_args}")
            {
                color_eyre::eyre::bail!(
                    "rust_scoped gate '{}' missing {{package_args}} placeholder",
                    gate.name
                );
            }
            if planning.role == GatePlanningRole::RustPackageScoped && planning.packages.is_empty()
            {
                color_eyre::eyre::bail!(
                    "rust_package_scoped gate '{}' missing planning.packages",
                    gate.name
                );
            }
            if planning.role == GatePlanningRole::RustFallback
                && gate.command.contains("{package_args}")
            {
                color_eyre::eyre::bail!(
                    "rust_fallback gate '{}' must not contain {{package_args}}",
                    gate.name
                );
            }
        }
        Ok(())
    }

    #[test]
    fn merge_gate_static_extension_does_not_add_raw_pr_fast_templates()
    -> color_eyre::eyre::Result<()> {
        let mut plan = build_pr_fast_plan_from_scope(
            GateTier::PrFast,
            "origin/master".to_string(),
            vec![pr_gate("fmt", GatePlanningRole::AlwaysOn, "true")],
            Some(scope_output("prose_only", &[], &[], &[])),
            true,
            false,
            None,
        )?;
        let policy = policy_with_gates(vec![
            pr_gate("clippy_scoped", GatePlanningRole::RustScoped, "cargo clippy {package_args}"),
            tier_gate("clippy_full", "merge_gate", "cargo clippy --workspace"),
        ]);

        extend_plan_with_static_tiers(&mut plan, &policy, &["merge_gate"]);

        assert_eq!(selected_gate_names(&plan), vec!["fmt", "clippy_full"]);
        assert!(
            plan.selected.iter().all(|planned| !planned.gate.command.contains("{package_args}"))
        );
        Ok(())
    }

    #[test]
    fn all_static_extension_includes_release_gates() -> color_eyre::eyre::Result<()> {
        let mut plan = build_pr_fast_plan_from_scope(
            GateTier::PrFast,
            "origin/master".to_string(),
            vec![pr_gate("fmt", GatePlanningRole::AlwaysOn, "true")],
            Some(scope_output("prose_only", &[], &[], &[])),
            true,
            false,
            None,
        )?;
        let policy = policy_with_gates(vec![
            pr_gate("clippy_scoped", GatePlanningRole::RustScoped, "cargo clippy {package_args}"),
            tier_gate("clippy_full", "merge_gate", "cargo clippy --workspace"),
            tier_gate("nightly_corpus", "nightly", "cargo xtask corpus"),
            tier_gate("release_build", "release", "cargo build --release"),
        ]);

        extend_plan_with_non_pr_fast_static_gates(&mut plan, &policy);

        assert_eq!(
            selected_gate_names(&plan),
            vec!["fmt", "clippy_full", "nightly_corpus", "release_build"]
        );
        Ok(())
    }

    #[test]
    fn shell_command_timeout_marks_execution_and_writes_log() -> color_eyre::eyre::Result<()> {
        let tmp = tempdir()?;
        let log_path = tmp.path().join("timeout.log");
        // On Windows, cmd /C PowerShell quoting is unreliable for embedded double
        // quotes; use ping -n 4 (sends 4 ICMP echo requests ~1s apart, ~3s total)
        // as a portable delay that works through cmd.exe without quote issues.
        let command = if cfg!(windows) { "ping -n 4 127.0.0.1" } else { "sleep 3" };

        let execution = run_shell_command_with_timeout(command, &log_path, 1)?;

        assert!(execution.timed_out, "execution should time out");
        assert_eq!(execution.exit_code, 124, "timed out commands map to synthetic 124");
        assert!(log_path.exists(), "timeout log file should be created");
        Ok(())
    }

    #[test]
    fn shell_command_natural_exit_preserves_actual_exit_code() -> color_eyre::eyre::Result<()> {
        let tmp = tempdir()?;
        let log_path = tmp.path().join("natural_exit.log");
        // A command that exits quickly with a non-zero code. `exit 42` is spelled the
        // same for the Windows and Unix shells this runner drives.
        let command = "exit 42";

        let execution = run_shell_command_with_timeout(command, &log_path, 30)?;

        assert!(!execution.timed_out, "process that exits naturally must not be marked timed_out");
        assert_eq!(
            execution.exit_code, 42,
            "natural exit code must be preserved (not overwritten with 124)"
        );
        Ok(())
    }

    #[test]
    fn gate_output_reader_truncates_large_logs_to_tail() -> color_eyre::eyre::Result<()> {
        let tmp = tempdir()?;
        let log_path = tmp.path().join("large.log");
        let mut contents = vec![b'a'; MAX_GATE_OUTPUT_BYTES as usize + 1024];
        contents.extend_from_slice(b"\nlast important line\n");
        fs::write(&log_path, contents)?;

        let output = read_gate_output(&log_path);

        assert!(output.starts_with("[gate log truncated"), "large log should be marked truncated");
        assert!(output.contains("last important line"), "tail should preserve useful diagnostics");
        Ok(())
    }

    /// #17151: the routed sweep's log grows with its selected-target count, so
    /// the retained 4 MiB tail can be missing the sweep's *first* failure. The
    /// receipt's parsed evidence comes from the complete log; the tail remains
    /// the right shape for a summary.
    #[test]
    fn the_first_failure_is_read_from_the_complete_log_not_the_truncated_tail()
    -> color_eyre::eyre::Result<()> {
        let tmp = tempdir()?;
        let log_path = tmp.path().join("long.log");
        let mut contents = b"test first::failure ... FAILED\n".to_vec();
        contents.extend(vec![b'x'; MAX_GATE_OUTPUT_BYTES as usize]);
        contents.extend_from_slice(b"\ntail noise\n");
        fs::write(&log_path, &contents)?;

        let tail = read_gate_output(&log_path);
        assert!(tail.starts_with("[gate log truncated"), "the tail must be truncated");
        assert!(
            parse_first_failure(&tail, 101).is_none(),
            "the truncated tail must not be able to name the first failure"
        );

        let complete =
            must_some_with(read_complete_gate_log(&log_path), "the complete log is readable");
        let failure =
            must_some_with(parse_first_failure(&complete, 101), "the complete log names it");
        assert_eq!(failure.test.as_deref(), Some("first::failure"));
        Ok(())
    }

    #[test]
    fn gate_output_summary_keeps_tail_lines() {
        let output = (1..=12).map(|idx| format!("line-{idx}")).collect::<Vec<_>>().join("\n");

        let summary = extract_output_summary(&output, 4);

        assert_eq!(summary, "line-9\nline-10\nline-11\nline-12");
    }

    #[test]
    fn test_metrics_aggregate_all_summaries_and_refuse_incomplete_or_overflow() {
        let metrics = required_test_metrics(
            "test result: ok. 2 passed; 0 failed; 0 ignored\ntest result: ok. 5 passed; 0 failed; 1 ignored\n",
        );
        assert_eq!(metrics.tests_total, Some(8));
        assert_eq!(metrics.tests_passed, Some(7));
        assert!(
            parse_test_metrics(
                "test result: ok. 2 passed; 0 failed; 0 ignored\ntest result: malformed\n"
            )
            .is_none()
        );
        assert!(parse_test_metrics("test result: ok. 4294967295 passed; 0 failed; 0 ignored\ntest result: ok. 1 passed; 0 failed; 0 ignored\n").is_none());
    }

    #[test]
    fn parse_test_metrics_reads_standard_cargo_summary() {
        let output =
            "test result: FAILED. 7 passed; 2 failed; 3 ignored; 0 measured; 0 filtered out";

        let metrics = required_test_metrics(output);

        assert_eq!(metrics.tests_passed, Some(7));
        assert_eq!(metrics.tests_failed, Some(2));
        assert_eq!(metrics.tests_ignored, Some(3));
        assert_eq!(metrics.tests_total, Some(12));
        assert!(parse_test_metrics("no cargo summary here").is_none());
    }

    // =========================================================================
    // parse_test_execution_reached tests (issue #11797)
    //
    // The receipt distinguishes a compile-overrun timeout (cargo never linked
    // and started the test binary) from a real test-body failure. A retry
    // that only warms the compile cache is defensible; a retry that hides
    // an intra-test hang is not (#10023 §"why timeouts only"). Making the
    // distinction visible in the receipt is the mechanism #11797 asks for.
    // =========================================================================

    const CARGO_COMMAND: &str = "cargo test -p perl-lsp-rs-core --locked --lib inline_completion";
    const NON_CARGO_COMMAND: &str = "just doctor";

    #[test]
    fn parse_test_execution_reached_detects_running_marker() {
        // The libtest harness prints "running N tests" once the linked test
        // binary starts executing, regardless of whether any test passes.
        let output = "   Compiling perl-lsp-rs-core v0.17.0\n\
                      running 4 tests\n\
                      test inline_completion::mod::tests::stub_a ... ok\n";
        assert_eq!(parse_test_execution_reached(CARGO_COMMAND, output), Some(true));
    }

    #[test]
    fn parse_test_execution_reached_accepts_repeated_and_tab_whitespace() {
        assert_eq!(parse_test_execution_reached(CARGO_COMMAND, "running  4 tests"), Some(true));
        assert_eq!(parse_test_execution_reached(CARGO_COMMAND, "running\t4\ttests"), Some(true));
    }

    #[test]
    fn parse_test_execution_reached_rejects_nearby_running_tokens() {
        for output in ["running 4 testing", "running4 tests", "running 4 tests extra"] {
            assert_eq!(
                parse_test_execution_reached(CARGO_COMMAND, output),
                Some(false),
                "nearby text must not count as a libtest marker: {output:?}"
            );
        }
    }

    #[test]
    fn parse_test_execution_reached_detects_zero_tests_running_marker() {
        // `running 0 tests` still proves the binary linked and started.
        let output = "running 0 tests\n\
                      test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured";
        assert_eq!(parse_test_execution_reached(CARGO_COMMAND, output), Some(true));
    }

    #[test]
    fn parse_test_execution_reached_detects_summary_line_alone() {
        // Some libtest configurations may buffer the preamble but still emit
        // the summary; either marker alone proves the binary was reached.
        let output = "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured";
        assert_eq!(parse_test_execution_reached(CARGO_COMMAND, output), Some(true));
    }

    #[test]
    fn parse_test_execution_reached_is_false_when_only_compile_output_captured() {
        // The exact #11797 signature: exit 124 with a log of compile
        // progress and warnings, no libtest preamble or summary anywhere.
        let output = "   Compiling perl-parser-core v0.17.0\n\
                      warning: unused import: `foo::Bar`\n\
                      warning: field is never read: `baz`\n\
                      ==== gate inline_completion_core attempt 2/2: watchdog timeout ====";
        assert_eq!(parse_test_execution_reached(CARGO_COMMAND, output), Some(false));
    }

    #[test]
    fn parse_test_execution_reached_is_false_when_output_is_empty() {
        // A watchdog kill during cargo's `Compiling` phase can leave the log
        // essentially empty by the time the receipt is written.
        assert_eq!(parse_test_execution_reached(CARGO_COMMAND, ""), Some(false));
    }

    #[test]
    fn parse_test_execution_reached_ignores_running_substring_inside_test_stdout() {
        // A test that prints "running" or a build script that says "still
        // running" must not trip the marker — the harness preamble is a
        // line prefix followed by an integer, not a substring anywhere.
        let output = "gate command still running elapsed_ms=42000 timeout_seconds=150\n\
                      warning: something running in background\n";
        assert_eq!(parse_test_execution_reached(CARGO_COMMAND, output), Some(false));
    }

    #[test]
    fn parse_test_execution_reached_ignores_non_cargo_test_commands() {
        // The receipt field only makes a claim for cargo test invocations;
        // returning a bare bool for `just doctor` or a shell script would
        // mislabel any incidental "running" output in those logs.
        let output = "running gates\ntest result: ok";
        assert_eq!(parse_test_execution_reached(NON_CARGO_COMMAND, output), None);
    }

    #[test]
    fn log_reaches_test_execution_survives_a_tail_evicting_preamble() {
        // read_gate_output retains only the last 4 MiB of a gate log. A
        // verbose test that printed its preamble and then hung past the
        // retention boundary must still be reported as reached — the string
        // variant would see only the post-preamble noise and answer false,
        // misclassifying an intra-test hang as a compile-only overrun
        // (#11797 review, P2 tail-truncation finding).
        let marker_line = "running 4 tests\n";
        let filler = "x".repeat(256) + "\n";
        let head_lines = (MAX_GATE_OUTPUT_BYTES as usize) / filler.len() + 16;
        let mut body = String::new();
        for _ in 0..head_lines {
            body.push_str(&filler);
        }
        body.push_str(marker_line);
        body.push_str(&filler.repeat(4));
        let tmp = must_with(tempdir(), "test tempdir");
        let log_path = tmp.path().join("gate.log");
        write_gate_log(&log_path, &body, "write gate log");
        assert!(
            body.len() > MAX_GATE_OUTPUT_BYTES as usize,
            "precondition: the fixture must exceed the retained-tail bound"
        );
        assert_eq!(
            log_reaches_test_execution(CARGO_COMMAND, &log_path).ok().flatten(),
            Some(true),
            "a preamble outside the 4 MiB tail still proves the binary ran"
        );
        let compile_only = "   Compiling perl-lsp-rs-core v0.17.0\n".repeat(64);
        write_gate_log(&log_path, compile_only, "rewrite gate log");
        assert_eq!(
            log_reaches_test_execution(CARGO_COMMAND, &log_path).ok().flatten(),
            Some(false),
            "compile-only full logs stay false"
        );
        assert_eq!(
            log_reaches_test_execution(NON_CARGO_COMMAND, &log_path).ok().flatten(),
            None,
            "non-cargo-test commands carry no claim regardless of log shape"
        );
        assert!(
            log_reaches_test_execution(CARGO_COMMAND, &tmp.path().join("missing.log")).is_err(),
            "unreadable logs must remain instrumentation-unknown"
        );
    }

    #[test]
    fn log_reaches_test_execution_scans_env_wrapped_commands() {
        let tmp = must_with(tempdir(), "test tempdir");
        let log_path = tmp.path().join("lsp_smoke.log");
        write_gate_log(&log_path, "running 3 tests\n", "write gate log");
        assert_eq!(
            log_reaches_test_execution(
                "cargo build -p perllsp --locked && env -u RUSTC_WRAPPER cargo test",
                &log_path
            )
            .ok()
            .flatten(),
            Some(true),
            "the lsp_smoke env-wrapped shape must gain the receipt diagnostic"
        );
    }

    #[test]
    fn parse_test_execution_reached_recognizes_doc_tests_preamble() {
        // The doc-test binary uses the same preamble shape.
        let output = "   Doc-tests inline_completion\n\n\
                      running 12 tests\n";
        assert_eq!(parse_test_execution_reached(CARGO_COMMAND, output), Some(true));
    }

    #[test]
    #[cfg(unix)]
    fn run_single_gate_marks_test_execution_reached_for_cargo_test_passes()
    -> color_eyre::eyre::Result<()> {
        // is_cargo_test_command inspects the last `&&`-separated segment of
        // the command string (`.split("&&").last()`), so we shape the gate as
        // a printf that emits libtest-style output and then terminates the
        // shell before the trailing `cargo test <bogus>` classifier tail is
        // ever reached. The receipt's claim keys off that shape without
        // touching the real Cargo toolchain.
        let full_command =
            "printf 'running 2 tests\\ntest inline_completion::mod::stub_a ... ok\\n\
              test inline_completion::mod::stub_b ... ok\\n\\n\
              test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured\\n' \
              ; exit 0; true && cargo test --lib --locked"
                .to_string();
        let mut gate = pr_gate("inline-fake", GatePlanningRole::AlwaysOn, &full_command);
        gate.tags.push("test".to_string());
        let policy = policy_with_gates(vec![gate.clone()]);
        let tmp = tempdir()?;

        let result =
            run_single_gate(&gate, &policy, tmp.path(), &GateRunnerConfig::default(), None)?;

        // Sanity: is_cargo_test_command must have accepted the shape, or the
        // wiring under test never gets a chance to make its claim.
        assert!(
            is_cargo_test_command(&full_command),
            "test precondition failed: command must be a cargo test invocation for the wiring to fire"
        );
        let metrics = result
            .metrics
            .as_ref()
            .ok_or_else(|| color_eyre::eyre::eyre!("cargo test gate should populate metrics"))?;
        assert_eq!(
            metrics.test_execution_reached,
            Some(true),
            "receipt must record that the libtest binary was reached; got {metrics:?}"
        );
        // Corollary: the same log line the harness reads must be parseable
        // as a cargo summary, so tests_total matches what the log says.
        assert_eq!(
            metrics.tests_total,
            Some(2),
            "the same run must parse the summary line and count tests; got {metrics:?}"
        );
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn run_single_gate_marks_test_execution_not_reached_for_compile_only_output()
    -> color_eyre::eyre::Result<()> {
        // The #11797 signature: cargo-test-class command whose log holds
        // only Compiling/warning lines, no libtest preamble anywhere. The
        // false && cargo test suffix short-circuits so the real toolchain
        // is not invoked, but the command STRING still qualifies for the
        // test_execution_reached claim via is_cargo_test_command's tail
        // segment rule.
        let full_command = "printf '   Compiling perl-lsp-rs-core v0.17.0\\n\
              warning: unused import: `foo::Bar`\\n\
              warning: field is never read: `baz`\\n' \
              ; false && cargo test --lib --locked"
            .to_string();
        let mut gate = pr_gate("inline-compile-only", GatePlanningRole::AlwaysOn, &full_command);
        gate.tags.push("test".to_string());
        let policy = policy_with_gates(vec![gate.clone()]);
        let tmp = tempdir()?;

        let result =
            run_single_gate(&gate, &policy, tmp.path(), &GateRunnerConfig::default(), None)?;

        assert!(
            is_cargo_test_command(&full_command),
            "test precondition failed: command must be a cargo test invocation for the wiring to fire"
        );
        let metrics = result.metrics.as_ref().ok_or_else(|| {
            color_eyre::eyre::eyre!("cargo-test-class gate should always carry a metrics envelope")
        })?;
        assert_eq!(
            metrics.test_execution_reached,
            Some(false),
            "receipt must flag a compile-only log as test-execution-not-reached; got {metrics:?}"
        );
        // Corollary: no cargo test summary was emitted, so tests_total stays absent.
        assert!(
            metrics.tests_total.is_none(),
            "compile-only log must not synthesize a tests_total; got {metrics:?}"
        );
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn run_single_gate_omits_test_execution_reached_for_non_cargo_commands()
    -> color_eyre::eyre::Result<()> {
        // A non-cargo-test command (formatter, linter, shell script) leaves
        // the field absent even when its output happens to contain "running"
        // — the claim only applies where it could be evidenced.
        let command = "printf 'running fmt\\ntest result: ok\\n'";
        let gate = pr_gate("fmt-like", GatePlanningRole::AlwaysOn, command);
        let policy = policy_with_gates(vec![gate.clone()]);
        let tmp = tempdir()?;

        let result =
            run_single_gate(&gate, &policy, tmp.path(), &GateRunnerConfig::default(), None)?;

        assert!(
            !is_cargo_test_command(command),
            "test precondition failed: command must NOT be a cargo test invocation"
        );
        assert!(
            result.metrics.as_ref().is_none_or(|metrics| metrics.test_execution_reached.is_none()),
            "non-cargo-test gate must not carry a test_execution_reached claim; got {:?}",
            result.metrics,
        );
        Ok(())
    }

    #[test]
    fn unresolved_package_args_gate_refuses_to_spawn() -> color_eyre::eyre::Result<()> {
        let gate =
            pr_gate("scoped-tests", GatePlanningRole::RustScoped, "cargo test {package_args}");
        let policy = policy_with_gates(vec![gate.clone()]);
        let tmp = tempdir()?;
        let err = must_err_with(
            run_single_gate(&gate, &policy, tmp.path(), &GateRunnerConfig::default(), None),
            "unresolved package args must fail before command execution",
        );
        let message = format!("{err:#}");

        assert!(message.contains("scoped-tests"), "gate name should be in error: {message}");
        assert!(
            message.contains("must be run via"),
            "repair guidance should be present: {message}"
        );
        assert!(
            !tmp.path().join("scoped-tests.log").exists(),
            "guard should fail before creating a command log"
        );
        Ok(())
    }

    #[test]
    fn quarantined_gate_skips_without_verbose_mode() -> color_eyre::eyre::Result<()> {
        let mut gate = pr_gate("known-flake", GatePlanningRole::AlwaysOn, "exit 1");
        gate.required = false;
        gate.quarantine = true;
        let policy = policy_with_gates(vec![gate.clone()]);
        let tmp = tempdir()?;

        let result =
            run_single_gate(&gate, &policy, tmp.path(), &GateRunnerConfig::default(), None)?;

        assert_eq!(result.status, "skip");
        assert_eq!(result.required, Some(false));
        assert_eq!(result.exit_code, None);
        assert_eq!(result.output_summary.as_deref(), Some("Quarantined - skipped"));
        assert!(result.log_path.is_none(), "skipped quarantine gates should not claim a log");
        Ok(())
    }

    #[test]
    fn run_single_gate_captures_test_metrics_artifacts_and_log() -> color_eyre::eyre::Result<()> {
        let command = if cfg!(windows) {
            "echo prelude && echo test result: ok. 3 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 0.01s"
        } else {
            "printf 'prelude\ntest result: ok. 3 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 0.01s\n'"
        };
        let mut gate = pr_gate("unit-smoke", GatePlanningRole::AlwaysOn, command);
        gate.tags.push("test".to_string());
        gate.artifacts.push("target/receipts/unit-smoke.json".to_string());
        let policy = policy_with_gates(vec![gate.clone()]);
        let tmp = tempdir()?;

        let result =
            run_single_gate(&gate, &policy, tmp.path(), &GateRunnerConfig::default(), None)?;

        assert_eq!(result.status, "pass");
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(result.log_path.as_deref(), Some("logs/unit-smoke.log"));
        assert_eq!(result.artifacts, Some(vec!["target/receipts/unit-smoke.json".to_string()]));
        let metrics = must_some_with(result.metrics, "test-tagged gate should expose test metrics");
        assert_eq!(metrics.tests_passed, Some(3));
        assert_eq!(metrics.tests_failed, Some(0));
        assert_eq!(metrics.tests_ignored, Some(2));
        assert_eq!(metrics.tests_total, Some(5));
        assert!(
            result
                .output_summary
                .as_deref()
                .is_some_and(|summary| summary.contains("test result: ok.")),
            "result summary should include the cargo-style test line"
        );
        assert!(
            tmp.path().join("unit-smoke.log").exists(),
            "shell gate should write the command log"
        );
        Ok(())
    }

    #[test]
    fn run_single_gate_omits_partial_counts_after_later_failure() -> color_eyre::eyre::Result<()> {
        let command = if cfg!(windows) {
            "echo running 3 tests && echo test result: ok. 3 passed; 0 failed; 0 ignored && echo test fixture_failure ... FAILED && echo test result: FAILED. 0 passed; 1 failed; 0 ignored && exit /b 1 && cargo test never-executed"
        } else {
            "printf 'running 3 tests\ntest result: ok. 3 passed; 0 failed; 0 ignored\ntest fixture_failure ... FAILED\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\n'; exit 1; true && cargo test never-executed"
        };
        let mut gate = pr_gate("partial-count-failure", GatePlanningRole::AlwaysOn, command);
        gate.tags.push("test".to_string());
        let policy = policy_with_gates(vec![gate.clone()]);
        let tmp = tempdir()?;
        assert!(is_cargo_test_command(command));
        let result =
            run_single_gate(&gate, &policy, tmp.path(), &GateRunnerConfig::default(), None)?;
        assert_eq!(result.status, "fail");
        assert_eq!(result.exit_code, Some(1));
        let serialized = serde_json::to_value(&result)?;
        for field in ["tests_total", "tests_passed", "tests_failed", "tests_ignored"] {
            assert!(
                serialized.pointer(&format!("/metrics/{field}")).is_none(),
                "partial test counts must not imply complete failed-gate coverage: {serialized}"
            );
        }
        let metrics = must_some_with(result.metrics, "execution evidence remains available");
        assert_eq!(metrics.test_execution_reached, Some(true));
        assert_eq!(
            result.first_failure.as_ref().and_then(|failure| failure.test.as_deref()),
            Some("fixture_failure")
        );
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn run_single_gate_omits_partial_counts_after_summary_timeout() -> color_eyre::eyre::Result<()>
    {
        let command = "printf 'running 3 tests\ntest result: ok. 3 passed; 0 failed; 0 ignored\n'; sleep 3; exit 0; true && cargo test never-executed";
        let mut gate = pr_gate("partial-count-timeout", GatePlanningRole::AlwaysOn, command);
        gate.tags.push("test".to_string());
        gate.timeout_seconds = 1;
        gate.retry_count = 0;
        let policy = policy_with_gates(vec![gate.clone()]);
        let tmp = tempdir()?;
        assert!(is_cargo_test_command(command));
        let result =
            run_single_gate(&gate, &policy, tmp.path(), &GateRunnerConfig::default(), None)?;
        assert_eq!(result.status, "timeout");
        let serialized = serde_json::to_value(&result)?;
        for field in ["tests_total", "tests_passed", "tests_failed", "tests_ignored"] {
            assert!(
                serialized.pointer(&format!("/metrics/{field}")).is_none(),
                "timeout must not retain partial counts: {serialized}"
            );
        }
        let metrics = must_some_with(result.metrics, "execution evidence remains available");
        assert_eq!(metrics.test_execution_reached, Some(true));
        assert!(
            std::fs::read_to_string(tmp.path().join("partial-count-timeout.log"))?
                .contains("test result: ok.")
        );
        Ok(())
    }

    #[test]
    fn receipt_write_and_load_roundtrip_reports_missing_file() -> color_eyre::eyre::Result<()> {
        let tmp = tempdir()?;
        let receipt_path = tmp.path().join("nested").join("receipt.json");
        let receipt = test_receipt_with_metrics(GateMetrics {
            tests_total: Some(1),
            tests_passed: Some(1),
            ..GateMetrics::default()
        });

        write_receipt(&receipt, &receipt_path)?;
        let loaded = load_receipt(&receipt_path)?;

        assert_eq!(loaded.schema_version, receipt.schema_version);
        assert_eq!(loaded.gates.len(), 1);
        assert_eq!(loaded.gates[0].gate_name, "tests");
        let missing = tmp.path().join("missing.json");
        let err = must_err_with(load_receipt(&missing), "missing baseline should be reported");
        assert!(
            format!("{err:#}").contains("Failed to read baseline receipt"),
            "missing-file context should be actionable"
        );
        Ok(())
    }

    #[test]
    fn diff_output_accepts_json_and_human_formats() -> color_eyre::eyre::Result<()> {
        let baseline = test_receipt_with_metrics(GateMetrics {
            tests_total: Some(10),
            ..GateMetrics::default()
        });
        let current = test_receipt_with_metrics(GateMetrics {
            tests_total: Some(15),
            ..GateMetrics::default()
        });
        let diff = compare_receipts(&baseline, &current)?;

        let json_config =
            GateRunnerConfig { output_format: OutputFormat::Json, ..GateRunnerConfig::default() };
        output_diff(&diff, &json_config)?;
        output_diff(&diff, &GateRunnerConfig::default())?;

        assert!(
            diff.metric_changes.iter().any(|change| change.metric_name == "tests_total"),
            "diff should include the changed metric rendered above"
        );
        Ok(())
    }

    /// Retried cargo-test gates retain reach evidence for every attempt, not only
    /// the final attempt whose log survives truncation (#11914).
    #[test]
    #[cfg(unix)]
    fn retried_cargo_test_gate_retains_each_attempt_reach_result() -> color_eyre::eyre::Result<()> {
        let tmp = tempdir()?;
        let marker = tmp.path().join("gate-retry-reach");
        let marker_display = marker.display().to_string();
        let command = format!(
            "if [ -f {marker_display} ]; then printf 'running 2 tests\\n'; exit 0; \
             else touch {marker_display}; sleep 3; fi; exit 0; true && cargo test --lib --locked"
        );
        let mut gate = pr_gate("synthetic_retry_reach_gate", GatePlanningRole::AlwaysOn, &command);
        gate.tags.push("test".to_string());
        gate.timeout_seconds = 1;
        gate.retry_count = 1;
        let policy = policy_with_gates(vec![gate.clone()]);

        let result =
            run_single_gate(&gate, &policy, tmp.path(), &GateRunnerConfig::default(), None)?;

        let metrics = result
            .metrics
            .as_ref()
            .ok_or_else(|| color_eyre::eyre::eyre!("cargo test gate should populate metrics"))?;
        color_eyre::eyre::ensure!(
            metrics.test_execution_reached == Some(true),
            "final-attempt compatibility field was not true: {:?}",
            metrics.test_execution_reached
        );
        let expected_attempts = vec![
            TestExecutionAttemptEvidence { attempt: 1, test_execution_reached: Some(false) },
            TestExecutionAttemptEvidence { attempt: 2, test_execution_reached: Some(true) },
        ];
        color_eyre::eyre::ensure!(
            metrics.test_execution_reached_attempts.as_slice() == expected_attempts.as_slice(),
            "unexpected attempt evidence: {:?}",
            metrics.test_execution_reached_attempts
        );
        Ok(())
    }

    #[test]
    fn unreadable_attempt_log_is_unknown_not_compile_only() -> color_eyre::eyre::Result<()> {
        let tmp = tempdir()?;
        let evidence = attempt_reach_evidence(
            1,
            "cargo test -p xtask --locked",
            &tmp.path().join("missing.log"),
        );
        color_eyre::eyre::ensure!(
            evidence == TestExecutionAttemptEvidence { attempt: 1, test_execution_reached: None },
            "unreadable attempt log was not preserved as unknown: {evidence:?}"
        );
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn retry_trailer_failure_preserves_captured_attempt_evidence() -> color_eyre::eyre::Result<()> {
        let tmp = tempdir()?;
        let gate_name = "synthetic-retry-trailer-failure";
        let log_path = tmp.path().join(format!("{gate_name}.log"));
        let command = format!(
            "rm -f '{}'; sleep 3; exit 0; true && cargo test --lib --locked",
            log_path.display()
        );
        let mut gate = pr_gate(gate_name, GatePlanningRole::AlwaysOn, &command);
        gate.tags.push("test".to_string());
        gate.timeout_seconds = 1;
        gate.retry_count = 1;
        let policy = policy_with_gates(vec![gate.clone()]);

        let result =
            run_single_gate(&gate, &policy, tmp.path(), &GateRunnerConfig::default(), None)?;

        color_eyre::eyre::ensure!(
            result.status == "error",
            "trailer instrumentation failure did not remain an error: {}",
            result.status
        );
        let metrics = result.metrics.ok_or_else(|| {
            color_eyre::eyre::eyre!("executed attempt evidence was erased on trailer failure")
        })?;
        color_eyre::eyre::ensure!(
            metrics.test_execution_reached.is_none(),
            "unknown final attempt unexpectedly produced legacy evidence"
        );
        color_eyre::eyre::ensure!(
            metrics.test_execution_reached_attempts
                == vec![TestExecutionAttemptEvidence { attempt: 1, test_execution_reached: None }],
            "unexpected evidence retained after trailer failure: {:?}",
            metrics.test_execution_reached_attempts
        );
        Ok(())
    }

    #[test]
    fn retry_runner_rejects_oversized_counts_before_execution() -> color_eyre::eyre::Result<()> {
        let tmp = tempdir()?;
        for retry_count in [MAX_GATE_RETRIES + 1, u32::MAX] {
            let Err(error) = run_shell_command_with_retries(
                "command-must-not-run",
                &tmp.path().join("never-created.log"),
                1,
                retry_count,
                MAX_GATE_RETRIES,
                "oversized-retry",
            ) else {
                color_eyre::eyre::bail!(
                    "oversized retry count {retry_count} unexpectedly executed"
                );
            };
            color_eyre::eyre::ensure!(
                error.to_string().contains("exceeds configured limit"),
                "unexpected rejection for {retry_count}: {error:#}"
            );
            color_eyre::eyre::ensure!(
                !tmp.path().join("never-created.log").exists(),
                "oversized retry count spawned the command"
            );
        }
        Ok(())
    }

    #[test]
    fn receipt_rejects_missing_or_duplicate_attempt_ordinals() -> color_eyre::eyre::Result<()> {
        for ordinals in [vec![1, 3], vec![1, 1]] {
            let receipt = test_receipt_with_metrics(GateMetrics {
                test_execution_reached_attempts: ordinals
                    .into_iter()
                    .map(|attempt| TestExecutionAttemptEvidence {
                        attempt,
                        test_execution_reached: Some(false),
                    })
                    .collect(),
                ..GateMetrics::default()
            });
            let Err(error) = validate_attempt_histories(&receipt) else {
                color_eyre::eyre::bail!("non-contiguous attempt evidence unexpectedly validated");
            };
            color_eyre::eyre::ensure!(
                error.to_string().contains("ordinals must be contiguous"),
                "unexpected attempt validation error: {error:#}"
            );
        }
        Ok(())
    }

    #[test]
    fn receipt_round_trip_enforces_legacy_final_attempt_consistency() -> color_eyre::eyre::Result<()>
    {
        let tmp = tempdir()?;
        for (case, final_reached) in [("true", Some(true)), ("false", Some(false)), ("null", None)]
        {
            let receipt = test_receipt_with_metrics(GateMetrics {
                test_execution_reached: final_reached,
                test_execution_reached_attempts: vec![TestExecutionAttemptEvidence {
                    attempt: 1,
                    test_execution_reached: final_reached,
                }],
                ..GateMetrics::default()
            });
            let path = tmp.path().join(format!("matching-{case}.json"));
            write_receipt(&receipt, &path)?;
            let loaded = load_receipt(&path)?;
            validate_attempt_histories(&loaded)?;
        }

        let legacy_only = test_receipt_with_metrics(GateMetrics {
            test_execution_reached: Some(true),
            ..GateMetrics::default()
        });
        validate_attempt_histories(&legacy_only)?;

        let contradictions = [
            (Some(true), Some(false)),
            (Some(false), Some(true)),
            (Some(true), None),
            (Some(false), None),
            (None, Some(true)),
            (None, Some(false)),
        ];
        for (index, (legacy, typed)) in contradictions.into_iter().enumerate() {
            let receipt = test_receipt_with_metrics(GateMetrics {
                test_execution_reached: legacy,
                test_execution_reached_attempts: vec![TestExecutionAttemptEvidence {
                    attempt: 1,
                    test_execution_reached: typed,
                }],
                ..GateMetrics::default()
            });
            let path = tmp.path().join(format!("contradiction-{index}.json"));
            let Err(write_error) = write_receipt(&receipt, &path) else {
                color_eyre::eyre::bail!("contradictory receipt unexpectedly wrote: {index}");
            };
            color_eyre::eyre::ensure!(
                write_error.to_string().contains("contradicts typed final row"),
                "unexpected write rejection: {write_error:#}"
            );

            fs::write(&path, serde_json::to_string_pretty(&receipt)?)?;
            let Err(load_error) = load_receipt(&path) else {
                color_eyre::eyre::bail!("contradictory receipt unexpectedly loaded: {index}");
            };
            color_eyre::eyre::ensure!(
                load_error.to_string().contains("contradicts typed final row"),
                "unexpected load rejection: {load_error:#}"
            );
        }
        Ok(())
    }

    /// #10023 race family: a gate whose attempt hits the watchdog must retry
    /// when policy declares retry_count, and the final log must record the
    /// attempt history. The family gates' budgets are dominated by cold-cache
    /// dependency rebuilds (exit 124 with zero test output), so one retry is a
    /// compile-overrun remedy, not a hang hider.
    #[test]
    fn timeout_gate_with_retry_count_runs_both_attempts_and_trails_the_log()
    -> color_eyre::eyre::Result<()> {
        let gate = GateDefinition {
            name: "synthetic_retry_timeout_gate".to_string(),
            tier: "merge_gate".to_string(),
            description: "Always times out; proves retry_count is honored".to_string(),
            required: true,
            command: if cfg!(windows) {
                "ping -n 4 127.0.0.1".to_string()
            } else {
                "sleep 3".to_string()
            },
            timeout_seconds: 1,
            retry_count: 1,
            budgets: None,
            quarantine: false,
            tags: Vec::new(),
            artifacts: Vec::new(),
            matrix: None,
            planning: Some(GatePlanningConfig {
                role: GatePlanningRole::AlwaysOn,
                packages: Vec::new(),
            }),
            short_circuit: false,
        };
        let policy = policy_with_gates(vec![gate.clone()]);
        let tmp = tempdir()?;
        let config = GateRunnerConfig::default();

        let result = run_single_gate(&gate, &policy, tmp.path(), &config, None)?;

        assert_eq!(result.status, "timeout", "both attempts time out; final status stays timeout");
        assert!(
            result.duration_ms >= 2_000,
            "duration {:?} should cover two 1s attempts",
            result.duration_ms
        );
        let log = std::fs::read_to_string(tmp.path().join("synthetic_retry_timeout_gate.log"))?;
        assert!(
            log.contains("attempt 2/2: watchdog timeout"),
            "final log must trail the attempt history; got: {log}"
        );
        Ok(())
    }

    /// A rescued gate (first attempt times out, second passes) must report
    /// `pass` with the rescue visible in the receipt's output summary.
    /// POSIX-only: the marker-file dance needs a shell.
    #[test]
    #[cfg(unix)]
    fn timeout_gate_rescued_on_retry_reports_pass_with_rescue_trailer()
    -> color_eyre::eyre::Result<()> {
        // The marker is interpolated into a shell command, so its name must
        // stay shell-safe: ThreadId's Debug output (`ThreadId(2)`) carries
        // parentheses that break the `if [ -f ... ]` syntax on Linux.
        static MARKER_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = MARKER_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let marker =
            std::env::temp_dir().join(format!("gate-retry-marker-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let marker_display = marker.display().to_string();
        let command = format!(
            "if [ -f {marker_display} ]; then echo rescued; else touch {marker_display}; sleep 3; fi"
        );
        let gate = GateDefinition {
            name: "synthetic_rescued_gate".to_string(),
            tier: "merge_gate".to_string(),
            description: "Times out once, passes on retry".to_string(),
            required: true,
            command,
            timeout_seconds: 1,
            retry_count: 1,
            budgets: None,
            quarantine: false,
            tags: Vec::new(),
            artifacts: Vec::new(),
            matrix: None,
            planning: Some(GatePlanningConfig {
                role: GatePlanningRole::AlwaysOn,
                packages: Vec::new(),
            }),
            short_circuit: false,
        };
        let policy = policy_with_gates(vec![gate.clone()]);
        let tmp = tempdir()?;
        let config = GateRunnerConfig::default();

        let result = run_single_gate(&gate, &policy, tmp.path(), &config, None)?;
        let _ = std::fs::remove_file(&marker);

        assert_eq!(result.status, "pass", "second attempt exits 0 before its sleep");
        assert!(
            result.duration_ms >= 1_000,
            "duration {:?} should include the timed-out first attempt",
            result.duration_ms
        );
        let summary = result.output_summary.unwrap_or_default();
        assert!(
            summary.contains("passed after earlier watchdog timeout(s)"),
            "receipt summary must surface the rescue; got: {summary}"
        );
        Ok(())
    }

    /// A first-attempt timeout rescued by a NONZERO second exit must report
    /// `fail` with a label that does not claim a pass (#11825 review: the
    /// trailer previously read "passed after earlier watchdog timeout(s)"
    /// regardless of the final attempt's exit code).
    #[test]
    #[cfg(unix)]
    fn timeout_gate_failing_retry_labels_the_failure_not_a_pass() -> color_eyre::eyre::Result<()> {
        static MARKER_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = MARKER_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let marker = std::env::temp_dir()
            .join(format!("gate-retry-fail-marker-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let marker_display = marker.display().to_string();
        let command = format!(
            "if [ -f {marker_display} ]; then exit 3; else touch {marker_display}; sleep 3; fi"
        );
        let gate = GateDefinition {
            name: "synthetic_retry_fail_gate".to_string(),
            tier: "merge_gate".to_string(),
            description: "Times out once, exits nonzero on retry".to_string(),
            required: true,
            command,
            timeout_seconds: 1,
            retry_count: 1,
            budgets: None,
            quarantine: false,
            tags: Vec::new(),
            artifacts: Vec::new(),
            matrix: None,
            planning: Some(GatePlanningConfig {
                role: GatePlanningRole::AlwaysOn,
                packages: Vec::new(),
            }),
            short_circuit: false,
        };
        let policy = policy_with_gates(vec![gate.clone()]);
        let tmp = tempdir()?;
        let config = GateRunnerConfig::default();

        let result = run_single_gate(&gate, &policy, tmp.path(), &config, None)?;
        let _ = std::fs::remove_file(&marker);

        assert_eq!(result.status, "fail", "second attempt exits 3; the gate must stay red");
        assert_eq!(result.exit_code, Some(3));
        let summary = result.output_summary.unwrap_or_default();
        assert!(
            summary.contains("exited 3 after earlier watchdog timeout(s)"),
            "receipt summary must label the failed retry honestly; got: {summary}"
        );
        assert!(
            !summary.contains("passed after earlier"),
            "a failed retry must never be labeled a pass; got: {summary}"
        );
        Ok(())
    }

    #[test]
    fn required_gate_timeout_reports_receipt_fields_and_blocks_overall_status()
    -> color_eyre::eyre::Result<()> {
        let gate = GateDefinition {
            name: "synthetic_timeout_gate".to_string(),
            tier: "merge_gate".to_string(),
            description: "Synthetic timeout gate for regression coverage".to_string(),
            required: true,
            // Same rationale as shell_command_timeout_marks_execution_and_writes_log:
            // ping -n 4 is the Windows-safe delay that survives cmd.exe quoting.
            command: if cfg!(windows) {
                "ping -n 4 127.0.0.1".to_string()
            } else {
                "sleep 3".to_string()
            },
            timeout_seconds: 1,
            retry_count: 0,
            budgets: None,
            quarantine: false,
            tags: Vec::new(),
            artifacts: Vec::new(),
            matrix: None,
            planning: Some(GatePlanningConfig {
                role: GatePlanningRole::AlwaysOn,
                packages: Vec::new(),
            }),
            short_circuit: false,
        };
        let policy = policy_with_gates(vec![gate.clone()]);
        let tmp = tempdir()?;
        let config = GateRunnerConfig::default();

        let result = run_single_gate(&gate, &policy, tmp.path(), &config, None)?;

        assert_eq!(result.gate_name, "synthetic_timeout_gate");
        assert_eq!(result.status, "timeout");
        assert_eq!(gate.timeout_seconds, 1, "timeout_seconds fixture must remain explicit");
        assert!(result.duration_ms >= 1_000, "duration should include timeout window");
        assert_eq!(result.command, gate.command);
        assert_eq!(result.log_path.as_deref(), Some("logs/synthetic_timeout_gate.log"));
        assert!(result.output_summary.is_some(), "timeout should preserve output summary context");

        let blocking = blocking_failure_gate_names(std::slice::from_ref(&result));
        assert_eq!(blocking, vec!["synthetic_timeout_gate"]);
        assert_eq!(determine_overall_status(0, &blocking), "fail");

        let (failures, _) = failure_guidance(&[result]);
        assert_eq!(failures.len(), 1);
        assert!(
            failures[0].summary.contains("timeout"),
            "first_failure summary should explain timeout classification"
        );

        Ok(())
    }

    #[test]
    fn blocking_status_classification_includes_timeout_and_error() {
        assert!(is_blocking_gate_status("fail"));
        assert!(is_blocking_gate_status("timeout"));
        assert!(is_blocking_gate_status("error"));
        assert!(!is_blocking_gate_status("pass"));
        assert!(!is_blocking_gate_status("skip"));
    }

    #[test]
    fn required_timeout_and_error_are_blocking_failures() {
        let results = vec![
            gate_result("req-timeout", "timeout", true),
            gate_result("req-error", "error", true),
            gate_result("req-fail", "fail", true),
            gate_result("opt-timeout", "timeout", false),
            gate_result("opt-error", "error", false),
            gate_result("opt-fail", "fail", false),
        ];

        let blocking = blocking_failure_gate_names(&results);
        assert_eq!(blocking, vec!["req-timeout", "req-error", "req-fail"]);
    }

    #[test]
    fn overall_status_is_fail_when_required_timeout_exists_even_without_fail_count() {
        let blocking_failures = vec!["req-timeout".to_string()];
        assert_eq!(determine_overall_status(0, &blocking_failures), "fail");
    }

    #[test]
    fn failure_guidance_includes_repro_and_next_actions_for_blocking_gates() {
        let results = vec![
            gate_result("clippy", "fail", true),
            gate_result("doc", "pass", true),
            gate_result("lint", "fail", false),
        ];
        let (failures, next_actions) = failure_guidance(&results);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].lane, "clippy");
        assert_eq!(failures[0].repro, "true # gate=clippy");
        // next_actions reuses `repro` verbatim rather than reconstructing
        // `cargo xtask gates --gate <lane>` — that reconstruction silently
        // breaks for rust_scoped gates (missing --base) and, before this
        // fix, for commit-tier gates (missing --staged).
        assert_eq!(
            next_actions,
            vec!["Reproduce and fix gate 'clippy' locally, then rerun: true # gate=clippy"]
        );
    }

    fn commit_tier_gate_result(
        name: &str,
        status: &str,
        report: &CheckReport,
    ) -> color_eyre::eyre::Result<GateResult> {
        Ok(GateResult {
            gate_name: name.to_string(),
            tier: "commit".to_string(),
            status: status.to_string(),
            required: Some(true),
            duration_ms: 1,
            command: format!("cargo xtask commit-check {name}"),
            exit_code: None,
            output_summary: Some(report.render()?),
            log_path: None,
            metrics: None,
            artifacts: None,
            first_failure: None,
            selected_target_accounting: None,
            command_started: status != "skip",
        })
    }

    #[test]
    fn failure_guidance_enriches_commit_tier_blocked_gate_with_report_fields()
    -> color_eyre::eyre::Result<()> {
        let report = CheckReport {
            check: "conflict_markers_staged".to_string(),
            posture: Posture::Blocked,
            result: "1 staged line looks like a conflict marker".to_string(),
            why: "a committed conflict marker breaks compilation".to_string(),
            affected: vec!["foo.rs:2".to_string()],
            fix: Some("resolve the conflict, then re-stage".to_string()),
            rerun: "cargo xtask gates --tier commit --staged --gate conflict_markers_staged"
                .to_string(),
            what_remains: "none".to_string(),
        };
        let results = vec![commit_tier_gate_result("conflict_markers_staged", "fail", &report)?];

        let (failures, _next_actions) = failure_guidance(&results);

        assert_eq!(failures.len(), 1);
        let failure = &failures[0];
        assert_eq!(failure.lane, "conflict_markers_staged");
        assert_eq!(failure.posture, "BLOCKED");
        assert_eq!(failure.affected, vec!["foo.rs:2".to_string()]);
        assert_eq!(failure.fix.as_deref(), Some("resolve the conflict, then re-stage"));
        // repro must be the real, CLI-invocable command (CheckReport.rerun),
        // not the internal `cargo xtask commit-check ...` dispatch string.
        assert_eq!(
            failure.repro,
            "cargo xtask gates --tier commit --staged --gate conflict_markers_staged"
        );
        assert!(failure.summary.contains("1 staged line looks like a conflict marker"));
        assert!(failure.summary.contains("a committed conflict marker breaks compilation"));
        Ok(())
    }

    #[test]
    fn failure_guidance_defaults_posture_to_blocked_for_non_commit_gates()
    -> color_eyre::eyre::Result<()> {
        // A generic pr_fast/merge_gate failure has no CheckReport marker in
        // output_summary — posture must still default sanely rather than
        // leaving the new field ambiguous.
        let results = vec![gate_result("clippy", "fail", true)];

        let (failures, _next_actions) = failure_guidance(&results);

        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].posture, "BLOCKED");
        assert!(failures[0].affected.is_empty());
        assert!(failures[0].fix.is_none());
        Ok(())
    }

    #[test]
    fn commit_advisories_recovers_non_blocking_reports_from_commit_tier_gates()
    -> color_eyre::eyre::Result<()> {
        let advisory_report = CheckReport {
            check: "staged_tree_identity".to_string(),
            posture: Posture::Advisory,
            result: "staged tree abc123 — 2 file(s) staged".to_string(),
            why: "wiring proof".to_string(),
            affected: vec!["a.rs".to_string(), "b.rs".to_string()],
            fix: None,
            rerun: "cargo xtask gates --tier commit --staged --gate staged_tree_identity"
                .to_string(),
            what_remains: "the real checks are #3786-B".to_string(),
        };
        let blocked_report = CheckReport {
            check: "conflict_markers_staged".to_string(),
            posture: Posture::Blocked,
            result: "1 conflict marker".to_string(),
            why: "test".to_string(),
            affected: vec!["c.rs:1".to_string()],
            fix: Some("fix it".to_string()),
            rerun: "cargo xtask gates --tier commit --staged --gate conflict_markers_staged"
                .to_string(),
            what_remains: "none".to_string(),
        };
        let results = vec![
            commit_tier_gate_result("staged_tree_identity", "pass", &advisory_report)?,
            commit_tier_gate_result("conflict_markers_staged", "fail", &blocked_report)?,
            gate_result("fmt", "pass", true), // non-commit gate, no marker at all
        ];

        let advisories = commit_advisories(&results);

        assert_eq!(
            advisories.len(),
            1,
            "the BLOCKED report must not double-appear as an advisory — it's already in \
             failures: {advisories:?}"
        );
        assert_eq!(advisories[0].lane, "staged_tree_identity");
        assert_eq!(advisories[0].posture, "ADVISORY");
        assert_eq!(advisories[0].why, "wiring proof");
        assert_eq!(advisories[0].affected, vec!["a.rs".to_string(), "b.rs".to_string()]);
        assert_eq!(advisories[0].what_remains, "the real checks are #3786-B");
        Ok(())
    }

    #[test]
    fn commit_advisories_ignores_gates_outside_the_commit_tier() -> color_eyre::eyre::Result<()> {
        let report = CheckReport {
            check: "not_actually_commit_tier".to_string(),
            posture: Posture::Advisory,
            result: "should never surface".to_string(),
            why: "test".to_string(),
            affected: Vec::new(),
            fix: None,
            rerun: "n/a".to_string(),
            what_remains: "n/a".to_string(),
        };
        // Same marker-bearing output_summary, but tagged with a non-commit
        // tier — commit_advisories must be tier-scoped, not just marker-scoped.
        let mut result = commit_tier_gate_result("not_actually_commit_tier", "pass", &report)?;
        result.tier = "pr_fast".to_string();

        assert!(commit_advisories(&[result]).is_empty());
        Ok(())
    }

    #[test]
    fn run_internal_commit_check_maps_blocked_posture_to_fail_status()
    -> color_eyre::eyre::Result<()> {
        let gate = tier_gate(
            "conflict_markers_staged",
            "commit",
            "cargo xtask commit-check conflict_markers_staged",
        );
        let tmp = tempdir()?;
        let log_path = tmp.path().join("conflict_markers_staged.log");
        let report = CheckReport {
            check: "conflict_markers_staged".to_string(),
            posture: Posture::Blocked,
            result: "1 conflict marker".to_string(),
            why: "test".to_string(),
            affected: vec!["foo.rs:2".to_string()],
            fix: Some("fix it".to_string()),
            rerun: "cargo xtask gates --tier commit --staged --gate conflict_markers_staged"
                .to_string(),
            what_remains: "none".to_string(),
        };

        let result = run_internal_commit_check(
            &gate,
            &log_path,
            "cargo xtask commit-check conflict_markers_staged",
            std::time::Instant::now(),
            || Ok(CommitCheckOutcome::Flagged(report)),
        )?;

        assert_eq!(result.status, "fail", "Posture::Blocked must map to a failing gate status");
        assert!(log_path.exists(), "the rendered report should be written to the log");
        let logged = fs::read_to_string(&log_path)?;
        assert!(logged.contains("BLOCKED"));
        Ok(())
    }

    #[test]
    fn run_internal_commit_check_maps_advisory_posture_to_pass_status()
    -> color_eyre::eyre::Result<()> {
        let gate = tier_gate(
            "staged_tree_identity",
            "commit",
            "cargo xtask commit-check staged_tree_identity",
        );
        let tmp = tempdir()?;
        let log_path = tmp.path().join("staged_tree_identity.log");
        let report = CheckReport {
            check: "staged_tree_identity".to_string(),
            posture: Posture::Advisory,
            result: "staged tree abc123 — 1 file staged".to_string(),
            why: "wiring proof".to_string(),
            affected: vec!["a.rs".to_string()],
            fix: None,
            rerun: "cargo xtask gates --tier commit --staged --gate staged_tree_identity"
                .to_string(),
            what_remains: "the real checks are #3786-B".to_string(),
        };

        let result = run_internal_commit_check(
            &gate,
            &log_path,
            "cargo xtask commit-check staged_tree_identity",
            std::time::Instant::now(),
            || Ok(CommitCheckOutcome::Flagged(report)),
        )?;

        assert_eq!(
            result.status, "pass",
            "V1 is advisory-first — only Posture::Blocked may fail a commit-tier gate"
        );
        Ok(())
    }

    #[test]
    fn run_internal_commit_check_maps_clean_pass_to_pass_status() -> color_eyre::eyre::Result<()> {
        let gate = tier_gate(
            "staged_tree_identity",
            "commit",
            "cargo xtask commit-check staged_tree_identity",
        );
        let tmp = tempdir()?;
        let log_path = tmp.path().join("clean_pass.log");

        let result = run_internal_commit_check(
            &gate,
            &log_path,
            "cargo xtask commit-check staged_tree_identity",
            std::time::Instant::now(),
            || Ok(CommitCheckOutcome::Pass("nothing staged".to_string())),
        )?;

        assert_eq!(result.status, "pass");
        assert_eq!(result.output_summary.as_deref(), Some("nothing staged"));
        Ok(())
    }

    #[test]
    fn agent_receipt_builder_preserves_scope_status_and_plan_contract()
    -> color_eyre::eyre::Result<()> {
        let mut scope = scope_output("code", &["xtask"], &["perl-lsp-rs"], &["perl-dap"]);
        scope.selected_lanes.push(LaneEntry {
            lane: "fmt".to_string(),
            scope: vec!["xtask".to_string()],
            reason: "direct_crate_change".to_string(),
        });
        scope.selected_lanes.push(LaneEntry {
            lane: "unit_scoped".to_string(),
            scope: vec!["xtask".to_string()],
            reason: "reverse_dependency".to_string(),
        });
        scope.selected_heavy_lanes.push(HeavyLaneEntry {
            lane: "mutation_diff".to_string(),
            reason: "parser risk tag".to_string(),
        });
        scope.explanations.insert("fmt".to_string(), "formatting policy selected".to_string());

        let gates = vec![
            pr_gate("fmt", GatePlanningRole::AlwaysOn, "cargo xtask fmt --check"),
            pr_gate("unit_scoped", GatePlanningRole::RustScoped, "cargo test {package_args}"),
            pr_gate("clippy_core", GatePlanningRole::RustFallback, "cargo clippy -p perl-parser"),
        ];
        let plan = build_pr_fast_plan_from_scope(
            GateTier::PrFast,
            "origin/master".to_string(),
            gates,
            Some(scope),
            true,
            false,
            None,
        )?;
        let root = crate::utils::project_root()?;
        let receipt = build_agent_receipt(
            &root,
            &[gate_result("fmt", "pass", true), gate_result("mutation_diff", "fail", false)],
            &plan,
        );

        assert!(!receipt.sha.is_empty());
        assert_eq!(receipt.tier, "pr_fast");
        assert_eq!(receipt.scope.diff_class.as_deref(), Some("code"));
        assert_eq!(receipt.scope.direct_crates, vec!["xtask"]);
        assert_eq!(receipt.scope.reverse_deps, vec!["perl-lsp-rs"]);
        assert_eq!(receipt.scope.architecture_wideners, vec!["perl-dap"]);

        assert_eq!(receipt.selected_lanes.len(), 3);
        assert_eq!(receipt.selected_lanes[0].name, "fmt");
        assert_eq!(receipt.selected_lanes[0].status, "pass");
        assert!(receipt.selected_lanes[0].reason.contains("direct_crate_change"));
        assert!(receipt.selected_lanes[0].reason.contains("formatting policy selected"));
        assert_eq!(receipt.selected_lanes[1].name, "unit_scoped");
        assert_eq!(receipt.selected_lanes[1].status, "not_run");
        assert_eq!(receipt.selected_lanes[2].name, "mutation_diff");
        assert_eq!(receipt.selected_lanes[2].status, "fail");

        assert!(receipt.failures.is_empty(), "optional failing heavy lane is not blocking");
        assert_eq!(
            receipt.suggested_next_actions,
            vec!["No blocking failures detected. Proceed with review or merge flow."]
        );

        let agent_plan =
            receipt.plan.ok_or_else(|| color_eyre::eyre::eyre!("agent receipt missing plan"))?;
        assert_eq!(agent_plan.base, "origin/master");
        assert_eq!(agent_plan.diff_class.as_deref(), Some("code"));
        assert!(agent_plan.scope_ok);
        assert!(!agent_plan.fallback_used);
        assert_eq!(
            agent_plan.package_args,
            vec!["-p", "perl-dap", "-p", "perl-lsp-rs", "-p", "xtask"]
        );
        assert_eq!(agent_plan.selected.len(), 2);
        assert_eq!(agent_plan.selected[0].name, "fmt");
        assert_eq!(agent_plan.selected[1].name, "unit_scoped");
        assert_eq!(agent_plan.skipped.len(), 1);
        assert_eq!(agent_plan.skipped[0].name, "clippy_core");
        assert_eq!(agent_plan.skipped[0].reason, "rust scoped plan selected");
        Ok(())
    }

    #[test]
    fn static_gate_plan_threads_staged_tree_oid_into_agent_receipt() -> color_eyre::eyre::Result<()>
    {
        // The identity every commit-tier receipt is supposed to be keyed
        // on: git write-tree's OID, carried from `plan_gates` /
        // `static_gate_plan` all the way to `AgentReceipt.staged_tree_oid`
        // without being lost or overwritten along the way.
        let gate = tier_gate(
            "staged_tree_identity",
            "commit",
            "cargo xtask commit-check staged_tree_identity",
        );
        let plan = static_gate_plan(
            GateTier::Commit,
            "HEAD".to_string(),
            vec![gate],
            Some("deadbeefcafef00d".to_string()),
        );
        let root = crate::utils::project_root()?;

        let receipt = build_agent_receipt(&root, &[], &plan);

        assert_eq!(receipt.tier, "commit");
        assert_eq!(receipt.staged_tree_oid.as_deref(), Some("deadbeefcafef00d"));
        Ok(())
    }

    #[test]
    fn static_gate_plan_leaves_staged_tree_oid_none_when_not_staged() -> color_eyre::eyre::Result<()>
    {
        let plan = static_gate_plan(GateTier::PrFast, "HEAD".to_string(), Vec::new(), None);
        let root = crate::utils::project_root()?;

        let receipt = build_agent_receipt(&root, &[], &plan);

        assert!(receipt.staged_tree_oid.is_none());
        Ok(())
    }

    #[test]
    fn is_latest_commit_compares_configured_upstream() -> color_eyre::eyre::Result<()> {
        isolated_fixture_test(
            concat!(module_path!(), "::is_latest_commit_compares_configured_upstream"),
            || {
                let temp = tempdir()?;
                let upstream = temp.path().join("upstream.git");
                let repo = temp.path().join("repo");
                let upstream_arg = upstream.to_string_lossy().to_string();
                run_git(temp.path(), &["init", "--bare", upstream_arg.as_str()])?;
                fs::create_dir_all(&repo)?;
                run_git(&repo, &["init"])?;
                run_git(&repo, &["config", "user.email", "agent@example.invalid"])?;
                run_git(&repo, &["config", "user.name", "Agent Test"])?;
                fs::write(repo.join("tracked.txt"), "base\n")?;
                run_git(&repo, &["add", "tracked.txt"])?;
                run_git(&repo, &["commit", "-m", "base"])?;
                run_git(&repo, &["branch", "-M", "main"])?;
                run_git(&repo, &["remote", "add", "origin", upstream_arg.as_str()])?;
                run_git(&repo, &["push", "-u", "origin", "main"])?;

                assert!(is_latest_commit(&repo), "freshly pushed branch should match upstream");

                fs::write(repo.join("tracked.txt"), "base\nlocal\n")?;
                run_git(&repo, &["add", "tracked.txt"])?;
                run_git(&repo, &["commit", "-m", "local"])?;

                assert!(!is_latest_commit(&repo), "unpushed local commit should be stale");
                Ok(())
            },
        )
    }

    #[test]
    fn agent_receipt_phase1_fields_roundtrip_with_correct_values() {
        // Verify that the phase-1 agent receipt shape deserializes correctly
        // and that values survive the serde round-trip unchanged.
        // Uses Option<AgentReceipt> to confirm old receipts without the field
        // still deserialize successfully (backward compat).
        let receipt: Receipt = deserialize_json(
            r#"{
            "schema_version": "gates.v1",
            "metadata": {
                "timestamp": "2026-04-23T00:00:00Z",
                "git_sha": "abc123",
                "git_sha_short": "abc123",
                "git_branch": "work",
                "git_dirty": false,
                "toolchain": {"rustc_version": "1.0.0"},
                "platform": {"os": "linux", "arch": "x86_64"},
                "environment": {"type": "local"}
            },
            "gates": [],
            "summary": {
                "total_gates": 0,
                "passed": 0,
                "failed": 0,
                "skipped": 0,
                "total_duration_ms": 10,
                "overall_status": "pass"
            },
            "agent_receipt": {
                "sha": "deadbeef1234567890abcdef1234567890abcdef",
                "is_latest": false,
                "tier": "pr_fast",
                "scope": {
                    "direct_crates": ["xtask", "perl-parser"],
                    "reverse_deps": ["perl-lsp-rs"],
                    "risk_tags": ["ci_policy", "parser_recovery"]
                },
                "selected_lanes": [
                    {"name":"clippy_scoped","reason":"direct_crate_change","status":"passed"},
                    {"name":"test_scoped","reason":"direct_crate_change","status":"not_run"}
                ],
                "failures": [{"lane":"clippy","summary":"clippy found 3 warnings","repro":"cargo clippy -p xtask"}],
                "suggested_next_actions": ["fix clippy warnings", "rerun gate"]
            }
        }"#,
            "phase-1 agent receipt shape should deserialize",
        );

        // agent_receipt must be present (Some, not None)
        let ar = must_some_with(
            receipt.agent_receipt,
            "agent_receipt should be Some when present in JSON",
        );

        // Verify field values, not just key presence — these would fail if
        // a field were silently dropped or misnamed in the struct definition.
        assert_eq!(ar.sha, "deadbeef1234567890abcdef1234567890abcdef");
        assert!(!ar.is_latest, "is_latest should be false");
        assert_eq!(ar.tier, "pr_fast");
        assert_eq!(ar.scope.direct_crates, vec!["xtask", "perl-parser"]);
        assert_eq!(ar.scope.reverse_deps, vec!["perl-lsp-rs"]);
        assert_eq!(ar.scope.risk_tags, vec!["ci_policy", "parser_recovery"]);
        assert_eq!(ar.selected_lanes.len(), 2);
        assert_eq!(ar.selected_lanes[0].name, "clippy_scoped");
        assert_eq!(ar.selected_lanes[0].status, "passed");
        assert_eq!(ar.selected_lanes[1].status, "not_run");
        assert_eq!(ar.failures.len(), 1);
        assert_eq!(ar.failures[0].lane, "clippy");
        assert_eq!(ar.failures[0].repro, "cargo clippy -p xtask");
        assert_eq!(ar.suggested_next_actions.len(), 2);

        // Confirm backward compatibility: a receipt WITHOUT agent_receipt deserializes to None.
        let old_receipt: Receipt = deserialize_json(
            r#"{
            "schema_version": "gates.v1",
            "metadata": {
                "timestamp": "2026-04-23T00:00:00Z",
                "git_sha": "abc123",
                "git_sha_short": "abc123",
                "git_branch": "work",
                "git_dirty": false,
                "toolchain": {"rustc_version": "1.0.0"},
                "platform": {"os": "linux", "arch": "x86_64"},
                "environment": {"type": "local"}
            },
            "gates": [],
            "summary": {
                "total_gates": 0,
                "passed": 0,
                "failed": 0,
                "skipped": 0,
                "total_duration_ms": 10,
                "overall_status": "pass"
            }
        }"#,
            "receipt without agent_receipt should deserialize for backward compat",
        );
        assert!(
            old_receipt.agent_receipt.is_none(),
            "receipt without agent_receipt field must deserialize to None"
        );
    }

    #[test]
    fn failure_guidance_with_no_gates_produces_proceed_action() {
        // Edge case: no gates ran at all (empty results slice).
        let (failures, next_actions) = failure_guidance(&[]);
        assert!(failures.is_empty(), "no failures expected when no gates ran");
        assert_eq!(next_actions.len(), 1);
        assert!(
            next_actions[0].contains("No blocking failures"),
            "expected proceed action, got: {:?}",
            next_actions[0]
        );
    }

    #[test]
    fn failure_guidance_all_required_and_failing_each_gets_action() {
        // Multiple blocking failures — each should produce its own next_action entry.
        let results = vec![
            gate_result("fmt", "fail", true),
            gate_result("clippy", "error", true),
            gate_result("tests", "timeout", true),
        ];
        let (failures, next_actions) = failure_guidance(&results);
        assert_eq!(failures.len(), 3, "all three blocking gates should appear in failures");
        assert_eq!(next_actions.len(), 3, "each failure gets one next_action");
        // Repro command must include the gate's command string
        assert!(failures[0].repro.contains("fmt"), "repro should reference the gate");
        assert!(failures[2].summary.contains("timeout"), "summary should mention the status");
    }

    fn test_receipt_with_metrics(metrics: GateMetrics) -> Receipt {
        // Deserialize from a minimal JSON skeleton so we don't have to
        // construct every required nested struct (ToolchainInfo, PlatformInfo,
        // EnvironmentInfo, AgentReceipt, …) by hand.  compare_receipts only
        // reads receipt.gates and receipt.metadata.timestamp, so the rest can
        // be placeholder values.
        let mut receipt: Receipt = deserialize_json(
            r#"{
            "schema_version": "1",
            "metadata": {
                "timestamp": "2026-04-23T00:00:00Z",
                "git_sha": "abc123",
                "git_sha_short": "abc123",
                "git_branch": "work",
                "git_dirty": false,
                "toolchain": {"rustc_version": "1.0.0"},
                "platform": {"os": "linux", "arch": "x86_64"},
                "environment": {"type": "local"}
            },
            "gates": [],
            "summary": {
                "total_gates": 1,
                "passed": 1,
                "failed": 0,
                "skipped": 0,
                "total_duration_ms": 10,
                "overall_status": "pass"
            },
            "agent_receipt": {
                "sha": "abc123",
                "is_latest": true,
                "tier": "merge_gate",
                "scope": {"direct_crates": [], "reverse_deps": [], "risk_tags": []},
                "selected_lanes": [],
                "failures": [],
                "suggested_next_actions": []
            }
        }"#,
            "minimal receipt JSON is valid",
        );
        receipt.gates.push(GateResult {
            gate_name: "tests".to_string(),
            tier: "pr_fast".to_string(),
            status: "pass".to_string(),
            required: Some(true),
            duration_ms: 10,
            command: "cargo test".to_string(),
            exit_code: Some(0),
            output_summary: None,
            log_path: None,
            metrics: Some(metrics),
            artifacts: None,
            first_failure: None,
            selected_target_accounting: None,
            command_started: true,
        });
        receipt
    }

    fn metric_change_for<'a>(diff: &'a DiffResult, name: &str) -> Option<&'a MetricChange> {
        diff.metric_changes.iter().find(|change| change.metric_name == name)
    }

    #[test]
    fn compare_receipts_reports_multiple_metric_dimensions() {
        let baseline = test_receipt_with_metrics(GateMetrics {
            tests_total: Some(100),
            tests_passed: Some(95),
            tests_failed: Some(5),
            warnings_count: Some(2),
            coverage_percent: Some(80.0),
            ..GateMetrics::default()
        });
        let current = test_receipt_with_metrics(GateMetrics {
            tests_total: Some(110),
            tests_passed: Some(108),
            tests_failed: Some(2),
            warnings_count: Some(1),
            coverage_percent: Some(82.5),
            ..GateMetrics::default()
        });

        let diff = compare_receipts_ok(&baseline, &current);
        assert!(
            metric_change_for(&diff, "tests_total").is_some(),
            "tests_total change should be recorded"
        );
        assert!(
            metric_change_for(&diff, "tests_passed").is_some(),
            "tests_passed change should be recorded"
        );
        assert!(
            metric_change_for(&diff, "tests_failed").is_some(),
            "tests_failed change should be recorded"
        );
        assert!(
            metric_change_for(&diff, "warnings_count").is_some(),
            "warnings_count change should be recorded"
        );
        assert!(
            metric_change_for(&diff, "coverage_percent").is_some(),
            "coverage_percent change should be recorded"
        );
    }

    #[test]
    fn compare_receipts_handles_zero_baseline_delta_without_nan() {
        let baseline = test_receipt_with_metrics(GateMetrics {
            warnings_count: Some(0),
            ..GateMetrics::default()
        });
        let current = test_receipt_with_metrics(GateMetrics {
            warnings_count: Some(3),
            ..GateMetrics::default()
        });

        let diff = compare_receipts_ok(&baseline, &current);
        let warning_change = required_metric_change(&diff, "warnings_count");
        assert_eq!(warning_change.delta_percent, 100.0);
        assert!(!warning_change.delta_percent.is_nan());
        assert!(!warning_change.delta_percent.is_infinite());
    }

    // ==========================================================================
    // Tests for parse_first_failure and is_cargo_test_command
    // ==========================================================================

    /// Fixture: realistic cargo test output for a failing test (Rust ≥1.73 style).
    /// Based on the evidence from issue #7031 investigation.
    const CARGO_TEST_FAILURE_NEW_STYLE: &str = r#"
running 4 tests
test refactor::refactoring::tests::validation_tests::test_cleanup_preserves_required ... ok
test refactor::refactoring::tests::validation_tests::test_cleanup_respects_retention_count ... FAILED
test refactor::refactoring::tests::validation_tests::test_basic_refactoring ... ok
test refactor::refactoring::tests::validation_tests::test_empty_input ... ok

failures:

---- refactor::refactoring::tests::validation_tests::test_cleanup_respects_retention_count stdout ----
thread 'refactor::refactoring::tests::validation_tests::test_cleanup_respects_retention_count' panicked at crates/perl-parser/src/refactor/refactoring.rs:2859:9:
assertion `left == right` failed
  left: 0
  right: 2
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

failures:
    refactor::refactoring::tests::validation_tests::test_cleanup_respects_retention_count

test result: FAILED. 3 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s
"#;

    /// Fixture: Rust <1.73 style panic output (quoted message before location).
    const CARGO_TEST_FAILURE_OLD_STYLE: &str = r#"
running 2 tests
test module::tests::test_something ... ok
test module::tests::test_other ... FAILED

failures:

---- module::tests::test_other stdout ----
thread 'module::tests::test_other' panicked at 'assertion failed: x == y', src/module.rs:42:5
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

failures:
    module::tests::test_other

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
"#;

    /// Fixture: output with no test failure markers (compile error only).
    const COMPILE_ERROR_OUTPUT: &str = r#"
error[E0308]: mismatched types
 --> src/lib.rs:10:5
  |
10 |     42
   |     ^^ expected `()`, found integer

error: aborting due to previous error
"#;

    #[test]
    fn parse_first_failure_extracts_test_name_site_and_message_new_style() {
        let ff = required_first_failure(
            CARGO_TEST_FAILURE_NEW_STYLE,
            101,
            "should find failure in new-style output",
        );

        assert_eq!(
            ff.test.as_deref(),
            Some(
                "refactor::refactoring::tests::validation_tests::test_cleanup_respects_retention_count"
            ),
            "test name should be the first FAILED test"
        );
        assert_eq!(
            ff.site.as_deref(),
            Some("crates/perl-parser/src/refactor/refactoring.rs:2859"),
            "site should be file:line (no column)"
        );
        // The message is the first non-empty line after `panicked at`
        assert_eq!(
            ff.message.as_deref(),
            Some("assertion `left == right` failed"),
            "message should be the line immediately after panicked at"
        );
        assert_eq!(ff.exit_code, 101);
    }

    #[test]
    fn parse_first_failure_extracts_site_old_style() {
        let ff = required_first_failure(
            CARGO_TEST_FAILURE_OLD_STYLE,
            101,
            "should find failure in old-style output",
        );

        assert_eq!(
            ff.test.as_deref(),
            Some("module::tests::test_other"),
            "test name should come from the FAILED line"
        );
        assert_eq!(
            ff.site.as_deref(),
            Some("src/module.rs:42"),
            "site should be extracted from old-style quoted panic location"
        );
    }

    #[test]
    fn parse_first_failure_returns_none_for_compile_error_only() {
        // No test failure markers — should return None since nothing useful to extract
        let result = parse_first_failure(COMPILE_ERROR_OUTPUT, 101);
        assert!(
            result.is_none(),
            "compile-only errors with no test failure markers should yield None"
        );
    }

    #[test]
    fn parse_first_failure_returns_none_for_empty_output() {
        let result = parse_first_failure("", 101);
        assert!(result.is_none(), "empty output should yield None");
    }

    #[test]
    fn parse_first_failure_exit_code_is_preserved() {
        let ff =
            required_first_failure(CARGO_TEST_FAILURE_NEW_STYLE, 42, "should find failure markers");
        assert_eq!(ff.exit_code, 42, "exit_code should match what was passed in");
    }

    #[test]
    fn parse_first_failure_prefers_failed_line_over_stdout_section() {
        // When both `... FAILED` and `---- ... stdout ----` are present,
        // the test name from `... FAILED` should win (it appears first).
        let ff = required_first_failure(CARGO_TEST_FAILURE_NEW_STYLE, 101, "should find failure");
        // The `... FAILED` line should be chosen
        assert_eq!(
            ff.test.as_deref(),
            Some(
                "refactor::refactoring::tests::validation_tests::test_cleanup_respects_retention_count"
            )
        );
    }

    /// Fixture: the shape that makes an unassociated read wrong — a first
    /// failing test that returns `Err` (no panic of its own) followed by a
    /// second failing test that panics. A scan of the whole log finds
    /// `test_reads_config`'s name and `test_parses_header`'s panic.
    const CARGO_TEST_TWO_FAILURES_FIRST_HAS_NO_PANIC: &str = r#"
running 3 tests
test config::tests::test_reads_config ... FAILED
test parse::tests::test_parses_header ... FAILED
test parse::tests::test_ignores_blank ... ok

failures:

---- config::tests::test_reads_config stdout ----
Error: config file not found at /etc/perl-lsp/config.toml

---- parse::tests::test_parses_header stdout ----
thread 'parse::tests::test_parses_header' panicked at crates/perl-parser/src/parse/header.rs:118:9:
assertion `left == right` failed
  left: "Foo::Bar"
 right: "Foo::Baz"
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

failures:
    config::tests::test_reads_config
    parse::tests::test_parses_header

test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.03s
"#;

    /// Fixture: the same two-failure shape, but the *first* failing test is
    /// the one that panicked. The association is then real and must survive.
    const CARGO_TEST_TWO_FAILURES_FIRST_PANICS: &str = r#"
running 3 tests
test parse::tests::test_parses_header ... FAILED
test config::tests::test_reads_config ... FAILED
test parse::tests::test_ignores_blank ... ok

failures:

---- parse::tests::test_parses_header stdout ----
thread 'parse::tests::test_parses_header' panicked at crates/perl-parser/src/parse/header.rs:118:9:
assertion `left == right` failed
  left: "Foo::Bar"
 right: "Foo::Baz"
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

---- config::tests::test_reads_config stdout ----
Error: config file not found at /etc/perl-lsp/config.toml

failures:
    parse::tests::test_parses_header
    config::tests::test_reads_config

test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.03s
"#;

    #[test]
    fn a_panic_from_another_test_is_not_attached_to_the_recovered_name() {
        let ff = required_first_failure(
            CARGO_TEST_TWO_FAILURES_FIRST_HAS_NO_PANIC,
            101,
            "two failing tests still yield a first failure",
        );

        assert_eq!(
            ff.test.as_deref(),
            Some("config::tests::test_reads_config"),
            "the first FAILED line still names the recovered test"
        );
        // The panic below belongs to `test_parses_header`. Reporting its
        // location beside `test_reads_config` would send a reader to a file
        // the named test never touched — the whole point of this receipt is
        // to say where to look.
        assert_eq!(
            ff.site, None,
            "a panic outside the recovered test's own block is not that test's site"
        );
        assert_eq!(
            ff.message, None,
            "a panic outside the recovered test's own block is not that test's message"
        );
    }

    #[test]
    fn a_panic_inside_the_recovered_test_block_is_still_reported() {
        let ff = required_first_failure(
            CARGO_TEST_TWO_FAILURES_FIRST_PANICS,
            101,
            "two failing tests still yield a first failure",
        );

        assert_eq!(
            ff.test.as_deref(),
            Some("parse::tests::test_parses_header"),
            "the first FAILED line names the recovered test"
        );
        assert_eq!(
            ff.site.as_deref(),
            Some("crates/perl-parser/src/parse/header.rs:118"),
            "a panic in the recovered test's own block is that test's site"
        );
        assert_eq!(
            ff.message.as_deref(),
            Some("assertion `left == right` failed"),
            "and its message, bounded by the block rather than running into the next"
        );
    }

    #[test]
    fn parse_first_failure_roundtrips_through_first_failure_struct() {
        // Verify that FirstFailure serializes and deserializes without loss.
        let ff = FirstFailure {
            test: Some("my::test::path".to_string()),
            site: Some("src/lib.rs:10".to_string()),
            message: Some("assertion failed".to_string()),
            exit_code: 101,
        };
        let json = serialize_json(&ff, "should serialize");
        let roundtripped: FirstFailure = deserialize_json(&json, "should deserialize");
        assert_eq!(ff, roundtripped);
    }

    #[test]
    fn first_failure_skips_serializing_none_fields() {
        // None fields should be omitted from JSON (skip_serializing_if = "Option::is_none")
        let ff = FirstFailure { test: None, site: None, message: None, exit_code: 1 };
        let json = serialize_json(&ff, "should serialize");
        assert!(!json.contains("\"test\""), "None test field should be omitted from JSON");
        assert!(!json.contains("\"site\""), "None site field should be omitted from JSON");
        assert!(!json.contains("\"message\""), "None message field should be omitted from JSON");
        assert!(json.contains("\"exit_code\""), "exit_code is always present");
    }

    #[test]
    fn is_cargo_test_command_matches_standard_forms() {
        assert!(is_cargo_test_command("cargo test"), "bare cargo test");
        assert!(is_cargo_test_command("cargo test -p perl-parser --lib"), "with flags");
        assert!(is_cargo_test_command("cargo test --workspace"), "workspace flag");
        assert!(is_cargo_test_command("/usr/local/bin/cargo test"), "absolute path cargo");
        assert!(
            is_cargo_test_command(
                "cargo build -p perllsp --locked && cargo test --locked --tests -p perl-lsp-rs"
            ),
            "prebuild chain keeps test recognition"
        );
    }

    #[test]
    fn is_cargo_test_command_recognizes_env_wrapped_invocations() {
        // lsp_smoke's merge-gate command ends its chain with
        // `env -u RUSTC_WRAPPER cargo test ...` (#11797 review): env(1)'s
        // flags and assignments must not hide the wrapped cargo invocation.
        assert!(
            is_cargo_test_command("env -u RUSTC_WRAPPER cargo test --locked -p perl-lsp-rs"),
            "unset flag pair"
        );
        assert!(is_cargo_test_command("env RUST_TEST_THREADS=2 cargo test"), "assignment prefix");
        assert!(
            is_cargo_test_command(
                "env PROPTEST_CASES=2048 PROPTEST_MAX_SHRINK_ITERS=1000 cargo test --lib"
            ),
            "multiple assignments"
        );
        assert!(
            is_cargo_test_command(
                "cargo build -p perllsp --locked && env -u RUSTC_WRAPPER cargo test"
            ),
            "env shape as the chained final segment"
        );
        assert!(
            !is_cargo_test_command("env RUST_TEST_THREADS=2 cargo build"),
            "env wrapping does not make a non-test command a test"
        );
        assert!(!is_cargo_test_command("env"), "bare env with no wrapped command");
    }

    #[test]
    fn is_cargo_test_command_rejects_non_test_commands() {
        assert!(!is_cargo_test_command("cargo clippy"), "clippy is not test");
        assert!(!is_cargo_test_command("cargo build"), "build is not test");
        assert!(!is_cargo_test_command("cargo check"), "check is not test");
        assert!(!is_cargo_test_command("cargo xtask fmt --check"), "xtask fmt is not test");
        assert!(!is_cargo_test_command("true"), "bare true is not test");
        assert!(!is_cargo_test_command(""), "empty string is not test");
        assert!(
            !is_cargo_test_command("cargo build -p perllsp --locked"),
            "prebuild alone is still not a test command"
        );
    }

    #[test]
    fn gate_result_first_failure_field_roundtrips_in_json() {
        // Verify that GateResult with first_failure serializes / deserializes correctly,
        // and that old receipts (without first_failure) still deserialize (backward compat).
        let result = GateResult {
            gate_name: "unit_core".to_string(),
            tier: "pr_fast".to_string(),
            status: "fail".to_string(),
            required: Some(true),
            duration_ms: 1000,
            command: "cargo test -p perl-parser --lib".to_string(),
            exit_code: Some(101),
            output_summary: None,
            log_path: None,
            metrics: None,
            artifacts: None,
            first_failure: Some(FirstFailure {
                test: Some("parser::tests::test_foo".to_string()),
                site: Some("src/lib.rs:99".to_string()),
                message: Some("assertion failed".to_string()),
                exit_code: 101,
            }),
            selected_target_accounting: None,
            command_started: true,
        };
        let json = serialize_json(&result, "should serialize");
        let roundtripped: GateResult = deserialize_json(&json, "should deserialize");
        let ff = must_some_with(
            roundtripped.first_failure,
            "first_failure should be Some after roundtrip",
        );
        assert_eq!(ff.test.as_deref(), Some("parser::tests::test_foo"));
        assert_eq!(ff.site.as_deref(), Some("src/lib.rs:99"));
        assert_eq!(ff.exit_code, 101);
    }

    #[test]
    fn gate_result_without_first_failure_deserializes_for_backward_compat() {
        // Old receipts (before this feature) won't have `first_failure` in JSON.
        // Deserialization must succeed and produce None.
        let json = r#"{
            "gate_name": "unit_core",
            "tier": "pr_fast",
            "status": "fail",
            "duration_ms": 500,
            "command": "cargo test -p perl-parser"
        }"#;
        let result: GateResult = deserialize_json(json, "backward compat deserialize");
        assert!(result.first_failure.is_none(), "first_failure must be None when absent from JSON");
    }

    #[test]
    fn version_sync_gate_command_matches_gate_policy() -> color_eyre::eyre::Result<()> {
        // `run_single_gate` routes version sync in-process by exact string
        // match. If `.ci/gate-policy.yaml` is reworded, the branch stops
        // matching, the gate silently falls back to `bash
        // scripts/check-version-sync.sh`, and the nested Cargo builds return
        // with nothing red to show for it. Bind the two here.
        let root = crate::utils::project_root()?;
        let policy = load_policy_for_inspection(&root.join(".ci/gate-policy.yaml"))?;

        let routed: Vec<&str> = policy
            .gates
            .iter()
            .filter(|gate| gate.command == VERSION_SYNC_GATE_COMMAND)
            .map(|gate| gate.name.as_str())
            .collect();

        if routed.is_empty() {
            let declared: Vec<&str> = policy
                .gates
                .iter()
                .filter(|gate| gate.command.contains("check-version-sync"))
                .map(|gate| gate.command.as_str())
                .collect();
            color_eyre::eyre::bail!(
                "no gate declares command `{VERSION_SYNC_GATE_COMMAND}`, so the in-process \
                 dispatch in run_single_gate is dead and version sync would run through a \
                 nested Cargo build; check-version-sync commands actually declared: {declared:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn run_single_gate_dispatches_version_sync_in_process() -> color_eyre::eyre::Result<()> {
        // Reaches the production dispatch branch itself, rather than the helper
        // it delegates to. If the branch were dropped, this gate would be
        // spawned as `bash scripts/check-version-sync.sh` and restart the
        // nested Cargo builds this change removes -- observable here as a
        // subprocess exit code and a captured-output summary.
        let gate = tier_gate("version_sync", "release", VERSION_SYNC_GATE_COMMAND);
        let policy = policy_with_gates(vec![gate.clone()]);
        let tmp = tempdir()?;

        let result =
            run_single_gate(&gate, &policy, tmp.path(), &GateRunnerConfig::default(), None)?;

        let summary = result.output_summary.clone().unwrap_or_default();
        assert!(
            summary == "Executed internally via xtask task dispatch"
                || summary.starts_with("Internal xtask execution failed:"),
            "version sync must run through the internal dispatch, got: {summary}"
        );
        // The verdict itself belongs to the gate, not to this test; what this
        // test owns is that no subprocess was spawned to produce it.
        assert_eq!(result.exit_code, None, "an in-process gate reports no subprocess exit code");
        Ok(())
    }

    #[test]
    fn run_internal_xtask_gate_maps_error_to_fail_status() -> color_eyre::eyre::Result<()> {
        // The in-process path replaces a subprocess whose exit code failed the
        // gate. A version sync that stops reporting drift is worse than a slow
        // one, so prove the error propagates to a failing gate status rather
        // than being swallowed into a pass.
        let gate = tier_gate("version_sync", "merge_gate", VERSION_SYNC_GATE_COMMAND);
        let tmp = tempdir()?;
        let log_path = tmp.path().join("version_sync.log");

        let result = run_internal_xtask_gate(
            &gate,
            &log_path,
            VERSION_SYNC_GATE_COMMAND,
            std::time::Instant::now(),
            || color_eyre::eyre::bail!("features.toml [meta] version is 0.1.0, workspace is 0.2.0"),
        )?;

        assert_eq!(result.status, "fail", "an Err from the internal task must fail the gate");
        let logged = fs::read_to_string(&log_path)?;
        assert!(
            logged.contains("features.toml [meta] version is 0.1.0"),
            "the underlying drift message must survive into the gate log, got: {logged}"
        );
        Ok(())
    }

    #[test]
    fn run_internal_xtask_gate_maps_ok_to_pass_status() -> color_eyre::eyre::Result<()> {
        // Counterpart to the error case: proves the fail above is discriminating
        // rather than an always-fail path.
        let gate = tier_gate("version_sync", "merge_gate", VERSION_SYNC_GATE_COMMAND);
        let tmp = tempdir()?;
        let log_path = tmp.path().join("version_sync.log");

        let result = run_internal_xtask_gate(
            &gate,
            &log_path,
            VERSION_SYNC_GATE_COMMAND,
            std::time::Instant::now(),
            || Ok(()),
        )?;

        assert_eq!(result.status, "pass");
        assert_eq!(result.command, VERSION_SYNC_GATE_COMMAND);
        Ok(())
    }

    // =========================================================================
    // inline_completion_contract gate-split tests (issue #6845)
    //
    // The former `inline_completion_contract` gate chained four Cargo commands
    // with `&&`, so one failure masked the other three contracts.  It was
    // replaced with four independent gates.  The tests below prove the split
    // is structurally correct against the live gate-policy.yaml.
    // =========================================================================

    /// The four expected gate names and their canonical package scope.
    const INLINE_COMPLETION_GATE_NAMES: &[&str] = &[
        "inline_completion_registration",
        "lsp_registration_contract",
        "lsp_capability_snapshots",
        "inline_completion_core",
    ];

    #[test]
    fn inline_completion_contract_replaced_by_four_independent_gates()
    -> color_eyre::eyre::Result<()> {
        // Load the live policy so any drift in gate-policy.yaml causes a
        // compile-time-equivalent failure here rather than silently passing.
        let root = crate::utils::project_root()?;
        let policy = load_policy_for_inspection(&root.join(".ci/gate-policy.yaml"))?;

        // The old composite gate must not exist.
        let old_gate = policy.gates.iter().find(|g| g.name == "inline_completion_contract");
        assert!(
            old_gate.is_none(),
            "inline_completion_contract must be removed — it chains commands \
             with && which masks individual contract failures (issue #6845)"
        );

        // All four replacement gates must exist.
        for &expected_name in INLINE_COMPLETION_GATE_NAMES {
            let gate = policy.gates.iter().find(|g| g.name == expected_name);
            assert!(
                gate.is_some(),
                "Expected independent gate '{expected_name}' not found in gate-policy.yaml \
                 (issue #6845 requires four separate gate entries)"
            );
        }

        Ok(())
    }

    #[test]
    fn inline_completion_gates_have_no_command_chaining() -> color_eyre::eyre::Result<()> {
        // Each new gate must have exactly one command.  Shell operators (`&&`,
        // `||`, `;`) inside a single command string re-introduce the masking
        // that the split was designed to eliminate: the runner cannot observe
        // individual sub-command results and cannot continue past the first
        // failure within the shell chain.
        let root = crate::utils::project_root()?;
        let policy = load_policy_for_inspection(&root.join(".ci/gate-policy.yaml"))?;

        for &gate_name in INLINE_COMPLETION_GATE_NAMES {
            let gate = policy
                .gates
                .iter()
                .find(|g| g.name == gate_name)
                .ok_or_else(|| color_eyre::eyre::eyre!("gate '{gate_name}' not found"))?;

            assert!(
                !gate.command.contains("&&"),
                "Gate '{gate_name}' command must not contain '&&': {}",
                gate.command,
            );
            assert!(
                !gate.command.contains("||"),
                "Gate '{gate_name}' command must not contain '||': {}",
                gate.command,
            );
            // Semicolons used as statement separators are the same failure
            // mode; a single trailing ';' from YAML folded-block is fine but a
            // second Cargo invocation after ';' defeats the isolation.
            let cmd = gate.command.trim_end_matches(';');
            assert!(
                !cmd.contains(';'),
                "Gate '{gate_name}' command must not contain ';' separators: {}",
                gate.command,
            );
        }

        Ok(())
    }

    #[test]
    fn inline_completion_gates_are_required_within_tier_and_family_scoped()
    -> color_eyre::eyre::Result<()> {
        let root = crate::utils::project_root()?;
        let policy = load_policy_for_inspection(&root.join(".ci/gate-policy.yaml"))?;

        for &gate_name in INLINE_COMPLETION_GATE_NAMES {
            let gate = policy
                .gates
                .iter()
                .find(|gate| gate.name == gate_name)
                .ok_or_else(|| color_eyre::eyre::eyre!("gate '{gate_name}' not found"))?;

            assert!(
                gate.required,
                "Gate '{gate_name}' must remain required within the pr_fast runner; \
                 this field does not claim that GitHub protects the containing PR Smoke job"
            );
            let planning = gate.planning.as_ref().ok_or_else(|| {
                color_eyre::eyre::eyre!("Gate '{gate_name}' must have planning metadata")
            })?;
            assert_eq!(planning.role, GatePlanningRole::RustPackageScoped);
            let packages: Vec<_> = planning.packages.iter().map(String::as_str).collect();
            assert_eq!(
                packages,
                vec!["perl-lsp-rs", "perl-lsp-rs-core"],
                "every split child must preserve the former family's selection on either package"
            );
        }

        Ok(())
    }

    #[test]
    fn inline_completion_gates_cover_the_same_packages_as_former_composite()
    -> color_eyre::eyre::Result<()> {
        // The original `inline_completion_contract` was scoped to
        // [perl-lsp-rs, perl-lsp-rs-core].  The four replacement gates must
        // collectively cover at least these packages so the package-scoped
        // trigger logic selects them on the same set of code changes.
        let root = crate::utils::project_root()?;
        let policy = load_policy_for_inspection(&root.join(".ci/gate-policy.yaml"))?;

        let covered_packages: HashSet<&str> = INLINE_COMPLETION_GATE_NAMES
            .iter()
            .filter_map(|&gate_name| policy.gates.iter().find(|g| g.name == gate_name))
            .flat_map(|gate| {
                gate.planning
                    .as_ref()
                    .map(|p| p.packages.iter().map(|s| s.as_str()).collect::<Vec<_>>())
                    .unwrap_or_default()
            })
            .collect();

        let required_packages = ["perl-lsp-rs", "perl-lsp-rs-core"];
        for &pkg in &required_packages {
            assert!(
                covered_packages.contains(pkg),
                "The inline-completion gate family must cover package '{pkg}' \
                 (it was covered by the former composite gate). \
                 Current coverage: {covered_packages:?}"
            );
        }

        Ok(())
    }

    /// (issue #6845) Union coverage across the family is not the property that
    /// matters — the former composite was selected when a diff touched *either*
    /// package, and ran all four commands. Assert the actual selected set for
    /// each package independently, so a future narrowing of any child's scope
    /// (which union coverage would still accept) fails here.
    #[test]
    fn each_former_composite_package_selects_the_whole_inline_completion_family()
    -> color_eyre::eyre::Result<()> {
        let root = crate::utils::project_root()?;
        let policy = load_policy_for_inspection(&root.join(".ci/gate-policy.yaml"))?;

        let family: Vec<GateDefinition> = INLINE_COMPLETION_GATE_NAMES
            .iter()
            .map(|&gate_name| {
                policy
                    .gates
                    .iter()
                    .find(|gate| gate.name == gate_name)
                    .cloned()
                    .ok_or_else(|| color_eyre::eyre::eyre!("gate '{gate_name}' not found"))
            })
            .collect::<color_eyre::eyre::Result<_>>()?;

        for package in ["perl-lsp-rs", "perl-lsp-rs-core"] {
            let plan = build_pr_fast_plan_from_scope_with_targets(
                GateTier::PrFast,
                "origin/main".to_string(),
                family.clone(),
                Some(scope_output("code", &[package], &[], &[])),
                true,
                false,
                None,
                None,
            )?;

            let selected: HashSet<&str> =
                plan.selected.iter().map(|planned| planned.gate.name.as_str()).collect();

            for &gate_name in INLINE_COMPLETION_GATE_NAMES {
                assert!(
                    selected.contains(gate_name),
                    "a change touching only '{package}' must still select '{gate_name}': \
                     the former composite ran all four contracts on either package, so a \
                     child scoped away from one of them silently narrows coverage. \
                     Selected: {selected:?}"
                );
            }
        }

        Ok(())
    }

    /// (issue #11797) PR Smoke selects a per-run `CARGO_TARGET_DIR`
    /// (`pr-smoke-${run_id}-${run_attempt}`); the shared Rust cache covers
    /// dependencies, not target artifacts across runs, and the separate
    /// "Warm xtask" step prebuilds xtask only. These bounds are policy
    /// protection informed by the reported timeout family, not a cold-cache
    /// acceptance receipt. `retry_count: 1` permits a second attempt to reuse
    /// artifacts created in the same run. Current hosted receipts remain the
    /// authority for whether a PR reaches the test binary within the bounds.
    #[test]
    fn inline_completion_gates_size_budget_for_cold_cache_compilation()
    -> color_eyre::eyre::Result<()> {
        // Only the two gates whose command targets the perl-lsp-rs-core mega
        // crate are covered here; the lsp_registration_contract / lsp_capability_snapshots
        // pair compile a smaller subset of that crate's tests and their budgets
        // are governed independently.
        const COLD_COMPILE_GATES: &[&str] =
            &["inline_completion_registration", "inline_completion_core"];
        // These numbers are the policy floor/ceiling: `retry_count: 1` still
        // bounds the total wall time to 2x per gate, and the outer PR-smoke
        // watchdog (3600s = 60m, #15915) has to absorb every pr-fast gate combined.
        // This invariant constrains configuration; it does not establish a
        // cold-cache performance result.
        const MIN_TIMEOUT_SECONDS: u64 = 240;
        const MAX_TIMEOUT_SECONDS: u64 = 300;
        const MIN_MAX_DURATION_MS: u64 = 210_000;
        const MAX_MAX_DURATION_MS: u64 = 270_000;

        let root = crate::utils::project_root()?;
        let policy = load_policy_for_inspection(&root.join(".ci/gate-policy.yaml"))?;

        for &gate_name in COLD_COMPILE_GATES {
            let gate = policy
                .gates
                .iter()
                .find(|g| g.name == gate_name)
                .ok_or_else(|| color_eyre::eyre::eyre!("gate '{gate_name}' not found"))?;
            assert!(
                (MIN_TIMEOUT_SECONDS..=MAX_TIMEOUT_SECONDS).contains(&gate.timeout_seconds),
                "Gate '{gate_name}' timeout_seconds={} must sit in [{MIN_TIMEOUT_SECONDS}, {MAX_TIMEOUT_SECONDS}] \
                 to keep the configured PR Smoke policy within its outer 60m watchdog (#11797, #15915)",
                gate.timeout_seconds,
            );
            let budget = gate.budgets.as_ref().ok_or_else(|| {
                color_eyre::eyre::eyre!("Gate '{gate_name}' must declare a budget")
            })?;
            let max_ms = budget.max_duration_ms.ok_or_else(|| {
                color_eyre::eyre::eyre!(
                    "Gate '{gate_name}' budget must declare max_duration_ms (#11797)"
                )
            })?;
            assert!(
                (MIN_MAX_DURATION_MS..=MAX_MAX_DURATION_MS).contains(&max_ms),
                "Gate '{gate_name}' budget.max_duration_ms={max_ms} must sit in \
                 [{MIN_MAX_DURATION_MS}, {MAX_MAX_DURATION_MS}] (#11797)",
            );
            // max_duration_ms is declarative only today (the runner enforces
            // timeout_seconds; see the budgets NOTE in gate-policy.yaml), so
            // this ordering assertion is anti-drift configuration shape, not
            // an enforcement guarantee: it keeps the recorded ceiling below
            // the enforced hard timeout so a future enforcement change cannot
            // inherit a policy where the soft budget could never fire first.
            assert!(
                max_ms < gate.timeout_seconds * 1000,
                "Gate '{gate_name}' budget.max_duration_ms={max_ms} must stay below \
                 hard timeout_seconds={} * 1000",
                gate.timeout_seconds,
            );
            // Retry-once is the compile-overrun remedy from #10023; drop it
            // and a cold first attempt has no chance to warm the target dir
            // for a second, and #11797 comes straight back.
            assert_eq!(
                gate.retry_count, 1,
                "Gate '{gate_name}' must keep retry_count: 1 so a compile-overrun first attempt \
                 warms the per-run CARGO_TARGET_DIR for the second (#10023, #11797)",
            );
        }
        Ok(())
    }

    #[test]
    fn gate_runner_reports_independent_results_when_a_peer_fails() -> color_eyre::eyre::Result<()> {
        let failing_gate = tier_gate("gate_a_fails", "pr_fast", "exit 1");
        let passing_gate = tier_gate("gate_b_still_runs", "pr_fast", "exit 0");
        let policy = policy_with_gates(vec![failing_gate.clone(), passing_gate.clone()]);
        let plan = static_gate_plan(
            GateTier::PrFast,
            "HEAD".to_string(),
            vec![failing_gate, passing_gate],
            None,
        );
        let config = GateRunnerConfig {
            tier: GateTier::PrFast,
            output_format: OutputFormat::Summary,
            fail_fast: false,
            ..GateRunnerConfig::default()
        };

        let receipt = run_gate_plan(&plan, &policy, &config)?;

        assert_eq!(receipt.gates.len(), 2, "the real plan must emit both terminal rows");
        assert_eq!(receipt.gates[0].gate_name, "gate_a_fails");
        assert_eq!(receipt.gates[0].status, "fail");
        assert_eq!(receipt.gates[1].gate_name, "gate_b_still_runs");
        assert_eq!(receipt.gates[1].status, "pass");
        assert!(
            receipt.gates.iter().all(|gate| gate.log_path.is_some()),
            "each terminal row must retain its independent log path"
        );
        assert_eq!(receipt.summary.total_gates, 2);
        assert_eq!(receipt.summary.failed, 1);
        assert_eq!(receipt.summary.passed, 1);
        assert_eq!(
            receipt.summary.blocking_failures.as_deref(),
            Some(&["gate_a_fails".to_string()][..])
        );

        Ok(())
    }

    // -------------------------------------------------------------------
    // Conversion falsifiers: helpers still fail with named context
    // -------------------------------------------------------------------

    #[test]
    fn gates_converted_must_wrappers_carry_track_caller() {
        let src = include_str!("gates.rs");
        let mut failures = Vec::new();
        for helper in [
            "fn write_gate_log(",
            "fn required_test_metrics(",
            "fn required_first_failure(",
            "fn deserialize_json<",
            "fn serialize_json<",
            "fn compare_receipts_ok(",
            "fn required_metric_change<",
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
    #[should_panic(expected = "must: rewrite gate log:")]
    fn gates_converted_write_helper_preserves_site_specific_context() {
        let tmp = must_with(tempdir(), "test tempdir");
        write_gate_log(&tmp.path().join("missing").join("gate.log"), b"x", "rewrite gate log");
    }

    #[test]
    #[should_panic(expected = "must_some: cargo test summary should parse:")]
    fn gates_converted_option_assertion_still_fails_when_cargo_summary_is_absent() {
        let _ = required_test_metrics("no cargo summary here");
    }

    #[test]
    #[should_panic(expected = "must: phase-1 agent receipt shape should deserialize:")]
    fn gates_converted_result_assertion_still_fails_when_receipt_json_is_invalid() {
        let _: Receipt =
            deserialize_json("{not json}", "phase-1 agent receipt shape should deserialize");
    }

    #[test]
    #[should_panic(expected = "must_err: missing baseline should be reported:")]
    fn gates_converted_err_assertion_still_fails_when_receipt_exists() {
        let tmp = must_with(tempdir(), "test tempdir");
        let path = tmp.path().join("receipt.json");
        let receipt = test_receipt_with_metrics(GateMetrics::default());
        must_with(write_receipt(&receipt, &path), "write receipt for err-assertion falsifier");
        let _ = must_err_with(load_receipt(&path), "missing baseline should be reported");
    }

    fn short_circuit_pr_gate(name: &str, command: &str) -> GateDefinition {
        GateDefinition { short_circuit: true, ..pr_gate(name, GatePlanningRole::AlwaysOn, command) }
    }

    /// (#13698) The focused control-plane owner gates must be declared before
    /// `unit_routed_full` (declaration order is execution order), must stay
    /// required with `short_circuit: true`, and the broad cohort must keep its
    /// exact identity — a focused pass can never remove or weaken the backstop
    /// (issue falsifier 4), and the backstop itself must never short-circuit.
    #[test]
    fn focused_control_plane_gates_precede_unit_routed_full_and_pin_the_backstop()
    -> color_eyre::eyre::Result<()> {
        let root = crate::utils::project_root()?;
        let policy = load_policy_for_inspection(&root.join(".ci/gate-policy.yaml"))?;

        let gate_index = |name: &str| {
            policy.gates.iter().position(|gate| gate.name == name).ok_or_else(|| {
                color_eyre::eyre::eyre!("gate '{name}' missing from .ci/gate-policy.yaml")
            })
        };
        let subject = gate_index("ci_subject_digest_oracle")?;
        let bins = gate_index("unit_control_plane_bins")?;
        let cohort = gate_index("unit_routed_full")?;

        assert!(
            subject < cohort && bins < cohort,
            "focused owner gates (#13698) must be declared before unit_routed_full so a \
             deterministic control-plane failure surfaces before the broad cohort \
             (subject={subject}, bins={bins}, cohort={cohort})"
        );

        for (name, expected_command, expected_packages) in [
            (
                "ci_subject_digest_oracle",
                "cargo test -p xtask --locked --test ci_subject",
                vec!["xtask"],
            ),
            (
                "unit_control_plane_bins",
                "cargo test -p xtask --locked --bin xtask -- tasks::gates:: tasks::ci_scope:: \
                 tasks::workflow_policy_lint:: tasks::workflow_trigger_lint:: \
                 tasks::publication_sync:: -- --test-threads=1",
                vec!["xtask"],
            ),
        ] {
            let gate = &policy.gates[gate_index(name)?];
            assert_eq!(gate.tier, "pr_fast", "focused gate '{name}' tier drifted");
            assert_eq!(gate.command, expected_command, "focused gate '{name}' command drifted");
            // Denominator honesty (#14409 review): the bin-target projection
            // names only owners that publish bin-target unit tests. The
            // generated-inventory and badge owners have no `#[test]` functions
            // in `--bin xtask`; their proof lives in the `xtask/tests/`
            // integration suites the broad `unit_routed_full` cohort runs.
            if name == "unit_control_plane_bins" {
                assert!(
                    !gate.command.contains("tasks::generated_files::")
                        && !gate.command.contains("tasks::badges::"),
                    "focused bin-target gate '{name}' must not claim owners without \
                     bin-target unit tests"
                );
            }
            assert!(gate.required, "focused gate '{name}' must stay required");
            assert!(
                gate.short_circuit,
                "focused gate '{name}' must declare short_circuit: true (#13698)"
            );
            let planning = gate
                .planning
                .as_ref()
                .ok_or_else(|| color_eyre::eyre::eyre!("focused gate '{name}' missing planning"))?;
            assert_eq!(planning.role, GatePlanningRole::RustPackageScoped);
            assert_eq!(
                planning.packages,
                expected_packages.iter().map(|package| package.to_string()).collect::<Vec<_>>(),
                "focused gate '{name}' must stay exactly-subject routed to its owner crate"
            );
        }

        // Backstop pin: the broad cohort keeps its exact identity and budget
        // (#13698 acceptance — broad unit proof remains authoritative; no
        // timeout increase, no required-to-advisory downgrade).
        let cohort_gate = &policy.gates[cohort];
        assert_eq!(
            cohort_gate.command,
            // #16194: the test step exports the binary the build step just
            // produced; the env-wrapped shape keeps is_cargo_test_command
            // recognition and the ubuntu gate shell intact.
            //
            // #17151: `--no-fail-fast` keeps the sweep from exiting at the
            // first failing test executable, which would silently skip every
            // alphabetically-later crate's `tests/` suite. The flag is
            // load-bearing for coverage, so it is pinned here rather than left
            // to drift out of the command unnoticed.
            "cargo build -p perllsp --locked && env PERL_LSP_BIN=\"$PWD/target/debug/perllsp\" cargo test --locked --tests {package_args} --no-fail-fast"
        );
        assert_eq!(cohort_gate.timeout_seconds, 1500);
        assert_eq!(cohort_gate.retry_count, 1);
        assert!(cohort_gate.required);
        assert!(!cohort_gate.short_circuit, "the backstop must never short-circuit");
        Ok(())
    }

    /// (#17151) The runner accounts for every selected test target: the
    /// compile-only sibling's `Executable` census selects them and the runtime
    /// gate's `Running` census says how many actually ran. A truncated sweep is
    /// therefore a countable population in the receipt, not an invisible
    /// absence.
    #[test]
    fn selected_target_accounting_names_the_skipped_population() -> color_eyre::eyre::Result<()> {
        let log_dir = tempfile::tempdir()?;
        fs::write(
            log_dir.path().join("unit_routed_full_build.log"),
            "\
  Executable unittests src/lib.rs (target/debug/deps/xtask-1)
  Executable tests/routed_test_preparation_contract.rs (target/debug/deps/routed-2)
  Executable tests/gate_policy_profile_tests.rs (target/debug/deps/gate-3)
",
        )?;
        fs::write(
            log_dir.path().join("unit_routed_full.log"),
            "\
     Running unittests src/lib.rs (target/debug/deps/xtask-1)
test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
",
        )?;

        let build = accounting_gate_result(
            "unit_routed_full_build",
            "cargo test --locked --tests -p xtask --no-fail-fast --no-run",
            "pass",
        );
        let mut runtime = accounting_gate_result(
            "unit_routed_full",
            "cargo test --locked --tests -p xtask --no-fail-fast",
            "fail",
        );

        attach_selected_target_accounting(
            &mut runtime,
            std::slice::from_ref(&build),
            log_dir.path(),
        );

        let accounting = must_some_with(
            runtime.selected_target_accounting,
            "a compile census names the selected targets, so an accounting exists",
        );
        assert_eq!(accounting.selected, 3);
        assert_eq!(accounting.executed, 1);
        assert_eq!(accounting.skipped, 2);
        assert_eq!(accounting.selected_integration, 2);
        assert_eq!(accounting.executed_integration, 0);
        assert!(!accounting.complete);
        assert_eq!(
            runtime.status, "fail",
            "an already-red sweep keeps its status; the accounting adds attribution, not a \
             second verdict"
        );
        Ok(())
    }

    /// (#17151) A sweep that reports healthy while skipping selected targets
    /// is the masking this control exists to prevent, so it is published as a
    /// failure with the skipped population named.
    #[test]
    fn a_healthy_sweep_that_skipped_targets_is_published_as_a_failure()
    -> color_eyre::eyre::Result<()> {
        let log_dir = tempfile::tempdir()?;
        fs::write(
            log_dir.path().join("unit_routed_full_build.log"),
            "\
  Executable unittests src/lib.rs (target/debug/deps/xtask-1)
  Executable tests/gate_policy_profile_tests.rs (target/debug/deps/gate-3)
",
        )?;
        fs::write(
            log_dir.path().join("unit_routed_full.log"),
            "     Running unittests src/lib.rs (target/debug/deps/xtask-1)\n",
        )?;

        let build = accounting_gate_result(
            "unit_routed_full_build",
            "cargo test --locked --tests -p xtask --no-fail-fast --no-run",
            "pass",
        );
        let mut runtime = accounting_gate_result(
            "unit_routed_full",
            "cargo test --locked --tests -p xtask --no-fail-fast",
            "pass",
        );

        attach_selected_target_accounting(
            &mut runtime,
            std::slice::from_ref(&build),
            log_dir.path(),
        );

        assert_eq!(
            runtime.status, "fail",
            "a gate must not publish a healthy sweep it did not perform"
        );
        let summary = runtime.output_summary.unwrap_or_default();
        assert!(
            summary.contains("skipped 1"),
            "the published summary must name the skipped population: {summary}"
        );
        Ok(())
    }

    /// A gate with no compile-only sibling has no selected-target accounting:
    /// nothing selected the targets, so nothing may be claimed about them.
    #[test]
    fn routed_gate_without_a_compile_sibling_cannot_publish_success() -> color_eyre::eyre::Result<()>
    {
        let log_dir = tempfile::tempdir()?;
        fs::write(
            log_dir.path().join("unit_routed_full.log"),
            "     Running unittests src/lib.rs (target/debug/deps/xtask-1)\n",
        )?;
        let mut runtime = accounting_gate_result(
            "unit_routed_full",
            "cargo test --locked --tests -p xtask --no-fail-fast",
            "pass",
        );

        attach_selected_target_accounting(&mut runtime, &[], log_dir.path());

        assert!(runtime.selected_target_accounting.is_none());
        assert_eq!(runtime.status, "fail");
        Ok(())
    }

    #[test]
    fn missing_census_fails_closed_without_rewriting_process_exit_or_red_status()
    -> color_eyre::eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let build =
            accounting_gate_result("unit_routed_full_build", "cargo test --tests --no-run", "pass");
        for status in ["pass", "fail", "timeout", "error"] {
            let mut run = accounting_gate_result("unit_routed_full", "cargo test --tests", status);
            run.exit_code = Some(if status == "pass" { 0 } else { 101 });
            let exit = run.exit_code;
            run.metrics = Some(GateMetrics {
                tests_total: Some(7),
                tests_passed: Some(7),
                tests_failed: Some(0),
                tests_ignored: Some(0),
                test_execution_reached: Some(true),
                ..GateMetrics::default()
            });
            attach_selected_target_accounting(&mut run, std::slice::from_ref(&build), dir.path());
            assert_eq!(run.status, if status == "pass" { "fail" } else { status });
            assert_eq!(run.exit_code, exit);
            assert!(run.selected_target_accounting.is_none());
            let metrics = run.metrics.as_ref().unwrap();
            assert_eq!(metrics.test_execution_reached, Some(true));
            if status == "pass" {
                assert!(
                    metrics.tests_total.is_none()
                        && metrics.tests_passed.is_none()
                        && metrics.tests_failed.is_none()
                        && metrics.tests_ignored.is_none()
                );
            }
        }
        let mut unrelated = accounting_gate_result("other", "cargo test --tests", "pass");
        attach_selected_target_accounting(&mut unrelated, &[], dir.path());
        assert_eq!(unrelated.status, "pass");
        Ok(())
    }

    #[test]
    fn invocation_lease_blocks_overlap_without_truncating_logs_and_releases() -> Result<()> {
        let root = tempdir()?;
        let logs = root.path().join("target/receipts/logs");
        fs::create_dir_all(&logs)?;
        let log = logs.join("unit_routed_full_build.log");
        fs::write(&log, "owned build evidence")?;
        {
            let _owner = super::GateInvocationLease::acquire(root.path())?;
            assert!(super::GateInvocationLease::acquire(root.path()).is_err());
            assert_eq!(fs::read_to_string(&log)?, "owned build evidence");
            fs::write(root.path().join("target/receipts/receipt.json"), "published")?;
            assert!(super::GateInvocationLease::acquire(root.path()).is_err());
        }
        let _next_owner = super::GateInvocationLease::acquire(root.path())?;
        Ok(())
    }

    #[test]
    fn lease_initialization_failure_leaves_no_sentinel_or_temporary_owner() -> Result<()> {
        let root = tempdir()?;
        let failed = super::GateInvocationLease::acquire_initialized(root.path(), |file, _| {
            std::io::Write::write_all(file, b"partial")?;
            bail!("injected initialization failure")
        });
        assert!(failed.is_err());
        assert_eq!(fs::read_dir(root.path().join("target"))?.count(), 0);
        let _owner = super::GateInvocationLease::acquire(root.path())?;
        assert!(super::GateInvocationLease::acquire(root.path()).is_err());
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn cargo_target_failure_timeout_is_not_retried_but_clean_timeout_is() -> Result<()> {
        for failure in [
            "error: test failed, to rerun pass `-p example --test a`",
            "\x1b[31merror:\x1b[0m process didn't exit successfully: target/a (signal: 6, SIGABRT)",
            "",
        ] {
            let dir = tempdir()?;
            let marker = dir.path().join("attempted");
            // `exit 124` makes the trailing recognized Cargo segment unreachable
            // even if the watchdog fails; this fixture never builds repository code.
            let command = format!(
                r#"if test -f '{}'; then exit 0; fi; touch '{}'; printf '%s\n' "{}"; sleep 3; exit 124; true && cargo test --lib"#,
                marker.display(),
                marker.display(),
                failure.replace('`', "")
            );
            assert!(is_cargo_test_command(&command));
            let execution = run_shell_command_with_retries(
                &command,
                &dir.path().join("attempt.log"),
                1,
                1,
                1,
                "target-timeout",
            )
            .map_err(|error| color_eyre::eyre::eyre!("retry probe: {}", error.message))?;
            assert_eq!(execution.timed_out, !failure.is_empty());
            assert_eq!(execution.exit_code, if failure.is_empty() { 0 } else { 124 });
            assert_eq!(
                execution.test_execution_reached_attempts.len(),
                if failure.is_empty() { 2 } else { 1 }
            );
        }
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn assertion_failure_before_timeout_is_not_retried_into_green() -> color_eyre::eyre::Result<()>
    {
        let dir = tempdir()?;
        let marker = dir.path().join("attempted");
        let command = format!(
            "if test -f '{}'; then exit 0; fi; touch '{}'; printf 'running 1 test\ntest example ... FAILED\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\n'; sleep 3; exit 124; true && cargo test --lib",
            marker.display(),
            marker.display()
        );
        assert!(is_cargo_test_command(&command), "fixture must exercise Cargo retry policy");
        let execution = run_shell_command_with_retries(
            &command,
            &dir.path().join("attempt.log"),
            1,
            1,
            1,
            "assertion-timeout",
        )
        .map_err(|error| color_eyre::eyre::eyre!("retry probe failed: {}", error.message))?;
        assert!(execution.timed_out);
        assert_ne!(execution.exit_code, 0);
        assert_ne!(execution.exit_code, 101);
        assert_eq!(execution.test_execution_reached_attempts.len(), 1);
        assert!(
            fs::read_to_string(dir.path().join("attempt.log"))?.contains("test example ... FAILED")
        );
        Ok(())
    }

    /// Build a minimal gate result for the selected-target accounting tests.
    fn accounting_gate_result(gate_name: &str, command: &str, status: &str) -> GateResult {
        GateResult {
            gate_name: gate_name.to_string(),
            tier: "pr_fast".to_string(),
            status: status.to_string(),
            required: Some(true),
            duration_ms: 1,
            command: command.to_string(),
            exit_code: Some(0),
            output_summary: None,
            log_path: Some(format!("logs/{gate_name}.log")),
            metrics: None,
            artifacts: None,
            first_failure: None,
            selected_target_accounting: None,
            command_started: true,
        }
    }

    /// (#13698 falsifier 6) A failed required gate that declares
    /// `short_circuit: true` stops the remaining plan, but every remaining
    /// planned gate is still recorded as a typed skip row naming its cause —
    /// saved work stays visible in the receipt, and the run stays red.
    #[test]
    fn short_circuit_failure_stops_the_cohort_and_records_saved_work()
    -> color_eyre::eyre::Result<()> {
        let focused_fails = short_circuit_pr_gate("gate_focused_fails", "exit 1");
        let cohort = pr_gate("gate_cohort_never_runs", GatePlanningRole::AlwaysOn, "exit 0");
        let policy = policy_with_gates(vec![focused_fails.clone(), cohort.clone()]);
        let plan = static_gate_plan(
            GateTier::PrFast,
            "HEAD".to_string(),
            vec![focused_fails, cohort],
            None,
        );
        let config = GateRunnerConfig {
            tier: GateTier::PrFast,
            output_format: OutputFormat::Summary,
            fail_fast: false,
            ..GateRunnerConfig::default()
        };

        let receipt = run_gate_plan(&plan, &policy, &config)?;

        assert_eq!(receipt.gates.len(), 2, "the failing gate plus its saved-work row");
        assert_eq!(receipt.gates[0].gate_name, "gate_focused_fails");
        assert_eq!(receipt.gates[0].status, "fail");
        assert_eq!(receipt.gates[1].gate_name, "gate_cohort_never_runs");
        assert_eq!(receipt.gates[1].status, "skip", "the cohort is recorded, not executed");
        assert_eq!(receipt.gates[1].exit_code, None);
        assert!(
            receipt.gates[1]
                .output_summary
                .as_deref()
                .unwrap_or_default()
                .contains("short-circuited by failed required gate 'gate_focused_fails'"),
            "the saved-work row must name its cause: {:?}",
            receipt.gates[1].output_summary
        );
        assert_eq!(receipt.summary.failed, 1);
        assert_eq!(receipt.summary.skipped, 1);
        assert_eq!(receipt.summary.overall_status, "fail");
        assert_eq!(
            receipt.summary.blocking_failures.as_deref(),
            Some(&["gate_focused_fails".to_string()][..])
        );
        Ok(())
    }

    /// (#13698 falsifier 3) A focused pass never short-circuits anything: the
    /// broad cohort still runs and both dispositions are independently
    /// recorded.
    #[test]
    fn focused_pass_keeps_the_broad_cohort_running() -> color_eyre::eyre::Result<()> {
        let focused_passes = short_circuit_pr_gate("gate_focused_passes", "exit 0");
        let cohort = pr_gate("gate_cohort_runs", GatePlanningRole::AlwaysOn, "exit 0");
        let policy = policy_with_gates(vec![focused_passes.clone(), cohort.clone()]);
        let plan = static_gate_plan(
            GateTier::PrFast,
            "HEAD".to_string(),
            vec![focused_passes, cohort],
            None,
        );
        let config = GateRunnerConfig {
            tier: GateTier::PrFast,
            output_format: OutputFormat::Summary,
            fail_fast: false,
            ..GateRunnerConfig::default()
        };

        let receipt = run_gate_plan(&plan, &policy, &config)?;

        assert_eq!(receipt.gates.len(), 2);
        assert_eq!(receipt.gates[0].status, "pass");
        assert_eq!(
            receipt.gates[1].status, "pass",
            "a focused pass must not remove the broad cohort"
        );
        assert!(receipt.gates[1].log_path.is_some());
        assert_eq!(receipt.summary.overall_status, "pass");
        Ok(())
    }

    /// (#14409 review — tier scope) `short_circuit` is a pr_fast-only
    /// behavior. Merge-gate and nightly plans inherit the focused pr_fast
    /// gates, but their remaining tiers are the independent backstop evidence
    /// for those runs, so a focused pr_fast failure there must let them
    /// execute: no skip rows, no early stop, real execution evidence for every
    /// remaining gate.
    #[test]
    fn short_circuit_does_not_fire_outside_pr_fast_plans() -> color_eyre::eyre::Result<()> {
        for tier in [GateTier::MergeGate, GateTier::Nightly] {
            let label = tier.to_string();
            let focused_fails = short_circuit_pr_gate("gate_focused_fails", "exit 1");
            let backstop =
                pr_gate("gate_backstop_still_runs", GatePlanningRole::AlwaysOn, "exit 0");
            let policy = policy_with_gates(vec![focused_fails.clone(), backstop.clone()]);
            let plan = static_gate_plan(
                tier.clone(),
                "HEAD".to_string(),
                vec![focused_fails, backstop],
                None,
            );
            let config = GateRunnerConfig {
                tier,
                output_format: OutputFormat::Summary,
                fail_fast: false,
                ..GateRunnerConfig::default()
            };

            let receipt = run_gate_plan(&plan, &policy, &config)?;

            assert_eq!(receipt.gates.len(), 2, "{label}: both gates must be recorded");
            assert_eq!(receipt.gates[0].gate_name, "gate_focused_fails");
            assert_eq!(receipt.gates[0].status, "fail");
            assert_eq!(
                receipt.gates[1].status, "pass",
                "{label}: the backstop must run, not be short-circuited into a skip row"
            );
            assert!(
                receipt.gates[1].log_path.is_some(),
                "{label}: the backstop needs real execution evidence"
            );
            assert_eq!(receipt.summary.failed, 1);
            assert_eq!(receipt.summary.skipped, 0, "{label}: no saved-work skip rows");
        }
        Ok(())
    }
}
