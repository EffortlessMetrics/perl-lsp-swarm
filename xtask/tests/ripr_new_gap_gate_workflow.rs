//! Contract tests for ready-for-review RIPR workflow routing.

use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::Value as JsonValue;
use serde_yaml_ng::Value;
use zip::{ZipWriter, write::SimpleFileOptions};

#[path = "support/workflow_bash.rs"]
mod workflow_bash;

use workflow_bash::bash_executable;

fn project_root() -> Result<PathBuf> {
    Ok(PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or_else(|| anyhow!("CARGO_MANIFEST_DIR has no parent"))?
        .to_path_buf())
}

#[test]
fn required_surface_runs_exact_checkpoint_controls() -> Result<()> {
    let source = fs::read_to_string(project_root()?.join("scripts/ci/required-merge-surface.sh"))?;
    let expected = r#"cargo test -p xtask --test ripr_new_gap_gate_workflow --locked -- --nocapture

# Same-run RIPR+ checkpoint runtime controls.
set -o pipefail
cargo test -p xtask --bin xtask --locked -- \
  --exact \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_binds_analysis_environment_and_external_cargo_inputs \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_binds_ignored_and_untracked_inputs \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_readback_refuses_wrong_written_bytes \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_rejects_external_input_and_cached_checkpoint \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_requires_repository_root_subject \
  tasks::ripr_evidence::tests::ripr_plus_checkpoint_binds_rendered_root_and_policy_spellings \
  tasks::ripr_evidence::tests::ripr_plus_checkpoint_refuses_input_mutation_during_analysis \
  tasks::ripr_evidence::tests::ripr_plus_checkpoint_rejects_changed_source_policy_tool_run_and_failed_producer \
  tasks::ripr_evidence::tests::ripr_plus_checkpoint_uses_two_sensor_calls_and_keeps_full_check_semantics \
  --test-threads=1 --color never | tee "$RUNNER_TEMP/ripr-plus-checkpoint-runtime.log"
grep -Eq '^test result: ok\. 9 passed; 0 failed; 0 ignored; 0 measured; [0-9]+ filtered out; finished in ' \
  "$RUNNER_TEMP/ripr-plus-checkpoint-runtime.log"
for test_name in \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_binds_analysis_environment_and_external_cargo_inputs \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_binds_ignored_and_untracked_inputs \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_readback_refuses_wrong_written_bytes \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_rejects_external_input_and_cached_checkpoint \
  tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_requires_repository_root_subject \
  tasks::ripr_evidence::tests::ripr_plus_checkpoint_binds_rendered_root_and_policy_spellings \
  tasks::ripr_evidence::tests::ripr_plus_checkpoint_refuses_input_mutation_during_analysis \
  tasks::ripr_evidence::tests::ripr_plus_checkpoint_rejects_changed_source_policy_tool_run_and_failed_producer \
  tasks::ripr_evidence::tests::ripr_plus_checkpoint_uses_two_sensor_calls_and_keeps_full_check_semantics; do
  grep -Fx "test $test_name ... ok" "$RUNNER_TEMP/ripr-plus-checkpoint-runtime.log"
done"#;
    let validate = |script: &str| -> Result<()> {
        let (_, group) = script.split_once(
            "# required merge surface command 18: ripr gap-gate workflow contract (required merge surface)\n",
        ).ok_or_else(|| anyhow!("required RIPR workflow-contract group is missing"))?;
        let (group, _) = group
            .split_once("# required merge surface command 19:")
            .ok_or_else(|| anyhow!("required RIPR workflow-contract boundary is missing"))?;
        let commands = group
            .lines()
            .filter(|line| !line.starts_with("_step_index="))
            .collect::<Vec<_>>()
            .join("\n");
        ensure!(
            commands.trim() == expected,
            "required RIPR group must preserve its original command and exact checkpoint runtime/liveness suffix"
        );
        Ok(())
    };
    validate(&source)?;

    for (old, new) in [
        ("cargo test -p xtask --test ripr_new_gap_gate_workflow --locked -- --nocapture", "true"),
        ("--bin xtask", "--lib"),
        ("  --exact \\\n", ""),
        ("set -o pipefail", "set +o pipefail"),
        ("9 passed;", "8 passed;"),
        ("grep -Fx", "true # grep -Fx"),
    ] {
        let changed = expected.replacen(old, new, 1);
        ensure!(changed != expected, "runtime mutation did not change {old}");
        ensure!(
            validate(&source.replacen(expected, &changed, 1)).is_err(),
            "accepted missing/changed checkpoint runtime control: {old}"
        );
    }

    for name in [
        "tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_binds_analysis_environment_and_external_cargo_inputs",
        "tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_binds_ignored_and_untracked_inputs",
        "tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_readback_refuses_wrong_written_bytes",
        "tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_rejects_external_input_and_cached_checkpoint",
        "tasks::ripr_evidence::checkpoint::tests::ripr_plus_checkpoint_requires_repository_root_subject",
        "tasks::ripr_evidence::tests::ripr_plus_checkpoint_binds_rendered_root_and_policy_spellings",
        "tasks::ripr_evidence::tests::ripr_plus_checkpoint_refuses_input_mutation_during_analysis",
        "tasks::ripr_evidence::tests::ripr_plus_checkpoint_rejects_changed_source_policy_tool_run_and_failed_producer",
        "tasks::ripr_evidence::tests::ripr_plus_checkpoint_uses_two_sensor_calls_and_keeps_full_check_semantics",
    ] {
        let selector = format!("  {name} \\\n");
        let changed = expected.replacen(&selector, "", 1);
        ensure!(changed != expected, "checkpoint selector was absent: {name}");
        ensure!(
            validate(&source.replacen(expected, &changed, 1)).is_err(),
            "accepted missing checkpoint selector: {name}"
        );

        // Change only the liveness list; the real runtime selector remains.
        let position =
            expected.rfind(name).ok_or_else(|| anyhow!("missing liveness owner {name}"))?;
        let mut changed = expected.to_owned();
        changed.replace_range(
            position..position + name.len(),
            "tasks::ripr_evidence::tests::missing_checkpoint_owner",
        );
        ensure!(
            validate(&source.replacen(expected, &changed, 1)).is_err(),
            "accepted changed checkpoint liveness owner: {name}"
        );
    }
    Ok(())
}

fn require_real_jq() -> Result<()> {
    let output = Command::new("jq")
        .arg("--version")
        .output()
        .context("checking for the real jq executable")?;
    if !output.status.success() {
        bail!("the RIPR workflow contract tests require a working jq executable");
    }
    Ok(())
}

fn active_run_command_offset(script: &str, command: &str) -> Option<usize> {
    let mut offset = 0;
    for line in script.split_inclusive('\n') {
        if line
            .trim()
            .strip_prefix(command)
            .is_some_and(|rest| rest.chars().next().is_none_or(char::is_whitespace))
        {
            return Some(offset);
        }
        offset += line.len();
    }
    None
}

fn evaluate_run_block() -> Result<String> {
    workflow_run_block("ripr", "Evaluate routed result")
}

fn evaluate_gh_token_binding() -> Result<String> {
    workflow_step_value("ripr", "Evaluate routed result")?
        .get("env")
        .and_then(|env| env.get("GH_TOKEN"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("Evaluate routed result GH_TOKEN binding is missing"))
}

fn retry_gh_token_binding() -> Result<String> {
    let root = project_root()?;
    let workflow = fs::read_to_string(root.join(".github/workflows/ripr-infra-retry.yml"))?;
    let yaml: Value = serde_yaml_ng::from_str(&workflow)?;
    yaml.get("jobs")
        .and_then(|jobs| jobs.get("retry-on-eviction"))
        .and_then(|job| job.get("steps"))
        .and_then(Value::as_sequence)
        .and_then(|steps| {
            steps.iter().find(|step| {
                step.get("name").and_then(Value::as_str)
                    == Some("Retry once when the gate classified the failure as infra-no-proof")
            })
        })
        .and_then(|step| step.get("env"))
        .and_then(|env| env.get("GH_TOKEN"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("retry workflow GH_TOKEN binding is missing"))
}

fn workflow_run_block(job_name: &str, step_name: &str) -> Result<String> {
    let root = project_root()?;
    let workflow = fs::read_to_string(root.join(".github/workflows/ripr.yml"))?;
    let yaml: Value = serde_yaml_ng::from_str(&workflow)?;
    yaml.get("jobs")
        .and_then(|jobs| jobs.get(job_name))
        .and_then(|job| job.get("steps"))
        .and_then(Value::as_sequence)
        .and_then(|steps| {
            steps.iter().find(|step| step.get("name").and_then(Value::as_str) == Some(step_name))
        })
        .and_then(|step| step.get("run"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("{job_name} {step_name} run block is missing"))
}

fn workflow_job_if(job_name: &str) -> Result<String> {
    let root = project_root()?;
    let workflow = fs::read_to_string(root.join(".github/workflows/ripr.yml"))?;
    let yaml: Value = serde_yaml_ng::from_str(&workflow)?;
    yaml.get("jobs")
        .and_then(|jobs| jobs.get(job_name))
        .and_then(|job| job.get("if"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("{job_name} if expression is missing"))
}

fn workflow_step_value(job_name: &str, step_name: &str) -> Result<Value> {
    let root = project_root()?;
    let workflow = fs::read_to_string(root.join(".github/workflows/ripr.yml"))?;
    let yaml: Value = serde_yaml_ng::from_str(&workflow)?;
    yaml.get("jobs")
        .and_then(|jobs| jobs.get(job_name))
        .and_then(|job| job.get("steps"))
        .and_then(Value::as_sequence)
        .and_then(|steps| {
            steps.iter().find(|step| step.get("name").and_then(Value::as_str) == Some(step_name))
        })
        .cloned()
        .ok_or_else(|| anyhow!("{job_name} step {step_name} is missing"))
}

fn require_single_canonical_container_installer(script: &str) -> Result<(), String> {
    let installers: Vec<_> = script
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("cargo install ripr"))
        .collect();
    let expected =
        r#"cargo install ripr --git "$RIPR_GIT_REPOSITORY" --rev "$RIPR_GIT_REV" --locked"#;
    if installers.len() != 1 || installers.first().copied() != Some(expected) {
        return Err(format!(
            "normal hosted producer must have exactly one canonical container RIPR installer; \
             found {installers:?}"
        ));
    }
    Ok(())
}

#[test]
fn container_installer_contract_rejects_extra_or_mismatched_installers()
-> Result<(), Box<dyn std::error::Error>> {
    let canonical =
        r#"cargo install ripr --git "$RIPR_GIT_REPOSITORY" --rev "$RIPR_GIT_REV" --locked"#;
    require_single_canonical_container_installer(canonical)?;

    for extra in [r#"cargo install ripr --version "0.9.0" --locked"#, "cargo install ripr"] {
        let script = format!("{canonical}\n{extra}");
        if require_single_canonical_container_installer(&script).is_ok() {
            return Err(format!("accepted invalid container installer fixture: {extra}").into());
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct GateRoute<'a> {
    router_target: &'a str,
    selfhosted_result: &'a str,
    github_result: &'a str,
    fallback_result: &'a str,
}

fn validated_fallback_decision(
    receipt_text: Option<&str>,
    summary_text: &str,
    expected_head: &str,
) -> Result<&'static str> {
    let receipt_text =
        receipt_text.ok_or_else(|| anyhow!("fallback quality-gate receipt is missing"))?;
    let receipt: JsonValue = serde_json::from_str(receipt_text)
        .context("fallback quality-gate receipt is not valid JSON")?;
    if receipt.get("schema_version").and_then(JsonValue::as_u64) != Some(1)
        || receipt.get("kind").and_then(JsonValue::as_str) != Some("quality_gate")
        || receipt.get("mode").and_then(JsonValue::as_str) != Some("enforce-new-ripr")
        || receipt.get("head").and_then(JsonValue::as_str) != Some(expected_head)
    {
        bail!("fallback quality-gate receipt is stale or has an invalid identity: {receipt}");
    }
    let decision = receipt
        .get("decision")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| anyhow!("fallback quality-gate receipt has no decision"))?;
    if !matches!(decision, "pass" | "fail") {
        bail!("fallback quality-gate receipt has an invalid decision: {decision}");
    }
    if !summary_text.contains(&format!("decision: {decision}"))
        || !summary_text.contains(&format!("head: {expected_head}"))
    {
        bail!("fallback quality-gate summary does not match its validated receipt");
    }
    Ok(if decision == "pass" { "success" } else { "failure" })
}

struct FallbackPathEvidence {
    output: std::process::Output,
    transcript: String,
    receipt: Option<String>,
    summary: String,
    head: String,
}

impl FallbackPathEvidence {
    fn decision(&self) -> Result<&'static str> {
        validated_fallback_decision(self.receipt.as_deref(), &self.summary, &self.head)
    }
}

#[test]
fn fallback_decision_rejects_missing_stale_and_invalid_artifacts() -> Result<()> {
    let head = "0123456789abcdef0123456789abcdef01234567";
    let valid_receipt = format!(
        "{{\"schema_version\":1,\"kind\":\"quality_gate\",\"mode\":\"enforce-new-ripr\",\"decision\":\"pass\",\"head\":\"{head}\"}}"
    );
    let valid_summary = format!("decision: pass\nhead: {head}\n");
    if validated_fallback_decision(Some(&valid_receipt), &valid_summary, head)? != "success" {
        bail!("a fresh valid fallback artifact must produce the success route result");
    }

    let stale_receipt = valid_receipt.replace(head, "stale-fallback-head");
    for (name, receipt) in
        [("missing", None), ("stale", Some(stale_receipt.as_str())), ("invalid", Some("not-json"))]
    {
        if validated_fallback_decision(receipt, &valid_summary, head).is_ok() {
            bail!("{name} fallback artifact must not determine a route result");
        }
    }
    Ok(())
}

impl<'a> GateRoute<'a> {
    fn github_failure() -> Self {
        Self {
            router_target: "github",
            selfhosted_result: "skipped",
            github_result: "failure",
            fallback_result: "skipped",
        }
    }

    fn github_cancelled() -> Self {
        Self {
            router_target: "github",
            selfhosted_result: "skipped",
            github_result: "cancelled",
            fallback_result: "skipped",
        }
    }
}

fn gate_lane_identity(route: GateRoute<'_>) -> (&'static str, &'static str) {
    if route.fallback_result == "failure" || route.fallback_result == "cancelled" {
        return ("ripr+ (Disk-Full Fallback)", "88001");
    }
    match route.router_target {
        "selfhosted" => ("ripr+ on Self-Hosted (rust-standard)", "53001"),
        "github" => ("ripr+ on GitHub Hosted", "97001"),
        _ => ("unknown", "0"),
    }
}

fn fallback_quality_gate_command(check: bool) -> String {
    let command = format!(
        "cargo xtask quality-gate --mode enforce-new-ripr --ripr-receipt target/receipts/quality/ripr-plus.json --ripr-pr-receipt target/ripr/pr/repo-exposure.json --review-receipt target/ripr/review/comments.json --ripr-base {FALLBACK_BASE} --ripr-head {FALLBACK_EVALUATED} --ripr-pr-head {FALLBACK_RAW_HEAD} --receipt target/receipts/quality/quality-gate-ripr.json --summary target/receipts/quality/quality-gate-ripr.md"
    );
    if check { format!("{command} --check") } else { command.to_owned() }
}

// Literal identities from the independently verified real-Git operand fixture.
// This existing receipt harness still uses controlled Git/Cargo/checkout shims.
const FALLBACK_BASE: &str = "022a38b47cf27baf086611017cc522b89ec1df2f";
const FALLBACK_RAW_HEAD: &str = "7db766bf1941a7faa960074e63ed5b204d7fe04b";
const FALLBACK_EVALUATED: &str = "b193a7840cf3e9df7c9883dff94d5bdc90cffbf3";

fn install_subject_guard(sandbox: &std::path::Path) -> Result<()> {
    let scripts = sandbox.join("scripts/ci");
    fs::create_dir_all(&scripts)?;
    fs::copy(
        project_root()?.join("scripts/ci/require-ripr-subject.sh"),
        scripts.join("require-ripr-subject.sh"),
    )?;
    Ok(())
}

fn subject_environment(command: &mut Command) -> &mut Command {
    command
        .env("GITHUB_EVENT_NAME", "pull_request")
        .env("RIPR_BASE_SHA", FALLBACK_BASE)
        .env("RIPR_EVENT_HEAD_SHA", FALLBACK_RAW_HEAD)
        .env("RIPR_EVALUATED_SHA", FALLBACK_EVALUATED)
        .env("PR_HEAD_SHA", FALLBACK_RAW_HEAD)
        .env("FAKE_BASE", FALLBACK_BASE)
        .env("FAKE_PR_HEAD_SHA", FALLBACK_RAW_HEAD)
        .env("FAKE_HEAD", FALLBACK_EVALUATED)
}

fn subject_git_shim() -> &'static str {
    r#"
git() {
  case "$*" in
    "cat-file -e $FAKE_BASE^{commit}"|"cat-file -e $FAKE_PR_HEAD_SHA^{commit}"|"cat-file -e $FAKE_HEAD^{commit}") ;;
    "rev-parse --verify $FAKE_BASE^{commit}") printf '%s\n' "$FAKE_BASE" ;;
    "rev-parse --verify $FAKE_PR_HEAD_SHA^{commit}") printf '%s\n' "$FAKE_PR_HEAD_SHA" ;;
    "rev-parse --verify $FAKE_HEAD^{commit}"|"rev-parse --verify HEAD^{commit}"|"rev-parse HEAD") printf '%s\n' "$FAKE_HEAD" ;;
    "cat-file commit $FAKE_HEAD") printf 'parent %s\nparent %s\n\nfixture integration\n' "$FAKE_BASE" "$FAKE_PR_HEAD_SHA" ;;
    "merge-base --is-ancestor $FAKE_BASE $FAKE_BASE") ;;
    *) return 1 ;;
  esac
}
export -f git
"#
}

fn run_gate_with_fake_gh(
    log: Option<&str>,
    lookup_failures: u32,
    fetch_failures: u32,
    route: GateRoute<'_>,
) -> Result<(std::process::Output, String, Option<String>)> {
    run_gate_with_fake_gh_logs(
        log,
        "##[error]The runner has received a shutdown signal.\n",
        lookup_failures,
        fetch_failures,
        route,
        GhApiControl::Valid,
        Some("gate-token"),
        0,
        30,
        "",
        "",
    )
}

/// Model the production failure shape: a request that fails fast, so the
/// attempt schedule rather than the deadline decides how long the gate waits
/// for a freshly evicted lane's log (#14774).
fn run_gate_with_fast_failing_requests(
    log: Option<&str>,
    lookup_failures: u32,
    fetch_failures: u32,
    route: GateRoute<'_>,
) -> Result<(std::process::Output, String, Option<String>)> {
    run_gate_with_fake_gh_logs(
        log,
        "##[error]The runner has received a shutdown signal.\n",
        lookup_failures,
        fetch_failures,
        route,
        GhApiControl::Valid,
        Some("gate-token"),
        0,
        2,
        "",
        "",
    )
}

fn run_gate_after_delayed_setup(
    log: Option<&str>,
    route: GateRoute<'_>,
    initial_now: u64,
) -> Result<(std::process::Output, String, Option<String>)> {
    run_gate_with_fake_gh_logs(
        log,
        "##[error]The runner has received a shutdown signal.\n",
        0,
        0,
        route,
        GhApiControl::Valid,
        Some("gate-token"),
        initial_now,
        30,
        "",
        "",
    )
}

#[derive(Clone, Copy)]
enum GhApiControl {
    Valid,
    WrongRepository,
    WrongRun,
    WrongLogJob,
    MissingToken,
}

