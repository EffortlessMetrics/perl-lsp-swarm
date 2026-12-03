//! Read-only projections of compiler contracts for xtask validators.
mod proof_policy;

pub use proof_policy::{ClaimStage, EvidenceRole, ProofPolicyIndex, run_policy_command};
