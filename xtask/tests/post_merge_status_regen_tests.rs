//! Post-merge status regeneration validation tests.
//!
//! Tests for issue #2801: split monolithic CURRENT_STATUS.md into modular status files.
//! Tests for issue #2296: infra: centralize CURRENT_STATUS.md rendering (post-merge regeneration).
//!
//! Validates:
//! - The `policy_checks` gate no longer blocks PRs with a `--check` on CURRENT_STATUS.md.
//! - A post-merge workflow exists to auto-regenerate the status subsystem files.
//! - The GATE_REGISTRY.toml policy gate command does not require a freshness check.
//! - The modular structure (4 generated files + stable stub) is correctly wired.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use serde_yaml_ng::Value;
use toml::Value as TomlValue;

#[cfg(unix)]
#[path = "support/external_command.rs"]
mod external_command;

fn required_workflows(policy: &TomlValue) -> Result<BTreeSet<String>, Box<dyn std::error::Error>> {
    let mut workflows = BTreeSet::new();
    for check in ["check", "checks"]
        .into_iter()
        .filter_map(|table| policy.get(table).and_then(TomlValue::as_array))
        .flatten()
        .filter(|check| check.get("required").and_then(TomlValue::as_bool) == Some(true))
    {
        let name =
            check.get("name").and_then(TomlValue::as_str).unwrap_or("<unnamed required check>");
        let Some(events) = check.get("events").and_then(TomlValue::as_array) else {
            continue;
        };
        if !events.iter().any(|event| event.as_str() == Some("workflow_dispatch")) {
            continue;
        }
        let workflow = check
            .get("workflow")
            .and_then(TomlValue::as_str)
            .ok_or_else(|| format!("required check `{name}` must declare a workflow path"))?;
        let workflow_name = workflow
            .rsplit('/')
            .next()
            .filter(|workflow_name| !workflow_name.is_empty())
            .ok_or_else(|| format!("required check `{name}` has an empty workflow path"))?;
        workflows.insert(workflow_name.to_owned());
    }
    Ok(workflows)
}

fn workflow_on(workflow: &Value) -> Option<&Value> {
    workflow.as_mapping()?.iter().find_map(|(key, value)| match key {
        Value::String(key) if key == "on" => Some(value),
        Value::Bool(true) => Some(value),
        _ => None,
    })
}

fn workflow_dispatch_trigger(workflow: &Value) -> bool {
    let Some(triggers) = workflow_on(workflow) else {
        return false;
    };

    match triggers {
        Value::Mapping(mapping) => {
            mapping.keys().any(|key| key.as_str() == Some("workflow_dispatch"))
        }
        Value::Sequence(events) => {
            events.iter().any(|event| event.as_str() == Some("workflow_dispatch"))
        }
        Value::String(event) => event == "workflow_dispatch",
        _ => false,
    }
}

#[cfg(unix)]
fn assert_dispatch_loop_behavior(
    dispatch_run: &str,
    dispatch_order: &[String],
    branch: &str,
    base_sha: &str,
    head_sha: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use external_command::{
        ExpectedExternalCommand, ExternalCommandFixture, HermeticCommandEnv,
        ObservedExternalCommand,
    };

    fn workflow_spec(
        workflow: &str,
        branch: &str,
        base_sha: &str,
        head_sha: &str,
        fail: bool,
    ) -> ExpectedExternalCommand {
        let mut argv = vec![
            "workflow".to_string(),
            "run".to_string(),
            workflow.to_string(),
            "--ref".to_string(),
            branch.to_string(),
        ];
        if (workflow == "ci.yml" || workflow == "ripr.yml") {
            argv.push("-f".into());
            argv.push(format!("base_sha={base_sha}"));
            argv.push("-f".into());
            argv.push(format!("head_sha={head_sha}"));
        }
        let spec = ExpectedExternalCommand::exact("gh", argv);
        if fail { spec.error("dispatch failed") } else { spec.stdout("") }
    }

    fn calls_from(observations: &[ObservedExternalCommand]) -> Vec<String> {
        observations.iter().map(|observed| observed.argv.join(" ")).collect()
    }

    let expected_calls = dispatch_order
        .iter()
        .map(|workflow| {
            if (workflow == "ci.yml" || workflow == "ripr.yml") {
                format!(
                    "workflow run {workflow} --ref {branch} -f base_sha={base_sha} -f head_sha={head_sha}"
                )
            } else {
                format!("workflow run {workflow} --ref {branch}")
            }
        })
        .collect::<Vec<_>>();

    let mut success = ExternalCommandFixture::new();
    for workflow in dispatch_order {
        success = success.expect(workflow_spec(workflow, branch, base_sha, head_sha, false));
    }
    let success_env = HermeticCommandEnv::install("gh", &success)?;
    let success_output = success_env.run_bash(
        dispatch_run,
        &[("BRANCH", branch), ("BASE_SHA", base_sha), ("GENERATED_HEAD_SHA", head_sha)],
    )?;
    assert!(
        success_output.status.success(),
        "all-success dispatch run failed: {}",
        String::from_utf8_lossy(&success_output.stderr)
    );
    if success_env.sentinel_hit() {
        return Err("live gh fallback reached the PATH sentinel".into());
    }
    assert_eq!(
        calls_from(&success_env.observations()?),
        expected_calls,
        "all required dispatches must run in workflow order"
    );

    let first_workflow = dispatch_order.first().ok_or("required workflow set must not be empty")?;
    let mut failure = ExternalCommandFixture::new();
    for workflow in dispatch_order {
        failure = failure.expect(workflow_spec(
            workflow,
            branch,
            base_sha,
            head_sha,
            workflow == first_workflow,
        ));
    }
    let failure_env = HermeticCommandEnv::install("gh", &failure)?;
    let failure_output = failure_env.run_bash(
        dispatch_run,
        &[("BRANCH", branch), ("BASE_SHA", base_sha), ("GENERATED_HEAD_SHA", head_sha)],
    )?;
    assert!(!failure_output.status.success(), "a failed dispatch must fail the step");
    if failure_env.sentinel_hit() {
        return Err("live gh fallback reached the PATH sentinel".into());
    }
    assert_eq!(
        calls_from(&failure_env.observations()?),
        expected_calls,
        "a failed dispatch must not skip later required workflows"
    );

    Ok(())
}

