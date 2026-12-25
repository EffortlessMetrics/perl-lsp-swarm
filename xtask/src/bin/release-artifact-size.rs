//! Topology-derived executable budget check for the v0.18 release artifact set.
//!
//! This activates the existing `release_artifact_size` measurement modules as
//! a normal binary while preserving the older safe-ICF comparison example.
//! The `budget` command is deliberately a local/check receipt: release
//! eligibility still requires the strip, capability-manifest, exact handoff,
//! installed, and publication joins owned by #19435/#19436/#19438.

#![allow(clippy::print_stderr, clippy::print_stdout)]

use clap::{Args, Parser, Subcommand};
use color_eyre::eyre::{Context, Result, bail, eyre};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};

#[path = "release_artifact_size/executable.rs"]
mod executable;
#[path = "../release_topology_json.rs"]
mod release_topology_json;
use executable::ExecutableIdentity;
use policy::ENGINEERING_CAP_BYTES;

// The pre-existing modules also support the broader safe-ICF comparison
// example. This binary consumes only their shared identity/path substrate.
#[allow(dead_code)]
#[path = "release_artifact_size/measure.rs"]
mod measure;
#[allow(dead_code)]
#[path = "release_artifact_size/model.rs"]
mod model;
#[path = "release_artifact_size/policy.rs"]
mod policy;

pub(crate) use policy::{BINARY_NAMES, GOVERNED_TARGETS, REPOSITORY, SAFE_ICF_RUSTFLAGS};

const CHECK_NAME: &str = "release-executable-budget";
const SCHEMA_VERSION: &str = "release_executable_budget.v2";
const CLAIM_BOUNDARY: &str = concat!(
    "Local files only. For the first v0.18 RC, compressed archive sizes are for measurement only. ",
    "The engineering guard applies to each executable. Matching selected archive members does ",
    "not prove the full package, VSIX contents, ABI, strip, capability, build provenance, ",
    "installation or publication eligibility."
);
const KNOWN_NON_EXECUTABLE_MEMBERS: &[&str] =
    &["README.md", "LICENSE-APACHE", "LICENSE-MIT", "SHA256SUMS.txt"];

#[derive(Debug, Parser)]
#[command(name = "release-artifact-size")]
#[command(about = "Observe local release artifact sizes without certifying release eligibility")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Measure a v1 target. First v0.18 RC archive sizes are reported without a hard limit.
    Budget(BudgetArgs),
}

#[derive(Debug, Clone, Args)]
struct BudgetArgs {
    /// Exact release_topology.v1 JSON supplying target/member identity.
    #[arg(long)]
    topology: PathBuf,

    /// Rust target triple selected from the topology.
    #[arg(long)]
    target: String,

    /// Directory containing the exact post-build executable members.
    #[arg(long)]
    artifact_dir: PathBuf,

    /// Exact release-core capability manifest consumed by the candidate.
    /// Its digest is recorded as an input slot; #19437 owns semantic validation
    /// and #19438 owns the release-eligibility join.
    #[arg(long)]
    capability_manifest: Option<PathBuf>,

    /// Optional download. Its native members must match the measured executables byte for byte.
    #[arg(long)]
    archive: Option<PathBuf>,

    /// Optional VSIX named by the same topology.
    #[arg(long)]
    vsix: Option<PathBuf>,

    /// Legacy caller-supplied number. Recorded as a limitation, never cap authority.
    #[arg(long)]
    hard_cap_bytes: Option<u64>,

    /// JSON receipt output path.
    #[arg(long)]
    json: PathBuf,
}

#[derive(Debug, Deserialize)]
struct ReleaseTopology {
    release: String,
    frozen_product_sha: String,
    prepared_swarm_sha: Option<String>,
    workspace_version: String,
    archive_count: usize,
    binary_targets: Vec<TopologyTarget>,
    vsix: Vsix,
    sources: SourceInputs,
}

#[derive(Debug, Deserialize)]
struct SourceInputs {
    // Decode the bound key directly so duplicate lock entries fail closed.
    #[serde(rename = "Cargo.lock")]
    lock: Option<SourceInput>,
}

#[derive(Debug, Deserialize)]
struct SourceInput {
    path: String,
    sha256: String,
}

