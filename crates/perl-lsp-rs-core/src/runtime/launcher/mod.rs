#![warn(missing_docs)]
//! CLI and startup configuration primitives for the Perl LSP binary.
//!
//! This crate extracts the runtime launch decision surface into a dedicated crate so
//! feature profiles, transport mode semantics, and BDD-grid interoperability stay in one
//! place and remain stable across binaries.

#![deny(unsafe_code)]

use std::error::Error;
use std::fmt;
use std::io;
use std::io::IsTerminal;
#[cfg(feature = "logging")]
use std::sync::{Mutex, MutexGuard, Once, PoisonError};

use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Args, Parser};
mod checking_guidance;
mod debounce;
mod offending_value;
mod port;
pub mod timing;
pub use crate::features::contracts::trackable_feature_count_for_grid;
pub use crate::features::grid::{compliance_counts_for_profile, to_json_for_profile};
pub use crate::features::policy::{FeatureProfile, catalog_advertised_feature_ids};
use crate::features::profile_cli::{feature_profile_supported_tokens, parse_feature_profile_arg};
use crate::runtime::tuning::{DiagnosticMode, RuntimeMode, RuntimeTuning};
pub use timing::{StartupReport, StartupTimer};
#[cfg(feature = "logging")]
use tracing_subscriber::prelude::*;
#[cfg(feature = "logging")]
use tracing_subscriber::{EnvFilter, fmt as tracing_fmt};

#[cfg(feature = "logging")]
static LOGGING_INIT: Once = Once::new();
/// Owns the non-blocking file writer until the server's shutdown path drains it.
#[cfg(feature = "logging")]
static LOG_FILE_GUARD: Mutex<Option<tracing_appender::non_blocking::WorkerGuard>> =
    Mutex::new(None);

#[cfg(feature = "logging")]
fn lock_log_file_guard() -> MutexGuard<'static, Option<tracing_appender::non_blocking::WorkerGuard>>
{
    LOG_FILE_GUARD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Default port used by socket transport.
pub const DEFAULT_LSP_PORT: u16 = 9257;

/// Returns whether runtime logging should be enabled.
///
/// Logging activates when the CLI explicitly requests it or when
/// `PERL_LSP_LOG`/`RUST_LOG` is already set in the environment, which keeps
/// environment-driven tracing behavior consistent with the historical Perl LSP
/// binary contract.
pub fn should_enable_logging(explicit_flag: bool) -> bool {
    explicit_flag || logging_env_directive().is_some()
}

fn logging_env_directive() -> Option<String> {
    std::env::var("PERL_LSP_LOG").ok().or_else(|| std::env::var("RUST_LOG").ok())
}

/// Resolve the effective tracing filter for the current process.
///
/// Environment overrides take precedence; otherwise the returned filter uses
/// `explicit_default_filter` when logging was requested explicitly and
/// `implicit_default_filter` when logging is only enabled via default behavior.
pub fn logging_filter(
    explicit_flag: bool,
    explicit_default_filter: &str,
    implicit_default_filter: &str,
) -> String {
    logging_env_directive().unwrap_or_else(|| {
        if explicit_flag {
            explicit_default_filter.to_string()
        } else {
            implicit_default_filter.to_string()
        }
    })
}

/// Initialize tracing once for the current process.
///
/// When `PERL_LSP_LOG_FILE` is set, logs are written to a daily-rotated file
/// (max 5 files) **in addition to** stderr. Invalid `RUST_LOG` values fall
/// back to `default_filter`.
pub fn init_logging(default_filter: &str) {
    init_logging_with_env_lookup(default_filter, process_env_var);
}

fn process_env_var(key: &str) -> Result<String, std::env::VarError> {
    std::env::var(key)
}

#[cfg(not(feature = "logging"))]
fn init_logging_with_env_lookup(
    _default_filter: &str,
    _get: fn(&str) -> Result<String, std::env::VarError>,
) {
    // Slim build: no subscriber is installed; tracing calls are no-ops.
}

#[cfg(feature = "logging")]
fn init_logging_with_env_lookup(
    default_filter: &str,
    get: fn(&str) -> Result<String, std::env::VarError>,
) {
    init_logging_with_log_path(default_filter, get("PERL_LSP_LOG_FILE").ok());
}

#[cfg(feature = "logging")]
fn init_logging_with_log_path(default_filter: &str, log_path: Option<String>) {
    LOGGING_INIT.call_once(|| {
        let filter = EnvFilter::try_from_default_env()
            .or_else(|_| EnvFilter::try_new(default_filter))
            .unwrap_or_else(|_| EnvFilter::new("info"));

        let use_ansi = should_use_ansi_stderr();

        // If PERL_LSP_LOG_FILE is set, add a rolling file appender alongside stderr.
        if let Some(log_path) = log_path {
            let path = std::path::Path::new(&log_path);
            let log_dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
            let log_file_prefix = path.file_name().and_then(|f| f.to_str()).unwrap_or("perl-lsp");

            if let Ok(file_appender) = tracing_appender::rolling::RollingFileAppender::builder()
                .rotation(tracing_appender::rolling::Rotation::DAILY)
                .filename_prefix(log_file_prefix)
                .max_log_files(5)
                .build(log_dir)
            {
                let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
                *lock_log_file_guard() = Some(guard);

                let stderr_layer = tracing_subscriber::fmt::layer()
                    .with_writer(io::stderr)
                    .with_ansi(use_ansi)
                    .with_target(true);

                let file_layer = tracing_subscriber::fmt::layer()
                    .with_writer(non_blocking)
                    .with_ansi(false)
                    .with_target(true);

                let _ = tracing_subscriber::registry()
                    .with(filter)
                    .with(stderr_layer)
                    .with(file_layer)
                    .try_init();

                return;
            }
            // Fall through to stderr-only if file appender fails to build.
        }

        let _ = tracing_fmt()
            .with_env_filter(filter)
            .with_writer(io::stderr)
            .with_ansi(use_ansi)
            .with_target(true)
            .try_init();
    });
}

/// Flush and stop the rolling-file appender, if one was configured.
///
/// Dropping the non-blocking writer guard drains its queue before the process
/// exits. Call this from the server shutdown path so final diagnostics are not
/// lost to process teardown.
pub fn shutdown_logging() {
    let _guard_drained = shutdown_logging_drains_guard();
}

/// Takes and drops the rolling-file writer guard, returning whether one was
/// installed. Split out so tests can assert the drain discriminatively.
#[cfg(feature = "logging")]
fn shutdown_logging_drains_guard() -> bool {
    let writer_guard = lock_log_file_guard().take();
    let drained = writer_guard.is_some();
    drop(writer_guard);
    drained
}

/// Without the rolling-file appender there is no writer guard to drain.
#[cfg(not(feature = "logging"))]
fn shutdown_logging_drains_guard() -> bool {
    false
}

fn env_truthy(var_name: &str) -> Option<bool> {
    std::env::var(var_name).ok().map(|value| {
        let normalized = value.trim().to_ascii_lowercase();
        !(normalized.is_empty() || normalized == "0" || normalized == "false" || normalized == "no")
    })
}

fn is_warp_terminal() -> bool {
    matches!(std::env::var("TERM_PROGRAM"), Ok(value) if value.eq_ignore_ascii_case("WarpTerminal"))
}

fn is_dumb_terminal() -> bool {
    matches!(std::env::var("TERM"), Ok(value) if value.eq_ignore_ascii_case("dumb"))
}

fn should_use_ansi(is_terminal: bool) -> bool {
    if std::env::var("NO_COLOR").is_ok() {
        return false;
    }

    if matches!(env_truthy("FORCE_COLOR"), Some(true))
        || matches!(env_truthy("CLICOLOR_FORCE"), Some(true))
    {
        return true;
    }

    if matches!(env_truthy("CLICOLOR"), Some(false)) {
        return false;
    }

    if is_dumb_terminal() {
        return false;
    }

    is_terminal || is_warp_terminal()
}

/// Returns whether ANSI color should be used for stdout output.
pub fn should_use_ansi_stdout() -> bool {
    should_use_ansi(io::stdout().is_terminal())
}

/// Returns whether ANSI color should be used for stderr output.
pub fn should_use_ansi_stderr() -> bool {
    should_use_ansi(io::stderr().is_terminal())
}

/// Emit a consistent startup log line for server binaries.
///
/// When a `startup_report` is provided, phase-level timing is logged at `debug`
/// level and the total startup time at `info` level, enabling profiling without
/// adding noise to normal output.
pub fn log_server_startup(
    server_name: &str,
    version: &str,
    transport: TransportMode,
    feature_profile: Option<FeatureProfile>,
    startup_report: Option<&StartupReport>,
) {
    tracing::info!(server = server_name, version, transport = transport.label(), "server starting");

    if let Some(port) = transport.port() {
        tracing::info!(server = server_name, port, "listening port configured");
    }

    if let Some(profile) = feature_profile {
        let feature_count = catalog_advertised_feature_ids(profile).len();
        tracing::info!(
            server = server_name,
            feature_profile = profile.as_str(),
            features = feature_count,
            "feature profile active"
        );
    }

    if let Some(report) = startup_report {
        report.log();
    }
}

/// Transport options shared by server binaries.
#[derive(Args, Debug, Clone)]
pub struct TransportArgs {
    /// Use stdio for communication (default)
    #[arg(long, default_value_t = false, conflicts_with = "socket")]
    pub stdio: bool,

    /// Use TCP socket for communication
    #[arg(long, conflicts_with = "stdio")]
    pub socket: bool,

    /// Port to listen on (for socket mode)
    #[arg(long, value_parser = parse_cli_port, allow_negative_numbers = true)]
    pub port: Option<u16>,
}

/// Clap adapter for the canonical `--port` token grammar.
///
/// Returns the same range/not-a-number reasons as launcher prevalidation so a
/// later clap `u16` reparse cannot introduce `ParseIntError` wording. The
/// envelope around that reason stays product-specific (`perllsp` prevalidate
/// versus clap's `perl-dap --help` pointer).
fn parse_cli_port(raw_port: &str) -> Result<u16, String> {
    match port::parse_port_token(raw_port) {
        Ok(port) => Ok(port),
        Err(LaunchParseError::InvalidPort { reason, .. }) => Err(reason),
        Err(error) => Err(error.to_string()),
    }
}

impl TransportArgs {
    /// Returns the resolved transport mode.
    pub fn mode(&self) -> TransportMode {
        if self.socket || self.port.is_some() {
            TransportMode::Socket { port: self.port.unwrap_or(DEFAULT_LSP_PORT) }
        } else {
            TransportMode::Stdio
        }
    }
}

/// Hand-written usage block for clap's error rendering (#17261).
///
/// This is the same 7-line block `help_text()` prints after `Usage: `, minus
/// that prefix (clap's error template supplies `Usage: ` itself). It names the
/// `--check` file operands explicitly, so conflict errors for `--check` keep
/// their operands while conflicts for actions without positionals
/// (`--ripr-facts`, `--doctor`, …) no longer inherit an invented `<FILES>...`.
/// `override_usage` is the documented clap API for error usage; `hide` on
/// `files` removes the positional from help, not from error usage, so it
/// cannot carry this fix across clap versions.
const CLI_OVERRIDE_USAGE: &str = concat!(
    "perllsp [options]\n",
    "       perllsp --check <file.pl> [file2.pm ...]\n",
    "       perllsp --check-project [dir]\n",
    "       perllsp --doctor [dir]\n",
    "       perllsp --doctor --external-tools\n",
    "       perllsp --doctor --critic-compatibility\n",
    "       perllsp --doctor --dev-environment",
);

/// Command line arguments for the Perl LSP binary.
#[derive(Parser, Debug, Clone)]
#[command(
    name = "perl-lsp",
    version,
    about = "Perl Language Server",
    long_about = None,
    override_usage = CLI_OVERRIDE_USAGE
)]
pub struct LspArgs {
    /// Transport configuration (stdio or socket).
    #[command(flatten)]
    pub transport: TransportArgs,

    /// Enable logging to stderr
    #[arg(long)]
    pub log: bool,

    /// Quick health check (prints 'ok `<version>`')
    #[arg(long)]
    pub health: bool,

    /// Show server info (version, features, coverage)
    #[arg(long)]
    pub info: bool,

    /// Native in-process parser check of listed files (does not execute project Perl)
    #[arg(long)]
    pub check: bool,

    /// Native parsability report (80% threshold; not a strict all-clean check)
    #[arg(long, conflicts_with = "check")]
    pub check_project: Option<Option<String>>,

    /// Explain first-run workspace setup: Perl path, config, and effective @INC roots
    #[arg(long, conflicts_with_all = ["check", "check_project"])]
    pub doctor: Option<Option<String>>,

    /// With --doctor: show the registry-driven native-first external tooling report
    #[arg(
        long,
        requires = "doctor",
        conflicts_with_all = ["critic_compatibility", "dev_environment"]
    )]
    pub external_tools: bool,

    /// With --doctor: show registry-driven Perl::Critic configuration compatibility
    #[arg(
        long,
        requires = "doctor",
        conflicts_with_all = ["external_tools", "dev_environment"]
    )]
    pub critic_compatibility: bool,

    /// With --doctor: detect development-environment prerequisites
    /// (symlink privilege, per-shell cargo vs the workspace toolchain pin,
    /// bash flavors, Perl identity) (#12595)
    #[arg(
        long,
        requires = "doctor",
        conflicts_with_all = ["external_tools", "critic_compatibility"]
    )]
    pub dev_environment: bool,

    /// Output machine-readable JSON (affects --doctor; paired with --info it is
    /// the one-shot identity form, resolved ahead of this parser)
    #[arg(long)]
    pub json: bool,

    /// Generate shell completions (bash, zsh, fish, powershell, pwsh)
    #[arg(long)]
    pub completion: Option<String>,

    /// Output features catalog as JSON
    #[arg(long)]
    pub features_json: bool,

    /// Report how a .perltidyrc profile maps to native formatting
    #[arg(long, value_name = "PROFILE", conflicts_with = "perlcritic_compat_report")]
    pub perltidy_compat_report: Option<String>,

    /// Report how a .perlcriticrc profile maps to native critic rules
    #[arg(long, value_name = "PROFILE", conflicts_with = "perltidy_compat_report")]
    pub perlcritic_compat_report: Option<String>,

    /// Export a ripr-perl-facts-v1 fact packet (Campaign 31, ripr-swarm#1379).
    /// Does NOT start the LSP server or execute Perl.
    #[arg(
        long,
        conflicts_with_all = [
            "check",
            "check_project",
            "doctor",
            "external_tools",
            "critic_compatibility",
            "dev_environment",
            "features_json",
            "perltidy_compat_report",
            "perlcritic_compat_report"
        ]
    )]
    pub ripr_facts: bool,

    /// Schema version for --ripr-facts (must be `ripr-perl-facts-v1`).
    #[arg(long, value_name = "SCHEMA", default_value = "ripr-perl-facts-v1")]
    pub ripr_schema: String,

    /// Repository root for --ripr-facts (defaults to `.`).
    #[arg(long, value_name = "ROOT", default_value = ".")]
    pub ripr_root: String,

    /// Base ref recorded in the packet (e.g. `origin/main`); caller-asserted, never verified.
    #[arg(long, value_name = "BASE")]
    pub ripr_base: Option<String>,

    /// Head ref recorded in the packet (e.g. `HEAD`); caller-asserted, never verified.
    #[arg(long, value_name = "HEAD")]
    pub ripr_head: Option<String>,

    /// Comma-separated fact-class subset (e.g. `owners,changes,tests,oracles`).
    #[arg(
        long,
        value_name = "CLASSES",
        default_value = "files,owners,changes,tests,oracles,relations,dynamic_boundaries,verify_commands,limitations,provenance"
    )]
    pub ripr_fact_classes: String,

    /// Output path for the packet (e.g. `target/ripr/reports/perl-facts.json`).
    #[arg(long, value_name = "OUT", default_value = "target/ripr/reports/perl-facts.json")]
    pub ripr_out: String,

    /// Unified-diff file feeding `changes[]` (#17152). Read relative to the
    /// working directory, like `--diff` on the `perl-ripr-facts` binary.
    /// Absent = no-diff packet (`changes[]` empty plus `no-diff-supplied`).
    /// Requires `--ripr-facts`: without it the flag would fall through to
    /// `Run` and start the server while silently ignoring the diff.
    #[arg(long, value_name = "DIFF", requires = "ripr_facts")]
    pub ripr_diff: Option<String>,

    /// Set feature profile
    #[arg(long)]
    pub feature_profile: Option<String>,

    /// Runtime workload mode: "normal" (default) or "e2e" (latency-focused harness).
    #[arg(long, value_name = "MODE")]
    pub runtime_mode: Option<String>,

    /// Diagnostic publication scope: "normal" or "syntax-only".
    #[arg(long, value_name = "MODE")]
    pub diagnostic_mode: Option<String>,

    /// Diagnostic publication debounce window in milliseconds (0 = immediate).
    #[arg(long, value_name = "MS")]
    pub diagnostic_debounce_ms: Option<u64>,

    /// Whether `initialized` triggers eager workspace indexing.
    #[arg(long, value_name = "BOOL")]
    pub eager_workspace_indexing: Option<bool>,

    /// Whether to register file watchers with the client.
    #[arg(long, value_name = "BOOL")]
    pub file_watchers: Option<bool>,

    /// Files to check (used with --check)
    ///
    /// Hidden from clap's auto-help (#17261): `--help` renders the hand
    /// `help_text()`, which already documents
    /// `perllsp --check <file.pl> [file2.pm ...]`, so the auto-help entry is
    /// redundant. Conflict-error usage is owned by `override_usage` on the
    /// `Command`, not by this flag — `hide` removes the positional from help,
    /// not from error usage — and parsing is unchanged.
    #[arg(trailing_var_arg = true, requires = "check", hide = true)]
    pub files: Vec<String>,
}