fn run_gate_with_fake_gh_logs(
    log: Option<&str>,
    partial_log: &str,
    lookup_failures: u32,
    fetch_failures: u32,
    route: GateRoute<'_>,
    api_control: GhApiControl,
    token: Option<&str>,
    initial_now: u64,
    request_seconds: u64,
    // #16431: canned bodies for the lane job's annotation and steps-state
    // endpoints. Empty means the endpoint fails, which is the shape of every
    // scenario that predates the API-evidence fallback.
    api_annotations: &str,
    api_steps: &str,
) -> Result<(std::process::Output, String, Option<String>)> {
    let root = project_root()?;
    let sandbox = tempfile::tempdir().context("creating gate workflow sandbox")?;
    let classifier_dir = sandbox.path().join("scripts/ci");
    fs::create_dir_all(&classifier_dir)?;
    fs::copy(
        root.join("scripts/ci/classify-ripr-lane-termination"),
        classifier_dir.join("classify-ripr-lane-termination"),
    )?;
    let summary = sandbox.path().join("summary.md");
    let lookup_calls = sandbox.path().join("job-lookup-calls");
    let fetch_calls = sandbox.path().join("log-fetch-calls");
    let fetch_urls = sandbox.path().join("log-fetch-urls");
    let timeout_calls = sandbox.path().join("gh-timeout-calls");
    let elapsed_seconds = sandbox.path().join("elapsed-seconds");
    let jobs_response = sandbox.path().join("jobs.json");
    let classification = sandbox.path().join("ripr-gate-classification.env");
    require_real_jq()?;
    if evaluate_gh_token_binding()? != "${{ github.token }}" {
        bail!("Evaluate routed result must bind GH_TOKEN to github.token");
    }
    let mut run = evaluate_run_block()?;
    match api_control {
        GhApiControl::Valid | GhApiControl::MissingToken => {}
        GhApiControl::WrongRepository => {
            run = run.replace("repos/${GITHUB_REPOSITORY}/", "repos/Other/repository/");
        }
        GhApiControl::WrongRun => {
            run = run.replace(
                "actions/runs/${GITHUB_RUN_ID}/attempts/${GITHUB_RUN_ATTEMPT}/jobs",
                "actions/runs/9999/attempts/${GITHUB_RUN_ATTEMPT}/jobs",
            );
        }
        GhApiControl::WrongLogJob => {
            run = run.replace("actions/jobs/${lane_job_id}/logs", "actions/jobs/99999/logs");
        }
    }
    let (job_name, job_id) = gate_lane_identity(route);
    let fake = r#"
date() {
  [ "$1" = "+%s" ] || return 1
  printf '%s\n' "$FAKE_NOW"
}
sleep() {
  local delay="$1"
  local remaining=$((RIPR_GATE_DEADLINE_EPOCH - FAKE_NOW))
  if [ "$remaining" -le 0 ] || [ "$delay" -gt "$remaining" ]; then
    FAKE_NOW="$RIPR_GATE_DEADLINE_EPOCH"
    printf '%s\n' "$FAKE_NOW" > "$FAKE_ELAPSED_SECONDS"
    return 124
  fi
  FAKE_NOW=$((FAKE_NOW + delay))
  printf '%s\n' "$FAKE_NOW" > "$FAKE_ELAPSED_SECONDS"
}
timeout() {
  printf 'timeout %s\n' "$*" >> "$FAKE_TIMEOUT_CALLS"
  [ "$1" = "--signal=TERM" ] || return 125
  [ "$2" = "--kill-after=5s" ] || return 125
  [[ "$3" =~ ^[0-9]+s$ ]] || return 125
  local request_timeout="${3%s}"
  local remaining=$((RIPR_GATE_DEADLINE_EPOCH - FAKE_NOW))
  if [ "$remaining" -le 0 ]; then
    return 124
  fi
  if [ "$request_timeout" -gt "$remaining" ]; then
    request_timeout="$remaining"
  fi
  if [ "${FAKE_REQUEST_SECONDS:-30}" -gt "$request_timeout" ]; then
    FAKE_NOW=$((FAKE_NOW + request_timeout))
    printf '%s\n' "$FAKE_NOW" > "$FAKE_ELAPSED_SECONDS"
    return 124
  fi
  FAKE_NOW=$((FAKE_NOW + FAKE_REQUEST_SECONDS))
  printf '%s\n' "$FAKE_NOW" > "$FAKE_ELAPSED_SECONDS"
  shift 3
  "$@"
}
gh() {
  [ "$1" = "api" ] || return 1
  [ -n "${GH_TOKEN:-}" ] || return 1
  [ "$GH_TOKEN" = "${GITHUB_TOKEN:-}" ] || return 1
  shift
  local url="$1"
  shift
  local jq_selector=""
  while [ "$#" -gt 0 ]; do
    if [ "$1" = "--jq" ]; then
      jq_selector="$2"
      shift 2
    else
      shift
    fi
  done
  local expected_jobs_url="repos/${FAKE_REPOSITORY}/actions/runs/${FAKE_RUN_ID}/attempts/1/jobs?per_page=100"
  local expected_log_url="repos/${FAKE_REPOSITORY}/actions/jobs/${FAKE_JOB_ID}/logs"
  local expected_annotations_url="repos/${FAKE_REPOSITORY}/check-runs/${FAKE_JOB_ID}/annotations"
  case "$url" in
    "$expected_jobs_url")
      local count=0
      if [ -f "$FAKE_LOOKUP_CALLS" ]; then count=$(cat "$FAKE_LOOKUP_CALLS"); fi
      printf '%s' "$((count + 1))" > "$FAKE_LOOKUP_CALLS"
      if [ "$count" -lt "$FAKE_LOOKUP_FAILURES" ]; then return 1; fi
      case "$jq_selector" in
        ".jobs[] | select(.name == \"$FAKE_JOB_NAME\") | .id")
          ;;
        *"conclusion: .conclusion"*)
          # #16431: the steps-state fetch projects the lane job (stale job
          # first again, so a wrong-job projection stays observable through
          # the real selector and the real classifier).
          if [ -z "$FAKE_STEPS_JSON" ]; then
            printf 'no steps fixture\n' >&2
            return 1
          fi
          printf '%s\n' "$FAKE_STEPS_JSON" > "$FAKE_JOBS_RESPONSE"
          jq "$jq_selector" "$FAKE_JOBS_RESPONSE"
          return $?
          ;;
        *)
          printf 'unexpected job selector: %s\n' "$jq_selector" >&2
          return 1
          ;;
      esac
      # A stale job appears first in the response. Let the real jq executable
      # evaluate the workflow's selector against this JSON; a canned ID or
      # discarded response would make the wrong-job negative control vacuous.
      printf '{"jobs":[{"name":"ripr+ stale job","id":11111},{"name":"%s","id":%s}]}\n' "$FAKE_JOB_NAME" "$FAKE_JOB_ID" > "$FAKE_JOBS_RESPONSE"
      jq -r "$jq_selector" "$FAKE_JOBS_RESPONSE"
      return $?
      ;;
    "$expected_annotations_url")
      # #16431: the check-run annotations endpoint; the check-run id of an
      # Actions job equals its job id (verified against the #16431 runs).
      if [ -z "$FAKE_ANNOTATIONS_JSON" ]; then
        printf 'no annotation fixture\n' >&2
        return 1
      fi
      printf '%s\n' "$FAKE_ANNOTATIONS_JSON"
      return 0
      ;;
    "$expected_log_url")
      local requested_job_id="${url%/logs}"
      requested_job_id="${requested_job_id##*/}"
      printf '%s\n' "$requested_job_id" >> "$FAKE_FETCH_URLS"
      if [ "$requested_job_id" != "$FAKE_JOB_ID" ]; then
        # A stale or hard-coded job ID must not look like the selected lane's
        # teardown log. Returning a genuine gap makes wrong-job selection
        # observable through the real classifier.
        printf '%s' 'quality gate failed; see receipt from stale job\n'
        return 0
      fi
      local count=0
      if [ -f "$FAKE_FETCH_CALLS" ]; then count=$(cat "$FAKE_FETCH_CALLS"); fi
      printf '%s' "$((count + 1))" > "$FAKE_FETCH_CALLS"
      if [ "$count" -lt "$FAKE_FETCH_FAILURES" ] || [ "$FAKE_FETCH" = "fail" ]; then
        printf '%s' "$FAKE_PARTIAL_LOG"
        return 1
      fi
      printf '%s' "$FAKE_LOG"
      return
      ;;
    *)
      printf 'unexpected gh API URL: %s\n' "$url" >&2
      return 1
      ;;
  esac
  return 1
}
"#;
    let script = format!("{fake}\nFAKE_NOW={initial_now}\n{run}");
    let mut child = Command::new(bash_executable())
        .args(["--noprofile", "--norc", "-s"])
        .current_dir(sandbox.path())
        .env("ROUTE_RESULT", "success")
        .env("ROUTER_TARGET", route.router_target)
        .env("ROUTER_REASON", "test")
        .env("SELFHOSTED_RESULT", route.selfhosted_result)
        .env("GITHUB_RESULT", route.github_result)
        .env("FALLBACK_RESULT", route.fallback_result)
        .env("GITHUB_REPOSITORY", "EffortlessMetrics/perl-lsp-swarm")
        .env("GITHUB_RUN_ID", "4242")
        .env("GITHUB_RUN_ATTEMPT", "1")
        .env("GITHUB_SHA", "0123456789abcdef0123456789abcdef01234567")
        .env("GITHUB_TOKEN", "gate-token")
        .env("GH_TOKEN", token.unwrap_or(""))
        .env("GITHUB_STEP_SUMMARY", &summary)
        .env("FAKE_FETCH", if log.is_some() { "success" } else { "fail" })
        .env("FAKE_LOOKUP_FAILURES", lookup_failures.to_string())
        .env("FAKE_FETCH_FAILURES", fetch_failures.to_string())
        .env("FAKE_LOG", log.unwrap_or(""))
        .env("FAKE_PARTIAL_LOG", partial_log)
        .env("FAKE_LOOKUP_CALLS", &lookup_calls)
        .env("FAKE_FETCH_CALLS", &fetch_calls)
        .env("FAKE_FETCH_URLS", &fetch_urls)
        .env("FAKE_TIMEOUT_CALLS", &timeout_calls)
        .env("FAKE_ELAPSED_SECONDS", &elapsed_seconds)
        .env("FAKE_REQUEST_SECONDS", request_seconds.to_string())
        .env("RIPR_GATE_DEADLINE_EPOCH", "240")
        .env("RIPR_GATE_FINALIZATION_RESERVE_SECONDS", "60")
        .env("FAKE_JOBS_RESPONSE", &jobs_response)
        .env("FAKE_ANNOTATIONS_JSON", api_annotations)
        .env("FAKE_STEPS_JSON", api_steps)
        .env("FAKE_REPOSITORY", "EffortlessMetrics/perl-lsp-swarm")
        .env("FAKE_RUN_ID", "4242")
        .env("FAKE_JOB_NAME", job_name)
        .env("FAKE_JOB_ID", job_id)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("executing the real ripr gate run block")?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("bash stdin is unavailable"))?
        .write_all(script.as_bytes())?;
    let output = child.wait_with_output().context("waiting for the real ripr gate run block")?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let lookup_text = match fs::read_to_string(&lookup_calls) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("reading fake job lookup count"),
    };
    let fetch_text = match fs::read_to_string(&fetch_calls) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("reading fake log fetch count"),
    };
    let fetch_urls_text = match fs::read_to_string(&fetch_urls) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("reading fake log fetch URLs"),
    };
    let timeout_text = match fs::read_to_string(&timeout_calls) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("reading fake gh timeout calls"),
    };
    let elapsed_text = match fs::read_to_string(&elapsed_seconds) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("reading fake elapsed-time oracle"),
    };
    let classification_text = match fs::read_to_string(&classification) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    Ok((
        output,
        format!(
            "{combined}\nlookup={lookup_text:?}\nfetch={fetch_text:?}\nfetch_urls={fetch_urls_text:?}\ntimeouts={timeout_text:?}\nelapsed={elapsed_text:?}"
        ),
        classification_text,
    ))
}

fn runner_response(fixture: &str) -> Result<&'static str> {
    match fixture {
        // A live rust-standard pool: one busy member and one idle member.
        // Busy state is irrelevant to routing -- GitHub queues within the
        // capability pool -- so both count as capacity.
        "ready" => Ok(
            r#"{"runners":[{"id":53001,"name":"rust-standard-busy","status":"online","busy":true,"labels":[{"name":"EM-CI"},{"name":"Rust-Standard"},{"name":"trusted-pr"}]},{"id":43001,"name":"rust-standard-idle","status":"online","busy":false,"labels":[{"name":"em-ci"},{"name":"rust-standard"},{"name":"trusted-pr"}]},{"id":53003,"name":"wrong-capability","status":"online","busy":false,"labels":[{"name":"em-ci"},{"name":"rust-light"},{"name":"trusted-pr"}]},{"id":53004,"name":"rust-standard-offline","status":"offline","busy":false,"labels":[{"name":"em-ci"},{"name":"rust-standard"},{"name":"trusted-pr"}]}]}"#,
        ),
        "busy-only" => Ok(
            r#"{"runners":[{"id":53001,"name":"rust-standard-busy","status":"online","busy":true,"labels":[{"name":"em-ci"},{"name":"rust-standard"},{"name":"trusted-pr"}]}]}"#,
        ),
        "missing-label-only" => Ok(
            r#"{"runners":[{"id":53003,"name":"wrong-capability","status":"online","busy":false,"labels":[{"name":"em-ci"},{"name":"rust-light"}]}]}"#,
        ),
        "empty" => Ok(r#"{"runners":[]}"#),
        _ => bail!("unknown runner fixture: {fixture}"),
    }
}

fn artifact_response_with_id(fixture: &str, artifact_id: &str) -> String {
    match fixture {
        "missing" => {
            r#"{"total_count":1,"artifacts":[{"id":99000,"name":"ripr-pr-evidence"}]}"#.to_owned()
        }
        _ => format!(
            r#"{{"total_count":2,"artifacts":[{{"id":99000,"name":"ripr-pr-evidence"}},{{"id":{artifact_id},"name":"ripr-gate-classification"}}]}}"#
        ),
    }
}

fn run_router_case(
    event: &str,
    is_fork_pr: &str,
    gh_token: &str,
    runner_fixture: &str,
    curl_status: &str,
) -> Result<(std::process::Output, String)> {
    let sandbox = tempfile::tempdir().context("creating router sandbox")?;
    let output_file = sandbox.path().join("router-output");
    let summary = sandbox.path().join("summary.md");
    let curl_request = sandbox.path().join("curl-request");
    let run = workflow_run_block("route-ripr", "Decide target runner")?;
    let runner_json = runner_response(runner_fixture)?;
    require_real_jq()?;
    let fake = r#"
curl() {
  touch "$FAKE_CURL_REQUEST" || return 1
  local output=""
  local status_format=""
  local endpoint=""
  local accept=""
  local authorization=""
  local api_version=""
  while [ "$#" -gt 0 ]; do
    case "$1" in
      -sS) shift ;;
      -w) status_format="$2"; shift 2 ;;
      -o) output="$2"; shift 2 ;;
      -H)
        case "$2" in
          Accept:*) accept="$2" ;;
          Authorization:*) authorization="$2" ;;
          X-GitHub-Api-Version:*) api_version="$2" ;;
          *) printf 'unexpected curl header: %s\n' "$2" >&2; return 1 ;;
        esac
        shift 2
        ;;
      https://*) endpoint="$1"; shift ;;
      *) printf 'unexpected curl argument: %s\n' "$1" >&2; return 1 ;;
    esac
  done
  [ "$status_format" = "%{http_code}" ] || return 1
  [ "$output" != "" ] || return 1
  [ "$endpoint" = "https://api.github.com/orgs/$ORG/actions/runners?per_page=100" ] || {
    printf 'unexpected curl endpoint: %s\n' "$endpoint" >&2
    return 1
  }
  [ "$accept" = "Accept: application/vnd.github+json" ] || return 1
  [ "$authorization" = "Authorization: Bearer $GH_TOKEN" ] || return 1
  [ -n "$GH_TOKEN" ] || return 1
  [ "$api_version" = "X-GitHub-Api-Version: 2022-11-28" ] || return 1
  printf 'endpoint=%s\naccept=%s\nauthorization=%s\napi_version=%s\noutput=%s\n' \
    "$endpoint" "$accept" "$authorization" "$api_version" "$output" > "$FAKE_CURL_REQUEST"
  printf '%s\n' "$FAKE_RUNNERS_JSON" > "$output"
  printf '%s' "$FAKE_CURL_STATUS"
}
"#;
    let script = format!("{fake}\n{run}");
    let mut child = Command::new(bash_executable())
        .args(["--noprofile", "--norc", "-s"])
        .current_dir(sandbox.path())
        .env("GITHUB_EVENT_NAME", event)
        .env("IS_FORK_PR", is_fork_pr)
        .env("PR_AUTHOR_LOGIN", "human")
        .env("PR_AUTHOR_TYPE", "User")
        .env("GH_TOKEN", gh_token)
        .env("ORG", "EffortlessMetrics")
        .env("FAKE_RUNNER_FIXTURE", runner_fixture)
        .env("FAKE_RUNNERS_JSON", runner_json)
        .env("FAKE_CURL_STATUS", curl_status)
        .env("FAKE_CURL_REQUEST", &curl_request)
        .env("RIPR_ROUTER_PROBE_SECONDS", "0")
        .env("GITHUB_OUTPUT", &output_file)
        .env("GITHUB_STEP_SUMMARY", &summary)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("executing the real ripr router run block")?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("router bash stdin is unavailable"))?
        .write_all(script.as_bytes())?;
    let output = child.wait_with_output().context("waiting for router run block")?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let route_output = fs::read_to_string(&output_file)
        .with_context(|| format!("reading router output {}", output_file.display()))?;
    let curl_request_text = if event == "merge_group" {
        ensure!(!curl_request.exists(), "native route queried runner discovery");
        String::new()
    } else {
        fs::read_to_string(&curl_request)
            .with_context(|| format!("reading fake curl request {}", curl_request.display()))?
    };
    Ok((output, format!("{combined}\n{route_output}\n{curl_request_text}")))
}

#[test]
fn native_router_uses_hosted_without_runner_discovery() -> Result<()> {
    let (route, output) = run_router_case("merge_group", "false", "runner-token", "ready", "200")?;
    ensure!(route.status.success(), "native router failed: {output}");
    for expected in ["target=github", "reason=native_group_github_hosted", "fallback_allowed=true"]
    {
        ensure!(output.lines().any(|line| line == expected), "missing {expected}: {output}");
    }
    Ok(())
}

fn run_preflight_case(
    image_present: bool,
    disk_guard_fails: bool,
) -> Result<(std::process::Output, String)> {
    let sandbox = tempfile::tempdir().context("creating preflight sandbox")?;
    let output_file = sandbox.path().join("preflight-output");
    let summary = sandbox.path().join("summary.md");
    let scratch = sandbox.path().join("scratch");
    let cache = sandbox.path().join("cache");
    fs::create_dir_all(&scratch)?;
    fs::create_dir_all(&cache)?;
    let run = workflow_run_block("ripr-selfhosted", "Preflight disk")?;
    let fake = r#"
docker() {
  if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then
    [ "$FAKE_IMAGE_PRESENT" = "true" ]
  else
    return 0
  fi
}
ci-disk-guard() {
  [ "$FAKE_DISK_GUARD" = "fail" ] && return 1
  return 0
}
"#;
    let script = format!("{fake}\n{run}");
    let mut child = Command::new(bash_executable())
        .args(["--noprofile", "--norc", "-s"])
        .current_dir(sandbox.path())
        .env("FAKE_IMAGE_PRESENT", image_present.to_string())
        .env("FAKE_DISK_GUARD", if disk_guard_fails { "fail" } else { "pass" })
        .env("SCCACHE_DIR", cache.join("sccache"))
        .env("TMPDIR", scratch.join("tmp"))
        .env("CARGO_TARGET_DIR", scratch.join("target"))
        .env("CARGO_HOME", cache.join("cargo-home"))
        // The real preflight run block ends with `mkdir -p ... "$RIPR_CACHE_DIR"`
        // under `set -u` (ripr.yml), so the sandbox must provide it (#17182).
        .env("RIPR_CACHE_DIR", cache.join("ripr"))
        .env("GITHUB_OUTPUT", &output_file)
        .env("GITHUB_STEP_SUMMARY", &summary)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("executing the real ripr preflight run block")?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("preflight bash stdin is unavailable"))?
        .write_all(script.as_bytes())?;
    let output = child.wait_with_output().context("waiting for preflight run block")?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let preflight_output = fs::read_to_string(&output_file)
        .with_context(|| format!("reading preflight output {}", output_file.display()))?;
    Ok((output, format!("{combined}\n{preflight_output}")))
}