#[derive(Debug, Deserialize)]
struct Vsix {
    version: String,
    asset_name: String,
    bundled_targets: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct TopologyTarget {
    target: String,
    os: String,
    architecture: String,
    libc: Option<String>,
    archive_name: String,
    required_members: Vec<String>,
}

impl ReleaseTopology {
    fn parse(bytes: &[u8]) -> Result<Self> {
        // Apply #6067's schema and its exact numeric admission. Decode the
        // selected fields from the same bytes so duplicate keys cannot be lost
        // by first converting the input to a serde_json::Value.
        let value = release_topology_json::load_topology_json(bytes)?;
        let schema =
            serde_json::from_str(include_str!("../../../schemas/release_topology.v1.schema.json"))?;
        let errors = xtask::schema_apply::validate_payload_against_schema(
            &schema,
            "release_topology.v1",
            &value,
            "topology",
        )?;
        if let Some(error) = errors.first() {
            bail!("{error}");
        }
        let topology: Self = serde_json::from_slice(bytes)?;
        if topology.archive_count != topology.binary_targets.len() {
            bail!("archive_count does not match the topology target count");
        }
        if topology.prepared_swarm_sha.as_ref() == Some(&topology.frozen_product_sha) {
            bail!("prepared_swarm_sha must differ from frozen_product_sha");
        }
        // A native archive must not double as the universal VSIX, even if
        // the supplied v1 document gives both roles the same name.
        if topology.vsix.version != topology.release
            || topology.vsix.asset_name != format!("perl-lsp-rs-{}.vsix", topology.release)
            || !topology.vsix.bundled_targets.is_empty()
        {
            bail!("inconsistent universal VSIX identity");
        }
        Ok(topology)
    }

    fn select(&self, target: &str) -> Result<&TopologyTarget> {
        let mut rows = self.binary_targets.iter().filter(|row| row.target == target);
        let row = rows.next().ok_or_else(|| eyre!("missing topology target {target}"))?;
        if rows.next().is_some() {
            bail!("duplicate topology target {target}");
        }
        Ok(row)
    }

    fn source_matches(
        &self,
        subject: &model::SubjectIdentity,
        limitations: &mut Vec<String>,
    ) -> bool {
        let (field, expected) = match &self.prepared_swarm_sha {
            Some(prepared) => ("prepared_swarm_sha", prepared),
            None => ("frozen_product_sha", &self.frozen_product_sha),
        };
        let same_sha = measure::is_full_git_sha(&subject.git_sha) && expected == &subject.git_sha;
        if !same_sha {
            limitations.push(format!(
                "topology {field} {expected} does not match current source {}",
                subject.git_sha
            ));
        }
        let same_version = subject.workspace_version != "unknown"
            && self.workspace_version == self.release
            && self.workspace_version == subject.workspace_version;
        if !same_version {
            limitations.push(format!(
                "topology workspace_version {} does not establish workspace version {}",
                self.workspace_version, subject.workspace_version
            ));
        }
        let same_lock = self.sources.lock.as_ref().is_some_and(|source| {
            source.path == "Cargo.lock" && source.sha256 == subject.cargo_lock_sha256
        });
        if !same_lock {
            limitations.push("topology Cargo.lock does not match the checkout".to_string());
        }
        same_sha && same_version && same_lock
    }
}

impl TopologyTarget {
    // The topology selects targets. This decoder only recognizes the target
    // families whose executable kind and architecture this reader can verify.
    fn expected_image(&self, release: &str) -> Result<ExecutableIdentity> {
        let Some((cpu, family)) = self.target.split_once('-') else {
            bail!("invalid release target")
        };
        let architecture = match cpu {
            "x86_64" => "x86_64",
            "aarch64" => "aarch64",
            _ => bail!("unsupported architecture {cpu}"),
        };
        let (os, libc, format, suffix) = match family {
            "unknown-linux-gnu" => ("linux", Some("gnu"), "elf", ".tar.gz"),
            "unknown-linux-musl" => ("linux", Some("musl"), "elf", ".tar.gz"),
            "apple-darwin" => ("macos", None, "mach-o", ".tar.gz"),
            "pc-windows-msvc" => ("windows", None, "pe", ".zip"),
            _ => bail!("unsupported target family {family}"),
        };
        if self.os != os
            || self.architecture != architecture
            || self.libc.as_deref() != libc
            || self.archive_name != format!("perllsp-{release}-{}{suffix}", self.target)
        {
            bail!("inconsistent platform or archive name for {}", self.target);
        }
        Ok(ExecutableIdentity { format, architecture })
    }