/// How the server should connect to the editor or test client.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum TransportMode {
    /// Use stdio transport (JSON-RPC over stdin/stdout).
    Stdio,
    /// Use TCP socket transport.
    Socket {
        /// TCP port to bind.
        port: u16,
    },
}

impl TransportMode {
    /// Human-friendly label for logging.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Socket { .. } => "socket",
        }
    }

    /// TCP port used by the transport, if any.
    pub const fn port(self) -> Option<u16> {
        match self {
            Self::Stdio => None,
            Self::Socket { port } => Some(port),
        }
    }

    /// Returns true for TCP socket mode.
    pub const fn is_socket(self) -> bool {
        matches!(self, Self::Socket { .. })
    }
}

/// Runtime action selected by CLI parsing.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum LaunchAction {
    /// Start a running server.
    Run,
    /// Print quick health status.
    Health,
    /// Show server info (version, features, coverage).
    Info,
    /// Native in-process parser check of listed files.
    Check,
    /// Native project parsability report at a fixed 80% threshold.
    CheckProject {
        /// Directory to scan (defaults to ".").
        dir: String,
    },
    /// Explain first-run workspace setup for a project directory.
    Doctor {
        /// Directory to inspect (defaults to ".").
        dir: String,
        /// Output JSON instead of human-readable text.
        json: bool,
    },
    /// Show the registry-driven, native-first external tooling report.
    DoctorExternalTools {
        /// Output JSON instead of human-readable text.
        json: bool,
    },
    /// Show registry-driven Perl::Critic configuration compatibility.
    DoctorCriticCompatibility {
        /// Output JSON instead of human-readable text.
        json: bool,
    },
    /// Detect development-environment prerequisites on this machine (#12595):
    /// temporary symlink privilege, per-shell Cargo probes vs the workspace
    /// toolchain pin, bash flavor coverage, and Perl identity divergence.
    DoctorDevEnvironment {
        /// Output JSON instead of human-readable text.
        json: bool,
    },
    /// Generate shell completions for a given shell.
    Completion {
        /// Target shell (bash, zsh, fish, powershell; pwsh aliases to powershell).
        shell: String,
    },
    /// Print version information.
    Version,
    /// Print profile-scoped feature catalog JSON.
    FeaturesJson,
    /// Classify a `.perltidyrc` profile against native formatter support.
    PerltidyCompatReport {
        /// Profile path to classify.
        profile: String,
    },
    /// Classify a `.perlcriticrc` profile against native critic support.
    PerlcriticCompatReport {
        /// Profile path to classify.
        profile: String,
    },
    /// Export a `ripr-perl-facts-v1` fact packet for the ripr repair-routing
    /// lane (Campaign 31, ripr-swarm#1379). This is a batch handoff — it does
    /// NOT start the LSP server or execute Perl. The emitter body landed
    /// across perl-lsp-swarm#2592-#2595 and #3293 PRs 3-8; this variant is
    /// the command surface + arg validation, and packets without facts fall
    /// back to the `unavailable`/`partial` states.
    RiprFacts {
        /// Packet schema version (must be `ripr-perl-facts-v1`).
        schema: String,
        /// Repository root (repo-relative, forward-slash; defaults to `.`).
        root: String,
        /// Base ref recorded in the packet (e.g. `origin/main`); `None` =
        /// unspecified (recorded as null). Caller-asserted, never verified.
        base: Option<String>,
        /// Head ref recorded in the packet (e.g. `HEAD`); `None` = unspecified
        /// (recorded as null). Caller-asserted, never verified.
        head: Option<String>,
        /// Comma-separated fact-class subset to emit (e.g. `owners,changes,tests,oracles`).
        fact_classes: String,
        /// Output path (repo-relative; e.g. `target/ripr/reports/perl-facts.json`).
        out: String,
        /// Unified-diff file feeding `changes[]` (#17152); `None` = no-diff
        /// packet. Read by the dispatcher, like the binary's `--diff`.
        diff_path: Option<String>,
    },
    /// Print CLI help output.
    Help,
}

/// Canonical launch configuration consumed by the server runtime.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct LaunchConfig {
    /// Transport used by the server.
    pub transport: TransportMode,
    /// Whether to emit startup logs.
    pub enable_logging: bool,
    /// Effective feature profile selected by CLI/default policy.
    pub feature_profile: FeatureProfile,
    /// Runtime workload tuning (env + CLI layered over compiled defaults).
    pub runtime_tuning: RuntimeTuning,
}

impl LaunchConfig {
    /// Create a default launch configuration for a given feature profile.
    pub const fn new(feature_profile: FeatureProfile) -> Self {
        Self {
            transport: TransportMode::Stdio,
            enable_logging: false,
            feature_profile,
            runtime_tuning: RuntimeTuning::normal_defaults(),
        }
    }

    /// JSON payload describing profile-scoped advertised feature grid entries.
    pub fn features_json(&self) -> String {
        to_json_for_profile(self.feature_profile)
    }

    /// Feature IDs advertised for this profile under current catalog policy.
    pub fn advertised_feature_ids(&self) -> Vec<&'static str> {
        catalog_advertised_feature_ids(self.feature_profile)
    }
}

/// Fully resolved launch request.
#[derive(Debug, Clone)]
pub struct LaunchPlan {
    /// Requested runtime action.
    pub action: LaunchAction,
    /// Config to use when action is [`LaunchAction::Run`].
    pub config: LaunchConfig,
    /// Trailing file paths (used for `--check` mode).
    pub files: Vec<String>,
}

/// Parse-time errors emitted by the CLI parser.
#[derive(Debug, Clone)]
pub enum LaunchParseError {
    /// Unknown CLI token.
    UnknownOption {
        /// Unknown token passed on CLI.
        option: String,
        /// Closest known option, when the parser can name one.
        suggestion: Option<String>,
    },
    /// The retired `--mcp` spelling was used for the LSP stdio transport.
    McpAliasRejected,
    /// A parse failure other than an unknown option — an argument conflict, an
    /// invalid value, or a missing value.
    ///
    /// The argument parser's own rendering is already accurate and complete
    /// for these, including its usage line and `--help` pointer, so it is
    /// carried through verbatim rather than reduced to a summary that would
    /// drop the conflicting flag or the rejected value.
    ParserDiagnostic {
        /// Complete diagnostic as the argument parser rendered it.
        rendered: String,
    },
    /// A flag was missing its required value.
    MissingValue {
        /// Flag that needs a value.
        option: String,
    },
    /// Invalid profile token.
    InvalidFeatureProfile {
        /// Raw profile token from CLI.
        raw_profile: String,
    },
    /// Invalid TCP port value.
    InvalidPort {
        /// Raw port token from CLI.
        raw_port: String,
        /// Actionable reason the value was rejected.
        reason: String,
    },
    /// Invalid shell name for completions.
    InvalidShell {
        /// Raw shell token from CLI.
        raw_shell: String,
    },
    /// Invalid `--diagnostic-debounce-ms` value.
    InvalidDiagnosticDebounceMs {
        /// Raw debounce token from CLI, kept verbatim for classification.
        raw_value: String,
        /// Actionable reason the value was rejected.
        reason: String,
    },
    /// Invalid `--runtime-mode` token.
    InvalidRuntimeMode {
        /// Raw token from CLI.
        raw_mode: String,
    },
    /// Invalid `--diagnostic-mode` token.
    InvalidDiagnosticMode {
        /// Raw token from CLI.
        raw_mode: String,
    },
    /// Trailing positionals reached an action that never reads them.
    UnexpectedPositionals {
        /// The junk tokens, verbatim.
        tokens: Vec<String>,
    },
}

impl fmt::Display for LaunchParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownOption { option, suggestion } => match suggestion {
                Some(candidate) => {
                    write!(f, "Unknown option: {option}. Did you mean {candidate}?")
                }
                None => write!(f, "Unknown option: {option}"),
            },
            Self::McpAliasRejected => write!(
                f,
                "`--mcp` is not an LSP transport alias.\nUse `perllsp --stdio` for LSP.\nUse `perllsp mcp --stdio` only when the native MCP adapter is available."
            ),
            Self::ParserDiagnostic { rendered } => write!(f, "{rendered}"),
            Self::MissingValue { option } => {
                write!(f, "Missing value for {option}")
            }
            Self::InvalidFeatureProfile { raw_profile } => {
                let supported = feature_profile_supported_tokens().join(", ");
                write!(f, "Invalid feature profile: {raw_profile}. Supported: {supported}")
            }
            Self::InvalidPort { raw_port, reason } => {
                f.write_str(&port::render_port_rejection(raw_port, reason))
            }
            Self::InvalidShell { raw_shell } => {
                write!(
                    f,
                    "Unknown shell: {raw_shell}. Supported: bash, zsh, fish, powershell, pwsh"
                )
            }
            Self::InvalidDiagnosticDebounceMs { raw_value, reason } => {
                f.write_str(&debounce::render_debounce_rejection(raw_value, reason))
            }
            Self::InvalidRuntimeMode { raw_mode } => {
                write!(f, "Invalid runtime mode: {raw_mode}. Supported: normal, e2e")
            }
            Self::InvalidDiagnosticMode { raw_mode } => {
                write!(f, "Invalid diagnostic mode: {raw_mode}. Supported: normal, syntax-only")
            }
            Self::UnexpectedPositionals { tokens } => {
                let quoted =
                    tokens.iter().map(|token| format!("'{token}'")).collect::<Vec<_>>().join(", ");
                write!(
                    f,
                    "Unexpected positional arguments: {quoted}. Only --check accepts file paths."
                )
            }
        }
    }
}

impl Error for LaunchParseError {}

impl perl_parser_core::ErrorClass for LaunchParseError {
    fn error_class(&self) -> perl_parser_core::ErrorCategory {
        // All LaunchParseError variants represent invalid CLI input from the
        // user — unknown options, invalid values, missing arguments. None are
        // infrastructure, protocol, or transient failures.
        match self {
            Self::UnknownOption { .. }
            | Self::McpAliasRejected
            | Self::ParserDiagnostic { .. }
            | Self::MissingValue { .. }
            | Self::InvalidFeatureProfile { .. }
            | Self::InvalidPort { .. }
            | Self::InvalidShell { .. }
            | Self::InvalidDiagnosticDebounceMs { .. }
            | Self::InvalidRuntimeMode { .. }
            | Self::InvalidDiagnosticMode { .. }
            | Self::UnexpectedPositionals { .. } => perl_parser_core::ErrorCategory::UserError,
        }
    }
}

