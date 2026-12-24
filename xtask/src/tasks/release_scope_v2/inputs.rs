//! Explicit immutable inputs for `release-scope-v2 emit|verify`.
//!
//! Every document here is supplied by the caller. Nothing in this module (or its
//! consumers) queries GitHub, selects the blocker denominator, or fetches.
//! `path` fields transport bytes relative to the inputs file; the durable
//! identity of evidence is its `kind`, `ref` and `digest`.

use super::refusal::{Refusal, RefusalCode, ensure};
use super::{
    ClaimStrength, EvidenceKind, EvidenceRef, PullRequestState, ReleaseDisposition, is_sha,
    required_nullable, validate_evidence,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

pub(crate) const INPUTS_SCHEMA: &str = "perl_lsp.release_scope_inputs.v1";
pub(crate) const OBSERVATION_SCHEMA: &str = "perl_lsp.release_pull_request_observation.v1";
pub(crate) const DENOMINATOR_SCHEMA: &str = "perl_lsp.release_blocker_denominator.v1";
pub(crate) const SWARM_REPOSITORY: &str = "EffortlessMetrics/perl-lsp-swarm";
pub(crate) const PUBLICATION_REPOSITORY: &str = "EffortlessMetrics/perl-lsp";

/// One digest-bound evidence document and where its bytes were delivered.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EvidenceInput {
    pub(crate) evidence: EvidenceRef,
    pub(crate) path: PathBuf,
}

/// Declared local object store and pinned anchors for the development repository.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SwarmContext {
    pub(crate) repository: String,
    pub(crate) path: PathBuf,
    /// Pinned main commit from which observation and frozen subjects are reachable.
    pub(crate) main_anchor_sha: String,
    /// Pinned commit from which the prepared subject is reachable.
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) preparation_anchor_sha: Option<String>,
}

/// Declared local object store and pinned anchors for the publication repository.
///
/// The store must also hold the lineage source commit, because reconciliation
/// compares both histories.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PublicationContext {
    pub(crate) repository: String,
    pub(crate) path: PathBuf,
    pub(crate) boundary_sha: String,
    pub(crate) target_sha: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BlockerInput {
    pub(crate) blocker_id: String,
    pub(crate) closeout: EvidenceInput,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClaimInput {
    pub(crate) id: String,
    pub(crate) strength: ClaimStrength,
    pub(crate) statement: String,
    pub(crate) proof: EvidenceInput,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LimitationInput {
    pub(crate) id: String,
    pub(crate) statement: String,
    pub(crate) proof: EvidenceInput,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InstalledInput {
    pub(crate) packet: EvidenceInput,
    /// Topology-derived row and preparation targets for the installed validator.
    pub(crate) requirements: EvidenceInput,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreparationInput {
    /// Prepared topology manifest, checked against the frozen one.
    pub(crate) topology: EvidenceInput,
    /// Explicit RC mapping, required only by a mapped (v4) prepared topology.
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) vsix_mapping: Option<EvidenceInput>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleaseScopeInputs {
    pub(crate) schema_version: String,
    pub(crate) swarm: SwarmContext,
    pub(crate) publication: PublicationContext,
    pub(crate) observation_sha: String,
    pub(crate) frozen_product_sha: String,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) prepared_swarm_sha: Option<String>,
    pub(crate) pull_request_observation: EvidenceInput,
    pub(crate) blocker_denominator: EvidenceInput,
    pub(crate) blockers: Vec<BlockerInput>,
    pub(crate) product_claims: Vec<ClaimInput>,
    pub(crate) known_limitations: Vec<LimitationInput>,
    pub(crate) topology: EvidenceInput,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) preparation: Option<PreparationInput>,
    pub(crate) installed_acceptance: InstalledInput,
    pub(crate) release_integrity: EvidenceInput,
    /// `sync-divergence` v2 ledger whose source is the current phase's subject.
    pub(crate) lineage: EvidenceInput,
}

/// The complete immutable pull-request observation, one row per observed PR.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PullRequestObservation {
    pub(crate) schema_version: String,
    pub(crate) repository: String,
    pub(crate) observation_sha: String,
    /// Count reported by the observer, so a truncated listing cannot look complete.
    pub(crate) observed_count: u64,
    pub(crate) pull_requests: Vec<ObservedRow>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ObservedRow {
    pub(crate) number: u64,
    pub(crate) head_sha: String,
    pub(crate) state: PullRequestState,
    pub(crate) is_draft: bool,
    pub(crate) disposition: ReleaseDisposition,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) controlling_issue: Option<u64>,
    /// Commit that landed a merged PR on main; null for every other state.
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) landed_sha: Option<String>,
}

