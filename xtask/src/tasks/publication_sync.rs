//! `cargo xtask publication-sync plan` — validate a `publication_sync_manifest.v1`
//! against its declared inputs and emit a deterministic `pass|blocked|not_proven`
//! receipt (#7972, controller #6356).
//!
//! Planning is read-only. It resolves nothing from Git, mutates no branch or
//! tree, and writes only the receipt. The projection engine, the join, and the
//! landed-wrapper proofs are owned by #7973 and consume the typed model here
//! rather than re-parsing the manifest.
//!
//! The manifest's default projection basis is the complete prepared swarm tree
//! `S`; every intended difference from `S` requires exactly one declared row.

use color_eyre::eyre::{Context, Result, bail, eyre};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

use super::file_policy::{self, AllowEntry};
use super::sync_divergence::{Verdict, is_product_or_test_path};

const MANIFEST_SCHEMA_VERSION: &str = "publication_sync_manifest.v1";
const SOURCE_MANIFEST_SCHEMA_VERSION: &str = "source_sync_manifest.v1";
const RECEIPT_SCHEMA_VERSION: u32 = 1;

/// The `sync-divergence` receipt version this planner consumes. Pinned so a
/// receipt from another version cannot silently authorize a projection.
const RECONCILIATION_RECEIPT_SCHEMA_VERSION: u32 = 2;

/// The live-control receipt contract this planner consumes. A `live_receipt`
/// must be one of these: byte identity proves the file did not change, never
/// that it observed anything.
const LIVE_CONTROL_RECEIPT_SCHEMA_VERSION: &str = "publication_live_control_receipt.v1";

/// The typed live-control observation. Unknown fields fail closed so an
/// unrelated document cannot masquerade as an observation.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct LiveControlReceipt {
    schema_version: String,
    control: String,
    repository: String,
    release: String,
    result: LiveResult,
    observed_at: String,
    observation_method: String,
    observation_authority: String,
    observed_state: serde_json::Map<String, Value>,
}

/// Release inputs every manifest must bind. A missing id is not provable and a
/// foreign id fails closed at the schema boundary.
const REQUIRED_INPUT_IDS: [InputId; 6] = [
    InputId::Reconciliation,
    InputId::PreparedTopology,
    InputId::ReleaseNoteCatalog,
    InputId::PublishedApiAudit,
    InputId::PublicClaims,
    InputId::ReleaseIntegrity,
];

/// Arguments for the read-only planning pass.
pub struct PlanConfig {
    /// Candidate `publication_sync_manifest.v1` document.
    pub manifest: PathBuf,
    /// Repository root used to resolve the manifest's repository-relative input paths.
    pub repo_root: PathBuf,
    /// Output plan receipt JSON, written even when the verdict blocks promotion.
    pub receipt: PathBuf,
}

// ---------------------------------------------------------------------------
// Typed manifest model
// ---------------------------------------------------------------------------

/// The typed projection manifest. Unknown fields fail closed so a stale or
/// foreign manifest shape cannot masquerade as `publication_sync_manifest.v1`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    schema_version: String,
    release: String,
    track: Track,
    prepared_swarm_sha: String,
    release_base_sha: String,
    publication_repository: String,
    planned_at: String,
    default_action: DefaultAction,
    inputs: Vec<ManifestInput>,
    paths: Vec<PathRow>,
    invariants: Vec<Invariant>,
    live_controls: LiveControls,
    expected_projected_tree: String,
    blockers: Vec<Blocker>,
}

/// Closed profile selection. The historical release model is retained intact.
/// Source shape recognition never grants product, source-control or release proof.
pub enum ProjectionManifest {
    Release(Manifest),
    Source(SourceManifest),
}