/// Parse command line arguments for the Perl LSP launcher.
pub fn parse_args<I>(args: I) -> Result<LaunchPlan, LaunchParseError>
where
    I: IntoIterator,
    I::Item: Into<std::ffi::OsString> + Clone,
{
    let collected_args: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
    prevalidate_cli_values(&collected_args)?;

    match LspArgs::try_parse_from(collected_args) {
        Ok(parsed_args) => {
            let mut config = LaunchConfig::new(FeatureProfile::current());

            config.transport = parsed_args.transport.mode();
            config.enable_logging = parsed_args.log;

            if let Some(raw_profile) = parsed_args.feature_profile {
                config.feature_profile = parse_feature_profile(&raw_profile)?;
            }

            // Resolve runtime tuning: env layered over compiled defaults,
            // then CLI overrides on top.
            let cli_runtime_mode = match parsed_args.runtime_mode {
                Some(ref raw) => Some(RuntimeMode::parse(raw).ok_or_else(|| {
                    LaunchParseError::InvalidRuntimeMode { raw_mode: raw.clone() }
                })?),
                None => None,
            };
            let cli_diagnostic_mode = match parsed_args.diagnostic_mode {
                Some(ref raw) => Some(DiagnosticMode::parse(raw).ok_or_else(|| {
                    LaunchParseError::InvalidDiagnosticMode { raw_mode: raw.clone() }
                })?),
                None => None,
            };

            let mut runtime_tuning = RuntimeTuning::from_env();
            runtime_tuning.apply_cli_overrides(
                cli_runtime_mode,
                cli_diagnostic_mode,
                parsed_args.diagnostic_debounce_ms,
                parsed_args.eager_workspace_indexing,
                parsed_args.file_watchers,
            );
            config.runtime_tuning = runtime_tuning;

            let action = if parsed_args.health {
                LaunchAction::Health
            } else if parsed_args.info {
                LaunchAction::Info
            } else if parsed_args.check {
                LaunchAction::Check
            } else if let Some(maybe_dir) = parsed_args.check_project {
                let dir = maybe_dir.unwrap_or_else(|| ".".to_string());
                LaunchAction::CheckProject { dir }
            } else if let Some(maybe_dir) = parsed_args.doctor {
                if parsed_args.dev_environment {
                    LaunchAction::DoctorDevEnvironment { json: parsed_args.json }
                } else if parsed_args.external_tools {
                    LaunchAction::DoctorExternalTools { json: parsed_args.json }
                } else if parsed_args.critic_compatibility {
                    LaunchAction::DoctorCriticCompatibility { json: parsed_args.json }
                } else {
                    let dir = maybe_dir.unwrap_or_else(|| ".".to_string());
                    LaunchAction::Doctor { dir, json: parsed_args.json }
                }
            } else if let Some(raw_shell) = parsed_args.completion {
                let shell = normalize_completion_shell(&raw_shell).ok_or_else(|| {
                    LaunchParseError::InvalidShell { raw_shell: raw_shell.clone() }
                })?;
                LaunchAction::Completion { shell: shell.to_string() }
            } else if parsed_args.features_json {
                LaunchAction::FeaturesJson
            } else if let Some(profile) = parsed_args.perltidy_compat_report {
                LaunchAction::PerltidyCompatReport { profile }
            } else if let Some(profile) = parsed_args.perlcritic_compat_report {
                LaunchAction::PerlcriticCompatReport { profile }
            } else if parsed_args.ripr_facts {
                let schema = parsed_args.ripr_schema.clone();
                let root = parsed_args.ripr_root.clone();
                let base = parsed_args.ripr_base.clone();
                let head = parsed_args.ripr_head.clone();
                let fact_classes = parsed_args.ripr_fact_classes.clone();
                let out = parsed_args.ripr_out.clone();
                let diff_path = parsed_args.ripr_diff.clone();
                LaunchAction::RiprFacts { schema, root, base, head, fact_classes, out, diff_path }
            } else {
                LaunchAction::Run
            };

            // Fail closed on trailing positionals no action will read (#17262):
            // only `Check` consumes `files`, and clap's `requires = "check"`
            // does not reliably reject junk on conflicting actions
            // (`--ripr-facts EXTRA` parsed Ok and the packet silently dropped
            // the token). Key on the RESOLVED action, not the parsed --check
            // flag: health/info win over --check in dispatch yet neither
            // conflicts with it, so `--health --check file.pl` resolves Health
            // and would silently drop the file. This also covers any future
            // flag/action skew, not just health/info.
            if action != LaunchAction::Check && !parsed_args.files.is_empty() {
                return Err(LaunchParseError::UnexpectedPositionals {
                    tokens: parsed_args.files.clone(),
                });
            }

            Ok(LaunchPlan { action, config, files: parsed_args.files })
        }
        Err(err) => {
            let is_help = err.kind() == clap::error::ErrorKind::DisplayHelp
                || err.kind() == clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand;
            let is_version = err.kind() == clap::error::ErrorKind::DisplayVersion;

            if is_help {
                return Ok(LaunchPlan {
                    action: LaunchAction::Help,
                    config: LaunchConfig::new(FeatureProfile::current()),
                    files: Vec::new(),
                });
            } else if is_version {
                return Ok(LaunchPlan {
                    action: LaunchAction::Version,
                    config: LaunchConfig::new(FeatureProfile::current()),
                    files: Vec::new(),
                });
            }

            // Only an unknown argument gets the narrowed one-line treatment,
            // and only when the parser actually names the offending token.
            //
            // Every other failure — a conflict, a bad value, a missing value —
            // already renders a complete, accurate explanation, and its
            // `InvalidArg` context names a *valid* flag, so reporting those as
            // "Unknown option" would be wrong on the facts. The same applies if
            // the token is ever unavailable: without it there is nothing
            // truthful to put after "Unknown option:", so the parser's own
            // rendering is the honest answer rather than a guess reconstructed
            // from its message text.
            if err.kind() == ErrorKind::UnknownArgument
                && let Some(option) = context_string(&err, ContextKind::InvalidArg)
            {
                return Err(LaunchParseError::UnknownOption {
                    option,
                    suggestion: context_string(&err, ContextKind::SuggestedArg),
                });
            }

            Err(LaunchParseError::ParserDiagnostic { rendered: err.to_string().trim().to_string() })
        }
    }
}

/// Read a single-valued parser error context entry as an owned string.
///
/// Blank values are treated as absent: a caller that gets `Some` may render it
/// directly, so an empty context entry must not reach a message as
/// `Unknown option: ` or `Did you mean ?`.
fn context_string(err: &clap::Error, kind: ContextKind) -> Option<String> {
    let value = match err.get(kind)? {
        ContextValue::String(value) => value.clone(),
        ContextValue::Strings(values) => values.first()?.clone(),
        _ => return None,
    };

    (!value.trim().is_empty()).then_some(value)
}

fn prevalidate_cli_values(args: &[std::ffi::OsString]) -> Result<(), LaunchParseError> {
    let mut index = 1usize;

    while index < args.len() {
        let token = args[index].to_string_lossy();

        // Operands after a bare `--` are positional file paths, not flags.
        // clap's `--check` `trailing_var_arg` already treats that region as
        // files; walking it here would reclassify a filename that happens to
        // match a prevalidated option (`--diagnostic-debounce-ms`, `--port`,
        // `--mcp`, …) as a missing or invalid value. The identity surface
        // already honors the same terminator in `product_identity.rs`.
        if token == "--" {
            break;
        }

        if token == "--mcp" || token.starts_with("--mcp=") {
            return Err(LaunchParseError::McpAliasRejected);
        }

        if token == "--port" {
            let next = args.get(index + 1).map(|value| value.to_string_lossy().to_string());
            let Some(raw_port) = next else {
                return Err(LaunchParseError::MissingValue { option: "--port".to_string() });
            };

            if raw_port.starts_with("--") {
                return Err(LaunchParseError::MissingValue { option: "--port".to_string() });
            }

            port::validate_port_token(&raw_port)?;

            index += 2;
            continue;
        }

        if let Some(raw_port) = token.strip_prefix("--port=") {
            if raw_port.is_empty() {
                return Err(LaunchParseError::MissingValue { option: "--port".to_string() });
            }

            port::validate_port_token(raw_port)?;
        }

        // `--diagnostic-debounce-ms` is declared as a clap `Option<u64>`, so
        // without this prevalidation an invalid token would reach clap and come
        // back through `ParserDiagnostic` carrying Rust's `ParseIntError`
        // wording. Validating here keeps the option's grammar, accepted range,
        // and rejection text in one owner and off the parse-source channel
        // (#16806). The same rule serves both spellings, and a token that
        // passes here is one clap's own `u64` parse is then guaranteed to
        // accept, so the two cannot disagree.
        if token == "--diagnostic-debounce-ms" {
            let next = args.get(index + 1).map(|value| value.to_string_lossy().to_string());
            let Some(raw_value) = next else {
                return Err(LaunchParseError::MissingValue {
                    option: "--diagnostic-debounce-ms".to_string(),
                });
            };

            // clap does not accept a hyphen-leading token as this option's
            // value (it refuses to read one as a value and then treats it as a
            // flag), so neither do we. Claiming `-1` or `-h` as a *value* here
            // would replace clap's real diagnostic with a rejection of a value
            // the user never supplied. The equals spelling still reaches the
            // value parser, so `--diagnostic-debounce-ms=-1` keeps the precise
            // out-of-range reason.
            if raw_value.starts_with('-') || raw_value.is_empty() {
                return Err(LaunchParseError::MissingValue {
                    option: "--diagnostic-debounce-ms".to_string(),
                });
            }

            debounce::validate_debounce_token(&raw_value)?;

            index += 2;
            continue;
        }

        if let Some(raw_value) = token.strip_prefix("--diagnostic-debounce-ms=") {
            if raw_value.is_empty() {
                return Err(LaunchParseError::MissingValue {
                    option: "--diagnostic-debounce-ms".to_string(),
                });
            }

            debounce::validate_debounce_token(raw_value)?;
        }

        if token == "--completion" {
            let next = args.get(index + 1).map(|value| value.to_string_lossy().to_string());
            let Some(raw_shell) = next else {
                return Err(LaunchParseError::MissingValue { option: "--completion".to_string() });
            };

            if raw_shell.starts_with("--") {
                return Err(LaunchParseError::MissingValue { option: "--completion".to_string() });
            }

            if normalize_completion_shell(&raw_shell).is_none() {
                return Err(LaunchParseError::InvalidShell { raw_shell });
            }

            index += 2;
            continue;
        }

        if token == "--feature-profile" {
            let next = args.get(index + 1).map(|value| value.to_string_lossy().to_string());
            let Some(raw_profile) = next else {
                return Err(LaunchParseError::MissingValue {
                    option: "--feature-profile".to_string(),
                });
            };

            if raw_profile.starts_with("--") {
                return Err(LaunchParseError::MissingValue {
                    option: "--feature-profile".to_string(),
                });
            }

            index += 2;
            continue;
        }

        if token == "--feature-profile=" {
            return Err(LaunchParseError::MissingValue { option: "--feature-profile".to_string() });
        }

        index += 1;
    }

    Ok(())
}

/// Human-readable CLI help text shared by CLI consumers.
pub fn help_text() -> String {
    let supported_profiles = feature_profile_supported_tokens().join(", ");

    let mut out = String::with_capacity(1024);
    out.push_str("Perl Language Server\n");
    out.push('\n');
    out.push_str("Usage: ");
    out.push_str(CLI_OVERRIDE_USAGE);
    out.push('\n');
    out.push('\n');
    out.push_str("Server options:\n");
    out.push_str("  --stdio              Use stdio for communication (default)\n");
    out.push_str("  --socket             Use TCP socket for communication\n");
    out.push_str(&format!(
        "  --port <port>        Port to listen on (default: {DEFAULT_LSP_PORT})\n"
    ));
    out.push_str("  --log                Enable logging to stderr\n");
    out.push_str("  --feature-profile <name>\n");
    out.push_str(&format!("                       Set feature profile ({supported_profiles})\n"));
    out.push_str("  --runtime-mode <mode>\n");
    out.push_str(
        "                       Runtime workload tuning (normal, e2e; wired dials only)\n",
    );
    out.push_str("  --diagnostic-mode <mode>\n");
    out.push_str(
        "                       Set diagnostic scope tuning value (normal, syntax-only)\n",
    );
    out.push_str("  --diagnostic-debounce-ms <ms>\n");
    out.push_str("                       Diagnostic publish debounce window (0 = immediate)\n");
    out.push_str("  --eager-workspace-indexing <bool>\n");
    out.push_str("                       Set eager-indexing tuning value (default: true)\n");
    out.push_str("  --file-watchers <bool>\n");
    out.push_str("                       Set file-watcher tuning value (default: true)\n");
    out.push('\n');
    out.push_str("Diagnostic options:\n");
    out.push_str("  --health             Quick health check (prints 'ok <version>')\n");
    out.push_str("  --info               Show version, features, and coverage info\n");
    out.push_str("  --version            Show version information\n");
    out.push_str("  --features-json      Output features catalog as JSON\n");
    out.push('\n');
    out.push_str("Identity options (one-shot: must be the only argument):\n");
    out.push_str("  --identity           Print the installed-binary identity packet and exit\n");
    out.push_str("  --identity-json      Print that packet as perl_lsp.binary_identity.v1 JSON\n");
    out.push_str("  --info --json        Same JSON packet (composed one-shot form)\n");
    out.push('\n');
    out.push_str("Tool options:\n");
    out.push_str("  ");
    out.push_str(checking_guidance::CHECK_FLAG);
    out.push_str(" <files...>   ");
    out.push_str(checking_guidance::CHECK_DESCRIPTION);
    out.push_str(" (does not execute project Perl)\n");
    out.push_str("  ");
    out.push_str(checking_guidance::CHECK_PROJECT_FLAG);
    out.push_str(" [dir]\n");
    out.push_str("                       ");
    out.push_str(checking_guidance::CHECK_PROJECT_DESCRIPTION);
    out.push('\n');
    out.push_str("  --doctor [dir]       Explain Perl path, config, and effective @INC roots\n");
    out.push_str(
        "  --external-tools     With --doctor: native-first external tooling report (registry-driven)\n",
    );
    out.push_str("  --critic-compatibility\n");
    out.push_str(
        "                       With --doctor: .perlcriticrc compatibility, process-free\n",
    );
    out.push_str(
        "  --dev-environment    With --doctor: dev-prerequisite report (symlink, shells, Perl)\n",
    );
    out.push_str(
        "  --json               Machine-readable JSON output (affects --doctor; with --info,\n",
    );
    out.push_str("                       pairs as the one-shot identity form)\n");
    out.push_str("  --perltidy-compat-report <profile>\n");
    out.push_str("                       Report native formatter compatibility for .perltidyrc\n");
    out.push_str("  --perlcritic-compat-report <profile>\n");
    out.push_str("                       Report native critic compatibility for .perlcriticrc\n");
    out.push_str(
        "  --completion <shell> Generate shell completions (bash, zsh, fish, powershell, pwsh)\n",
    );
    out.push_str("  --help               Show this help message\n");
    out.push('\n');
    out.push_str("Fact export options:\n");
    out.push_str("  --ripr-facts         Export a ripr-perl-facts-v1 fact packet and exit\n");
    out.push_str("  --ripr-schema <ver>  Fact schema version (default: ripr-perl-facts-v1)\n");
    out.push_str("  --ripr-root <path>   Repository root (default: .)\n");
    out.push_str(
        "  --ripr-base <ref>    Base git ref recorded in the packet (opaque; no diff is derived)\n",
    );
    out.push_str(
        "  --ripr-head <ref>    Head git ref recorded in the packet (opaque; no diff is derived)\n",
    );
    out.push_str("  --ripr-fact-classes <list>\n");
    out.push_str("                       Comma-separated fact classes to emit (default: all)\n");
    out.push_str(
        "  --ripr-out <path>    Output path (default: target/ripr/reports/perl-facts.json)\n",
    );
    out.push_str(
        "  --ripr-diff <file>   Unified-diff file feeding changes[] (absent = no-diff packet)\n",
    );
    out.push('\n');
    out.push_str("Checking commands (native vs real Perl):\n");
    out.push_str("  Need fast native feedback on listed files?     ");
    out.push_str(checking_guidance::CHECK_FLAG);
    out.push_str(" <files...>\n");
    out.push_str("  Need a project parser coverage metric?         ");
    out.push_str(checking_guidance::CHECK_PROJECT_FLAG);
    out.push_str(" [dir]\n");
    out.push_str(
        "  Need real-Perl compile observation?            editor Perl: Check Syntax / DAP (`perl -c`)\n",
    );
    out.push_str(
        "  Advisories remain visible but non-blocking. `--check-project` can PASS below 100% clean.\n",
    );
    out.push('\n');
    out.push_str("Examples:\n");
    out.push_str("  perllsp --stdio                         # stdio mode (default)\n");
    out.push_str("  perllsp --stdio --log                   # with logging\n");
    out.push_str("  perllsp --socket --port 9257            # TCP socket mode\n");
    out.push_str("  perllsp --stdio --feature-profile=prod  # production profile\n");
    out.push_str("  perllsp --check lib/MyModule.pm         # ");
    out.push_str(checking_guidance::CHECK_EXAMPLE_COMMENT);
    out.push('\n');
    out.push_str("  perllsp --check-project lib/            # ");
    out.push_str(checking_guidance::CHECK_PROJECT_EXAMPLE_COMMENT);
    out.push('\n');
    out.push_str("  perllsp --doctor .                      # first-run setup report\n");
    out.push_str("  perllsp --doctor --external-tools       # registry-driven tooling report\n");
    out.push_str("  perllsp --doctor --critic-compatibility # critic config compatibility\n");
    out.push_str("  perllsp --doctor --dev-environment      # development-environment checks\n");
    out.push_str("  perllsp --perltidy-compat-report .perltidyrc\n");
    out.push_str("  perllsp --perlcritic-compat-report .perlcriticrc\n");
    out.push_str("  perllsp --info                          # server information\n");
    out.push_str("  perllsp --identity                      # installed-binary identity packet\n");
    out.push_str("  perllsp --identity-json                 # the same packet as JSON\n");
    out.push_str("  perllsp --completion bash >> ~/.bashrc  # install completions\n");
    out.push('\n');
    out.push_str("Environment:\n");
    out.push_str("  PERL_LSP_LOG=1       Enable logging (alternative to --log)\n");
    out.push_str("  PERL_LSP_LOG_FILE=<path>\n");
    out.push_str("                       Also log to a daily-rotated file (max 5 files)\n");
    out.push_str("  PERL_LSP_QUIET=1     Suppress the startup banner on stderr\n");
    out.push_str("  PERL_LSP_E2E=1       Select e2e runtime tuning (wired dials only)\n");
    out.push_str("  PERL_LSP_DIAGNOSTIC_MODE=<mode>\n");
    out.push_str(
        "                       Set diagnostic scope tuning value (normal, syntax-only)\n",
    );
    out.push_str("  PERL_LSP_DIAGNOSTIC_DEBOUNCE_MS=<ms>\n");
    out.push_str("                       Override diagnostic debounce window\n");
    out.push_str("  PERL_LSP_EAGER_WORKSPACE_INDEXING=<bool>\n");
    out.push_str("                       Set eager-indexing tuning value\n");
    out.push_str("  PERL_LSP_FILE_WATCHERS=<bool>\n");
    out.push_str("                       Set file-watcher tuning value\n");
    out.push_str("  PERL_LSP_TIMING=<mode>\n");
    out.push_str(
        "                       Enable phase-1 latency instrumentation; JSONL to stderr (off, stderr, \
         json) or JSONL appended to a file path\n",
    );
    out.push_str("  PERL_LSP_INCREMENTAL=1\n");
    out.push_str("                       Enable incremental reparsing (experimental)\n");
    out.push_str("  RUST_LOG=<filter>    Set tracing filter (e.g. perl_lsp=debug)\n");
    out.push_str("  NO_COLOR=1           Disable colored output\n");
    out
}