/// The controller's declaration of the current mandatory blocker set.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BlockerDenominator {
    pub(crate) schema_version: String,
    pub(crate) release: String,
    pub(crate) frozen_product_sha: String,
    pub(crate) feature_intake_closed: bool,
    pub(crate) blockers: Vec<DenominatorRow>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DenominatorRow {
    pub(crate) blocker_id: String,
    pub(crate) controller_issue: u64,
}

impl ReleaseScopeInputs {
    pub(crate) fn load(path: &Path) -> Result<Self, Refusal> {
        let bytes = fs::read(path).map_err(|error| {
            Refusal::new(RefusalCode::EvidenceMissing, format!("cannot read inputs file: {error}"))
        })?;
        let inputs: Self = parse_json(&bytes, "inputs")?;
        ensure(inputs.schema_version == INPUTS_SCHEMA, RefusalCode::MalformedInput, || {
            format!("inputs.schema_version must be {INPUTS_SCHEMA}")
        })?;
        for (actual, expected, name) in [
            (&inputs.swarm.repository, SWARM_REPOSITORY, "swarm"),
            (&inputs.publication.repository, PUBLICATION_REPOSITORY, "publication"),
        ] {
            ensure(actual == expected, RefusalCode::MalformedInput, || {
                format!("inputs.{name}.repository must be {expected}")
            })?;
        }
        for (value, name) in [
            (Some(&inputs.observation_sha), "observation_sha"),
            (Some(&inputs.frozen_product_sha), "frozen_product_sha"),
            (inputs.prepared_swarm_sha.as_ref(), "prepared_swarm_sha"),
            (Some(&inputs.swarm.main_anchor_sha), "swarm.main_anchor_sha"),
            (inputs.swarm.preparation_anchor_sha.as_ref(), "swarm.preparation_anchor_sha"),
            (Some(&inputs.publication.boundary_sha), "publication.boundary_sha"),
            (Some(&inputs.publication.target_sha), "publication.target_sha"),
        ] {
            ensure(value.is_none_or(|sha| is_sha(sha)), RefusalCode::MalformedInput, || {
                format!("inputs.{name} must be a lowercase 40-character SHA")
            })?;
        }
        let prepared = inputs.prepared_swarm_sha.is_some();
        ensure(
            prepared == inputs.preparation.is_some()
                && prepared == inputs.swarm.preparation_anchor_sha.is_some(),
            RefusalCode::MalformedInput,
            || {
                "prepared_swarm_sha, preparation and swarm.preparation_anchor_sha must be \
                 supplied together or all be null"
                    .to_string()
            },
        )?;
        Ok(inputs)
    }
}

pub(crate) fn parse_json<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
    name: &str,
) -> Result<T, Refusal> {
    serde_json::from_slice(bytes).map_err(|error| {
        Refusal::new(RefusalCode::MalformedInput, format!("{name} is malformed: {error}"))
    })
}

pub(crate) fn sha256_digest(bytes: &[u8]) -> String {
    let hex: String = Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect();
    format!("sha256:{hex}")
}

/// Reads each evidence document once and holds it to its declared identity.
pub(crate) struct EvidenceStore<'a> {
    base: &'a Path,
    swarm: &'a Path,
    publication: &'a Path,
    digests: BTreeMap<String, String>,
}

impl<'a> EvidenceStore<'a> {
    pub(crate) fn new(base: &'a Path, swarm: &'a Path, publication: &'a Path) -> Self {
        Self { base, swarm, publication, digests: BTreeMap::new() }
    }