    fn executable_members(&self) -> Result<Vec<&str>> {
        let mut seen = BTreeSet::new();
        let mut executables = Vec::new();
        for member in &self.required_members {
            if member.is_empty()
                || member.ends_with('.')
                || !member
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
                || !seen.insert(member.to_ascii_lowercase())
            {
                bail!("invalid or duplicate topology member {member:?}");
            }
            if !KNOWN_NON_EXECUTABLE_MEMBERS.contains(&member.as_str()) {
                executables.push(member.as_str());
            }
        }
        let suffix = if self.os == "windows" { ".exe" } else { "" };
        for name in BINARY_NAMES {
            let required = format!("{name}{suffix}");
            if !executables.contains(&required.as_str()) {
                bail!("missing required executable {required} in topology");
            }
        }
        Ok(executables)
    }
}

// This local mode has no release pass or hard-failure transition. In
// particular, neither the engineering guard nor a caller override is one.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum BudgetState {
    NotProven,
    InstrumentFailed,
}

#[derive(Debug, Serialize)]
struct Receipt<'a> {
    check: &'static str,
    schema_version: &'static str,
    state: BudgetState,
    claim_boundary: &'static str,
    engineering_cap_bytes: u64,
    hard_cap_bytes: Option<u64>,
    topology: TopologyEvidence<'a>,
    capability_manifest: Option<FileIdentity>,
    archive: Option<FileIdentity>,
    vsix: Option<FileIdentity>,
    subject: model::SubjectIdentity,
    artifacts: BTreeMap<&'a str, ArtifactEvidence<'a>>,
    total_executable_bytes: Option<u64>,
    limitations: Vec<String>,
}

#[derive(Debug, Serialize)]
struct TopologyEvidence<'a> {
    #[serde(flatten)]
    file: FileIdentity,
    schema: u64,
    frozen_product_sha: &'a str,
    prepared_swarm_sha: Option<&'a str>,
    workspace_version: &'a str,
    source_matches: bool,
    target: &'a str,
    required_members: &'a [String],
    executable_members: Vec<&'a str>,
}

#[derive(Debug, Serialize)]
struct FileIdentity {
    path: String,
    bytes: u64,
    sha256: String,
}

#[derive(Debug, Serialize)]
struct ArtifactEvidence<'a> {
    member: &'a str,
    path: String,
    bytes: Option<u64>,
    sha256: Option<String>,
    executable_identity: Option<ExecutableIdentity>,
    format_architecture_matches: bool,
    within_engineering_cap: Option<bool>,
    within_hard_cap: Option<bool>,
    state: BudgetState,
}

fn main() -> Result<()> {
    color_eyre::install()?;
    match Cli::parse().command {
        Command::Budget(args) => run_budget(args),
    }
}

fn read_input(path: &Path) -> io::Result<Vec<u8>> {
    let before = fs::symlink_metadata(path)?;
    if !before.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular, non-link file",
        ));
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?.take(before.len().saturating_add(1)).read_to_end(&mut bytes)?;
    verify_snapshot(path, &before, &bytes)?;
    Ok(bytes)
}

// A concurrent in-place rewrite can produce a buffer that never existed on disk.
// Reopen the path and compare every byte, even on filesystems with coarse timestamps.
fn verify_snapshot(path: &Path, before: &fs::Metadata, bytes: &[u8]) -> io::Result<()> {
    let changed = || io::Error::new(io::ErrorKind::InvalidData, "input changed during measurement");
    let check_path = || -> io::Result<()> {
        let now = fs::symlink_metadata(path)?;
        if !now.is_file() || now.len() != before.len() || now.modified()? != before.modified()? {
            return Err(changed());
        }
        Ok(())
    };
    if bytes.len() as u64 != before.len() {
        return Err(changed());
    }
    check_path()?;
    let mut file = fs::File::open(path)?;
    let mut block = [0; 8192];
    for expected in bytes.chunks(block.len()) {
        let actual = &mut block[..expected.len()];
        file.read_exact(actual)?;
        if actual != expected {
            return Err(changed());
        }
    }
    if file.read(&mut block[..1])? != 0 {
        return Err(changed());
    }
    check_path()
}

fn file_identity(root: &Path, path: &Path, bytes: &[u8]) -> FileIdentity {
    FileIdentity {
        path: measure::display_path(root, path),
        bytes: bytes.len() as u64,
        sha256: measure::hex_lower(&Sha256::digest(bytes)),
    }
}

fn unavailable(error: &io::Error) -> BudgetState {
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::InvalidInput => BudgetState::NotProven,
        _ => BudgetState::InstrumentFailed,
    }
}