/// Generate shell completion script for the given shell name.
///
/// Returns `None` for unknown shell names.
pub fn shell_completion(shell: &str) -> Option<&'static str> {
    match normalize_completion_shell(shell)? {
        "bash" => Some(BASH_COMPLETION),
        "zsh" => Some(ZSH_COMPLETION),
        "fish" => Some(FISH_COMPLETION),
        "powershell" => Some(POWERSHELL_COMPLETION),
        _ => None,
    }
}

fn normalize_completion_shell(shell: &str) -> Option<&'static str> {
    match shell.to_ascii_lowercase().as_str() {
        "bash" => Some("bash"),
        "zsh" => Some("zsh"),
        "fish" => Some("fish"),
        "powershell" | "pwsh" => Some("powershell"),
        _ => None,
    }
}

const BASH_COMPLETION: &str = r#"_perl_lsp() {
    local cur prev opts
    COMPREPLY=()
    cur="${COMP_WORDS[COMP_CWORD]}"
    prev="${COMP_WORDS[COMP_CWORD-1]}"
    opts="--stdio --socket --port --log --health --info --check --check-project --doctor --external-tools --critic-compatibility --dev-environment --json --version --features-json --identity --identity-json --perltidy-compat-report --perlcritic-compat-report --feature-profile --completion --help --runtime-mode --diagnostic-mode --diagnostic-debounce-ms --eager-workspace-indexing --file-watchers --ripr-facts --ripr-schema --ripr-root --ripr-base --ripr-head --ripr-fact-classes --ripr-out --ripr-diff"

    case "${prev}" in
        --port)
            return 0
            ;;
        --feature-profile)
            COMPREPLY=( $(compgen -W "ga-lock ga prod production all auto" -- "${cur}") )
            return 0
            ;;
        --completion)
            COMPREPLY=( $(compgen -W "bash zsh fish powershell pwsh" -- "${cur}") )
            return 0
            ;;
        --runtime-mode)
            COMPREPLY=( $(compgen -W "normal e2e" -- "${cur}") )
            return 0
            ;;
        --diagnostic-mode)
            COMPREPLY=( $(compgen -W "normal syntax-only" -- "${cur}") )
            return 0
            ;;
        --ripr-root)
            COMPREPLY=( $(compgen -d -- "${cur}") )
            return 0
            ;;
        --ripr-out|--ripr-diff)
            COMPREPLY=( $(compgen -f -- "${cur}") )
            return 0
            ;;
        --perltidy-compat-report|--perlcritic-compat-report)
            COMPREPLY=( $(compgen -f -- "${cur}") )
            return 0
            ;;
        --check)
            COMPREPLY=( $(compgen -f -X '!*.pl' -- "${cur}") $(compgen -f -X '!*.pm' -- "${cur}") $(compgen -f -X '!*.t' -- "${cur}") $(compgen -d -- "${cur}") )
            return 0
            ;;
    esac

    if [[ "${cur}" == -* ]]; then
        COMPREPLY=( $(compgen -W "${opts}" -- "${cur}") )
        return 0
    fi
}
complete -F _perl_lsp perl-lsp
"#;

const ZSH_COMPLETION: &str = r#"#compdef perl-lsp

_perl-lsp() {
    _arguments \
        '--stdio[Use stdio for communication (default)]' \
        '--socket[Use TCP socket for communication]' \
        '--port[Port to listen on]:port:' \
        '--log[Enable logging to stderr]' \
        '--health[Quick health check]' \
        '--info[Show server info]' \
        '--check[Native in-process parser check of listed files]:file:_files -g "*.{pl,pm,t}"' \
        '--check-project[Native parsability report (80% threshold; not a strict all-clean check)]:dir:_directories' \
        '--doctor[Explain Perl path, config, and effective @INC roots]:dir:_directories' \
        '--external-tools[With --doctor: native-first external tooling report]' \
        '--critic-compatibility[With --doctor: .perlcriticrc compatibility, process-free]' \
        '--dev-environment[With --doctor: development-environment prerequisites]' \
        '--version[Show version information]' \
        '--features-json[Output features catalog as JSON]' \
        '--json[With --info: same JSON identity packet (composed one-shot form)]' \
        '--identity[Print the installed-binary identity packet and exit]' \
        '--identity-json[Print that packet as perl_lsp.binary_identity.v1 JSON]' \
        '--perltidy-compat-report[Report native formatter compatibility for .perltidyrc]:profile:_files' \
        '--perlcritic-compat-report[Report native critic compatibility for .perlcriticrc]:profile:_files' \
        '--feature-profile[Set feature profile]:profile:(ga-lock ga prod production all auto)' \
        '--completion[Generate shell completions]:shell:(bash zsh fish powershell pwsh)' \
        '--runtime-mode[Runtime workload tuning]:mode:(normal e2e)' \
        '--diagnostic-mode[Diagnostic scope tuning]:mode:(normal syntax-only)' \
        '--diagnostic-debounce-ms[Diagnostic publish debounce window]:ms:' \
        '--eager-workspace-indexing[Set eager-indexing tuning value]:bool:(true false)' \
        '--file-watchers[Set file-watcher tuning value]:bool:(true false)' \
        '--ripr-facts[Export a ripr-perl-facts-v1 fact packet]' \
        '--ripr-schema[Fact schema version]:schema:' \
        '--ripr-root[Repository root]:path:_directories' \
        '--ripr-base[Base git ref]:ref:' \
        '--ripr-head[Head git ref]:ref:' \
        '--ripr-fact-classes[Fact classes filter]:classes:' \
        '--ripr-out[Output path]:path:_files' \
        '--ripr-diff[Unified diff file]:path:_files' \
        '--help[Show help message]' \
        '*:file:_files -g "*.{pl,pm,t}"'
}

_perl-lsp "$@"
"#;

const FISH_COMPLETION: &str = r#"complete -c perl-lsp -l stdio -d 'Use stdio for communication (default)'
complete -c perl-lsp -l socket -d 'Use TCP socket for communication'
complete -c perl-lsp -l port -x -d 'Port to listen on'
complete -c perl-lsp -l log -d 'Enable logging to stderr'
complete -c perl-lsp -l health -d 'Quick health check'
complete -c perl-lsp -l info -d 'Show server info'
complete -c perl-lsp -l check -F -d 'Native in-process parser check of listed files'
complete -c perl-lsp -l check-project -d 'Native parsability report (80% threshold; not a strict all-clean check)'
complete -c perl-lsp -l doctor -d 'Explain Perl path, config, and effective @INC roots'
complete -c perl-lsp -l dev-environment -d 'With --doctor: development-environment prerequisites'
complete -c perl-lsp -l version -d 'Show version information'
complete -c perl-lsp -l features-json -d 'Output features catalog as JSON'
complete -c perl-lsp -l json -d 'With --info: same JSON identity packet (composed one-shot form)'
complete -c perl-lsp -l identity -d 'Print the installed-binary identity packet and exit (one-shot)'
complete -c perl-lsp -l identity-json -d 'Print that packet as perl_lsp.binary_identity.v1 JSON (one-shot)'
complete -c perl-lsp -l perltidy-compat-report -F -d 'Report native formatter compatibility for .perltidyrc'
complete -c perl-lsp -l perlcritic-compat-report -F -d 'Report native critic compatibility for .perlcriticrc'
complete -c perl-lsp -l feature-profile -x -a 'ga-lock ga prod production all auto' -d 'Set feature profile'
complete -c perl-lsp -l completion -x -a 'bash zsh fish powershell pwsh' -d 'Generate shell completions'
complete -c perl-lsp -l runtime-mode -x -a 'normal e2e' -d 'Runtime workload tuning'
complete -c perl-lsp -l diagnostic-mode -x -a 'normal syntax-only' -d 'Diagnostic scope tuning'
complete -c perl-lsp -l diagnostic-debounce-ms -x -d 'Diagnostic publish debounce window'
complete -c perl-lsp -l eager-workspace-indexing -x -a 'true false' -d 'Set eager-indexing tuning value'
complete -c perl-lsp -l file-watchers -x -a 'true false' -d 'Set file-watcher tuning value'
complete -c perl-lsp -l ripr-facts -d 'Export a ripr-perl-facts-v1 fact packet'
complete -c perl-lsp -l ripr-schema -x -d 'Fact schema version'
complete -c perl-lsp -l ripr-root -r -F -d 'Repository root'
complete -c perl-lsp -l ripr-base -x -d 'Base git ref recorded in the packet'
complete -c perl-lsp -l ripr-head -x -d 'Head git ref recorded in the packet'
complete -c perl-lsp -l ripr-fact-classes -x -d 'Fact classes filter'
complete -c perl-lsp -l ripr-out -r -F -d 'Output path'
complete -c perl-lsp -l ripr-diff -r -F -d 'Unified diff file'
complete -c perl-lsp -l help -d 'Show help message'
"#;

const POWERSHELL_COMPLETION: &str = r#"Register-ArgumentCompleter -Native -CommandName perl-lsp -ScriptBlock {
    param($wordToComplete, $commandAst, $cursorPosition)

    $options = @(
        [System.Management.Automation.CompletionResult]::new('--stdio', '--stdio', 'ParameterName', 'Use stdio for communication (default)')
        [System.Management.Automation.CompletionResult]::new('--socket', '--socket', 'ParameterName', 'Use TCP socket for communication')
        [System.Management.Automation.CompletionResult]::new('--port', '--port', 'ParameterName', 'Port to listen on')
        [System.Management.Automation.CompletionResult]::new('--log', '--log', 'ParameterName', 'Enable logging to stderr')
        [System.Management.Automation.CompletionResult]::new('--health', '--health', 'ParameterName', 'Quick health check')
        [System.Management.Automation.CompletionResult]::new('--info', '--info', 'ParameterName', 'Show server info')
        [System.Management.Automation.CompletionResult]::new('--check', '--check', 'ParameterName', 'Native in-process parser check of listed files')
        [System.Management.Automation.CompletionResult]::new('--check-project', '--check-project', 'ParameterName', 'Native parsability report (80% threshold; not a strict all-clean check)')
        [System.Management.Automation.CompletionResult]::new('--doctor', '--doctor', 'ParameterName', 'Explain Perl path, config, and effective @INC roots')
        [System.Management.Automation.CompletionResult]::new('--external-tools', '--external-tools', 'ParameterName', 'With --doctor: native-first external tooling report')
        [System.Management.Automation.CompletionResult]::new('--critic-compatibility', '--critic-compatibility', 'ParameterName', 'With --doctor: .perlcriticrc compatibility, process-free')
        [System.Management.Automation.CompletionResult]::new('--dev-environment', '--dev-environment', 'ParameterName', 'With --doctor: development-environment prerequisites')
        [System.Management.Automation.CompletionResult]::new('--version', '--version', 'ParameterName', 'Show version information')
        [System.Management.Automation.CompletionResult]::new('--features-json', '--features-json', 'ParameterName', 'Output features catalog as JSON')
        [System.Management.Automation.CompletionResult]::new('--json', '--json', 'ParameterName', 'With --info: same JSON identity packet (composed one-shot form)')
        [System.Management.Automation.CompletionResult]::new('--identity', '--identity', 'ParameterName', 'Print the installed-binary identity packet and exit (one-shot)')
        [System.Management.Automation.CompletionResult]::new('--identity-json', '--identity-json', 'ParameterName', 'Print that packet as perl_lsp.binary_identity.v1 JSON (one-shot)')
        [System.Management.Automation.CompletionResult]::new('--perltidy-compat-report', '--perltidy-compat-report', 'ParameterName', 'Report native formatter compatibility for .perltidyrc')
        [System.Management.Automation.CompletionResult]::new('--perlcritic-compat-report', '--perlcritic-compat-report', 'ParameterName', 'Report native critic compatibility for .perlcriticrc')
        [System.Management.Automation.CompletionResult]::new('--feature-profile', '--feature-profile', 'ParameterName', 'Set feature profile')
        [System.Management.Automation.CompletionResult]::new('--completion', '--completion', 'ParameterName', 'Generate shell completions')
        [System.Management.Automation.CompletionResult]::new('--runtime-mode', '--runtime-mode', 'ParameterName', 'Runtime workload tuning')
        [System.Management.Automation.CompletionResult]::new('--diagnostic-mode', '--diagnostic-mode', 'ParameterName', 'Diagnostic scope tuning')
        [System.Management.Automation.CompletionResult]::new('--diagnostic-debounce-ms', '--diagnostic-debounce-ms', 'ParameterName', 'Diagnostic publish debounce window')
        [System.Management.Automation.CompletionResult]::new('--eager-workspace-indexing', '--eager-workspace-indexing', 'ParameterName', 'Set eager-indexing tuning value')
        [System.Management.Automation.CompletionResult]::new('--file-watchers', '--file-watchers', 'ParameterName', 'Set file-watcher tuning value')
        [System.Management.Automation.CompletionResult]::new('--ripr-facts', '--ripr-facts', 'ParameterName', 'Export a ripr-perl-facts-v1 fact packet')
        [System.Management.Automation.CompletionResult]::new('--ripr-schema', '--ripr-schema', 'ParameterName', 'Fact schema version')
        [System.Management.Automation.CompletionResult]::new('--ripr-root', '--ripr-root', 'ParameterName', 'Repository root')
        [System.Management.Automation.CompletionResult]::new('--ripr-base', '--ripr-base', 'ParameterName', 'Base git ref')
        [System.Management.Automation.CompletionResult]::new('--ripr-head', '--ripr-head', 'ParameterName', 'Head git ref')
        [System.Management.Automation.CompletionResult]::new('--ripr-fact-classes', '--ripr-fact-classes', 'ParameterName', 'Fact classes filter')
        [System.Management.Automation.CompletionResult]::new('--ripr-out', '--ripr-out', 'ParameterName', 'Output path')
        [System.Management.Automation.CompletionResult]::new('--ripr-diff', '--ripr-diff', 'ParameterName', 'Unified diff file')
        [System.Management.Automation.CompletionResult]::new('--help', '--help', 'ParameterName', 'Show help message')
    )

    $elements = $commandAst.CommandElements
    $prevWord = if ($elements.Count -ge 2) { $elements[$elements.Count - 2].Extent.Text } else { '' }

    switch ($prevWord) {
        '--completion' {
            @('bash', 'zsh', 'fish', 'powershell', 'pwsh') | Where-Object { $_ -like "$wordToComplete*" } |
                ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }
            return
        }
        '--feature-profile' {
            @('ga-lock', 'ga', 'prod', 'production', 'all', 'auto') | Where-Object { $_ -like "$wordToComplete*" } |
                ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }
            return
        }
        '--runtime-mode' {
            @('normal', 'e2e') | Where-Object { $_ -like "$wordToComplete*" } |
                ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }
            return
        }
        '--diagnostic-mode' {
            @('normal', 'syntax-only') | Where-Object { $_ -like "$wordToComplete*" } |
                ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }
            return
        }
        '--eager-workspace-indexing' {
            @('true', 'false') | Where-Object { $_ -like "$wordToComplete*" } |
                ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }
            return
        }
        '--file-watchers' {
            @('true', 'false') | Where-Object { $_ -like "$wordToComplete*" } |
                ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }
            return
        }
    }

    $options | Where-Object { $_.CompletionText -like "$wordToComplete*" }
}
"#;