fn run_fallback_condition(
    router_target: &str,
    selfhosted_result: &str,
    selfhosted_preflight_ok: &str,
) -> Result<(std::process::Output, String)> {
    let sandbox = tempfile::tempdir().context("creating fallback-condition sandbox")?;
    let summary = sandbox.path().join("summary.md");
    let condition = workflow_job_if("ripr-fallback")?
        .replace("always()", "true")
        .replace("needs.route-ripr.result", "\"$ROUTE_RESULT\"")
        .replace("needs.route-ripr.outputs.target", "\"$ROUTER_TARGET\"")
        .replace("needs.ripr-selfhosted.result", "\"$SELFHOSTED_RESULT\"")
        .replace("needs.ripr-selfhosted.outputs.preflight_ok", "\"$SELFHOSTED_PREFLIGHT_OK\"");
    let run = workflow_run_block("ripr-fallback", "Annotate failover reason")?
        .replace("${{ needs.route-ripr.outputs.target }}", router_target);
    let script = format!(
        "if [[ {condition} ]]; then\n  fallback_started=true\n{run}\nelse\n  fallback_started=false\nfi\necho \"fallback_started=$fallback_started\""
    );
    let mut child = Command::new(bash_executable())
        .args(["--noprofile", "--norc", "-s"])
        .current_dir(sandbox.path())
        .env("ROUTE_RESULT", "success")
        .env("ROUTER_TARGET", router_target)
        .env("SELFHOSTED_RESULT", selfhosted_result)
        .env("SELFHOSTED_PREFLIGHT_OK", selfhosted_preflight_ok)
        .env("GITHUB_STEP_SUMMARY", &summary)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("executing the real ripr fallback condition and first step")?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("fallback condition bash stdin is unavailable"))?
        .write_all(script.as_bytes())?;
    let output = child.wait_with_output().context("waiting for fallback condition")?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let summary_text = match fs::read_to_string(&summary) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).context("reading fallback summary"),
    };
    Ok((output, format!("{combined}\n{summary_text}")))
}

fn run_fallback_path(quality_gate_fails: bool) -> Result<FallbackPathEvidence> {
    // The checkout, Cargo, ripr, and quality-gate commands remain controlled
    // shims, but the result is accepted only after the quality-gate artifact and
    // summary have been validated for identity, schema, and decision.
    let root = project_root()?;
    let workflow = fs::read_to_string(root.join(".github/workflows/ripr.yml"))?;
    let yaml: Value = serde_yaml_ng::from_str(&workflow)?;
    let steps = yaml
        .get("jobs")
        .and_then(|jobs| jobs.get("ripr-fallback"))
        .and_then(|job| job.get("steps"))
        .and_then(Value::as_sequence)
        .ok_or_else(|| anyhow!("ripr-fallback steps are missing"))?;
    let step_names = steps
        .iter()
        .filter_map(|step| step.get("name").and_then(Value::as_str))
        .collect::<Vec<_>>();
    let checkout_index = step_names
        .iter()
        .position(|name| *name == "Checkout")
        .ok_or_else(|| anyhow!("ripr-fallback checkout step is missing"))?;
    let subject_index = step_names
        .iter()
        .position(|name| *name == "Require immutable RIPR subject")
        .ok_or_else(|| anyhow!("ripr-fallback subject guard is missing"))?;
    let evidence_index = step_names
        .iter()
        .position(|name| *name == "Generate PR evidence")
        .ok_or_else(|| anyhow!("ripr-fallback evidence step is missing"))?;
    let quality_index = step_names
        .iter()
        .position(|name| *name == "Enforce new RIPR gap quality gate")
        .ok_or_else(|| anyhow!("ripr-fallback quality-gate step is missing"))?;
    if checkout_index >= subject_index
        || subject_index >= evidence_index
        || evidence_index >= quality_index
    {
        bail!(
            "ripr-fallback must checkout and guard its subject before evidence and quality-gate steps"
        );
    }

    let checkout = workflow_step_value("ripr-fallback", "Checkout")?;
    if checkout.get("uses").and_then(Value::as_str)
        != Some("actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1")
        || checkout.get("with").and_then(|with| with.get("fetch-depth")).and_then(Value::as_i64)
            != Some(0)
    {
        bail!("ripr-fallback checkout must use the pinned action with fetch-depth: 0");
    }

    let upload = workflow_step_value("ripr-fallback", "Upload ripr PR evidence")?;
    let upload_paths = upload
        .get("with")
        .and_then(|with| with.get("path"))
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("ripr-fallback evidence upload paths are missing"))?;
    for path in [
        "target/ripr/pr/**",
        "target/ripr/review/**",
        "target/receipts/quality/ripr-plus.json",
        "target/receipts/quality/quality-gate-ripr.json",
    ] {
        if !upload_paths.contains(path) {
            bail!("ripr-fallback upload must include {path}");
        }
    }

    let sandbox = tempfile::tempdir().context("creating fallback path sandbox")?;
    install_subject_guard(sandbox.path())?;
    let calls = sandbox.path().join("fallback-calls");
    let checkout_marker = sandbox.path().join("checkout-marker");
    let summary = sandbox.path().join("summary.md");
    let quality_receipt = sandbox.path().join("target/receipts/quality/quality-gate-ripr.json");
    let quality_summary = sandbox.path().join("target/receipts/quality/quality-gate-ripr.md");
    let freshness_handoff = sandbox.path().join("ripr-freshness");
    let freshness_token = "fallback-test/1/producer";
    fs::create_dir_all(&freshness_handoff)?;
    fs::write(freshness_handoff.join("clear-succeeded"), format!("{freshness_token}\n"))?;
    let annotation = workflow_run_block("ripr-fallback", "Annotate failover reason")?
        .replace("${{ needs.route-ripr.outputs.target }}", "selfhosted");
    let executable_steps = [
        "Require immutable RIPR subject",
        "Toolchain (rust-toolchain.toml pins 1.100.0)",
        "Install ripr",
        "Run ripr doctor",
        "Generate PR evidence",
        "Generate repo-wide RIPR+ baseline receipt",
        "Record exact RIPR badge producer",
        "Generate review guidance",
        "Generate impacted evidence",
        "Generate PR evidence summary",
        "Generate warning annotations",
        "Validate PR evidence contracts",
        "Validate advisory review guidance",
        "Enforce new RIPR gap quality gate",
        "Append PR evidence summary",
    ];
    let mut script = String::from(
        r#"set -euo pipefail
checkout_action() {
  printf 'uses=%s fetch-depth=%s\n' "$FAKE_CHECKOUT_USES" "$FAKE_CHECKOUT_DEPTH" > "$FAKE_CHECKOUT_MARKER"
  mkdir -p checkout
}
rustc() {
  printf 'rustc %s\n' "$*" >> "$FAKE_CALLS"
}
ripr() {
  printf 'ripr %s\n' "$*" >> "$FAKE_CALLS"
}
sudo() {
  # #18428: the fallback guidance step wraps its subject pass in
  # `sudo -n systemd-run --scope ... -- cargo xtask ...`. The sandbox has no
  # systemd manager and the wrapped command must still hit the cargo shim
  # below, so unwrap exactly this shape and execute the wrapped command;
  # any other sudo use fails closed.
  [ "${1:-}" = "-n" ] || return 1
  shift
  [ "${1:-}" = "systemd-run" ] || return 1
  shift
  while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do shift; done
  [ "$#" -gt 0 ] || return 1
  shift
  "$@"
}
    cargo() {
      printf 'cargo %s\n' "$*" >> "$FAKE_CALLS"
      [ "$1" = "xtask" ] || return 0
      case "$2" in
        ripr-pr)
          [ "$#" -eq 8 ] || [ "$#" -eq 9 ] || return 1
          [ "$3" = "--base" ] && [ "$4" = "$FAKE_BASE" ] || return 1
          [ "$5" = "--head" ] && [ "$6" = "$FAKE_HEAD" ] || return 1
          [ "$7" = "--pr-head" ] && [ "$8" = "$FAKE_PR_HEAD_SHA" ] || return 1
          if [ "$#" -eq 9 ]; then [ "$9" = "--check" ] || return 1; fi
          ;;
        ripr-plus)
          [ "$3" = "--receipt" ] && [ "$4" = "target/receipts/quality/ripr-plus.json" ] || return 1
          if [ "$#" -eq 6 ]; then
            [ "$5" = "--checkpoint" ] || [ "$5" = "--check-generated" ] || return 1
            [ "$6" = "$RIPR_FRESHNESS_HANDOFF/ripr-plus-checkpoint.json" ] || return 1
          elif [ "$#" -eq 7 ]; then
            [ "$5" = "--check" ] && [ "$6" = "--checkpoint" ] || return 1
            [ "$7" = "$RIPR_FRESHNESS_HANDOFF/ripr-plus-checkpoint.json" ] || return 1
          else
            return 1
          fi
          ;;
        ripr-review-comments)
          [ "$3" = "--base" ] && [ "$4" = "$FAKE_BASE" ] || return 1
          [ "$5" = "--head" ] && [ "$6" = "$FAKE_HEAD" ] || return 1
          [ "$7" = "--pr-head" ] && [ "$8" = "$FAKE_PR_HEAD_SHA" ] || return 1
          if [ "$#" -eq 10 ]; then
            [ "$9" = "--timeout-seconds" ] && [ "${10}" = "3600" ] || return 1
          elif [ "$#" -eq 9 ]; then
            [ "$9" = "--check" ] || return 1
          else
            return 1
          fi
          ;;
    impacted-evidence)
      ;;
    ripr-pr-summary)
      mkdir -p target/ripr/pr
      printf 'fallback PR evidence summary\n' > target/ripr/pr/summary.md
      ;;
    ripr-annotations)
      mkdir -p target/ripr/review
      printf 'fallback warning annotation\n' > target/ripr/review/annotations.txt
      ;;
        quality-gate)
          [ "$3" = "--mode" ] && [ "$4" = "enforce-new-ripr" ] || return 1
          [ "$5" = "--ripr-receipt" ] && [ "$6" = "target/receipts/quality/ripr-plus.json" ] || return 1
          [ "$7" = "--ripr-pr-receipt" ] && [ "$8" = "target/ripr/pr/repo-exposure.json" ] || return 1
          [ "$9" = "--review-receipt" ] && [ "${10}" = "target/ripr/review/comments.json" ] || return 1
          [ "${11}" = "--ripr-base" ] && [ "${12}" = "$FAKE_BASE" ] || return 1
          [ "${13}" = "--ripr-head" ] && [ "${14}" = "$FAKE_HEAD" ] || return 1
          [ "${15}" = "--ripr-pr-head" ] && [ "${16}" = "$FAKE_PR_HEAD_SHA" ] || return 1
          [ "${17}" = "--receipt" ] && [ "${18}" = "target/receipts/quality/quality-gate-ripr.json" ] || return 1
          [ "${19}" = "--summary" ] && [ "${20}" = "target/receipts/quality/quality-gate-ripr.md" ] || return 1
          if [ "$#" -eq 21 ]; then [ "${21}" = "--check" ] || return 1; elif [ "$#" -ne 20 ]; then return 1; fi
          mkdir -p target/receipts/quality
          decision=pass
          if [ "${FAKE_QUALITY_GATE:-pass}" = "fail" ]; then decision=fail; fi
          if [ "$#" -eq 20 ]; then
            printf '{"schema_version":1,"kind":"quality_gate","mode":"enforce-new-ripr","decision":"%s","head":"%s"}\n' "$decision" "$FAKE_HEAD" > target/receipts/quality/quality-gate-ripr.json
            printf 'decision: %s\nhead: %s\n' "$decision" "$FAKE_HEAD" > target/receipts/quality/quality-gate-ripr.md
          else
            [ -f target/receipts/quality/quality-gate-ripr.json ] || return 1
          fi
          if [ "$decision" = "fail" ]; then
            return 1
          fi
      ;;
  esac
}
"#,
    );
    script.push_str(subject_git_shim());
    script.push_str("\ncheckout_action\n");
    script.push_str(&annotation);
    script.push_str("\n");
    for step_name in executable_steps {
        script.push_str("\n");
        script.push_str(&workflow_run_block("ripr-fallback", step_name)?);
        script.push_str("\n");
    }

    let mut command = Command::new(bash_executable());
    let mut child = subject_environment(&mut command)
        .args(["--noprofile", "--norc", "-s"])
        .current_dir(sandbox.path())
        .env("PR_LABELS", "ci")
        .env("RIPR_VERSION", "0.11.0")
        .env("RIPR_GIT_REPOSITORY", "https://github.com/EffortlessMetrics/ripr-swarm.git")
        .env("RIPR_GIT_REV", "9b9143798615bbf1a14c2dbd23a2359a29942078")
        .env("GITHUB_STEP_SUMMARY", &summary)
        .env("RIPR_FRESHNESS_HANDOFF", &freshness_handoff)
        .env("RIPR_FRESHNESS_TOKEN", freshness_token)
        .env("FAKE_CALLS", &calls)
        .env("FAKE_CHECKOUT_MARKER", &checkout_marker)
        .env(
            "FAKE_CHECKOUT_USES",
            checkout
                .get("uses")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("fallback checkout action is missing"))?,
        )
        .env("FAKE_CHECKOUT_DEPTH", "0")
        .env("FAKE_QUALITY_GATE", if quality_gate_fails { "fail" } else { "pass" })
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("executing the real ripr fallback run blocks")?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("fallback bash stdin is unavailable"))?
        .write_all(script.as_bytes())?;
    let output = child.wait_with_output().context("waiting for fallback run blocks")?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let checkout_text = fs::read_to_string(&checkout_marker)?;
    let calls_text = fs::read_to_string(&calls)?;
    let summary_text = fs::read_to_string(&summary)?;
    let quality_summary_text = fs::read_to_string(&quality_summary).with_context(|| {
        format!("reading fallback quality-gate summary; transcript:\n{combined}")
    })?;
    let quality_receipt_text = match fs::read_to_string(&quality_receipt) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("reading fallback quality-gate receipt"),
    };
    Ok(FallbackPathEvidence {
        output,
        transcript: format!(
            "{combined}\ncheckout={checkout_text}calls={calls_text}summary={summary_text}quality_summary={quality_summary_text}quality_receipt={quality_receipt_text:?}"
        ),
        receipt: quality_receipt_text,
        summary: quality_summary_text,
        head: FALLBACK_EVALUATED.to_owned(),
    })
}

fn retry_run_block() -> Result<String> {
    let root = project_root()?;
    let workflow = fs::read_to_string(root.join(".github/workflows/ripr-infra-retry.yml"))?;
    let yaml: Value = serde_yaml_ng::from_str(&workflow)?;
    yaml.get("jobs")
        .and_then(|jobs| jobs.get("retry-on-eviction"))
        .and_then(|job| job.get("steps"))
        .and_then(Value::as_sequence)
        .and_then(|steps| {
            steps.iter().find(|step| {
                step.get("name").and_then(Value::as_str)
                    == Some("Retry once when the gate classified the failure as infra-no-proof")
            })
        })
        .and_then(|step| step.get("run"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("retry workflow run block is missing"))
}

fn write_retry_artifact(path: &std::path::Path, artifact_mode: &str) -> Result<()> {
    if artifact_mode == "corrupt" {
        fs::write(path, b"not a ZIP archive")?;
        return Ok(());
    }

    let file = fs::File::create(path)?;
    let mut archive = ZipWriter::new(file);
    let options = SimpleFileOptions::default();
    match artifact_mode {
        "missing-file" => {
            archive.start_file("unrelated.txt", options)?;
            archive.write_all(b"not the classification file\n")?;
        }
        "malformed" => {
            archive.start_file("ripr-gate-classification.env", options)?;
            // A well-formed evaluated SHA keeps the missing-SHA guard (which
            // has its own `missing-evaluated-head` fixture) out of the way so
            // the invalid run id is the first failing sanity guard this
            // negative control names.
            archive.write_all(
                b"classification=infra-no-proof\nhead_sha=0123456789abcdef0123456789abcdef01234567\nrun_id=not-a-number\n",
            )?;
        }
        "valid"
        | "download-failure"
        | "missing"
        | "missing-attempt"
        | "stale-attempt"
        | "stale-job"
        | "wrong-job-name"
        | "missing-evaluated-head"
        | "timeout"
        | "unknown-cancel" => {
            archive.start_file("ripr-gate-classification.env", options)?;
            let classification = match artifact_mode {
                "timeout" => "configured-timeout-no-proof",
                "unknown-cancel" => "cancelled-no-verdict",
                _ => "infra-no-proof",
            };
            let attempt = match artifact_mode {
                "missing-attempt" => "",
                "stale-attempt" => "run_attempt=2\n",
                _ => "run_attempt=1\n",
            };
            let lane_job_id = if artifact_mode == "stale-job" { "97002" } else { "97001" };
            let evaluated_sha = if artifact_mode == "missing-evaluated-head" {
                "not-a-sha"
            } else {
                "0123456789abcdef0123456789abcdef01234567"
            };
            let lane_name = if artifact_mode == "wrong-job-name" {
                "ripr+ on Self Hosted"
            } else {
                "ripr+ on GitHub Hosted"
            };
            archive.write_all(format!(
                "classification={classification}\nlane_name={lane_name}\nlane_job_id={lane_job_id}\nhead_sha={evaluated_sha}\nrouter_target=github\nrun_id=4242\n{attempt}"
            ).as_bytes())?;
        }
        _ => bail!("unknown artifact fixture: {artifact_mode}"),
    }
    archive.finish()?;
    Ok(())
}

fn run_retry_case(
    artifact_mode: &str,
    run_attempt: &str,
) -> Result<(std::process::Output, String, bool)> {
    run_retry_case_with(
        artifact_mode,
        run_attempt,
        "99001",
        Some("retry-token"),
        "retry-token",
        false,
    )
}

fn run_retry_case_with(
    artifact_mode: &str,
    run_attempt: &str,
    artifact_id: &str,
    gh_token: Option<&str>,
    expected_token: &str,
    hardcode_artifact_id: bool,
) -> Result<(std::process::Output, String, bool)> {
    run_retry_case_with_live(
        artifact_mode,
        run_attempt,
        artifact_id,
        gh_token,
        expected_token,
        hardcode_artifact_id,
        "completed",
    )
}

fn run_retry_case_with_live(
    artifact_mode: &str,
    run_attempt: &str,
    artifact_id: &str,
    gh_token: Option<&str>,
    expected_token: &str,
    hardcode_artifact_id: bool,
    live_status: &str,
) -> Result<(std::process::Output, String, bool)> {
    let sandbox = tempfile::tempdir().context("creating retry sandbox")?;
    let summary = sandbox.path().join("summary.md");
    let post_called = sandbox.path().join("retry-post-called");
    let download_called = sandbox.path().join("artifact-download-called");
    let api_calls = sandbox.path().join("api-calls");
    let zip_payload = sandbox.path().join("classification-payload.zip");
    let artifact_response_file = sandbox.path().join("artifacts.json");
    let live_response_file = sandbox.path().join("live-run.json");
    write_retry_artifact(&zip_payload, artifact_mode)?;
    let mut run = retry_run_block()?;
    if hardcode_artifact_id {
        let production_url = "actions/artifacts/${artifact_id}/zip";
        let replacement_count = run.matches(production_url).count();
        if replacement_count != 1 {
            bail!(
                "hardcoded-artifact negative control expected one production artifact ID binding, found {replacement_count}"
            );
        }
        run = run.replace(production_url, "actions/artifacts/99001/zip");
    }
    require_real_jq()?;
    let fake = r#"
gh() {
  [ "$1" = "api" ] || return 1
  [ -n "${GH_TOKEN:-}" ] || return 1
  [ "$GH_TOKEN" = "${GITHUB_TOKEN:-}" ] || return 1
  shift
  local method="GET"
  if [ "$1" = "-X" ]; then
    method="$2"
    shift 2
  fi
  local url="$1"
  shift
  local jq_selector=""
  while [ "$#" -gt 0 ]; do
    if [ "$1" = "--jq" ]; then
      jq_selector="$2"
      shift 2
    else
      shift
    fi
  done
  local expected_artifacts_url="repos/${FAKE_REPOSITORY}/actions/runs/${FAKE_RUN_ID}/artifacts?per_page=100"
  local expected_artifact_zip_url="repos/${FAKE_REPOSITORY}/actions/artifacts/${FAKE_ARTIFACT_ID}/zip"
  local expected_run_url="repos/${FAKE_REPOSITORY}/actions/runs/${FAKE_RUN_ID}"
  local expected_jobs_url="repos/${FAKE_REPOSITORY}/actions/runs/${FAKE_RUN_ID}/attempts/${RUN_ATTEMPT}/jobs?per_page=100"
  local expected_source_ref_url="repos/${FAKE_REPOSITORY}/git/ref/heads%2Ffixture"
  local expected_rerun_url="repos/${FAKE_REPOSITORY}/actions/runs/${FAKE_RUN_ID}/rerun-failed-jobs"
  printf '%s %s\n' "$method" "$url" >> "$FAKE_API_CALLS"
  if [ "$url" = "$expected_artifacts_url" ]; then
      [ "$method" = "GET" ] || return 1
      if [ "$jq_selector" != '.artifacts[] | select(.name == "ripr-gate-classification") | .id' ]; then
        printf 'unexpected artifact selector: %s\n' "$jq_selector" >&2
        return 1
      fi
      printf '%s\n' "$FAKE_ARTIFACTS_JSON" > "$FAKE_ARTIFACT_RESPONSE"
      jq "$jq_selector" "$FAKE_ARTIFACT_RESPONSE"
  elif [ "$url" = "$expected_artifact_zip_url" ]; then
      [ "$method" = "GET" ] || return 1
      : > "$FAKE_DOWNLOAD_CALLED"
      if [ "$FAKE_ARTIFACT_MODE" = "download-failure" ]; then
        return 1
      fi
      cat "$FAKE_ZIP_PAYLOAD"
  elif [ "$url" = "$expected_run_url" ]; then
      [ "$method" = "GET" ] || return 1
      if [ "$jq_selector" != '"\(.run_attempt) \(.status)"' ]; then
        printf 'unexpected run selector: %s\n' "$jq_selector" >&2
        return 1
      fi
      printf '{"run_attempt":%s,"status":"%s"}\n' "$FAKE_LIVE_ATTEMPT" "$FAKE_LIVE_STATUS" > "$FAKE_LIVE_RESPONSE"
      jq -r "$jq_selector" "$FAKE_LIVE_RESPONSE"
  elif [ "$url" = "$expected_jobs_url" ]; then
      [ "$method" = "GET" ] || return 1
      printf '{"jobs":[{"id":97001,"name":"ripr+ on GitHub Hosted"}]}\n' > "$FAKE_LIVE_RESPONSE"
      jq -r "$jq_selector" "$FAKE_LIVE_RESPONSE"
  elif [ "$url" = "$expected_source_ref_url" ]; then
      [ "$method" = "GET" ] || return 1
      printf '{"object":{"sha":"%s"}}\n' "$HEAD_SHA" > "$FAKE_LIVE_RESPONSE"
      jq -r "$jq_selector" "$FAKE_LIVE_RESPONSE"
  elif [ "$url" = "$expected_rerun_url" ]; then
      [ "$method" = "POST" ] || return 1
      : > "$FAKE_POST_CALLED"
  else
      printf 'unexpected gh API URL: %s\n' "$url" >&2
      return 1
  fi
}
"#;
    let script = format!("{fake}\n{run}");
    let mut child = Command::new(bash_executable())
        .args(["--noprofile", "--norc", "-s"])
        .current_dir(sandbox.path())
        .env("GITHUB_REPOSITORY", "EffortlessMetrics/perl-lsp-swarm")
        .env("GITHUB_TOKEN", expected_token)
        .env("GH_TOKEN", gh_token.unwrap_or(""))
        .env("GITHUB_STEP_SUMMARY", &summary)
        .env("RUN_ID", "4242")
        .env("RUN_ATTEMPT", run_attempt)
        .env("HEAD_SHA", "0123456789abcdef0123456789abcdef01234567")
        .env("SOURCE_EVENT", "pull_request")
        .env("SOURCE_REPOSITORY", "EffortlessMetrics/perl-lsp-swarm")
        .env("SOURCE_BRANCH", "fixture")
        .env("FAKE_ARTIFACT_MODE", artifact_mode)
        .env("FAKE_ARTIFACTS_JSON", artifact_response_with_id(artifact_mode, artifact_id))
        .env("FAKE_ARTIFACT_RESPONSE", &artifact_response_file)
        .env("FAKE_DOWNLOAD_CALLED", &download_called)
        .env("FAKE_API_CALLS", &api_calls)
        .env("FAKE_ZIP_PAYLOAD", &zip_payload)
        .env("FAKE_LIVE_ATTEMPT", "1")
        .env("FAKE_LIVE_STATUS", live_status)
        .env("FAKE_LIVE_RESPONSE", &live_response_file)
        .env("FAKE_POST_CALLED", &post_called)
        .env("FAKE_REPOSITORY", "EffortlessMetrics/perl-lsp-swarm")
        .env("FAKE_RUN_ID", "4242")
        .env("FAKE_ARTIFACT_ID", artifact_id)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("executing the real ripr retry run block")?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("retry bash stdin is unavailable"))?
        .write_all(script.as_bytes())?;
    let output = child.wait_with_output().context("waiting for retry run block")?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let downloaded = download_called.is_file();
    let posted = post_called.is_file();
    let api_calls_text = match fs::read_to_string(&api_calls) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).context("reading fake retry API calls"),
    };
    Ok((
        output,
        format!("{combined}\ndownload_called={downloaded}\napi_calls={api_calls_text}"),
        posted,
    ))
}

