//! Landed evidence authorities consumed by the final-freeze semantic path.
//!
//! Each method reuses the owning validator. Where no executable authority has
//! landed, the production answer is `not_proven`; this module never substitutes
//! a generic `{subject, status}` wrapper for a missing producer.

use super::inputs::{parse_json, sha256_digest};
use super::refusal::{Refusal, RefusalCode, ensure};
use super::subjects::Checkout;
use crate::tasks::sync_divergence;
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use xtask::pre_freeze_public_beta_acceptance::{
    InstalledQualification, Recommendation, Role, TopologyRequirements, parse_v2, validate_v2,
};

/// Facts one leaf authority established. The engine compares the subject and
/// topology first, so a verdict about another candidate is never consulted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LeafFacts {
    pub(crate) subject_sha: String,
    pub(crate) topology_digest: String,
    /// A demonstrated failure.
    pub(crate) failure: Option<String>,
    /// Missing proof. A leaf is admitted only with neither a failure nor a gap.
    pub(crate) gap: Option<String>,
}

/// Exact topology bytes plus the checkout they claim to describe.
pub(crate) struct TopologySubject<'a> {
    pub(crate) checkout: &'a Checkout,
    pub(crate) sha: &'a str,
    pub(crate) bytes: &'a [u8],
    pub(crate) manifest: &'a TopologyManifest,
}

/// The two topology fields this consumer reads after the landed checker passes.
#[derive(Debug, Clone, serde::Deserialize)]
pub(crate) struct TopologyManifest {
    pub(crate) schema: u64,
    pub(crate) release: String,
    pub(crate) frozen_product_sha: String,
    #[serde(default)]
    pub(crate) prepared_swarm_sha: Option<String>,
    pub(crate) binary_targets: Vec<TopologyTarget>,
    pub(crate) sources: std::collections::BTreeMap<String, Value>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub(crate) struct TopologyTarget {
    pub(crate) target: String,
    pub(crate) os: String,
    pub(crate) architecture: String,
}

pub(crate) trait Authorities {
    fn frozen_topology(&self, frozen: &TopologySubject<'_>) -> Result<(), Refusal>;

    fn prepared_topology(
        &self,
        frozen: &TopologySubject<'_>,
        prepared: &TopologySubject<'_>,
        vsix_mapping: Option<&[u8]>,
    ) -> Result<(), Refusal>;

    fn installed_acceptance(
        &self,
        packet: &[u8],
        requirements: &[u8],
        topology: &TopologyManifest,
    ) -> Result<LeafFacts, Refusal>;

    fn release_integrity(
        &self,
        evidence: &[u8],
        subject_sha: &str,
        topology_digest: &str,
    ) -> Result<LeafFacts, Refusal>;
}

/// The authorities that exist on main.
pub(crate) struct LandedAuthorities {
    pub(crate) verifier_root: PathBuf,
}

impl LandedAuthorities {
    fn check_topology(&self, arguments: &[&std::ffi::OsStr]) -> Result<(), Refusal> {
        let output = python()
            .arg(self.verifier_root.join("scripts/generate_release_topology.py"))
            .arg("--check")
            .args(arguments)
            .current_dir(&self.verifier_root)
            .output()
            .map_err(|error| not_proven(format!("topology checker could not run: {error}")))?;
        accept(&output, RefusalCode::TopologyInvalid, "topology checker")
    }
}

impl Authorities for LandedAuthorities {
    fn frozen_topology(&self, frozen: &TopologySubject<'_>) -> Result<(), Refusal> {
        let scratch = Scratch::new()?;
        let manifest = scratch.write("frozen.json", frozen.bytes)?;
        let schema = frozen.manifest.schema.to_string();
        self.check_topology(&[
            "--schema-version".as_ref(),
            schema.as_ref(),
            "--release".as_ref(),
            frozen.manifest.release.as_ref(),
            "--frozen-product-sha".as_ref(),
            frozen.sha.as_ref(),
            "--root".as_ref(),
            frozen.checkout.root().as_os_str(),
            "--output".as_ref(),
            manifest.as_os_str(),
        ])
    }