fn project_root() -> PathBuf {
    // Walk up from the manifest directory to the workspace root.
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // xtask is at <root>/xtask -- go up one level
    dir.pop();
    dir
}

fn post_merge_status_workflow_text() -> Result<String, Box<dyn std::error::Error>> {
    let workflow_path = project_root().join(".github/workflows/post-merge-status.yml");
    Ok(fs::read_to_string(&workflow_path)?)
}

fn parse_workflow(content: &str) -> Result<Value, Box<dyn std::error::Error>> {
    Ok(serde_yaml_ng::from_str(content)?)
}

fn status_generator_job(workflow: &Value) -> Result<&Value, Box<dyn std::error::Error>> {
    let jobs = workflow
        .get("jobs")
        .and_then(Value::as_mapping)
        .ok_or("post-merge-status.yml must declare jobs")?;
    jobs.iter()
        .find(|(_, job)| {
            job.get("steps").and_then(Value::as_sequence).is_some_and(|steps| {
                steps.iter().any(|step| {
                    step.get("run")
                        .and_then(Value::as_str)
                        .is_some_and(|run| run.contains("update-status --write"))
                })
            })
        })
        .map(|(_, job)| job)
        .ok_or_else(|| "no job in post-merge-status.yml runs `update-status --write`".into())
}

fn generator_timeout_minutes(workflow: &Value) -> Result<i64, Box<dyn std::error::Error>> {
    status_generator_job(workflow)?
        .get("timeout-minutes")
        .and_then(Value::as_i64)
        .ok_or_else(|| "the status generator job must declare numeric timeout-minutes".into())
}

/// Rewrite the first `timeout-minutes:` of the current generate-job value and
/// confirm the parser still attributes the new value to that same job.
fn with_generate_job_timeout(
    source: &str,
    minutes: i64,
) -> Result<String, Box<dyn std::error::Error>> {
    let current = generator_timeout_minutes(&parse_workflow(source)?)?;
    let from = format!("    timeout-minutes: {current}\n");
    let to = format!("    timeout-minutes: {minutes}\n");
    let rewritten = source.replacen(&from, &to, 1);
    if rewritten == source {
        return Err("failed to rewrite generate job timeout-minutes".into());
    }
    let observed = generator_timeout_minutes(&parse_workflow(&rewritten)?)?;
    if observed != minutes {
        return Err(format!(
            "rewriter changed a non-generator timeout; generate job still has timeout-minutes: {observed}"
        )
        .into());
    }
    Ok(rewritten)
}

fn assert_marker_count(
    content: &str,
    target_file: &str,
    marker_name: &str,
    expected_count: usize,
    marker_kind: &str,
    marker_text: &str,
) {
    let actual_count = content.matches(marker_text).count();
    assert!(
        actual_count == expected_count,
        "status marker contract violation: {marker_kind} marker `{marker_name}` in `{target_file}` expected {expected_count} occurrence(s), found {actual_count}.\n\
         expected {marker_kind} string: {marker_text}"
    );
}

/// The `policy_checks` gate in gate-policy.yaml must not run
/// `update-current-status.py --check` as part of a PR merge gate.
/// That check is now handled post-merge by the dedicated workflow.
#[test]
fn test_policy_checks_gate_does_not_block_on_stale_status() -> Result<(), Box<dyn std::error::Error>>
{
    let root = project_root();
    let gate_policy_path = root.join(".ci/gate-policy.yaml");
    let content = fs::read_to_string(&gate_policy_path)?;

    // Find the policy_checks block
    let policy_block_start = content
        .find("name: policy_checks")
        .ok_or("policy_checks gate must exist in gate-policy.yaml")?;

    // Extract the policy_checks gate section (up to next gate entry or end of file)
    let policy_section = &content[policy_block_start..];
    let section_end =
        policy_section[1..].find("\n  - name:").map(|i| i + 1).unwrap_or(policy_section.len());
    let policy_section = &policy_section[..section_end];

    // The --check on update-current-status.py must NOT appear in the policy_checks gate.
    // Stale CURRENT_STATUS.md is regenerated post-merge, not blocked in PRs.
    assert!(
        !policy_section.contains("update-current-status.py --check"),
        "policy_checks gate must not run `update-current-status.py --check`.\n\
         This check causes PR merge conflicts. Regeneration is now post-merge.\n\
         Found in gate-policy.yaml policy_checks section:\n{}",
        policy_section
    );
    Ok(())
}

