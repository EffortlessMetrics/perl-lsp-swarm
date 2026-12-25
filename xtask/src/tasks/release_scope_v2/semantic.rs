//! The one semantic path behind `release-scope-v2 emit` and `verify`.
//!
//! [`assemble`] derives the only packet that a set of immutable inputs supports.
//! `emit` serializes that packet and `verify` compares a supplied packet with it,
//! so neither command owns a second interpretation. Both then require
//! [`admit_leaves`] before a frozen receipt can be authorized.
//!
//! The inputs decide *what* is mandatory. This module decides only whether the
//! supplied packet satisfies the identity and reconciliation laws; whether an
//! open pull request should delay a freeze belongs to the fan-in evaluator.

use super::authorities::{
    Authorities, LeafFacts, TopologyManifest, TopologySubject, reconcile_lineage,
    validate_blocker_closeout,
};
use super::inputs::{
    BlockerDenominator, DENOMINATOR_SCHEMA, EvidenceStore, OBSERVATION_SCHEMA,
    PUBLICATION_REPOSITORY, PullRequestObservation, ReleaseScopeInputs, SWARM_REPOSITORY,
    parse_json, sha256_digest,
};
use super::refusal::{Refusal, RefusalCode, ensure};
use super::subjects::{
    Checkout, is_reachable, require_reachable, require_unrewritten_history,
    require_version_only_paths,
};
use super::{
    BlockerBinding, BlockerStatus, ClaimStrength, EXPECTED_ALLOWED_CHANGES, FreezeRules,
    InvalidationClass, InvalidationKind, InvalidationPolicy, KnownLimitation, ObservedPullRequest,
    PRODUCT_INVALIDATIONS, ProductClaim, PullRequestState, RELEASE, RELEASE_METADATA_INVALIDATIONS,
    RELEASE_SCOPE_V2_CHECK, RELEASE_SCOPE_V2_SCHEMA_VERSION, ReceiptEvent, ReceiptVerdict,
    ReleaseDisposition, ReleasePhase, ReleaseScopeV2, ReleaseTrack, SubjectEvidence,
    TopologyBinding, canonical_release_scope_v2, is_sha,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Everything one evaluation needs besides the packet itself.
pub(crate) struct Evaluation<'a, A> {
    pub(crate) inputs: &'a ReleaseScopeInputs,
    /// Directory that relative `path` fields are resolved against.
    pub(crate) base: &'a Path,
    /// Checkout whose landed validators judge the evidence.
    pub(crate) verifier_root: &'a Path,
    pub(crate) authorities: &'a A,
}