    fn prepared_topology(
        &self,
        frozen: &TopologySubject<'_>,
        prepared: &TopologySubject<'_>,
        vsix_mapping: Option<&[u8]>,
    ) -> Result<(), Refusal> {
        let scratch = Scratch::new()?;
        let frozen_manifest = scratch.write("frozen.json", frozen.bytes)?;
        let prepared_manifest = scratch.write("prepared.json", prepared.bytes)?;
        let mapping =
            vsix_mapping.map(|bytes| scratch.write("vsix-mapping.json", bytes)).transpose()?;
        let schema = prepared.manifest.schema.to_string();
        let digest = sha256_digest(frozen.bytes).replacen("sha256:", "", 1);
        let mut arguments: Vec<&std::ffi::OsStr> = vec![
            "--schema-version".as_ref(),
            schema.as_ref(),
            "--release".as_ref(),
            prepared.manifest.release.as_ref(),
            "--frozen-product-sha".as_ref(),
            frozen.sha.as_ref(),
            "--prepared-swarm-sha".as_ref(),
            prepared.sha.as_ref(),
            "--frozen-topology".as_ref(),
            frozen_manifest.as_os_str(),
            "--frozen-topology-sha256".as_ref(),
            digest.as_ref(),
            "--frozen-root".as_ref(),
            frozen.checkout.root().as_os_str(),
            "--root".as_ref(),
            prepared.checkout.root().as_os_str(),
            "--output".as_ref(),
            prepared_manifest.as_os_str(),
        ];
        if let Some(mapping) = &mapping {
            arguments.extend(["--vsix-mapping".as_ref(), mapping.as_os_str()]);
        }
        self.check_topology(&arguments).map_err(as_product_change)
    }

    fn installed_acceptance(
        &self,
        packet: &[u8],
        requirements: &[u8],
        topology: &TopologyManifest,
    ) -> Result<LeafFacts, Refusal> {
        let invalid = |error: anyhow::Error| {
            Refusal::new(
                RefusalCode::EvidenceFailed,
                format!("installed acceptance packet is invalid: {error:#}"),
            )
        };
        let packet = parse_v2(packet).map_err(invalid)?;
        let requirements: TopologyRequirements =
            parse_json(requirements, "installed acceptance requirements")?;
        let report = validate_v2(&packet, &requirements).map_err(invalid)?;
        ensure(
            packet.source_version == topology.release,
            RefusalCode::EvidenceSubjectMismatch,
            || format!("installed acceptance ran version {}", packet.source_version),
        )?;
        // The caller supplies the row targets, so hold each journey to the platform
        // that the pinned topology gives its server artifact.
        for row in &packet.rows {
            let native = packet
                .artifacts
                .iter()
                .find(|artifact| artifact.id == row.artifacts.perllsp)
                .and_then(|artifact| {
                    topology.binary_targets.iter().find(|target| target.target == artifact.target)
                })
                .is_some_and(|target| target.os == row.platform && target.architecture == "x86_64");
            ensure(native, RefusalCode::TopologyMismatch, || {
                format!("installed journey {} did not run a {} x64 target", row.id, row.platform)
            })?;
        }
        // The packet author cannot drop a target that the pinned topology ships:
        // each needs preparation proof, whether or not a full journey ran on it.
        // The bundle validator accepts a target with any one artifact, so hold the
        // server and debugger inventories to the same targets.
        let of_role = |role: Role| -> BTreeSet<&str> {
            packet
                .artifacts
                .iter()
                .filter(|artifact| artifact.role == role)
                .map(|artifact| artifact.target.as_str())
                .collect()
        };
        let prepared: BTreeSet<&str> =
            packet.preparation.iter().map(|row| row.target.as_str()).collect();
        let shipped: BTreeSet<&str> =
            topology.binary_targets.iter().map(|target| target.target.as_str()).collect();
        for (subject, covered) in [
            ("preparation", prepared),
            ("perllsp", of_role(Role::Perllsp)),
            ("perl-dap", of_role(Role::PerlDap)),
        ] {
            ensure(covered == shipped, RefusalCode::TopologyMismatch, || {
                format!("installed {subject} covers {covered:?}, topology ships {shipped:?}")
            })?;
        }
        let failure = (report.bundle_recommendation == Recommendation::Blocked)
            .then(|| "installed acceptance is blocked".to_string());
        // No landed adapter turns a consistent bundle into executed proof.
        let gap = match report.installed_qualification {
            InstalledQualification::NotProven => Some(format!(
                "no executed-evidence authority has landed for {} external requirement(s)",
                report.evidence_requirements.len()
            )),
        };
        Ok(LeafFacts {
            subject_sha: packet.subject.repository_sha,
            topology_digest: packet.subject.topology_digest,
            failure,
            gap,
        })
    }