fn observe_member<'a>(
    root: &Path,
    directory: &Path,
    member: &'a str,
    expected: ExecutableIdentity,
    limitations: &mut Vec<String>,
) -> ArtifactEvidence<'a> {
    let path = directory.join(member);
    let mut row = ArtifactEvidence {
        member,
        path: measure::display_path(root, &path),
        bytes: None,
        sha256: None,
        executable_identity: None,
        format_architecture_matches: false,
        within_engineering_cap: None,
        within_hard_cap: None,
        state: BudgetState::NotProven,
    };
    match read_input(&path) {
        Ok(bytes) => {
            let evidence = file_identity(root, &path, &bytes);
            row.bytes = Some(evidence.bytes);
            row.sha256 = Some(evidence.sha256);
            row.executable_identity = executable::detect(&bytes);
            row.format_architecture_matches = row.executable_identity == Some(expected);
            if row.format_architecture_matches {
                row.within_engineering_cap = Some(evidence.bytes <= ENGINEERING_CAP_BYTES);
            } else {
                limitations.push(format!(
                    "required executable {member} is not a matching executable image"
                ));
            }
        }
        Err(error) => {
            row.state = unavailable(&error);
            limitations.push(format!("required executable {member} unavailable: {error}"));
        }
    }
    row
}

#[derive(Default)]
struct Observations {
    limitations: Vec<String>,
    instrument_failed: bool,
}

impl Observations {
    fn optional(
        &mut self,
        root: &Path,
        label: &str,
        path: Option<&Path>,
        accepts: impl FnOnce(&Path, &[u8]) -> bool,
    ) -> Option<FileIdentity> {
        let Some(path) = path else {
            self.limitations.push(format!("{label} not supplied"));
            return None;
        };
        match read_input(path) {
            Ok(bytes) if accepts(path, &bytes) => Some(file_identity(root, path, &bytes)),
            Ok(_) => {
                self.limitations.push(format!(
                    "{label} has an invalid file name, format or member identity: {}",
                    path.display()
                ));
                None
            }
            Err(error) => {
                self.instrument_failed |= unavailable(&error) == BudgetState::InstrumentFailed;
                self.limitations
                    .push(format!("{label} unavailable at {}: {error}", path.display()));
                None
            }
        }
    }
}

fn read_zip_members(
    bytes: &[u8],
    parent: &str,
    members: &[&str],
) -> Result<BTreeMap<String, model::EmbeddedArtifact>> {
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes))?;
    let mut embedded = BTreeMap::new();
    for &name in members {
        // Ordinary by_name can silently pick the last of two identically
        // named files. Also require the local and central headers to agree.
        let options = zip::read::ZipReadOptions::default().enforce_header_consistency(true);
        let entry = zip.by_name_with_options(&format!("{parent}/{name}"), options)?;
        if !entry.is_file() {
            bail!("expected a regular ZIP member {name}");
        }
        let declared = entry.size();
        embedded.insert(name.to_owned(), measure::read_member(entry, declared)?);
    }
    Ok(embedded)
}

fn archive_binaries(
    path: &Path,
    bytes: &[u8],
    expected: &str,
    members: &[&str],
) -> Result<BTreeMap<String, model::EmbeddedArtifact>> {
    if path.file_name().and_then(|name| name.to_str()) != Some(expected) {
        bail!("wrong archive name");
    }
    if let Some(parent) = expected.strip_suffix(".tar.gz") {
        return measure::read_tar_binaries(bytes, members, Some(parent));
    }
    let parent = expected.strip_suffix(".zip").ok_or_else(|| eyre!("unsupported archive"))?;
    read_zip_members(bytes, parent, members)
}

