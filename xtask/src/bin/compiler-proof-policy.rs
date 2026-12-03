//! Validate and render the compiler proof policy.
fn main() -> anyhow::Result<()> {
    xtask::compiler_contracts::run_policy_command()
}

// Keep the established --bin compiler-proof-policy test route exercising the
// policy model after its production implementation moved to the xtask library.
#[cfg(test)]
#[path = "../compiler_contracts/proof_policy.rs"]
pub mod policy_tests;