/// The GATE_REGISTRY.toml policy gate must not require CURRENT_STATUS.md freshness check.
#[test]
fn test_gate_registry_policy_does_not_require_status_check()
-> Result<(), Box<dyn std::error::Error>> {
    let root = project_root();
    let registry_path = root.join(".ci/GATE_REGISTRY.toml");
    let content = fs::read_to_string(&registry_path)?;

    // Find the policy gate section
    let policy_start =
        content.find("id = \"policy\"").ok_or("policy gate must exist in GATE_REGISTRY.toml")?;

    let policy_section = &content[policy_start..];
    let section_end =
        policy_section[1..].find("\n[[gate]]").map(|i| i + 1).unwrap_or(policy_section.len());
    let policy_section = &policy_section[..section_end];

    assert!(
        !policy_section.contains("update-current-status.py --check"),
        "GATE_REGISTRY.toml policy gate must not require CURRENT_STATUS.md freshness check.\n\
         Regeneration is handled post-merge, not blocked in PRs.\n\
         Found in GATE_REGISTRY.toml policy section:\n{}",
        policy_section
    );
    Ok(())
}

/// A post-merge workflow must exist that regenerates status subsystem files on push to master.
#[test]
fn test_post_merge_status_workflow_exists() {
    let root = project_root();
    let workflow_path = root.join(".github/workflows/post-merge-status.yml");

    assert!(
        workflow_path.exists(),
        "Missing post-merge status workflow at .github/workflows/post-merge-status.yml.\n\
         This workflow is required to auto-regenerate status files after merges.\n\
         See issue #2296 and issue #2801."
    );
}

/// The post-merge workflow must trigger on push to master.
#[test]
fn test_post_merge_workflow_triggers_on_push_to_master() -> Result<(), Box<dyn std::error::Error>> {
    let root = project_root();
    let workflow_path = root.join(".github/workflows/post-merge-status.yml");
    let content = fs::read_to_string(&workflow_path)?;

    assert!(content.contains("push:"), "post-merge-status.yml must have a push trigger");
    assert!(
        content.contains("master"),
        "post-merge-status.yml push trigger must include master branch"
    );
    Ok(())
}

/// Retained dispatch contexts keep their declared route. Native title admission
/// requires a genuine PR event; inventing dispatch authority cannot satisfy it.
#[test]
fn test_required_checks_record_their_supported_event_routes()
-> Result<(), Box<dyn std::error::Error>> {
    let root = project_root();
    let policy_path = root.join(".ci/policies/required-checks.toml");
    let policy_text = fs::read_to_string(policy_path)?;
    let policy: TomlValue = toml::from_str(&policy_text)?;
    let checks = policy
        .get("checks")
        .and_then(TomlValue::as_array)
        .ok_or("required-checks.toml must declare a checks array")?;

    let required_names: BTreeSet<&str> = checks
        .iter()
        .filter(|check| check.get("required").and_then(TomlValue::as_bool) == Some(true))
        .map(|check| {
            check.get("name").and_then(TomlValue::as_str).unwrap_or("<unnamed required check>")
        })
        .collect();
    for required_name in required_names {
        if required_name == "validate-title" {
            let pr_rows: Vec<_> = checks
                .iter()
                .filter(|check| {
                    check.get("name").and_then(TomlValue::as_str) == Some(required_name)
                })
                .filter(|check| {
                    check.get("workflow").and_then(TomlValue::as_str)
                        == Some(".github/workflows/pr-title-check.yml")
                })
                .collect();
            assert_eq!(pr_rows.len(), 1, "native title admission has exactly one PR producer");
            assert_eq!(pr_rows[0].get("required").and_then(TomlValue::as_bool), Some(true));
            let events = pr_rows[0]
                .get("events")
                .and_then(TomlValue::as_array)
                .ok_or("native title producer must declare its event")?;
            assert_eq!(
                events.iter().filter_map(TomlValue::as_str).collect::<Vec<_>>(),
                vec!["pull_request"],
                "title requires a genuine PR event, never workflow_dispatch authority"
            );
            assert!(
                checks
                    .iter()
                    .filter(|check| check.get("name").and_then(TomlValue::as_str)
                        == Some(required_name))
                    .all(|check| check.get("events").and_then(TomlValue::as_array).is_some_and(
                        |events| {
                            events.iter().all(|event| event.as_str() != Some("workflow_dispatch"))
                        }
                    )),
                "no title producer may invent workflow_dispatch authority"
            );
            continue;
        }
        let has_dispatch_route = checks
            .iter()
            .filter(|check| check.get("required").and_then(TomlValue::as_bool) == Some(true))
            .filter(|check| check.get("name").and_then(TomlValue::as_str) == Some(required_name))
            .any(|check| {
                check.get("events").and_then(TomlValue::as_array).is_some_and(|events| {
                    events.iter().any(|event| event.as_str() == Some("workflow_dispatch"))
                })
            });
        assert!(
            has_dispatch_route,
            "`{required_name}` must record workflow_dispatch on at least one event registration"
        );
    }

    Ok(())
}