    /// Capture evidence that a validator will read, bound to one exact subject.
    pub(crate) fn document(
        &mut self,
        input: &EvidenceInput,
        name: &str,
        repository: &str,
        subject: &str,
    ) -> Result<Vec<u8>, Refusal> {
        let bytes = self.capture(input, name)?;
        ensure(
            matches!(
                input.evidence.kind,
                EvidenceKind::RepositoryBlob | EvidenceKind::RepositoryReceipt
            ),
            RefusalCode::EvidenceSubjectMismatch,
            || format!("{name} must be repository evidence bound to an exact commit"),
        )?;
        self.require_subject(&input.evidence, name, Some(repository), subject)?;
        Ok(bytes)
    }

    /// Capture citation evidence. A repository citation must still name the
    /// subject; a GitHub citation carries no commit and is bound by digest only.
    pub(crate) fn citation(
        &mut self,
        input: &EvidenceInput,
        name: &str,
        subject: &str,
    ) -> Result<(), Refusal> {
        self.capture(input, name)?;
        if repository_reference(&input.evidence).is_some() {
            self.require_subject(&input.evidence, name, None, subject)?;
        }
        Ok(())
    }

    fn require_subject(
        &self,
        evidence: &EvidenceRef,
        name: &str,
        repository: Option<&str>,
        subject: &str,
    ) -> Result<(), Refusal> {
        let matches = repository_reference(evidence).is_some_and(|reference| {
            reference.sha == subject
                && repository.is_none_or(|expected| reference.repository == expected)
        });
        ensure(matches, RefusalCode::EvidenceSubjectMismatch, || {
            format!("{name} evidence {} does not bind subject {subject}", evidence.reference)
        })
    }

    fn capture(&mut self, input: &EvidenceInput, name: &str) -> Result<Vec<u8>, Refusal> {
        validate_evidence(&input.evidence, name)
            .map_err(|error| Refusal::new(RefusalCode::MalformedInput, error))?;
        ensure(
            input.path.components().all(|part| matches!(part, Component::Normal(_)))
                && input.path.components().next().is_some(),
            RefusalCode::MalformedInput,
            || format!("{name} path must stay below the inputs file"),
        )?;
        let bytes = fs::read(self.base.join(&input.path)).map_err(|error| {
            Refusal::new(
                RefusalCode::EvidenceMissing,
                format!("{name} bytes are unavailable at {}: {error}", input.path.display()),
            )
        })?;
        ensure(
            sha256_digest(&bytes) == input.evidence.digest,
            RefusalCode::EvidenceBytesMismatch,
            || format!("{name} bytes do not match {}", input.evidence.digest),
        )?;
        let reference = &input.evidence.reference;
        let previous =
            self.digests.entry(reference.clone()).or_insert_with(|| input.evidence.digest.clone());
        ensure(*previous == input.evidence.digest, RefusalCode::EvidenceContradiction, || {
            format!("{reference} is bound to two different digests")
        })?;
        if input.evidence.kind == EvidenceKind::RepositoryBlob {
            self.require_committed_blob(&input.evidence, name, &bytes)?;
        }
        Ok(bytes)
    }

    fn require_committed_blob(
        &self,
        evidence: &EvidenceRef,
        name: &str,
        bytes: &[u8],
    ) -> Result<(), Refusal> {
        let Some(reference) = repository_reference(evidence) else {
            return Err(Refusal::new(
                RefusalCode::MalformedInput,
                format!("{name} is not a repository reference"),
            ));
        };
        let repository = if reference.repository == PUBLICATION_REPOSITORY {
            self.publication
        } else {
            self.swarm
        };
        let committed = super::subjects::committed_blob(repository, reference.sha, reference.path)?;
        ensure(committed == bytes, RefusalCode::EvidenceBytesMismatch, || {
            format!("{name} bytes differ from the committed {}", evidence.reference)
        })
    }
}

struct RepositoryReference<'a> {
    repository: &'a str,
    path: &'a str,
    sha: &'a str,
}

fn repository_reference(evidence: &EvidenceRef) -> Option<RepositoryReference<'_>> {
    let remainder = evidence.reference.strip_prefix("repo:")?;
    let (repository, located) = remainder.split_once(':')?;
    let (path, sha) = located.rsplit_once('@')?;
    Some(RepositoryReference { repository, path, sha })
}