#[test]
fn ripr_workflow_runs_on_ready_for_review_without_path_filter()
-> Result<(), Box<dyn std::error::Error>> {
    let root = project_root()?;
    let workflow = fs::read_to_string(root.join(".github/workflows/ripr.yml"))?;
    let xtask_main = fs::read_to_string(root.join("xtask/src/main.rs"))?;

    assert!(workflow.contains("pull_request:"), "ripr.yml must run from pull_request events");
    assert!(
        workflow.contains("cancel-in-progress: false"),
        "RIPR evidence runs must queue newer heads instead of cancelling active analysis"
    );
    assert!(
        !workflow.contains("cancel-in-progress: ${{ github.event_name == 'pull_request' && github.event.action == 'synchronize' }}"),
        "RIPR must not turn normal PR synchronization into a cancelled no-verdict"
    );
    assert!(
        workflow.contains("types: [opened, synchronize, reopened, ready_for_review]"),
        "ripr.yml must rerun when a draft PR becomes ready for review because the job skips draft PRs"
    );
    assert!(
        !workflow.contains("\n    paths:"),
        "ripr.yml must not path-filter the ready-for-review proof run"
    );
    assert!(
        workflow.contains(
            "(github.event.pull_request.draft != true || github.event_name != 'pull_request')"
        ),
        "ripr.yml may skip draft PRs while they are still draft"
    );
    let gate_step = workflow_step(&workflow, "Enforce new RIPR gap quality gate")
        .ok_or("missing RIPR gate step")?;
    assert!(
        !gate_step.contains("continue-on-error: true"),
        "RIPR workflow is now promoted past PR1 routing-only mode and must block new-gap failures"
    );
    assert!(
        workflow.contains("cargo xtask ripr-pr --base") && workflow.contains("target/ripr/pr/**"),
        "ripr.yml must produce and upload diff-scoped RIPR PR receipts"
    );
    if workflow_run_block("ripr-github", "Install ripr")?.trim()
        != r#"cargo install ripr --git "$RIPR_GIT_REPOSITORY" --rev "$RIPR_GIT_REV" --locked"#
    {
        return Err(anyhow!(
            "normal hosted job must retain its pinned host-side ripr installer for downstream consumers"
        )
        .into());
    }
    let hosted_producer = workflow_run_block("ripr-github", "Generate PR evidence")?;
    require_single_canonical_container_installer(&hosted_producer)?;
    assert!(
        hosted_producer.contains("docker run --rm")
            && hosted_producer.contains("--memory=14g")
            && hosted_producer.contains("--memory-swap=14g")
            && hosted_producer.contains("timeout --signal=TERM --kill-after=30s 40m")
            && hosted_producer.contains("timeout --signal=TERM --kill-after=30s 25m")
            && hosted_producer.contains("-e RIPR_MAX_DIFF_INDEX_FILES=2560")
            && hosted_producer.contains("-e RIPR_FRESHNESS_HANDOFF=/freshness")
            && hosted_producer.contains("-v \"$RIPR_FRESHNESS_HANDOFF:/freshness\"")
            && hosted_producer.contains("--name \"$container_name\"")
            && hosted_producer.contains("trap cleanup_host_state EXIT")
            && hosted_producer.contains("timeout --signal=TERM --kill-after=5s 15s docker ps -aq")
            && hosted_producer.contains(
                "timeout --signal=TERM --kill-after=5s 15s docker rm -f \"$container_name\""
            )
            && hosted_producer.contains("sudo -n chown -R \"$(id -u):$(id -g)\" target")
            && hosted_producer.contains(
                "cargo xtask ripr-pr --base \"$base_arg\" --head \"$RIPR_EVALUATED_SHA\" --pr-head \"$PR_HEAD_SHA\""
            ),
        "normal GitHub-hosted RIPR production must use the bounded Docker producer"
    );
    assert!(
        !hosted_producer.contains("test -n \"$PR_HEAD_SHA\""),
        "normal hosted producer must preserve empty PR_HEAD_SHA for merge-group and push events"
    );
    assert!(
        !workflow.contains("ripr_hosted_measurement")
            && !workflow.contains("measurement_head_sha")
            && !workflow.contains("ripr-hosted-measurement"),
        "capacity measurement must be part of the normal hosted producer, not a duplicate manual job"
    );
    assert!(
        workflow.contains("PR_HEAD_SHA: ${{ github.event_name == 'pull_request' && github.event.pull_request.head.sha || '' }}")
            && workflow.matches("--pr-head \"$PR_HEAD_SHA\"").count() >= 8,
        "every receipt generation/check route must carry the PR head separately from evaluated HEAD"
    );
    assert!(
        workflow.contains("cargo xtask ripr-plus --receipt target/receipts/quality/ripr-plus.json")
            && workflow.contains(
                "cargo xtask ripr-plus --receipt target/receipts/quality/ripr-plus.json --check --checkpoint"
            )
            && workflow.contains("target/receipts/quality/ripr-plus.json"),
        "ripr.yml must generate, check, and upload the repo-wide RIPR+ receipt"
    );
    assert!(
        xtask_main.contains("RiprPlus")
            && xtask_main.contains("ripr_evidence::ripr_plus(")
            && xtask_main.contains("checkpoint.as_deref(),")
            && xtask_main.contains("check_generated.as_deref(),")
            && xtask_main.contains("default_value = \"policy/ripr-suppressions.toml\""),
        "PR1 workflow must not call a missing `cargo xtask ripr-plus` command"
    );
    assert!(
        workflow.contains("cargo xtask ripr-review-comments --base")
            && workflow.contains("target/ripr/review/**"),
        "ripr.yml must generate and upload review-guidance receipts"
    );
    let validate_step = workflow_step(&workflow, "Validate PR evidence contracts")
        .ok_or("missing validate step")?;
    for check_command in [
        "cargo xtask ripr-pr --base",
        "cargo xtask ripr-plus --receipt target/receipts/quality/ripr-plus.json --check-generated",
    ] {
        assert!(
            validate_step.contains(check_command) && validate_step.contains("--check"),
            "PR1 validate step must check `{check_command}`"
        );
    }
    assert!(
        !validate_step.contains("cargo xtask ripr-review-comments"),
        "advisory guidance validation must not red the required validation step"
    );
    let upload_step =
        workflow_step(&workflow, "Upload ripr PR evidence").ok_or("missing upload step")?;
    for artifact_path in [
        "target/ripr/pr/**",
        "target/ripr/review/**",
        "target/xtask/impacted-evidence/**",
        "target/receipts/quality/ripr-plus.json",
    ] {
        assert!(
            upload_step.contains(artifact_path),
            "PR1 upload step must include `{artifact_path}`"
        );
    }
    assert!(
        upload_step.contains("if-no-files-found: error"),
        "RIPR proof artifacts are required after PR8"
    );
    assert_eq!(
        workflow.matches("Prepare RIPR freshness handoff").count(),
        3,
        "every producer job must create a distinct freshness handoff"
    );
    assert_eq!(
        workflow.matches("steps.ripr-freshness-result.outputs.ready == 'true'").count(),
        3,
        "every producer upload must require its producer freshness handoff"
    );
    assert_eq!(
        workflow.matches("RIPR freshness handoff unavailable; suppressing stale summary").count(),
        3,
        "every producer summary step must suppress stale output without its handoff"
    );
    for job in ["ripr-github", "ripr-fallback"] {
        for step in ["Validate PR evidence contracts", "Enforce new RIPR gap quality gate"] {
            let run = workflow_run_block(job, step)?;
            assert!(
                run.contains("marker=\"$RIPR_FRESHNESS_HANDOFF/clear-succeeded\"")
                    && run.contains(
                        "RIPR artifact invalidation did not complete for this producer invocation"
                    ),
                "{job} {step} must fail closed when its producer handoff is absent"
            );
        }
    }
    assert!(
        workflow.contains("mktemp -d \"$RUNNER_TEMP/ripr-freshness.XXXXXX\"")
            && workflow.contains("RIPR_FRESHNESS_TOKEN")
            && workflow.contains("clear-succeeded"),
        "RIPR producer jobs must bind uploads to a per-invocation clear-success marker"
    );
    let summary_step =
        workflow_step(&workflow, "Append PR evidence summary").ok_or("missing summary step")?;
    assert!(
        summary_step.contains("if: always()")
            && summary_step.contains("target/ripr/pr/summary.md")
            && summary_step.contains("RIPR freshness handoff unavailable"),
        "RIPR summary step must publish only current evidence after a successful handoff"
    );

    Ok(())
}

#[test]
fn guarded_ripr_pin_and_advisory_guidance_are_explicit() -> Result<()> {
    for job in ["ripr-selfhosted", "ripr-github", "ripr-fallback", "seed-cache"] {
        ensure!(
            workflow_job_env_value(job, "RIPR_VERSION")? == "0.11.0",
            "{job} must declare the guarded ripr release"
        );
        ensure!(
            workflow_job_env_value(job, "RIPR_GIT_REV")?
                == "9b9143798615bbf1a14c2dbd23a2359a29942078",
            "{job} must pin the exact source commit carrying the guidance guard"
        );
    }

    for lane in ["ripr-github", "ripr-fallback"] {
        for step_name in ["Generate review guidance", "Validate advisory review guidance"] {
            let step = workflow_step_value(lane, step_name)?;
            ensure!(
                step.get("continue-on-error").and_then(Value::as_bool) == Some(true),
                "{lane} {step_name} must stay advisory"
            );
        }
        let required_validation = workflow_run_block(lane, "Validate PR evidence contracts")?;
        ensure!(
            !required_validation.contains("ripr-review-comments"),
            "{lane} required evidence validation must not depend on advisory guidance"
        );
    }

    let self_hosted = workflow_run_block("ripr-selfhosted", "Run ripr evidence and gate (Docker)")?;
    for line in self_hosted.lines().filter(|line| line.contains("ripr-review-comments")) {
        ensure!(
            line.trim_end().ends_with("|| true"),
            "self-hosted guidance generation/check must stay advisory: {line}"
        );
    }
    Ok(())
}