/// Engineering source identity and opaque producer bindings. Projection mechanics
/// continue to use `PathRow`, `DefaultAction`, and `Blocker` from this one model.
/// Authentication and producer semantics must be implemented before admission.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceManifest {
    schema_version: String,
    profile: SourceProfile,
    direction: SourceDirection,
    source_repository: String,
    source_ref: String,
    destination_repository: String,
    destination_ref: String,
    reconciliation_base_sha: String,
    destination_base_sha: String,
    swarm_source_sha: String,
    planned_at: String,
    default_action: DefaultAction,
    inputs: Vec<SourceInput>,
    paths: Vec<PathRow>,
    expected_projected_tree: String,
    blockers: Vec<Blocker>,
    published_channels: Vec<String>,
    release_cut: bool,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum SourceProfile {
    Source,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum SourceDirection {
    SwarmToPublic,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum SourceInputId {
    Reconciliation,
    ProductProof,
    ProjectionPolicy,
    ProtectedSourceControls,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SourceInput {
    id: SourceInputId,
    path: String,
    digest: String,
}

/// Alias guards must read only path-bearing fields before strict validation.
/// Extra invalid claims cannot make declared input paths disappear from the guard.
#[derive(Deserialize)]
struct ProjectionAliasPaths {
    inputs: Vec<ProjectionAliasInput>,
    paths: Vec<ProjectionAliasRow>,
}

#[derive(Deserialize)]
struct ProjectionAliasInput {
    path: String,
}

#[derive(Deserialize)]
struct ProjectionAliasRow {
    path: String,
    authority_ref: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Track {
    PublicBeta,
    ReleaseCandidate,
    Stable,
}

impl Track {
    fn as_str(self) -> &'static str {
        match self {
            Track::PublicBeta => "public-beta",
            Track::ReleaseCandidate => "release-candidate",
            Track::Stable => "stable",
        }
    }
}

/// The projection basis is always the complete prepared swarm tree; the token
/// exists so a manifest cannot silently adopt a different basis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum DefaultAction {
    TakeSwarm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum InputId {
    Reconciliation,
    PreparedTopology,
    ReleaseNoteCatalog,
    PublishedApiAudit,
    PublicClaims,
    ReleaseIntegrity,
}

impl InputId {
    fn as_str(self) -> &'static str {
        match self {
            InputId::Reconciliation => "reconciliation",
            InputId::PreparedTopology => "prepared_topology",
            InputId::ReleaseNoteCatalog => "release_note_catalog",
            InputId::PublishedApiAudit => "published_api_audit",
            InputId::PublicClaims => "public_claims",
            InputId::ReleaseIntegrity => "release_integrity",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ManifestInput {
    id: InputId,
    path: String,
    digest: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PathRow {
    path: String,
    action: Action,
    class: Class,
    source_digest: Option<String>,
    release_base_digest: Option<String>,
    expected_public_digest: Option<String>,
    reason: String,
    authority_ref: String,
    invalidation: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Translate,
    PreserveRelease,
    DropSwarmOnly,
    Regenerate,
}

impl Action {
    fn as_str(self) -> &'static str {
        match self {
            Action::Translate => "translate",
            Action::PreserveRelease => "preserve_release",
            Action::DropSwarmOnly => "drop_swarm_only",
            Action::Regenerate => "regenerate",
        }
    }

    /// Actions whose published bytes do not derive from the prepared swarm
    /// content at that path: the path is dropped, replaced by the release
    /// base's version, or regenerated from elsewhere. These are the operations
    /// that can hide product or test work.
    ///
    /// `translate` is deliberately excluded. A translation still derives from
    /// `S` at that path — #6356 contemplates translating "source comments that
    /// ship through installers, extension or artifacts" — so it is constrained
    /// by class instead of forbidden outright.
    fn displaces_swarm_content(self) -> bool {
        matches!(self, Action::DropSwarmOnly | Action::PreserveRelease | Action::Regenerate)
    }
}

/// Whether this row's published bytes stop deriving from `S` at that path.
///
/// The action alone does not decide it. `translate` is excluded by action —
/// a translation still derives from `S` — but `release_lineage` class means the
/// content's lineage is release-owned, so the row substitutes release content
/// whatever the action says. That is the "constrained by class instead of
/// forbidden outright" case the action's own doc comment describes.
///
/// One definition, because validation and the receipt must agree. They did not:
/// validation used this rule while the receipt recorded only the action half,
/// so a `translate` / `release_lineage` row was protected as displacing and then
/// reported to consumers as not displacing.
fn row_displaces_swarm_content(row: &PathRow) -> bool {
    row.action.displaces_swarm_content() || row.class == Class::ReleaseLineage
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Class {
    RepositoryContext,
    BranchContext,
    IssueReference,
    PublicClaim,
    ReleaseLineage,
    Governance,
    Generated,
}

impl Class {
    fn as_str(self) -> &'static str {
        match self {
            Class::RepositoryContext => "repository_context",
            Class::BranchContext => "branch_context",
            Class::IssueReference => "issue_reference",
            Class::PublicClaim => "public_claim",
            Class::ReleaseLineage => "release_lineage",
            Class::Governance => "governance",
            Class::Generated => "generated",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Invariant {
    id: InvariantId,
    sources: Vec<InputId>,
    result: Verdict,
    evidence: Vec<Evidence>,
}

/// The cross-file invariants #6356 requires a projection to settle. The set is
/// closed and exhaustively required: an invented identifier cannot stand in for
/// a required one, and omitting one cannot be hidden by declaring another twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum InvariantId {
    ArtifactReachability,
    EffectiveVersionIdentity,
    PublicClaimStrength,
    GovernanceTimeState,
    ReleaseLineageCompleteness,
}

impl InvariantId {
    fn as_str(self) -> &'static str {
        match self {
            InvariantId::ArtifactReachability => "artifact_reachability",
            InvariantId::EffectiveVersionIdentity => "effective_version_identity",
            InvariantId::PublicClaimStrength => "public_claim_strength",
            InvariantId::GovernanceTimeState => "governance_time_state",
            InvariantId::ReleaseLineageCompleteness => "release_lineage_completeness",
        }
    }
}

/// Every invariant #6356 names. A manifest must settle all of them.
const REQUIRED_INVARIANT_IDS: [InvariantId; 5] = [
    InvariantId::ArtifactReachability,
    InvariantId::EffectiveVersionIdentity,
    InvariantId::PublicClaimStrength,
    InvariantId::GovernanceTimeState,
    InvariantId::ReleaseLineageCompleteness,
];

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LiveControls {
    branch_rules: LiveControl,
    environments: LiveControl,
    quality_exceptions: LiveControl,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LiveControl {
    result: LiveResult,
    /// How old an observation may be, relative to the manifest's `planned_at`,
    /// and still prove this control.
    max_observation_age_days: i64,
    evidence: Vec<Evidence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum LiveResult {
    Proven,
    Blocked,
    NotProven,
}

impl LiveResult {
    fn as_str(self) -> &'static str {
        match self {
            LiveResult::Proven => "proven",
            LiveResult::Blocked => "blocked",
            LiveResult::NotProven => "not_proven",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    kind: EvidenceKind,
    reference: String,
    /// Required for `live_receipt`, which the planner resolves and hashes; the
    /// label alone never proves a live control. `null` for the other roles,
    /// whose references are documents and rulings, not observed artifacts.
    digest: Option<String>,
}

/// Evidence roles. A checked-in file proves what the repository says, never
/// what the live GitHub control plane currently enforces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum EvidenceKind {
    LiveReceipt,
    RepositorySource,
    ReviewRuling,
}

impl EvidenceKind {
    fn as_str(self) -> &'static str {
        match self {
            EvidenceKind::LiveReceipt => "live_receipt",
            EvidenceKind::RepositorySource => "repository_source",
            EvidenceKind::ReviewRuling => "review_ruling",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Blocker {
    code: String,
    message: String,
    owner: String,
}

/// The typed view of a `sync-divergence` v2 reconciliation receipt.
///
/// Unknown fields stay tolerated — `sync_divergence` owns this shape and may add
/// to it within a version — but every field that identifies the document as its
/// output is required, and the three subject roles are pinned to the constants
/// it writes.
///
/// Reading only `schema_version`, `verdict` and two commits admitted a
/// four-field document no `sync-divergence` run can emit. The declared digest
/// does not close that gap: it binds the bytes the manifest points at, and an
/// author who forges the receipt declares the forgery's digest too. This is the
/// same hole the live-control contract closed, and the same repair — require the
/// document to prove it is what it claims to be.
///
/// The six commit arrays are deliberately *not* required. They are payload
/// rather than identity: a real reconciliation with nothing to report writes
/// them empty, and anyone who can forge `subjects` can write `[]` six times, so
/// requiring them would add unread fields without adding discrimination.
#[derive(Debug, Clone, Deserialize)]
struct ReconciliationReceipt {
    schema_version: u32,
    verdict: Verdict,
    subjects: ReconciliationSubjects,
    ledger: String,
    population_digest: String,
}

/// All three subjects, because `sync_divergence` always writes all three. A
/// document carrying only `source` and `target` is not one of its receipts.
#[derive(Debug, Clone, Deserialize)]
struct ReconciliationSubjects {
    source: ReconciliationSubject,
    boundary: ReconciliationSubject,
    target: ReconciliationSubject,
}

#[derive(Debug, Clone, Deserialize)]
struct ReconciliationSubject {
    role: String,
    input: String,
    commit: Option<String>,
}

/// The role `sync_divergence` writes for each reconciliation subject, in the
/// order this planner checks them. Structure alone is not provenance: a document
/// can carry every field the producer emits and still describe other subjects.
const RECONCILIATION_SUBJECT_ROLES: [(&str, &str); 3] = [
    ("source", "patch_equivalence_upstream"),
    ("boundary", "history_limit"),
    ("target", "release_head"),
];

// ---------------------------------------------------------------------------
// Receipt
// ---------------------------------------------------------------------------

/// The plan receipt. It deliberately carries no local filesystem path: the
/// manifest's identity is its canonical digest, so two runs over the same
/// manifest reached through different absolute or relative paths produce
/// byte-identical receipts.
///
/// The identity fields are optional because a manifest that fails to parse or
/// to validate against the published schema still gets a machine-readable
/// `not_proven` receipt naming why, rather than only a process exit code.
#[derive(Debug, Serialize)]
struct Receipt {
    schema_version: u32,
    manifest_digest: Option<String>,
    manifest_schema_version: Option<String>,
    release: Option<String>,
    track: Option<String>,
    prepared_swarm_sha: Option<String>,
    release_base_sha: Option<String>,
    expected_projected_tree: Option<String>,
    verdict: Verdict,
    inputs: Vec<ReceiptInput>,
    rows: Vec<ReceiptRow>,
    invariants: Vec<ReceiptInvariant>,
    live_controls: Vec<ReceiptLiveControl>,
    /// Every `#NNNN` the manifest cites, as row authority or as a review
    /// ruling. Planning is offline and deterministic, so it validates the
    /// shape of these references but cannot resolve them against GitHub.
    /// Exporting them lets a consumer that does have network access — CI, or
    /// the projection gate — resolve them without re-parsing the manifest.
    cited_issue_references: Vec<String>,
    findings: Vec<Finding>,
}

impl Receipt {
    /// A receipt for a manifest that never reached evaluation.
    fn unevaluated(manifest_digest: Option<String>, finding: Finding) -> Self {
        Self {
            schema_version: RECEIPT_SCHEMA_VERSION,
            manifest_digest,
            manifest_schema_version: None,
            release: None,
            track: None,
            prepared_swarm_sha: None,
            release_base_sha: None,
            expected_projected_tree: None,
            verdict: Verdict::NotProven,
            inputs: Vec::new(),
            rows: Vec::new(),
            invariants: Vec::new(),
            live_controls: Vec::new(),
            cited_issue_references: Vec::new(),
            findings: vec![finding],
        }
    }
}

#[derive(Debug, Serialize)]
struct ReceiptInput {
    id: String,
    path: String,
    declared_digest: String,
    observed_digest: Option<String>,
}

#[derive(Debug, Serialize)]
struct ReceiptRow {
    path: String,
    action: String,
    class: String,
    displaces_swarm_content: bool,
}

#[derive(Debug, Serialize)]
struct ReceiptInvariant {
    id: String,
    result: Verdict,
}

#[derive(Debug, Serialize)]
struct ReceiptLiveControl {
    control: String,
    result: String,
}

/// A validation outcome. Findings are accumulated, sorted and deduplicated so a
/// single pass reports every violation deterministically.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct Finding {
    code: String,
    message: String,
    owner: String,
}

/// Accumulates findings and the dominant verdict. `not_proven` dominates
/// `blocked`: an unverifiable manifest cannot be reported as a known hard stop.
#[derive(Debug, Default)]
struct PlanState {
    blocked: bool,
    not_proven: bool,
    findings: Vec<Finding>,
}

impl PlanState {
    fn block(&mut self, code: &str, message: impl Into<String>, owner: &str) {
        self.blocked = true;
        self.push(code, message, owner);
    }

    fn not_proven(&mut self, code: &str, message: impl Into<String>, owner: &str) {
        self.not_proven = true;
        self.push(code, message, owner);
    }

    fn push(&mut self, code: &str, message: impl Into<String>, owner: &str) {
        self.findings.push(Finding {
            code: code.to_string(),
            message: message.into(),
            owner: owner.to_string(),
        });
    }

    fn verdict(&self) -> Verdict {
        if self.not_proven {
            Verdict::NotProven
        } else if self.blocked {
            Verdict::Blocked
        } else {
            Verdict::Pass
        }
    }

    fn finish(mut self) -> (Verdict, Vec<Finding>) {
        let verdict = self.verdict();
        self.findings.sort();
        self.findings.dedup();
        (verdict, self.findings)
    }
}

// ---------------------------------------------------------------------------
// Canonical serialization and digests
// ---------------------------------------------------------------------------

/// Canonical JSON: object keys sorted, no insignificant whitespace, arrays kept
/// in declared order. The digest is therefore insensitive to formatting and key
/// order but sensitive to structure — moving a value between fields or rows
/// changes the digest even when the multiset of values is unchanged.
///
/// This is deliberately not `ci_route_plan::canonical::canonical_json`. That
/// encoder owns the `ci_route_plan.v1` contract, which spells an absent
/// optional as an omitted key and fails closed on any `null`. This manifest
/// spells absence as an explicit `null` — the schema requires every digest key
/// to be present so an author must state "absent from S/R" deliberately rather
/// than leave it unsaid — so the two contracts cannot share one encoder. They
/// agree on the properties they share: sorted keys, declared array order, and
/// no insignificant whitespace. (They are also in different crates: the
/// `ci_route_plan` encoder is `pub(crate)` in the xtask library, and tasks live
/// in the xtask binary.)
fn canonical_json(value: &Value, out: &mut String) -> Result<()> {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            out.push('{');
            for (index, (key, entry)) in sorted.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                let encoded = serde_json::to_string(key).context("encoding canonical JSON key")?;
                out.push_str(&encoded);
                out.push(':');
                canonical_json(entry, out)?;
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                canonical_json(item, out)?;
            }
            out.push(']');
        }
        scalar => {
            let encoded =
                serde_json::to_string(scalar).context("encoding canonical JSON scalar")?;
            out.push_str(&encoded);
        }
    }
    Ok(())
}

/// Deterministic `sha256:` digest over the canonical form of a JSON document.
fn canonical_digest(value: &Value) -> Result<String> {
    let mut canonical = String::new();
    canonical_json(value, &mut canonical)?;
    Ok(sha256_digest(canonical.as_bytes()))
}

/// Lowercase `sha256:<64 hex>` over raw bytes.
fn sha256_digest(raw: &[u8]) -> String {
    let mut rendered = String::from("sha256:");
    for byte in Sha256::digest(raw) {
        // Writing to a String cannot fail; the result is discarded deliberately
        // rather than unwrapped so this stays panic-free.
        let _ = write!(rendered, "{byte:02x}");
    }
    rendered
}

// ---------------------------------------------------------------------------
// Path validation
// ---------------------------------------------------------------------------

/// Repository-relative POSIX path with no traversal, root anchor, backslash or
/// empty segment. Planning resolves these against the repository root, so a
/// permissive form would let a manifest read outside the checkout.
fn valid_repository_path(path: &str) -> bool {
    if path.is_empty() || path.contains('\\') || path.starts_with('/') || path.ends_with('/') {
        return false;
    }
    path.split('/').all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// True when `candidate` lies underneath `parent` as a directory prefix.
fn is_path_prefix(parent: &str, candidate: &str) -> bool {
    candidate.len() > parent.len()
        && candidate.starts_with(parent)
        && candidate.as_bytes().get(parent.len()) == Some(&b'/')
}

// ---------------------------------------------------------------------------
// Product surface authority
// ---------------------------------------------------------------------------

/// Which paths carry product or test work, and may therefore never be withheld
/// from publication.
///
/// `sync_divergence::is_product_or_test_path` recognizes source code by segment
/// and extension. That is a floor, not the whole surface: shipped product also
/// includes non-Rust editor clients and packaging metadata such as
/// `clients/sublime/LSP-perllsp/plugin.py` and `clients/lite-xl/compose.lua`,
/// which no source-extension heuristic can see. The repository already
/// classifies those files in `policy/non-rust-allowlist.toml`, so that ledger is
/// consulted as the authority rather than growing a second hand-maintained list
/// here.
struct ProductSurface {
    entries: Vec<AllowEntry>,
    /// `false` when the ledger could not be read, in which case exclusions
    /// cannot be checked and every withholding row is `not_proven`.
    available: bool,
}

impl ProductSurface {
    fn load(repo_root: &Path, state: &mut PlanState) -> Self {
        match file_policy::load_allowlist(repo_root) {
            // A ledger that parses is not yet a ledger that can answer. `allow`
            // carries `#[serde(default)]`, so an empty file, a truncated one, or
            // one whose table is named something else all deserialize cleanly
            // into zero entries. Treating that as an available authority is the
            // fail-open direction: `classify` would fall back to the path
            // heuristics alone, and a displacing row over non-source product
            // such as `clients/lite-xl/compose.lua` — no product segment, no
            // source extension, no Rust manifest — would read as unclassified
            // and pass.
            //
            // Nothing this planner is for can be established against an empty
            // ledger, so an empty one is unavailable rather than permissive.
            // This repository carries hundreds of entries; zero means the file
            // is not the ledger.
            Ok(allowlist) if allowlist.allow.is_empty() => {
                state.not_proven(
                    "product_surface_unavailable",
                    "policy/non-rust-allowlist.toml declares no entries, so it cannot be consulted as the product surface",
                    "release/ci",
                );
                Self { entries: Vec::new(), available: false }
            }
            Ok(allowlist) => Self {
                entries: allowlist
                    .allow
                    .into_iter()
                    .filter(|entry| !entry.retired)
                    .filter(entry_is_protected)
                    .collect(),
                available: true,
            },
            Err(error) => {
                state.not_proven(
                    "product_surface_unavailable",
                    format!(
                        "policy/non-rust-allowlist.toml could not be read, so publication exclusions cannot be checked against the product surface: {error}"
                    ),
                    "release/ci",
                );
                Self { entries: Vec::new(), available: false }
            }
        }
    }

    /// Build a surface from explicit `(path, classification)` pairs. Tests use
    /// this so a fixture's exclusion rules do not depend on the live allowlist
    /// evolving underneath them.
    #[cfg(test)]
    fn from_entries_for_test(rows: Vec<(&str, &str)>) -> Self {
        Self::from_expiring_entries_for_test(
            rows.into_iter().map(|(path, class)| (path, class, None)).collect(),
        )
    }

    /// As above, with an explicit ledger `surface` per row.
    #[cfg(test)]
    fn from_ledger_rows_for_test(rows: Vec<(&str, &str, &str)>) -> Self {
        let mut surface = Self::from_expiring_entries_for_test(
            rows.iter().map(|(path, class, _)| (*path, *class, None)).collect(),
        );
        for (entry, (_, _, ledger_surface)) in surface.entries.iter_mut().zip(rows) {
            entry.surface = ledger_surface.to_string();
        }
        surface.entries.retain(entry_is_protected);
        surface
    }

    /// As above, but each row is a glob rather than an exact path, so a broad
    /// entry that sweeps in several files can be exercised.
    #[cfg(test)]
    fn from_glob_rows_for_test(rows: Vec<(&str, &str, &str)>) -> Self {
        let mut surface = Self::from_expiring_entries_for_test(
            rows.iter().map(|(glob, class, _)| (*glob, *class, None)).collect(),
        );
        for (entry, (glob, _, ledger_surface)) in surface.entries.iter_mut().zip(rows) {
            entry.path = None;
            entry.glob = Some(glob.to_string());
            entry.surface = ledger_surface.to_string();
        }
        surface.entries.retain(entry_is_protected);
        surface
    }

    /// As above, with an explicit `expires` date per row.
    #[cfg(test)]
    fn from_expiring_entries_for_test(rows: Vec<(&str, &str, Option<&str>)>) -> Self {
        Self {
            entries: rows
                .into_iter()
                .map(|(path, classification, expires)| AllowEntry {
                    id: path.to_string(),
                    glob: None,
                    path: Some(path.to_string()),
                    kind: String::new(),
                    language: String::new(),
                    surface: String::new(),
                    classification: classification.to_string(),
                    owner: String::new(),
                    reason: String::new(),
                    covered_by: Vec::new(),
                    created: String::new(),
                    review_after: String::new(),
                    expires: expires.map(str::to_string),
                    broad_glob_reason: None,
                    retired: false,
                })
                .collect(),
            available: true,
        }
    }

    /// True when the repository treats `path` as product or test work.
    ///
    /// Three sources, because no single one is complete:
    ///
    /// 1. `is_product_or_test_path` recognizes source code by segment and
    ///    extension;
    /// 2. the non-Rust ledger classifies shipped non-source product such as
    ///    editor clients and packaging metadata;
    /// 3. Rust-family build manifests, which neither of the above can see —
    ///    the extension heuristic has no `toml` rule, and the non-Rust ledger
    ///    either excludes Rust-family files structurally or declines to protect
    ///    them. `Cargo.toml` and `Cargo.lock` define the product's crates and
    ///    pinned dependencies, so displacing them from publication changes what
    ///    is built.
    fn classify(&self, path: &str, evaluated_at: Option<chrono::NaiveDate>) -> SurfaceVerdict {
        if is_product_or_test_path(path) || is_rust_build_manifest(path) {
            return SurfaceVerdict::ProductOrTest;
        }
        // A row is subtree authority — the overlap rule forbids a second row
        // beneath it — so a row naming a directory displaces everything under
        // it. Testing only the row string would let `clients` or
        // `vscode-extension` drop every product file they contain while
        // matching no classifier itself.
        let mut expired = false;
        for entry in self.entries.iter().filter(|entry| {
            (entry_governs(entry, path)
                || entry.path.as_deref().is_some_and(|governed| is_path_prefix(path, governed)))
                // A broad `config` glob can sweep in prose it merely lives
                // beside. The LSP4IJ template entry says so itself: its
                // `broad_glob_reason` describes "a fixed directory of sibling
                // descriptors ... plus its maintainer README; the host requires
                // them to live together". Protecting the JSON descriptors is the
                // point; protecting a maintainer README would make
                // development-only prose undroppable, which is exactly what
                // publication is for.
                //
                // Only `config` is carved this way. `production` and `test` are
                // deliberate statements about every file they cover, prose
                // included, and are not weakened here.
                && !(entry.classification == "config" && is_prose_document(path))
        }) {
            match (entry.expires.as_deref().and_then(parse_date), evaluated_at) {
                // `file_policy` stops honouring an entry once it expires. Here
                // that cannot simply drop the row: an expired classification is
                // not evidence the file stopped being product, it is evidence
                // nobody has re-checked. Fail closed on the uncertainty instead
                // of silently protecting or silently allowing.
                (Some(expires), Some(evaluated)) if expires < evaluated => expired = true,
                _ => return SurfaceVerdict::ProductOrTest,
            }
        }
        if expired {
            return SurfaceVerdict::ClassificationExpired;
        }
        SurfaceVerdict::NotClassified
    }
}

/// What the product surface can say about one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SurfaceVerdict {
    ProductOrTest,
    /// Every matching classification has expired, so the answer is unknown.
    ClassificationExpired,
    NotClassified,
}

/// True when one ledger entry governs `candidate`, by exact path or glob.
///
/// Deliberately local rather than a shared helper in `file_policy`: that module
/// is a whole-tree policy surface, and widening it for this consumer would put
/// scope-sensitive churn in a file every concurrent change also touches. The
/// matching rule is mechanical, so a local copy carries no semantic authority.
fn entry_governs(entry: &AllowEntry, candidate: &str) -> bool {
    if let Some(path) = entry.path.as_deref() {
        return path == candidate;
    }
    // Same breadth rule as the ledger's own matcher (#9994): `*` does not
    // cross `/`, so a single-segment glob stays single-segment here too.
    match entry.glob.as_deref().map(glob::Pattern::new) {
        Some(Ok(pattern)) => file_policy::glob_matches_path(&pattern, candidate),
        _ => false,
    }
}

/// Surfaces whose files reach users. A publication projection may not displace
/// what the repository ships, whatever the ledger calls its classification.
const SHIPPED_SURFACES: [&str; 4] = ["release", "editor", "lsp", "dap"];

/// True when the ledger's own metadata says this entry is product, test, or
/// shipped tooling.
///
/// Classification alone is not enough: `install.sh` is classified `tooling`,
/// yet its own ledger reason calls it the "user-facing one-line installer".
/// Filtering on `production`/`test` would leave both public installers
/// droppable.
///
/// `config` on a shipped surface is protected for the same reason. The ledger
/// classifies functional configuration that way — `crates/*/features_sot.toml`
/// drives LSP capability claims, `integrations/lsp4ij/**` is the editor
/// integration itself, `dist-workspace.toml` and `.docker/**` construct the
/// release artifact — and displacing any of it ships a broken product just as
/// surely as dropping code. None of the twenty-one such entries is
/// publication-specific.
///
/// `documentation` deliberately stays out, on a shipped surface or anywhere
/// else: release notes and prose contracts are exactly what publication
/// legitimately translates, and protecting them would block the projection's
/// main legitimate job. Prose is translatable; functional configuration is not.
fn entry_is_protected(entry: &AllowEntry) -> bool {
    if entry.classification == "production" || entry.classification == "test" {
        return true;
    }
    SHIPPED_SURFACES.contains(&entry.surface.as_str())
        && matches!(entry.classification.as_str(), "tooling" | "generated" | "config")
}

/// A prose document, by extension.
///
/// Used only to carve prose out of broad `config` entries. Extension rather than
/// content because the ledger governs paths, and a path is all the planner has:
/// it never opens the file to decide what to protect.
fn is_prose_document(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').is_some_and(|(stem, extension)| {
        !stem.is_empty()
            && matches!(
                extension.to_ascii_lowercase().as_str(),
                "md" | "markdown" | "txt" | "rst" | "adoc"
            )
    })
}

/// Rust-family build and toolchain manifests at any depth.
///
/// Cargo's own configuration belongs here for the same reason `Cargo.toml`
/// does, and was missed for a different one. Its file name is `config.toml`, so
/// the name match below cannot see it, and unlike the rest of the Rust family it
/// *is* in the non-Rust ledger — as `non-rust-cargo-config`, `.cargo/**`,
/// declaring `surface = "tooling"`. That surface is outside `SHIPPED_SURFACES`,
/// so `entry_is_protected` drops the entry before `classify` consults the
/// ledger. All three sources therefore missed a file carrying `[build]
/// rustflags`, `[target.*]` linker selection and `[source]`/`[registries]`
/// replacement: displacing it changes what is built exactly as displacing
/// `Cargo.toml` does.
///
/// Only the two names Cargo actually reads, not everything under `.cargo/`. The
/// `mutants.toml` and `config.local.toml.example` living beside it are
/// development-only and stay droppable, which is what publication is for.
fn is_rust_build_manifest(path: &str) -> bool {
    if matches!(
        path.rsplit('/').next().unwrap_or(path),
        "Cargo.toml" | "Cargo.lock" | "rust-toolchain.toml" | "rust-toolchain"
    ) {
        return true;
    }
    is_cargo_configuration(path)
}

/// A `.cargo/config.toml` or `.cargo/config`, at the repository root or nested.
///
/// Matched on the parent directory rather than the file name alone, because
/// `config.toml` is far too common a name to protect wherever it appears.
fn is_cargo_configuration(path: &str) -> bool {
    let Some((parent, name)) = path.rsplit_once('/') else {
        return false;
    };
    matches!(name, "config.toml" | "config") && (parent == ".cargo" || parent.ends_with("/.cargo"))
}

// ---------------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------------

/// The published contract, compiled in so the command enforces exactly the
/// schema this repository ships rather than a Rust approximation of it.
const MANIFEST_SCHEMA: &str =
    include_str!("../../../schemas/publication_sync_manifest.v1.schema.json");
const SOURCE_MANIFEST_SCHEMA: &str =
    include_str!("../../../schemas/source_sync_manifest.v1.schema.json");

/// Validate a candidate manifest and write the plan receipt. Read-only: the
/// only file written is the receipt.
pub fn plan(config: PlanConfig) -> Result<()> {
    plan_with(config, resolve_checkout, resolve_tree_entry)
}

/// `plan` with the checkout resolver injected, so proof can exercise the real
/// entry point without depending on the test runner's working tree being a
/// checkout of the prepared swarm commit.
fn plan_with(config: PlanConfig, checkout: CheckoutResolver, tree: TreeProbe) -> Result<()> {
    let raw = fs::read(&config.manifest)
        .with_context(|| format!("reading manifest {}", config.manifest.display()))?;

    ensure_receipt_is_not_git_metadata(&config)?;
    ensure_receipt_does_not_alias_inputs(&config, &raw)?;

    let receipt = match build_receipt(&raw, &config.repo_root, checkout, tree) {
        Ok(receipt) => receipt,
        Err(failure) => Receipt::unevaluated(failure.manifest_digest, failure.finding),
    };
    write_receipt(&config.receipt, &receipt)?;

    match receipt.verdict {
        Verdict::Pass => {
            println!(
                "publication-sync: plan pass for release {} ({}); manifest digest {}",
                receipt.release.as_deref().unwrap_or("<unknown>"),
                receipt.track.as_deref().unwrap_or("<unknown>"),
                receipt.manifest_digest.as_deref().unwrap_or("<unknown>")
            );
            println!("publication-sync: manifest {}", config.manifest.display());
            println!("publication-sync: receipt {}", config.receipt.display());
            Ok(())
        }
        Verdict::Blocked => bail!(
            "publication-sync: plan blocked; see {}",
            display_findings(&receipt, &config.receipt)
        ),
        Verdict::NotProven => bail!(
            "publication-sync: plan not proven; see {}",
            display_findings(&receipt, &config.receipt)
        ),
    }
}

/// Refuse a receipt destination inside any of the repository's Git metadata.
///
/// `--receipt` is operator-chosen and `write_receipt` creates missing parents,
/// so a mistyped path can land inside Git's administrative state and be created
/// there. Overwriting it does not spoil one file: it can destroy the repository
/// the plan was asked to reason about. It is also self-defeating, because the
/// plan's own checkout-identity and worktree-integrity answers are read from
/// that metadata, so a receipt written there invalidates the evidence behind its
/// own verdict.
///
/// A linked worktree has **three** distinct metadata locations, and an earlier
/// version of this guard protected only the first (#14570 review, P1):
///
/// * `--absolute-git-dir` — the per-worktree *private* directory, which in a
///   linked worktree is `<common>/.git/worktrees/<name>`;
/// * `--git-common-dir` — the *shared* directory holding `refs`, `objects` and
///   `config`. It is **not** under the private directory, so a prefix test
///   against that alone leaves shared history writable. It can also answer
///   *relatively* (a plain `.git` from a main checkout), so it is resolved
///   against the root rather than the process working directory;
/// * `<root>/.git` itself — a directory in an ordinary checkout, but a pointer
///   *file* in a linked worktree, and that file is under neither of the above.
///   Replacing it detaches the worktree from its repository.
///
/// All three are guarded by identity and by subtree, so neither a non-canonical
/// spelling nor a symlink reaches them.
///
/// A root that is not a repository has no metadata to protect, so the guard
/// passes rather than failing closed — the checkout-identity validation is what
/// answers "is this a checkout at all", and it already reports `not_proven`
/// there.
fn ensure_receipt_is_not_git_metadata(config: &PlanConfig) -> Result<()> {
    let Some(destination) = canonical_target(&config.receipt) else {
        bail!(
            "publication-sync: refusing to write the receipt to {}, whose identity cannot be established",
            config.receipt.display()
        );
    };

    for root in git_metadata_roots(&config.repo_root) {
        let Some(root) = canonical_target(&root) else {
            continue;
        };
        if destination == root || destination.starts_with(&root) {
            bail!(
                "publication-sync: refusing to write the receipt to {}, which is Git metadata at {}",
                config.receipt.display(),
                root.display()
            );
        }
    }
    Ok(())
}

/// Every path that holds Git's administrative state for this root.
///
/// Deliberately a superset: the three locations overlap in an ordinary checkout
/// and diverge in a linked worktree, and a guard that resolved only one of them
/// would be correct in the common layout and wrong in the one the isolated
/// worktree route actually uses.
fn git_metadata_roots(repo_root: &Path) -> Vec<PathBuf> {
    // The worktree's own `.git`, whether directory or pointer file. Listed
    // unconditionally so a root whose Git queries fail still protects the name.
    let mut roots = vec![repo_root.join(".git")];

    for query in ["--absolute-git-dir", "--git-common-dir"] {
        let Some(raw) = git_output(repo_root, &["rev-parse", query]) else {
            continue;
        };
        let answer = raw.trim();
        if answer.is_empty() {
            continue;
        }
        let path = Path::new(answer);
        // `--git-common-dir` answers `.git` from a main checkout, so a bare
        // relative answer belongs to the root, not to wherever this process
        // happens to be running.
        roots.push(if path.is_absolute() { path.to_path_buf() } else { repo_root.join(path) });
    }
    roots
}

/// Refuse a receipt destination that is one of the files the plan reads.
///
/// The receipt is written after validation, so an aliasing destination would
/// overwrite the very manifest or evidence the verdict was computed from,
/// destroying the inputs needed to reproduce it. Comparison is on the canonical
/// identity from `canonical_target`, so a relative path, a symlinked directory,
/// a symlinked destination, or a destination whose directories do not exist yet
/// all resolve to the same identity as the file they name.
fn ensure_receipt_does_not_alias_inputs(config: &PlanConfig, raw: &[u8]) -> Result<()> {
    // Fail closed. A destination whose identity cannot be established cannot be
    // compared against anything, and skipping the guard there would make an
    // unresolvable path the way around it.
    let Some(destination) = canonical_target(&config.receipt) else {
        bail!(
            "publication-sync: refusing to write the receipt to {}, whose identity cannot be established",
            config.receipt.display()
        );
    };

    let mut consumed: Vec<PathBuf> = vec![config.manifest.clone()];
    consumed.push(config.repo_root.join(PRODUCT_SURFACE_LEDGER));
    if let Ok(manifest) = serde_json::from_slice::<Manifest>(raw) {
        consumed.extend(
            consumed_repository_paths(&manifest).iter().map(|path| config.repo_root.join(path)),
        );
    }

    // An unparsable manifest declares nothing that can be enumerated, and
    // `build_receipt` fails at the same parse, so the only paths this plan can
    // still read are the two known without parsing: the manifest itself and the
    // ledger, both already in `consumed`. Refusing outright here would break the
    // receipt contract on `Receipt`, which requires a malformed manifest to
    // still produce a machine-readable `manifest_unparsable` receipt rather than
    // only a process exit code.
    //
    // What it must not do is destroy bytes. The declared inputs are unreadable,
    // so an *existing* destination could be one of them, which is the protection
    // #17253 added. Creating a new file cannot destroy a declared input, so that
    // case is admitted and the receipt is written. The narrow consequence is
    // that re-running over an unparsable manifest refuses once a receipt is
    // already there, loudly rather than silently.
    let Some(document) = serde_json::from_slice::<Value>(raw).ok() else {
        if config.receipt.exists() {
            bail!(
                "publication-sync: refusing receipt write; raw manifest cannot be parsed for alias protection and {} already exists",
                config.receipt.display()
            );
        }
        return reject_destination_alias(&consumed, &destination);
    };
    if document.get("inputs").is_some()
        || document.get("paths").is_some()
        || document.get("schema_version").and_then(Value::as_str)
            == Some(SOURCE_MANIFEST_SCHEMA_VERSION)
        || document.get("profile").is_some()
    {
        let aliases: ProjectionAliasPaths = serde_json::from_value(document).context(
            "publication-sync: refusing receipt write; declared alias paths cannot be established",
        )?;
        let mut alias_paths: BTreeSet<String> =
            aliases.inputs.into_iter().map(|input| input.path).collect();
        for row in aliases.paths {
            insert_row_path(&mut alias_paths, &row.path, &row.authority_ref);
        }
        for path in alias_paths {
            let input = config.repo_root.join(path);
            if canonical_target(&input).is_none() {
                bail!(
                    "publication-sync: refusing receipt write; declared input identity cannot be established: {}",
                    input.display()
                );
            }
            consumed.push(input);
        }
    }

    reject_destination_alias(&consumed, &destination)
}

/// Reject a receipt destination that resolves onto a path this plan reads. Held
/// apart from the guard so the parsable and unparsable branches cannot disagree
/// about what aliasing means.
fn reject_destination_alias(consumed: &[PathBuf], destination: &Path) -> Result<()> {
    for input in consumed {
        if canonical_target(input).is_some_and(|resolved| resolved == *destination) {
            bail!(
                "publication-sync: refusing to write the receipt over {}, which this plan reads",
                input.display()
            );
        }
    }
    Ok(())
}

/// The product-surface ledger. Named once so the guard, the integrity check and
/// the loader cannot disagree about which file that is.
const PRODUCT_SURFACE_LEDGER: &str = "policy/non-rust-allowlist.toml";

/// Every repository-relative path this plan may read.
///
/// Deliberately a superset of what any one evaluation actually reads: which row
/// probes fire depends on the manifest's own action and classification, so a
/// coverage set computed from those decisions would vary with the document it
/// is guarding. That is precisely the drift that let an earlier version of the
/// alias guard miss row paths and root-level authority documents — it carried
/// its own copy of the authority rule, and the copy fell behind when the rule
/// widened. Both callers consume this one set instead.
///
/// A superset is the safe direction for both of them: the alias guard refuses
/// to overwrite more files, and the integrity check refuses more stale ones.
fn consumed_repository_paths(manifest: &Manifest) -> BTreeSet<String> {
    let mut consumed = BTreeSet::new();
    consumed.insert(PRODUCT_SURFACE_LEDGER.to_string());

    for input in &manifest.inputs {
        consumed.insert(input.path.clone());
    }

    insert_row_paths(&mut consumed, &manifest.paths);

    for entry in evidence_entries(manifest) {
        insert_reference_spellings(&mut consumed, &entry.reference, |_| true);
    }

    consumed
}

/// One projection-row path superset for both closed profiles.
fn insert_row_paths(consumed: &mut BTreeSet<String>, rows: &[PathRow]) {
    for row in rows {
        insert_row_path(consumed, &row.path, &row.authority_ref);
    }
}

fn insert_row_path(consumed: &mut BTreeSet<String>, path: &str, authority_ref: &str) {
    consumed.insert(path.to_string());
    consumed.insert(format!("{path}/Cargo.toml"));
    insert_reference_spellings(consumed, authority_ref, looks_like_document);
}

/// Record every spelling of `reference` a reader might resolve.
///
/// Both the raw string and its trimmed form, because the readers disagree and
/// the set has to cover all of them. `validate_row_authority` and
/// `collect_cited_issues` trim; `validate_evidence_reference` hands the **raw**
/// string to the loader for both `repository_source` and `live_receipt`.
///
/// Recording only one spelling puts the guard on the wrong file for whichever
/// reader disagrees, and the direction of the mistake flips with the reference
/// kind. Untrimmed-only missed a padded authority, because the readers resolve
/// the trimmed path; trimmed-only misses a padded evidence reference naming a
/// file whose real name carries the spaces, because the loader resolves the raw
/// path. `valid_repository_path` accepts padding either way — a space is a legal
/// path character — so neither form is rejected on its way in.
///
/// A superset is the safe direction for both callers: the alias guard refuses to
/// overwrite more files, and the integrity check refuses more stale ones.
fn insert_reference_spellings(
    consumed: &mut BTreeSet<String>,
    reference: &str,
    admissible: impl Fn(&str) -> bool,
) {
    for spelling in [reference, reference.trim()] {
        if valid_repository_path(spelling) && admissible(spelling) {
            consumed.insert(spelling.to_string());
        }
    }
}

/// Every evidence entry a manifest carries, across invariants and live controls.
fn evidence_entries(manifest: &Manifest) -> impl Iterator<Item = &Evidence> {
    let controls = [
        &manifest.live_controls.branch_rules,
        &manifest.live_controls.environments,
        &manifest.live_controls.quality_exceptions,
    ];
    manifest
        .invariants
        .iter()
        .flat_map(|invariant| invariant.evidence.iter())
        .chain(controls.into_iter().flat_map(|control| control.evidence.iter()))
}

/// Canonical identity of a path that may not exist yet.
///
/// Two cases the obvious "canonicalize the parent, re-attach the file name"
/// version gets wrong:
///
/// * **A symlinked final component.** Re-attaching the name compares the link
///   by its own name rather than by what it points at, so a receipt destination
///   symlinked to the manifest would not be recognised as the manifest.
///   `canonicalize` on the whole path resolves it, so it is tried first.
/// * **A destination whose directories do not exist yet.** `write_receipt`
///   creates them, so `--receipt target/receipts/plan.json` in a fresh tree is
///   the ordinary case, not an exotic one. Canonicalizing only the immediate
///   parent fails there and previously returned `None`, which made the caller
///   skip the alias check entirely. Instead resolve the deepest ancestor that
///   does exist and re-attach the rest.
fn canonical_target(path: &Path) -> Option<PathBuf> {
    if let Ok(resolved) = path.canonicalize() {
        return Some(resolved);
    }

    let mut suffix: Vec<&std::ffi::OsStr> = Vec::new();
    let mut cursor = path;
    loop {
        suffix.push(cursor.file_name()?);
        let parent = cursor.parent()?;
        let base = if parent.as_os_str().is_empty() {
            std::env::current_dir().ok()?
        } else if let Ok(resolved) = parent.canonicalize() {
            resolved
        } else {
            cursor = parent;
            continue;
        };
        let mut target = base;
        for component in suffix.iter().rev() {
            target.push(component);
        }
        return Some(target);
    }
}

/// A manifest that never reached evaluation, with whatever identity could still
/// be established.
struct UnevaluatedManifest {
    manifest_digest: Option<String>,
    finding: Finding,
}

fn finding(code: &str, message: impl Into<String>) -> Finding {
    Finding { code: code.to_string(), message: message.into(), owner: "release/ci".to_string() }
}

/// Parse, schema-validate, then evaluate. The published JSON Schema is the
/// admission boundary: serde alone would accept documents the contract forbids,
/// because an `Option` field tolerates an omitted key and a `Vec` tolerates an
/// empty array where the schema requires the key and a minimum length.
fn build_receipt(
    raw: &[u8],
    repo_root: &Path,
    checkout: CheckoutResolver,
    tree: TreeProbe,
) -> Result<Receipt, UnevaluatedManifest> {
    let document: Value = serde_json::from_slice(raw).map_err(|error| UnevaluatedManifest {
        manifest_digest: None,
        finding: finding("manifest_unparsable", format!("the manifest is not JSON: {error}")),
    })?;

    let manifest_digest = canonical_digest(&document).ok();

    let source_profile = document.get("schema_version").and_then(Value::as_str)
        == Some(SOURCE_MANIFEST_SCHEMA_VERSION);
    let schema_version =
        if source_profile { SOURCE_MANIFEST_SCHEMA_VERSION } else { MANIFEST_SCHEMA_VERSION };
    let published_schema = if source_profile { SOURCE_MANIFEST_SCHEMA } else { MANIFEST_SCHEMA };
    let mut schema: Value =
        serde_json::from_str(published_schema).map_err(|error| UnevaluatedManifest {
            manifest_digest: manifest_digest.clone(),
            finding: finding(
                "manifest_schema_unreadable",
                format!("the published manifest schema is not JSON: {error}"),
            ),
        })?;
    if source_profile {
        // Resolve only the four fixed compiled-in release definitions. No network
        // or candidate-selected schema is authority, and PathRow has one definition.
        let shared: Value =
            serde_json::from_str(MANIFEST_SCHEMA).map_err(|error| UnevaluatedManifest {
                manifest_digest: manifest_digest.clone(),
                finding: finding(
                    "manifest_schema_unreadable",
                    format!("the shared schema is not JSON: {error}"),
                ),
            })?;
        for name in ["digest", "repository_path", "path_row", "blocker"] {
            schema["$defs"][name] = shared["$defs"][name].clone();
        }
    }
    // Assert `format`, do not merely annotate it. By default this validator
    // treats `format: "date"` as documentation, so `2026-02-31` satisfies the
    // shape pattern and reaches evaluation as a date that does not exist. For a
    // release manifest that is caught later, when a live control cannot be aged
    // (`live_receipt_date_malformed`); for a source manifest it is never caught
    // at all, because the profile returns before any date is parsed. Asserting
    // the keyword moves both to admission, where the rule is already written
    // down. Every `format` in these schemas is a date -- three of them, one per
    // schema -- so this enables calendar validation and nothing else. A
    // non-date `format` added later would start being asserted too, which is
    // the scope to re-check before adding one.
    let validator =
        jsonschema::options().should_validate_formats(true).build(&schema).map_err(|error| {
            UnevaluatedManifest {
                manifest_digest: manifest_digest.clone(),
                finding: finding(
                    "manifest_schema_unreadable",
                    format!("the published manifest schema does not compile: {error}"),
                ),
            }
        })?;

    let mut violations: Vec<String> = validator
        .iter_errors(&document)
        .map(|error| format!("{}: {error}", error.instance_path()))
        .collect();
    if !violations.is_empty() {
        violations.sort();
        violations.dedup();
        return Err(UnevaluatedManifest {
            manifest_digest,
            finding: finding(
                "manifest_schema_violation",
                format!("the manifest violates {schema_version}: {}", violations.join("; ")),
            ),
        });
    }

    let profile = if source_profile {
        serde_json::from_value(document).map(ProjectionManifest::Source)
    } else {
        serde_json::from_value(document).map(ProjectionManifest::Release)
    }
    .map_err(|error| UnevaluatedManifest {
        manifest_digest: manifest_digest.clone(),
        finding: finding(
            "manifest_model_violation",
            format!("the manifest does not load as {schema_version}: {error}"),
        ),
    })?;

    let manifest = match profile {
        ProjectionManifest::Release(manifest) => manifest,
        ProjectionManifest::Source(source) => {
            return Err(UnevaluatedManifest {
                manifest_digest,
                finding: finding(
                    "source_profile_not_proven",
                    format!(
                        "{} NOT_PROVEN: exact source producer validation and trusted-base authorization are not enabled; source S={}, destination R={}, boundary B={}; no release authority",
                        source.schema_version,
                        source.swarm_source_sha,
                        source.destination_base_sha,
                        source.reconciliation_base_sha
                    ),
                ),
            });
        }
    };
    let digest = manifest_digest.clone().unwrap_or_default();
    evaluate(&manifest, &digest, repo_root, load_input, checkout, tree).map_err(|error| {
        UnevaluatedManifest {
            manifest_digest,
            finding: finding("plan_failed", format!("planning could not complete: {error}")),
        }
    })
}

fn display_findings(receipt: &Receipt, path: &Path) -> String {
    let mut rendered = format!("{} ({} finding(s))", path.display(), receipt.findings.len());
    for finding in &receipt.findings {
        let _ = write!(
            rendered,
            "\n  - [{}] {} (owner: {})",
            finding.code, finding.message, finding.owner
        );
    }
    rendered
}

/// Why a declared repository artifact could not be read. Distinguishing these
/// matters: "the file is not there" and "the file is there but escapes the
/// checkout" need different remediation, and collapsing both into "missing"
/// hides the second.
const NOT_A_REGULAR_FILE: &str = "not a regular file";

#[derive(Debug, Clone, PartialEq, Eq)]
enum LoadFailure {
    Missing,
    Escapes,
    Unreadable(String),
}

/// Reads one declared repository artifact. Injected so the evaluation core
/// stays deterministic and testable without a repository fixture tree.
type InputLoader = fn(&Path, &str) -> Result<Vec<u8>, LoadFailure>;

/// What Git says about the checkout the planner is reading from.
///
/// `head` alone is not enough to bind a repository fact to a commit: the
/// planner reads bytes from the worktree, and a modified or untracked file
/// differs from the commit while `HEAD` still matches. `dirty` carries the
/// paths where the worktree and the commit disagree, so a fact read from one
/// of them can be refused rather than reported as evidence about `S`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CheckoutFacts {
    head: String,
    dirty: BTreeSet<String>,
}

/// Resolves the checkout facts. Injected for the same reason as the loader.
type CheckoutResolver = fn(&Path) -> Option<CheckoutFacts>;

/// Whether a path exists in a commit's tree: `Some(true)` present, `Some(false)`
/// absent, `None` when the question could not be answered.
///
/// The worktree cannot answer this. A sparse checkout omits tracked paths
/// outside its cone while `HEAD` matches and `git status` stays clean, so
/// "absent from disk" does not imply "absent from the commit". Everywhere the
/// planner treats absence as *permission* rather than as refusal, it has to ask
/// the tree instead.
type TreeProbe = fn(&Path, &str, &str) -> Option<bool>;

/// Ask Git whether `path` exists in `commit`.
///
/// `ls-tree` with a pathspec rather than `cat-file -e`, because a non-zero exit
/// from `cat-file` cannot be told apart from a bad commit or a broken
/// repository — and "I could not tell" must not read as "absent" on the one
/// path where absence is permissive. A successful call with empty output is a
/// real absence; a failed call is `None`.
///
/// `--literal-pathspecs` makes Git match the declared path byte-for-byte. A
/// manifest path is a repository path, not a pathspec: without the flag a name
/// whose leading bytes are pathspec magic (a `:` prefix, for instance) would be
/// interpreted, so a prepared file could read as absent and be displaced on
/// the one permissive path, or an absent name could read as present.
fn resolve_tree_entry(repo_root: &Path, commit: &str, path: &str) -> Option<bool> {
    if !is_object_name(commit) {
        return None;
    }
    let listing = git_output_lossy(
        repo_root,
        &["--literal-pathspecs", "ls-tree", "-r", "--name-only", commit, "--", path],
    )?;
    Some(!listing.trim().is_empty())
}

/// What Git reports about `repo_root`, or `None` when that cannot be
/// established.
///
/// These are the planner's only Git reads. Both are questions about the
/// checkout's identity rather than about the declared trees: everything the
/// plan judges still comes from declared inputs.
fn resolve_checkout(repo_root: &Path) -> Option<CheckoutFacts> {
    let head = git_output(repo_root, &["rev-parse", "HEAD"])?;
    let head = head.trim().to_string();
    if !is_object_name(&head) {
        return None;
    }

    // Three flags, each load-bearing:
    //
    // `--untracked-files=all` lists files rather than directories, so an
    // untracked file inside an otherwise clean directory is still named.
    //
    // `--ignored=traditional` includes ignored files. Without it an ignored
    // path is invisible here while `load_input` reads it happily, so an
    // ignored release input or evidence file could be hashed and reported as
    // evidence about `S` despite not being in the prepared tree at all.
    // `traditional` collapses wholly-ignored directories to one entry, which
    // keeps the output small on a repository with a large `target/`; the
    // ancestor test in `validate_worktree_integrity` is what makes a collapsed
    // entry still cover the paths beneath it.
    //
    // `-z` emits raw NUL-separated paths. Without it Git quotes and C-escapes
    // any path containing a space, tab, quote or non-ASCII byte, so a path
    // needing quoting would be recorded in an escaped form that matches no
    // declared path and would silently pass the integrity check.
    let status = git_output_lossy(
        repo_root,
        &["status", "--porcelain", "-z", "--untracked-files=all", "--ignored=traditional"],
    )?;
    Some(CheckoutFacts { head, dirty: parse_status_paths(&status) })
}

/// Git output as text, tolerating a path that is not valid UTF-8.
///
/// Lossy decoding cannot cause a missed match. A declared repository path comes
/// from JSON and is therefore valid UTF-8, so a non-UTF-8 worktree path can
/// never equal one, and an ancestor of a UTF-8 path is itself UTF-8. A
/// non-UTF-8 *descendant* of a consumed directory still keeps that directory's
/// UTF-8 prefix intact through the substitution, so the subtree test still
/// fires.
fn git_output_lossy(repo_root: &Path, args: &[&str]) -> Option<String> {
    let output =
        std::process::Command::new("git").arg("-C").arg(repo_root).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn git_output(repo_root: &Path, args: &[&str]) -> Option<String> {
    let output =
        std::process::Command::new("git").arg("-C").arg(repo_root).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

/// Repository-relative paths from `git status --porcelain -z` output.
///
/// Records are NUL-terminated rather than newline-terminated, and `-z` disables
/// Git's quoting, so each path is raw. A record is two status characters, a
/// space, then the path.
///
/// Rename and copy records are the one shape that needs lookahead: under `-z`
/// Git emits the destination in the record and the origin as the *next* field,
/// with no status prefix of its own. Both sides are recorded, because the
/// planner cares that either location disagrees with the commit.
fn parse_status_paths(status: &str) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    let mut fields = status.split('\0').filter(|field| !field.is_empty());
    while let Some(record) = fields.next() {
        let mut characters = record.chars();
        let index = characters.next();
        let worktree = characters.next();
        let Some(path) = record.get(3..).filter(|path| !path.is_empty()) else {
            continue;
        };
        paths.insert(path.to_string());
        let renamed = matches!(index, Some('R' | 'C')) || matches!(worktree, Some('R' | 'C'));
        if renamed && let Some(origin) = fields.next() {
            paths.insert(origin.to_string());
        }
    }
    paths
}

/// Read a repository-relative artifact, refusing anything that resolves outside
/// the checkout. `valid_repository_path` already rejects lexical traversal, but
/// a symlink inside the tree can still point outside it, so confinement is
/// checked against the resolved location rather than the declared one.
fn load_input(repo_root: &Path, path: &str) -> Result<Vec<u8>, LoadFailure> {
    let candidate = repo_root.join(path);
    let resolved = match candidate.canonicalize() {
        Ok(resolved) => resolved,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(LoadFailure::Missing);
        }
        Err(error) => return Err(LoadFailure::Unreadable(error.to_string())),
    };
    // A repository root that cannot itself be resolved gives no confinement
    // boundary to check against, so refuse rather than read.
    let root =
        repo_root.canonicalize().map_err(|error| LoadFailure::Unreadable(error.to_string()))?;
    if !resolved.starts_with(&root) {
        return Err(LoadFailure::Escapes);
    }
    if !resolved.is_file() {
        return Err(LoadFailure::Unreadable(NOT_A_REGULAR_FILE.to_string()));
    }
    fs::read(&resolved).map_err(|error| LoadFailure::Unreadable(error.to_string()))
}

fn evaluate(
    manifest: &Manifest,
    manifest_digest: &str,
    repo_root: &Path,
    loader: InputLoader,
    checkout: CheckoutResolver,
    tree: TreeProbe,
) -> Result<Receipt> {
    let mut probe = PlanState::default();
    let product_surface = ProductSurface::load(repo_root, &mut probe);
    let mut receipt = evaluate_with_surface(
        manifest,
        manifest_digest,
        repo_root,
        loader,
        &product_surface,
        checkout,
        tree,
    )?;
    // Surface-loading findings are raised before evaluation, so fold them in.
    let (_, findings) = probe.finish();
    if !findings.is_empty() {
        receipt.verdict = Verdict::NotProven;
        receipt.findings.extend(findings);
        receipt.findings.sort();
        receipt.findings.dedup();
    }
    Ok(receipt)
}

fn evaluate_with_surface(
    manifest: &Manifest,
    manifest_digest: &str,
    repo_root: &Path,
    loader: InputLoader,
    product_surface: &ProductSurface,
    checkout: CheckoutResolver,
    tree: TreeProbe,
) -> Result<Receipt> {
    let mut state = PlanState::default();

    validate_checkout_identity(manifest, repo_root, checkout, &mut state);
    validate_identity(manifest, &mut state);
    let inputs = validate_inputs(manifest, repo_root, loader, &mut state);
    validate_rows(manifest, repo_root, loader, tree, product_surface, &mut state);
    validate_invariants(manifest, repo_root, loader, &mut state);
    validate_live_controls(manifest, repo_root, loader, &mut state);
    validate_declared_blockers(manifest, &mut state);

    let mut rows: Vec<ReceiptRow> = manifest
        .paths
        .iter()
        .map(|row| ReceiptRow {
            path: row.path.clone(),
            action: row.action.as_str().to_string(),
            class: row.class.as_str().to_string(),
            displaces_swarm_content: row_displaces_swarm_content(row),
        })
        .collect();
    rows.sort_by(|left, right| left.path.cmp(&right.path));

    let mut invariants: Vec<ReceiptInvariant> = manifest
        .invariants
        .iter()
        .map(|invariant| ReceiptInvariant {
            id: invariant.id.as_str().to_string(),
            result: invariant.result,
        })
        .collect();
    invariants.sort_by(|left, right| left.id.cmp(&right.id));

    let mut live_controls = vec![
        ReceiptLiveControl {
            control: "branch_rules".to_string(),
            result: manifest.live_controls.branch_rules.result.as_str().to_string(),
        },
        ReceiptLiveControl {
            control: "environments".to_string(),
            result: manifest.live_controls.environments.result.as_str().to_string(),
        },
        ReceiptLiveControl {
            control: "quality_exceptions".to_string(),
            result: manifest.live_controls.quality_exceptions.result.as_str().to_string(),
        },
    ];
    live_controls.sort_by(|left, right| left.control.cmp(&right.control));

    let (verdict, findings) = state.finish();

    Ok(Receipt {
        schema_version: RECEIPT_SCHEMA_VERSION,
        manifest_digest: Some(manifest_digest.to_string()),
        manifest_schema_version: Some(manifest.schema_version.clone()),
        release: Some(manifest.release.clone()),
        track: Some(manifest.track.as_str().to_string()),
        prepared_swarm_sha: Some(manifest.prepared_swarm_sha.clone()),
        release_base_sha: Some(manifest.release_base_sha.clone()),
        expected_projected_tree: Some(manifest.expected_projected_tree.clone()),
        verdict,
        inputs,
        rows,
        invariants,
        live_controls,
        cited_issue_references: collect_cited_issues(manifest),
        findings,
    })
}

/// Every issue reference the manifest cites, sorted and deduplicated.
fn collect_cited_issues(manifest: &Manifest) -> Vec<String> {
    let mut cited: BTreeSet<String> = BTreeSet::new();
    for row in &manifest.paths {
        let reference = row.authority_ref.trim();
        if is_issue_reference(reference) {
            cited.insert(reference.to_string());
        }
    }
    let controls = [
        &manifest.live_controls.branch_rules,
        &manifest.live_controls.environments,
        &manifest.live_controls.quality_exceptions,
    ];
    let evidence = manifest
        .invariants
        .iter()
        .flat_map(|invariant| invariant.evidence.iter())
        .chain(controls.into_iter().flat_map(|control| control.evidence.iter()));
    for entry in evidence {
        let reference = entry.reference.trim();
        if entry.kind == EvidenceKind::ReviewRuling && is_issue_reference(reference) {
            cited.insert(reference.to_string());
        }
    }
    cited.into_iter().collect()
}

/// Whether an authority reference names a repository document.
///
/// A path segment is not required: `README.md` is a legitimate root-level
/// authority, and demanding a `/` rejected it. A file extension is the
/// discriminator that still separates a document from a prose sentence
/// someone typed into the field.
fn looks_like_document(reference: &str) -> bool {
    if reference.contains('/') {
        return true;
    }
    reference.rsplit_once('.').is_some_and(|(stem, extension)| {
        !stem.is_empty()
            && !extension.is_empty()
            && extension.len() <= 12
            && extension.chars().all(|character| character.is_ascii_alphanumeric())
    })
}

/// A `#NNNN` issue reference. Shape only — planning is offline, so whether the
/// issue exists is a question for a consumer with network access.
fn is_issue_reference(reference: &str) -> bool {
    reference
        .strip_prefix('#')
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

fn validate_identity(manifest: &Manifest, state: &mut PlanState) {
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
        state.not_proven(
            "manifest_schema_version_unknown",
            format!(
                "manifest declares schema_version {} but this planner owns {MANIFEST_SCHEMA_VERSION}",
                manifest.schema_version
            ),
            "release/ci",
        );
    }
    if manifest.default_action != DefaultAction::TakeSwarm {
        state.not_proven(
            "manifest_default_action_unknown",
            "the projection basis must be the complete prepared swarm tree",
            "release/ci",
        );
    }
    for (field, value) in [
        ("prepared_swarm_sha", &manifest.prepared_swarm_sha),
        ("release_base_sha", &manifest.release_base_sha),
        ("expected_projected_tree", &manifest.expected_projected_tree),
    ] {
        if !is_object_name(value) {
            state.not_proven(
                "manifest_identity_malformed",
                format!("{field} is not a 40-character lowercase hex object name"),
                "release/ci",
            );
        }
    }
    if manifest.prepared_swarm_sha == manifest.release_base_sha {
        state.not_proven(
            "manifest_identity_degenerate",
            "prepared_swarm_sha and release_base_sha name the same commit",
            "release/ci",
        );
    }
    if manifest.release.trim().is_empty() {
        state.not_proven("manifest_release_missing", "release is empty", "release/ci");
    }
}

fn is_object_name(value: &str) -> bool {
    value.len() == 40
        && value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_sha256_digest(value: &str) -> bool {
    match value.strip_prefix("sha256:") {
        Some(hex) => {
            hex.len() == 64
                && hex.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        }
        None => false,
    }
}

fn validate_inputs(
    manifest: &Manifest,
    repo_root: &Path,
    loader: InputLoader,
    state: &mut PlanState,
) -> Vec<ReceiptInput> {
    let mut seen: BTreeSet<InputId> = BTreeSet::new();
    let mut receipt_inputs: Vec<ReceiptInput> = Vec::new();
    let mut reconciliation_bytes: Option<Vec<u8>> = None;

    for input in &manifest.inputs {
        if !seen.insert(input.id) {
            state.not_proven(
                "input_duplicate",
                format!("release input {} is declared more than once", input.id.as_str()),
                "release/ci",
            );
        }
        if !valid_repository_path(&input.path) {
            state.not_proven(
                "input_path_invalid",
                format!(
                    "release input {} path {:?} is not a repository-relative POSIX path",
                    input.id.as_str(),
                    input.path
                ),
                "release/ci",
            );
            receipt_inputs.push(ReceiptInput {
                id: input.id.as_str().to_string(),
                path: input.path.clone(),
                declared_digest: input.digest.clone(),
                observed_digest: None,
            });
            continue;
        }
        if !is_sha256_digest(&input.digest) {
            state.not_proven(
                "input_digest_malformed",
                format!("release input {} declares a malformed digest", input.id.as_str()),
                "release/ci",
            );
        }

        let observed = match loader(repo_root, &input.path) {
            Ok(bytes) => {
                let digest = sha256_digest(&bytes);
                if digest != input.digest {
                    state.not_proven(
                        "input_digest_mismatch",
                        format!(
                            "release input {} at {} hashes to {digest} but the manifest declares {}",
                            input.id.as_str(),
                            input.path,
                            input.digest
                        ),
                        "release/ci",
                    );
                }
                if input.id == InputId::Reconciliation {
                    reconciliation_bytes = Some(bytes);
                }
                Some(digest)
            }
            Err(failure) => {
                report_load_failure(
                    state,
                    "input",
                    &format!("release input {}", input.id.as_str()),
                    &input.path,
                    &failure,
                );
                None
            }
        };

        receipt_inputs.push(ReceiptInput {
            id: input.id.as_str().to_string(),
            path: input.path.clone(),
            declared_digest: input.digest.clone(),
            observed_digest: observed,
        });
    }

    for required in REQUIRED_INPUT_IDS {
        if !seen.contains(&required) {
            state.not_proven(
                "input_required_missing",
                format!("required release input {} is not declared", required.as_str()),
                "release/ci",
            );
        }
    }

    validate_reconciliation(manifest, reconciliation_bytes.as_deref(), state);

    receipt_inputs.sort_by(|left, right| left.id.cmp(&right.id));
    receipt_inputs
}

/// The product surface and every path shape this planner probes come from
/// `repo_root`. Those answers are only about the projection if that checkout
/// *is* the prepared swarm commit: a stale or unrelated root can classify a
/// product file differently, or present a file where `S` holds a directory.
///
/// The manifest already declares which commit it projects, so the check is a
/// comparison rather than a new authority. When the checkout cannot be
/// established at all, that is `not_proven` rather than an assumption.
fn validate_checkout_identity(
    manifest: &Manifest,
    repo_root: &Path,
    checkout: CheckoutResolver,
    state: &mut PlanState,
) {
    let facts = match checkout(repo_root) {
        Some(facts) if facts.head == manifest.prepared_swarm_sha => facts,
        Some(facts) => {
            state.not_proven(
                "checkout_not_prepared_swarm",
                format!(
                    "the repository root is at {} but this manifest projects prepared_swarm_sha {}; its product surface and path shapes are not evidence about the projection",
                    facts.head, manifest.prepared_swarm_sha
                ),
                "release/ci",
            );
            return;
        }
        None => {
            state.not_proven(
                "checkout_unresolvable",
                format!(
                    "the commit at {} could not be established, so its product surface and path shapes cannot be bound to prepared_swarm_sha {}",
                    repo_root.display(),
                    manifest.prepared_swarm_sha
                ),
                "release/ci",
            );
            return;
        }
    };

    validate_worktree_integrity(manifest, repo_root, &facts, state);
}

/// `HEAD` matching is necessary but not sufficient. The planner reads bytes from
/// the worktree, not from the commit, so a modified or untracked file is read as
/// if it were part of `S` while the receipt claims the answers belong to
/// `prepared_swarm_sha`. Every path this plan may consult must therefore agree
/// with the commit as well as descend from it.
///
/// A directory row is dirty when anything beneath it is: the row displaces the
/// whole subtree, so a changed descendant changes what the row would carry.
///
/// The manifest and the receipt destination are deliberately out of scope. They
/// are the documents under judgment and the output, not repository facts the
/// plan reads as evidence, and requiring a candidate manifest to be committed
/// before it can be judged would make the command useless.
fn validate_worktree_integrity(
    manifest: &Manifest,
    repo_root: &Path,
    facts: &CheckoutFacts,
    state: &mut PlanState,
) {
    if facts.dirty.is_empty() {
        return;
    }

    let mut stale: Vec<String> = Vec::new();
    for path in consumed_repository_paths(manifest) {
        // `load_input` follows symlinks and reads the bytes at the *target*, so
        // the declared path alone is the wrong thing to test. A tracked symlink
        // stays clean in `git status` while the file it points at is modified,
        // and the planner would then read dirty bytes and attribute them to
        // `prepared_swarm_sha`. Test what is actually read as well as what is
        // named. A path that resolves outside the checkout yields `None` here
        // and is refused by the loader's confinement check instead.
        let read = resolve_repo_relative(repo_root, &path);
        let disagrees = [Some(path.clone()), read]
            .into_iter()
            .flatten()
            .any(|candidate| worktree_disagrees(&candidate, facts));
        if disagrees {
            stale.push(path);
        }
    }

    if stale.is_empty() {
        return;
    }
    stale.sort();
    state.not_proven(
        "consumed_path_not_at_checkout",
        format!(
            "the repository root is at prepared_swarm_sha {} but these paths this plan reads differ from that commit in the worktree, so what was read is not evidence about the projection: {}",
            manifest.prepared_swarm_sha,
            stale.join(", ")
        ),
        "release/ci",
    );
}

/// Whether the worktree disagrees with the commit at `candidate`.
fn worktree_disagrees(candidate: &str, facts: &CheckoutFacts) -> bool {
    let subtree = format!("{candidate}/");
    facts.dirty.iter().any(|entry| {
        // The path itself.
        entry == candidate
            // A descendant: a row takes its whole subtree with it.
            || entry.starts_with(&subtree)
            // An ancestor. `--ignored=traditional` collapses a wholly ignored
            // directory into one entry, so `target/` stands for every consumed
            // path beneath it. Git spells such an entry with a trailing slash,
            // so normalise before building the prefix — `target//` would match
            // nothing.
            || candidate.starts_with(&format!("{}/", entry.trim_end_matches('/')))
    })
}

/// The repository-relative path a declared path actually reads, following
/// symlinks. `None` when it does not exist or resolves outside the checkout —
/// both of which the loader reports separately, so this is only about naming
/// the second path the integrity check has to consider.
fn resolve_repo_relative(repo_root: &Path, path: &str) -> Option<String> {
    let root = repo_root.canonicalize().ok()?;
    let resolved = root.join(path).canonicalize().ok()?;
    let relative = resolved.strip_prefix(&root).ok()?;
    Some(relative.to_string_lossy().replace('\\', "/"))
}

/// Report one unreadable repository artifact, keeping "absent", "escapes the
/// checkout" and "present but unreadable" distinguishable in the receipt.
fn report_load_failure(
    state: &mut PlanState,
    prefix: &str,
    subject: &str,
    path: &str,
    failure: &LoadFailure,
) {
    match failure {
        LoadFailure::Missing => state.not_proven(
            &format!("{prefix}_missing"),
            format!(
                "{subject} is declared at {path} but no such file exists under the repository root"
            ),
            "release/ci",
        ),
        LoadFailure::Escapes => state.not_proven(
            &format!("{prefix}_escapes_repository"),
            format!("{subject} at {path} resolves outside the repository root"),
            "release/ci",
        ),
        LoadFailure::Unreadable(error) => state.not_proven(
            &format!("{prefix}_unreadable"),
            format!("{subject} at {path} could not be read: {error}"),
            "release/ci",
        ),
    }
}

/// The reconciliation input is a `sync-divergence` receipt. It is current only
/// when it passed and when it reconciled exactly this manifest's `S` against
/// exactly this manifest's `R`.
/// Establish that this document is a `sync-divergence` receipt, not merely a
/// document shaped like one.
///
/// Every check here is `not_proven` rather than `blocked`: a document that fails
/// them has not been shown to describe a *failed* reconciliation, only to be
/// unrecognisable as the producer's output. Reporting that as a hard stop would
/// assert something the planner does not know.
fn validate_reconciliation_provenance(receipt: &ReconciliationReceipt, state: &mut PlanState) {
    let subjects = [&receipt.subjects.source, &receipt.subjects.boundary, &receipt.subjects.target];
    for ((name, expected), subject) in RECONCILIATION_SUBJECT_ROLES.iter().zip(subjects) {
        if subject.role != *expected {
            state.not_proven(
                "reconciliation_subject_role_invalid",
                format!(
                    "the reconciliation receipt labels its {name} subject {:?}, but sync-divergence writes {expected}",
                    subject.role
                ),
                "release/ci",
            );
        }
        if subject.input.trim().is_empty() {
            state.not_proven(
                "reconciliation_subject_input_missing",
                format!("the reconciliation receipt's {name} subject names no input"),
                "release/ci",
            );
        }
    }

    if receipt.ledger.trim().is_empty() {
        state.not_proven(
            "reconciliation_ledger_missing",
            "the reconciliation receipt names no ledger",
            "release/ci",
        );
    }

    // Bare lowercase hex, not a `sha256:` reference: `compute_population_digest`
    // formats the raw bytes, so a value in this repository's usual prefixed
    // digest form is a different producer's output.
    if receipt.population_digest.len() != 64
        || !receipt.population_digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        || receipt.population_digest.chars().any(|character| character.is_ascii_uppercase())
    {
        state.not_proven(
            "reconciliation_population_digest_invalid",
            format!(
                "the reconciliation receipt's population_digest {:?} is not the 64-character lowercase hex digest sync-divergence writes",
                receipt.population_digest
            ),
            "release/ci",
        );
    }
}

fn validate_reconciliation(manifest: &Manifest, raw: Option<&[u8]>, state: &mut PlanState) {
    let Some(raw) = raw else {
        // A missing or unreadable reconciliation input is already reported by
        // `validate_inputs`; do not double-report it as staleness.
        return;
    };
    let receipt: ReconciliationReceipt = match serde_json::from_slice(raw) {
        Ok(receipt) => receipt,
        Err(error) => {
            state.not_proven(
                "reconciliation_unreadable",
                format!("the reconciliation input is not a sync-divergence receipt: {error}"),
                "release/ci",
            );
            return;
        }
    };

    if receipt.schema_version != RECONCILIATION_RECEIPT_SCHEMA_VERSION {
        state.not_proven(
            "reconciliation_schema_version_unknown",
            format!(
                "the reconciliation input declares schema_version {} but this planner consumes sync-divergence receipt v{RECONCILIATION_RECEIPT_SCHEMA_VERSION}",
                receipt.schema_version
            ),
            "release/ci",
        );
        return;
    }

    validate_reconciliation_provenance(&receipt, state);

    match receipt.verdict {
        Verdict::Pass => {}
        Verdict::Blocked => state.block(
            "reconciliation_not_passing",
            "the declared reconciliation receipt is blocked; projection may not consume it",
            "release/ci",
        ),
        Verdict::NotProven => state.not_proven(
            "reconciliation_not_passing",
            "the declared reconciliation receipt is not proven; projection may not consume it",
            "release/ci",
        ),
    }

    // An absent subject commit and a commit that resolves to something else are
    // different failures and deserve different verdicts. A mismatch is a
    // concrete fact — this receipt reconciled a different tree — and is
    // `blocked`. An absent commit means the receipt never recorded which tree it
    // reconciled, so identity cannot be established at all, which is
    // `not_proven`. Reporting the second as staleness misstates it: nothing is
    // known to be stale.
    check_reconciliation_subject(
        receipt.subjects.source.commit.as_deref(),
        &manifest.prepared_swarm_sha,
        "source",
        "prepared_swarm_sha",
        state,
    );
    check_reconciliation_subject(
        receipt.subjects.target.commit.as_deref(),
        &manifest.release_base_sha,
        "target",
        "release_base_sha",
        state,
    );
}

/// Compare one reconciliation subject commit against the commit this manifest
/// declares, keeping "reconciled a different tree" and "never recorded which
/// tree" apart.
fn check_reconciliation_subject(
    observed: Option<&str>,
    declared: &str,
    subject: &str,
    field: &str,
    state: &mut PlanState,
) {
    match observed {
        Some(commit) if commit == declared => {}
        Some(commit) => state.block(
            "reconciliation_stale",
            format!(
                "the reconciliation receipt reconciled {subject} {commit} but this manifest projects {field} {declared}"
            ),
            "release/ci",
        ),
        None => state.not_proven(
            "reconciliation_identity_unresolved",
            format!(
                "the reconciliation receipt records no {subject} commit, so it cannot be shown to have reconciled {field} {declared}"
            ),
            "release/ci",
        ),
    }
}

fn validate_rows(
    manifest: &Manifest,
    repo_root: &Path,
    loader: InputLoader,
    tree: TreeProbe,
    product_surface: &ProductSurface,
    state: &mut PlanState,
) {
    let declared_inputs: BTreeSet<&str> =
        manifest.inputs.iter().map(|input| input.id.as_str()).collect();
    let mut seen: BTreeSet<&str> = BTreeSet::new();

    for row in &manifest.paths {
        if !valid_repository_path(&row.path) {
            state.not_proven(
                "row_path_invalid",
                format!("row path {:?} is not a repository-relative POSIX path", row.path),
                "release/ci",
            );
            continue;
        }
        if !seen.insert(row.path.as_str()) {
            state.not_proven(
                "row_duplicate_path",
                format!("path {} carries more than one projection row", row.path),
                "release/ci",
            );
        }

        validate_row_digests(row, state);
        validate_row_authority(row, &declared_inputs, repo_root, loader, state);

        // `classify` decides the product surface from the string this row
        // declares; `loader` reads whatever the filesystem resolves that string
        // to. Where those differ the guard and the read are talking about
        // different files, and the row passes while real product content is
        // displaced.
        //
        // The concrete case is a case-insensitive volume (Windows, default
        // macOS). A `drop_swarm_only` row naming
        // `Clients/Sublime/LSP-perllsp/plugin.py` matches no entry in
        // `PRODUCT_PATH_SEGMENTS` (compared case-sensitively), carries no
        // product extension, and does not equal the exact-path ledger entry
        // `clients/sublime/LSP-perllsp/plugin.py` (`entry_governs` compares with
        // `==`), so it classifies as unprotected — while `load_input`
        // canonicalizes and opens the real plugin. A symlinked spelling
        // disagrees the same way. Dot-relative spellings do not reach here:
        // `valid_repository_path` already rejects any `.` or `..` segment, so
        // case folding and symlinks are the routes this guard answers.
        //
        // Require the two spellings to agree before any surface decision is
        // made. Only a path that actually resolves is checked: an absent path
        // is the `row_source_absent` / release-only case handled below, where
        // non-resolution is the finding rather than a spelling fault.
        if let Some(resolved) = resolve_repo_relative(repo_root, &row.path)
            && resolved != row.path
        {
            state.block(
                "row_path_not_canonical",
                format!(
                    "row {} resolves to {} in this checkout; the surface classifier reads the declared spelling while the loader reads the resolved one, so a row must name the path as the filesystem spells it",
                    row.path, resolved
                ),
                "release/ci",
            );
        }

        let displaces = row_displaces_swarm_content(row);
        let mut surface = product_surface.classify(&row.path, parse_date(&manifest.planned_at));

        // Every row names content in `S`, whatever it then does with it: a
        // translation rewrites those bytes for the destination context, and a
        // displacement removes or replaces them. So every row's source must
        // resolve in the checkout, which the checkout binding has established
        // *is* `prepared_swarm_sha`.
        //
        // Restricting this to displacing rows let a translation name a path
        // that exists nowhere, attach any well-formed `source_digest`, and
        // pass — a plan asserting a translation of content that was never
        // established to exist.
        //
        // The crate-root probe stays inside the displacing branch below,
        // because it exists to protect product content from displacement.
        // Translating product code is explicitly allowed.
        // One exception, and the manifest declares it rather than the planner
        // inferring it. `preserve_release` keeps what the release repository
        // already has, and the contract lets such a row carry no
        // `source_digest` at all — the schema constrains only
        // `expected_public_digest` and `release_base_digest` for this action.
        // That shape means "this path is release-only", so its absence from `S`
        // is the declared state rather than a defect.
        //
        // The complement below is what stops the exemption becoming the way
        // around the rule: a row claiming no source while the path *is* in `S`
        // understates what publication displaces.
        let release_only = row.action == Action::PreserveRelease && row.source_digest.is_none();

        // This is the planner's one *permissive* reading of absence, so it is
        // the one place the worktree cannot be the witness. A sparse checkout
        // omits tracked paths outside its cone while `HEAD` matches and
        // `git status` stays clean, so "not on disk" would let a row claim to
        // be release-only over content that is in `prepared_swarm_sha`. Ask the
        // commit tree instead; everywhere else absence is refusal, where the
        // worktree answer is merely over-strict rather than unsafe.
        if release_only {
            match tree(repo_root, &manifest.prepared_swarm_sha, &row.path) {
                Some(true) => state.block(
                    "row_release_only_source_present",
                    format!(
                        "row {} declares no source_digest, so it claims to be release-only, but the path exists in prepared_swarm_sha {}; declare the source it displaces",
                        row.path, manifest.prepared_swarm_sha
                    ),
                    "release/ci",
                ),
                // Genuinely release-only: the declared state, confirmed against
                // the commit rather than inferred from the working tree.
                Some(false) => {}
                None => state.not_proven(
                    "row_release_only_unverifiable",
                    format!(
                        "row {} claims to be release-only, but whether it exists in prepared_swarm_sha {} could not be established from the commit tree",
                        row.path, manifest.prepared_swarm_sha
                    ),
                    "release/ci",
                ),
            }
        }

        let mut source_resolved = true;
        // A release-only row was just judged against the commit tree; asking the
        // worktree as well would only re-raise its absence as a defect.
        // Everything after this match still applies to it.
        match if release_only { Err(LoadFailure::Missing) } else { loader(repo_root, &row.path) } {
            Err(LoadFailure::Missing) if release_only => source_resolved = false,
            Ok(_) => {}
            Err(LoadFailure::Unreadable(ref reason)) if reason == NOT_A_REGULAR_FILE => {
                source_resolved = false;
                if displaces {
                    state.block(
                        "row_displaces_directory",
                        format!(
                            "row {} displaces a directory, which carries every path beneath it; name the exact files instead",
                            row.path
                        ),
                        "release/ci",
                    );
                } else {
                    // A row carries one `source_digest`, which cannot describe a
                    // subtree, so a directory is incoherent here too.
                    state.block(
                        "row_source_not_a_file",
                        format!(
                            "row {} names a directory, but a row declares one source digest; name the exact files instead",
                            row.path
                        ),
                        "release/ci",
                    );
                }
            }
            // Absent from this checkout. Row digests are declarative and the
            // planner resolves neither `S` nor `R` as trees, so nothing here can
            // establish what the row names. Refuse rather than assume.
            Err(LoadFailure::Missing) => {
                source_resolved = false;
                state.not_proven(
                    "row_source_absent",
                    format!(
                        "row {} names a path absent from the checkout at prepared_swarm_sha {}, so its declared source content cannot be established",
                        row.path, manifest.prepared_swarm_sha
                    ),
                    "release/ci",
                );
            }
            Err(failure) => {
                source_resolved = false;
                report_load_failure(
                    state,
                    "row",
                    &format!("row {}", row.path),
                    &row.path,
                    &failure,
                );
            }
        }

        // A displacing row that names a crate root takes the whole crate with
        // it. The classifiers above only see the row string, so probe for the
        // build manifest a crate root would carry.
        if displaces && surface != SurfaceVerdict::ProductOrTest && !source_resolved {
            let crate_manifest = format!("{}/Cargo.toml", row.path);
            if loader(repo_root, &crate_manifest).is_ok() {
                surface = SurfaceVerdict::ProductOrTest;
            }
        }
        let product_bearing = surface == SurfaceVerdict::ProductOrTest;

        if displaces && surface == SurfaceVerdict::ClassificationExpired {
            state.not_proven(
                "row_product_classification_expired",
                format!(
                    "row {} displaces content whose product classification has expired, so the exclusion cannot be checked against current authority",
                    row.path
                ),
                "release/ci",
            );
        } else if displaces && product_bearing {
            state.block(
                "row_product_bearing_exclusion",
                format!(
                    "row {} uses {} / {} on a path the repository classifies as product or test work; publication projection may not displace it",
                    row.path,
                    row.action.as_str(),
                    row.class.as_str()
                ),
                "release/ci",
            );
        } else if displaces && !product_surface.available {
            state.not_proven(
                "row_product_bearing_unverifiable",
                format!(
                    "row {} displaces swarm content but the product surface could not be consulted",
                    row.path
                ),
                "release/ci",
            );
        }

        // A translation may touch product code, but only to repair destination
        // context (a repository URL, a branch name, an issue reference) inside
        // it. Any other class on product code is a substantive product change
        // presented as publication-only.
        if row.action == Action::Translate
            && product_bearing
            && !matches!(
                row.class,
                Class::RepositoryContext | Class::BranchContext | Class::IssueReference
            )
        {
            state.block(
                "row_product_translation_class_invalid",
                format!(
                    "row {} translates product or test work under class {}; only destination-context classes may translate product code",
                    row.path,
                    row.class.as_str()
                ),
                "release/ci",
            );
        }
    }

    // Parent/child ambiguity: two rows may not claim overlapping authority over
    // the same subtree, because the projection order between them is undefined.
    let mut sorted: Vec<&str> = seen.iter().copied().collect();
    sorted.sort_unstable();
    for (index, parent) in sorted.iter().enumerate() {
        for child in sorted.iter().skip(index + 1) {
            if is_path_prefix(parent, child) {
                state.not_proven(
                    "row_path_ambiguous",
                    format!("row {parent} and row {child} claim overlapping projection authority"),
                    "release/ci",
                );
            }
        }
    }
}

fn validate_row_digests(row: &PathRow, state: &mut PlanState) {
    for (field, digest) in [
        ("source_digest", row.source_digest.as_deref()),
        ("release_base_digest", row.release_base_digest.as_deref()),
        ("expected_public_digest", row.expected_public_digest.as_deref()),
    ] {
        if let Some(value) = digest
            && !is_sha256_digest(value)
        {
            state.not_proven(
                "row_digest_malformed",
                format!("row {} declares a malformed {field}", row.path),
                "release/ci",
            );
        }
    }

    match row.action {
        Action::DropSwarmOnly => {
            if row.expected_public_digest.is_some() {
                state.not_proven(
                    "row_expected_digest_inconsistent",
                    format!(
                        "row {} drops the path from publication but still declares expected_public_digest",
                        row.path
                    ),
                    "release/ci",
                );
            }
            if row.source_digest.is_none() {
                state.not_proven(
                    "row_source_digest_missing",
                    format!("row {} drops a path that it does not prove exists in S", row.path),
                    "release/ci",
                );
            }
        }
        Action::PreserveRelease => {
            if row.expected_public_digest.is_none() {
                state.not_proven(
                    "row_expected_digest_missing",
                    format!("row {} declares no expected_public_digest", row.path),
                    "release/ci",
                );
            }
            if row.release_base_digest.is_none() {
                state.not_proven(
                    "row_release_base_digest_missing",
                    format!(
                        "row {} preserves release content but does not prove it exists in R",
                        row.path
                    ),
                    "release/ci",
                );
            }
            if row.expected_public_digest.is_some()
                && row.expected_public_digest != row.release_base_digest
            {
                state.not_proven(
                    "row_preserve_release_diverges",
                    format!(
                        "row {} preserves release content but projects a digest other than R's",
                        row.path
                    ),
                    "release/ci",
                );
            }
        }
        Action::Translate | Action::Regenerate => {
            if row.expected_public_digest.is_none() {
                state.not_proven(
                    "row_expected_digest_missing",
                    format!("row {} declares no expected_public_digest", row.path),
                    "release/ci",
                );
            }
            if row.source_digest.is_none() {
                state.not_proven(
                    "row_source_digest_missing",
                    format!(
                        "row {} {}s content it does not prove exists in S",
                        row.path,
                        row.action.as_str()
                    ),
                    "release/ci",
                );
            }
            if row.action == Action::Translate
                && row.source_digest.is_some()
                && row.source_digest == row.expected_public_digest
            {
                state.not_proven(
                    "row_translation_is_identity",
                    format!(
                        "row {} declares a translation whose expected output equals its source",
                        row.path
                    ),
                    "release/ci",
                );
            }
        }
    }
}

/// `authority_ref` must resolve to something a reviewer can open: a declared
/// release input, an issue reference, or a repository-relative document.
fn validate_row_authority(
    row: &PathRow,
    declared_inputs: &BTreeSet<&str>,
    repo_root: &Path,
    loader: InputLoader,
    state: &mut PlanState,
) {
    let reference = row.authority_ref.trim();
    if reference.is_empty() {
        state.not_proven(
            "row_authority_missing",
            format!("row {} declares no authority", row.path),
            "release/ci",
        );
        return;
    }
    if declared_inputs.contains(reference) {
        return;
    }
    if is_issue_reference(reference) {
        return;
    }
    if valid_repository_path(reference) && looks_like_document(reference) {
        // A document authority is only an authority if a reviewer can open it,
        // so the reference is resolved rather than merely shaped.
        if let Err(failure) = loader(repo_root, reference) {
            report_load_failure(
                state,
                "row_authority",
                &format!("row {}'s authority document", row.path),
                reference,
                &failure,
            );
        }
        return;
    }
    state.not_proven(
        "row_authority_unresolved",
        format!(
            "row {} names authority {:?}, which is neither a declared release input, an issue reference, nor a repository-relative document",
            row.path, row.authority_ref
        ),
        "release/ci",
    );
}

fn validate_invariants(
    manifest: &Manifest,
    repo_root: &Path,
    loader: InputLoader,
    state: &mut PlanState,
) {
    let declared_inputs: BTreeSet<InputId> = manifest.inputs.iter().map(|input| input.id).collect();
    let mut seen: BTreeSet<InvariantId> = BTreeSet::new();

    for invariant in &manifest.invariants {
        if !seen.insert(invariant.id) {
            state.not_proven(
                "invariant_duplicate",
                format!("invariant {} is declared more than once", invariant.id.as_str()),
                "release/ci",
            );
        }

        // An invariant is settled against release inputs. Naming a source the
        // manifest never bound means nothing was actually compared.
        for source in &invariant.sources {
            if !declared_inputs.contains(source) {
                state.not_proven(
                    "invariant_source_undeclared",
                    format!(
                        "invariant {} cites release input {} which the manifest does not declare",
                        invariant.id.as_str(),
                        source.as_str()
                    ),
                    "release/ci",
                );
            }
        }

        match invariant.result {
            Verdict::Pass => {
                if invariant.evidence.is_empty() {
                    state.not_proven(
                        "invariant_unevidenced_pass",
                        format!("invariant {} claims pass with no evidence", invariant.id.as_str()),
                        "release/ci",
                    );
                }
                // A non-empty evidence array is not evidence. Resolve each
                // reference the same way live-control evidence is resolved, so
                // an invented citation cannot carry a required invariant.
                for evidence in &invariant.evidence {
                    validate_evidence_reference(
                        manifest,
                        &format!("invariant {}", invariant.id.as_str()),
                        None,
                        evidence,
                        repo_root,
                        loader,
                        state,
                    );
                    validate_invariant_evidence_applies(manifest, invariant, evidence, state);
                }
            }
            Verdict::Blocked => state.block(
                "invariant_blocked",
                format!("required invariant {} is blocked", invariant.id.as_str()),
                "release/ci",
            ),
            Verdict::NotProven => state.not_proven(
                "invariant_not_proven",
                format!("required invariant {} is not proven", invariant.id.as_str()),
                "release/ci",
            ),
        }
    }

    // Exhaustive coverage: a projection that simply omits an invariant has not
    // settled it, and a passing plan must not be reachable by declaring fewer.
    for required in REQUIRED_INVARIANT_IDS {
        if !seen.contains(&required) {
            state.not_proven(
                "invariant_required_missing",
                format!("required invariant {} is not declared", required.as_str()),
                "release/ci",
            );
        }
    }
}

fn validate_live_controls(
    manifest: &Manifest,
    repo_root: &Path,
    loader: InputLoader,
    state: &mut PlanState,
) {
    for (name, control) in [
        ("branch_rules", &manifest.live_controls.branch_rules),
        ("environments", &manifest.live_controls.environments),
        ("quality_exceptions", &manifest.live_controls.quality_exceptions),
    ] {
        match control.result {
            LiveResult::Proven => {
                let live: Vec<&Evidence> = control
                    .evidence
                    .iter()
                    .filter(|evidence| evidence.kind == EvidenceKind::LiveReceipt)
                    .collect();
                if live.is_empty() {
                    state.not_proven(
                        "live_control_source_only",
                        format!(
                            "live control {name} claims proven without a live receipt; checked-in policy is not live enforcement proof"
                        ),
                        "release/ci",
                    );
                }
                // The `live_receipt` label is a claim, not proof. Resolve and
                // hash every referenced receipt so a nonexistent or altered
                // observation cannot prove a live control.
                for evidence in live {
                    validate_live_receipt(manifest, name, evidence, repo_root, loader, state);
                }
            }
            LiveResult::Blocked => state.block(
                "live_control_blocked",
                format!("live control {name} is blocked"),
                "release/ci",
            ),
            LiveResult::NotProven => state.not_proven(
                "live_control_not_proven",
                format!("live control {name} is not proven"),
                "release/ci",
            ),
        }

        // Non-live evidence must not carry a digest it does not earn: only
        // resolved observations are hashed, so a digest on a ruling or a
        // document would read as verification that never happened.
        for evidence in &control.evidence {
            if evidence.kind != EvidenceKind::LiveReceipt {
                validate_evidence_reference(
                    manifest,
                    &format!("live control {name}"),
                    Some(name),
                    evidence,
                    repo_root,
                    loader,
                    state,
                );
            }
        }
    }
}

/// Only a resolved observation is hashed, so a digest on a document or a ruling
/// would read as verification that never happened. The rule belongs to the
/// evidence role, so it applies wherever the role appears — under a live
/// control or under an invariant.
fn reject_unearned_digest(subject: &str, evidence: &Evidence, state: &mut PlanState) {
    if evidence.digest.is_some() {
        state.not_proven(
            "evidence_digest_unexpected",
            format!(
                "{subject} attaches a digest to {} evidence, which the planner does not hash",
                evidence.kind.as_str()
            ),
            "release/ci",
        );
    }
}

/// Evidence must be *about* the invariant it is filed under. A document that
/// exists but belongs to an input this invariant never declared did not settle
/// anything here, so citing it is not proof, only a resolvable path.
fn validate_invariant_evidence_applies(
    manifest: &Manifest,
    invariant: &Invariant,
    evidence: &Evidence,
    state: &mut PlanState,
) {
    if evidence.kind != EvidenceKind::RepositorySource {
        return;
    }
    let declared: BTreeSet<&str> = manifest
        .inputs
        .iter()
        .filter(|input| invariant.sources.contains(&input.id))
        .map(|input| input.path.as_str())
        .collect();
    if declared.contains(evidence.reference.trim()) {
        return;
    }
    state.not_proven(
        "invariant_evidence_inapplicable",
        format!(
            "invariant {} cites repository source {:?}, which is not one of its declared sources {:?}",
            invariant.id.as_str(),
            evidence.reference,
            declared
        ),
        "release/ci",
    );
}

/// Resolve one evidence reference according to its role.
///
/// `live_receipt` goes through the digest-bound path. `repository_source` must
/// name a document that exists under the repository root. `review_ruling` must
/// be an issue reference. Anything that resolves to nothing is not evidence.
fn validate_evidence_reference(
    manifest: &Manifest,
    subject: &str,
    control: Option<&str>,
    evidence: &Evidence,
    repo_root: &Path,
    loader: InputLoader,
    state: &mut PlanState,
) {
    match evidence.kind {
        EvidenceKind::LiveReceipt => {
            // Outside a live control there is no control identity to bind the
            // observation to, so the role is not usable as invariant evidence.
            let Some(control) = control else {
                state.not_proven(
                    "evidence_live_receipt_out_of_scope",
                    format!(
                        "{subject} cites live-receipt evidence, which can only prove a live control"
                    ),
                    "release/ci",
                );
                return;
            };
            validate_live_receipt(manifest, control, evidence, repo_root, loader, state);
        }
        EvidenceKind::RepositorySource => {
            reject_unearned_digest(subject, evidence, state);
            if !valid_repository_path(&evidence.reference) {
                state.not_proven(
                    "evidence_path_invalid",
                    format!(
                        "{subject} cites repository source {:?}, which is not a repository-relative POSIX path",
                        evidence.reference
                    ),
                    "release/ci",
                );
                return;
            }
            if let Err(failure) = loader(repo_root, &evidence.reference) {
                report_load_failure(
                    state,
                    "evidence",
                    &format!("{subject}'s repository source"),
                    &evidence.reference,
                    &failure,
                );
            }
        }
        EvidenceKind::ReviewRuling => {
            reject_unearned_digest(subject, evidence, state);
            let reference = evidence.reference.trim();
            if !is_issue_reference(reference) {
                state.not_proven(
                    "evidence_ruling_unresolved",
                    format!(
                        "{subject} cites review ruling {:?}, which is not an issue reference",
                        evidence.reference
                    ),
                    "release/ci",
                );
            }
        }
    }
}

/// Resolve one `live_receipt` reference and prove it is a live observation of
/// this control, for this release and repository, that passed, and that is
/// fresh enough.
///
/// The digest is kept as the byte-identity layer underneath: it proves the
/// file did not change since the manifest was written. Everything below proves
/// the file means what the manifest claims it means. A digest alone would let
/// any repository file, correctly hashed, mark a control proven.
fn validate_live_receipt(
    manifest: &Manifest,
    control: &str,
    evidence: &Evidence,
    repo_root: &Path,
    loader: InputLoader,
    state: &mut PlanState,
) {
    let subject = format!("live control {control}");

    let Some(declared) = evidence.digest.as_deref() else {
        state.not_proven(
            "live_receipt_undigested",
            format!(
                "{subject} cites live receipt {} without a digest, so the observation cannot be bound",
                evidence.reference
            ),
            "release/ci",
        );
        return;
    };
    if !is_sha256_digest(declared) {
        state.not_proven(
            "live_receipt_digest_malformed",
            format!("{subject} cites live receipt {} with a malformed digest", evidence.reference),
            "release/ci",
        );
        return;
    }
    if !valid_repository_path(&evidence.reference) {
        state.not_proven(
            "live_receipt_path_invalid",
            format!(
                "{subject} cites live receipt {:?}, which is not a repository-relative POSIX path",
                evidence.reference
            ),
            "release/ci",
        );
        return;
    }

    let raw = match loader(repo_root, &evidence.reference) {
        Ok(bytes) => bytes,
        Err(failure) => {
            report_load_failure(
                state,
                "live_receipt",
                &format!("{subject}'s receipt"),
                &evidence.reference,
                &failure,
            );
            return;
        }
    };

    let observed = sha256_digest(&raw);
    if observed != declared {
        state.not_proven(
            "live_receipt_digest_mismatch",
            format!(
                "{subject} cites live receipt {} which hashes to {observed} but is declared as {declared}",
                evidence.reference
            ),
            "release/ci",
        );
        return;
    }

    let receipt: LiveControlReceipt = match serde_json::from_slice(&raw) {
        Ok(receipt) => receipt,
        Err(error) => {
            state.not_proven(
                "live_receipt_unreadable",
                format!(
                    "{subject} cites {}, which is not a {LIVE_CONTROL_RECEIPT_SCHEMA_VERSION}: {error}",
                    evidence.reference
                ),
                "release/ci",
            );
            return;
        }
    };

    if receipt.schema_version != LIVE_CONTROL_RECEIPT_SCHEMA_VERSION {
        state.not_proven(
            "live_receipt_schema_version_unknown",
            format!(
                "{subject} cites a receipt declaring schema_version {} but this planner consumes {LIVE_CONTROL_RECEIPT_SCHEMA_VERSION}",
                receipt.schema_version
            ),
            "release/ci",
        );
        return;
    }

    // Subject binding: an observation of another control, repository or release
    // is not evidence about this one, however well-formed it is.
    if receipt.control != control {
        state.not_proven(
            "live_receipt_control_mismatch",
            format!("{subject} cites a receipt that observed control {}", receipt.control),
            "release/ci",
        );
    }
    if receipt.repository != manifest.publication_repository {
        state.not_proven(
            "live_receipt_repository_mismatch",
            format!(
                "{subject} cites a receipt for repository {} but this manifest publishes to {}",
                receipt.repository, manifest.publication_repository
            ),
            "release/ci",
        );
    }
    if receipt.release != manifest.release {
        state.not_proven(
            "live_receipt_release_mismatch",
            format!(
                "{subject} cites a receipt for release {} but this manifest projects {}",
                receipt.release, manifest.release
            ),
            "release/ci",
        );
    }

    match receipt.result {
        LiveResult::Proven => {}
        LiveResult::Blocked => state.block(
            "live_receipt_observation_blocked",
            format!("{subject}'s observation recorded a blocked control"),
            "release/ci",
        ),
        LiveResult::NotProven => state.not_proven(
            "live_receipt_observation_not_proven",
            format!("{subject}'s observation did not establish the control"),
            "release/ci",
        ),
    }

    if receipt.observation_method.trim().is_empty()
        || receipt.observation_authority.trim().is_empty()
        || receipt.observed_state.is_empty()
    {
        state.not_proven(
            "live_receipt_observation_empty",
            format!("{subject}'s receipt records no method, authority, or observed state"),
            "release/ci",
        );
    }

    validate_observation_freshness(manifest, control, &receipt, state);
}

/// Freshness against the manifest's declared `planned_at`, never against
/// wall-clock now: a plan must reach the same verdict whenever it is re-run.
fn validate_observation_freshness(
    manifest: &Manifest,
    control: &str,
    receipt: &LiveControlReceipt,
    state: &mut PlanState,
) {
    let max_age = match control {
        "branch_rules" => manifest.live_controls.branch_rules.max_observation_age_days,
        "environments" => manifest.live_controls.environments.max_observation_age_days,
        _ => manifest.live_controls.quality_exceptions.max_observation_age_days,
    };

    let (Some(planned), Some(observed)) =
        (parse_date(&manifest.planned_at), parse_date(&receipt.observed_at))
    else {
        state.not_proven(
            "live_receipt_date_malformed",
            format!(
                "live control {control} cannot be aged: planned_at {:?} / observed_at {:?}",
                manifest.planned_at, receipt.observed_at
            ),
            "release/ci",
        );
        return;
    };

    let age = (planned - observed).num_days();
    if age < 0 {
        state.not_proven(
            "live_receipt_observed_after_plan",
            format!(
                "live control {control} cites an observation dated {}, after this plan's {}",
                receipt.observed_at, manifest.planned_at
            ),
            "release/ci",
        );
    } else if age > max_age {
        state.not_proven(
            "live_receipt_stale",
            format!(
                "live control {control} cites an observation {age} day(s) old, beyond the declared {max_age}-day horizon"
            ),
            "release/ci",
        );
    }
}

fn parse_date(value: &str) -> Option<chrono::NaiveDate> {
    chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()
}

fn validate_declared_blockers(manifest: &Manifest, state: &mut PlanState) {
    for blocker in &manifest.blockers {
        state.block(
            "manifest_declared_blocker",
            format!("[{}] {}", blocker.code, blocker.message),
            &blocker.owner,
        );
    }
}

fn write_receipt(path: &Path, receipt: &Receipt) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating receipt directory {}", parent.display()))?;
    }
    let content =
        serde_json::to_string_pretty(receipt).context("serializing publication-sync receipt")?;

    // Write through a temporary file in the destination directory and rename.
    // A direct write leaves malformed JSON behind if the process dies partway,
    // and a consumer cannot tell a truncated receipt from a real one. Staging in
    // the destination directory (rather than the system temporary directory)
    // keeps the rename on one filesystem, so it is actually atomic.
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut staged = NamedTempFile::new_in(directory)
        .with_context(|| format!("staging publication-sync receipt for {}", path.display()))?;
    staged
        .write_all(format!("{content}\n").as_bytes())
        .with_context(|| format!("writing publication-sync receipt {}", path.display()))?;
    staged
        .flush()
        .with_context(|| format!("flushing publication-sync receipt {}", path.display()))?;

    // Publishing must not decide for the operator who can read the receipt.
    // `NamedTempFile` creates at 0600 whatever the creation mask says, so
    // neither of the simple options is right: keeping 0600 silently narrows a
    // published artifact other tooling consumes, and forcing a fixed 0644
    // both ignores the mask on a new receipt — under `umask 077` an ordinary
    // create would have produced 0600 — and widens a destination the operator
    // deliberately restricted, turning a 0600 receipt into a group- and
    // world-readable one on replacement. That last case is the damaging one:
    // for a plan written into a shared directory it discloses the artifact.
    //
    // So take the destination's own mode when replacing one, and otherwise
    // whatever an ordinary create would have produced in this directory.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = match fs::metadata(path) {
            // Replacing a regular receipt: keep exactly the bits it carries.
            Ok(destination) if destination.is_file() => destination.permissions().mode() & 0o777,
            // Anything else at the destination is not a receipt whose
            // permissions could be preserved, and the rename below decides
            // whether it can be replaced at all.
            Ok(_) => mode_an_ordinary_create_would_use(directory)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                mode_an_ordinary_create_would_use(directory)?
            }
            // A destination that exists but cannot be inspected must not be
            // treated as absent: publishing it with a fresh mode would be
            // exactly the widening this guard exists to prevent.
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("reading the mode of the receipt destination {}", path.display())
                });
            }
        };
        staged.as_file().set_permissions(fs::Permissions::from_mode(mode)).with_context(|| {
            format!("setting permissions on publication-sync receipt {}", path.display())
        })?;
    }

    // `flush` only moves the bytes from userspace into the kernel, so a power
    // loss after the rename can leave the destination name visible over data
    // blocks that were never committed — a consumer reading a truncated or empty
    // receipt, which is the exact hazard the rename above exists to prevent.
    // Force the contents out before the name starts pointing at them.
    //
    // This does not make the receipt fully crash-durable: the directory entry
    // the rename creates is itself unsynced, so a crash can still lose the
    // publication entirely. Losing it is safe — the planner is read-only and
    // deterministic, so re-running reproduces the same receipt — whereas
    // *keeping* the name over unwritten data is not, and that is the half
    // closed here.
    staged
        .as_file()
        .sync_all()
        .with_context(|| format!("syncing publication-sync receipt {} to disk", path.display()))?;

    staged.persist(path).map_err(|error| {
        eyre!("publishing publication-sync receipt {}: {error}", path.display())
    })?;
    Ok(())
}