/// The generated-PR workflow must dispatch every workflow that owns a required
/// check and retain a failing step result when any individual dispatch fails
/// (#11731).
#[test]
fn test_post_merge_workflow_dispatches_all_required_checks()
-> Result<(), Box<dyn std::error::Error>> {
    let root = project_root();
    let workflow_path = root.join(".github/workflows/post-merge-status.yml");
    let content = fs::read_to_string(&workflow_path)?;
    let workflow: Value = serde_yaml_ng::from_str(&content)?;
    let jobs = workflow
        .get("jobs")
        .and_then(Value::as_mapping)
        .ok_or("post-merge-status.yml must declare jobs")?;
    let dispatch_step = jobs
        .values()
        .filter_map(|job| job.get("steps").and_then(Value::as_sequence))
        .flat_map(|steps| steps.iter())
        .find(|step| {
            step.get("name").and_then(Value::as_str) == Some("Raise CI on the generated PR")
        })
        .ok_or("post-merge-status.yml must define the generated-PR dispatch step")?;
    let dispatch_run = dispatch_step
        .get("run")
        .and_then(Value::as_str)
        .ok_or("generated-PR dispatch step must define a shell body")?;
    let dispatch_branch = dispatch_step
        .get("env")
        .and_then(Value::as_mapping)
        .and_then(|env| {
            env.iter().find_map(|(key, value)| match key {
                Value::String(key) if key == "BRANCH" => value.as_str(),
                _ => None,
            })
        })
        .ok_or("generated-PR dispatch step must define BRANCH")?;
    assert_eq!(
        dispatch_branch, "automation/post-merge-status",
        "generated-PR dispatch must target its automation branch"
    );

    let policy_path = root.join(".ci/policies/required-checks.toml");
    let policy_text = fs::read_to_string(policy_path)?;
    let policy: TomlValue = toml::from_str(&policy_text)?;
    let required_workflows = required_workflows(&policy)?;
    assert!(
        !required_workflows.is_empty(),
        "required-checks.toml must declare at least one required workflow"
    );

    let dispatch_start = dispatch_run
        .split_once("for workflow in")
        .map(|(_, remainder)| remainder)
        .ok_or("dispatch step must iterate over workflow names")?;
    let (dispatch_names, _) = dispatch_start
        .split_once("; do")
        .ok_or("dispatch workflow loop must use a shell `; do` delimiter")?;
    let dispatch_order: Vec<String> =
        dispatch_names.split_whitespace().map(str::to_owned).collect();
    let dispatched_workflows: BTreeSet<String> = dispatch_order.iter().cloned().collect();
    assert_eq!(
        dispatched_workflows, required_workflows,
        "generated-PR dispatch set must equal the unique workflow paths for required checks"
    );
    for workflow_name in &required_workflows {
        let workflow_path = root.join(".github/workflows").join(workflow_name);
        let workflow_text = fs::read_to_string(&workflow_path)?;
        let workflow: Value = serde_yaml_ng::from_str(&workflow_text)?;
        assert!(
            workflow_dispatch_trigger(&workflow),
            "{workflow_name} must declare an on.workflow_dispatch trigger"
        );
    }
    assert!(
        dispatch_run.contains("set +e")
            && dispatch_run.contains("failed=1")
            && dispatch_run.contains("exit \"$failed\""),
        "generated-PR dispatch step must continue after an individual failure and fail overall"
    );

    // The ci.yml and ripr.yml dispatch arms read their subject identity from env
    // (#13355); both names must be declared so the simulated invocation is
    // the one the workflow really makes.
    let step_env = dispatch_step
        .get("env")
        .and_then(Value::as_mapping)
        .ok_or("generated-PR dispatch step must declare env")?;
    for required_env in ["BASE_SHA", "GENERATED_HEAD_SHA"] {
        assert!(
            step_env.keys().any(|key| key.as_str() == Some(required_env)),
            "generated-PR dispatch step must declare {required_env} for the ci.yml subject inputs"
        );
    }

    assert!(
        dispatch_run
            .contains("if [ \"$workflow\" = ci.yml ] || [ \"$workflow\" = ripr.yml ]; then")
            && dispatch_run.contains("-f \"base_sha=$BASE_SHA\"")
            && dispatch_run.contains("-f \"head_sha=$GENERATED_HEAD_SHA\""),
        "ripr.yml must receive the generated PR's base and head SHAs instead of running bare"
    );

    #[cfg(unix)]
    assert_dispatch_loop_behavior(
        dispatch_run,
        &dispatch_order,
        dispatch_branch,
        "0123456789abcdef0123456789abcdef01234567",
        "89abcdef0123456789abcdef0123456789abcdef",
    )?;

    Ok(())
}

/// The post-merge workflow must run the update-status write command.
#[test]
fn test_post_merge_workflow_runs_status_update() -> Result<(), Box<dyn std::error::Error>> {
    let root = project_root();
    let workflow_path = root.join(".github/workflows/post-merge-status.yml");
    let content = fs::read_to_string(&workflow_path)?;

    // The workflow must invoke either the xtask command or the python script with --write
    let runs_status_update = content.contains("update-status --write")
        || content.contains("update-current-status.py --write");

    assert!(
        runs_status_update,
        "post-merge-status.yml must run status update with --write flag.\n\
         Expected one of: `update-status --write` or `update-current-status.py --write`.\n\
         Workflow content:\n{}",
        content
    );
    Ok(())
}

/// The post-merge workflow must propose regenerated files through a reviewable
/// pull request, and must never push to the protected default branch itself.
///
/// Before #6012 this asserted the opposite — that the workflow contained a
/// literal `git commit`/`git push`. That direct push ran with `contents: write`
/// alongside repository-owned generator code, and branch protection rejected it
/// anyway. The contract is now the create-pull-request boundary.
#[test]
fn test_post_merge_workflow_proposes_pull_request() -> Result<(), Box<dyn std::error::Error>> {
    let root = project_root();
    let workflow_path = root.join(".github/workflows/post-merge-status.yml");
    let content = fs::read_to_string(&workflow_path)?;

    assert!(
        content.contains("peter-evans/create-pull-request"),
        "post-merge-status.yml must propose regenerated status files through \
         peter-evans/create-pull-request.\n\
         Workflow content:\n{}",
        content
    );
    // Inspect only executable `run:` bodies. A whole-file substring search would
    // also match prose: this workflow's own comments discuss the direct push that
    // #6012 removed, so a future comment mentioning it would fail the test while
    // no step actually pushes.
    let workflow: Value = serde_yaml_ng::from_str(&content)?;
    let jobs = workflow
        .get("jobs")
        .and_then(Value::as_mapping)
        .ok_or("post-merge-status.yml must declare jobs")?;
    for (name, job) in jobs {
        let Some(steps) = job.get("steps").and_then(Value::as_sequence) else {
            continue;
        };
        for step in steps {
            let Some(run) = step.get("run").and_then(Value::as_str) else {
                continue;
            };
            assert!(
                !run.contains("git push") && !run.contains("git commit"),
                "post-merge-status.yml must not push directly to the protected \
                 default branch; generated files are proposed through a \
                 reviewable PR. Offending job `{:?}` step:\n{}",
                name,
                run
            );
        }
    }
    Ok(())
}