#[test]
fn hosted_producer_cleanup_preserves_failure_and_restores_target_owner() -> Result<()> {
    let hosted_producer = workflow_run_block("ripr-github", "Generate PR evidence")?;
    let cleanup_body = hosted_producer
        .split_once("cleanup_host_state() {")
        .ok_or_else(|| anyhow!("hosted producer cleanup function is missing"))?
        .1
        .split_once("trap cleanup_host_state EXIT")
        .ok_or_else(|| anyhow!("hosted producer cleanup trap is missing"))?
        .0;
    let sandbox = tempfile::tempdir()?;
    let script = format!(
        r#"set -u
container_name='fixture-container'
docker() {{ printf '%s' "$*" > "$DOCKER_MARKER"; if [ "$1" = ps ]; then printf 'fixture-id\n'; fi; return 0; }}
sudo() {{ printf '%s' "$*" > "$CHOWN_MARKER"; if [ "${{FAIL_CHOWN:-0}}" = 1 ]; then return 1; fi; return 0; }}
timeout() {{ printf '%s' "$*" > "$TIMEOUT_MARKER"; shift 3; "$@"; }}
cleanup_host_state() {{{cleanup_body}
trap cleanup_host_state EXIT
exit 23
"#
    );
    let mut child = Command::new(bash_executable())
        .args(["--noprofile", "--norc", "-s"])
        .current_dir(sandbox.path())
        .env("DOCKER_MARKER", sandbox.path().join("docker.marker"))
        .env("CHOWN_MARKER", sandbox.path().join("chown.marker"))
        .env("TIMEOUT_MARKER", sandbox.path().join("timeout.marker"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("cleanup fixture stdin unavailable"))?
        .write_all(script.as_bytes())?;
    let output = child.wait_with_output()?;
    ensure!(
        output.status.code() == Some(23),
        "cleanup must preserve producer failure status: {output:?}"
    );
    ensure!(
        fs::read_to_string(sandbox.path().join("docker.marker"))?.contains("fixture-container"),
        "cleanup must attempt removal of the uniquely named container"
    );
    ensure!(
        fs::read_to_string(sandbox.path().join("timeout.marker"))?.contains("docker"),
        "cleanup must route container inspection/removal through bounded timeout"
    );
    ensure!(
        fs::read_to_string(sandbox.path().join("chown.marker"))?.contains("target"),
        "cleanup must restore host target ownership after producer failure"
    );

    let mut cleanup_failure = Command::new(bash_executable())
        .args(["--noprofile", "--norc", "-s"])
        .current_dir(sandbox.path())
        .env("DOCKER_MARKER", sandbox.path().join("docker.failure.marker"))
        .env("CHOWN_MARKER", sandbox.path().join("chown.failure.marker"))
        .env("TIMEOUT_MARKER", sandbox.path().join("timeout.failure.marker"))
        .env("FAIL_CHOWN", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    cleanup_failure
        .stdin
        .take()
        .ok_or_else(|| anyhow!("cleanup failure fixture stdin unavailable"))?
        .write_all(script.replace("exit 23", "exit 0").as_bytes())?;
    let cleanup_failure_output = cleanup_failure.wait_with_output()?;
    ensure!(
        cleanup_failure_output.status.code() == Some(1),
        "cleanup failure must turn an otherwise successful producer into failure: {cleanup_failure_output:?}"
    );
    ensure!(
        fs::read_to_string(sandbox.path().join("chown.failure.marker"))?.contains("target")
            && fs::read_to_string(sandbox.path().join("timeout.failure.marker"))?
                .contains("docker rm -f"),
        "cleanup failure fixture must execute ownership restoration after bounded removal"
    );
    ensure!(
        String::from_utf8_lossy(&cleanup_failure_output.stderr)
            .contains("failed to restore hosted RIPR target ownership"),
        "cleanup failure must report the ownership error"
    );
    Ok(())
}

#[test]
fn ripr_append_summary_suppresses_stale_files_without_freshness_handoff() -> Result<()> {
    let sandbox = tempfile::tempdir()?;
    let summary = sandbox.path().join("summary.md");
    let stale_summary = sandbox.path().join("target/ripr/pr/summary.md");
    let stale_quality = sandbox.path().join("target/receipts/quality/quality-gate-ripr.md");
    let stale_annotations = sandbox.path().join("target/ripr/review/annotations.txt");
    for path in [&stale_summary, &stale_quality, &stale_annotations] {
        fs::create_dir_all(path.parent().ok_or_else(|| anyhow!("stale parent missing"))?)?;
        fs::write(path, "stale prior invocation\n")?;
    }
    let script = workflow_run_block("ripr-fallback", "Append PR evidence summary")?;
    let mut child = Command::new(bash_executable())
        .args(["--noprofile", "--norc", "-s"])
        .current_dir(sandbox.path())
        .env("GITHUB_STEP_SUMMARY", &summary)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("append-summary bash stdin unavailable"))?
        .write_all(script.as_bytes())?;
    let output = child.wait_with_output()?;
    ensure!(output.status.success(), "append step failed: {output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let summary_text = match fs::read_to_string(&summary) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        !summary_text.contains("stale prior invocation")
            && !stdout.contains("stale prior invocation"),
        "append step must not publish stale files without a matching handoff"
    );

    let handoff = sandbox.path().join("freshness");
    let token = "append-test/1/producer";
    fs::create_dir_all(&handoff)?;
    fs::write(handoff.join("clear-succeeded"), format!("{token}\n"))?;
    let mut child = Command::new(bash_executable())
        .args(["--noprofile", "--norc", "-s"])
        .current_dir(sandbox.path())
        .env("GITHUB_STEP_SUMMARY", &summary)
        .env("RIPR_FRESHNESS_HANDOFF", &handoff)
        .env("RIPR_FRESHNESS_TOKEN", token)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("positive append-summary bash stdin unavailable"))?
        .write_all(script.as_bytes())?;
    let output = child.wait_with_output()?;
    ensure!(output.status.success(), "positive append step failed: {output:?}");
    let summary_text = fs::read_to_string(&summary)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    ensure!(
        summary_text.contains("stale prior invocation")
            && stdout.contains("stale prior invocation"),
        "matching handoff must permit current summary and annotation publication"
    );
    Ok(())
}

#[test]
fn ripr_validation_requires_freshness_before_invoking_consumers() -> Result<()> {
    let docker = workflow_run_block("ripr-selfhosted", "Run ripr evidence and gate (Docker)")?;
    ensure!(
        docker.lines().any(|line| {
            line.trim_end_matches('\\').trim()
                == "-e GITHUB_EVENT_NAME -e GITHUB_RUN_ID -e GITHUB_RUN_ATTEMPT"
        }),
        "self-hosted checkpoint Docker must receive the live GitHub event/run/attempt"
    );
    let sandbox = tempfile::tempdir()?;
    install_subject_guard(sandbox.path())?;
    let calls = sandbox.path().join("cargo-calls");
    let script = workflow_run_block("ripr-fallback", "Validate PR evidence contracts")?;
    let fake_cargo = format!(
        "{}\ncargo() {{ printf '%s\\n' \"$*\" >> '{}' ; }}\n{}",
        subject_git_shim(),
        calls.display(),
        script
    );
    let run = |handoff: Option<(&PathBuf, &str)>| -> Result<std::process::Output> {
        let mut command = Command::new(bash_executable());
        subject_environment(&mut command)
            .args(["--noprofile", "--norc", "-s"])
            .current_dir(sandbox.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some((path, token)) = handoff {
            command.env("RIPR_FRESHNESS_HANDOFF", path).env("RIPR_FRESHNESS_TOKEN", token);
        }
        let mut child = command.spawn()?;
        child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("validation bash stdin unavailable"))?
            .write_all(fake_cargo.as_bytes())?;
        Ok(child.wait_with_output()?)
    };

    let rejected = run(None)?;
    ensure!(!rejected.status.success(), "validation must reject a missing handoff");
    ensure!(!calls.exists(), "missing handoff must prevent Cargo consumer invocation");

    let handoff = sandbox.path().join("validation-freshness");
    let token = "validation-test/1/producer";
    fs::create_dir_all(&handoff)?;
    fs::write(handoff.join("clear-succeeded"), format!("{token}\n"))?;
    let accepted = run(Some((&handoff, token)))?;
    ensure!(accepted.status.success(), "matching handoff must admit validation");
    ensure!(
        fs::read_to_string(&calls)?.contains("ripr-pr --base"),
        "matching handoff must invoke the Cargo consumers"
    );
    Ok(())
}

#[test]
fn ripr_self_hosted_preflight_falls_back_when_required_image_is_missing() -> Result<()> {
    let root = project_root()?;
    let workflow = fs::read_to_string(root.join(".github/workflows/ripr.yml"))?;

    assert_eq!(
        workflow
            .lines()
            .filter(|line| !line.trim_start().starts_with('#'))
            .filter(|line| {
                line.trim_start().starts_with("if ! docker image inspect em-ci-rust:1.100")
            })
            .count(),
        2,
        "the self-hosted rust-standard lane must check the required Docker image before cleanup and again before running ripr"
    );
    let cleanup = workflow
        .split("- name: Fix workspace ownership (pre-checkout)")
        .nth(1)
        .and_then(|tail| tail.split("- name: Checkout").next())
        .expect("self-hosted pre-checkout cleanup must be present");
    let missing_image_guard = cleanup
        .find("if ! docker image inspect em-ci-rust:1.100")
        .expect("missing-image admission must precede Docker cleanup");
    let recorded_refusal = cleanup
        .find("preflight_ok=false")
        .expect("missing-image admission must record the fallback refusal");
    let docker_cleanup =
        cleanup.find("docker run --rm").expect("available-image cleanup must remain present");
    assert!(
        missing_image_guard < recorded_refusal
            && recorded_refusal < docker_cleanup
            && cleanup.contains("exit 1"),
        "missing-image admission must record preflight_ok=false, fail the primary lane, and skip the image-dependent cleanup"
    );
    assert!(
        workflow.contains(
            "Required Docker image em-ci-rust:1.100 is missing on the self-hosted runner"
        ),
        "missing self-hosted Rust image must be reported as preflight failure"
    );
    assert!(
        workflow.contains(
            "needs.route-ripr.outputs.target == 'selfhosted' &&
      needs.ripr-selfhosted.result == 'failure' &&
      needs.ripr-selfhosted.outputs.preflight_ok == 'false'",
        ),
        "only a failed self-hosted preflight with preflight_ok=false must route the run to the GitHub-hosted fallback"
    );

    let yaml: Value = serde_yaml_ng::from_str(&workflow)?;
    let job_output = yaml
        .get("jobs")
        .and_then(|jobs| jobs.get("ripr-selfhosted"))
        .and_then(|job| job.get("outputs"))
        .and_then(|outputs| outputs.get("preflight_ok"))
        .and_then(Value::as_str);
    assert_eq!(
        job_output,
        Some(
            "${{ steps.admission.outputs.preflight_ok != 'false' && steps.preflight.outputs.preflight_ok != 'false' }}"
        ),
        "job output must preserve either preflight refusal"
    );
    let checkout = workflow_step_value("ripr-selfhosted", "Checkout")?;
    assert_eq!(
        checkout.get("if").and_then(Value::as_str),
        Some("steps.admission.outputs.preflight_ok != 'false'"),
        "an early missing-image refusal must skip checkout"
    );

    let sandbox = tempfile::tempdir()?;
    let output_file = sandbox.path().join("admission-output");
    let preflight_output = sandbox.path().join("preflight-output");
    let docker_calls = sandbox.path().join("docker-calls");
    let inspect_count = sandbox.path().join("inspect-count");
    let scratch = sandbox.path().join("scratch");
    let cache = sandbox.path().join("cache");
    fs::create_dir_all(&scratch)?;
    fs::create_dir_all(&cache)?;
    let admission =
        workflow_run_block("ripr-selfhosted", "Fix workspace ownership (pre-checkout)")?;
    let preflight = workflow_run_block("ripr-selfhosted", "Preflight disk")?;
    // The first image inspection refuses admission; every later inspection would
    // succeed. GitHub's ordinary success() gate must keep that later availability
    // from reviving the primary lane after the admission step fails.
    let fake_docker = r#"
docker() {
  printf '%s\n' "$*" >> "$DOCKER_CALLS"
  if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then
    inspections=$(cat "$DOCKER_INSPECT_COUNT" 2>/dev/null || echo 0)
    inspections=$((inspections + 1))
    printf '%s\n' "$inspections" > "$DOCKER_INSPECT_COUNT"
    [ "$inspections" -gt 1 ]
    return
  fi
  return 0
}
ci-disk-guard() {
  return 0
}
"#;
    let script = format!(
        "{fake_docker}\n(\n{admission}\n)\nadmission_status=$?\nprimary_result=$admission_status\nif [ \"$admission_status\" -eq 0 ]; then\n  export GITHUB_OUTPUT=\"$PREFLIGHT_OUTPUT\"\n  (\n{preflight}\n  )\n  primary_result=$?\nfi\nprintf 'primary_result=%s\\n' \"$primary_result\""
    );
    let mut child = Command::new(bash_executable())
        .args(["--noprofile", "--norc", "-s"])
        .current_dir(sandbox.path())
        .env("GITHUB_WORKSPACE", sandbox.path())
        .env("GITHUB_OUTPUT", &output_file)
        .env("PREFLIGHT_OUTPUT", &preflight_output)
        .env("DOCKER_CALLS", &docker_calls)
        .env("DOCKER_INSPECT_COUNT", &inspect_count)
        .env("SCCACHE_DIR", cache.join("sccache"))
        .env("TMPDIR", scratch.join("tmp"))
        .env("CARGO_TARGET_DIR", scratch.join("target"))
        .env("CARGO_HOME", cache.join("cargo-home"))
        .env("RIPR_CACHE_DIR", cache.join("ripr"))
        .env("GITHUB_STEP_SUMMARY", sandbox.path().join("summary.md"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("pre-checkout bash stdin unavailable"))?
        .write_all(script.as_bytes())?;
    let output = child.wait_with_output()?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    ensure!(
        output.status.success() && combined.contains("primary_result=1"),
        "missing-image admission must leave a failed primary lane for the fallback: {combined}"
    );
    ensure!(
        fs::read_to_string(&output_file)?.contains("preflight_ok=false"),
        "the real early step must record preflight_ok=false"
    );
    ensure!(
        !preflight_output.exists() && fs::read_to_string(&inspect_count)? == "1\n",
        "later image availability must not execute or revive the refused primary preflight"
    );
    let calls = fs::read_to_string(&docker_calls)?;
    ensure!(
        calls.contains("image inspect em-ci-rust:1.100") && !calls.contains("run --rm"),
        "missing-image admission must stop before image-dependent cleanup"
    );
    let (admission_fallback, admission_fallback_output) =
        run_fallback_condition("selfhosted", "failure", "false")?;
    ensure!(
        admission_fallback.status.success()
            && admission_fallback_output.contains("fallback_started=true"),
        "the terminal admission refusal must select the hosted fallback: {admission_fallback_output}"
    );

    let (self_hosted_route, self_hosted_output) =
        run_router_case("pull_request", "false", "runner-token", "ready", "200")?;
    if !self_hosted_route.status.success()
        || !self_hosted_output.contains("target=selfhosted")
        || !self_hosted_output.contains("reason=rust_standard_capacity_online")
        || !self_hosted_output.contains("online_rust_standard=2")
        || !self_hosted_output.contains(
            "endpoint=https://api.github.com/orgs/EffortlessMetrics/actions/runners?per_page=100",
        )
        || !self_hosted_output.contains("accept=Accept: application/vnd.github+json")
        || !self_hosted_output.contains("authorization=Authorization: Bearer runner-token")
        || !self_hosted_output.contains("api_version=X-GitHub-Api-Version: 2022-11-28")
    {
        bail!(
            "router must select the eligible runner from a realistic response through its real run block:\n{self_hosted_output}"
        );
    }
    let (busy_route, busy_output) =
        run_router_case("pull_request", "false", "runner-token", "busy-only", "200")?;
    if !busy_route.status.success()
        || !busy_output.contains("target=selfhosted")
        || !busy_output.contains("reason=rust_standard_capacity_online")
        || !busy_output.contains("online_rust_standard=1")
    {
        bail!(
            "a busy rust-standard runner is still capacity and must route self-hosted:\n{busy_output}"
        );
    }
    let (missing_label_route, missing_label_output) =
        run_router_case("pull_request", "false", "runner-token", "missing-label-only", "200")?;
    if !missing_label_route.status.success()
        || !missing_label_output.contains("target=github")
        || !missing_label_output.contains("reason=no_rust_standard_capacity_online")
        || !missing_label_output.contains("online_rust_standard=0")
    {
        bail!(
            "a runner missing a required label must not be routed to self-hosted:\n{missing_label_output}"
        );
    }
    let (hosted_route, hosted_output) =
        run_router_case("pull_request", "false", "runner-token", "ready", "503")?;
    if !hosted_route.status.success()
        || !hosted_output.contains("target=github")
        || !hosted_output.contains("reason=runner_api_failed")
    {
        bail!(
            "router must select GitHub-hosted when no self-hosted runner is idle:\n{hosted_output}"
        );
    }
    let (missing_image, missing_image_output) = run_preflight_case(false, false)?;
    if missing_image.status.success()
        || !missing_image_output
            .contains("Required Docker image em-ci-rust:1.100 is missing on the self-hosted runner")
        || !missing_image_output.contains("preflight_ok=false")
    {
        bail!(
            "missing Docker image must fail the real preflight and record false:\n{missing_image_output}"
        );
    }
    let missing_image_preflight = if missing_image_output.contains("preflight_ok=false") {
        "false"
    } else {
        bail!("missing-image preflight did not produce the expected false output")
    };
    let (fallback_started, fallback_output) =
        run_fallback_condition("selfhosted", "failure", missing_image_preflight)?;
    if !fallback_started.status.success()
        || !fallback_output.contains("fallback_started=true")
        || !fallback_output.contains("### ripr Disk-Full Failover")
    {
        bail!(
            "the production ripr-fallback condition must start the fallback after preflight_ok=false:\n{fallback_output}"
        );
    }
    let fallback_path = run_fallback_path(false)?;
    let fallback_path_output = &fallback_path.transcript;
    if fallback_path.decision()? != "success" {
        bail!("a passing fallback must publish a pass decision in its quality-gate artifact");
    }
    let expected_quality_gate = fallback_quality_gate_command(false);
    let expected_quality_gate_check = fallback_quality_gate_command(true);
    if !fallback_path.output.status.success()
        || !fallback_path_output.contains(
            "checkout=uses=actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 fetch-depth=0",
        )
        || !fallback_path_output.contains(
            &format!("cargo xtask ripr-pr --base {FALLBACK_BASE} --head {FALLBACK_EVALUATED} --pr-head {FALLBACK_RAW_HEAD}"),
        )
        || !fallback_path_output.contains(&expected_quality_gate)
        || !fallback_path_output.contains(&expected_quality_gate_check)
        || !fallback_path_output.contains("fallback PR evidence summary")
        || !fallback_path_output.contains("fallback warning annotation")
        || !fallback_path_output.contains(&format!("RIPR subject verified: base={FALLBACK_BASE} event_head={FALLBACK_RAW_HEAD} evaluated={FALLBACK_EVALUATED}"))
        || !fallback_path_output.contains("quality_receipt=Some(")
    {
        bail!(
            "the fallback must exercise its checkout boundary and exact evidence/quality-gate wiring and publish a validated quality receipt:\n{fallback_path_output}"
        );
    }
    for expected_command in [
        "cargo xtask ripr-plus --receipt target/receipts/quality/ripr-plus.json --checkpoint"
            .to_owned(),
        "cargo xtask ripr-plus --receipt target/receipts/quality/ripr-plus.json --check-generated"
            .to_owned(),
        format!(
            "cargo xtask ripr-review-comments --base {FALLBACK_BASE} --head {FALLBACK_EVALUATED} --pr-head {FALLBACK_RAW_HEAD} --timeout-seconds 3600"
        ),
        format!(
            "cargo xtask ripr-review-comments --base {FALLBACK_BASE} --head {FALLBACK_EVALUATED} --pr-head {FALLBACK_RAW_HEAD} --check"
        ),
        "cargo xtask impacted-evidence --labels-csv ci".to_owned(),
        "cargo xtask impacted-evidence --labels-csv ci --check".to_owned(),
    ] {
        if !fallback_path_output.contains(&expected_command) {
            bail!(
                "fallback wiring did not execute the exact receipt/evidence command `{expected_command}`:\n{fallback_path_output}"
            );
        }
    }
    let (preflight_passed, preflight_passed_output) =
        run_fallback_condition("selfhosted", "failure", "true")?;
    if !preflight_passed.status.success()
        || !preflight_passed_output.contains("fallback_started=false")
        || preflight_passed_output.contains("### ripr Disk-Full Failover")
    {
        bail!("a successful preflight must not start ripr-fallback:\n{preflight_passed_output}");
    }
    let (primary_succeeded, primary_succeeded_output) =
        run_fallback_condition("selfhosted", "success", "false")?;
    if !primary_succeeded.status.success()
        || !primary_succeeded_output.contains("fallback_started=false")
        || primary_succeeded_output.contains("### ripr Disk-Full Failover")
    {
        bail!(
            "a successful primary lane must not start ripr-fallback even when its preflight output is false:\n{primary_succeeded_output}"
        );
    }
    let (ready_image, ready_image_output) = run_preflight_case(true, false)?;
    if !ready_image.status.success() || !ready_image_output.contains("preflight_ok=true") {
        bail!(
            "available Docker image and disk guards must pass the real preflight:\n{ready_image_output}"
        );
    }
    let (disk_guard_failure, disk_guard_output) = run_preflight_case(true, true)?;
    if disk_guard_failure.status.success()
        || !disk_guard_output.contains("preflight_ok=false")
        || !disk_guard_output.contains("Self-hosted preflight failed after cleanup")
    {
        bail!(
            "a failing disk guard must fail preflight and record false for fallback routing:\n{disk_guard_output}"
        );
    }

    Ok(())
}

#[test]
fn ripr_docs_describe_unfiltered_ready_for_review_receipt_routing()
-> Result<(), Box<dyn std::error::Error>> {
    let root = project_root()?;
    let docs = fs::read_to_string(root.join("docs/ci/ripr.md"))?;
    let posture = section_block(&docs, "## Current routing posture")
        .ok_or("docs/ci/ripr.md is missing the current routing posture section")?;
    let when_it_runs = section_block(&docs, "## When it runs")
        .ok_or("docs/ci/ripr.md is missing the When it runs section")?;
    let behavior = section_block(&docs, "## Behavior")
        .ok_or("docs/ci/ripr.md is missing the Behavior section")?;

    assert!(
        posture.contains("blocks PRs that introduce")
            && posture.contains("Repo-wide")
            && posture.contains("RIPR+ total zero remains a burn-down target"),
        "RIPR docs must describe the promoted new-gap blocking posture without final total-zero enforcement"
    );
    assert!(
        when_it_runs.contains("Every PR targeting `master` or `main`"),
        "RIPR docs must describe the workflow as an every-PR proof run"
    );
    assert!(
        when_it_runs.contains("No path filter is applied")
            && when_it_runs.contains("docs-only")
            && when_it_runs.contains("policy-only")
            && when_it_runs.contains("workflow-only"),
        "RIPR docs must make docs/policy/workflow-only PR coverage explicit"
    );
    assert!(
        when_it_runs.contains("ready_for_review"),
        "RIPR docs must say draft PRs run the workflow when they become ready"
    );
    assert!(
        behavior.contains("target/ripr/pr/")
            && behavior.contains("target/receipts/quality/ripr-plus.json")
            && behavior.contains("target/ripr/review/"),
        "RIPR docs must name diff-scoped, repo-wide, and review-guidance receipts"
    );
    for forbidden in ["Blocks merges", "quality-gate --mode enforce "] {
        assert!(
            !docs.contains(forbidden),
            "RIPR docs must not carry final quality-gate text `{forbidden}`"
        );
    }

    Ok(())
}

#[test]
fn ripr_docs_use_direct_local_proof_commands() -> Result<(), Box<dyn std::error::Error>> {
    let root = project_root()?;
    let docs = fs::read_to_string(root.join("docs/ci/ripr.md"))?;
    let block = fenced_block_after(&docs, "## Running locally")
        .ok_or("docs/ci/ripr.md is missing the Running locally command block")?;
    let commands = block.lines().filter(|line| !line.trim().is_empty()).collect::<Vec<_>>();
    assert!(!commands.is_empty(), "RIPR local proof block must list commands");
    for command in &commands {
        let direct = command.starts_with("cargo install ripr ")
            || command.starts_with("cargo xtask ")
            || *command == "ripr doctor";
        assert!(direct, "RIPR local proof command must be directly executable: {command}");
        assert_ne!(
            command.split_whitespace().next(),
            Some("rtk"),
            "RIPR local proof command must not use the retired RTK wrapper: {command}"
        );
        assert!(
            !command.contains("quality-gate --mode enforce "),
            "RIPR local proof commands must not run final enforcement before burn-down: {command}"
        );
    }
    for required in [
        "cargo xtask ripr-pr --base origin/HEAD --head HEAD",
        "cargo xtask ripr-plus --receipt target/receipts/quality/ripr-plus.json",
        "cargo xtask ripr-review-comments --base origin/HEAD --head HEAD",
        "cargo xtask quality-gate --mode enforce-new-ripr",
        "cargo xtask ripr-pr --base origin/HEAD --head HEAD --check",
        "cargo xtask ripr-plus --receipt target/receipts/quality/ripr-plus.json --check",
        "cargo xtask ripr-review-comments --base origin/HEAD --head HEAD --check",
        "cargo xtask quality-gate --mode enforce-new-ripr",
    ] {
        assert!(
            commands.iter().any(|command| command.contains(required)),
            "RIPR local proof block must include `{required}`"
        );
    }

    Ok(())
}

#[test]
fn ripr_infra_retry_is_bounded_and_gate_classified() -> Result<()> {
    let root = project_root()?;
    let gate = fs::read_to_string(root.join(".github/workflows/ripr.yml"))?;
    let retry = fs::read_to_string(root.join(".github/workflows/ripr-infra-retry.yml"))?;

    // #6807 slice 2 + #16431: the gate remains the single eviction classifier
    // and hands its verdict to the retry workflow strictly as data. Every
    // classified lane failure now leaves the file — infra-no-proof and
    // ripr-failure alike — so the consumer reads a verdict from an artifact
    // that always exists.
    let evaluate_step = workflow_step(&gate, "Evaluate routed result")
        .ok_or_else(|| anyhow!("missing evaluate step"))?;
    assert!(
        evaluate_step.contains("write_gate_classification \"infra-no-proof\"")
            && evaluate_step.contains("write_gate_classification \"ripr-failure\"")
            && evaluate_step.contains("> ripr-gate-classification.env")
            && evaluate_step.contains("head_sha=${GITHUB_SHA}")
            && evaluate_step.contains("run_id=${GITHUB_RUN_ID}")
            && evaluate_step.contains("run_attempt=${GITHUB_RUN_ATTEMPT}")
            && evaluate_step.contains("lane_job_id=${lane_job_id:-unknown}")
            && evaluate_step.contains("write_gate_classification \"configured-timeout-no-proof\"")
            && evaluate_step.contains("write_gate_classification \"cancelled-no-verdict\"")
            && evaluate_step
                .contains("preserve-lane-log-tail.sh \"$lane_log\" ripr-lane-log-tail.txt",)
            && evaluate_step.contains("lane log tail for ${lane_name}")
            && evaluate_step.contains("workflow artifact \\`ripr-lane-log-tail\\`"),
        "the ripr gate must emit every classified lane verdict as a data file for the retry workflow"
    );
    let upload_step = workflow_step(&gate, "Upload gate classification")
        .ok_or_else(|| anyhow!("missing classification upload"))?;
    assert!(
        upload_step.contains("if: failure()")
            && upload_step.contains("name: ripr-gate-classification")
            && upload_step.contains("if-no-files-found: ignore"),
        "the upload must keep tolerating the rare exits that precede any lane classification"
    );
    let lane_tail_upload = workflow_step(&gate, "Upload lane log tail")
        .ok_or_else(|| anyhow!("missing lane log tail upload"))?;
    assert!(
        lane_tail_upload.contains("if: failure()")
            && lane_tail_upload.contains("name: ripr-lane-log-tail")
            && lane_tail_upload.contains("path: ripr-lane-log-tail.txt")
            && lane_tail_upload.contains("if-no-files-found: ignore"),
        "configured-timeout diagnosis must preserve the retrieved lane log tail (#17450)"
    );

    // The retry workflow fires on completed failing ripr runs only.
    assert!(
        retry.contains("workflow_run:")
            && retry.contains("workflows: [ripr]")
            && retry.contains("types: [completed]")
            && retry.contains("github.event.workflow_run.conclusion == 'failure'"),
        "ripr-infra-retry must trigger on completed failing ripr runs"
    );
    // Bound: exactly one automatic retry; attempt 2+ takes the manual path.
    assert!(
        retry.contains("[ \"${RUN_ATTEMPT}\" != \"1\" ]"),
        "ripr-infra-retry must bound the automatic retry to run attempt 1"
    );
    // The verdict is consumed strictly as data: exact-line grep, no source,
    // and the rerun target is the event-provided run id.
    assert!(
        retry.contains("grep -qx 'classification=infra-no-proof'"),
        "ripr-infra-retry must match the classification line exactly"
    );
    assert!(
        !retry.contains("actions/checkout"),
        "ripr-infra-retry runs with actions:write on the default branch and must never check out candidate code"
    );
    assert!(
        retry.contains("RUN_ID: ${{ github.event.workflow_run.id }}")
            && retry.contains("actions/runs/${RUN_ID}/rerun-failed-jobs"),
        "ripr-infra-retry must rerun failed jobs of the event run id, not an artifact-provided id"
    );
    // Artifact/run coherence is proven by the recorded run id, not by head
    // SHA: for pull_request runs the gate's GITHUB_SHA is the evaluated
    // refs/pull/<n>/merge commit while workflow_run.head_sha is the PR branch
    // tip, so a head comparison would skip every genuine PR eviction.
    assert!(
        retry.contains("[ \"${gate_run_id}\" != \"${RUN_ID}\" ]"),
        "ripr-infra-retry must verify the classification run id matches the event run"
    );
    assert!(
        retry.contains("[ \"${gate_attempt}\" != \"${RUN_ATTEMPT}\" ]")
            && retry.contains("/attempts/${RUN_ATTEMPT}/jobs?per_page=100"),
        "retry must bind the artifact attempt and its lane job to the event attempt"
    );
    assert_eq!(
        retry_gh_token_binding()?,
        "${{ github.token }}",
        "ripr-infra-retry must bind GH_TOKEN to the production workflow token"
    );
    assert!(
        !retry.contains("[ \"${gate_head}\" != \"${HEAD_SHA}\" ]"),
        "ripr-infra-retry must not gate the retry on a head-SHA comparison (merge ref vs branch tip)"
    );

    let (missing, missing_output, missing_posted) = run_retry_case("missing", "1")?;
    if !missing.status.success()
        || !missing_output.contains("no ripr-gate-classification artifact")
        || missing_posted
    {
        bail!(
            "missing classification artifact must skip retry without arming it:\n{missing_output}"
        );
    }
    let (download_failure, download_failure_output, download_failure_posted) =
        run_retry_case("download-failure", "1")?;
    if download_failure.status.success()
        || download_failure_posted
        || !download_failure_output.contains("download_called=true")
    {
        bail!(
            "classification artifact download failure must remain an explicit failed consumer path:\n{download_failure_output}"
        );
    }
    let (corrupt, corrupt_output, corrupt_posted) = run_retry_case("corrupt", "1")?;
    if corrupt.status.success()
        || corrupt_posted
        || !corrupt_output.contains("download_called=true")
    {
        bail!("a corrupt downloaded ZIP must fail before retrying:\n{corrupt_output}");
    }
    let (missing_file, missing_file_output, missing_file_posted) =
        run_retry_case("missing-file", "1")?;
    if !missing_file.status.success()
        || !missing_file_output.contains("did not contain ripr-gate-classification.env")
        || !missing_file_output.contains("download_called=true")
        || missing_file_posted
    {
        bail!("artifact without its classification file must skip retry:\n{missing_file_output}");
    }
    let (malformed, malformed_output, malformed_posted) = run_retry_case("malformed", "1")?;
    if !malformed.status.success()
        || !malformed_output
            .contains("classification run id (invalid) does not match event run 4242")
        || !malformed_output.contains("download_called=true")
        || malformed_posted
    {
        bail!("malformed classification data must fail closed before retry:\n{malformed_output}");
    }
    let (valid, valid_output, valid_posted) = run_retry_case("valid", "1")?;
    if !valid.status.success()
        || !valid_output.contains("re-queued failed jobs of run 4242")
        || !valid_output.contains("download_called=true")
        || !valid_posted
    {
        bail!("valid classification data must reach the bounded rerun API:\n{valid_output}");
    }
    for (mode, expected) in [
        ("missing-attempt", "classification attempt (invalid)"),
        ("stale-attempt", "classification attempt (2)"),
        ("stale-job", "is not in current run attempt 1"),
        ("wrong-job-name", "lane name does not match current run attempt 1"),
        ("missing-evaluated-head", "classification lacks a valid evaluated SHA"),
        ("timeout", "classification is not infra-no-proof"),
        ("unknown-cancel", "classification is not infra-no-proof"),
    ] {
        let (outcome, output, posted) = run_retry_case(mode, "1")?;
        if !outcome.status.success() || posted || !output.contains(expected) {
            bail!("{mode} artifact must not arm an automatic retry:\n{output}");
        }
    }
    let (stale_attempt_two, stale_attempt_two_output, stale_attempt_two_posted) =
        run_retry_case("valid", "2")?;
    if !stale_attempt_two.status.success()
        || stale_attempt_two_posted
        || !stale_attempt_two_output.contains("single automatic same-head retry is exhausted")
    {
        bail!(
            "attempt-1 artifact delivered for attempt 2 must remain exhausted:\n{stale_attempt_two_output}"
        );
    }
    let (in_progress, in_progress_output, in_progress_posted) = run_retry_case_with_live(
        "valid",
        "1",
        "99001",
        Some("retry-token"),
        "retry-token",
        false,
        "in_progress",
    )?;
    if !in_progress.status.success()
        || in_progress_posted
        || !in_progress_output.contains("status in_progress")
        || !in_progress_output
            .contains("GET repos/EffortlessMetrics/perl-lsp-swarm/actions/runs/4242")
        || in_progress_output.contains(
            "POST repos/EffortlessMetrics/perl-lsp-swarm/actions/runs/4242/rerun-failed-jobs",
        )
    {
        bail!(
            "a live in-progress run returned through real jq must not arm a retry:\n{in_progress_output}"
        );
    }
    for expected_call in [
        "GET repos/EffortlessMetrics/perl-lsp-swarm/actions/runs/4242/artifacts?per_page=100",
        "GET repos/EffortlessMetrics/perl-lsp-swarm/actions/artifacts/99001/zip",
        "GET repos/EffortlessMetrics/perl-lsp-swarm/actions/runs/4242/attempts/1/jobs?per_page=100",
        "GET repos/EffortlessMetrics/perl-lsp-swarm/actions/runs/4242",
        "POST repos/EffortlessMetrics/perl-lsp-swarm/actions/runs/4242/rerun-failed-jobs",
    ] {
        if !valid_output.contains(expected_call) {
            bail!(
                "valid retry fixture did not replace and exercise production API call `{expected_call}`:\n{valid_output}"
            );
        }
    }

    let (hardcoded_id, hardcoded_id_output, hardcoded_id_posted) =
        run_retry_case_with("valid", "1", "99002", Some("retry-token"), "retry-token", true)?;
    if hardcoded_id.status.success()
        || hardcoded_id_posted
        || !hardcoded_id_output.contains("unexpected gh API URL")
    {
        bail!(
            "a hardcoded fixture artifact ID must fail against the exact production URL binding:\n{hardcoded_id_output}"
        );
    }
    let (arbitrary_token, arbitrary_token_output, arbitrary_token_posted) =
        run_retry_case_with("valid", "1", "99001", Some("arbitrary-token"), "retry-token", false)?;
    if arbitrary_token.status.success()
        || arbitrary_token_posted
        || arbitrary_token_output.contains("re-queued failed jobs")
    {
        bail!(
            "a nonempty arbitrary token must not satisfy the production token binding:\n{arbitrary_token_output}"
        );
    }
    let (exhausted, exhausted_output, exhausted_posted) = run_retry_case("valid", "2")?;
    if !exhausted.status.success()
        || !exhausted_output.contains("RIPR_GATE_VERDICT=not-proven-infra-retry-exhausted")
        || exhausted_posted
    {
        bail!("attempt two must take the loud manual NOT_PROVEN path:\n{exhausted_output}");
    }

    Ok(())
}

#[test]
fn configured_timeout_pin_matches_hosted_job_budget() -> Result<()> {
    // #16980: the classifier pins GitHub's exact 135-minute timeout
    // annotation (`2h15m0s`). If ripr-github's budget changes, the pin
    // silently stops matching and configured timeouts degrade to
    // cancelled-no-verdict. Couple them so drift fails the suite.
    let root = project_root()?;
    let workflow = fs::read_to_string(root.join(".github/workflows/ripr.yml"))?;
    let yaml: Value = serde_yaml_ng::from_str(&workflow)?;
    let minutes = yaml
        .get("jobs")
        .and_then(|jobs| jobs.get("ripr-github"))
        .and_then(|job| job.get("timeout-minutes"))
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("ripr-github timeout-minutes is missing"))?;
    assert_eq!(minutes, 135, "ripr-github budget moved; update the classifier pin with it");
    let classifier = fs::read_to_string(root.join("scripts/ci/classify-ripr-lane-termination"))?;
    assert!(
        classifier.contains("The job has exceeded the maximum execution time of 2h15m0s"),
        "classifier must pin the exact 135-minute timeout annotation"
    );
    Ok(())
}

#[test]
fn ripr_cancelled_gate_requires_current_job_timeout_annotation() -> Result<()> {
    // The steps endpoint serves the raw jobs listing; the gate projects the
    // selected lane job through first(.jobs[] | select(.name == ...)) itself,
    // so the canned body must use the API listing shape (as the #16431
    // fixtures above do), not the classifier's projected shape.
    let hosted_cancelled_steps = r#"{"total_count":1,"jobs":[{"name":"ripr+ on GitHub Hosted","id":97001,"conclusion":"cancelled","steps":[{"name":"Run RIPR","status":"in_progress","conclusion":null}]}]}"#;
    let fallback_cancelled_steps = r#"{"total_count":1,"jobs":[{"name":"ripr+ (Disk-Full Fallback)","id":88001,"conclusion":"cancelled","steps":[{"name":"Run RIPR","status":"in_progress","conclusion":null}]}]}"#;
    let steps = hosted_cancelled_steps;
    let exact = r#"[{"annotation_level":"failure","message":"The job has exceeded the maximum execution time of 2h15m0s"}]"#;
    let near_miss = r#"[{"annotation_level":"failure","message":"The job has exceeded the maximum execution time of 2h15m1s"}]"#;
    for (name, annotation, class) in [
        ("configured timeout", exact, "configured-timeout-no-proof"),
        ("near-miss timeout", near_miss, "cancelled-no-verdict"),
        ("unknown cancellation", "[]", "cancelled-no-verdict"),
    ] {
        let (outcome, output, artifact) = run_gate_with_fake_gh_logs(
            Some(""),
            "",
            0,
            0,
            GateRoute::github_cancelled(),
            GhApiControl::Valid,
            Some("gate-token"),
            0,
            30,
            annotation,
            steps,
        )?;
        if outcome.status.success()
            || !output.contains(&format!("RIPR_GATE_VERDICT={class}"))
            || !artifact.as_deref().unwrap_or("").contains(&format!("classification={class}"))
            || !artifact.as_deref().unwrap_or("").contains("run_attempt=1")
        {
            bail!(
                "{name} must block with an attempt-bound {class} receipt:\n{output}\n{artifact:?}"
            );
        }
    }
    // The log endpoint can remain unavailable for the entire cancelled-lane
    // retrieval window. Each failed request consumes 30 seconds so the old
    // shared-deadline loop would use all 240 seconds before API evidence.
    // The gate must preserve time for the exact annotation and current job.
    let (unavailable_log_outcome, unavailable_log_output, unavailable_log_artifact) =
        run_gate_with_fake_gh_logs(
            None,
            "",
            0,
            0,
            GateRoute::github_cancelled(),
            GhApiControl::Valid,
            Some("gate-token"),
            0,
            30,
            exact,
            steps,
        )?;
    if unavailable_log_outcome.status.success()
        || !unavailable_log_output.contains("RIPR_GATE_VERDICT=configured-timeout-no-proof")
        || !unavailable_log_artifact
            .as_deref()
            .unwrap_or("")
            .contains("classification=configured-timeout-no-proof")
        || !unavailable_log_artifact.as_deref().unwrap_or("").contains("evidence=api-evidence")
    {
        bail!(
            "unavailable cancelled-lane log must leave time for exact timeout API evidence:\n{unavailable_log_output}\n{unavailable_log_artifact:?}"
        );
    }
    let (outcome, output, artifact) = run_gate_with_fake_gh_logs(
        Some("quality gate failed; see receipt\n"),
        "",
        0,
        0,
        GateRoute::github_cancelled(),
        GhApiControl::Valid,
        Some("gate-token"),
        0,
        30,
        exact,
        steps,
    )?;
    if outcome.status.success()
        || !output.contains("RIPR_GATE_VERDICT=ripr-failure")
        || !artifact.as_deref().unwrap_or("").contains("classification=ripr-failure")
    {
        bail!("a genuine gap receipt must outrank a timeout annotation:\n{output}\n{artifact:?}");
    }
    // Even an inconsistent graph with a successful selected hosted lane and
    // a cancelled fallback cannot be reported as a successful proof.
    let inconsistent = GateRoute {
        router_target: "github",
        selfhosted_result: "skipped",
        github_result: "success",
        fallback_result: "cancelled",
    };
    let (outcome, output, _) = run_gate_with_fake_gh_logs(
        Some(""),
        "",
        0,
        0,
        inconsistent,
        GhApiControl::Valid,
        Some("gate-token"),
        0,
        30,
        "[]",
        fallback_cancelled_steps,
    )?;
    if outcome.status.success() || !output.contains("RIPR_GATE_VERDICT=cancelled-no-verdict") {
        bail!(
            "any cancelled evidence lane must block even with an inconsistent hosted success:\n{output}"
        );
    }
    Ok(())
}

fn fenced_block_after<'a>(content: &'a str, heading: &str) -> Option<&'a str> {
    let start = content.find(heading)?;
    let rest = &content[start..];
    let fence_start = rest.find("```bash")? + "```bash".len();
    let after_start = &rest[fence_start..];
    let body_start = after_start.strip_prefix('\n').unwrap_or(after_start);
    let fence_end = body_start.find("```")?;
    Some(&body_start[..fence_end])
}