/// Format a colored health status line.
///
/// When `use_color` is true, "ok" is wrapped in ANSI green and the version
/// is shown in bold. Callers should pass `use_color = true` only when stdout
/// is a terminal (output goes to stdout, not stderr).
pub fn format_health_output(version: &str, use_color: bool) -> String {
    if use_color {
        format!("\x1b[32;1mok\x1b[0m \x1b[1m{version}\x1b[0m")
    } else {
        format!("ok {version}")
    }
}

/// Format the `--info` output block.
///
/// `product_name`, `version`, `exe_path` are supplied by the binary crate, as
/// is the source revision — split into `revision_label` and `revision` because
/// only the binary crate's build script knows whether the value is a tag, a
/// commit, or neither. Passing the label in keeps this function from having to
/// guess. `product_name` is the invocation name the binary was run under, so
/// `--info` self-identifies exactly like `--version` and `--help` do (#17163).
pub fn format_info_output(
    product_name: &str,
    version: &str,
    revision_label: &str,
    revision: &str,
    exe_path: &str,
    profile: FeatureProfile,
    use_color: bool,
) -> String {
    let feature_count = catalog_advertised_feature_ids(profile).len();
    // Numerator and denominator come from the same declaration-count helper.
    // This is navigation data about the catalog, not behavior evidence: since
    // #6731 the line must not render a percentage or a compliance claim.
    let (covered, spec_total) = compliance_counts_for_profile(profile);

    let mut out = String::with_capacity(256);

    if use_color {
        out.push_str(&format!("\x1b[1m{product_name}\x1b[0m {version}\n"));
    } else {
        out.push_str(&format!("{product_name} {version}\n"));
    }
    out.push_str(&format!("{revision_label:<18}{revision}\n"));
    out.push_str("Parser:           perl-parser v3 (recursive descent)\n");
    out.push_str(&format!("Profile:          {}\n", profile.as_str()));
    // Not `N/N active (100%)`: both sides were the same binding, so the line
    // could only ever read 100% and told the reader nothing.
    out.push_str(&format!("Features:         {feature_count} advertised\n"));
    // Not `LSP spec coverage: N/M (P%)`: a declaration-count fraction is
    // navigation data, and rendering it as coverage/percentage presented
    // declarations as behavior proof (#6731).
    out.push_str(&format!(
        "LSP catalog rows: {covered}/{spec_total} declared ga/preview (navigation only, not behavior evidence)\n"
    ));
    out.push_str(&format!("Executable:       {exe_path}\n"));
    out.push_str("\nTip: run with --log or set PERL_LSP_LOG=1 for diagnostics\n");

    out
}

/// Format the one-line process-start banner written to stderr before the LSP handshake.
///
/// The `is_socket` parameter controls whether the transport hint reads "socket" or "stdio".
/// Callers should pass `is_socket = true` when the server is started in TCP socket mode.
///
/// Suppressible at the call site via `startup_banner()` which checks `PERL_LSP_QUIET`.
pub fn format_startup_banner(version: &str, profile: FeatureProfile, is_socket: bool) -> String {
    let feature_count = catalog_advertised_feature_ids(profile).len();
    let transport_hint = if is_socket { "socket" } else { "stdio" };
    format!("perl-lsp v{version} starting ({transport_hint}, {feature_count} features)")
}

/// Emit the process-start banner to stderr.
///
/// Fires before the LSP handshake begins. Writes directly to stderr, not through
/// tracing, so it is visible regardless of whether `--log` is active.
/// Suppressed when `PERL_LSP_QUIET` is set in the environment.
// The startup banner is intentionally written to stderr before the tracing subscriber
// is configured. This is the one permitted `eprintln!` in this crate.
pub fn startup_banner(version: &str, profile: FeatureProfile, transport: TransportMode) {
    startup_banner_with_env_lookup(version, profile, transport, process_env_var);
}

fn startup_banner_with_env_lookup(
    version: &str,
    profile: FeatureProfile,
    transport: TransportMode,
    get: fn(&str) -> Result<String, std::env::VarError>,
) {
    startup_banner_with_quiet(version, profile, transport, get("PERL_LSP_QUIET").is_ok());
}

#[expect(
    clippy::print_stderr,
    reason = "Startup banner fires before the tracing subscriber is configured — intentional stderr output"
)]
fn startup_banner_with_quiet(
    version: &str,
    profile: FeatureProfile,
    transport: TransportMode,
    quiet: bool,
) {
    if quiet {
        return;
    }
    eprintln!("{}", format_startup_banner(version, profile, transport.is_socket()));
}

/// Produce a user-friendly message when the TCP port is already in use.
pub fn port_in_use_message(port: u16) -> String {
    let alt1 = port.wrapping_add(1);
    let alt2 = port.wrapping_add(10);
    format!(
        "Port {port} is already in use. Another instance of perl-lsp may be running.\n\
         Try a different port:\n\
         \n\
         \x20 perllsp --socket --port {alt1}\n\
         \x20 perllsp --socket --port {alt2}\n\
         \n\
         Or stop the existing process using port {port}."
    )
}

