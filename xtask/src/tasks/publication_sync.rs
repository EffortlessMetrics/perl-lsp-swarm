//! `cargo xtask publication-sync project` — deterministic producer for the
//! projected publication tree `P`.
//!
//! Takes immutable publication base `R`, prepared swarm source `S`,
//! blocker-free reconciliation evidence, and a reviewed projection manifest.
//! Starts from the complete tree of `S`, applies only manifest-owned
//! changes, and builds the core join `J0` and PR head `J` with one fixed
//! commit identity. Generation is repeated internally; any difference
//! between the two runs, any unlisted `S`→`P` difference, stale input, or
//! mismatched identity fails closed. No ref, branch, tag, or working tree
//! is mutated: all construction uses Git plumbing with a temporary index.

use color_eyre::eyre::{Context, Result, eyre};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use xtask::git_ancestry::{is_ancestor, is_ancestor_verdict};

const INPUT_SCHEMA_VERSION: &str = "publication_sync_input.v1";
const DEFAULT_PACKET_SCHEMA_VERSION: &str = "v0.18_publication_sync.v2";
const DEFAULT_LEDGER_SCHEMA_VERSION: &str = "v0.18_reconciliation.v1";
const DEFAULT_MANIFEST_SCHEMA_VERSION: &str = "v0.18_publication_sync_manifest.v1";
const CONTROL_DIR: &str = ".github/publication-sync/";
const REQUIRED_INVARIANT_IDS: [&str; 5] =
    ["destination-context", "version", "topology", "artifact-reachability", "effective-identity"];