fn section_block<'a>(content: &'a str, heading: &str) -> Option<&'a str> {
    let start = content.find(heading)?;
    let rest = &content[start..];
    let next = rest
        .lines()
        .skip(1)
        .scan(heading.len() + 1, |offset, line| {
            let current = *offset;
            *offset += line.len() + 1;
            Some((current, line))
        })
        .find_map(
            |(offset, line)| {
                if line.starts_with("## ") && line != heading { Some(offset) } else { None }
            },
        )
        .unwrap_or(rest.len());
    Some(&rest[..next])
}

fn workflow_step<'a>(content: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!("- name: {name}");
    let start = content.find(&needle)?;
    let rest = &content[start..];
    let next = rest
        .lines()
        .skip(1)
        .scan(needle.len() + 1, |offset, line| {
            let current = *offset;
            *offset += line.len() + 1;
            Some((current, line))
        })
        .find_map(
            |(offset, line)| {
                if line.trim_start().starts_with("- name:") { Some(offset) } else { None }
            },
        )
        .unwrap_or(rest.len());
    Some(&rest[..next])
}

#[test]
fn ripr_infra_classifier_is_shared_tested_and_boundary_documented()
-> Result<(), Box<dyn std::error::Error>> {
    let root = project_root()?;
    let gate = fs::read_to_string(root.join(".github/workflows/ripr.yml"))?;
    let retry = fs::read_to_string(root.join(".github/workflows/ripr-infra-retry.yml"))?;
    let classifier = fs::read_to_string(root.join("scripts/ci/classify-ripr-lane-termination"))?;
    let self_test =
        fs::read_to_string(root.join("scripts/tests/test-classify-ripr-lane-termination.sh"))?;
    let whitelist = fs::read_to_string(root.join("policy/ci-lane-whitelist.toml"))?;

    // #12563 complement to #12771: the gate must run the ONE classifier from
    // the tested script instead of an inline grep twin, and must echo its
    // machine-checkable verdict into the run log for auditability.
    assert!(
        gate.contains("bash scripts/ci/classify-ripr-lane-termination"),
        "gate must classify lane termination through the shared tested script"
    );
    assert!(
        !gate.contains("eviction_matches=$(grep -cE"),
        "inline grep classification twins the tested classifier and must not return"
    );
    for verdict in [
        "RIPR_GATE_VERDICT=infra-no-proof",
        "RIPR_GATE_VERDICT=configured-timeout-no-proof",
        "RIPR_GATE_VERDICT=ripr-failure",
        "RIPR_GATE_VERDICT=cancelled-no-verdict",
        "RIPR_GATE_VERDICT=neutral-router-skipped",
        "RIPR_GATE_VERDICT=draft-no-proof",
        "RIPR_GATE_VERDICT=router-not-success",
        "RIPR_GATE_VERDICT=success",
    ] {
        assert!(
            gate.contains(verdict),
            "every gate outcome must emit a distinctive machine-checkable verdict token"
        );
    }
    assert!(
        gate.contains("RIPR_GATE_DECISION boundary="),
        "each infra-no-proof application must document its decision boundary in the run log"
    );

    // Classifier boundary: precedence between genuine reds and teardown
    // evidence is encoded in code order, not prose.
    let gap_rule =
        classifier.find("gap_hits").ok_or("classifier must evaluate genuine gap receipts first")?;
    let infra_class = classifier
        .find("\"infra-no-proof\"")
        .ok_or("classifier must assign the infra-no-proof class")?;
    assert!(
        gap_rule < infra_class,
        "genuine gap receipt evaluation must precede any infra classification"
    );
    for marker in [
        "The runner has received a shutdown signal",
        "Process completed with exit code 143.",
        "The operation was canceled",
        "quality gate failed; see receipt",
        // #16431: annotation-only marker for the hosted-runner evictions that
        // end mid-cargo with zero in-log teardown lines.
        "lost communication with the server",
    ] {
        assert!(
            classifier.contains(marker),
            "classifier must pin its exact evidence markers: {marker}"
        );
    }

    // Responder: the exhausted retry bound surfaces NOT_PROVEN loudly rather
    // than as a silent notice.
    assert!(
        retry.contains("RIPR_GATE_VERDICT=not-proven-infra-retry-exhausted"),
        "attempt >= 2 must surface NOT_PROVEN with a machine-checkable verdict token"
    );
    assert!(
        retry.contains("[ \"${RUN_ATTEMPT}\" != \"1\" ]"),
        "the single automatic retry stays bounded to attempt 1"
    );

    // The fixture suite pins the discriminator: real failure with teardown
    // noise present still classifies ripr-failure.
    assert!(
        self_test.contains("DISCRIMINATOR: genuine gap receipt outranks later teardown marker"),
        "self-test must prove real failures are never classified infra"
    );
    assert!(
        self_test.contains("empty log fails closed to ripr-failure"),
        "self-test must prove absent evidence fails closed"
    );
    assert!(
        self_test.contains("--api-evidence") && self_test.contains("API DISCRIMINATOR core"),
        "self-test must pin the #16431 api-evidence mode and its boundary"
    );

    // Lane hygiene: the privileged responder must carry a whitelist entry.
    assert!(
        whitelist.contains("workflow = \".github/workflows/ripr-infra-retry.yml\""),
        "ripr-infra-retry must be governed by a ci-lane-whitelist entry"
    );

    Ok(())
}