fn parse_feature_profile(raw_profile: &str) -> Result<FeatureProfile, LaunchParseError> {
    parse_feature_profile_arg(raw_profile).map_err(|_| LaunchParseError::InvalidFeatureProfile {
        raw_profile: raw_profile.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_LSP_PORT, DiagnosticMode, LaunchAction, LaunchParseError, RuntimeMode,
        RuntimeTuning, TransportMode, parse_args,
    };
    use crate::product_identity::{IDENTITY_FLAG, IDENTITY_JSON_FLAG};
    use perl_parser_core::{ErrorCategory, ErrorClass};
    use perl_tdd_support::{must, must_err, must_some};
    use perl_test_must::must_with;

    #[test]
    fn launch_parse_errors_are_user_errors_for_every_variant() {
        let errors = [
            LaunchParseError::UnknownOption { option: "--wat".into(), suggestion: None },
            LaunchParseError::McpAliasRejected,
            LaunchParseError::ParserDiagnostic { rendered: "conflict".into() },
            LaunchParseError::MissingValue { option: "--port".into() },
            LaunchParseError::InvalidFeatureProfile { raw_profile: "bad".into() },
            LaunchParseError::InvalidPort {
                raw_port: "nope".into(),
                reason: "not a number".into(),
            },
            LaunchParseError::InvalidShell { raw_shell: "tcsh".into() },
            LaunchParseError::InvalidDiagnosticDebounceMs {
                raw_value: "abc".into(),
                reason: "not a number".into(),
            },
            LaunchParseError::InvalidRuntimeMode { raw_mode: "bad".into() },
            LaunchParseError::InvalidDiagnosticMode { raw_mode: "bad".into() },
        ];

        for error in errors {
            assert_eq!(error.error_class(), ErrorCategory::UserError);
        }
    }

    #[test]
    fn init_logging_does_not_panic_without_log_file() {
        // init_logging is guarded by Once, so calling it multiple times is safe.
        // This test verifies the stderr-only path does not panic.
        super::init_logging("warn");
    }

    #[test]
    fn init_logging_does_not_panic_with_log_file() -> Result<(), Box<dyn std::error::Error>> {
        const MARKER: &str = "PERL_LSP_WAVE_A1_LOG_CHILD";
        const TOKEN: &str = "wave-a1-log-token";
        if std::env::var_os(MARKER).is_some() {
            super::init_logging("debug");
            tracing::info!(target: "wave_a1", "{TOKEN}");
            super::shutdown_logging();
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "runtime::launcher::tests::init_logging_does_not_panic_with_log_file",
                "--nocapture",
            ])
            .env(MARKER, "1")
            .env("PERL_LSP_LOG_FILE", dir.path().join("wave-a1.log"))
            .output()?;
        assert!(output.status.success(), "logging child failed: {output:?}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let found = loop {
            let found = std::fs::read_dir(dir.path())?
                .filter_map(Result::ok)
                .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
                .any(|contents| contents.contains(TOKEN));
            if found || std::time::Instant::now() >= deadline {
                break found;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        };
        assert!(found, "rolling log must contain marker {TOKEN}");
        Ok(())
    }

    fn rolling_log_contains_token(
        dir: &std::path::Path,
        token: &str,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        Ok(std::fs::read_dir(dir)?
            .filter_map(Result::ok)
            .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
            .any(|contents| contents.contains(token)))
    }

    fn spawn_log_file_child(
        test_name: &str,
        marker: &str,
        log_file: &std::path::Path,
    ) -> Result<std::process::Output, Box<dyn std::error::Error>> {
        Ok(std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", test_name, "--nocapture"])
            .env(marker, "1")
            .env("PERL_LSP_LOG_FILE", log_file)
            .output()?)
    }

    struct CpuSaturation {
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handles: Vec<std::thread::JoinHandle<()>>,
    }

    impl Drop for CpuSaturation {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            for handle in self.handles.drain(..) {
                let _ = handle.join();
            }
        }
    }

    /// Occupy a bounded number of cores so the non-blocking appender worker
    /// is not the first thread scheduled. Two to four spinners recreate the
    /// issue's load-dependent loss without saturating a whole CI machine.
    fn saturate_cpu() -> CpuSaturation {
        let workers = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(2)
            .clamp(2, 4);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handles = (0..workers)
            .map(|_| {
                let stop = std::sync::Arc::clone(&stop);
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        std::hint::black_box((0..256u64).fold(0u64, |acc, n| acc.wrapping_add(n)));
                    }
                })
            })
            .collect();
        CpuSaturation { stop, handles }
    }

    fn install_test_file_guard(
        dir: &std::path::Path,
        prefix: &str,
    ) -> Result<tracing_appender::non_blocking::NonBlocking, Box<dyn std::error::Error>> {
        let appender = tracing_appender::rolling::RollingFileAppender::builder()
            .rotation(tracing_appender::rolling::Rotation::DAILY)
            .filename_prefix(prefix)
            .max_log_files(5)
            .build(dir)?;
        let (non_blocking, guard) = tracing_appender::non_blocking(appender);
        *super::LOG_FILE_GUARD.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(guard);
        Ok(non_blocking)
    }

    fn poison_log_file_guard() {
        let _ = std::thread::spawn(|| {
            let Ok(_guard) = super::LOG_FILE_GUARD.lock() else {
                return;
            };
            let reason = std::hint::black_box("poison");
            assert_ne!(
                reason, "poison",
                "intentionally poison LOG_FILE_GUARD so shutdown must recover"
            );
        })
        .join();
    }

    /// Deterministic guard-drop oracle for #14537: after the child exits, the
    /// marker must already be on disk. A post-exit poll cannot recover a record
    /// lost because `WorkerGuard` was never dropped. CPU saturation recreates
    /// the original flake window; `shutdown_logging` in the child is what
    /// makes this assertion hold.
    #[test]
    fn init_logging_persists_marker_under_cpu_saturation_after_guard_drop()
    -> Result<(), Box<dyn std::error::Error>> {
        const MARKER: &str = "PERL_LSP_WAVE_A1_LOG_CHILD_CPU_SAT";
        const TOKEN: &str = "wave-a1-cpu-sat-token";
        if std::env::var_os(MARKER).is_some() {
            super::init_logging("debug");
            tracing::info!(target: "wave_a1", "{TOKEN}");
            super::shutdown_logging();
            return Ok(());
        }
        // Three loaded children: a no-drop mutant failed 5/8 here, so one trial
        // can still go green. Three cuts the false-green chance without a poll.
        for trial in 0..3 {
            let dir = tempfile::tempdir()?;
            let log_file = dir.path().join(format!("wave-a1-cpu-sat-{trial}.log"));
            let output = {
                let _load = saturate_cpu();
                spawn_log_file_child(
                    "runtime::launcher::tests::init_logging_persists_marker_under_cpu_saturation_after_guard_drop",
                    MARKER,
                    &log_file,
                )?
            };
            assert!(output.status.success(), "logging child failed on trial {trial}: {output:?}");
            assert!(
                rolling_log_contains_token(dir.path(), TOKEN)?,
                "rolling log must contain marker {TOKEN} immediately after child exit under CPU saturation (trial {trial})"
            );
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn shutdown_logging_drains_queued_bytes_immediately_and_recovers_from_poison()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write;

        // Opposite-direction control: shutdown with no appender, twice, is a no-op.
        super::shutdown_logging();
        super::shutdown_logging();

        let dir = tempfile::tempdir()?;
        const DRAIN_TOKEN: &str = "wave-a1-guard-drop-token";
        let mut writer = install_test_file_guard(dir.path(), "guard-drop")?;
        writer.write_all(format!("{DRAIN_TOKEN}\n").as_bytes())?;
        super::shutdown_logging();
        assert!(
            rolling_log_contains_token(dir.path(), DRAIN_TOKEN)?,
            "rolling log must contain marker {DRAIN_TOKEN} immediately after WorkerGuard drop"
        );
        assert!(
            super::LOG_FILE_GUARD
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none(),
            "shutdown_logging must take the guard so a later exit cannot leak it"
        );

        let poison_dir = tempfile::tempdir()?;
        const POISON_TOKEN: &str = "wave-a1-poison-token";
        let mut writer = install_test_file_guard(poison_dir.path(), "guard-poison")?;
        writer.write_all(format!("{POISON_TOKEN}\n").as_bytes())?;
        poison_log_file_guard();
        {
            let _load = saturate_cpu();
            super::shutdown_logging();
            assert!(
                super::lock_log_file_guard().is_none(),
                "shutdown_logging must take the guard even when the mutex is poisoned"
            );
        }
        assert!(
            rolling_log_contains_token(poison_dir.path(), POISON_TOKEN)?,
            "rolling log must contain marker {POISON_TOKEN} after shutdown recovers a poisoned mutex"
        );
        Ok(())
    }

    #[cfg(feature = "logging")]
    #[test]
    #[serial_test::serial]
    fn shutdown_logging_drains_guard_reports_whether_a_guard_was_installed()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let _writer = install_test_file_guard(dir.path(), "guard-drain-flag")?;
        assert!(
            super::shutdown_logging_drains_guard(),
            "draining must report true when a writer guard was installed"
        );
        assert!(
            !super::shutdown_logging_drains_guard(),
            "draining with no guard installed must report false"
        );
        Ok(())
    }

    #[test]
    fn help_mentions_log_file_env_var() {
        let text = super::help_text();
        assert!(text.contains("PERL_LSP_LOG_FILE"));
    }

    #[test]
    fn parse_defaults_to_stdio_with_current_profile() {
        let plan = must(parse_args(["perl-lsp"]));

        assert_eq!(plan.action, LaunchAction::Run);
        assert_eq!(plan.config.transport, TransportMode::Stdio);
        assert!(!plan.config.enable_logging);
        assert_eq!(plan.config.feature_profile, super::FeatureProfile::current());
    }

    #[test]
    fn parse_mcp_alias_is_rejected() {
        let error = must_err(parse_args(["perl-lsp", "--mcp"]));
        assert!(matches!(error, LaunchParseError::McpAliasRejected));
    }

    #[test]
    fn retired_mcp_alias_is_absent_from_all_lsp_surfaces() {
        // Help text and every shell completion must not advertise the retired
        // alias, while the parser returns protocol guidance if it is used.
        let help = super::help_text();
        assert!(!help.contains("--mcp"), "help_text advertises retired alias: {help}");

        for shell in ["bash", "zsh", "fish", "powershell"] {
            let script = must_some(super::shell_completion(shell));
            assert!(
                !script.contains("--mcp"),
                "{shell} completion advertises retired alias: {script}"
            );
            assert!(
                !script.contains("-l mcp"),
                "{shell} completion advertises retired alias: {script}"
            );
        }

        let error = must_err(parse_args(["perl-lsp", "--mcp"]));
        assert!(matches!(error, LaunchParseError::McpAliasRejected));
    }

    #[test]
    fn identity_flags_are_reachable_from_every_completion_surface() {
        // A supported one-shot surface that no shipped surface names is not
        // discoverable. Help and the completion scripts are the only places a
        // user or script can learn the spelling, so both identity flags and the
        // composed form must appear in every one of them.
        let help = super::help_text();
        assert!(help.contains(IDENTITY_FLAG), "help_text omits {IDENTITY_FLAG}: {help}");
        assert!(help.contains(IDENTITY_JSON_FLAG), "help_text omits {IDENTITY_JSON_FLAG}: {help}");
        assert!(
            help.contains("--info --json"),
            "help_text omits the composed one-shot form: {help}"
        );

        // Each script spells a long option in its own shell's convention, and
        // fish names long options without their leading dashes.
        let spellings: [(&str, &str, &str, &str); 4] = [
            ("bash", " --identity ", " --identity-json ", " --json "),
            ("zsh", "'--identity[", "'--identity-json[", "'--json["),
            ("fish", "-l identity ", "-l identity-json ", "-l json "),
            ("powershell", "'--identity',", "'--identity-json',", "'--json',"),
        ];

        for (shell, human, json_flag, composed_json) in spellings {
            let script = must_some(super::shell_completion(shell));
            assert!(script.contains(human), "{shell} completion omits {IDENTITY_FLAG}: {script}");
            assert!(
                script.contains(json_flag),
                "{shell} completion omits {IDENTITY_JSON_FLAG}: {script}"
            );
            assert!(
                script.contains(composed_json),
                "{shell} completion omits the composed --json form: {script}"
            );
        }
    }

    #[test]
    fn parse_socket_and_port_options() {
        let plan = must(parse_args(["perl-lsp", "--socket", "--port", "8123"]));
        assert_eq!(plan.config.transport, TransportMode::Socket { port: 8123 });

        let plan = must(parse_args(["perl-lsp", "--port", "8123", "--socket"]));
        assert_eq!(plan.config.transport, TransportMode::Socket { port: 8123 });
    }

    #[test]
    fn parse_port_implies_socket() {
        let plan = must(parse_args(["perl-lsp", "--port", "8080"]));
        assert_eq!(plan.config.transport, TransportMode::Socket { port: 8080 });
    }

    #[test]
    fn parse_feature_profile_aliases() {
        let plan = must(parse_args(["perl-lsp", "--feature-profile", "ga_lock"]));
        assert_eq!(plan.config.feature_profile.as_str(), "ga-lock");

        let plan = must(parse_args(["perl-lsp", "--feature-profile=all"]));
        assert_eq!(plan.config.feature_profile.as_str(), "all");
    }

    #[test]
    fn parse_help_is_terminal_action() {
        let plan = must(parse_args(["perl-lsp", "--help"]));
        assert_eq!(plan.action, LaunchAction::Help);
        assert_eq!(plan.config.transport, TransportMode::Stdio);
    }

    #[test]
    fn parse_features_json_has_transport_defaults() {
        let plan = must(parse_args(["perl-lsp", "--features-json"]));
        assert_eq!(plan.action, LaunchAction::FeaturesJson);
        assert_eq!(plan.config.transport, TransportMode::Stdio);
    }

    #[test]
    fn help_mentions_default_port() {
        let text = super::help_text();
        assert!(text.contains(&DEFAULT_LSP_PORT.to_string()));
    }

    // ── --info flag ───────────────────────────────────────────────

    #[test]
    fn parse_info_flag_sets_info_action() {
        let plan = must(parse_args(["perl-lsp", "--info"]));
        assert_eq!(plan.action, LaunchAction::Info);
    }

    // ── --check flag ──────────────────────────────────────────────

    #[test]
    fn parse_check_flag_sets_check_action() {
        let plan = must(parse_args(["perl-lsp", "--check"]));
        assert_eq!(plan.action, LaunchAction::Check);
    }

    /// Class-level falsifier for the prevalidate walker vs the `--` terminator.
    ///
    /// Every option `prevalidate_cli_values` currently owns can be a legal
    /// `--check` filename after `--`. If the walker keeps scanning past the
    /// terminator, these invocations fail as missing/invalid option values
    /// instead of becoming `LaunchAction::Check` with that file.
    #[test]
    fn check_mode_flag_shaped_filenames_after_terminator_are_files_not_options() {
        for filename in [
            "--diagnostic-debounce-ms",
            "--diagnostic-debounce-ms=abc",
            "--port",
            "--port=abc",
            "--mcp",
            "--mcp=1",
            "--completion",
            "--feature-profile",
            "--feature-profile=",
        ] {
            let plan = must(parse_args(["perl-lsp", "--check", "--", filename]));
            assert_eq!(plan.action, LaunchAction::Check, "filename={filename}");
            assert_eq!(plan.files, vec![filename.to_string()], "filename={filename}");
        }

        // The flag region is unchanged: the same tokens before `--` still
        // validate as the option.
        let error = must_err(parse_args(["perl-lsp", "--diagnostic-debounce-ms", "abc"]));
        assert!(
            matches!(&error, LaunchParseError::InvalidDiagnosticDebounceMs { raw_value, .. } if raw_value == "abc"),
            "expected a typed debounce rejection, got {error:?}"
        );
    }

    // ── --completion flag ─────────────────────────────────────────

    #[test]
    fn parse_completion_bash() {
        let plan = must(parse_args(["perl-lsp", "--completion", "bash"]));
        assert_eq!(plan.action, LaunchAction::Completion { shell: "bash".to_string() });
    }

    #[test]
    fn parse_completion_zsh() {
        let plan = must(parse_args(["perl-lsp", "--completion", "zsh"]));
        assert_eq!(plan.action, LaunchAction::Completion { shell: "zsh".to_string() });
    }

    #[test]
    fn parse_completion_fish() {
        let plan = must(parse_args(["perl-lsp", "--completion", "fish"]));
        assert_eq!(plan.action, LaunchAction::Completion { shell: "fish".to_string() });
    }

    #[test]
    fn parse_completion_powershell() {
        let plan = must(parse_args(["perl-lsp", "--completion", "powershell"]));
        assert_eq!(plan.action, LaunchAction::Completion { shell: "powershell".to_string() });
    }

    #[test]
    fn parse_completion_pwsh_alias_canonicalizes_to_powershell() {
        let plan = must(parse_args(["perl-lsp", "--completion", "pwsh"]));
        assert_eq!(plan.action, LaunchAction::Completion { shell: "powershell".to_string() });
    }

    #[test]
    fn parse_completion_is_case_insensitive() {
        let plan = must(parse_args(["perl-lsp", "--completion=PowerShell"]));
        assert_eq!(plan.action, LaunchAction::Completion { shell: "powershell".to_string() });
    }

    #[test]
    fn parse_completion_unknown_shell_errors() {
        let result = parse_args(["perl-lsp", "--completion", "nushell"]);
        assert!(result.is_err());
    }

    #[test]
    fn parse_completion_missing_value_errors() {
        let result = parse_args(["perl-lsp", "--completion"]);
        assert!(result.is_err());
    }

    // ── shell_completion function ─────────────────────────────────

    #[test]
    fn shell_completion_bash_is_nonempty() {
        assert!(super::shell_completion("bash").is_some());
    }

    #[test]
    fn shell_completion_zsh_is_nonempty() {
        assert!(super::shell_completion("zsh").is_some());
    }

    #[test]
    fn shell_completion_fish_is_nonempty() {
        assert!(super::shell_completion("fish").is_some());
    }

    #[test]
    fn shell_completion_powershell_is_nonempty() {
        assert!(super::shell_completion("powershell").is_some());
    }

    #[test]
    fn shell_completion_pwsh_alias_is_nonempty() {
        assert!(super::shell_completion("pwsh").is_some());
    }

    #[test]
    fn shell_completion_unknown_is_none() {
        assert!(super::shell_completion("nushell").is_none());
    }

    // ── format_health_output ──────────────────────────────────────

    #[test]
    fn health_output_plain_contains_ok_and_version() {
        let out = super::format_health_output("0.10.0", false);
        assert!(out.contains("ok"));
        assert!(out.contains("0.10.0"));
        assert!(!out.contains("\x1b["));
    }

    #[test]
    fn health_output_colored_contains_ansi() {
        let out = super::format_health_output("0.10.0", true);
        assert!(out.contains("\x1b[32;1m"));
        assert!(out.contains("ok"));
        assert!(out.contains("0.10.0"));
    }

    // ── format_info_output ────────────────────────────────────────

    #[test]
    fn info_output_contains_essential_fields() {
        let out = super::format_info_output(
            "perl-lsp",
            "0.10.0",
            "Git tag:",
            "v0.10.0",
            "/usr/bin/perl-lsp",
            super::FeatureProfile::current(),
            false,
        );
        assert!(out.contains("0.10.0"));
        assert!(out.contains("perl-parser v3"));
        assert!(out.contains("Features:"));
        assert!(out.contains("LSP catalog rows:"));
        assert!(out.contains("/usr/bin/perl-lsp"));
    }

    #[test]
    fn info_output_uses_the_caller_supplied_revision_label() {
        // An untagged build reports a commit, not a tag. This function must
        // render whatever label the binary crate determined rather than
        // hard-coding "Git tag:" over a value that is not one.
        let out = super::format_info_output(
            "perl-lsp",
            "0.17.0",
            "Git commit:",
            "ba92efb",
            "/usr/bin/perl-lsp",
            super::FeatureProfile::current(),
            false,
        );
        assert!(out.contains("Git commit:       ba92efb"), "got:\n{out}");
        assert!(!out.contains("Git tag:"), "must not relabel a commit as a tag; got:\n{out}");
    }

    #[test]
    fn info_catalog_line_reports_navigation_counts_without_a_percentage() -> Result<(), String> {
        // The line used to read `LSP spec coverage: 123/125 (98%)` — a
        // declaration-count fraction rendered as behavior-backed coverage.
        // Since #6731 the counts may remain as navigation data, but the line
        // must not carry a percentage or a coverage/compliance claim.
        let profile = super::FeatureProfile::current();
        let out = super::format_info_output(
            "perl-lsp",
            "0.17.0",
            "Git commit:",
            "9dfdd0b",
            "/usr/bin/perl-lsp",
            profile,
            false,
        );

        let line = out
            .lines()
            .find(|line| line.starts_with("LSP catalog rows:"))
            .ok_or_else(|| format!("no catalog-rows line in:\n{out}"))?;

        assert!(
            !line.contains('%'),
            "catalog navigation line must not render a percentage: {line:?}"
        );
        assert!(
            !line.contains("coverage") && !line.contains("compliance"),
            "catalog navigation line must not frame counts as coverage or compliance: {line:?}"
        );
        assert!(
            line.contains("navigation only"),
            "catalog counts must be labeled navigation only: {line:?}"
        );

        let rendered = line.trim_start_matches("LSP catalog rows:").trim();
        let (covered, total) = rendered
            .split_whitespace()
            .next()
            .ok_or_else(|| format!("unexpected catalog format: {line:?}"))?
            .split_once('/')
            .ok_or_else(|| format!("unexpected fraction format: {line:?}"))?;
        let covered: f64 = covered
            .trim()
            .parse()
            .map_err(|err| format!("invalid covered value {covered:?}: {err}"))?;
        let total: f64 =
            total.trim().parse().map_err(|err| format!("invalid total value {total:?}: {err}"))?;

        assert!(total > 0.0, "catalog denominator must be positive: {line:?}");
        assert!(covered <= total, "declared count cannot exceed its denominator: {line:?}");
        Ok(())
    }

    #[test]
    fn info_does_not_compare_a_quantity_against_itself() -> Result<(), String> {
        // `Features: N/N active (100%)` compared one binding to itself, so it
        // could only ever print 100% regardless of what was advertised.
        let out = super::format_info_output(
            "perl-lsp",
            "0.17.0",
            "Git commit:",
            "9dfdd0b",
            "/usr/bin/perl-lsp",
            super::FeatureProfile::current(),
            false,
        );
        let line = out
            .lines()
            .find(|line| line.starts_with("Features:"))
            .ok_or_else(|| format!("no features line in:\n{out}"))?;
        assert!(
            !line.contains("100%"),
            "the features line must report a real quantity, not a tautology: {line:?}"
        );
        assert!(line.contains("advertised"), "features line should say what it counts: {line:?}");
        Ok(())
    }

    #[test]
    fn info_output_leads_with_the_caller_supplied_product_name() {
        // #17163: the first line used to hard-code the crate name, so the same
        // binary printed `perl-lsp 0.17.0` from `--info` while `--version`
        // printed `perllsp 0.17.0`. The name must come from the invocation,
        // like the version line already does.
        let out = super::format_info_output(
            "perllsp",
            "0.17.0",
            "Git commit:",
            "9dfdd0b",
            "/usr/bin/perllsp",
            super::FeatureProfile::current(),
            false,
        );
        assert!(out.starts_with("perllsp 0.17.0\n"), "got:\n{out}");
        assert!(
            !out.contains("perl-lsp"),
            "supplied product name must reach the identity line; got:\n{out}"
        );
    }

    #[test]
    fn info_output_colors_wrap_the_supplied_product_name() {
        let out = super::format_info_output(
            "perllsp",
            "0.17.0",
            "Git commit:",
            "9dfdd0b",
            "/usr/bin/perllsp",
            super::FeatureProfile::current(),
            true,
        );
        assert!(
            out.starts_with("\x1b[1mperllsp\x1b[0m 0.17.0\n"),
            "color variant must bold the invocation name, not a hard-coded one; got:\n{out}"
        );
    }

    // ── port_in_use_message ───────────────────────────────────────

    #[test]
    fn port_in_use_message_suggests_alternatives() {
        let msg = super::port_in_use_message(9257);
        assert!(msg.contains("9257"));
        assert!(msg.contains("9258"));
        assert!(msg.contains("9267"));
        assert!(msg.contains("already in use"));
    }

    // ── help text new entries ─────────────────────────────────────

    #[test]
    fn help_mentions_info_flag() {
        let text = super::help_text();
        assert!(text.contains("--info"));
    }

    #[test]
    fn help_mentions_check_flag() {
        let text = super::help_text();
        assert!(text.contains("--check"));
        assert!(text.contains(super::checking_guidance::CHECK_DESCRIPTION));
        assert!(text.contains("does not execute project Perl"));
    }

    #[test]
    fn help_mentions_completion_flag() {
        let text = super::help_text();
        assert!(text.contains("--completion"));
        assert!(text.contains("powershell"));
        assert!(text.contains("pwsh"));
    }

    #[test]
    fn help_mentions_quiet_environment_flag() {
        let text = super::help_text();
        assert!(text.contains("PERL_LSP_QUIET=1"));
        assert!(text.contains("startup banner"));
    }

    // -- --check-project flag -----------------------------------------

    #[test]
    fn parse_check_project_no_dir_defaults_to_dot() {
        let plan = must(parse_args(["perl-lsp", "--check-project"]));
        assert_eq!(plan.action, LaunchAction::CheckProject { dir: ".".to_string() });
    }

    #[test]
    fn parse_check_project_with_dir() {
        let plan = must(parse_args(["perl-lsp", "--check-project", "lib/"]));
        assert_eq!(plan.action, LaunchAction::CheckProject { dir: "lib/".to_string() });
    }

    #[test]
    fn help_mentions_check_project_flag() {
        let text = super::help_text();
        assert!(text.contains("--check-project"));
        assert!(text.contains(super::checking_guidance::CHECK_PROJECT_DESCRIPTION));
    }

    // -- --doctor flag -----------------------------------------------

    #[test]
    fn parse_doctor_no_dir_defaults_to_dot() {
        let plan = must(parse_args(["perl-lsp", "--doctor"]));
        assert_eq!(plan.action, LaunchAction::Doctor { dir: ".".to_string(), json: false });
    }

    #[test]
    fn parse_doctor_with_dir() {
        let plan = must(parse_args(["perl-lsp", "--doctor", "app/"]));
        assert_eq!(plan.action, LaunchAction::Doctor { dir: "app/".to_string(), json: false });
    }

    #[test]
    fn parse_doctor_json_flag() {
        let plan = must(parse_args(["perl-lsp", "--doctor", "--json"]));
        assert_eq!(plan.action, LaunchAction::Doctor { dir: ".".to_string(), json: true });
    }

    #[test]
    fn parse_doctor_conflicts_with_check_project() {
        let result = parse_args(["perl-lsp", "--doctor", "--check-project"]);
        assert!(result.is_err());
    }

    #[test]
    fn parse_doctor_conflicts_with_check() {
        let result = parse_args(["perl-lsp", "--doctor", "--check", "script.pl"]);
        assert!(result.is_err());
    }

    #[test]
    fn ripr_facts_threads_optional_diff_path() {
        // `--ripr-diff <file>` must land on the action (#17152); absent, the
        // action carries None and dispatch emits the no-diff packet.
        let plan = must(parse_args(["perl-lsp", "--ripr-facts", "--ripr-diff", "change.diff"]));
        match plan.action {
            LaunchAction::RiprFacts { diff_path, .. } => {
                assert_eq!(diff_path.as_deref(), Some("change.diff"));
            }
            other => must_with(
                Result::<(), String>::Err(format!("{other:?}")),
                "expected RiprFacts action for --ripr-facts --ripr-diff",
            ),
        }
        let plan = must(parse_args(["perl-lsp", "--ripr-facts"]));
        match plan.action {
            LaunchAction::RiprFacts { diff_path, .. } => {
                assert_eq!(diff_path, None);
            }
            other => must_with(
                Result::<(), String>::Err(format!("{other:?}")),
                "expected RiprFacts action for --ripr-facts",
            ),
        }
    }

    #[test]
    fn ripr_diff_requires_ripr_facts() {
        // Bare `--ripr-diff` used to fall through to `Run` and start the
        // server, silently ignoring the diff (#17330 review).
        let error = must_err(parse_args(["perl-lsp", "--ripr-diff", "change.diff"]));
        let rendered = error.to_string();
        assert!(
            rendered.contains("--ripr-facts"),
            "rejection must name the required --ripr-facts flag; got:\n{rendered}"
        );
    }

    #[test]
    fn ripr_facts_rejects_trailing_positionals() {
        // `--ripr-facts EXTRA` used to exit 0 with a packet byte-identical to
        // the no-junk run: clap's `requires = "check"` never fired and the
        // dispatch arm never read the token (#17262).
        let error = must_err(parse_args(["perl-lsp", "--ripr-facts", "EXTRA"]));
        let rendered = error.to_string();
        assert!(
            rendered.contains("'EXTRA'") && rendered.contains("--check"),
            "rejection must name the junk token and the only action taking files; got:\n{rendered}"
        );
    }

    #[test]
    fn conflict_usage_names_no_positional_files() {
        // `--ripr-facts --check x` must still exit 1 with the conflict error,
        // but the usage line must not invent `<FILES>...` syntax for
        // `--ripr-facts` (#17261).
        let error = must_err(parse_args(["perl-lsp", "--ripr-facts", "--check", "script.pl"]));
        let rendered = error.to_string();
        assert!(
            rendered.contains("cannot be used with"),
            "conflict error must survive; got:\n{rendered}"
        );
        assert!(
            !rendered.contains("FILES"),
            "conflict usage must name no positional FILES; got:\n{rendered}"
        );
    }

    #[test]
    fn non_check_actions_reject_trailing_positionals() {
        // Bare and server-mode junk: bare EXTRA was already rejected by clap's
        // `requires`; --info/--health paths must fail closed too.
        assert!(parse_args(["perl-lsp", "EXTRA"]).is_err());
        assert!(parse_args(["perl-lsp", "--info", "EXTRA"]).is_err());
        assert!(parse_args(["perl-lsp", "--socket", "--port", "9999", "EXTRA"]).is_err());
    }

    #[test]
    fn check_and_doctor_positional_flows_are_untouched() {
        // --check consumes trailing files; --doctor takes its dir as an
        // option value (files stays empty) — neither may trip the rejection.
        let plan = must(parse_args(["perl-lsp", "--check", "script.pl"]));
        assert_eq!(plan.files, vec!["script.pl".to_string()]);
        let plan = must(parse_args(["perl-lsp", "--doctor", "app/"]));
        assert_eq!(plan.action, LaunchAction::Doctor { dir: "app/".to_string(), json: false });
    }

    #[test]
    fn health_check_combo_rejects_ignored_files() {
        // Health/info win dispatch over --check yet neither conflicts with it,
        // so `--health --check file.pl` resolves Health — keying the rejection
        // on the parsed --check flag would silently drop the file (#17262).
        for combo in [
            ["perl-lsp", "--health", "--check", "file.pl"].as_slice(),
            ["perl-lsp", "--info", "--check", "file.pl"].as_slice(),
        ] {
            let error = must_err(parse_args(combo));
            let rendered = error.to_string();
            assert!(
                rendered.contains("'file.pl'"),
                "rejection must name the ignored file; got:\n{rendered}"
            );
        }
    }

    #[test]
    fn health_check_combo_without_files_still_dispatches_health() {
        // No files, no rejection: the flag combo keeps its historical dispatch.
        let plan = must(parse_args(["perl-lsp", "--health", "--check"]));
        assert_eq!(plan.action, LaunchAction::Health);
    }

    #[test]
    fn check_still_accepts_trailing_files_when_hidden() {
        // `hide` changes rendering only — the `--check` file flow is untouched.
        let plan = must(parse_args(["perl-lsp", "--check", "script.pl", "other.pm"]));
        assert_eq!(plan.files, vec!["script.pl".to_string(), "other.pm".to_string()]);
    }

    #[test]
    fn check_conflict_usage_shows_file_operands() {
        // `--check --doctor` is a genuine conflict, and its error usage must
        // name the `--check` file operands (#17261): hiding the positional
        // stripped them from legitimate `--check` errors too. `override_usage`
        // restores them while keeping bogus `<FILES>...` out of actions that
        // take no positionals.
        let error = must_err(parse_args(["perl-lsp", "--check", "--doctor"]));
        let rendered = error.to_string();
        assert!(
            rendered.contains("cannot be used with"),
            "conflict error must survive; got:\n{rendered}"
        );
        assert!(
            rendered.contains("perllsp --check <file.pl> [file2.pm ...]"),
            "check conflict usage must name the file operands; got:\n{rendered}"
        );
    }

    #[test]
    fn help_mentions_doctor_flag() {
        let text = super::help_text();
        assert!(text.contains("--doctor"));
        assert!(text.contains("effective @INC roots"));
    }

    // -- --doctor --external-tools / --critic-compatibility ------------------

    #[test]
    fn parse_doctor_external_tools_flag() {
        let plan = must(parse_args(["perl-lsp", "--doctor", "--external-tools"]));
        assert_eq!(plan.action, LaunchAction::DoctorExternalTools { json: false });
    }

    #[test]
    fn parse_doctor_external_tools_json_flag() {
        let plan = must(parse_args(["perl-lsp", "--doctor", "--external-tools", "--json"]));
        assert_eq!(plan.action, LaunchAction::DoctorExternalTools { json: true });
    }

    #[test]
    fn parse_doctor_critic_compatibility_flag() {
        let plan = must(parse_args(["perl-lsp", "--doctor", "--critic-compatibility"]));
        assert_eq!(plan.action, LaunchAction::DoctorCriticCompatibility { json: false });
    }

    #[test]
    fn parse_doctor_dev_environment_flag() {
        let plan = must(parse_args(["perl-lsp", "--doctor", "--dev-environment"]));
        assert_eq!(plan.action, LaunchAction::DoctorDevEnvironment { json: false });
    }

    #[test]
    fn parse_doctor_dev_environment_json_flag() {
        let plan = must(parse_args(["perl-lsp", "--doctor", "--dev-environment", "--json"]));
        assert_eq!(plan.action, LaunchAction::DoctorDevEnvironment { json: true });
    }

    #[test]
    fn doctor_mode_flags_require_doctor() {
        assert!(parse_args(["perl-lsp", "--external-tools"]).is_err());
        assert!(parse_args(["perl-lsp", "--critic-compatibility"]).is_err());
        assert!(parse_args(["perl-lsp", "--dev-environment"]).is_err());
    }

    #[test]
    fn doctor_mode_flags_conflict_with_each_other() {
        assert!(
            parse_args(["perl-lsp", "--doctor", "--external-tools", "--critic-compatibility"])
                .is_err()
        );
        assert!(
            parse_args(["perl-lsp", "--doctor", "--external-tools", "--dev-environment"]).is_err()
        );
        assert!(
            parse_args(["perl-lsp", "--doctor", "--critic-compatibility", "--dev-environment"])
                .is_err()
        );
    }

    #[test]
    fn doctor_mode_flags_conflict_with_ripr_facts() {
        assert!(parse_args(["perl-lsp", "--doctor", "--external-tools", "--ripr-facts"]).is_err());
        assert!(parse_args(["perl-lsp", "--doctor", "--dev-environment", "--ripr-facts"]).is_err());
    }

    #[test]
    fn help_mentions_doctor_mode_flags() {
        let text = super::help_text();
        assert!(text.contains("--external-tools"));
        assert!(text.contains("--critic-compatibility"));
        assert!(text.contains("--dev-environment"));
        assert!(text.contains("registry-driven"));
    }

    // ── InvalidShell error ────────────────────────────────────────

    #[test]
    fn error_display_invalid_shell() {
        let err = super::LaunchParseError::InvalidShell { raw_shell: "tcsh".to_string() };
        let msg = format!("{err}");
        assert!(msg.contains("tcsh"));
        assert!(msg.contains("bash"));
    }

    // ── format_startup_banner ─────────────────────────────────────

    #[test]
    fn startup_banner_contains_version() {
        let out = super::format_startup_banner("0.12.0", super::FeatureProfile::current(), false);
        assert!(out.contains("perl-lsp"), "banner must contain 'perl-lsp'");
        assert!(out.contains("0.12.0"), "banner must contain version");
        assert!(out.contains("starting"), "banner must contain 'starting'");
    }

    #[test]
    fn startup_banner_contains_feature_count() {
        let profile = super::FeatureProfile::current();
        let feature_count = super::catalog_advertised_feature_ids(profile).len();
        let out = super::format_startup_banner("0.12.0", profile, false);
        assert!(feature_count > 0, "feature count must be positive");
        assert!(
            out.contains(&feature_count.to_string()),
            "banner must contain feature count ({feature_count})"
        );
    }

    #[test]
    fn startup_banner_stdio_transport_hint() {
        let out = super::format_startup_banner("0.12.0", super::FeatureProfile::current(), false);
        assert!(out.contains("stdio"), "banner must show transport hint 'stdio'");
    }

    #[test]
    fn startup_banner_socket_transport_hint() {
        let out = super::format_startup_banner("0.12.0", super::FeatureProfile::current(), true);
        assert!(out.contains("socket"), "banner must show transport hint 'socket'");
    }

    #[test]
    fn startup_banner_suppressed_by_quiet_env() -> Result<(), Box<dyn std::error::Error>> {
        const MARKER: &str = "PERL_LSP_WAVE_A1_BANNER_CHILD";
        if std::env::var_os(MARKER).is_some() {
            super::startup_banner(
                "wave-a1-banner-token",
                super::FeatureProfile::current(),
                super::TransportMode::Stdio,
            );
            return Ok(());
        }
        let visible = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "runtime::launcher::tests::startup_banner_suppressed_by_quiet_env",
                "--nocapture",
            ])
            .env(MARKER, "1")
            .env_remove("PERL_LSP_QUIET")
            .output()?;
        assert!(visible.status.success());
        let visible_output = String::from_utf8_lossy(&visible.stderr);
        assert!(visible_output.contains("wave-a1-banner-token"));
        let suppressed = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "runtime::launcher::tests::startup_banner_suppressed_by_quiet_env",
                "--nocapture",
            ])
            .env(MARKER, "1")
            .env("PERL_LSP_QUIET", "1")
            .output()?;
        assert!(suppressed.status.success());
        assert!(!String::from_utf8_lossy(&suppressed.stderr).contains("wave-a1-banner-token"));
        Ok(())
    }

    // ANSI detection helpers

    /// Guard: NO_COLOR=1 must disable ANSI regardless of terminal state.
    #[test]
    fn ansi_no_color_env_disables_ansi() {
        let _guard = EnvGuard::set("NO_COLOR", "1");
        // Even pretending we have a terminal, NO_COLOR wins.
        assert!(!super::should_use_ansi(true));
    }

    /// Guard: CLICOLOR=0 must disable ANSI.
    #[test]
    fn ansi_clicolor_zero_disables_ansi() {
        let _guard_nc = EnvGuard::remove("NO_COLOR");
        let _guard_fc = EnvGuard::remove("FORCE_COLOR");
        let _guard_cfc = EnvGuard::remove("CLICOLOR_FORCE");
        let _guard = EnvGuard::set("CLICOLOR", "0");
        assert!(!super::should_use_ansi(true), "CLICOLOR=0 must disable ANSI");
    }

    #[test]
    fn env_truthy_boundary_discriminator_input_that_hits_the_boundary_normalized_is_empty_or_normalized_equals_0()
     {
        {
            let _guard = EnvGuard::set("PERL_LSP_TEST_TRUTHY", "   ");
            assert_eq!(
                super::env_truthy("PERL_LSP_TEST_TRUTHY"),
                Some(false),
                "input that hits the boundary: normalized.is_empty() || normalized == \"0\""
            );
        }

        {
            let _guard = EnvGuard::set("PERL_LSP_TEST_TRUTHY", " 0 ");
            assert_eq!(
                super::env_truthy("PERL_LSP_TEST_TRUTHY"),
                Some(false),
                "input that hits the boundary: normalized.is_empty() || normalized == \"0\""
            );
        }
    }

    /// Guard: FORCE_COLOR=1 must enable ANSI even without a terminal.
    #[test]
    fn ansi_force_color_enables_ansi_without_terminal() {
        let _guard_nc = EnvGuard::remove("NO_COLOR");
        let _guard = EnvGuard::set("FORCE_COLOR", "1");
        assert!(
            super::should_use_ansi(false),
            "FORCE_COLOR=1 must enable ANSI even without a terminal"
        );
    }

    /// Guard: TERM=dumb disables ANSI even when stdout/stderr is a terminal.
    #[test]
    fn ansi_term_dumb_disables_ansi() {
        let _guard_nc = EnvGuard::remove("NO_COLOR");
        let _guard_fc = EnvGuard::remove("FORCE_COLOR");
        let _guard_cfc = EnvGuard::remove("CLICOLOR_FORCE");
        let _guard_cc = EnvGuard::remove("CLICOLOR");
        let _guard = EnvGuard::set("TERM", "dumb");
        assert!(!super::should_use_ansi(true), "TERM=dumb must disable ANSI");
    }

    /// Guard: explicit force color still wins when TERM=dumb is present.
    #[test]
    fn ansi_force_color_overrides_term_dumb() {
        let _guard_nc = EnvGuard::remove("NO_COLOR");
        let _guard_cfc = EnvGuard::remove("CLICOLOR_FORCE");
        let _guard_cc = EnvGuard::remove("CLICOLOR");
        let _guard_term = EnvGuard::set("TERM", "dumb");
        let _guard_force = EnvGuard::set("FORCE_COLOR", "1");
        assert!(super::should_use_ansi(false), "FORCE_COLOR=1 must override TERM=dumb");
    }

    /// Guard: is_warp_terminal() must be true when TERM_PROGRAM=WarpTerminal.
    #[test]
    fn ansi_warp_terminal_detection() {
        let _guard = EnvGuard::set("TERM_PROGRAM", "WarpTerminal");
        assert!(super::is_warp_terminal(), "WarpTerminal must be detected");
    }

    /// Guard: TERM_PROGRAM=vscode (a non-Warp terminal) must NOT trigger the
    /// Warp fallback path. VSCode's integrated terminal already reports
    /// is_terminal() correctly, so ANSI support must flow through the
    /// terminal-detection branch rather than the Warp override.
    ///
    /// Regression guard: if `is_warp_terminal()` ever loosened its match
    /// (e.g. any non-empty TERM_PROGRAM → Warp), this test fails — which
    /// would otherwise silently start emitting ANSI in pipelines where
    /// VSCode ran perl-lsp with stderr redirected.
    #[test]
    fn ansi_vscode_does_not_trigger_warp_path() {
        let _guard_nc = EnvGuard::remove("NO_COLOR");
        let _guard_fc = EnvGuard::remove("FORCE_COLOR");
        let _guard_cfc = EnvGuard::remove("CLICOLOR_FORCE");
        let _guard_cc = EnvGuard::remove("CLICOLOR");
        let _guard_term = EnvGuard::remove("TERM");
        let _guard = EnvGuard::set("TERM_PROGRAM", "vscode");

        assert!(
            !super::is_warp_terminal(),
            "TERM_PROGRAM=vscode must not be classified as WarpTerminal"
        );

        // With a real terminal: ANSI enabled via the terminal-detection path.
        assert!(
            super::should_use_ansi(true),
            "TERM_PROGRAM=vscode with is_terminal=true must still enable ANSI"
        );

        // Without a terminal (e.g. vscode's task runner capturing stderr):
        // the Warp fallback must not rescue this case.
        assert!(
            !super::should_use_ansi(false),
            "TERM_PROGRAM=vscode with is_terminal=false must not enable ANSI via the Warp path"
        );
    }

    /// Global lock serializing env-var mutation across parallel tests.
    ///
    /// Env vars are process-global on Unix and Windows, and libtest runs
    /// unit tests on a threadpool by default. Without this lock, a test
    /// that sets NO_COLOR can briefly be observed by a parallel test that
    /// expects NO_COLOR unset, producing flaky failures. The thread-local
    /// depth counter makes the guard reentrant: a single test may create
    /// several `EnvGuard`s (e.g. to scrub multiple env vars) without
    /// deadlocking on itself.
    static ANSI_ENV_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    std::thread_local! {
        static ANSI_ENV_LOCK_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn acquire_ansi_env_lock() -> Option<std::sync::MutexGuard<'static, ()>> {
        ANSI_ENV_LOCK_DEPTH.with(|depth| {
            let current = depth.get();
            depth.set(current + 1);
            if current == 0 {
                Some(
                    ANSI_ENV_LOCK
                        .get_or_init(|| std::sync::Mutex::new(()))
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()),
                )
            } else {
                None
            }
        })
    }

    /// Helper to temporarily set/restore an env var for test isolation.
    ///
    /// Holds the shared `ANSI_ENV_LOCK` for the lifetime of the outermost
    /// guard on this thread; inner guards bump a depth counter and release
    /// the mutex when the outermost drops. This lets a single test freely
    /// create multiple guards without deadlocking, while still serializing
    /// across parallel tests.
    struct EnvGuard {
        key: String,
        previous: Option<String>,
        _lock: Option<std::sync::MutexGuard<'static, ()>>,
    }

    impl EnvGuard {
        #[allow(unsafe_code)]
        fn set(key: &str, value: &str) -> Self {
            let lock = acquire_ansi_env_lock();
            let previous = std::env::var(key).ok();
            // SAFETY: test-only env var manipulation, serialized by ANSI_ENV_LOCK;
            // restored in Drop.
            unsafe { std::env::set_var(key, value) };
            EnvGuard { key: key.to_string(), previous, _lock: lock }
        }

        #[allow(unsafe_code)]
        fn remove(key: &str) -> Self {
            let lock = acquire_ansi_env_lock();
            let previous = std::env::var(key).ok();
            // SAFETY: test-only env var manipulation, serialized by ANSI_ENV_LOCK;
            // restored in Drop.
            unsafe { std::env::remove_var(key) };
            EnvGuard { key: key.to_string(), previous, _lock: lock }
        }
    }

    impl Drop for EnvGuard {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            match &self.previous {
                // SAFETY: restoring the previous value while still holding
                // the ANSI_ENV_LOCK mutex (via the outermost guard on this thread).
                Some(v) => unsafe { std::env::set_var(&self.key, v) },
                None => unsafe { std::env::remove_var(&self.key) },
            }
            ANSI_ENV_LOCK_DEPTH.with(|depth| {
                let current = depth.get();
                depth.set(current.saturating_sub(1));
            });
        }
    }

    #[test]
    fn startup_banner_socket_transport_derived_from_transport_mode() {
        // Verify that format_startup_banner reads the is_socket flag, not an env var.
        // Socket transport must show "socket"; stdio must show "stdio".
        let socket_banner = super::format_startup_banner(
            "0.12.0",
            super::FeatureProfile::current(),
            super::TransportMode::Socket { port: 9257 }.is_socket(),
        );
        assert!(
            socket_banner.contains("socket"),
            "socket transport must appear in banner: {socket_banner}"
        );
        assert!(
            !socket_banner.contains("stdio"),
            "socket banner must not show stdio: {socket_banner}"
        );

        let stdio_banner = super::format_startup_banner(
            "0.12.0",
            super::FeatureProfile::current(),
            super::TransportMode::Stdio.is_socket(),
        );
        assert!(
            stdio_banner.contains("stdio"),
            "stdio transport must appear in banner: {stdio_banner}"
        );
        assert!(
            !stdio_banner.contains("socket"),
            "stdio banner must not show socket: {stdio_banner}"
        );
    }

    // ── runtime tuning CLI surface (PR 1) ────────────────────────────

    struct RuntimeTuningEnvGuards {
        _diagnostic_mode: EnvGuard,
        _diagnostic_debounce_ms: EnvGuard,
        _eager_workspace_indexing: EnvGuard,
        _file_watchers: EnvGuard,
        // Keep the first guard last so the shared env lock is released after
        // the other runtime-tuning vars are restored.
        _e2e: EnvGuard,
    }

    /// Scrub every env var consulted by `RuntimeTuning::from_env` so the
    /// parse_args tests below see compiled defaults, not whatever the
    /// runner happened to export.
    fn scrub_runtime_tuning_env() -> RuntimeTuningEnvGuards {
        let e2e = EnvGuard::remove("PERL_LSP_E2E");
        RuntimeTuningEnvGuards {
            _diagnostic_mode: EnvGuard::remove("PERL_LSP_DIAGNOSTIC_MODE"),
            _diagnostic_debounce_ms: EnvGuard::remove("PERL_LSP_DIAGNOSTIC_DEBOUNCE_MS"),
            _eager_workspace_indexing: EnvGuard::remove("PERL_LSP_EAGER_WORKSPACE_INDEXING"),
            _file_watchers: EnvGuard::remove("PERL_LSP_FILE_WATCHERS"),
            _e2e: e2e,
        }
    }

    #[test]
    fn parse_defaults_apply_normal_runtime_tuning() {
        let _guards = scrub_runtime_tuning_env();
        let plan = must(parse_args(["perl-lsp"]));
        assert_eq!(plan.config.runtime_tuning, RuntimeTuning::normal_defaults());
    }

    #[test]
    fn parse_runtime_mode_e2e_sets_e2e_defaults() {
        let _guards = scrub_runtime_tuning_env();
        let plan = must(parse_args(["perl-lsp", "--runtime-mode", "e2e"]));
        assert_eq!(plan.config.runtime_tuning, RuntimeTuning::e2e_defaults());
    }

    #[test]
    fn parse_diagnostic_debounce_zero_flag() {
        let _guards = scrub_runtime_tuning_env();
        let plan = must(parse_args(["perl-lsp", "--diagnostic-debounce-ms", "0"]));
        assert_eq!(plan.config.runtime_tuning.diagnostic_debounce_ms, 0);
        assert!(plan.config.runtime_tuning.diagnostic_debounce_is_immediate());
    }

    #[test]
    fn parse_diagnostic_mode_syntax_only_flag() {
        let _guards = scrub_runtime_tuning_env();
        let plan = must(parse_args(["perl-lsp", "--diagnostic-mode", "syntax-only"]));
        assert_eq!(plan.config.runtime_tuning.diagnostic_mode, DiagnosticMode::SyntaxOnly);
        // Outside of --runtime-mode e2e, the other dials stay at normal defaults.
        assert_eq!(plan.config.runtime_tuning.runtime_mode, RuntimeMode::Normal);
        assert!(plan.config.runtime_tuning.eager_workspace_indexing);
    }

    #[test]
    fn parse_combined_runtime_e2e_with_overrides() {
        let _guards = scrub_runtime_tuning_env();
        let plan = must(parse_args([
            "perl-lsp",
            "--runtime-mode",
            "e2e",
            "--diagnostic-debounce-ms",
            "5",
            "--diagnostic-mode",
            "normal",
        ]));
        assert_eq!(plan.config.runtime_tuning.runtime_mode, RuntimeMode::E2e);
        // CLI wins over e2e default.
        assert_eq!(plan.config.runtime_tuning.diagnostic_mode, DiagnosticMode::Normal);
        assert_eq!(plan.config.runtime_tuning.diagnostic_debounce_ms, 5);
        // Other e2e defaults survive.
        assert!(!plan.config.runtime_tuning.eager_workspace_indexing);
        assert!(!plan.config.runtime_tuning.file_watchers);
    }

    #[test]
    fn parse_invalid_runtime_mode_errors() -> Result<(), String> {
        let _guards = scrub_runtime_tuning_env();
        let err = parse_args(["perl-lsp", "--runtime-mode", "warp"])
            .err()
            .ok_or("invalid runtime mode must be rejected".to_string())?;
        let msg = format!("{err}");
        assert!(msg.contains("Invalid runtime mode"), "saw: {msg}");
        Ok(())
    }

    #[test]
    fn parse_invalid_diagnostic_mode_errors() -> Result<(), String> {
        let _guards = scrub_runtime_tuning_env();
        let err = parse_args(["perl-lsp", "--diagnostic-mode", "loud"])
            .err()
            .ok_or("invalid diagnostic mode must be rejected".to_string())?;
        let msg = format!("{err}");
        assert!(msg.contains("Invalid diagnostic mode"), "saw: {msg}");
        Ok(())
    }

    #[test]
    fn env_e2e_propagates_through_parse_args() {
        let _scrub = scrub_runtime_tuning_env();
        let _enable = EnvGuard::set("PERL_LSP_E2E", "1");
        let plan = must(parse_args(["perl-lsp"]));
        assert_eq!(plan.config.runtime_tuning, RuntimeTuning::e2e_defaults());
    }

    #[test]
    fn cli_overrides_env_when_both_present() {
        let _scrub = scrub_runtime_tuning_env();
        let _enable = EnvGuard::set("PERL_LSP_DIAGNOSTIC_DEBOUNCE_MS", "1000");
        let plan = must(parse_args(["perl-lsp", "--diagnostic-debounce-ms", "0"]));
        assert_eq!(plan.config.runtime_tuning.diagnostic_debounce_ms, 0);
    }

    #[test]
    fn help_mentions_runtime_tuning_flags() {
        let text = super::help_text();
        assert!(text.contains("--runtime-mode"));
        assert!(text.contains("--diagnostic-mode"));
        assert!(text.contains("--diagnostic-debounce-ms"));
        assert!(text.contains("PERL_LSP_E2E"));
    }
}