/// The job that executes the repository's own generator must not hold write
/// authority (issue #6012 acceptance: generation runs with `contents: read`).
#[test]
fn test_post_merge_generator_job_is_read_only() -> Result<(), Box<dyn std::error::Error>> {
    let root = project_root();
    let workflow_path = root.join(".github/workflows/post-merge-status.yml");
    let content = fs::read_to_string(&workflow_path)?;

    let workflow: Value = serde_yaml_ng::from_str(&content)?;
    let jobs = workflow
        .get("jobs")
        .and_then(Value::as_mapping)
        .ok_or("post-merge-status.yml must declare jobs")?;

    // Locate the job that actually runs the repository's own generator, rather
    // than trusting a job name that a later edit could rename.
    let (_name, generator) = jobs
        .iter()
        .find(|(_, job)| {
            job.get("steps").and_then(Value::as_sequence).is_some_and(|steps| {
                steps.iter().any(|step| {
                    step.get("run")
                        .and_then(Value::as_str)
                        .is_some_and(|run| run.contains("update-status --write"))
                })
            })
        })
        .ok_or("no job in post-merge-status.yml runs `update-status --write`")?;

    let contents = generator
        .get("permissions")
        .and_then(|perms| perms.get("contents"))
        .and_then(Value::as_str)
        .ok_or("the generating job must declare an explicit `permissions.contents`")?;
    assert_eq!(
        contents, "read",
        "the job running `update-status --write` must hold only `contents: read`"
    );

    let steps = generator
        .get("steps")
        .and_then(Value::as_sequence)
        .ok_or("the generating job must declare steps")?;
    let checkout = steps
        .iter()
        .find(|step| {
            step.get("uses")
                .and_then(Value::as_str)
                .is_some_and(|uses| uses.starts_with("actions/checkout@"))
        })
        .ok_or("the generating job must check out the repository")?;
    assert_eq!(
        checkout.get("with").and_then(|with| with.get("persist-credentials")),
        Some(&Value::Bool(false)),
        "the generating checkout must set `persist-credentials: false`"
    );
    Ok(())
}

/// #16568 action 1: the generate job's 20-minute ceiling killed slow-mode runs
/// at job_start+20m (check-run annotation "The job has exceeded the maximum
/// execution time of 20m0s"). The production value landed as 30 via #16673;
/// this pin keeps a silent revert to 20 from going green.
#[test]
fn generate_job_timeout_minutes_is_thirty() -> Result<(), Box<dyn std::error::Error>> {
    let workflow = parse_workflow(&post_merge_status_workflow_text()?)?;
    assert_eq!(
        generator_timeout_minutes(&workflow)?,
        30,
        "the job that runs `update-status --write` must keep timeout-minutes: 30. \
         Slow-mode step 5 reached 19m39s against the 20m budget (#16568); \
         hosted run 36525243589 later completed Generate bounded status payload \
         in ~21m12s under the 30m ceiling."
    );
    Ok(())
}

/// Negative control: restoring the confirmed killer (`timeout-minutes: 20`)
/// must be visible to the pin. A hardcoded `30` oracle would stay green here.
#[test]
fn generate_job_timeout_pin_rejects_the_confirmed_twenty_minute_killer()
-> Result<(), Box<dyn std::error::Error>> {
    let killer = with_generate_job_timeout(&post_merge_status_workflow_text()?, 20)?;
    let workflow = parse_workflow(&killer)?;
    assert_eq!(
        generator_timeout_minutes(&workflow)?,
        20,
        "the timeout pin must read the generate job's timeout-minutes; \
         the confirmed killer is timeout-minutes: 20 (#16568)"
    );
    assert_ne!(
        generator_timeout_minutes(&workflow)?,
        30,
        "a 20-minute generate budget must not satisfy the 30-minute pin"
    );
    Ok(())
}

