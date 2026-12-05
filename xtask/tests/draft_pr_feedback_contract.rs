//! Ordinary PRs do not allocate product CI. The queue owns both required checks.
use std::error::Error;

use serde_yaml_ng::Value;

const CI: &str = include_str!("../../.github/workflows/ci.yml");

#[test]
fn ordinary_prs_do_not_schedule_product_ci() -> Result<(), Box<dyn Error>> {
    let workflow: Value = serde_yaml_ng::from_str(CI)?;
    let on = workflow.get("on").and_then(Value::as_mapping).ok_or("missing CI events")?;
    assert_eq!(on.len(), 2);
    assert!(on.contains_key("merge_group") && on.contains_key("workflow_dispatch"));
    for id in ["conflict-markers", "check-all-targets"] {
        let job = &workflow["jobs"][id];
        assert_eq!(job["if"].as_str(), Some("always()"));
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