    fn release_integrity(
        &self,
        _evidence: &[u8],
        subject_sha: &str,
        topology_digest: &str,
    ) -> Result<LeafFacts, Refusal> {
        Ok(LeafFacts {
            subject_sha: subject_sha.to_string(),
            topology_digest: topology_digest.to_string(),
            failure: None,
            gap: Some(
                "release_integrity_closeout.v1 has no landed schema or validator (#6055)"
                    .to_string(),
            ),
        })
    }
}

/// Separate a demonstrated product change from a checker that merely refused.
///
/// The checker reports both through one exit status, but only the first may
/// tell an operator that the freeze itself is invalid. A prepared manifest that
/// disagrees with the frozen one is not such a demonstration: the document may
/// be wrong while the source is unchanged. That can understate a real change, but
/// the preparation still refuses.
///
/// The checker also reports a version bump in an unpublished crate that sets its
/// own version (`perl-tree-sitter-compat`, `perl-workspace-core`) as a change
/// outside version metadata. Preparation must leave those versions alone.
pub(crate) fn as_product_change(refusal: Refusal) -> Refusal {
    let product_change = [
        "prepared source changed outside version metadata",
        "prepared source changed workspace-inherited package membership",
    ]
    .into_iter()
    .any(|message| refusal.detail.contains(message));
    if product_change && refusal.code == RefusalCode::TopologyInvalid {
        Refusal::new(RefusalCode::PreparationProductChange, refusal.detail)
    } else {
        refusal
    }
}

/// Validate one packet with the landed `blocker_closeout.v1` validator.
pub(crate) fn validate_blocker_closeout(
    verifier_root: &Path,
    repository: &Path,
    blocker_id: &str,
    packet: &[u8],
) -> Result<(), Refusal> {
    let scratch = Scratch::new()?;
    let packet = scratch.write("closeout.json", packet)?;
    let output = python()
        .arg("-I")
        .arg(verifier_root.join("scripts/validate_blocker_closeout.py"))
        .arg("--packet")
        .arg(packet)
        .arg("--repository")
        .arg(repository)
        .output()
        .map_err(|error| not_proven(format!("blocker validator could not run: {error}")))?;
    accept(&output, RefusalCode::BlockerInvalid, &format!("blocker {blocker_id}"))
}

/// Reconcile one lineage ledger through the landed `sync-divergence` check.
pub(crate) fn reconcile_lineage(
    repository: &Path,
    source: &str,
    boundary: &str,
    target: &str,
    ledger: &[u8],
) -> Result<(), Refusal> {
    let scratch = Scratch::new()?;
    let ledger = scratch.write("ledger.json", ledger)?;
    let receipt = scratch.path("receipt.json");
    // The receipt carries the typed verdict and errors; the returned report
    // only restates them with this run's scratch path.
    let outcome = sync_divergence::check(sync_divergence::CheckConfig {
        source: source.to_string(),
        boundary: boundary.to_string(),
        target: target.to_string(),
        ledger,
        receipt: receipt.clone(),
        working_directory: Some(repository.to_path_buf()),
    });
    let receipt = fs::read(&receipt)
        .map_err(|error| not_proven(format!("lineage check wrote no receipt: {error}")))?;
    let receipt: Value = parse_json(&receipt, "lineage receipt")?;
    let verdict = receipt.get("verdict").and_then(Value::as_str).unwrap_or("missing");
    match (outcome, verdict) {
        (Ok(()), "pass") => Ok(()),
        (_, "blocked") => Err(Refusal::new(
            RefusalCode::EvidenceFailed,
            "lineage still has unresolved reconciliation decisions",
        )),
        _ => {
            let errors: Vec<&str> = receipt
                .get("errors")
                .and_then(Value::as_array)
                .map(|errors| errors.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            Err(not_proven(format!("lineage is {verdict}: {}", errors.join("; "))))
        }
    }
}

fn not_proven(detail: String) -> Refusal {
    Refusal::new(RefusalCode::NotProven, detail)
}

pub(crate) fn python() -> Command {
    let interpreter = if cfg!(windows) { "python" } else { "python3" };
    let mut command = xtask::git_environment::isolate(Command::new(interpreter));
    command
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env_remove("PYTHONPATH");
    command
}

pub(crate) fn accept(
    output: &std::process::Output,
    code: RefusalCode,
    name: &str,
) -> Result<(), Refusal> {
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("no detail");
    Err(Refusal::new(code, format!("{name} refused: {}", detail.trim())))
}

/// Captured evidence bytes handed to a path-based validator.
///
/// Validators read this private copy, so the bytes they judge are exactly the
/// bytes whose digest was checked.
pub(crate) struct Scratch {
    directory: tempfile::TempDir,
}

impl Scratch {
    pub(crate) fn new() -> Result<Self, Refusal> {
        tempfile::tempdir()
            .map(|directory| Self { directory })
            .map_err(|error| not_proven(format!("cannot create a scratch directory: {error}")))
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    pub(crate) fn write(&self, name: &str, bytes: &[u8]) -> Result<PathBuf, Refusal> {
        let path = self.path(name);
        fs::write(&path, bytes)
            .map_err(|error| not_proven(format!("cannot stage {name}: {error}")))?;
        Ok(path)
    }
}