/// #12606: queued runs may finish generating after newer commits landed on the
/// default branch. The writer must refuse payloads that are no longer fresh
/// against the live default-branch tip before any branch mutation, a
/// changed=false run must supersede stranded proposal PRs generated from older
/// sources, and the PR body must carry a machine-readable source SHA so the
/// sweep can identify them.
#[test]
fn test_post_merge_workflow_guards_stale_queued_run_publication()
-> Result<(), Box<dyn std::error::Error>> {
    let root = project_root();
    let workflow_path = root.join(".github/workflows/post-merge-status.yml");
    let content = fs::read_to_string(&workflow_path)?;
    let workflow: Value = serde_yaml_ng::from_str(&content)?;
    let jobs = workflow
        .get("jobs")
        .and_then(Value::as_mapping)
        .ok_or("post-merge-status.yml must declare jobs")?;

    let steps = |job: &str| -> Result<Vec<Value>, Box<dyn std::error::Error>> {
        jobs.get(job)
            .and_then(|job| job.get("steps"))
            .and_then(Value::as_sequence)
            .map(|steps| steps.to_vec())
            .ok_or_else(|| format!("post-merge-status.yml job `{job}` must declare steps").into())
    };

    let open_pr_steps = steps("open-pr")?;
    fn step_name(step: &Value) -> &str {
        step.get("name").and_then(Value::as_str).unwrap_or("")
    }
    let freshness_index = open_pr_steps
        .iter()
        .position(|step| {
            step_name(step) == "Reject payload whose source fell behind the default branch"
        })
        .ok_or("open-pr must gate publication on live default-branch freshness (#12606)")?;
    let freshness_step = &open_pr_steps[freshness_index];
    assert_eq!(
        freshness_step.get("id").and_then(Value::as_str),
        Some("freshness"),
        "the freshness step must expose its decision as step outputs"
    );

    let create_pr_index = open_pr_steps
        .iter()
        .position(|step| step_name(step) == "Create generated status PR")
        .ok_or("open-pr must still propose generated files through a PR")?;
    assert!(
        freshness_index < create_pr_index,
        "the freshness gate must refuse BEFORE any automation branch mutation"
    );
    assert_eq!(
        open_pr_steps[create_pr_index].get("if").and_then(Value::as_str),
        Some("steps.freshness.outputs.publish == 'true'"),
        "publication steps must be skipped when the payload is not fresh"
    );
    let raise_ci = open_pr_steps
        .iter()
        .find(|step| step_name(step) == "Raise CI on the generated PR")
        .ok_or("open-pr must keep dispatching CI on the generated PR")?;
    let raise_ci_if = raise_ci.get("if").and_then(Value::as_str).unwrap_or("");
    assert!(
        raise_ci_if.contains("steps.freshness.outputs.publish == 'true'"),
        "CI dispatch must not fire after a refused publication; a skipped \
         create-pr step exposes empty outputs, which are not '0'\n\
         Found condition: {raise_ci_if}"
    );

    // The sweep identifies proposals by a machine-readable marker in the PR
    // body written from the same trusted github.sha the manifest binds.
    assert!(
        content.contains("post-merge-status: source_sha="),
        "the proposal PR body must embed a machine-readable source SHA marker \
         so changed=false runs can identify stale proposals (#12606)"
    );

    let supersede = jobs
        .get("supersede-stale")
        .ok_or("a changed=false run must be able to supersede stranded proposal PRs (#12606)")?;
    assert_eq!(
        supersede.get("if").and_then(Value::as_str),
        Some("needs.generate.outputs.changed == 'false'"),
        "the supersede sweep must fire exactly when regeneration found no drift"
    );
    let perms = supersede
        .get("permissions")
        .and_then(Value::as_mapping)
        .ok_or("supersede-stale must declare explicit least-authority permissions")?;
    let find_perm = |key: &str| {
        perms.iter().find_map(|(name, value)| {
            (name.as_str() == Some(key)).then_some(value).and_then(Value::as_str)
        })
    };
    assert_eq!(find_perm("pull-requests"), Some("write"));
    assert_eq!(find_perm("contents"), Some("read"));

    let sweep_run = supersede
        .get("steps")
        .and_then(Value::as_sequence)
        .and_then(|steps| steps.iter().find_map(|step| step.get("run")))
        .and_then(Value::as_str)
        .ok_or("supersede-stale must define its sweep shell body")?;
    assert!(
        sweep_run.contains("/compare/"),
        "the sweep must prove staleness by ancestry against the live tip via \
         the GitHub compare API, not by string comparison alone"
    );
    assert!(
        sweep_run.contains("leaving it untouched"),
        "the sweep must stay conservative: proposals without an embedded SHA, \
         or whose source is not provably behind main, must be left untouched"
    );

    Ok(())
}

/// Collect the `gh("pr", ...)` helper invocations of one Python `run:` body
/// that do not pass an explicit repository flag. The arguments are plain
/// string literals at each call site, so a bounded window per call site is
/// enough to decide.
fn python_gh_pr_calls_without_explicit_repo(run: &str) -> Vec<String> {
    let mut calls = Vec::new();
    let mut index = 0;
    while let Some(offset) = run[index..].find("gh(") {
        let start = index + offset;
        let rest = &run[start..];
        // Collapse whitespace so a multi-line call reads as one line, then
        // require the first argument to be the `pr` subcommand.
        let normalized = rest.chars().take(400).collect::<String>();
        let normalized = normalized.split_whitespace().collect::<Vec<&str>>().join(" ");
        if !normalized.starts_with("gh( \"pr\"") && !normalized.starts_with("gh(\"pr\"") {
            index = start + "gh(".len();
            continue;
        }
        let end = rest.find(")\n").map(|position| position + 1).unwrap_or(rest.len());
        let call = rest[..end.min(rest.len())].trim();
        if !call.contains("--repo") && !call.contains("GH_REPO") {
            calls.push(call.to_string());
        }
        index = start + "gh(".len();
    }
    calls
}

