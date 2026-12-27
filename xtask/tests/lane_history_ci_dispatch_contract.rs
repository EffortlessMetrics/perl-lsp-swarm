//! #17903. A generated proposal may observe its identity once. It must
//! never dispatch qualification, even when the lookup fails or a ref moves.

use std::fs;
use std::path::PathBuf;

use serde_yaml_ng::Value;

#[cfg(unix)]
#[path = "support/external_command.rs"]
mod external_command;

const BRANCH: &str = "automation/ci-lane-history";
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn workflow() -> TestResult<Value> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let source =
        fs::read_to_string(root.join("../.github/workflows/aggregate-ci-lane-history.yml"))?;
    for forbidden in ["actions: write", "gh workflow run", "/dispatches", "createWorkflowDispatch"]
    {
        if source.contains(forbidden) {
            return Err(format!("lane-history retains dispatch authority: {forbidden}").into());
        }
    }
    Ok(serde_yaml_ng::from_str(&source)?)
}

fn verification(workflow: &Value) -> TestResult<&Value> {
    workflow
        .get("jobs")
        .and_then(|jobs| jobs.get("open-pr"))
        .and_then(|job| job.get("steps"))
        .and_then(Value::as_sequence)
        .and_then(|steps| {
            steps.iter().find(|s| {
                s.get("name").and_then(Value::as_str) == Some("Verify generated proposal")
            })
        })
        .ok_or_else(|| "generated proposal verification is missing".into())
}

#[test]
fn only_manual_generation_can_verify_a_published_identity() -> TestResult {
    let workflow = workflow()?;
    let events = workflow.get("on").and_then(Value::as_mapping).ok_or("events")?;
    if events.len() != 1 || !events.contains_key("workflow_dispatch") {
        return Err("lane-history must require an explicit request".into());
    }
    let step = verification(&workflow)?;
    let env = step.get("env").ok_or("proposal environment")?;
    for (key, value) in [
        ("BRANCH", BRANCH),
        ("PR_NUMBER", "${{ steps.create-pr.outputs.pull-request-number }}"),
        ("CREATED_HEAD_SHA", "${{ steps.create-pr.outputs.pull-request-head-sha }}"),
        ("DEFAULT_BRANCH", "${{ github.event.repository.default_branch }}"),
    ] {
        if env.get(key).and_then(Value::as_str) != Some(value) {
            return Err(format!("proposal lost its {key} binding").into());
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn only_a_current_open_same_repository_proposal_succeeds() -> TestResult {
    use external_command::{ExpectedExternalCommand, ExternalCommandFixture, HermeticCommandEnv};
    let workflow = workflow()?;
    let run = verification(&workflow)?.get("run").and_then(Value::as_str).ok_or("script")?;
    let base = "a".repeat(40);
    let head = "b".repeat(40);
    let valid = serde_json::json!({
        "number": 123, "state": "OPEN", "isCrossRepository": false,
        "baseRefName": "main", "headRefName": BRANCH, "baseRefOid": base, "headRefOid": head,
    })
    .to_string();
    for (description, reply, expected) in [
        ("current", Some(valid.clone()), true),
        ("moved head", Some(valid.replace(&head, &base)), false),
        ("moved base", Some(valid.replace(&base, &head)), false),
        ("closed", Some(valid.replace("OPEN", "CLOSED")), false),
        ("missing", None, false),
    ] {
        let call = ExpectedExternalCommand::exact(
            "gh",
            [
                "pr",
                "view",
                "123",
                "--repo",
                "fixture/repo",
                "--json",
                "number,state,baseRefName,baseRefOid,headRefOid,headRefName,isCrossRepository",
            ]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>(),
        )
        .json_fields_are_a_set();
        let fixture = ExternalCommandFixture::new().expect(match reply {
            Some(json) => call.stdout(json),
            None => call.error("lookup unavailable"),
        });
        let env = HermeticCommandEnv::install("gh", &fixture)?;
        let output = env.run_bash(
            run,
            &[
                ("PR_NUMBER", "123"),
                ("BRANCH", BRANCH),
                ("CREATED_HEAD_SHA", &head),
                ("GITHUB_SHA", &base),
                ("DEFAULT_BRANCH", "main"),
                ("GITHUB_REPOSITORY", "fixture/repo"),
                ("GITHUB_STEP_SUMMARY", "/dev/null"),
            ],
        )?;
        if env.sentinel_hit()
            || env.observations()?.len() != 1
            || output.status.success() != expected
        {
            return Err(
                format!("{description} violated identity-only publication: {output:?}").into()
            );
        }
    }
    Ok(())
}