/// A derived packet plus the leaves whose authority is still to be admitted.
struct Assembled {
    packet: ReleaseScopeV2,
    leaves: [(&'static str, LeafFacts); 2],
}

/// Derive, admit and canonically serialize the packet the inputs support.
pub(crate) fn emit<A: Authorities>(evaluation: &Evaluation<'_, A>) -> Result<String, Refusal> {
    let assembled = assemble(evaluation)?;
    admit_leaves(&assembled)?;
    canonical(&assembled.packet)
}

/// Hold a supplied packet to the packet the same inputs support.
pub(crate) fn verify<A: Authorities>(
    evaluation: &Evaluation<'_, A>,
    packet: &[u8],
) -> Result<ReleaseScopeV2, Refusal> {
    let supplied = decode_packet(packet)?;
    let mut assembled = assemble(evaluation)?;
    // Where the receipt was produced is provenance, not a freeze proposition.
    assembled.packet.event = supplied.event;
    compare(
        &supplied,
        &assembled.packet,
        &located(evaluation.base, &evaluation.inputs.swarm.path),
    )?;
    ensure(canonical(&supplied)?.as_bytes() == packet, RefusalCode::NonCanonicalBytes, || {
        "packet bytes are not the canonical serialization of their content".to_string()
    })?;
    admit_leaves(&assembled)?;
    Ok(supplied)
}

fn canonical(packet: &ReleaseScopeV2) -> Result<String, Refusal> {
    canonical_release_scope_v2(packet)
        .map_err(|error| Refusal::new(RefusalCode::MalformedPacket, error))
}

fn decode_packet(bytes: &[u8]) -> Result<ReleaseScopeV2, Refusal> {
    let malformed =
        |error: String| Refusal::new(RefusalCode::MalformedPacket, format!("packet: {error}"));
    let value: Value =
        serde_json::from_slice(bytes).map_err(|error| malformed(error.to_string()))?;
    ensure(
        value.get("schema").and_then(Value::as_u64) != Some(1)
            && value.get("phase").and_then(Value::as_str) != Some("admission-frozen"),
        RefusalCode::AuthorityV1,
        || "an admission-only v1 receipt cannot authorize a final freeze".to_string(),
    )?;
    let packet: ReleaseScopeV2 =
        serde_json::from_slice(bytes).map_err(|error| malformed(error.to_string()))?;
    // Name duplicates before the structural ordering check reports them generically.
    if let Some(number) = duplicate(packet.observed_pull_requests.iter().map(|row| row.number)) {
        return Err(Refusal::new(
            RefusalCode::PullRequestDuplicate,
            format!("packet gives PR #{number} more than one disposition"),
        ));
    }
    if let Some(id) = duplicate(packet.blockers.iter().map(|row| row.blocker_id.as_str())) {
        return Err(Refusal::new(
            RefusalCode::BlockerDuplicate,
            format!("packet binds blocker {id} more than once"),
        ));
    }
    packet.validate().map_err(malformed)?;
    Ok(packet)
}

fn assemble<A: Authorities>(evaluation: &Evaluation<'_, A>) -> Result<Assembled, Refusal> {
    let inputs = evaluation.inputs;
    let swarm = located(evaluation.base, &inputs.swarm.path);
    let publication = located(evaluation.base, &inputs.publication.path);
    let mut evidence = EvidenceStore::new(evaluation.base, &swarm, &publication);
    let frozen = inputs.frozen_product_sha.as_str();

    require_unrewritten_history(&swarm)?;
    require_unrewritten_history(&publication)?;
    require_subjects(inputs, &swarm)?;
    let observed_pull_requests = pull_requests(inputs, &swarm, &mut evidence)?;
    let closeouts = blocker_closeouts(evaluation, &swarm, &mut evidence)?;
    let (product_claims, known_limitations) = claims(inputs, &closeouts, &mut evidence)?;
    let (manifest, topology) = topology(evaluation, &swarm, &mut evidence)?;
    let lineage = lineage(inputs, &publication, &mut evidence)?;

    let integrity = &inputs.release_integrity;
    let bytes = evidence.document(integrity, "release_integrity", SWARM_REPOSITORY, frozen)?;
    let integrity_facts =
        evaluation.authorities.release_integrity(&bytes, frozen, &topology.digest)?;

    let installed = &inputs.installed_acceptance;
    let packet =
        evidence.document(&installed.packet, "installed_acceptance", SWARM_REPOSITORY, frozen)?;
    let requirements = evidence.document(
        &installed.requirements,
        "installed_acceptance.requirements",
        SWARM_REPOSITORY,
        frozen,
    )?;
    let installed_facts =
        evaluation.authorities.installed_acceptance(&packet, &requirements, &manifest)?;

    let leaves =
        [("release_integrity", integrity_facts), ("installed_acceptance", installed_facts)];
    for (name, facts) in &leaves {
        ensure(facts.subject_sha == frozen, RefusalCode::EvidenceSubjectMismatch, || {
            format!("{name} was evaluated on {}, not frozen product {frozen}", facts.subject_sha)
        })?;
        ensure(facts.topology_digest == topology.digest, RefusalCode::TopologyMismatch, || {
            format!("{name} is bound to topology {}", facts.topology_digest)
        })?;
        if let Some(reason) = &facts.failure {
            return Err(Refusal::new(RefusalCode::EvidenceFailed, format!("{name}: {reason}")));
        }
    }

    let packet = ReleaseScopeV2 {
        check: RELEASE_SCOPE_V2_CHECK.to_string(),
        schema_version: RELEASE_SCOPE_V2_SCHEMA_VERSION.to_string(),
        event: ReceiptEvent::Local,
        verdict: ReceiptVerdict::Pass,
        release: RELEASE.to_string(),
        track: ReleaseTrack::PublicBeta,
        phase: ReleasePhase::FinalFrozen,
        observation_sha: inputs.observation_sha.clone(),
        frozen_product_sha: frozen.to_string(),
        prepared_swarm_sha: inputs.prepared_swarm_sha.clone(),
        observed_pull_requests,
        blockers: closeouts.into_iter().map(|closeout| closeout.binding).collect(),
        known_limitations,
        product_claims,
        topology,
        installed_acceptance: SubjectEvidence {
            subject_sha: frozen.to_string(),
            evidence: installed.packet.evidence.clone(),
        },
        release_integrity: SubjectEvidence {
            subject_sha: frozen.to_string(),
            evidence: integrity.evidence.clone(),
        },
        lineage,
        freeze_rules: FreezeRules {
            feature_intake_closed: true,
            allowed_changes: EXPECTED_ALLOWED_CHANGES.to_vec(),
        },
        invalidation: InvalidationPolicy {
            product_change: InvalidationClass {
                class: InvalidationKind::ProductChange,
                invalidates: PRODUCT_INVALIDATIONS.to_vec(),
            },
            release_metadata_change: InvalidationClass {
                class: InvalidationKind::ReleaseMetadataChange,
                invalidates: RELEASE_METADATA_INVALIDATIONS.to_vec(),
            },
        },
    };
    packet.validate().map_err(|error| Refusal::new(RefusalCode::MalformedInput, error))?;
    Ok(Assembled { packet, leaves })
}

/// Refuse a frozen receipt while any mandatory leaf lacks proof, naming every gap.
fn admit_leaves(assembled: &Assembled) -> Result<(), Refusal> {
    let gaps: Vec<String> = assembled
        .leaves
        .iter()
        .filter_map(|(name, facts)| facts.gap.as_ref().map(|gap| format!("{name}: {gap}")))
        .collect();
    ensure(gaps.is_empty(), RefusalCode::NotProven, || gaps.join("; "))
}

fn require_subjects(inputs: &ReleaseScopeInputs, swarm: &Path) -> Result<(), Refusal> {
    let frozen = inputs.frozen_product_sha.as_str();
    require_reachable(
        swarm,
        &inputs.observation_sha,
        &inputs.swarm.main_anchor_sha,
        "observation_sha",
    )?;
    // An observation taken before the freeze commit could miss work inside it.
    require_reachable(
        swarm,
        frozen,
        &inputs.observation_sha,
        "frozen_product_sha must be contained in the observed main",
    )?;
    if let (Some(prepared), Some(anchor)) =
        (&inputs.prepared_swarm_sha, &inputs.swarm.preparation_anchor_sha)
    {
        ensure(prepared != frozen, RefusalCode::PreparedEqualsFrozen, || {
            "prepared_swarm_sha must be a distinct commit; use null before preparation".to_string()
        })?;
        require_reachable(swarm, prepared, anchor, "prepared_swarm_sha")?;
        require_reachable(
            swarm,
            frozen,
            prepared,
            "prepared_swarm_sha must descend from the frozen product",
        )?;
    }
    Ok(())
}

fn pull_requests(
    inputs: &ReleaseScopeInputs,
    swarm: &Path,
    evidence: &mut EvidenceStore<'_>,
) -> Result<Vec<ObservedPullRequest>, Refusal> {
    let source = &inputs.pull_request_observation;
    let bytes = evidence.document(
        source,
        "pull_request_observation",
        SWARM_REPOSITORY,
        &inputs.observation_sha,
    )?;
    let observation: PullRequestObservation = parse_json(&bytes, "pull_request_observation")?;
    ensure(
        observation.schema_version == OBSERVATION_SCHEMA
            && observation.repository == SWARM_REPOSITORY,
        RefusalCode::MalformedInput,
        || format!("pull_request_observation must be {OBSERVATION_SCHEMA} for {SWARM_REPOSITORY}"),
    )?;
    ensure(
        observation.observation_sha == inputs.observation_sha,
        RefusalCode::EvidenceSubjectMismatch,
        || format!("pull_request_observation was taken at {}", observation.observation_sha),
    )?;
    if let Some(number) = duplicate(observation.pull_requests.iter().map(|row| row.number)) {
        return Err(Refusal::new(
            RefusalCode::PullRequestDuplicate,
            format!("PR #{number} was observed more than once"),
        ));
    }
    ensure(
        observation.observed_count == observation.pull_requests.len() as u64,
        RefusalCode::PullRequestOmitted,
        || {
            format!(
                "the observer counted {} PRs but recorded {}",
                observation.observed_count,
                observation.pull_requests.len()
            )
        },
    )?;

    let mut rows = Vec::with_capacity(observation.pull_requests.len());
    for row in observation.pull_requests {
        let number = row.number;
        let included = row.disposition == ReleaseDisposition::AlreadyIncluded;
        ensure(
            (row.state == PullRequestState::Merged) == row.landed_sha.is_some(),
            RefusalCode::PullRequestIdentity,
            || format!("PR #{number} must carry landed_sha exactly when it is merged"),
        )?;
        match (&row.state, &row.landed_sha) {
            (PullRequestState::Merged, Some(landed)) => {
                ensure(is_sha(landed), RefusalCode::MalformedInput, || {
                    format!("PR #{number} landed_sha must be a lowercase 40-character SHA")
                })?;
                let claim = format!("merged PR #{number}");
                require_reachable(swarm, landed, &inputs.observation_sha, &claim)?;
                // Main may move between the freeze and the observation. Work that
                // landed in between is merged, but it is not in this release.
                let in_product = is_reachable(swarm, landed, &inputs.frozen_product_sha, &claim)?;
                ensure(included == in_product, RefusalCode::MergedNotIncluded, || {
                    let place = if in_product { "inside" } else { "outside" };
                    format!("merged PR #{number} landed {place} the frozen product")
                })?;
            }
            _ => ensure(!included, RefusalCode::PullRequestDisposition, || {
                format!("PR #{number} is not merged, so it cannot be already-included")
            })?,
        }
        ensure(
            row.state == PullRequestState::Open
                || included
                || matches!(
                    row.disposition,
                    ReleaseDisposition::Superseded | ReleaseDisposition::Post018
                ),
            RefusalCode::PullRequestDisposition,
            || format!("finished PR #{number} cannot remain a 0.18 blocker or candidate"),
        )?;
        rows.push(ObservedPullRequest {
            number,
            head_sha: row.head_sha,
            state: row.state,
            is_draft: row.is_draft,
            disposition: row.disposition,
            controlling_issue: row.controlling_issue,
            evidence: source.evidence.clone(),
        });
    }
    rows.sort_by_key(|row| row.number);
    Ok(rows)
}

/// One terminal packet reduced to the facts a freeze consumes.
struct Closeout {
    binding: BlockerBinding,
    preserves: BTreeSet<String>,
    narrows: BTreeSet<String>,
    limitations: BTreeSet<String>,
}

/// Fields read only after the landed validator has accepted the whole packet.
#[derive(serde::Deserialize)]
struct CloseoutPacket {
    release: String,
    blocker_id: String,
    controller_issue: u64,
    status: String,
    observed_main_sha: String,
    claim_effect: ClaimEffect,
}

#[derive(serde::Deserialize)]
struct ClaimEffect {
    preserves: BTreeSet<String>,
    narrows: BTreeSet<String>,
    limitations: BTreeSet<String>,
}

fn blocker_closeouts<A>(
    evaluation: &Evaluation<'_, A>,
    swarm: &Path,
    evidence: &mut EvidenceStore<'_>,
) -> Result<Vec<Closeout>, Refusal> {
    let inputs = evaluation.inputs;
    let frozen = inputs.frozen_product_sha.as_str();
    let bytes = evidence.document(
        &inputs.blocker_denominator,
        "blocker_denominator",
        SWARM_REPOSITORY,
        frozen,
    )?;
    let denominator: BlockerDenominator = parse_json(&bytes, "blocker_denominator")?;
    ensure(
        denominator.schema_version == DENOMINATOR_SCHEMA && denominator.release == RELEASE,
        RefusalCode::MalformedInput,
        || format!("blocker_denominator must be {DENOMINATOR_SCHEMA} for {RELEASE}"),
    )?;
    ensure(denominator.frozen_product_sha == frozen, RefusalCode::EvidenceSubjectMismatch, || {
        format!("blocker_denominator was declared for {}", denominator.frozen_product_sha)
    })?;
    ensure(denominator.feature_intake_closed, RefusalCode::IntakeOpen, || {
        "the controller has not closed feature intake".to_string()
    })?;
    if let Some(id) = duplicate(denominator.blockers.iter().map(|row| row.blocker_id.as_str()))
        .or_else(|| duplicate(inputs.blockers.iter().map(|row| row.blocker_id.as_str())))
    {
        return Err(Refusal::new(
            RefusalCode::BlockerDuplicate,
            format!("blocker {id} appears more than once"),
        ));
    }

    let mut supplied: BTreeMap<&str, _> =
        inputs.blockers.iter().map(|row| (row.blocker_id.as_str(), &row.closeout)).collect();
    let required: BTreeMap<&str, u64> = denominator
        .blockers
        .iter()
        .map(|row| (row.blocker_id.as_str(), row.controller_issue))
        .collect();
    let mut closeouts = Vec::with_capacity(required.len());
    for (id, controller_issue) in required {
        let Some(source) = supplied.remove(id) else {
            return Err(Refusal::new(
                RefusalCode::BlockerMissing,
                format!("mandatory blocker {id} has no closeout packet"),
            ));
        };
        let name = format!("blockers.{id}");
        let bytes = evidence.document(source, &name, SWARM_REPOSITORY, frozen)?;
        validate_blocker_closeout(evaluation.verifier_root, swarm, id, &bytes)?;
        let packet: CloseoutPacket = parse_json(&bytes, &name)?;
        ensure(
            packet.release == RELEASE
                && packet.blocker_id == id
                && packet.controller_issue == controller_issue,
            RefusalCode::EvidenceSubjectMismatch,
            || format!("{name} closes a different release, blocker or controller issue"),
        )?;
        ensure(packet.observed_main_sha == frozen, RefusalCode::EvidenceSubjectMismatch, || {
            format!("{name} was closed on {}", packet.observed_main_sha)
        })?;
        let status = match packet.status.as_str() {
            "resolved" => BlockerStatus::Resolved,
            "bounded_limitation" => BlockerStatus::BoundedLimitation,
            other => {
                return Err(Refusal::new(
                    RefusalCode::BlockerNotTerminal,
                    format!("mandatory blocker {id} is {other}"),
                ));
            }
        };
        closeouts.push(Closeout {
            binding: BlockerBinding {
                blocker_id: id.to_string(),
                status,
                proof: source.evidence.clone(),
            },
            preserves: packet.claim_effect.preserves,
            narrows: packet.claim_effect.narrows,
            limitations: packet.claim_effect.limitations,
        });
    }
    if let Some(id) = supplied.keys().next() {
        return Err(Refusal::new(
            RefusalCode::BlockerExtra,
            format!("closeout packet {id} is outside the declared blocker set"),
        ));
    }
    Ok(closeouts)
}

/// Bind release claims to the claim effects the terminal closeouts allow.
///
/// Full strength needs a closeout that preserves the claim and none that narrows
/// it. Every narrowed claim and limitation must stay visible in the receipt.
fn claims(
    inputs: &ReleaseScopeInputs,
    closeouts: &[Closeout],
    evidence: &mut EvidenceStore<'_>,
) -> Result<(Vec<ProductClaim>, Vec<KnownLimitation>), Refusal> {
    let frozen = inputs.frozen_product_sha.as_str();
    let mut product_claims = Vec::with_capacity(inputs.product_claims.len());
    for claim in &inputs.product_claims {
        let id = claim.id.as_str();
        evidence.citation(&claim.proof, &format!("product_claims.{id}"), frozen)?;
        ensure(
            claim.strength == ClaimStrength::Bounded
                || !closeouts.iter().any(|closeout| closeout.narrows.contains(id)),
            RefusalCode::LimitationWithoutNarrowing,
            || format!("claim {id} is full strength although a closeout narrows it"),
        )?;
        ensure(
            claim.strength == ClaimStrength::Bounded
                || closeouts.iter().any(|closeout| closeout.preserves.contains(id)),
            RefusalCode::ClaimUnsupported,
            || format!("no terminal closeout preserves full-strength claim {id}"),
        )?;
        product_claims.push(ProductClaim {
            id: claim.id.clone(),
            strength: claim.strength,
            statement: claim.statement.clone(),
            evidence: claim.proof.evidence.clone(),
        });
    }
    let mut known_limitations = Vec::with_capacity(inputs.known_limitations.len());
    for limitation in &inputs.known_limitations {
        evidence.citation(
            &limitation.proof,
            &format!("known_limitations.{}", limitation.id),
            frozen,
        )?;
        known_limitations.push(KnownLimitation {
            id: limitation.id.clone(),
            statement: limitation.statement.clone(),
            evidence: limitation.proof.evidence.clone(),
        });
    }
    for closeout in closeouts {
        let blocker = &closeout.binding.blocker_id;
        for id in &closeout.narrows {
            ensure(
                product_claims.iter().any(|claim| claim.id == *id),
                RefusalCode::LimitationWithoutNarrowing,
                || format!("blocker {blocker} narrows claim {id}, which the receipt omits"),
            )?;
        }
        for statement in &closeout.limitations {
            ensure(
                known_limitations.iter().any(|limitation| limitation.statement == *statement),
                RefusalCode::LimitationWithoutNarrowing,
                || format!("blocker {blocker} limitation is missing: {statement}"),
            )?;
        }
    }
    product_claims.sort_by(|left, right| left.id.cmp(&right.id));
    known_limitations.sort_by(|left, right| left.id.cmp(&right.id));
    Ok((product_claims, known_limitations))
}

fn topology<A: Authorities>(
    evaluation: &Evaluation<'_, A>,
    swarm: &Path,
    evidence: &mut EvidenceStore<'_>,
) -> Result<(TopologyManifest, TopologyBinding), Refusal> {
    let inputs = evaluation.inputs;
    let frozen_sha = inputs.frozen_product_sha.as_str();
    let bytes = evidence.document(&inputs.topology, "topology", SWARM_REPOSITORY, frozen_sha)?;
    let manifest: TopologyManifest = parse_json(&bytes, "topology")?;
    ensure(
        manifest.frozen_product_sha == frozen_sha && manifest.prepared_swarm_sha.is_none(),
        RefusalCode::TopologyMismatch,
        || format!("topology does not describe unprepared frozen product {frozen_sha}"),
    )?;
    let checkout = Checkout::materialize(swarm, frozen_sha)?;
    let frozen = TopologySubject {
        checkout: &checkout,
        sha: frozen_sha,
        bytes: &bytes,
        manifest: &manifest,
    };
    evaluation.authorities.frozen_topology(&frozen)?;

    if let (Some(prepared_sha), Some(preparation)) =
        (&inputs.prepared_swarm_sha, &inputs.preparation)
    {
        let manifests: BTreeSet<String> = manifest
            .sources
            .keys()
            .filter(|path| Path::new(path).file_name().is_some_and(|name| name == "Cargo.toml"))
            .cloned()
            .collect();
        require_version_only_paths(swarm, frozen_sha, prepared_sha, &manifests)?;
        let bytes = evidence.document(
            &preparation.topology,
            "preparation.topology",
            SWARM_REPOSITORY,
            prepared_sha,
        )?;
        let mapping = preparation
            .vsix_mapping
            .as_ref()
            .map(|mapping| {
                evidence.document(
                    mapping,
                    "preparation.vsix_mapping",
                    SWARM_REPOSITORY,
                    prepared_sha,
                )
            })
            .transpose()?;
        let prepared_manifest: TopologyManifest = parse_json(&bytes, "preparation.topology")?;
        ensure(
            prepared_manifest.frozen_product_sha == frozen_sha
                && prepared_manifest.prepared_swarm_sha.as_ref() == Some(prepared_sha),
            RefusalCode::TopologyMismatch,
            || format!("prepared topology does not describe {frozen_sha} → {prepared_sha}"),
        )?;
        let version = prepared_manifest.release.as_str();
        ensure(
            version == RELEASE
                || version.strip_prefix(RELEASE).is_some_and(|suffix| suffix.starts_with('-')),
            RefusalCode::TopologyMismatch,
            || format!("preparation targets version {version}, not {RELEASE}"),
        )?;
        let checkout = Checkout::materialize(swarm, prepared_sha)?;
        // The checker normalizes the prepared source to the manifest's release, so a
        // manifest naming another version would read as a changed product.
        let source_version = checkout.workspace_version()?;
        ensure(version == source_version, RefusalCode::TopologyMismatch, || {
            format!("prepared topology names {version}, but its source is {source_version}")
        })?;
        let prepared = TopologySubject {
            checkout: &checkout,
            sha: prepared_sha,
            bytes: &bytes,
            manifest: &prepared_manifest,
        };
        evaluation.authorities.prepared_topology(&frozen, &prepared, mapping.as_deref())?;
    }

    let binding = TopologyBinding {
        subject_sha: frozen_sha.to_string(),
        digest: sha256_digest(&bytes),
        evidence: inputs.topology.evidence.clone(),
    };
    Ok((manifest, binding))
}

/// Lineage follows the phase: preliminary reconciliation starts at the frozen
/// product, final reconciliation at the prepared commit. Neither inherits the other.
fn lineage(
    inputs: &ReleaseScopeInputs,
    publication: &Path,
    evidence: &mut EvidenceStore<'_>,
) -> Result<SubjectEvidence, Refusal> {
    let source = inputs.prepared_swarm_sha.as_ref().unwrap_or(&inputs.frozen_product_sha);
    let ledger = evidence.document(&inputs.lineage, "lineage", PUBLICATION_REPOSITORY, source)?;
    // The boundary hides everything behind it from reconciliation, so it may only
    // hide commits the source already contains. A public-only boundary would let an
    // empty ledger pass over unreconciled public changes.
    require_reachable(
        publication,
        &inputs.publication.boundary_sha,
        source,
        "publication.boundary_sha must already be contained in the release source",
    )?;
    reconcile_lineage(
        publication,
        source,
        &inputs.publication.boundary_sha,
        &inputs.publication.target_sha,
        &ledger,
    )?;
    Ok(SubjectEvidence { subject_sha: source.clone(), evidence: inputs.lineage.evidence.clone() })
}

/// Name how a supplied packet differs from the packet its inputs support.
fn compare(
    supplied: &ReleaseScopeV2,
    expected: &ReleaseScopeV2,
    swarm: &Path,
) -> Result<(), Refusal> {
    // Inputs older than the packet cannot show that the packet is stale.
    let staleness = |packet: &str, inputs: &str, stale: RefusalCode| match is_reachable(
        swarm,
        inputs,
        packet,
        "packet subject",
    ) {
        Ok(false) => stale,
        Ok(true) | Err(_) => RefusalCode::PacketMismatch,
    };
    let (packet, inputs) = (&supplied.frozen_product_sha, &expected.frozen_product_sha);
    if packet != inputs {
        return Err(Refusal::new(
            staleness(packet, inputs, RefusalCode::StaleFrozenSubject),
            format!("packet froze {packet}, the inputs declare {inputs}"),
        ));
    }
    if supplied.prepared_swarm_sha != expected.prepared_swarm_sha {
        let name = |sha: &Option<String>| sha.clone().unwrap_or_else(|| "none".to_string());
        return Err(Refusal::new(
            match (&supplied.prepared_swarm_sha, &expected.prepared_swarm_sha) {
                (Some(packet), Some(inputs)) => {
                    staleness(packet, inputs, RefusalCode::StalePreparedSubject)
                }
                (None, Some(_)) => RefusalCode::StalePreparedSubject,
                (_, None) => RefusalCode::PacketMismatch,
            },
            format!(
                "packet prepared {}, the inputs declare {}",
                name(&supplied.prepared_swarm_sha),
                name(&expected.prepared_swarm_sha)
            ),
        ));
    }
    ensure(
        supplied.observation_sha == expected.observation_sha,
        RefusalCode::EvidenceSubjectMismatch,
        || format!("packet observation {} is not the supplied one", supplied.observation_sha),
    )?;
    compare_pull_requests(&supplied.observed_pull_requests, &expected.observed_pull_requests)?;
    compare_blockers(&supplied.blockers, &expected.blockers)?;
    ensure(supplied.topology == expected.topology, RefusalCode::TopologyMismatch, || {
        "packet topology differs from the frozen topology".to_string()
    })?;
    for (actual, wanted, name) in [
        (&supplied.installed_acceptance, &expected.installed_acceptance, "installed_acceptance"),
        (&supplied.release_integrity, &expected.release_integrity, "release_integrity"),
        (&supplied.lineage, &expected.lineage, "lineage"),
    ] {
        ensure(
            actual.subject_sha == wanted.subject_sha,
            RefusalCode::EvidenceSubjectMismatch,
            || format!("packet {name} covers {}, not {}", actual.subject_sha, wanted.subject_sha),
        )?;
    }
    // Everything not named above, including claims, limitations and evidence bindings.
    ensure(supplied == expected, RefusalCode::PacketMismatch, || {
        "packet claims, limitations or evidence bindings differ from its inputs".to_string()
    })
}

fn compare_pull_requests(
    supplied: &[ObservedPullRequest],
    expected: &[ObservedPullRequest],
) -> Result<(), Refusal> {
    let rows: BTreeMap<u64, &ObservedPullRequest> =
        supplied.iter().map(|row| (row.number, row)).collect();
    for wanted in expected {
        let number = wanted.number;
        let Some(actual) = rows.get(&number) else {
            return Err(Refusal::new(
                RefusalCode::PullRequestOmitted,
                format!("observed PR #{number} has no disposition"),
            ));
        };
        ensure(
            actual.head_sha == wanted.head_sha
                && actual.state == wanted.state
                && actual.is_draft == wanted.is_draft
                && actual.controlling_issue == wanted.controlling_issue,
            RefusalCode::PullRequestIdentity,
            || {
                format!(
                    "PR #{number} head, state, draft flag or issue differs from the observation"
                )
            },
        )?;
        ensure(
            actual.disposition == wanted.disposition,
            if wanted.state == PullRequestState::Merged {
                RefusalCode::MergedNotIncluded
            } else {
                RefusalCode::PullRequestDisposition
            },
            || format!("PR #{number} disposition differs from the observation"),
        )?;
    }
    let observed: BTreeSet<u64> = expected.iter().map(|row| row.number).collect();
    match rows.keys().find(|number| !observed.contains(number)) {
        Some(number) => Err(Refusal::new(
            RefusalCode::PullRequestUnobserved,
            format!("PR #{number} is classified but was never observed"),
        )),
        None => Ok(()),
    }
}

fn compare_blockers(
    supplied: &[BlockerBinding],
    expected: &[BlockerBinding],
) -> Result<(), Refusal> {
    for wanted in expected {
        let id = &wanted.blocker_id;
        let Some(actual) = supplied.iter().find(|row| row.blocker_id == *id) else {
            return Err(Refusal::new(
                RefusalCode::BlockerMissing,
                format!("packet omits mandatory blocker {id}"),
            ));
        };
        ensure(actual.status == wanted.status, RefusalCode::BlockerStatusMismatch, || {
            format!("packet reports blocker {id} differently from its closeout")
        })?;
    }
    match supplied.iter().find(|row| !expected.iter().any(|item| item.blocker_id == row.blocker_id))
    {
        Some(row) => Err(Refusal::new(
            RefusalCode::BlockerExtra,
            format!("packet blocker {} is outside the declared set", row.blocker_id),
        )),
        None => Ok(()),
    }
}

fn located(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() { path.to_path_buf() } else { base.join(path) }
}

fn duplicate<T: Ord + Copy>(values: impl IntoIterator<Item = T>) -> Option<T> {
    let mut seen = BTreeSet::new();
    values.into_iter().find(|value| !seen.insert(*value))
}