#[test]
fn ripr_gate_retrieval_reaches_classifier_and_failed_fetch_fails_closed() -> Result<()> {
    let run = evaluate_run_block()?;
    let deadline_setup = workflow_step_value("ripr", "Establish gate deadline")?;
    let deadline_setup_run = deadline_setup
        .get("run")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("gate deadline setup run block is missing"))?;
    if !deadline_setup_run.contains("RIPR_GATE_TIMEOUT_SECONDS")
        || !deadline_setup_run.contains("RIPR_GATE_FINALIZATION_RESERVE_SECONDS")
        || !deadline_setup_run.contains("RIPR_GATE_DEADLINE_EPOCH")
        || !deadline_setup_run.contains("GITHUB_ENV")
    {
        bail!(
            "the gate must establish one pre-checkout deadline with an explicit finalization reserve"
        );
    }
    let timeout_prefix = "timeout --signal=TERM --kill-after=5s";
    // #16980 still routes every production call through one deadline-bounded
    // helper chain: the annotation and attempts lookups use the
    // whole-gate-deadline `bounded_gh_api` wrapper, while the lane lookup and
    // the cancelled-lane log fetch use the explicit `bounded_gh_api_until`
    // cutoff (the wrapper's own delegation is the third
    // `bounded_gh_api_until` reference).
    if run.matches("bounded_gh_api ").count() != 2
        || run.matches("bounded_gh_api_until ").count() != 3
        || run.matches(timeout_prefix).count() != 1
        || !run.contains("gate_deadline=\"${RIPR_GATE_DEADLINE_EPOCH:-}\"")
        || !run.contains("remaining_until_deadline")
        || !run.contains("trap 'finalize_on_termination; exit 1' TERM INT")
    {
        bail!(
            "all four production GitHub API calls must share one job-level deadline and bounded timeout helper"
        );
    }
    let evicted_log = concat!(
        "##[error]The runner has received a shutdown signal.\n",
        "##[error]The operation was canceled.\n"
    );
    let (success, success_output, classification) =
        run_gate_with_fake_gh(Some(evicted_log), 0, 0, GateRoute::github_failure())?;
    if success.status.success() {
        bail!("a classified lane failure must keep the gate red");
    }
    if !success_output.contains("classification=infra-no-proof")
        || !success_output.contains("RIPR_GATE_VERDICT=infra-no-proof")
        || success_output.matches(timeout_prefix).count() != 2
    {
        bail!(
            "successful log retrieval must execute both bounded API calls, reach the shared classifier, and emit the gate verdict:\n{success_output}"
        );
    }
    let classification =
        classification.ok_or_else(|| anyhow!("infra classification artifact is missing"))?;
    if !classification.contains("classification=infra-no-proof")
        || !classification.contains("run_id=4242")
    {
        bail!(
            "infra classification artifact must be written by the actual gate block:\n{classification}"
        );
    }

    let genuine_failure_log = concat!(
        "quality gate failed; see receipt target/receipts/quality/quality-gate-ripr.json\n",
        "##[error]The runner has received a shutdown signal.\n"
    );
    let (genuine, genuine_output, genuine_classification) =
        run_gate_with_fake_gh(Some(genuine_failure_log), 0, 0, GateRoute::github_failure())?;
    if genuine.status.success()
        || !genuine_output.contains("classification=ripr-failure")
        || !genuine_output.contains("RIPR_GATE_VERDICT=ripr-failure")
    {
        bail!(
            "a retrieved genuine gap must remain fail-closed even with teardown noise:\n{genuine_output}"
        );
    }
    // #16431: the classification file now always exists for classified lane
    // failures — but a genuine receipt must land in it as ripr-failure, which
    // the retry consumer never arms on.
    let genuine_classification = genuine_classification
        .ok_or_else(|| anyhow!("genuine-failure classification artifact is missing"))?;
    if genuine_classification.contains("classification=infra-no-proof")
        || !genuine_classification.contains("classification=ripr-failure")
    {
        bail!(
            "a genuine ripr failure must not be classified as infra in the retry artifact:\n{genuine_classification}"
        );
    }

    let (failed, failed_output, failed_classification) =
        run_gate_with_fake_gh(None, 0, 0, GateRoute::github_failure())?;
    if failed.status.success() {
        bail!("an unretrievable lane log must keep the gate red");
    }
    if !failed_output.contains("classification=ripr-failure")
        || !failed_output.contains("eviction classification skipped and the gate will fail closed")
        || !failed_output.contains("RIPR_GATE_VERDICT=ripr-failure")
        || failed_output.contains("verdict=infra-no-proof")
    {
        bail!(
            "failed retrieval must emit an explicit fail-closed classification and warning:\n{failed_output}"
        );
    }
    // #16431: retrieval failure alone is not teardown evidence. With no time
    // left for the API-evidence fallback, the always-written classification
    // file must carry ripr-failure so the retry consumer never arms.
    let failed_classification = failed_classification
        .ok_or_else(|| anyhow!("fail-closed classification artifact is missing"))?;
    if failed_classification.contains("classification=infra-no-proof")
        || !failed_classification.contains("classification=ripr-failure")
    {
        bail!("failed retrieval must not create an infra retry artifact:\n{failed_classification}");
    }
    // #14774: the bound is the shared deadline, not an attempt count. With the
    // 30s request model the budget is what stops the loop, so the warning must
    // be the deadline branch and the elapsed clock must read the full reserve.
    if !failed_output.contains("reached the job-level retrieval deadline")
        || !failed_output.contains("elapsed=Some(\"240\\n\")")
    {
        bail!(
            "retrieval must spend the gate's reserved budget before failing closed:\n{failed_output}"
        );
    }

    // The production shape the old five-attempt schedule could not reach
    // (#14774): a freshly evicted lane's log is not served for the first
    // minute-plus, and each failing request returns fast, so an attempt-count
    // bound gave up with most of the budget unspent. Seven fast failures then a
    // success must now classify, and must still write the retry artifact.
    let (late_log, late_output, late_classification) =
        run_gate_with_fast_failing_requests(Some(evicted_log), 0, 7, GateRoute::github_failure())?;
    if late_log.status.success() {
        bail!("an evicted lane must keep the gate red even once it is classified:\n{late_output}");
    }
    if !late_output.contains("classification=infra-no-proof")
        || !late_output.contains("RIPR_GATE_VERDICT=infra-no-proof")
        || !late_output.contains("fetch=Some(\"8\")")
    {
        bail!(
            "a log that only becomes retrievable after the old five-attempt bound must still be classified:\n{late_output}"
        );
    }
    if !late_classification
        .ok_or_else(|| anyhow!("late-retrieved classification artifact is missing"))?
        .contains("classification=infra-no-proof")
    {
        bail!("a late-retrieved eviction must still arm the bounded retry:\n{late_output}");
    }

    // The same fast-request model with a log that never arrives must still fail
    // closed and must not arm the retry — but it must exhaust the budget first.
    // #16431: after the fetch loop's fifteen attempts (227s), the API-evidence
    // fallback spends the remaining reserve on annotation/steps reads that
    // never succeed (no fixtures served), so the full 240s is spent before the
    // fail-closed verdict. The old five-attempt bound stopped at 5 attempts
    // with most of the reserve unspent, which is the defect.
    let (never, never_output, never_classification) =
        run_gate_with_fast_failing_requests(None, 0, 0, GateRoute::github_failure())?;
    if never.status.success()
        || !never_output.contains("classification=ripr-failure")
        || !never_output.contains("RIPR_GATE_VERDICT=ripr-failure")
        || never_output.contains("verdict=infra-no-proof")
    {
        bail!("an unretrievable log must fail closed without arming the retry:\n{never_output}");
    }
    // #16431 counts here too: the harness increments the lookup counter for
    // every jobs-URL hit, so `lookup` is 1 lane lookup (resolved first try)
    // plus 2 API-evidence-fallback steps-state reads spending the remaining
    // ~13s of reserve after the fetch loop's fifteen attempts (227s).
    if !never_output.contains("lookup=Some(\"3\")\nfetch=Some(\"15\")")
        || !never_output.contains("elapsed=Some(\"240\\n\")")
        || !never_output.contains("was not retrievable after 15 attempts")
        || !never_output
            .contains("API classification evidence for ripr+ on GitHub Hosted (job 97001) reached the job-level retrieval deadline")
    {
        bail!(
            "fast-failing retrieval must spend the reserve rather than stop at a fixed attempt count:\n{never_output}"
        );
    }
    let never_classification = never_classification
        .ok_or_else(|| anyhow!("fail-closed classification artifact is missing"))?;
    if never_classification.contains("classification=infra-no-proof")
        || !never_classification.contains("classification=ripr-failure")
    {
        bail!(
            "an unretrievable log with no API evidence must land as ripr-failure in the retry artifact:\n{never_classification}"
        );
    }

    // The job-id lookup has its own loop and its own pair of warning branches,
    // and nothing above can reach either: every case that drives lookup to give
    // up uses the slow 30s-request model and asserts only the terminal verdict,
    // and every fast-failing case resolves the job id on its first attempt. A
    // change that fixed only the fetch loop would still pass all of them. So
    // pin the lookup phase directly (#14774): fast failures that never resolve
    // a job id must spend the same reserved budget the fetch phase does —
    // fifteen attempts reaching the full 240s, where the old five-attempt
    // schedule stopped with most of the reserve unspent — and must report the
    // deadline branch rather than the attempt-count branch.
    let (lookup_never, lookup_never_output, lookup_never_classification) =
        run_gate_with_fast_failing_requests(None, 99, 0, GateRoute::github_failure())?;
    if lookup_never.status.success()
        || !lookup_never_output.contains("classification=ripr-failure")
        || !lookup_never_output.contains("RIPR_GATE_VERDICT=ripr-failure")
        || lookup_never_output.contains("verdict=infra-no-proof")
    {
        bail!(
            "an unresolvable job id must fail closed without arming the retry:\n{lookup_never_output}"
        );
    }
    let lookup_never_classification = lookup_never_classification
        .ok_or_else(|| anyhow!("fail-closed classification artifact is missing"))?;
    if lookup_never_classification.contains("classification=infra-no-proof")
        || !lookup_never_classification.contains("classification=ripr-failure")
    {
        bail!(
            "an unresolvable job id must land as ripr-failure in the retry artifact:\n{lookup_never_classification}"
        );
    }
    if !lookup_never_output.contains("lookup=Some(\"15\")")
        || !lookup_never_output.contains("fetch=None")
        || !lookup_never_output.contains("elapsed=Some(\"240\\n\")")
        || !lookup_never_output
            .contains("job id for ripr+ on GitHub Hosted reached the job-level retrieval deadline")
    {
        bail!(
            "fast-failing job-id lookup must spend the reserve and report the deadline branch, not a fixed attempt count:\n{lookup_never_output}"
        );
    }

    // Exercise the maximum-duration path with a deterministic virtual clock:
    // lookup succeeds only on its fifth attempt, then the fetch phase reaches
    // the shared deadline before a second slow request can complete. This is
    // an elapsed-budget oracle, not an instantaneous timeout/sleep shim.
    let (budget_exhausted, budget_output, budget_classification) =
        run_gate_with_fake_gh(Some(evicted_log), 4, 4, GateRoute::github_failure())?;
    if budget_exhausted.status.success()
        || !budget_output.contains("job-level retrieval deadline")
        || !budget_output.contains("RIPR_GATE_VERDICT=ripr-failure")
        || !budget_output.contains("lookup=Some(\"5\")")
        || !budget_output.contains("fetch=Some(\"1\")")
        || !budget_output.contains("elapsed=Some(\"240\\n\")")
        || budget_output.matches(timeout_prefix).count() != 7
    {
        bail!(
            "the maximum lookup-plus-fetch duration must stop at the shared budget and preserve the fail-closed terminal verdict:\n{budget_output}"
        );
    }
    let budget_classification = budget_classification
        .ok_or_else(|| anyhow!("fail-closed classification artifact is missing"))?;
    if budget_classification.contains("classification=infra-no-proof")
        || !budget_classification.contains("classification=ripr-failure")
    {
        bail!(
            "an exhausted budget must land as ripr-failure in the retry artifact:\n{budget_classification}"
        );
    }

    let (retried, retried_output, retried_classification) =
        run_gate_with_fake_gh(Some(evicted_log), 1, 1, GateRoute::github_failure())?;
    if retried.status.success()
        || !retried_output.contains("classification=infra-no-proof")
        || !retried_output.contains("lookup=Some(\"2\")\nfetch=Some(\"2\")")
    {
        bail!(
            "transient lookup and log-fetch failures must recover before classification:\n{retried_output}"
        );
    }
    if !retried_classification
        .ok_or_else(|| anyhow!("retried classification artifact is missing"))?
        .contains("classification=infra-no-proof")
    {
        bail!("retried successful evidence must produce an infra classification artifact");
    }

    // Model setup consuming most of the pre-reserved retrieval interval and a
    // non-cooperative request being terminated by TERM/kill-after. The gate must
    // still emit its fail-closed verdict, and #16431 keeps the classification
    // file red rather than absent.
    let (delayed, delayed_output, delayed_classification) =
        run_gate_after_delayed_setup(Some(evicted_log), GateRoute::github_failure(), 190)?;
    if delayed.status.success()
        || !delayed_output.contains("job-level retrieval deadline")
        || !delayed_output.contains("RIPR_GATE_VERDICT=ripr-failure")
        || !delayed_output.contains("fetch=None")
        || !delayed_output.contains(" 20s gh api")
        || delayed_output.matches(timeout_prefix).count() != 2
    {
        bail!(
            "delayed setup and a terminated non-cooperative request must preserve the fail-closed terminal verdict:\n{delayed_output}"
        );
    }
    let delayed_classification = delayed_classification
        .ok_or_else(|| anyhow!("fail-closed classification artifact is missing"))?;
    if delayed_classification.contains("classification=infra-no-proof")
        || !delayed_classification.contains("classification=ripr-failure")
    {
        bail!(
            "a deadline-terminated retrieval must land as ripr-failure in the retry artifact:\n{delayed_classification}"
        );
    }

    // #16431: when the lane log never becomes retrievable, the gate must not
    // give up while the lane job's own API evidence still carries positive
    // platform-teardown markers. The log fetch fails forever, but the
    // check-run annotations carry the hosted-runner lost-communication notice
    // measured on runs 35444262230 / 35501271465 (that eviction class ends
    // mid-cargo with zero in-log markers), so the classifier arms
    // infra-no-proof from API-side evidence alone and the bounded retry can
    // fire. The steps projection runs through the real selector against a
    // jobs listing that again lists the stale job first.
    let lost_communication_annotations = r#"[{"annotation_level":"failure","message":"The hosted runner lost communication with the server. Anything in your workflow that terminates the runner process, starves it for CPU/Memory, or blocks its network access can cause this error."}]"#;
    let concluded_steps = r#"{"total_count":2,"jobs":[{"name":"ripr+ stale job","id":11111,"conclusion":"success","steps":[]},{"name":"ripr+ on GitHub Hosted","id":97001,"conclusion":"failure","steps":[{"name":"Generate review guidance","status":"completed","conclusion":"failure"},{"name":"Complete job","status":"completed","conclusion":"success"}]}]}"#;
    let (api_classified, api_output, api_classification) = run_gate_with_fake_gh_logs(
        None,
        "##[error]The runner has received a shutdown signal.\n",
        0,
        0,
        GateRoute::github_failure(),
        GhApiControl::Valid,
        Some("gate-token"),
        0,
        2,
        lost_communication_annotations,
        concluded_steps,
    )?;
    if api_classified.status.success()
        || !api_output.contains("classification=infra-no-proof")
        || !api_output.contains("RIPR_GATE_VERDICT=infra-no-proof")
        || !api_output.contains("lost_communication_matches=1")
        || !api_output.contains("lane_job_conclusion=failure")
        || !api_output.contains("annotations_read=true")
        || !api_output.contains("fetch=Some(\"15\")")
    {
        bail!(
            "an evicted lane whose annotations carry the lost-communication notice must classify from API evidence:\n{api_output}"
        );
    }
    if !api_classification
        .ok_or_else(|| anyhow!("api-evidence classification artifact is missing"))?
        .contains("classification=infra-no-proof")
    {
        bail!("api-side teardown evidence must arm the bounded retry:\n{api_output}");
    }

    // The steps-state shape of the same eviction class: annotations hold
    // nothing, but the lane failed while a step it had started never
    // concluded — a runner that died before it could print anything.
    let stuck_steps = r#"{"total_count":2,"jobs":[{"name":"ripr+ stale job","id":11111,"conclusion":"success","steps":[]},{"name":"ripr+ on GitHub Hosted","id":97001,"conclusion":"failure","steps":[{"name":"Set up job","status":"completed","conclusion":"success"},{"name":"Generate review guidance","status":"in_progress","conclusion":null},{"name":"Enforce new RIPR gap quality gate","status":"pending","conclusion":null}]}]}"#;
    let (api_steps_classified, api_steps_output, api_steps_classification) =
        run_gate_with_fake_gh_logs(
            None,
            "##[error]The runner has received a shutdown signal.\n",
            0,
            0,
            GateRoute::github_failure(),
            GhApiControl::Valid,
            Some("gate-token"),
            0,
            2,
            "[]",
            stuck_steps,
        )?;
    if api_steps_classified.status.success()
        || !api_steps_output.contains("classification=infra-no-proof")
        || !api_steps_output.contains("RIPR_GATE_VERDICT=infra-no-proof")
        || !api_steps_output.contains("stuck_in_progress_steps=1")
        || !api_steps_output.contains("lane_job_conclusion=failure")
        || !api_steps_output.contains("lost_communication_matches=0")
    {
        bail!(
            "a failed lane with an unconcluded step must classify from its steps state:\n{api_steps_output}"
        );
    }
    if !api_steps_classification
        .ok_or_else(|| anyhow!("steps-state classification artifact is missing"))?
        .contains("classification=infra-no-proof")
    {
        bail!("steps-state teardown evidence must arm the bounded retry:\n{api_steps_output}");
    }

    // Negative control on the same endpoints: readable evidence with no
    // teardown marker anywhere — every step concluded, empty annotations —
    // is absence of evidence, not positive evidence, and must land as
    // ripr-failure in the classification artifact.
    let (api_negative, api_negative_output, api_negative_classification) =
        run_gate_with_fake_gh_logs(
            None,
            "##[error]The runner has received a shutdown signal.\n",
            0,
            0,
            GateRoute::github_failure(),
            GhApiControl::Valid,
            Some("gate-token"),
            0,
            2,
            "[]",
            concluded_steps,
        )?;
    if api_negative.status.success()
        || !api_negative_output.contains("classification=ripr-failure")
        || !api_negative_output.contains("RIPR_GATE_VERDICT=ripr-failure")
        || api_negative_output.contains("verdict=infra-no-proof")
    {
        bail!(
            "api evidence without any teardown marker must stay fail-closed:\n{api_negative_output}"
        );
    }
    let api_negative_classification = api_negative_classification
        .ok_or_else(|| anyhow!("negative api-evidence classification artifact is missing"))?;
    if api_negative_classification.contains("classification=infra-no-proof")
        || !api_negative_classification.contains("classification=ripr-failure")
    {
        bail!(
            "marker-free api evidence must land as ripr-failure in the retry artifact:\n{api_negative_classification}"
        );
    }

    let partial_teardown = "##[error]The runner has received a shutdown signal.\n";
    let genuine_after_partial =
        "quality gate failed; see receipt target/receipts/quality/quality-gate-ripr.json\n";
    let (reused, reused_output, reused_classification) = run_gate_with_fake_gh_logs(
        Some(genuine_after_partial),
        partial_teardown,
        0,
        1,
        GateRoute::github_failure(),
        GhApiControl::Valid,
        Some("gate-token"),
        0,
        30,
        "",
        "",
    )?;
    if reused.status.success()
        || !reused_output.contains("classification=ripr-failure")
        || !reused_output.contains("gap_receipt_matches=1")
        || !reused_output.contains("shutdown_signal_matches=0")
        || !reused_output.contains("log_lines_scanned=1")
        || !reused_output.contains("fetch=Some(\"2\")")
        || !reused_output.contains("fetch_urls=Some(\"97001\\n97001\\n\")")
        || reused_classification.is_none()
    {
        bail!(
            "a failed partial teardown fetch followed by a distinct genuine-gap log must truncate and reclassify the buffer:\n{reused_output}"
        );
    }
    // #16431: a genuine receipt keeps the classification file red — the retry
    // consumer greps classification=infra-no-proof and never arms on it.
    if !reused_classification
        .ok_or_else(|| anyhow!("ripr-failure classification artifact is missing"))?
        .contains("classification=ripr-failure")
    {
        bail!(
            "a genuine receipt must land in the classification artifact as ripr-failure:\n{reused_output}"
        );
    }

    {
        let route = GateRoute {
            router_target: "selfhosted",
            selfhosted_result: "failure",
            github_result: "skipped",
            fallback_result: "skipped",
        };
        let expected_job_id = "53001";
        let expected_lane_name = "ripr+ on Self-Hosted (rust-standard)";
        let (self_hosted, output, artifact) =
            run_gate_with_fake_gh(Some(evicted_log), 0, 0, route)?;
        let artifact = artifact.ok_or_else(|| anyhow!("selfhosted classification is missing"))?;
        if self_hosted.status.success()
            || !output.contains("classification=infra-no-proof")
            || !output.contains("RIPR_GATE_VERDICT=infra-no-proof")
            || !output.contains("lookup=Some(\"1\")\nfetch=Some(\"1\")")
            || !artifact.contains(&format!("lane_name={expected_lane_name}"))
            || !artifact.contains(&format!("lane_job_id={expected_job_id}"))
        {
            bail!(
                "selfhosted runner failure must select its job, classify its downloaded log, and publish the retry artifact:\n{output}\n{artifact}"
            );
        }
    }

    let fallback_execution = run_fallback_path(false)?;
    let fallback_execution_output = &fallback_execution.transcript;
    let fallback_result = fallback_execution.decision()?;
    if !fallback_execution.output.status.success()
        || fallback_result != "success"
        || !fallback_execution_output.contains(&fallback_quality_gate_command(false))
        || !fallback_execution_output.contains(&fallback_quality_gate_command(true))
        || !fallback_execution_output.contains("quality_receipt=Some(")
    {
        bail!(
            "fallback wiring must bind checkout/evidence/quality-gate commands exactly without turning shim success into proof:\n{fallback_execution_output}"
        );
    }
    let fallback_route = GateRoute {
        router_target: "selfhosted",
        selfhosted_result: "failure",
        github_result: "skipped",
        fallback_result,
    };
    let (fallback, fallback_output, fallback_artifact) =
        run_gate_with_fake_gh(None, 0, 0, fallback_route)?;
    if !fallback.status.success()
        || !fallback_output.contains("Self-hosted disk preflight failed")
        || !fallback_output.contains("lookup=None\nfetch=None")
        || fallback_artifact.is_some()
    {
        bail!(
            "successful disk-full fallback must skip primary-log retrieval that nothing would read (the verdict path only warns), emit the fallback warning, and take the fallback route without a retry artifact:\n{fallback_output}"
        );
    }
    let fallback_failure_execution = run_fallback_path(true)?;
    let fallback_failure_execution_output = &fallback_failure_execution.transcript;
    let fallback_failure_result = fallback_failure_execution.decision()?;
    if fallback_failure_execution.output.status.success()
        || fallback_failure_result != "failure"
        || !fallback_failure_execution_output.contains(&fallback_quality_gate_command(false))
        || !fallback_failure_execution_output.contains("quality_receipt=Some(")
    {
        bail!(
            "fallback failure result must come from the executed quality-gate path:\n{fallback_failure_execution_output}"
        );
    }
    let fallback_failure_route = GateRoute {
        router_target: "selfhosted",
        selfhosted_result: "failure",
        github_result: "skipped",
        fallback_result: fallback_failure_result,
    };
    let (fallback_failure, fallback_failure_output, fallback_failure_artifact) =
        run_gate_with_fake_gh(Some(evicted_log), 0, 0, fallback_failure_route)?;
    let fallback_failure_artifact = fallback_failure_artifact
        .ok_or_else(|| anyhow!("fallback failure classification artifact is missing"))?;
    if fallback_failure.status.success()
        || !fallback_failure_output.contains("RIPR_GATE_VERDICT=infra-no-proof")
        || !fallback_failure_output.contains("fetch_urls=Some(\"88001\\n\")")
        || !fallback_failure_artifact.contains("lane_name=ripr+ (Disk-Full Fallback)")
        || !fallback_failure_artifact.contains("lane_job_id=88001")
    {
        bail!(
            "fallback failure must select and classify the fallback job rather than a stale primary job:\n{fallback_failure_output}\n{fallback_failure_artifact}"
        );
    }

    for (name, control, token) in [
        ("wrong repository", GhApiControl::WrongRepository, Some("gate-token")),
        ("wrong run", GhApiControl::WrongRun, Some("gate-token")),
        ("wrong log job", GhApiControl::WrongLogJob, Some("gate-token")),
        ("missing token", GhApiControl::MissingToken, None),
    ] {
        let (negative, output, artifact) = run_gate_with_fake_gh_logs(
            Some(evicted_log),
            "##[error]The runner has received a shutdown signal.\n",
            0,
            0,
            GateRoute::github_failure(),
            control,
            token,
            0,
            30,
            "",
            "",
        )?;
        // #16431: the classification file now exists for every classified lane
        // failure, but a wrong-repository/wrong-run/wrong-job/auth failure
        // must land in it as ripr-failure — nothing that arms the retry.
        let artifact = artifact
            .ok_or_else(|| anyhow!("{name} negative control must still classify as data"))?;
        if negative.status.success()
            || artifact.contains("classification=infra-no-proof")
            || !artifact.contains("classification=ripr-failure")
        {
            bail!(
                "{name} API/auth negative control must fail closed without an infra classification:\n{output}\n{artifact}"
            );
        }
        if !output.contains("RIPR_GATE_VERDICT=ripr-failure") {
            bail!("{name} negative control did not reach the fail-closed gate verdict:\n{output}");
        }
    }

    Ok(())
}