/// Arguments for the deterministic projection producer.
pub struct ProjectConfig {
    /// Exact publication base commit-ish (`R`).
    pub base: String,
    /// Exact prepared swarm commit-ish (`S`).
    pub source: String,
    /// Reviewed input projection manifest (JSON).
    pub manifest: PathBuf,
    /// Blocker-free reconciliation ledger; its canonical bytes are
    /// committed as `.github/publication-sync/reconciliation-ledger.json`.
    pub ledger: PathBuf,
    /// Reviewed commit message file used for both `J0` and `J`.
    pub message_file: PathBuf,
    /// Output directory for packet, committed manifest, ledger, receipt.
    pub out_dir: PathBuf,
    /// Fixed author/committer name for `J0`/`J`.
    pub author_name: String,
    /// Fixed author/committer email for `J0`/`J`.
    pub author_email: String,
    /// Fixed author/committer timestamp (Unix seconds, UTC).
    pub timestamp: i64,
    /// Repository to run against; defaults to the process working directory.
    pub working_directory: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InputManifest {
    schema_version: String,
    release: String,
    #[serde(default)]
    packet_schema_version: Option<String>,
    #[serde(default)]
    ledger_schema_version: Option<String>,
    #[serde(default)]
    manifest_schema_version: Option<String>,
    #[serde(default)]
    translations: Vec<Translation>,
    #[serde(default)]
    exclusions: Vec<String>,
    required_invariants: Vec<Invariant>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Translation {
    from: String,
    to: String,
    #[serde(default)]
    content: ContentSource,
    /// Optional sha256 (hex, unprefixed) of the blob at `from` in `S`;
    /// when present, a stale `S` fails closed.
    #[serde(default)]
    source_sha256: Option<String>,
    /// Optional sha256 (hex, unprefixed) of the resulting blob at `to`;
    /// when present, unexpected content fails closed.
    #[serde(default)]
    expected_sha256: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ContentSource {
    /// Carry the blob (and mode) found at `from` in `S`.
    Swarm,
    /// Take the blob at `path` (default: `to`) from `R`.
    Release { path: Option<String> },
    /// Take an existing blob object by id.
    Blob { sha: String },
    /// Use literal UTF-8 text as the new blob.
    Inline { text: String },
}

impl Default for ContentSource {
    fn default() -> Self {
        Self::Swarm
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Invariant {
    id: String,
    status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    evidence: Option<String>,
}

#[derive(Debug, Serialize)]
struct CommittedManifest {
    schema_version: String,
    release: String,
    translations: Vec<CommittedTranslation>,
    exclusions: Vec<String>,
    required_invariants: Vec<Invariant>,
}

#[derive(Debug, Serialize)]
struct CommittedTranslation {
    from: String,
    to: String,
}

#[derive(Debug, Serialize)]
struct Packet {
    schema_version: String,
    release: String,
    release_base_sha: String,
    prepared_swarm_sha: String,
    sync_join_sha: String,
    expected_join_parents: Vec<String>,
    reconciliation_digest: String,
    publication_sync_manifest_digest: String,
    expected_projected_tree: String,
    published_channels: Vec<String>,
    release_cut: bool,
}

#[derive(Debug, Serialize)]
struct Receipt {
    schema_version: String,
    release: String,
    release_base_sha: String,
    prepared_swarm_sha: String,
    expected_projected_tree: String,
    core_sync_join_sha: String,
    pr_head_join_sha: String,
    reconciliation_digest: String,
    publication_sync_manifest_digest: String,
    listed_paths: Vec<String>,
    published_channels: Vec<String>,
    release_cut: bool,
    deterministic_double_generation: bool,
}

struct Generation {
    projected_tree: String,
    core_join: String,
    pr_head: String,
    packet_bytes: Vec<u8>,
    manifest_bytes: Vec<u8>,
    ledger_bytes: Vec<u8>,
    listed_paths: Vec<String>,
}

/// Produce `P`, `J0`, and `J` deterministically and write the packet,
/// committed manifest, ledger, and receipt into `out_dir`.
pub fn project(config: ProjectConfig) -> Result<()> {
    let repo = config.working_directory.clone().unwrap_or_else(|| PathBuf::from("."));
    let base = resolve_commit(&repo, &config.base, "base (R)")?;
    let source = resolve_commit(&repo, &config.source, "source (S)")?;
    if base == source {
        return Err(eyre!("base (R) and source (S) must differ"));
    }
    let manifest_raw = fs::read(&config.manifest)
        .with_context(|| format!("reading input manifest {}", config.manifest.display()))?;
    let input: InputManifest =
        serde_json::from_slice(&manifest_raw).context("parsing input projection manifest")?;
    validate_input(&input)?;
    let ledger_raw = fs::read(&config.ledger)
        .with_context(|| format!("reading reconciliation ledger {}", config.ledger.display()))?;
    let ledger_bytes = canonical_ledger(&repo, &ledger_raw, &input, &base, &source)?;
    let message = fs::read(&config.message_file)
        .with_context(|| format!("reading message file {}", config.message_file.display()))?;
    if message.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Err(eyre!("commit message file must not be empty"));
    }

    let first = generate(&repo, &config, &input, &base, &source, &ledger_bytes, &message)?;
    let second = generate(&repo, &config, &input, &base, &source, &ledger_bytes, &message)?;
    if first.projected_tree != second.projected_tree
        || first.core_join != second.core_join
        || first.pr_head != second.pr_head
        || first.packet_bytes != second.packet_bytes
        || first.manifest_bytes != second.manifest_bytes
    {
        return Err(eyre!("projection is not deterministic: repeated generation differed"));
    }
    verify_against_contract(&repo, &base, &source, &first)?;

    for name in ["packet.yaml", "projection-manifest.json", "reconciliation-ledger.json"] {
        if config.out_dir.join(name).exists() {
            return Err(eyre!(
                "refusing to overwrite existing {} in {}",
                name,
                config.out_dir.display()
            ));
        }
    }
    fs::create_dir_all(&config.out_dir)
        .with_context(|| format!("creating output directory {}", config.out_dir.display()))?;
    fs::write(config.out_dir.join("packet.yaml"), &first.packet_bytes)?;
    fs::write(config.out_dir.join("projection-manifest.json"), &first.manifest_bytes)?;
    fs::write(config.out_dir.join("reconciliation-ledger.json"), &first.ledger_bytes)?;
    let receipt = Receipt {
        schema_version: "publication_sync_producer_receipt.v1".to_string(),
        release: input.release.clone(),
        release_base_sha: base,
        prepared_swarm_sha: source,
        expected_projected_tree: first.projected_tree.clone(),
        core_sync_join_sha: first.core_join.clone(),
        pr_head_join_sha: first.pr_head.clone(),
        reconciliation_digest: sha256_prefixed(&first.ledger_bytes),
        publication_sync_manifest_digest: sha256_prefixed(&first.manifest_bytes),
        listed_paths: first.listed_paths.clone(),
        published_channels: Vec::new(),
        release_cut: false,
        deterministic_double_generation: true,
    };
    let receipt_bytes = canonical_json(&serde_json::to_value(&receipt)?)?;
    fs::write(config.out_dir.join("projection-receipt.json"), receipt_bytes)?;
    println!(
        "publication-sync: P={} J0={} J={}",
        first.projected_tree, first.core_join, first.pr_head
    );
    Ok(())
}

fn validate_input(input: &InputManifest) -> Result<()> {
    if input.schema_version != INPUT_SCHEMA_VERSION {
        return Err(eyre!(
            "input manifest schema_version must be {INPUT_SCHEMA_VERSION}, got {}",
            input.schema_version
        ));
    }
    if input.release.trim().is_empty() {
        return Err(eyre!("input manifest release must not be empty"));
    }
    let mut listed = BTreeSet::new();
    let mut froms = BTreeSet::new();
    for translation in &input.translations {
        validate_repo_path(&translation.from)?;
        validate_repo_path(&translation.to)?;
        if translation.from.starts_with(CONTROL_DIR) || translation.to.starts_with(CONTROL_DIR) {
            return Err(eyre!("translations must not touch the control directory"));
        }
        if !froms.insert(translation.from.clone()) {
            return Err(eyre!("duplicate translation from: {}", translation.from));
        }
        if !listed.insert(translation.from.clone()) {
            return Err(eyre!("path listed more than once: {}", translation.from));
        }
        if translation.to != translation.from && !listed.insert(translation.to.clone()) {
            return Err(eyre!("path listed more than once: {}", translation.to));
        }
    }
    for exclusion in &input.exclusions {
        validate_repo_path(exclusion)?;
        if exclusion.starts_with(CONTROL_DIR) {
            return Err(eyre!("exclusions must not touch the control directory"));
        }
    }
    validate_required_invariants(&input.required_invariants)
}

fn validate_required_invariants(invariants: &[Invariant]) -> Result<()> {
    let mut seen = BTreeSet::new();
    for invariant in invariants {
        if !REQUIRED_INVARIANT_IDS.contains(&invariant.id.as_str()) {
            return Err(eyre!("unknown required invariant: {}", invariant.id));
        }
        if !seen.insert(invariant.id.clone()) {
            return Err(eyre!("duplicate required invariant: {}", invariant.id));
        }
        if invariant.status != "pass" {
            return Err(eyre!(
                "required invariant {} has status {}; only pass is acceptable",
                invariant.id,
                invariant.status
            ));
        }
        if invariant.evidence.as_deref().unwrap_or("").trim().is_empty() {
            return Err(eyre!("required invariant {} needs non-empty evidence", invariant.id));
        }
    }
    for required in REQUIRED_INVARIANT_IDS {
        if !seen.contains(required) {
            return Err(eyre!("input manifest omits required invariant: {required}"));
        }
    }
    Ok(())
}

fn validate_repo_path(path: &str) -> Result<()> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.contains(':')
        || path.contains('\0')
        || path.split('/').any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(eyre!("unsafe repo-relative path: {path:?}"));
    }
    Ok(())
}

const NATIVE_LEDGER_SCHEMA_VERSION: u64 = 2;
const TERMINAL_DISPOSITIONS: [&str; 5] = [
    "port_to_swarm",
    "already_equivalent_in_swarm",
    "superseded_by_newer_architecture",
    "deliberately_abandoned",
    "release_lineage_only",
];

fn is_full_sha(value: &str) -> bool {
    value.len() == 40 && value.chars().all(|c| c.is_ascii_hexdigit())
}

fn canonical_ledger(
    repo: &Path,
    raw: &[u8],
    input: &InputManifest,
    base: &str,
    source: &str,
) -> Result<Vec<u8>> {
    let value: serde_json::Value =
        serde_json::from_slice(raw).context("parsing reconciliation ledger")?;
    let object = value.as_object().ok_or_else(|| eyre!("ledger must be a JSON object"))?;
    // Native `sync-divergence` v2 ledger: bind it to the exact resolved
    // R/S identities and mirror the ledger-internal entry rules of
    // `sync_divergence::validate_entry`. The producer does not recompute
    // the target-unique population; that is `sync-divergence check`'s
    // verdict, and the packet binds these exact bytes by digest.
    if let Some(version) = object.get("schema_version").and_then(|v| v.as_u64()) {
        if version != NATIVE_LEDGER_SCHEMA_VERSION {
            return Err(eyre!("unsupported native ledger schema_version {version}"));
        }
        if object.get("source").and_then(|v| v.as_str()) != Some(source) {
            return Err(eyre!("native ledger source does not match resolved S"));
        }
        if object.get("target").and_then(|v| v.as_str()) != Some(base) {
            return Err(eyre!("native ledger target does not match resolved R"));
        }
        let boundary = object
            .get("boundary")
            .and_then(|v| v.as_str())
            .filter(|b| is_full_sha(b))
            .ok_or_else(|| eyre!("native ledger boundary must be a full commit id"))?;
        resolve_commit(repo, boundary, "ledger boundary (B)")?;
        let digest = object.get("population_digest").and_then(|v| v.as_str()).unwrap_or("");
        if digest.len() != 64 || !digest.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(eyre!("native ledger population_digest must be a bare sha256 hex digest"));
        }
        if let Some(verdict) = object.get("verdict").filter(|v| !v.is_null())
            && verdict.as_str() != Some("pass")
        {
            return Err(eyre!("native ledger verdict is not pass: {verdict}"));
        }
        let blockers = object
            .get("blockers")
            .and_then(|v| v.as_array())
            .ok_or_else(|| eyre!("native ledger blockers must be an array"))?;
        if !blockers.is_empty() {
            return Err(eyre!("native ledger has blockers; reconciliation is not blocker-free"));
        }
        let entries = object
            .get("entries")
            .and_then(|v| v.as_array())
            .ok_or_else(|| eyre!("native ledger entries must be an array"))?;
        let mut seen_commits = BTreeSet::new();
        for entry in entries {
            let commit = entry.get("commit").and_then(|v| v.as_str()).unwrap_or("");
            if !is_full_sha(commit) || !seen_commits.insert(commit.to_string()) {
                return Err(eyre!("native ledger entry commit is not a unique full id: {commit}"));
            }
            let disposition = entry.get("disposition").and_then(|v| v.as_str());
            if !disposition.is_some_and(|d| TERMINAL_DISPOSITIONS.contains(&d)) {
                return Err(eyre!(
                    "native ledger entry is not terminally classified: {disposition:?}"
                ));
            }
            if let Some(decisions) = entry.get("blocking_decisions")
                && !decisions.as_array().is_some_and(|d| d.is_empty())
            {
                return Err(eyre!("native ledger entry carries blocking decisions"));
            }
            let changed_paths: Vec<&str> = entry
                .get("changed_paths")
                .and_then(|v| v.as_array())
                .map(|paths| paths.iter().filter_map(|p| p.as_str()).collect())
                .unwrap_or_default();
            if changed_paths.is_empty() {
                return Err(eyre!("native ledger entry {commit} declares no changed_paths"));
            }
            let actual_paths = git(
                repo,
                &["diff-tree", "--no-commit-id", "--name-only", "-r", "--root", "-z", commit],
                None,
                None,
            )?;
            let mut actual: Vec<&str> =
                actual_paths.split('\0').filter(|s| !s.is_empty()).collect();
            actual.sort_unstable();
            actual.dedup();
            let mut claimed = changed_paths.clone();
            claimed.sort_unstable();
            claimed.dedup();
            if claimed != actual {
                return Err(eyre!(
                    "native ledger entry {commit} changed_paths do not match Git: ledger={claimed:?} Git={actual:?}"
                ));
            }
            let has_evidence =
                entry.get("evidence").and_then(|v| v.as_array()).is_some_and(|items| {
                    items.iter().any(|e| e.as_str().is_some_and(|s| !s.trim().is_empty()))
                });
            if !has_evidence {
                return Err(eyre!("native ledger entry {commit} has no evidence"));
            }
            match disposition {
                Some("port_to_swarm") | Some("already_equivalent_in_swarm") => {
                    let named = entry.get("source_commit").and_then(|v| v.as_str()).unwrap_or("");
                    if !is_full_sha(named) {
                        return Err(eyre!(
                            "native ledger entry {commit} must name a full source_commit"
                        ));
                    }
                    require_ancestor(repo, named, source, || {
                        format!(
                            "native ledger entry {commit} source_commit is not reachable from S"
                        )
                    })?;
                }
                Some("superseded_by_newer_architecture") => {
                    if entry.get("owner").and_then(|v| v.as_str()).unwrap_or("").trim().is_empty() {
                        return Err(eyre!(
                            "native ledger entry {commit} must name the architecture owner"
                        ));
                    }
                }
                Some("deliberately_abandoned") => {
                    if entry
                        .get("rationale")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .is_empty()
                    {
                        return Err(eyre!("native ledger entry {commit} must state a rationale"));
                    }
                }
                Some("release_lineage_only") => {
                    const PRODUCT_SEGMENTS: [&str; 9] =
                        ["src", "lib", "bin", "t", "test", "tests", "testing", "examples", "xt"];
                    const PRODUCT_EXTENSIONS: [&str; 8] =
                        ["rs", "c", "h", "hpp", "cpp", "pm", "pl", "t"];
                    const CONTROL_PATHS: [&str; 4] = [
                        "scripts/publication_sync_check.py",
                        "scripts/tests/test-publication-sync-contract.py",
                        "schemas/publication_sync.v2.schema.json",
                        ".github/workflows/publication-sync-contract.yml",
                    ];
                    for path in &changed_paths {
                        let normalized = path.replace('\\', "/");
                        let extension =
                            normalized.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase());
                        let ineligible = CONTROL_PATHS.contains(&normalized.as_str())
                            || normalized.split('/').any(|seg| PRODUCT_SEGMENTS.contains(&seg))
                            || extension
                                .as_deref()
                                .is_some_and(|ext| PRODUCT_EXTENSIONS.contains(&ext));
                        if ineligible {
                            return Err(eyre!(
                                "native ledger entry {commit} claims release_lineage_only over product/test/control path {path}"
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
        return canonical_json(&value);
    }
    let expected_ledger_schema =
        input.ledger_schema_version.as_deref().unwrap_or(DEFAULT_LEDGER_SCHEMA_VERSION);
    if object.get("schema_version").and_then(|v| v.as_str()) != Some(expected_ledger_schema) {
        return Err(eyre!("ledger schema_version must be {expected_ledger_schema}"));
    }
    if object.get("release").and_then(|v| v.as_str()) != Some(input.release.as_str()) {
        return Err(eyre!("ledger release does not match input manifest release"));
    }
    let blockers = object
        .get("blockers")
        .and_then(|v| v.as_array())
        .ok_or_else(|| eyre!("ledger blockers must be an array"))?;
    if !blockers.is_empty() {
        return Err(eyre!("ledger has blockers; reconciliation is not blocker-free"));
    }
    let decisions = object
        .get("decisions")
        .and_then(|v| v.as_array())
        .ok_or_else(|| eyre!("ledger decisions must be an array"))?;
    if decisions.is_empty() {
        return Err(eyre!("ledger decisions must not be empty"));
    }
    for decision in decisions {
        if decision.get("status").and_then(|v| v.as_str()) != Some("resolved") {
            return Err(eyre!("every ledger decision must be resolved"));
        }
    }
    canonical_json(&value)
}

/// Canonical JSON: object keys sorted recursively, two-space indent,
/// trailing newline. Identical inputs give identical bytes.
fn canonical_json(value: &serde_json::Value) -> Result<Vec<u8>> {
    fn sort(value: &serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(map) => {
                let sorted: BTreeMap<String, serde_json::Value> =
                    map.iter().map(|(k, v)| (k.clone(), sort(v))).collect();
                serde_json::Value::Object(sorted.into_iter().collect())
            }
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.iter().map(sort).collect())
            }
            other => other.clone(),
        }
    }
    let mut bytes = serde_json::to_vec_pretty(&sort(value))?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn sha256_prefixed(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    format!("sha256:{}", hex(&digest))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn resolve_commit(repo: &Path, input: &str, role: &str) -> Result<String> {
    if input.trim().is_empty() || input.starts_with('-') {
        return Err(eyre!("invalid {role} subject: {input:?}"));
    }
    let sha = git(repo, &["rev-parse", "--verify", &format!("{input}^{{commit}}")], None, None)?;
    let sha = sha.trim().to_string();
    if sha.len() != 40 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(eyre!("{role} did not resolve to a full commit id: {sha}"));
    }
    Ok(sha)
}

fn git(
    repo: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
    extra_env: Option<&[(&str, &str)]>,
) -> Result<String> {
    run_git(repo, args, stdin, extra_env).map(|out| String::from_utf8_lossy(&out).into_owned())
}

fn run_git(
    repo: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
    extra_env: Option<&[(&str, &str)]>,
) -> Result<Vec<u8>> {
    let mut command = xtask::git_environment::isolate(Command::new("git"));
    command
        .current_dir(repo)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(pairs) = extra_env {
        for (key, value) in pairs {
            command.env(key, value);
        }
    }
    if stdin.is_some() {
        command.stdin(std::process::Stdio::piped());
    }
    let mut child = command.spawn().context("spawning git")?;
    if let Some(bytes) = stdin {
        use std::io::Write;
        let mut pipe = child.stdin.take().ok_or_else(|| eyre!("git stdin unavailable"))?;
        pipe.write_all(bytes).context("writing git stdin")?;
    }
    let output = child.wait_with_output().context("waiting for git")?;
    if !output.status.success() {
        return Err(eyre!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

fn generate(
    repo: &Path,
    config: &ProjectConfig,
    input: &InputManifest,
    base: &str,
    source: &str,
    ledger_bytes: &[u8],
    message: &[u8],
) -> Result<Generation> {
    // Expand exclusions: a directory exclusion covers every file under it.
    let source_files = list_files(repo, source)?;
    // The control directory is producer-owned: S carrying an earlier
    // control set would survive projection and make the emitted J fail
    // verify-join's exact-three-files check, so refuse it up front.
    if source_files.iter().any(|path| path.starts_with(CONTROL_DIR)) {
        return Err(eyre!(
            "source S already contains publication-sync control files under {CONTROL_DIR}; refusing to project"
        ));
    }
    let mut expanded_exclusions: Vec<String> = Vec::new();
    for exclusion in &input.exclusions {
        let matched: Vec<String> = source_files
            .iter()
            .filter(|path| *path == exclusion || path.starts_with(&format!("{exclusion}/")))
            .cloned()
            .collect();
        if matched.is_empty() {
            return Err(eyre!("exclusion matches nothing in S: {exclusion}"));
        }
        expanded_exclusions.extend(matched);
    }
    expanded_exclusions.sort();
    expanded_exclusions.dedup();

    let mut invariants = input.required_invariants.clone();
    invariants.sort_by(|a, b| a.id.cmp(&b.id));
    let committed = CommittedManifest {
        schema_version: input
            .manifest_schema_version
            .clone()
            .unwrap_or_else(|| DEFAULT_MANIFEST_SCHEMA_VERSION.to_string()),
        release: input.release.clone(),
        translations: input
            .translations
            .iter()
            .map(|t| CommittedTranslation { from: t.from.clone(), to: t.to.clone() })
            .collect(),
        exclusions: expanded_exclusions.clone(),
        required_invariants: invariants,
    };
    let manifest_bytes = canonical_json(&serde_json::to_value(&committed)?)?;

    let mut listed: Vec<String> = Vec::new();
    for translation in &input.translations {
        listed.push(translation.from.clone());
        listed.push(translation.to.clone());
    }
    listed.extend(expanded_exclusions.iter().cloned());
    listed.sort();
    listed.dedup();
    if listed.len()
        != input.translations.len() * 2 - count_same_path(input) + expanded_exclusions.len()
    {
        return Err(eyre!("manifest paths overlap; listed set is ambiguous"));
    }

    let projected_tree =
        build_projected_tree(repo, config, input, base, source, &expanded_exclusions)?;

    let env = commit_env(config);
    let env_refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let core_join = commit_tree(repo, &projected_tree, base, source, message, &env_refs)?;

    let packet = Packet {
        schema_version: input
            .packet_schema_version
            .clone()
            .unwrap_or_else(|| DEFAULT_PACKET_SCHEMA_VERSION.to_string()),
        release: input.release.clone(),
        release_base_sha: base.to_string(),
        prepared_swarm_sha: source.to_string(),
        sync_join_sha: core_join.clone(),
        expected_join_parents: vec![base.to_string(), source.to_string()],
        reconciliation_digest: sha256_prefixed(ledger_bytes),
        publication_sync_manifest_digest: sha256_prefixed(&manifest_bytes),
        expected_projected_tree: projected_tree.clone(),
        published_channels: Vec::new(),
        release_cut: false,
    };
    let packet_bytes = canonical_json(&serde_json::to_value(&packet)?)?;

    // PR head tree: projection plus exactly the three control files.
    let pr_tree =
        with_control_files(repo, &projected_tree, &packet_bytes, ledger_bytes, &manifest_bytes)?;
    let pr_head = commit_tree(repo, &pr_tree, base, source, message, &env_refs)?;

    Ok(Generation {
        projected_tree,
        core_join,
        pr_head,
        packet_bytes,
        manifest_bytes,
        ledger_bytes: ledger_bytes.to_vec(),
        listed_paths: listed,
    })
}

fn count_same_path(input: &InputManifest) -> usize {
    input.translations.iter().filter(|t| t.from == t.to).count()
}

fn list_files(repo: &Path, commit: &str) -> Result<Vec<String>> {
    let out =
        git(repo, &["ls-tree", "-r", "-z", "--full-tree", "--name-only", commit], None, None)?;
    Ok(out.split('\0').filter(|s| !s.is_empty()).map(str::to_string).collect())
}

fn tree_entry(repo: &Path, commit: &str, path: &str) -> Result<Option<(String, String)>> {
    let out = git(repo, &["ls-tree", "--full-tree", commit, "--", path], None, None)?;
    let line = out.lines().next();
    match line {
        None => Ok(None),
        Some(line) => {
            // "100644 blob <sha>\t<path>"
            let (meta, _path) =
                line.split_once('\t').ok_or_else(|| eyre!("unparseable ls-tree line: {line}"))?;
            let parts: Vec<&str> = meta.split(' ').collect();
            if parts.len() != 3 {
                return Err(eyre!("unparseable ls-tree line: {line}"));
            }
            let (mode, kind, sha) = (parts[0], parts[1], parts[2]);
            if mode.is_empty()
                || kind != "blob"
                || sha.len() != 40
                || !sha.chars().all(|c| c.is_ascii_hexdigit())
            {
                return Err(eyre!("unparseable ls-tree line: {line}"));
            }
            Ok(Some((mode.to_string(), sha.to_string())))
        }
    }
}

fn build_projected_tree(
    repo: &Path,
    _config: &ProjectConfig,
    input: &InputManifest,
    base: &str,
    source: &str,
    expanded_exclusions: &[String],
) -> Result<String> {
    let index_dir = tempfile::tempdir().context("creating temporary index directory")?;
    let index_path = index_dir.path().join("index");
    let index_env =
        [("GIT_INDEX_FILE", index_path.to_str().ok_or_else(|| eyre!("non-UTF8 temp path"))?)];
    let index_refs: Vec<(&str, &str)> = index_env.iter().map(|(k, v)| (*k, *v)).collect();
    git(repo, &["read-tree", source], None, Some(&index_refs))?;
    for path in expanded_exclusions {
        git(repo, &["update-index", "--force-remove", "--", path], None, Some(&index_refs))?;
    }
    for translation in &input.translations {
        if let Some(expected_source) = &translation.source_sha256 {
            let (_, source_blob) = tree_entry(repo, source, &translation.from)?
                .ok_or_else(|| eyre!("translation source missing in S: {}", translation.from))?;
            let actual = blob_sha256(repo, &source_blob)?;
            if actual != expected_source.to_ascii_lowercase() {
                return Err(eyre!(
                    "stale input: source digest for {} is {actual}, manifest binds {expected_source}",
                    translation.from
                ));
            }
        }
        let (mode, sha) = resolve_content(repo, translation, base, source)?;
        if let Some(expected) = &translation.expected_sha256 {
            let actual = blob_sha256(repo, &sha)?;
            if actual != expected.to_ascii_lowercase() {
                return Err(eyre!(
                    "unexpected content: digest for {} is {actual}, manifest binds {expected}",
                    translation.to
                ));
            }
        }
        if translation.from != translation.to {
            git(
                repo,
                &["update-index", "--force-remove", "--", &translation.from],
                None,
                Some(&index_refs),
            )?;
        }
        if tree_entry(repo, source, &translation.to)?.is_some()
            && translation.to != translation.from
            && !expanded_exclusions.contains(&translation.to)
        {
            return Err(eyre!("translation target already exists in S: {}", translation.to));
        }
        git(
            repo,
            &["update-index", "--add", "--cacheinfo", &format!("{mode},{sha},{}", translation.to)],
            None,
            Some(&index_refs),
        )?;
    }
    let tree = git(repo, &["write-tree"], None, Some(&index_refs))?;
    Ok(tree.trim().to_string())
}

/// Mode for content that carries no mode of its own (`Blob`/`Inline`):
/// preserve the mode of the file being replaced in `S` (the in-place
/// shape), so replacing an executable does not silently drop its exec
/// bit; a genuinely new path defaults to `100644`.
fn replaced_mode(repo: &Path, translation: &Translation, source: &str) -> Result<String> {
    match tree_entry(repo, source, &translation.to)? {
        // Only regular-file modes carry over; a symlink (120000) or other
        // special mode must not leak into Blob/Inline content.
        Some((mode, _)) if mode == "100644" || mode == "100755" => Ok(mode),
        _ => Ok("100644".to_string()),
    }
}

fn blob_sha256(repo: &Path, blob: &str) -> Result<String> {
    let bytes = run_git(repo, &["cat-file", "blob", blob], None, None)?;
    Ok(hex(&Sha256::digest(&bytes)))
}

fn resolve_content(
    repo: &Path,
    translation: &Translation,
    base: &str,
    source: &str,
) -> Result<(String, String)> {
    match &translation.content {
        ContentSource::Swarm => tree_entry(repo, source, &translation.from)?
            .ok_or_else(|| eyre!("translation source missing in S: {}", translation.from)),
        ContentSource::Release { path } => {
            let release_path = path.as_deref().unwrap_or(&translation.to);
            tree_entry(repo, base, release_path)?
                .ok_or_else(|| eyre!("translation release source missing in R: {release_path}"))
        }
        ContentSource::Blob { sha } => {
            let kind = git(repo, &["cat-file", "-t", sha], None, None)?;
            if kind.trim() != "blob" {
                return Err(eyre!("content blob {sha} is not a blob"));
            }
            Ok((replaced_mode(repo, translation, source)?, sha.clone()))
        }
        ContentSource::Inline { text } => {
            let sha = git(repo, &["hash-object", "-w", "--stdin"], Some(text.as_bytes()), None)?;
            Ok((replaced_mode(repo, translation, source)?, sha.trim().to_string()))
        }
    }
}

fn with_control_files(
    repo: &Path,
    projected_tree: &str,
    packet: &[u8],
    ledger: &[u8],
    manifest: &[u8],
) -> Result<String> {
    let index_dir = tempfile::tempdir().context("creating temporary index directory")?;
    let index_path = index_dir.path().join("index");
    let index_env =
        [("GIT_INDEX_FILE", index_path.to_str().ok_or_else(|| eyre!("non-UTF8 temp path"))?)];
    let index_refs: Vec<(&str, &str)> = index_env.iter().map(|(k, v)| (*k, *v)).collect();
    git(repo, &["read-tree", projected_tree], None, Some(&index_refs))?;
    for (name, bytes) in [
        ("packet.yaml", packet),
        ("reconciliation-ledger.json", ledger),
        ("projection-manifest.json", manifest),
    ] {
        let sha = git(repo, &["hash-object", "-w", "--stdin"], Some(bytes), None)?;
        git(
            repo,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{},.github/publication-sync/{name}", sha.trim()),
            ],
            None,
            Some(&index_refs),
        )?;
    }
    let tree = git(repo, &["write-tree"], None, Some(&index_refs))?;
    Ok(tree.trim().to_string())
}

fn commit_env(config: &ProjectConfig) -> Vec<(&'static str, String)> {
    let date = format!("{} +0000", config.timestamp);
    vec![
        ("GIT_AUTHOR_NAME", config.author_name.clone()),
        ("GIT_AUTHOR_EMAIL", config.author_email.clone()),
        ("GIT_COMMITTER_NAME", config.author_name.clone()),
        ("GIT_COMMITTER_EMAIL", config.author_email.clone()),
        ("GIT_AUTHOR_DATE", date.clone()),
        ("GIT_COMMITTER_DATE", date),
    ]
}

fn commit_tree(
    repo: &Path,
    tree: &str,
    base: &str,
    source: &str,
    message: &[u8],
    env: &[(&str, &str)],
) -> Result<String> {
    let sha =
        git(repo, &["commit-tree", tree, "-p", base, "-p", source], Some(message), Some(env))?;
    Ok(sha.trim().to_string())
}

/// Arguments for verifying an existing audited join `J`.
pub struct VerifyJoinConfig {
    pub base: String,
    pub source: String,
    pub join: String,
    /// Committed projection manifest (`.github/publication-sync/projection-manifest.json` shape).
    pub manifest: PathBuf,
    pub expected_tree: String,
    pub working_directory: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommittedManifestInput {
    #[allow(dead_code)]
    schema_version: String,
    #[allow(dead_code)]
    release: String,
    translations: Vec<CommittedTranslationInput>,
    exclusions: Vec<String>,
    required_invariants: Vec<Invariant>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommittedTranslationInput {
    from: String,
    to: String,
}

#[derive(Debug, Deserialize)]
struct PacketInput {
    publication_sync_manifest_digest: String,
    reconciliation_digest: String,
    expected_projected_tree: String,
    expected_join_parents: Vec<String>,
    sync_join_sha: String,
    release_base_sha: String,
    prepared_swarm_sha: String,
}

/// Verify `J`: parents `[R, S]`, projected tree, and exact manifest diff.
/// Re-derive the core join `J0` from `J`: same parents, message, and
/// author/committer identity, with the projected (control-stripped) tree.
/// Operates on raw bytes so legacy-encoded commit messages survive.
fn rederive_core_join(repo: &Path, join: &str, projected_tree: &str) -> Result<String> {
    let raw = run_git(repo, &["cat-file", "commit", join], None, None)?;
    let boundary = raw
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .ok_or_else(|| eyre!("unparseable J commit"))?;
    let (headers, message) = (&raw[..boundary], &raw[boundary + 2..]);
    let mut content = format!("tree {projected_tree}\n").into_bytes();
    for line in headers.split(|byte| *byte == b'\n') {
        if line.starts_with(b"parent ")
            || line.starts_with(b"author ")
            || line.starts_with(b"committer ")
            || line.starts_with(b"encoding ")
        {
            content.extend_from_slice(line);
            content.push(b'\n');
        }
    }
    content.push(b'\n');
    content.extend_from_slice(message);
    let sha = git(repo, &["hash-object", "-t", "commit", "--stdin"], Some(&content), None)?;
    Ok(sha.trim().to_string())
}

pub fn verify_join(config: VerifyJoinConfig) -> Result<()> {
    let repo = config.working_directory.clone().unwrap_or_else(|| PathBuf::from("."));
    let base = resolve_commit(&repo, &config.base, "base (R)")?;
    let source = resolve_commit(&repo, &config.source, "source (S)")?;
    let join = resolve_commit(&repo, &config.join, "join (J)")?;
    let manifest_raw = fs::read(&config.manifest)
        .with_context(|| format!("reading manifest {}", config.manifest.display()))?;
    let manifest: CommittedManifestInput =
        serde_json::from_slice(&manifest_raw).context("parsing committed manifest")?;
    validate_required_invariants(&manifest.required_invariants)?;
    // Expectations are derived from the control files committed in J, not
    // from caller-supplied values alone.
    let control_out = git(
        &repo,
        &[
            "ls-tree",
            "-r",
            "-z",
            "--full-tree",
            "--name-only",
            &join,
            "--",
            ".github/publication-sync/",
        ],
        None,
        None,
    )?;
    let control_files: BTreeSet<String> =
        control_out.split('\0').filter(|s| !s.is_empty()).map(str::to_string).collect();
    let expected_control: BTreeSet<String> = [
        ".github/publication-sync/packet.yaml",
        ".github/publication-sync/projection-manifest.json",
        ".github/publication-sync/reconciliation-ledger.json",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if control_files != expected_control {
        return Err(eyre!(
            "J must contain exactly the 3 publication-sync control files, got {control_files:?}"
        ));
    }
    let committed_manifest_bytes = run_git(
        &repo,
        &["cat-file", "blob", &format!("{join}:.github/publication-sync/projection-manifest.json")],
        None,
        None,
    )?;
    let committed_ledger_bytes = run_git(
        &repo,
        &[
            "cat-file",
            "blob",
            &format!("{join}:.github/publication-sync/reconciliation-ledger.json"),
        ],
        None,
        None,
    )?;
    let packet_bytes = run_git(
        &repo,
        &["cat-file", "blob", &format!("{join}:.github/publication-sync/packet.yaml")],
        None,
        None,
    )?;
    let committed_manifest: CommittedManifestInput =
        serde_json::from_slice(&committed_manifest_bytes)
            .context("parsing committed manifest in J")?;
    validate_required_invariants(&committed_manifest.required_invariants)?;
    let supplied_value: serde_json::Value = serde_json::from_slice(&manifest_raw)?;
    let committed_value: serde_json::Value = serde_json::from_slice(&committed_manifest_bytes)?;
    if canonical_json(&supplied_value)? != canonical_json(&committed_value)? {
        return Err(eyre!("supplied manifest does not equal manifest committed in J"));
    }
    let packet: PacketInput =
        serde_json::from_slice(&packet_bytes).context("parsing packet committed in J")?;
    if packet.release_base_sha != base || packet.prepared_swarm_sha != source {
        return Err(eyre!("packet R/S do not match J parents"));
    }
    if packet.expected_join_parents != vec![base.clone(), source.clone()] {
        return Err(eyre!("packet expected_join_parents are not exactly [R, S]"));
    }
    if packet.publication_sync_manifest_digest != sha256_prefixed(&committed_manifest_bytes) {
        return Err(eyre!(
            "packet publication_sync_manifest_digest does not match committed manifest"
        ));
    }
    if packet.reconciliation_digest != sha256_prefixed(&committed_ledger_bytes) {
        return Err(eyre!("packet reconciliation_digest does not match committed ledger"));
    }
    let mut listed = BTreeSet::new();
    for translation in &manifest.translations {
        listed.insert(translation.from.clone());
        listed.insert(translation.to.clone());
    }
    for exclusion in &manifest.exclusions {
        listed.insert(exclusion.clone());
    }
    let parents = git(&repo, &["rev-list", "--parents", "-n", "1", &join], None, None)?;
    let parts: Vec<&str> = parents.split_whitespace().collect();
    if parts.len() != 3 || parts[1] != base || parts[2] != source {
        return Err(eyre!("J parents are not exactly [R, S]"));
    }
    // Projected tree: tree(J) minus the control directory must equal P.
    // Reuse the packet-free check: diff S..J excluding control == listed,
    // and tree(J) with control stripped is recomputed by the validator;
    // here we require the caller-bound expected tree via ls-tree of J
    // compared after removing control entries through a temp index.
    let projected = strip_control_tree(&repo, &join)?;
    if projected != config.expected_tree {
        return Err(eyre!("projected tree {projected} != expected {}", config.expected_tree));
    }
    if packet.expected_projected_tree != projected {
        return Err(eyre!("packet expected_projected_tree does not match projected tree of J"));
    }
    // J0 shares J's parents, message, and identity and differs only in
    // tree, so it is re-derived from J rather than required in the local
    // object database: pushing or fetching J alone does not transfer J0.
    let rederived = rederive_core_join(&repo, &join, &projected)?;
    if packet.sync_join_sha != rederived {
        return Err(eyre!(
            "packet sync_join_sha {} != J0 re-derived from J {rederived}",
            packet.sync_join_sha
        ));
    }
    let diff =
        git(&repo, &["diff", "--no-renames", "-z", "--name-only", &source, &join], None, None)?;
    let changed: BTreeSet<String> = diff
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .filter(|path| !path.starts_with(CONTROL_DIR))
        .collect();
    if changed != listed {
        return Err(eyre!("S..J diff does not equal manifest-listed paths"));
    }
    println!("publication-sync verify-join: PASS J={join} P={projected}");
    Ok(())
}

fn strip_control_tree(repo: &Path, commit: &str) -> Result<String> {
    let index_dir = tempfile::tempdir().context("creating temporary index directory")?;
    let index_path = index_dir.path().join("index");
    let index_env =
        [("GIT_INDEX_FILE", index_path.to_str().ok_or_else(|| eyre!("non-UTF8 temp path"))?)];
    let index_refs: Vec<(&str, &str)> = index_env.iter().map(|(k, v)| (*k, *v)).collect();
    git(repo, &["read-tree", commit], None, Some(&index_refs))?;
    git(
        repo,
        &["update-index", "--force-remove", "--", ".github/publication-sync/packet.yaml"],
        None,
        Some(&index_refs),
    )?;
    git(
        repo,
        &[
            "update-index",
            "--force-remove",
            "--",
            ".github/publication-sync/reconciliation-ledger.json",
        ],
        None,
        Some(&index_refs),
    )?;
    git(
        repo,
        &[
            "update-index",
            "--force-remove",
            "--",
            ".github/publication-sync/projection-manifest.json",
        ],
        None,
        Some(&index_refs),
    )?;
    let tree = git(repo, &["write-tree"], None, Some(&index_refs))?;
    Ok(tree.trim().to_string())
}

/// Arguments for verifying a landed wrapper merge `M`.
pub struct VerifyLandedConfig {
    pub base: String,
    pub source: String,
    pub join: String,
    pub merge: String,
    /// Current publication head that must equal `M` (commit-ish).
    pub master: String,
    pub working_directory: Option<PathBuf>,
}

/// Refuse unless `ancestor` is proven to be in the history of `head`. Missing
/// history is reported as undecided, never as a negative verdict (#10304).
fn require_ancestor(
    repo: &Path,
    ancestor: &str,
    head: &str,
    refusal: impl FnOnce() -> String,
) -> Result<()> {
    let receipt = is_ancestor(repo, ancestor, head);
    match is_ancestor_verdict(&receipt) {
        Some(true) => Ok(()),
        Some(false) => Err(eyre!(refusal())),
        None => Err(eyre!("{}: ancestry is undecided\n{}", refusal(), receipt.render_human())),
    }
}

/// Verify landed `M`: `J`/`R`/`S` ancestry, `tree(M) == tree(J)`, head == `M`.
pub fn verify_landed(config: VerifyLandedConfig) -> Result<()> {
    let repo = config.working_directory.clone().unwrap_or_else(|| PathBuf::from("."));
    let base = resolve_commit(&repo, &config.base, "base (R)")?;
    let source = resolve_commit(&repo, &config.source, "source (S)")?;
    let join = resolve_commit(&repo, &config.join, "join (J)")?;
    let merge = resolve_commit(&repo, &config.merge, "merge (M)")?;
    let master = resolve_commit(&repo, &config.master, "master")?;
    for (label, ancestor) in [("J", &join), ("R", &base), ("S", &source)] {
        require_ancestor(&repo, ancestor, &merge, || format!("{label} is not an ancestor of M"))?;
    }
    let tree_m = git(&repo, &["rev-parse", &format!("{merge}^{{tree}}")], None, None)?;
    let tree_j = git(&repo, &["rev-parse", &format!("{join}^{{tree}}")], None, None)?;
    if tree_m.trim() != tree_j.trim() {
        return Err(eyre!("tree(M) != tree(J)"));
    }
    if master != merge {
        return Err(eyre!("current publication head {master} != M {merge}"));
    }
    println!("publication-sync verify-landed: PASS M={merge}");
    Ok(())
}

fn verify_against_contract(
    repo: &Path,
    base: &str,
    source: &str,
    generation: &Generation,
) -> Result<()> {
    // Parents of J must be exactly [R, S] in order.
    let parents =
        git(repo, &["rev-list", "--parents", "-n", "1", &generation.pr_head], None, None)?;
    let parts: Vec<&str> = parents.split_whitespace().collect();
    if parts.len() != 3 || parts[1] != base || parts[2] != source {
        return Err(eyre!("generated J does not have parents [R, S]"));
    }
    // diff S..J excluding the control directory must equal the listed set.
    let diff = git(
        repo,
        &["diff", "--no-renames", "-z", "--name-only", source, &generation.pr_head],
        None,
        None,
    )?;
    let changed: BTreeSet<String> = diff
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .filter(|path| !path.starts_with(CONTROL_DIR))
        .collect();
    let listed: BTreeSet<String> = generation.listed_paths.iter().cloned().collect();
    if changed != listed {
        return Err(eyre!(
            "S..J diff does not equal manifest-listed paths: changed={changed:?} listed={listed:?}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_fixture(repo: &Path, args: &[&str]) -> Result<String> {
        let mut command = xtask::git_environment::isolate(Command::new("git"));
        command.current_dir(repo).args(args);
        let output = command.output()?;
        if !output.status.success() {
            return Err(eyre!("fixture git failed: {}", String::from_utf8_lossy(&output.stderr)));
        }
        Ok(String::from_utf8(output.stdout)?.trim().to_string())
    }

    fn commit_files(repo: &Path, files: &[(&str, &str)], message: &str) -> Result<String> {
        let with_modes: Vec<(&str, &str, &str)> =
            files.iter().map(|(p, c)| (*p, *c, "100644")).collect();
        commit_files_with_modes(repo, &with_modes, message)
    }

    fn commit_files_with_modes(
        repo: &Path,
        files: &[(&str, &str, &str)],
        message: &str,
    ) -> Result<String> {
        git_fixture(repo, &["read-tree", "--empty"])?;
        for (path, content, mode) in files {
            let blob = {
                let mut command = xtask::git_environment::isolate(Command::new("git"));
                command
                    .current_dir(repo)
                    .args(["hash-object", "-w", "--stdin"])
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped());
                let mut child = command.spawn()?;
                use std::io::Write;
                child.stdin.take().ok_or_else(|| eyre!("stdin"))?.write_all(content.as_bytes())?;
                let out = child.wait_with_output()?;
                String::from_utf8(out.stdout)?.trim().to_string()
            };
            git_fixture(
                repo,
                &["update-index", "--add", "--cacheinfo", &format!("{mode},{blob},{path}")],
            )?;
        }
        let tree = git_fixture(repo, &["write-tree"])?;
        let sha = {
            let mut command = xtask::git_environment::isolate(Command::new("git"));
            command
                .current_dir(repo)
                .args(["commit-tree", &tree])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped());
            let mut child = command.spawn()?;
            use std::io::Write;
            child.stdin.take().ok_or_else(|| eyre!("stdin"))?.write_all(message.as_bytes())?;
            let out = child.wait_with_output()?;
            String::from_utf8(out.stdout)?.trim().to_string()
        };
        Ok(sha)
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        repo: PathBuf,
        base: String,
        source: String,
        manifest: PathBuf,
        ledger: PathBuf,
        message: PathBuf,
    }

    fn make_fixture() -> Result<Fixture> {
        let dir = tempfile::tempdir()?;
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo)?;
        git_fixture(&repo, &["init", "--quiet", "--initial-branch=main"])?;
        git_fixture(&repo, &["config", "user.email", "test@example.com"])?;
        git_fixture(&repo, &["config", "user.name", "producer-test"])?;
        let base = commit_files(&repo, &[("README.md", "perl-lsp base\n")], "R\n")?;
        let source = commit_files_with_modes(
            &repo,
            &[
                ("app/main.pl", "use strict;\n", "100644"),
                ("docs/old.md", "old docs\n", "100644"),
                ("tmp/skip.txt", "scratch\n", "100644"),
                (".github/workflows/ci.yml", "name: CI\n", "100644"),
                ("bin/run.sh", "echo old\n", "100755"),
            ],
            "S\n",
        )?;
        let manifest = dir.path().join("manifest.json");
        fs::write(
            &manifest,
            r#"{
  "schema_version": "publication_sync_input.v1",
  "release": "0.18.0-rc.1",
  "translations": [{"from": "docs/old.md", "to": "docs/new.md", "content": {"kind": "inline", "text": "new docs\n"}}],
  "exclusions": ["tmp/skip.txt"],
  "required_invariants": [
    {"id": "destination-context", "status": "pass", "evidence": "fixture"},
    {"id": "version", "status": "pass", "evidence": "fixture"},
    {"id": "topology", "status": "pass", "evidence": "fixture"},
    {"id": "artifact-reachability", "status": "pass", "evidence": "fixture"},
    {"id": "effective-identity", "status": "pass", "evidence": "fixture"}
  ]
}"#,
        )?;
        let ledger = dir.path().join("ledger.json");
        fs::write(
            &ledger,
            r#"{"schema_version":"v0.18_reconciliation.v1","release":"0.18.0-rc.1","decisions":[{"id":"d1","status":"resolved"}],"blockers":[]}"#,
        )?;
        let message = dir.path().join("message.txt");
        fs::write(&message, "release: history-preserving publication sync\n")?;
        Ok(Fixture { _dir: dir, repo, base, source, manifest, ledger, message })
    }

    fn config(fixture: &Fixture, out_dir: PathBuf) -> ProjectConfig {
        ProjectConfig {
            base: fixture.base.clone(),
            source: fixture.source.clone(),
            manifest: fixture.manifest.clone(),
            ledger: fixture.ledger.clone(),
            message_file: fixture.message.clone(),
            out_dir,
            author_name: "Producer Test".to_string(),
            author_email: "test@example.com".to_string(),
            timestamp: 1_700_000_000,
            working_directory: Some(fixture.repo.clone()),
        }
    }

    #[test]
    fn deterministic_projection_satisfies_contract_shape() -> Result<()> {
        let fixture = make_fixture()?;
        let out1 = fixture.repo.parent().ok_or_else(|| eyre!("parent"))?.join("out1");
        let out2 = fixture.repo.parent().ok_or_else(|| eyre!("parent"))?.join("out2");
        project(config(&fixture, out1.clone()))?;
        project(config(&fixture, out2.clone()))?;
        let receipt1: serde_json::Value =
            serde_json::from_slice(&fs::read(out1.join("projection-receipt.json"))?)?;
        let receipt2: serde_json::Value =
            serde_json::from_slice(&fs::read(out2.join("projection-receipt.json"))?)?;
        assert_eq!(receipt1, receipt2);
        assert_eq!(receipt1["deterministic_double_generation"], true);
        assert_eq!(receipt1["published_channels"], serde_json::json!([]));
        assert_eq!(receipt1["release_cut"], false);
        let head = receipt1["pr_head_join_sha"].as_str().ok_or_else(|| eyre!("head"))?;
        let diff = git_fixture(&fixture.repo, &["diff", "--name-only", &fixture.source, head])?;
        let mut changed: Vec<&str> =
            diff.lines().filter(|line| !line.starts_with(".github/publication-sync/")).collect();
        changed.sort_unstable();
        assert_eq!(changed, vec!["docs/new.md", "docs/old.md", "tmp/skip.txt"]);
        let control = git_fixture(
            &fixture.repo,
            &["ls-tree", "--name-only", &format!("{head}:.github/publication-sync")],
        )?;
        let mut names: Vec<&str> = control.lines().collect();
        names.sort_unstable();
        assert_eq!(
            names,
            vec!["packet.yaml", "projection-manifest.json", "reconciliation-ledger.json"]
        );
        Ok(())
    }

    #[test]
    fn blocked_ledger_fails_closed() -> Result<()> {
        let fixture = make_fixture()?;
        fs::write(
            &fixture.ledger,
            r#"{"schema_version":"v0.18_reconciliation.v1","release":"0.18.0-rc.1","decisions":[],"blockers":["open"]}"#,
        )?;
        let out = fixture.repo.parent().ok_or_else(|| eyre!("parent"))?.join("out-blocked");
        let error = project(config(&fixture, out)).expect_err("blocked ledger must fail");
        assert!(error.to_string().contains("blocker"), "unexpected error: {error}");
        Ok(())
    }

    #[test]
    fn not_proven_invariant_fails_closed() -> Result<()> {
        let fixture = make_fixture()?;
        let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&fixture.manifest)?)?;
        value["required_invariants"][0]["status"] = serde_json::json!("not_proven");
        fs::write(&fixture.manifest, serde_json::to_vec(&value)?)?;
        let out = fixture.repo.parent().ok_or_else(|| eyre!("parent"))?.join("out-np");
        let error = project(config(&fixture, out)).expect_err("not_proven invariant must fail");
        assert!(error.to_string().contains("only pass"), "unexpected error: {error}");
        Ok(())
    }

    fn sha256_hex(data: &[u8]) -> String {
        hex(&Sha256::digest(data))
    }

    fn set_translations(fixture: &Fixture, translations: serde_json::Value) -> Result<()> {
        let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&fixture.manifest)?)?;
        value["translations"] = translations;
        value["exclusions"] = serde_json::json!([]);
        fs::write(&fixture.manifest, serde_json::to_vec(&value)?)?;
        Ok(())
    }

    fn out_path(fixture: &Fixture, name: &str) -> Result<PathBuf> {
        Ok(fixture.repo.parent().ok_or_else(|| eyre!("parent"))?.join(name))
    }

    #[test]
    fn tree_entry_returns_blob_sha_without_tab() -> Result<()> {
        let fixture = make_fixture()?;
        let (mode, sha) = tree_entry(&fixture.repo, &fixture.source, "app/main.pl")?
            .ok_or_else(|| eyre!("missing tree entry"))?;
        assert_eq!(mode, "100644");
        assert_eq!(sha.len(), 40);
        assert!(!sha.contains('\t') && sha.chars().all(|c| c.is_ascii_hexdigit()));
        let expected =
            git_fixture(&fixture.repo, &["rev-parse", &format!("{}:app/main.pl", fixture.source)])?;
        assert_eq!(sha, expected);
        Ok(())
    }

    #[test]
    fn validate_required_invariants_rejects_bad_sets() -> Result<()> {
        let inv = |id: &str, status: &str, evidence: &str| Invariant {
            id: id.to_string(),
            status: status.to_string(),
            evidence: Some(evidence.to_string()),
        };
        let valid: Vec<Invariant> =
            REQUIRED_INVARIANT_IDS.iter().map(|id| inv(id, "pass", "fixture")).collect();
        assert!(validate_required_invariants(&valid).is_ok());
        assert!(validate_required_invariants(&[]).is_err(), "empty must fail");
        assert!(validate_required_invariants(&valid[..4]).is_err(), "missing one must fail");
        let mut dup = valid.clone();
        dup.push(inv("version", "pass", "fixture"));
        assert!(validate_required_invariants(&dup).is_err(), "duplicate must fail");
        let mut unknown = valid.clone();
        unknown.push(inv("nope", "pass", "fixture"));
        assert!(validate_required_invariants(&unknown).is_err(), "unknown must fail");
        let mut nonpass = valid.clone();
        nonpass[0].status = "fail".to_string();
        assert!(validate_required_invariants(&nonpass).is_err(), "non-pass must fail");
        let mut noev = valid.clone();
        noev[0].evidence = Some("  ".to_string());
        assert!(validate_required_invariants(&noev).is_err(), "empty evidence must fail");
        Ok(())
    }

    #[test]
    fn swarm_translation_sha256_bindings() -> Result<()> {
        let digest = sha256_hex(b"use strict;\n");
        let fixture = make_fixture()?;
        set_translations(
            &fixture,
            serde_json::json!([{"from":"app/main.pl","to":"app/copied.pl","content":{"kind":"swarm"},"source_sha256":digest,"expected_sha256":digest}]),
        )?;
        project(config(&fixture, out_path(&fixture, "out-swarm")?))?;

        let fixture = make_fixture()?;
        set_translations(
            &fixture,
            serde_json::json!([{"from":"app/main.pl","to":"app/copied.pl","content":{"kind":"swarm"},"source_sha256":sha256_hex(b"wrong")}]),
        )?;
        let err = project(config(&fixture, out_path(&fixture, "out-swarm-stale")?))
            .err()
            .ok_or_else(|| eyre!("stale swarm source must fail"))?;
        assert!(err.to_string().contains("stale input"), "unexpected: {err}");

        let fixture = make_fixture()?;
        set_translations(
            &fixture,
            serde_json::json!([{"from":"app/main.pl","to":"app/copied.pl","content":{"kind":"swarm"},"expected_sha256":sha256_hex(b"wrong")}]),
        )?;
        let err = project(config(&fixture, out_path(&fixture, "out-swarm-exp")?))
            .err()
            .ok_or_else(|| eyre!("wrong expected swarm content must fail"))?;
        assert!(err.to_string().contains("unexpected content"), "unexpected: {err}");
        Ok(())
    }

    #[test]
    fn release_blob_inline_and_in_place_bindings() -> Result<()> {
        // Release (default path = `to`) with correct expected digest.
        let fixture = make_fixture()?;
        set_translations(
            &fixture,
            serde_json::json!([{"from":"docs/old.md","to":"README.md","content":{"kind":"release"},"expected_sha256":sha256_hex(b"perl-lsp base\n")}]),
        )?;
        project(config(&fixture, out_path(&fixture, "out-release")?))?;

        // Blob by id with correct expected digest.
        let fixture = make_fixture()?;
        let (_, blob) = tree_entry(&fixture.repo, &fixture.source, "app/main.pl")?
            .ok_or_else(|| eyre!("blob entry"))?;
        set_translations(
            &fixture,
            serde_json::json!([{"from":"docs/old.md","to":"docs/blob.md","content":{"kind":"blob","sha":blob},"expected_sha256":sha256_hex(b"use strict;\n")}]),
        )?;
        project(config(&fixture, out_path(&fixture, "out-blob")?))?;

        // Inline with wrong expected digest fails as unexpected content.
        let fixture = make_fixture()?;
        set_translations(
            &fixture,
            serde_json::json!([{"from":"docs/old.md","to":"docs/new.md","content":{"kind":"inline","text":"new docs\n"},"expected_sha256":sha256_hex(b"wrong")}]),
        )?;
        let err = project(config(&fixture, out_path(&fixture, "out-inline-bad")?))
            .err()
            .ok_or_else(|| eyre!("wrong inline expected must fail"))?;
        assert!(err.to_string().contains("unexpected content"), "unexpected: {err}");

        // In-place from==to translation is allowed.
        let fixture = make_fixture()?;
        set_translations(
            &fixture,
            serde_json::json!([{"from":"app/main.pl","to":"app/main.pl","content":{"kind":"inline","text":"changed\n"}}]),
        )?;
        project(config(&fixture, out_path(&fixture, "out-inplace")?))?;
        Ok(())
    }

    #[test]
    fn in_place_blob_and_inline_preserve_executable_mode() -> Result<()> {
        // Inline replacement of an executable keeps mode 100755.
        let fixture = make_fixture()?;
        set_translations(
            &fixture,
            serde_json::json!([{"from":"bin/run.sh","to":"bin/run.sh","content":{"kind":"inline","text":"echo new\n"}}]),
        )?;
        let out = out_path(&fixture, "out-mode-inline")?;
        project(config(&fixture, out.clone()))?;
        let receipt: serde_json::Value =
            serde_json::from_slice(&fs::read(out.join("projection-receipt.json"))?)?;
        let tree =
            receipt["expected_projected_tree"].as_str().ok_or_else(|| eyre!("tree"))?.to_string();
        let (mode, _) = tree_entry(&fixture.repo, &tree, "bin/run.sh")?
            .ok_or_else(|| eyre!("projected run.sh missing"))?;
        assert_eq!(mode, "100755", "inline replacement must preserve exec bit");

        // Blob replacement of the same executable also keeps 100755, and a
        // genuinely new inline path still defaults to 100644.
        let fixture = make_fixture()?;
        let (_, blob) = tree_entry(&fixture.repo, &fixture.source, "app/main.pl")?
            .ok_or_else(|| eyre!("blob entry"))?;
        set_translations(
            &fixture,
            serde_json::json!([
                {"from":"bin/run.sh","to":"bin/run.sh","content":{"kind":"blob","sha":blob}},
                {"from":"docs/old.md","to":"docs/new.md","content":{"kind":"inline","text":"new docs\n"}}
            ]),
        )?;
        let out = out_path(&fixture, "out-mode-blob")?;
        project(config(&fixture, out.clone()))?;
        let receipt: serde_json::Value =
            serde_json::from_slice(&fs::read(out.join("projection-receipt.json"))?)?;
        let tree =
            receipt["expected_projected_tree"].as_str().ok_or_else(|| eyre!("tree"))?.to_string();
        let (mode, _) = tree_entry(&fixture.repo, &tree, "bin/run.sh")?
            .ok_or_else(|| eyre!("projected run.sh missing"))?;
        assert_eq!(mode, "100755", "blob replacement must preserve exec bit");
        let (mode, _) = tree_entry(&fixture.repo, &tree, "docs/new.md")?
            .ok_or_else(|| eyre!("projected new.md missing"))?;
        assert_eq!(mode, "100644", "new inline path must default to 100644");
        Ok(())
    }

    #[test]
    fn verify_join_uses_committed_packet_and_rejects_tampering() -> Result<()> {
        let fixture = make_fixture()?;
        let out = out_path(&fixture, "out-verify")?;
        project(config(&fixture, out.clone()))?;
        let receipt: serde_json::Value =
            serde_json::from_slice(&fs::read(out.join("projection-receipt.json"))?)?;
        let head = receipt["pr_head_join_sha"].as_str().ok_or_else(|| eyre!("head"))?.to_string();
        let tree =
            receipt["expected_projected_tree"].as_str().ok_or_else(|| eyre!("tree"))?.to_string();
        let manifest = out.join("projection-manifest.json");
        let cfg = |manifest: PathBuf, join: String| VerifyJoinConfig {
            base: fixture.base.clone(),
            source: fixture.source.clone(),
            join,
            manifest,
            expected_tree: tree.clone(),
            working_directory: Some(fixture.repo.clone()),
        };
        verify_join(cfg(manifest.clone(), head.clone()))?;
        // Tampered invariants (empty) fail closed.
        let tampered = out_path(&fixture, "tampered-manifest.json")?;
        let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&manifest)?)?;
        value["required_invariants"] = serde_json::json!([]);
        fs::write(&tampered, serde_json::to_vec(&value)?)?;
        assert!(verify_join(cfg(tampered, head.clone())).is_err(), "empty invariants must fail");
        // Packet-free join (S itself) fails closed: no committed control files.
        assert!(
            verify_join(cfg(manifest, fixture.source.clone())).is_err(),
            "packet-free must fail"
        );
        Ok(())
    }

    #[test]
    fn native_v2_ledger_binds_to_resolved_subjects() -> Result<()> {
        let fixture = make_fixture()?;
        let native = format!(
            r#"{{"schema_version":2,"source":"{}","boundary":"{}","target":"{}","population_digest":"{}","verdict":"pass","blockers":[],"entries":[{{"commit":"{}","subject":"release row","disposition":"release_lineage_only","changed_paths":["README.md"],"evidence":["fixture evidence"]}}]}}"#,
            fixture.source,
            fixture.base,
            fixture.base,
            sha256_hex(b"fixture population"),
            fixture.base
        );
        fs::write(&fixture.ledger, native)?;
        project(config(&fixture, out_path(&fixture, "out-native")?))?;

        // Stale S in the native ledger fails closed.
        let fixture = make_fixture()?;
        let stale = format!(
            r#"{{"schema_version":2,"source":"{}","boundary":"{}","target":"{}","population_digest":"sha256:fixture","blockers":[],"entries":[]}}"#,
            fixture.base, fixture.base, fixture.base
        );
        fs::write(&fixture.ledger, stale)?;
        let err = project(config(&fixture, out_path(&fixture, "out-native-stale")?))
            .err()
            .ok_or_else(|| eyre!("stale native ledger must fail"))?;
        assert!(err.to_string().contains("does not match resolved S"), "unexpected: {err}");

        // An unresolved native entry fails closed.
        let fixture = make_fixture()?;
        let unresolved = format!(
            r#"{{"schema_version":2,"source":"{}","boundary":"{}","target":"{}","population_digest":"{}","blockers":[],"entries":[{{"commit":"{}","subject":"row","disposition":null}}]}}"#,
            fixture.source,
            fixture.base,
            fixture.base,
            sha256_hex(b"fixture population"),
            fixture.base
        );
        fs::write(&fixture.ledger, unresolved)?;
        let err = project(config(&fixture, out_path(&fixture, "out-native-unresolved")?))
            .err()
            .ok_or_else(|| eyre!("unresolved native ledger must fail"))?;
        assert!(err.to_string().contains("not terminally classified"), "unexpected: {err}");
        Ok(())
    }

    #[test]
    fn direct_seams_reveal_exact_values() -> Result<()> {
        assert_eq!(is_full_sha("0123456789abcdef0123456789abcdef01234567"), true);
        assert_eq!(is_full_sha("abc"), false);
        assert_eq!(is_full_sha("0123456789abcdef0123456789abcdef0123456g"), false);
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(hex(&[0x00, 0xab, 0xff]), "00abff");

        let fixture = make_fixture()?;
        assert_eq!(
            list_files(&fixture.repo, &fixture.source)?,
            vec![
                ".github/workflows/ci.yml".to_string(),
                "app/main.pl".to_string(),
                "bin/run.sh".to_string(),
                "docs/old.md".to_string(),
                "tmp/skip.txt".to_string(),
            ]
        );
        let (mode, sha) = tree_entry(&fixture.repo, &fixture.source, "bin/run.sh")?
            .ok_or_else(|| eyre!("run.sh entry"))?;
        assert_eq!(mode, "100755");
        assert_eq!(sha.len(), 40);
        assert_eq!(tree_entry(&fixture.repo, &fixture.source, "nope.txt")?, None);
        assert_eq!(blob_sha256(&fixture.repo, &sha)?, sha256_hex(b"echo old\n"));
        Ok(())
    }

    #[test]
    fn invariant_validation_reveals_each_error() -> Result<()> {
        let good: Vec<Invariant> = REQUIRED_INVARIANT_IDS
            .iter()
            .map(|id| Invariant {
                id: (*id).to_string(),
                status: "pass".to_string(),
                evidence: Some("witness".to_string()),
            })
            .collect();
        assert_eq!(validate_required_invariants(&good).is_ok(), true);

        let mut unknown = good.clone();
        unknown[0].id = "bogus".to_string();
        let err = validate_required_invariants(&unknown)
            .err()
            .ok_or_else(|| eyre!("unknown invariant must fail"))?;
        assert_eq!(err.to_string(), "unknown required invariant: bogus");

        let mut duplicate = good.clone();
        duplicate[1].id = duplicate[0].id.clone();
        let err = validate_required_invariants(&duplicate)
            .err()
            .ok_or_else(|| eyre!("duplicate invariant must fail"))?;
        assert_eq!(
            err.to_string(),
            format!("duplicate required invariant: {}", REQUIRED_INVARIANT_IDS[0])
        );

        let mut blocked = good.clone();
        blocked[0].status = "blocked".to_string();
        let err = validate_required_invariants(&blocked)
            .err()
            .ok_or_else(|| eyre!("blocked invariant must fail"))?;
        assert_eq!(
            err.to_string(),
            format!(
                "required invariant {} has status blocked; only pass is acceptable",
                REQUIRED_INVARIANT_IDS[0]
            )
        );

        let mut empty = good.clone();
        empty[0].evidence = Some(" ".to_string());
        let err = validate_required_invariants(&empty)
            .err()
            .ok_or_else(|| eyre!("empty evidence must fail"))?;
        assert_eq!(
            err.to_string(),
            format!("required invariant {} needs non-empty evidence", REQUIRED_INVARIANT_IDS[0])
        );

        let missing = good[..4].to_vec();
        let err = validate_required_invariants(&missing)
            .err()
            .ok_or_else(|| eyre!("missing invariant must fail"))?;
        assert_eq!(
            err.to_string(),
            format!("input manifest omits required invariant: {}", REQUIRED_INVARIANT_IDS[4])
        );
        Ok(())
    }

    #[test]
    fn ledger_validation_reveals_each_error() -> Result<()> {
        let fixture = make_fixture()?;
        let input: InputManifest = serde_json::from_slice(&fs::read(&fixture.manifest)?)?;

        let external = fs::read(&fixture.ledger)?;
        let canonical =
            canonical_ledger(&fixture.repo, &external, &input, &fixture.base, &fixture.source)?;
        assert_eq!(
            canonical,
            canonical_json(&serde_json::from_slice::<serde_json::Value>(&external)?)?
        );

        let wrong_release = br#"{"schema_version":"v0.18_reconciliation.v1","release":"9.9.9","blockers":[],"decisions":[{"path":"docs/old.md","status":"resolved"}]}"#;
        let err =
            canonical_ledger(&fixture.repo, wrong_release, &input, &fixture.base, &fixture.source)
                .err()
                .ok_or_else(|| eyre!("wrong release must fail"))?;
        assert_eq!(err.to_string(), "ledger release does not match input manifest release");

        let blocked = br#"{"schema_version":"v0.18_reconciliation.v1","release":"0.18.0-rc.1","blockers":["open"],"decisions":[{"path":"docs/old.md","status":"resolved"}]}"#;
        let err = canonical_ledger(&fixture.repo, blocked, &input, &fixture.base, &fixture.source)
            .err()
            .ok_or_else(|| eyre!("blocked ledger must fail"))?;
        assert_eq!(err.to_string(), "ledger has blockers; reconciliation is not blocker-free");

        let stale = format!(
            r#"{{"schema_version":2,"source":"{}","boundary":"{}","target":"{}","population_digest":"{}","blockers":[],"entries":[]}}"#,
            fixture.base,
            fixture.base,
            fixture.base,
            sha256_hex(b"fixture population")
        );
        let err = canonical_ledger(
            &fixture.repo,
            stale.as_bytes(),
            &input,
            &fixture.base,
            &fixture.source,
        )
        .err()
        .ok_or_else(|| eyre!("stale native ledger must fail"))?;
        assert_eq!(err.to_string(), "native ledger source does not match resolved S");

        let bad_digest = format!(
            r#"{{"schema_version":2,"source":"{}","boundary":"{}","target":"{}","population_digest":"zz","blockers":[],"entries":[]}}"#,
            fixture.source, fixture.base, fixture.base
        );
        let err = canonical_ledger(
            &fixture.repo,
            bad_digest.as_bytes(),
            &input,
            &fixture.base,
            &fixture.source,
        )
        .err()
        .ok_or_else(|| eyre!("bad digest must fail"))?;
        assert_eq!(
            err.to_string(),
            "native ledger population_digest must be a bare sha256 hex digest"
        );
        Ok(())
    }

    #[test]
    fn content_resolution_reveals_each_source() -> Result<()> {
        let fixture = make_fixture()?;
        let (_, swarm_sha) = tree_entry(&fixture.repo, &fixture.source, "app/main.pl")?
            .ok_or_else(|| eyre!("swarm entry"))?;
        let (_, release_sha) = tree_entry(&fixture.repo, &fixture.base, "README.md")?
            .ok_or_else(|| eyre!("release entry"))?;

        let swarm = Translation {
            from: "app/main.pl".to_string(),
            to: "app/main.pl".to_string(),
            content: ContentSource::Swarm {},
            source_sha256: None,
            expected_sha256: None,
        };
        assert_eq!(
            resolve_content(&fixture.repo, &swarm, &fixture.base, &fixture.source)?,
            ("100644".to_string(), swarm_sha.clone())
        );

        let release = Translation {
            from: "docs/old.md".to_string(),
            to: "docs/old.md".to_string(),
            content: ContentSource::Release { path: Some("README.md".to_string()) },
            source_sha256: None,
            expected_sha256: None,
        };
        assert_eq!(
            resolve_content(&fixture.repo, &release, &fixture.base, &fixture.source)?,
            ("100644".to_string(), release_sha.clone())
        );

        let blob = Translation {
            from: "bin/run.sh".to_string(),
            to: "bin/run.sh".to_string(),
            content: ContentSource::Blob { sha: swarm_sha.clone() },
            source_sha256: None,
            expected_sha256: None,
        };
        assert_eq!(
            resolve_content(&fixture.repo, &blob, &fixture.base, &fixture.source)?,
            ("100755".to_string(), swarm_sha.clone())
        );

        let inline = Translation {
            from: "docs/old.md".to_string(),
            to: "docs/brand-new.md".to_string(),
            content: ContentSource::Inline { text: "fresh\n".to_string() },
            source_sha256: None,
            expected_sha256: None,
        };
        let (mode, sha) = resolve_content(&fixture.repo, &inline, &fixture.base, &fixture.source)?;
        assert_eq!(mode, "100644");
        assert_eq!(blob_sha256(&fixture.repo, &sha)?, sha256_hex(b"fresh\n"));

        let not_blob = Translation {
            from: "docs/old.md".to_string(),
            to: "docs/old.md".to_string(),
            content: ContentSource::Blob { sha: fixture.source.clone() },
            source_sha256: None,
            expected_sha256: None,
        };
        let err = resolve_content(&fixture.repo, &not_blob, &fixture.base, &fixture.source)
            .err()
            .ok_or_else(|| eyre!("commit-as-blob must fail"))?;
        assert_eq!(err.to_string(), format!("content blob {} is not a blob", fixture.source));
        Ok(())
    }

    #[test]
    fn project_and_verify_reveal_exact_errors() -> Result<()> {
        // R == S fails before any file is read.
        let fixture = make_fixture()?;
        let mut same = config(&fixture, out_path(&fixture, "out-same")?);
        same.source = same.base.clone();
        let err = project(same).err().ok_or_else(|| eyre!("R == S must fail"))?;
        assert_eq!(err.to_string(), "base (R) and source (S) must differ");

        // Empty commit message fails.
        let fixture = make_fixture()?;
        fs::write(&fixture.message, "")?;
        let err = project(config(&fixture, out_path(&fixture, "out-empty-msg")?))
            .err()
            .ok_or_else(|| eyre!("empty message must fail"))?;
        assert_eq!(err.to_string(), "commit message file must not be empty");

        // A second projection into the same out-dir refuses to overwrite.
        let fixture = make_fixture()?;
        let out = out_path(&fixture, "out-twice")?;
        project(config(&fixture, out.clone()))?;
        let err = project(config(&fixture, out.clone()))
            .err()
            .ok_or_else(|| eyre!("second projection must fail"))?;
        assert_eq!(
            err.to_string(),
            format!("refusing to overwrite existing packet.yaml in {}", out.display())
        );

        // verify-join against a wrong expected tree fails with the exact diff.
        let receipt: serde_json::Value =
            serde_json::from_slice(&fs::read(out.join("projection-receipt.json"))?)?;
        let join =
            receipt["pr_head_join_sha"].as_str().ok_or_else(|| eyre!("join sha"))?.to_string();
        let err = verify_join(VerifyJoinConfig {
            base: fixture.base.clone(),
            source: fixture.source.clone(),
            join: join.clone(),
            manifest: out.join("projection-manifest.json"),
            expected_tree: fixture.base.clone(),
            working_directory: Some(fixture.repo.clone()),
        })
        .err()
        .ok_or_else(|| eyre!("wrong expected tree must fail"))?;
        assert_eq!(
            err.to_string(),
            format!(
                "projected tree {} != expected {}",
                receipt["expected_projected_tree"].as_str().ok_or_else(|| eyre!("tree"))?,
                fixture.base
            )
        );

        // verify-landed rejects a join that is not an ancestor of the merge.
        let err = verify_landed(VerifyLandedConfig {
            base: fixture.base.clone(),
            source: fixture.source.clone(),
            join,
            merge: fixture.source.clone(),
            master: fixture.base.clone(),
            working_directory: Some(fixture.repo.clone()),
        })
        .err()
        .ok_or_else(|| eyre!("non-ancestor join must fail"))?;
        assert_eq!(err.to_string(), "J is not an ancestor of M");

        // A commit this checkout does not hold proves nothing either way.
        let refusal = || "J is not an ancestor of M".to_string();
        let err = require_ancestor(&fixture.repo, &"1".repeat(40), &fixture.source, refusal)
            .err()
            .ok_or_else(|| eyre!("missing history must fail"))?
            .to_string();
        assert!(err.starts_with("J is not an ancestor of M: ancestry is undecided"), "{err}");
        Ok(())
    }

    #[test]
    fn review_wave_regressions_fail_closed() -> Result<()> {
        // Native ledger without a blockers array must not pass as
        // blocker-free (Graphite, PR #19195).
        let fixture = make_fixture()?;
        let input: InputManifest = serde_json::from_slice(&fs::read(&fixture.manifest)?)?;
        for blockers in [r#""blockers":"open","#, ""] {
            let native = format!(
                r#"{{"schema_version":2,"source":"{}","boundary":"{}","target":"{}","population_digest":"{}",{}"entries":[]}}"#,
                fixture.source,
                fixture.base,
                fixture.base,
                sha256_hex(b"fixture population"),
                blockers
            );
            let err = canonical_ledger(
                &fixture.repo,
                native.as_bytes(),
                &input,
                &fixture.base,
                &fixture.source,
            )
            .err()
            .ok_or_else(|| eyre!("native ledger with non-array blockers must fail"))?;
            assert_eq!(err.to_string(), "native ledger blockers must be an array");
        }

        // S carrying an earlier control set is refused before generation
        // (CodeRabbit, PR #19195).
        let mut fixture = make_fixture()?;
        fixture.source = commit_files_with_modes(
            &fixture.repo,
            &[
                ("app/main.pl", "use strict;\n", "100644"),
                ("docs/old.md", "old docs\n", "100644"),
                ("tmp/skip.txt", "scratch\n", "100644"),
                (".github/workflows/ci.yml", "name: CI\n", "100644"),
                ("bin/run.sh", "echo old\n", "100755"),
                (".github/publication-sync/packet.yaml", "stale\n", "100644"),
            ],
            "S with controls\n",
        )?;
        let err = project(config(&fixture, out_path(&fixture, "out-controls")?))
            .err()
            .ok_or_else(|| eyre!("control-carrying S must fail"))?;
        assert_eq!(
            err.to_string(),
            "source S already contains publication-sync control files under .github/publication-sync/; refusing to project"
        );

        // ls-tree lookups are root-relative even from a subdirectory
        // (CodeRabbit, PR #19195).
        let fixture = make_fixture()?;
        let subdir = fixture.repo.join("app");
        fs::create_dir_all(&subdir)?;
        assert_eq!(
            list_files(&subdir, &fixture.source)?,
            list_files(&fixture.repo, &fixture.source)?
        );
        assert_eq!(
            tree_entry(&subdir, &fixture.source, "docs/old.md")?,
            tree_entry(&fixture.repo, &fixture.source, "docs/old.md")?
        );
        Ok(())
    }

    #[test]
    fn core_join_rederives_from_join() -> Result<()> {
        // verify-join must not need J0 in the local object database: J0
        // re-derives from J's parents, message, identity, and the
        // projected tree (CodeRabbit, PR #19195).
        let fixture = make_fixture()?;
        let out = out_path(&fixture, "out-rederive")?;
        project(config(&fixture, out.clone()))?;
        let receipt: serde_json::Value =
            serde_json::from_slice(&fs::read(out.join("projection-receipt.json"))?)?;
        let join =
            receipt["pr_head_join_sha"].as_str().ok_or_else(|| eyre!("join sha"))?.to_string();
        let core =
            receipt["core_sync_join_sha"].as_str().ok_or_else(|| eyre!("core sha"))?.to_string();
        let projected = receipt["expected_projected_tree"]
            .as_str()
            .ok_or_else(|| eyre!("projected tree"))?
            .to_string();
        assert_eq!(rederive_core_join(&fixture.repo, &join, &projected)?, core);

        // verify-landed reports the publication-head mismatch exactly.
        let err = verify_landed(VerifyLandedConfig {
            base: fixture.base.clone(),
            source: fixture.source.clone(),
            join: join.clone(),
            merge: join.clone(),
            master: fixture.base.clone(),
            working_directory: Some(fixture.repo.clone()),
        })
        .err()
        .ok_or_else(|| eyre!("master mismatch must fail"))?;
        assert_eq!(
            err.to_string(),
            format!("current publication head {} != M {}", fixture.base, join)
        );
        Ok(())
    }

    #[test]
    fn rederive_preserves_non_utf8_message() -> Result<()> {
        // J0 reconstruction must not decode the commit message: legacy
        // encodings survive byte-for-byte (CodeRabbit, PR #19195).
        let fixture = make_fixture()?;
        let make_commit = |tree: &str| -> Result<String> {
            let mut command = xtask::git_environment::isolate(Command::new("git"));
            command
                .current_dir(&fixture.repo)
                .args(["commit-tree", tree])
                .env("GIT_AUTHOR_NAME", "A U Thor")
                .env("GIT_AUTHOR_EMAIL", "a@example.com")
                .env("GIT_COMMITTER_NAME", "A U Thor")
                .env("GIT_COMMITTER_EMAIL", "a@example.com")
                .env("GIT_AUTHOR_DATE", "1700000000 +0000")
                .env("GIT_COMMITTER_DATE", "1700000000 +0000")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped());
            let mut child = command.spawn()?;
            use std::io::Write;
            child.stdin.take().ok_or_else(|| eyre!("stdin"))?.write_all(b"release \x80\xff\n")?;
            let out = child.wait_with_output()?;
            Ok(String::from_utf8(out.stdout)?.trim().to_string())
        };
        let source_tree =
            git_fixture(&fixture.repo, &["rev-parse", &format!("{}^{{tree}}", fixture.source)])?;
        let base_tree =
            git_fixture(&fixture.repo, &["rev-parse", &format!("{}^{{tree}}", fixture.base)])?;
        let join = make_commit(&source_tree)?;
        let expected = make_commit(&base_tree)?;
        assert_eq!(rederive_core_join(&fixture.repo, &join, &base_tree)?, expected);
        Ok(())
    }

    #[test]
    fn missing_exclusion_target_fails_closed() -> Result<()> {
        let fixture = make_fixture()?;
        let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&fixture.manifest)?)?;
        value["exclusions"] = serde_json::json!(["nope/missing.txt"]);
        fs::write(&fixture.manifest, serde_json::to_vec(&value)?)?;
        let out = fixture.repo.parent().ok_or_else(|| eyre!("parent"))?.join("out-missing");
        let error = project(config(&fixture, out)).expect_err("missing exclusion must fail");
        assert!(error.to_string().contains("matches nothing"), "unexpected error: {error}");
        Ok(())
    }
}