/// The mode an ordinary create would produce in `directory` under this
/// process's creation mask.
///
/// Measured rather than computed: `umask` cannot be read without also setting
/// it, so asking the kernel for the current mask would race every other thread
/// in this process. `Builder::permissions` hands the mode to `open(2)`
/// (tempfile 3.27's unix `create_named` calls `open_options.mode(..)`), and
/// `open` applies the creation mask to it, so the mode the probe is granted is
/// by construction the mode an ordinary create would have been granted.
///
/// The probe is deliberately empty and separate from the staging file: the
/// receipt's bytes stay at tempfile's private 0600 until the final mode is
/// applied, so they are never briefly readable by anyone the destination would
/// not have allowed. It lands in the directory staging already uses — which the
/// caller has created and written to — so it adds no new failure mode.
///
/// The probe is removed through `close` rather than by dropping it:
/// `NamedTempFile`'s `Drop` discards a failed unlink, so dropping would let
/// this return a mode while leaving a second artifact beside the receipt, and
/// `close` returns that error instead. An early return above still removes the
/// probe on drop, which is the case where there is no mode to return anyway.
#[cfg(unix)]
fn mode_an_ordinary_create_would_use(directory: &Path) -> Result<u32> {
    use std::os::unix::fs::PermissionsExt as _;

    let probe = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o666))
        .tempfile_in(directory)
        .with_context(|| format!("probing the creation mask in {}", directory.display()))?;
    let granted = probe.as_file().metadata().map(|metadata| metadata.permissions().mode() & 0o777);
    // Remove it whether or not the mode could be read, and report either
    // failure rather than silently preferring one.
    let closed = probe.close();
    let granted = granted
        .with_context(|| format!("reading the creation-mask probe in {}", directory.display()))?;
    closed
        .with_context(|| format!("removing the creation-mask probe in {}", directory.display()))?;
    Ok(granted)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod source_tests;