#[path = "support/draft_routed_result.rs"]
mod draft_routed_result;

#[test]
fn ripr_draft_result_is_not_proof() -> Result<(), Box<dyn std::error::Error>> {
    draft_routed_result::check_contract(
        &project_root()?.join(".github/workflows/ripr.yml"),
        "ripr",
        "RIPR_GATE_VERDICT=draft-no-proof",
    )
}

fn workflow_job_env_value(job_name: &str, env_key: &str) -> Result<String> {
    let root = project_root()?;
    let workflow = fs::read_to_string(root.join(".github/workflows/ripr.yml"))?;
    let yaml: Value = serde_yaml_ng::from_str(&workflow)?;
    let jobs = yaml
        .get("jobs")
        .and_then(Value::as_mapping)
        .ok_or_else(|| anyhow!("ripr.yml has no jobs mapping"))?;
    let job = jobs
        .get(Value::String(job_name.into()))
        .ok_or_else(|| anyhow!("ripr.yml has no {job_name} job"))?;
    job.get("env")
        .and_then(Value::as_mapping)
        .and_then(|env| env.get(Value::String(env_key.into())))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("{job_name} env has no {env_key}"))
}

// #15498: ripr 0.10.0 tightened the built-in diff-index refusal from 1600
// files (0.9.0) to 800. Every producer lane must therefore pin the
// admission boundary explicitly and pair it with a container budget measured
// to hold it (1600-file closures indexed inside 6g => <=3.75 MB/file, so
// 2560 files needs ~9.6 GB inside a 14g container; the self-hosted lane's
// larger envelope holds the 2560 pair with headroom).
#[test]
fn hosted_ripr_lanes_pin_the_diff_index_boundary_with_a_measured_budget() -> Result<()> {
    let root = project_root()?;
    let workflow = fs::read_to_string(root.join(".github/workflows/ripr.yml"))?;

    let hosted_cap = workflow_job_env_value("ripr-fallback", "RIPR_MAX_DIFF_INDEX_FILES")?;
    ensure!(
        hosted_cap == "2560",
        "ripr-fallback must pin RIPR_MAX_DIFF_INDEX_FILES=2560 explicitly; found {hosted_cap:?}.          Without the pin the lane inherits the CLI's built-in default, which ripr 0.10.0          silently tightened from 1600 to 800 (#15498)"
    );
    // #19499: admission and partial-selection budgets must select the whole
    // admitted diff, and the findings array must remain complete. The
    // advisory-guidance ceiling stays explicit because raising it produces a
    // time-unbounded canonical analysis, not a bounded completed pass. An env
    // entry without the matching Docker transport would be inert on the lane.
    for (key, value) in [
        ("RIPR_MAX_DIFF_CHANGED_RUST_LINES", "16000"),
        ("RIPR_PARTIAL_DIFF_LINE_BUDGET", "16000"),
        ("RIPR_PARTIAL_DIFF_FILE_BUDGET", "2560"),
        ("RIPR_CHECK_FINDINGS_BYTES", "0"),
        ("RIPR_REVIEW_GUIDANCE_MAX_INDEX_FILES", "1200"),
    ] {
        let actual = workflow_job_env_value("ripr-github", key)?;
        ensure!(actual == value, "ripr-github must pin {key}={value} explicitly; found {actual:?}");
    }
    for lane in ["ripr-selfhosted"] {
        let cap = workflow_job_env_value(lane, "RIPR_MAX_DIFF_INDEX_FILES")?;
        ensure!(
            cap == "2560",
            "{lane} must pin RIPR_MAX_DIFF_INDEX_FILES=2560 explicitly; found {cap:?}.              Without the pin the capable lane inherits the CLI default (800), moving the              fail-closed boundary onto self-hosted as soon as a large closure routes there (#15498)"
        );
    }

    let script = workflow_step(&workflow, "Generate PR evidence")
        .ok_or_else(|| anyhow!("missing Generate PR evidence step"))?;
    for expected in [
        "-e RIPR_MAX_DIFF_INDEX_FILES=2560",
        "-e RIPR_MAX_DIFF_CHANGED_RUST_LINES=16000",
        "-e RIPR_PARTIAL_DIFF_LINE_BUDGET=16000",
        "-e RIPR_PARTIAL_DIFF_FILE_BUDGET=2560",
        "-e RIPR_CHECK_FINDINGS_BYTES=0",
        "-e RIPR_REVIEW_GUIDANCE_MAX_INDEX_FILES=1200",
    ] {
        ensure!(
            active_run_command_offset(&script, expected).is_some(),
            "ripr-github's hosted producer must transport {expected:?} as an active command, not a comment or echoed string"
        );
    }
    for expected in ["--memory=14g", "--memory-swap=14g", "docker_memory=14g"] {
        ensure!(
            script.contains(expected),
            "ripr-github's hosted producer must carry {expected:?}; the admission boundary and              the container budget are one measured pair (#15498)"
        );
    }
    for disabled in [
        script.replacen("-e RIPR_CHECK_FINDINGS_BYTES=0", "# -e RIPR_CHECK_FINDINGS_BYTES=0", 1),
        script.replacen("-e RIPR_CHECK_FINDINGS_BYTES=0", "echo -e RIPR_CHECK_FINDINGS_BYTES=0", 1),
    ] {
        ensure!(
            active_run_command_offset(&disabled, "-e RIPR_CHECK_FINDINGS_BYTES=0").is_none(),
            "commented or echoed findings-budget transport must fail the workflow contract"
        );
    }
    ensure!(
        !script.contains("--memory=6g") && !script.contains("RIPR_MAX_DIFF_INDEX_FILES=1600"),
        "stale 6g/1600 hosted budgets must not survive beside the measured 14g/2560 pair"
    );
    for measurement_key in [
        "index_limit",
        "changed_rust_line_limit",
        "partial_line_budget",
        "partial_file_budget",
        "findings_byte_budget",
        "review_guidance_max_index_files",
    ] {
        ensure!(
            script.contains(&format!("{measurement_key}=")),
            "ripr-measurement-config.txt must record {measurement_key}"
        );
    }

    // #15082/#15028: the review-guidance pass on a new-crate diff no longer
    // completes in 600s on the hosted lane, so the gate failed closed on an
    // incomplete receipt while 64-67 mechanical seams went unadjudicated.
    // Both hosted lanes must carry the raised bound; the self-hosted 210s
    // lanes are intentionally untouched.
    for lane in ["ripr-github", "ripr-fallback"] {
        // Job-scoped on purpose: workflow_step would return the first
        // matching step in the file, so both iterations would inspect
        // ripr-github and ripr-fallback could silently miss the bound.
        let guidance = workflow_run_block(lane, "Generate review guidance")?;
        // Token-aware on purpose: a substring match would also accept a
        // longer value, silently unenforcing the bound.
        let bound = guidance
            .split_whitespace()
            .skip_while(|token| *token != "--timeout-seconds")
            .nth(1)
            .ok_or_else(|| {
                anyhow!("{lane}'s review-guidance pass carries no --timeout-seconds value")
            })?;
        ensure!(
            bound == "3600",
            "{lane}'s review-guidance pass must carry --timeout-seconds 3600; found {bound:?}.              The 600s and 1800s bounds each failed closed on large-closure diffs (#15082, #15028, #14897)"
        );
    }
    let count = workflow
        .lines()
        .filter(|line| {
            line.split_whitespace()
                .skip_while(|token| *token != "--timeout-seconds")
                .nth(1)
                .is_some_and(|value| value == "3600")
        })
        .count();
    ensure!(
        count == 2,
        "exactly the two hosted lanes must carry the 3600s guidance bound; found {count}"
    );
    Ok(())
}

#[test]
fn hosted_raw_check_completeness_fails_closed() -> Result<()> {
    require_real_jq()?;
    let root = project_root()?;
    let producer = workflow_run_block("ripr-github", "Generate PR evidence")?;
    let guard = "bash scripts/ci/require-complete-ripr-check.sh target/ripr/pr/raw-check.json";
    let validation = "cargo xtask ripr-pr --base \"$base_arg\" --head \"$RIPR_EVALUATED_SHA\" --pr-head \"$PR_HEAD_SHA\" --check";
    let guard_offset = active_run_command_offset(&producer, guard).ok_or_else(|| {
        anyhow!("hosted producer must guard the raw-check document with an active command")
    })?;
    let validation_offset = active_run_command_offset(&producer, validation)
        .ok_or_else(|| anyhow!("hosted receipt validation must be an active command"))?;
    ensure!(
        guard_offset < validation_offset,
        "raw-check completeness must precede receipt validation"
    );
    for disabled in [
        producer.replacen(guard, &format!("# {guard}"), 1),
        producer.replacen(guard, &format!("echo {guard}"), 1),
    ] {
        ensure!(
            active_run_command_offset(&disabled, guard).is_none(),
            "commented or echoed raw-check guard must fail the workflow contract"
        );
    }

    let sandbox = tempfile::tempdir()?;
    let raw_check = sandbox.path().join("raw-check.json");
    let controls = [
        ("optional completeness fields absent", r#"{"summary":{}}"#, true),
        (
            "explicit complete evidence",
            r#"{"run_limitations":[],"analysis_scope":{"gate_eligibility":"eligible","downstream_consumable":true},"analysis_outcome":{"document_complete":true}}"#,
            true,
        ),
        (
            "unconsumable findings document",
            r#"{"run_limitations":[{"kind":"limited_findings_bound","downstream_consumable":false}]}"#,
            false,
        ),
        ("malformed run limitations", r#"{"run_limitations":false}"#, false),
        (
            "unconsumable analysed scope",
            r#"{"analysis_scope":{"downstream_consumable":false}}"#,
            false,
        ),
        (
            "ineligible analysed scope",
            r#"{"analysis_scope":{"gate_eligibility":"ineligible"}}"#,
            false,
        ),
        ("incomplete document", r#"{"analysis_outcome":{"document_complete":false}}"#, false),
        (
            "multiple documents cannot hide a failing first document",
            r#"{"analysis_outcome":{"document_complete":false}}{"analysis_outcome":{"document_complete":true}}"#,
            false,
        ),
        ("emitted null run limitations", r#"{"run_limitations":null}"#, false),
        ("emitted null analysed scope", r#"{"analysis_scope":null}"#, false),
        (
            "emitted null scope consumability",
            r#"{"analysis_scope":{"downstream_consumable":null}}"#,
            false,
        ),
        (
            "emitted null scope eligibility",
            r#"{"analysis_scope":{"gate_eligibility":null}}"#,
            false,
        ),
        ("emitted null analysis outcome", r#"{"analysis_outcome":null}"#, false),
        (
            "emitted null document completeness",
            r#"{"analysis_outcome":{"document_complete":null}}"#,
            false,
        ),
        ("malformed raw check", r#"{"summary":"#, false),
    ];
    for (label, contents, expected_success) in controls {
        fs::write(&raw_check, contents)?;
        let output = Command::new(bash_executable())
            .args(["--noprofile", "--norc"])
            .arg(root.join("scripts/ci/require-complete-ripr-check.sh"))
            .arg(&raw_check)
            .output()
            .with_context(|| format!("running raw-check control: {label}"))?;
        ensure!(
            output.status.success() == expected_success,
            "{label}: expected success={expected_success}, got {output:?}"
        );
        if !expected_success {
            ensure!(output.status.code() == Some(1), "{label}: must fail closed with exit 1");
        }
    }
    Ok(())
}