fn run_budget(args: BudgetArgs) -> Result<()> {
    let root = measure::project_root()?;
    let resolve = |path: &Path| measure::resolve_path(&root, path);
    let path = resolve(&args.topology);
    let bytes =
        read_input(&path).with_context(|| format!("reading topology {}", path.display()))?;
    let topology = ReleaseTopology::parse(&bytes)?;
    let target = topology.select(&args.target)?;
    let expected = target.expected_image(&topology.release)?;
    let members = target.executable_members()?;
    let directory = resolve(&args.artifact_dir);
    let out = resolve(&args.json);
    let capability = args.capability_manifest.as_deref().map(resolve);
    let archive = args.archive.as_deref().map(resolve);
    let vsix = args.vsix.as_deref().map(resolve);

    let mut protected: Vec<_> =
        target.required_members.iter().map(|name| directory.join(name)).collect();
    protected.extend(
        [
            "Cargo.toml",
            "xtask/Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            "schemas/release_topology.v1.schema.json",
        ]
        .map(|name| root.join(name)),
    );
    let mut inputs: Vec<&Path> = protected.iter().map(PathBuf::as_path).collect();
    inputs.push(&path);
    inputs
        .extend([capability.as_deref(), archive.as_deref(), vsix.as_deref()].into_iter().flatten());
    xtask::file_identity::ensure_distinct_output(&out, &inputs)?;

    let mut obs = Observations::default();
    if let Some(claimed) = args.hard_cap_bytes {
        obs.limitations
            .push(format!("caller-supplied --hard-cap-bytes {claimed} is not cap authority"));
    }
    let mut subject = measure::subject_identity(&root, &args.target, "", "", &mut obs.limitations)?;
    // The comparison instrument knows its build profile. A supplied directory
    // cannot establish that provenance for this local measurement.
    subject.profile = "unknown";
    let source_matches =
        topology.source_matches(&subject, &mut obs.limitations) && subject.tree_clean;
    let capability_manifest =
        obs.optional(&root, "capability manifest", capability.as_deref(), |_, data| {
            serde_json::from_slice::<serde_json::Value>(data)
                .is_ok_and(|document| document.as_object().is_some_and(|object| !object.is_empty()))
        });
    let vsix = obs.optional(&root, "vsix", vsix.as_deref(), |path, bytes| {
        path.file_name().and_then(|name| name.to_str()) == Some(&topology.vsix.asset_name)
            && read_zip_members(bytes, "extension", &["package.json"]).is_ok()
    });

    let mut artifacts = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut total = Some(0_u64);
    for &name in &members {
        let row = observe_member(&root, &directory, name, expected, &mut obs.limitations);
        obs.instrument_failed |= row.state == BudgetState::InstrumentFailed;
        if !row.format_architecture_matches {
            total = None;
        } else if !seen.insert(row.sha256.clone()) {
            obs.limitations.push(format!("duplicate executable bytes for {name}"));
            total = None;
        } else if let (Some(sum), Some(bytes)) = (total, row.bytes) {
            total = Some(sum.checked_add(bytes).ok_or_else(|| eyre!("native size overflow"))?);
        }
        artifacts.insert(name, row);
    }
    // A local total can still be useful when a download contains a different build.
    // Never attach that archive to the measured pair, even when the lengths agree.
    let archive = obs.optional(&root, "archive", archive.as_deref(), |path, bytes| {
        archive_binaries(path, bytes, &target.archive_name, &members).is_ok_and(|stored| {
            artifacts.iter().all(|(name, row)| {
                stored.get(*name).is_some_and(|file| {
                    row.format_architecture_matches
                        && row.bytes == Some(file.bytes)
                        && row.sha256.as_ref() == Some(&file.sha256)
                })
            })
        })
    });
    obs.limitations.sort();
    obs.limitations.dedup();
    let state =
        if obs.instrument_failed { BudgetState::InstrumentFailed } else { BudgetState::NotProven };
    let receipt = Receipt {
        check: CHECK_NAME,
        schema_version: SCHEMA_VERSION,
        claim_boundary: CLAIM_BOUNDARY,
        state,
        engineering_cap_bytes: ENGINEERING_CAP_BYTES,
        hard_cap_bytes: None,
        topology: TopologyEvidence {
            file: file_identity(&root, &path, &bytes),
            schema: 1,
            frozen_product_sha: &topology.frozen_product_sha,
            prepared_swarm_sha: topology.prepared_swarm_sha.as_deref(),
            workspace_version: &topology.workspace_version,
            source_matches,
            target: &target.target,
            required_members: &target.required_members,
            executable_members: members,
        },
        capability_manifest,
        archive,
        vsix,
        subject,
        artifacts,
        total_executable_bytes: total,
        limitations: obs.limitations,
    };
    let mut encoded = serde_json::to_vec_pretty(&receipt)?;
    encoded.push(b'\n');
    xtask::file_identity::ensure_distinct_output(&out, &inputs)?;
    xtask::durable_publish::publish_atomically(&out, &encoded).map_err(|error| eyre!("{error}"))?;
    bail!("release executable budget is {state:?}; see {}", out.display())
}

#[cfg(test)]
#[path = "release_artifact_size/budget_tests.rs"]
mod budget_tests;
