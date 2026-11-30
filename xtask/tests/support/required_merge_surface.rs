//! Wiring contract shared by the parity and Dependabot required-surface fixtures.
use serde_yaml_ng::Value as Yaml;

fn has_no_key(node: &Yaml, field: &str) -> bool {
    node.as_mapping().is_some_and(|mapping| {
        mapping.keys().all(|key| key.as_str().is_some_and(|key| !key.eq_ignore_ascii_case(field)))
    })
}

fn is_diagnostic_upload(step: &Yaml) -> bool {
    step["name"] == "Upload required merge surface diagnostic receipt"
        && step["uses"]
            .as_str()
            .is_some_and(|action| action.starts_with("actions/upload-artifact@"))
        && has_no_key(step, "run")
}

fn runs_command(step: &Yaml, command: &str) -> bool {
    has_no_key(step, "if") && step["run"].as_str().map(str::trim) == Some(command)
}

/// Accept the unique shared producer or the original named inline steps.
/// The producer must also retain every caller's exact executable command.
pub fn commands_are_required(workflow: &str, producer: &str, contracts: &[(&str, &str)]) -> bool {
    let Ok(workflow) = serde_yaml_ng::from_str::<Yaml>(workflow) else { return false };
    let job = &workflow["jobs"]["check-all-targets"];
    let Some(steps) = job["steps"].as_sequence() else { return false };
    let proof_steps = match steps.as_slice() {
        [proof @ .., last] if is_diagnostic_upload(last) => proof,
        all => all,
    };
    let mut shared = proof_steps.iter().filter(|step| step["name"] == "Required merge surface");
    let wired = if let Some(step) = shared.next() {
        shared.next().is_none() && runs_command(step, "bash scripts/ci/required-merge-surface.sh")
    } else {
        contracts.iter().all(|&(name, command)| {
            let mut named = proof_steps.iter().filter(|step| step["name"] == name);
            named.next().is_some_and(|step| runs_command(step, command)) && named.next().is_none()
        })
    };
    wired
        && has_no_key(job, "continue-on-error")
        && proof_steps.iter().all(|step| has_no_key(step, "continue-on-error"))
        && contracts.iter().all(|&(_, cmd)| producer.lines().any(|line| line.trim_start() == cmd))
}
