//! Typed, deterministic refusals for `release_scope.v2` semantic validation.

use super::{
    InvalidatedStage, InvalidationKind, PRODUCT_INVALIDATIONS, RELEASE_METADATA_INVALIDATIONS,
};
use std::fmt;

/// The stable failure class of one refused freeze packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RefusalCode {
    AuthorityV1,
    BlockerDuplicate,
    BlockerExtra,
    BlockerInvalid,
    BlockerMissing,
    BlockerNotTerminal,
    BlockerStatusMismatch,
    ClaimUnsupported,
    EvidenceBytesMismatch,
    EvidenceContradiction,
    EvidenceFailed,
    EvidenceMissing,
    EvidenceSubjectMismatch,
    IntakeOpen,
    LimitationWithoutNarrowing,
    MalformedInput,
    MalformedPacket,
    MergedNotIncluded,
    NonCanonicalBytes,
    NotProven,
    PacketMismatch,
    PreparationOutsideAllowlist,
    PreparationProductChange,
    PreparedEqualsFrozen,
    PullRequestDisposition,
    PullRequestDuplicate,
    PullRequestIdentity,
    PullRequestOmitted,
    PullRequestUnobserved,
    StaleFrozenSubject,
    StalePreparedSubject,
    SubjectUnreachable,
    TopologyInvalid,
    TopologyMismatch,
}

impl RefusalCode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::AuthorityV1 => "authority-v1",
            Self::BlockerDuplicate => "blocker-duplicate",
            Self::BlockerExtra => "blocker-extra",
            Self::BlockerInvalid => "blocker-invalid",
            Self::BlockerMissing => "blocker-missing",
            Self::BlockerNotTerminal => "blocker-not-terminal",
            Self::BlockerStatusMismatch => "blocker-status-mismatch",
            Self::ClaimUnsupported => "claim-unsupported",
            Self::EvidenceBytesMismatch => "evidence-bytes-mismatch",
            Self::EvidenceContradiction => "evidence-contradiction",
            Self::EvidenceFailed => "evidence-failed",
            Self::EvidenceMissing => "evidence-missing",
            Self::EvidenceSubjectMismatch => "evidence-subject-mismatch",
            Self::IntakeOpen => "intake-open",
            Self::LimitationWithoutNarrowing => "limitation-without-narrowing",
            Self::MalformedInput => "malformed-input",
            Self::MalformedPacket => "malformed-packet",
            Self::MergedNotIncluded => "merged-not-included",
            Self::NonCanonicalBytes => "non-canonical-bytes",
            Self::NotProven => "not-proven",
            Self::PacketMismatch => "packet-mismatch",
            Self::PreparationOutsideAllowlist => "preparation-outside-allowlist",
            Self::PreparationProductChange => "preparation-product-change",
            Self::PreparedEqualsFrozen => "prepared-equals-frozen",
            Self::PullRequestDisposition => "pull-request-disposition",
            Self::PullRequestDuplicate => "pull-request-duplicate",
            Self::PullRequestIdentity => "pull-request-identity",
            Self::PullRequestOmitted => "pull-request-omitted",
            Self::PullRequestUnobserved => "pull-request-unobserved",
            Self::StaleFrozenSubject => "stale-frozen-subject",
            Self::StalePreparedSubject => "stale-prepared-subject",
            Self::SubjectUnreachable => "subject-unreachable",
            Self::TopologyInvalid => "topology-invalid",
            Self::TopologyMismatch => "topology-mismatch",
        }
    }

    /// The change class this refusal demonstrates, when it demonstrates one.
    const fn invalidation(self) -> Option<InvalidationKind> {
        match self {
            Self::PreparationProductChange | Self::StaleFrozenSubject => {
                Some(InvalidationKind::ProductChange)
            }
            Self::StalePreparedSubject => Some(InvalidationKind::ReleaseMetadataChange),
            _ => None,
        }
    }
}

/// One fail-closed semantic refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub(crate) code: RefusalCode,
    pub(crate) detail: String,
}

impl Refusal {
    pub(crate) fn new(code: RefusalCode, detail: impl Into<String>) -> Self {
        Self { code, detail: detail.into() }
    }

    /// Stages whose existing evidence this refusal invalidates.
    ///
    /// A product change reaches back to the freeze itself. A release-metadata
    /// change leaves the freeze standing and starts at preparation.
    pub(crate) fn invalidates(&self) -> &'static [InvalidatedStage] {
        match self.code.invalidation() {
            Some(InvalidationKind::ProductChange) => PRODUCT_INVALIDATIONS,
            Some(InvalidationKind::ReleaseMetadataChange) => RELEASE_METADATA_INVALIDATIONS,
            None => &[],
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[{}] {}", self.code.as_str(), self.detail)?;
        let stages = self.invalidates();
        if !stages.is_empty() {
            let names: Vec<&str> = stages.iter().map(|stage| stage.as_str()).collect();
            write!(formatter, " (invalidates: {})", names.join(", "))?;
        }
        Ok(())
    }
}

/// Return `Ok` when `condition` holds, otherwise the described refusal.
pub(crate) fn ensure(
    condition: bool,
    code: RefusalCode,
    detail: impl FnOnce() -> String,
) -> Result<(), Refusal> {
    if condition { Ok(()) } else { Err(Refusal::new(code, detail())) }
}