/// Every `gh pr` invocation in a checkout-free job must carry explicit
/// repository context. Implicit repository discovery shells out to git, and a
/// job without `actions/checkout` has no worktree to discover: run
/// 36298260514 failed the former `close-superseded` job with "failed to run
/// git: fatal: not a git repository". The surviving `supersede-stale` sweep
/// passes `--repo`; this test pins that rule for every current and future
/// checkout-free job in this workflow — including Python call sites, which
/// route `gh` through a `subprocess.run(["gh", *arguments])` helper the
/// shell-token scan cannot see (#16538 review).
#[test]
fn test_post_merge_workflow_checkout_free_gh_pr_calls_carry_repo()
-> Result<(), Box<dyn std::error::Error>> {
    let root = project_root();
    let workflow_path = root.join(".github/workflows/post-merge-status.yml");
    let content = fs::read_to_string(&workflow_path)?;
    let workflow: Value = serde_yaml_ng::from_str(&content)?;
    let jobs = workflow
        .get("jobs")
        .and_then(Value::as_mapping)
        .ok_or("post-merge-status.yml must declare jobs")?;

    let mut violations: Vec<String> = Vec::new();
    for (name, job) in jobs {
        let Some(steps) = job.get("steps").and_then(Value::as_sequence) else {
            continue;
        };
        let has_checkout = steps.iter().any(|step| {
            step.get("uses")
                .and_then(Value::as_str)
                .is_some_and(|uses| uses.starts_with("actions/checkout@"))
        });
        if has_checkout {
            continue;
        }
        for step in steps {
            let Some(run) = step.get("run").and_then(Value::as_str) else {
                continue;
            };
            // Join shell continuation lines so `--repo` wrapped onto a
            // continuation is still attributed to its command.
            let mut joined = String::new();
            for line in run.lines() {
                if let Some(without_continuation) = line.strip_suffix('\\') {
                    joined.push_str(without_continuation);
                    joined.push(' ');
                } else {
                    joined.push_str(line);
                    joined.push('\n');
                }
            }
            for line in joined.lines() {
                let tokens: Vec<&str> = line.split_whitespace().collect();
                let invokes_gh_pr =
                    tokens.windows(2).any(|pair| pair[0] == "gh" && pair[1] == "pr");
                if !invokes_gh_pr {
                    continue;
                }
                let has_explicit_repo = tokens.iter().any(|token| {
                    matches!(*token, "--repo" | "-R")
                        || token.starts_with("--repo=")
                        || token.starts_with("-R")
                        || token.starts_with("GH_REPO=")
                });
                if !has_explicit_repo {
                    violations.push(format!("{name:?}: {line}"));
                }
            }
            // Python call sites: a `subprocess.run(["gh", *arguments])` helper
            // never appears as shell tokens, so scan its `gh("pr", ...)`
            // invocations for the same explicit-context rule (#16538 review).
            for call in python_gh_pr_calls_without_explicit_repo(run) {
                violations.push(format!("{name:?} (python): {call}"));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "checkout-free jobs must pass explicit repository context to every \
         `gh pr` call: without a checkout, `gh` cannot discover the repository \
         and fails with \"fatal: not a git repository\" (run 36298260514):\n{}",
        violations.join("\n")
    );
    Ok(())
}

/// The post-merge workflow must commit files in docs/project/status/ — NOT CURRENT_STATUS.md alone.
#[test]
fn test_post_merge_workflow_commits_status_directory() -> Result<(), Box<dyn std::error::Error>> {
    let root = project_root();
    let workflow_path = root.join(".github/workflows/post-merge-status.yml");

    let content = fs::read_to_string(&workflow_path)
        .map_err(|e| format!("post-merge-status.yml should be readable: {e}"))?;

    // The workflow must add files from the status/ subdirectory.
    assert!(
        content.contains("docs/project/status/"),
        "post-merge-status.yml must commit files in docs/project/status/ (modular structure).\n\
         After issue #2801, CURRENT_STATUS.md is a stable stub — status/ files are generated.\n\
         Workflow content:\n{}",
        content
    );
    Ok(())
}

/// The post-merge workflow must NOT git-add CURRENT_STATUS.md (it is now human-owned stable stub).
#[test]
fn test_post_merge_workflow_does_not_add_current_status() -> Result<(), Box<dyn std::error::Error>>
{
    let root = project_root();
    let workflow_path = root.join(".github/workflows/post-merge-status.yml");

    let content = fs::read_to_string(&workflow_path)
        .map_err(|e| format!("post-merge-status.yml should be readable: {e}"))?;

    // The workflow must not try to commit CURRENT_STATUS.md — it's a stable human-owned stub now.
    assert!(
        !content.contains("git add docs/project/CURRENT_STATUS.md"),
        "post-merge-status.yml must not git-add CURRENT_STATUS.md.\n\
         After issue #2801, CURRENT_STATUS.md is a stable human-owned stub.\n\
         Generated metrics are in docs/project/status/*.md\n\
         Workflow content:\n{}",
        content
    );
    Ok(())
}

/// The stub CURRENT_STATUS.md must not contain any <!-- BEGIN: --> markers.
/// If it does, `xtask update-status --check` will try to patch it and fail.
#[test]
fn test_stub_current_status_has_no_begin_markers() -> Result<(), Box<dyn std::error::Error>> {
    let root = project_root();
    let stub_path = root.join("docs/project/CURRENT_STATUS.md");

    let content = fs::read_to_string(&stub_path)
        .map_err(|e| format!("docs/project/CURRENT_STATUS.md should exist as a stub: {e}"))?;

    assert!(
        !content.contains("<!-- BEGIN:"),
        "CURRENT_STATUS.md must not contain <!-- BEGIN: --> markers.\n\
         It is now a stable stub — generated content belongs in docs/project/status/*.md\n\
         Remove all <!-- BEGIN: ... --> blocks from CURRENT_STATUS.md."
    );
    Ok(())
}

/// All subsystem status files must contain their expected marker blocks.
///
/// This is an integration-level gate: if any marker is missing the xtask
/// `update-status` command will fail with "Expected 1 match ... got 0".
#[test]
fn test_subsystem_files_have_markers() -> Result<(), Box<dyn std::error::Error>> {
    let root = project_root();
    let status_dir = root.join("docs/project/status");

    let lsp = fs::read_to_string(status_dir.join("lsp.md"))?;
    assert!(lsp.contains("<!-- BEGIN: LSP_COVERAGE -->"), "lsp.md missing LSP_COVERAGE block");
    assert!(
        lsp.contains("<!-- BEGIN: LSP_METRICS_BULLETS -->"),
        "lsp.md missing LSP_METRICS_BULLETS block"
    );
    assert!(
        lsp.contains("<!-- BEGIN: COMPLIANCE_TABLE -->"),
        "lsp.md missing COMPLIANCE_TABLE block"
    );

    let tests_md = fs::read_to_string(status_dir.join("tests.md"))?;
    assert!(
        tests_md.contains("<!-- BEGIN: TESTS_TABLE_ROWS -->"),
        "tests.md missing TESTS_TABLE_ROWS block"
    );
    assert!(
        tests_md.contains("<!-- BEGIN: TESTS_METRICS_BULLETS -->"),
        "tests.md missing TESTS_METRICS_BULLETS block"
    );

    let parser = fs::read_to_string(status_dir.join("parser.md"))?;
    assert!(
        parser.contains("<!-- BEGIN: PARSER_TRACKING_TABLE -->"),
        "parser.md missing PARSER_TRACKING_TABLE block"
    );
    assert!(
        parser.contains("<!-- BEGIN: PARSER_METRICS_BULLETS -->"),
        "parser.md missing PARSER_METRICS_BULLETS block"
    );
    assert!(
        parser.contains("<!-- BEGIN: PARSER_NODEKIND_ROW -->"),
        "parser.md missing PARSER_NODEKIND_ROW block"
    );
    assert!(
        parser.contains("<!-- BEGIN: PARSER_RELIABILITY_ROW -->"),
        "parser.md missing PARSER_RELIABILITY_ROW block"
    );
    assert!(
        parser.contains("<!-- BEGIN: PARSER_STRICT_CLEAN_ROW -->"),
        "parser.md missing PARSER_STRICT_CLEAN_ROW block"
    );
    assert!(
        parser.contains("<!-- BEGIN: PARSER_PERFORMANCE_TABLE -->"),
        "parser.md missing PARSER_PERFORMANCE_TABLE block"
    );

    let quality = fs::read_to_string(status_dir.join("quality.md"))?;
    assert!(
        quality.contains("<!-- BEGIN: QUALITY_METRICS_BULLETS -->"),
        "quality.md missing QUALITY_METRICS_BULLETS block"
    );
    assert!(
        quality.contains("<!-- BEGIN: QUALITY_CRATE_TABLE -->"),
        "quality.md missing QUALITY_CRATE_TABLE block"
    );

    let dap = fs::read_to_string(status_dir.join("dap.md"))?;
    assert!(
        dap.contains("<!-- BEGIN: DAP_TEST_COUNTS -->"),
        "dap.md missing DAP_TEST_COUNTS block"
    );

    let workspace_md = fs::read_to_string(status_dir.join("workspace.md"))?;
    assert!(
        workspace_md.contains("<!-- BEGIN: WORKSPACE_STALE_RATE -->"),
        "workspace.md missing WORKSPACE_STALE_RATE block"
    );
    assert!(
        workspace_md.contains("<!-- BEGIN: WORKSPACE_SLO_TABLE -->"),
        "workspace.md missing WORKSPACE_SLO_TABLE block"
    );
    assert!(
        workspace_md.contains("<!-- BEGIN: WORKSPACE_MULTIROOT -->"),
        "workspace.md missing WORKSPACE_MULTIROOT block"
    );
    assert!(
        workspace_md.contains("<!-- BEGIN: WORKSPACE_FIXTURES -->"),
        "workspace.md missing WORKSPACE_FIXTURES block"
    );
    assert!(
        workspace_md.contains("<!-- BEGIN: WORKSPACE_METRICS_BULLETS -->"),
        "workspace.md missing WORKSPACE_METRICS_BULLETS block"
    );

    Ok(())
}

/// Parser status marker contract: every marker used by parser status generation
/// must appear exactly once as BEGIN and exactly once as END in parser.md.
#[test]
fn test_status_marker_parser_contract() -> Result<(), Box<dyn std::error::Error>> {
    let root = project_root();
    let parser_path = root.join("docs/project/status/parser.md");
    let parser = fs::read_to_string(&parser_path)?;
    let target_file = "docs/project/status/parser.md";
    let parser_markers = [
        "PARSER_TRACKING_TABLE",
        "PARSER_PERFORMANCE_TABLE",
        "PARSER_METRICS_BULLETS",
        "TOKEN_HEALTH_TABLE",
        "PARSER_NODEKIND_ROW",
        "PARSER_RELIABILITY_ROW",
        "PARSER_ERROR_DENSITY_ROW",
        "PARSER_RECOVERY_SALVAGE_ROW",
        "PARSER_STRICT_CLEAN_ROW",
    ];

    for marker in parser_markers {
        let begin = format!("<!-- BEGIN: {marker} -->");
        let end = format!("<!-- END: {marker} -->");
        assert_marker_count(&parser, target_file, marker, 1, "BEGIN", &begin);
        assert_marker_count(&parser, target_file, marker, 1, "END", &end);
    }

    Ok(())
}
