//! Ordinary PRs do not allocate product CI. The queue owns both required checks.
use std::error::Error;

use serde_yaml_ng::Value;

const CI: &str = include_str!("../../.github/workflows/ci.yml");

fn maps_guard_output(workflow: &Value) -> bool {
    workflow["jobs"]["draft-pr-check"]["outputs"]["run_ci"].as_str()
        == Some("${{ steps.guard.outputs.run_ci }}")
}

#[test]
fn removed_or_repointed_run_ci_output_refuses_the_gate() -> Result<(), Box<dyn Error>> {
    let mut workflow: Value = serde_yaml_ng::from_str(CI)?;
    assert!(maps_guard_output(&workflow));
    workflow["jobs"]["draft-pr-check"]["outputs"]["run_ci"] = Value::Null;
    assert!(!maps_guard_output(&workflow));
    workflow["jobs"]["draft-pr-check"]["outputs"]["run_ci"] = Value::String("true".into());
    assert!(!maps_guard_output(&workflow));
    Ok(())
}

#[test]
fn ordinary_prs_do_not_schedule_product_ci() -> Result<(), Box<dyn Error>> {
    let workflow: Value = serde_yaml_ng::from_str(CI)?;
    let on = workflow.get("on").and_then(Value::as_mapping).ok_or("missing CI events")?;
    assert_eq!(on.len(), 3);
    assert_eq!(workflow["on"]["pull_request"]["types"], serde_yaml_ng::to_value(["labeled"])?);
    assert_eq!(
        workflow["jobs"]["draft-pr-check"]["outputs"]["run_ci"].as_str(),
        Some("${{ steps.guard.outputs.run_ci }}")
    );
    assert!(on.contains_key("merge_group") && on.contains_key("workflow_dispatch"));
    for id in ["conflict-markers", "check-all-targets"] {
        let job = &workflow["jobs"][id];
        let condition = job["if"].as_str().ok_or("missing CI condition")?;
        assert!(
            condition.contains("always()")
                && condition.contains("github.run_attempt == 1")
                && condition.contains("needs.draft-pr-check.outputs.run_ci == 'true'")
        );
        assert_eq!(job["runs-on"].as_str(), Some("ubuntu-24.04"));
        let steps = job["steps"].as_sequence().ok_or("missing CI steps")?;
        assert_eq!(
            steps[0]["name"].as_str(),
            Some("Require the exact CI subject and both prerequisites")
        );
        assert_eq!(steps[1]["with"]["ref"].as_str(), Some("${{ github.sha }}"));
        assert_eq!(steps[1]["with"]["persist-credentials"].as_bool(), Some(false));
    }
    Ok(())
}
