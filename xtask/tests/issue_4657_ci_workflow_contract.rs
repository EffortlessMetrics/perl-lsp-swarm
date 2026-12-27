//! Regression contracts for the CI hardening in issue #4657.

use std::fs;
use std::path::PathBuf;

const CACHE_HARNESS_COMMAND: &str =
    "        run: cargo test -p xtask --test direct_command_guidance --locked -- --nocapture";
const CACHE_HARNESS_STEP: &str =
    "      - name: Direct command guidance contract (required merge surface)";
const WORKFLOW_POLICY_COMMAND: &str =
    "        run: cargo test -p xtask --bin xtask --locked -- workflow_policy_lint";
const WORKFLOW_POLICY_STEP: &str =
    "      - name: Workflow policy CLI wiring (required merge surface)";
const REQUIRED_JOB_IF: &str = "    if: needs.draft-pr-check.outputs.run_ci == 'true' && needs.preflight-latest-check.outputs.is_latest == 'true'";

use serde_yaml_ng::Value;

fn project_root() -> Result<PathBuf, Box<dyn std::error::Error>> {
    Ok(PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or("CARGO_MANIFEST_DIR has no parent")?
        .to_path_buf())
}

/// Extract one gate row from `.ci/gate-policy.yaml`.
///
/// Gates are two-space-indented `- name:` list entries under `gates:`; the
/// block runs until the next sibling entry. Returns `None` when the gate is
/// absent so callers can fail loudly rather than assert against an empty
/// string.
fn policy_gate_block<'a>(policy: &'a str, gate: &str) -> Option<&'a str> {
    let header = format!("\n  - name: {gate}\n");
    let start = policy.find(&header)? + 1;
    let rest = &policy[start..];
    let body_offset = rest.find('\n')? + 1;
    let end = rest[body_offset..]
        .match_indices('\n')
        .find(|(idx, _)| {
            let line = &rest[body_offset + idx + 1..];
            // Next sibling gate row: exactly two spaces of indent, `- name:`.
            line.starts_with("  - name:")
        })
        .map_or(rest.len(), |(idx, _)| body_offset + idx + 1);
    Some(&rest[..end])
}

/// Extract one top-level job block from a workflow file.
///
/// Jobs are keyed at two-space indentation under `jobs:`; the block runs until
/// the next key at that same indentation. Returns `None` when the job is absent
/// so callers can fail loudly rather than assert against an empty string.
fn job_block<'a>(workflow: &'a str, job: &str) -> Option<&'a str> {
    let header = format!("\n  {job}:\n");
    let start = workflow.find(&header)? + 1;
    let rest = &workflow[start..];
    let body_offset = rest.find('\n')? + 1;
    let end = rest[body_offset..]
        .match_indices('\n')
        .find(|(idx, _)| {
            let line = &rest[body_offset + idx + 1..];
            // Next top-level job: exactly two spaces of indent, then content.
            line.starts_with("  ") && !line.starts_with("   ") && !line.starts_with("  #")
        })
        .map_or(rest.len(), |(idx, _)| body_offset + idx + 1);
    Some(&rest[..end])
}

fn yaml_key(line: &str) -> Option<&str> {
    let (key, _) = line.trim_start().split_once(':')?;
    Some(key.trim().trim_matches(['\"', '\'']))
}

fn cache_harness_wiring(workflow: &str) -> Result<(), &'static str> {
    required_step_wiring(workflow, CACHE_HARNESS_STEP, CACHE_HARNESS_COMMAND)
}

fn required_step_wiring(
    workflow: &str,
    expected_step: &str,
    expected_command: &str,
) -> Result<(), &'static str> {
    let job = job_block(workflow, "check-all-targets").ok_or("required job is absent")?;
    if job.lines().filter(|line| *line == REQUIRED_JOB_IF).count() != 1 {
        return Err("required job reachability changed");
    }
    if job.lines().any(|line| {
        line.starts_with("    ")
            && !line.starts_with("      ")
            && yaml_key(line) == Some("continue-on-error")
    }) {
        return Err("required job became optional");
    }

    let shared_producer = matches!(expected_step, CACHE_HARNESS_STEP | WORKFLOW_POLICY_STEP);
    let contract_command = expected_command
        .trim_start()
        .strip_prefix("run: ")
        .ok_or("expected command must use a run field")?;
    let expected_step =
        if shared_producer { "      - name: Required merge surface" } else { expected_step };
    let expected_command = if shared_producer {
        "        run: bash scripts/ci/required-merge-surface.sh"
    } else {
        expected_command
    };

    let lines = job.lines().collect::<Vec<_>>();
    let starts = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| line.starts_with("      - ").then_some(index))
        .collect::<Vec<_>>();
    let matching = starts
        .iter()
        .enumerate()
        .filter_map(|(position, start)| {
            let end = starts.get(position + 1).copied().unwrap_or(lines.len());
            let step = &lines[*start..end];
            (step.first() == Some(&expected_step)).then_some(step)
        })
        .collect::<Vec<_>>();
    let [step] = matching.as_slice() else {
        return Err("required contract step must be unique");
    };
    let run_fields = step
        .iter()
        .filter(|line| {
            line.starts_with("        ")
                && !line.starts_with("          ")
                && yaml_key(line) == Some("run")
        })
        .collect::<Vec<_>>();
    if run_fields.len() != 1 || *run_fields[0] != expected_command {
        return Err("required contract run command changed");
    }
    if shared_producer {
        let producer = fs::read_to_string(
            project_root()
                .map_err(|_| "workspace root is missing")?
                .join("scripts/ci/required-merge-surface.sh"),
        )
        .map_err(|_| "shared required merge-surface producer is missing")?;
        if !producer.contains(contract_command.trim_start()) {
            return Err("required command is missing from the shared producer");
        }
    }
    if step.iter().any(|line| {
        line.starts_with("        ")
            && !line.starts_with("          ")
            && matches!(yaml_key(line), Some("if" | "continue-on-error"))
    }) {
        return Err("required contract step became conditional or optional");
    }
    Ok(())
}

#[test]
fn malformed_required_command_shape_returns_an_error() -> Result<(), Box<dyn std::error::Error>> {
    let ci =
        fs::read_to_string(project_root()?.join(".github/workflows/ci.yml"))?.replace("\r\n", "\n");
    assert_eq!(
        required_step_wiring(&ci, CACHE_HARNESS_STEP, "cargo test -p xtask --locked"),
        Err("expected command must use a run field")
    );
    Ok(())
}

/// Shards select helper binaries in their gate commands. PR Smoke's focused
/// integration consumer builds every binary inside its own shorter watchdog,
/// so its package-wide preparation is retained. Full compile proof is separate.
fn runner_warmup_wiring(workflow: &str) -> Result<(), Box<dyn std::error::Error>> {
    let parsed: Value = serde_yaml_ng::from_str(workflow)?;
    for (job_name, consumer_name, expected_command) in [
        ("pr-smoke", "Resolve immutable CI subject", "cargo build -p xtask --locked"),
        (
            "merge-gate-shards",
            "Run merge-gate shard with receipts",
            "cargo build -p xtask --bin xtask --locked",
        ),
    ] {
        let steps = parsed
            .get("jobs")
            .and_then(|jobs| jobs.get(job_name))
            .and_then(|job| job.get("steps"))
            .and_then(Value::as_sequence)
            .ok_or("xtask consumer has no steps")?;
        let warmups = steps
            .iter()
            .enumerate()
            .filter(|(_, step)| step.get("name").and_then(Value::as_str) == Some("Warm xtask"))
            .collect::<Vec<_>>();
        let [(warmup_index, warmup)] = warmups.as_slice() else {
            return Err("xtask consumer must have exactly one warm-up".into());
        };
        if warmup.get("if").is_some() || warmup.get("continue-on-error").is_some() {
            return Err("xtask warm-up must execute and propagate failure".into());
        }
        let consumer_index = steps
            .iter()
            .position(|step| step.get("name").and_then(Value::as_str) == Some(consumer_name))
            .ok_or("xtask consumer is absent")?;
        if *warmup_index >= consumer_index {
            return Err("xtask must be built before its consumer".into());
        }
        let command = warmup.get("run").and_then(Value::as_str).ok_or("warm-up has no run")?;
        if command.lines().count() != 1 || command.trim() != expected_command {
            return Err("xtask warm-up must retain the consumer's locked target selection".into());
        }
    }
    required_step_wiring(
        &workflow.replace("\r\n", "\n"),
        "      - name: Compile all targets (catches integration-test + bench bit-rot)",
        "        run: just check-all-targets",
    )?;
    Ok(())
}

#[test]
fn xtask_warmup_selects_only_shard_runner_and_preserves_all_target_proof()
-> Result<(), Box<dyn std::error::Error>> {
    let workflow = fs::read_to_string(project_root()?.join(".github/workflows/ci.yml"))?;
    runner_warmup_wiring(&workflow)
}

#[test]
fn xtask_warmup_contract_rejects_broad_build_and_missing_proof()
-> Result<(), Box<dyn std::error::Error>> {
    let workflow =
        fs::read_to_string(project_root()?.join(".github/workflows/ci.yml"))?.replace("\r\n", "\n");
    let runner = "cargo build -p xtask --bin xtask --locked";
    // Start with the accepted shape even before the production command changes,
    // so the red-first run separately exercises the instrument's controls.
    let shard = job_block(&workflow, "merge-gate-shards").ok_or("missing shard job")?;
    let qualified =
        workflow.replacen(shard, &shard.replacen("cargo build -p xtask --locked", runner, 1), 1);
    runner_warmup_wiring(&qualified)?;
    for replacement in [
        "cargo build -p xtask --locked",
        "cargo build -p xtask --bin worktree-cleanup --locked",
        "cargo build -p xtask --bin xtask",
        "cargo build -p xtask --bin xtask --all-targets --locked",
    ] {
        let mutant = qualified.replacen(runner, replacement, 1);
        assert!(runner_warmup_wiring(&mutant).is_err(), "accepted {replacement}");
    }
    let smoke_narrowed = qualified.replacen("cargo build -p xtask --locked", runner, 1);
    assert!(runner_warmup_wiring(&smoke_narrowed).is_err(), "moved bulk smoke preparation");
    for (from, to) in [
        ("name: Warm xtask", "name: Omitted warm-up"),
        ("run: just check-all-targets", "run: echo no-proof"),
        ("  check-all-targets:\n", "  check-all-targets:\n    continue-on-error: true\n"),
    ] {
        let mutant = qualified.replace("\r\n", "\n").replacen(from, to, 1);
        assert_ne!(mutant, qualified.replace("\r\n", "\n"));
        assert!(runner_warmup_wiring(&mutant).is_err(), "accepted missing or optional proof");
    }
    for field in ["if: false", "continue-on-error: true"] {
        let mutant = qualified.replacen(
            "        run: cargo build -p xtask --bin xtask --locked",
            &format!("        {field}\n        run: {runner}"),
            1,
        );
        assert!(runner_warmup_wiring(&mutant).is_err(), "accepted optional warm-up");
    }
    let multiline = qualified.replacen(
        "run: cargo build -p xtask --bin xtask --locked",
        "run: |\n          cargo build -p xtask\n          --bin xtask --locked",
        1,
    );
    assert!(runner_warmup_wiring(&multiline).is_err(), "accepted two shell commands");
    let normalized = qualified.replace("\r\n", "\n");
    for (job_name, command) in
        [("pr-smoke", "cargo build -p xtask --locked"), ("merge-gate-shards", runner)]
    {
        let warmup = format!("      - name: Warm xtask\n        run: {command}\n");
        let job = job_block(&normalized, job_name).ok_or("missing consumer job")?;
        let removed = job.replacen(&warmup, "", 1);
        assert_ne!(removed, job, "order mutation did not remove the warm-up");
        let reordered_job = format!("{removed}{warmup}");
        let reordered = normalized.replacen(job, &reordered_job, 1);
        assert!(runner_warmup_wiring(&reordered).is_err(), "accepted late warm-up");
    }
    Ok(())
}

#[test]
fn workflow_policy_cli_wiring_is_required() -> Result<(), Box<dyn std::error::Error>> {
    let ci =
        fs::read_to_string(project_root()?.join(".github/workflows/ci.yml"))?.replace("\r\n", "\n");
    required_step_wiring(&ci, WORKFLOW_POLICY_STEP, WORKFLOW_POLICY_COMMAND)?;

    let removed_step = ci.replace("        run: bash scripts/ci/required-merge-surface.sh", "");
    let removed_filter = ci.replace(
        "        run: bash scripts/ci/required-merge-surface.sh",
        "        run: echo no-proof",
    );
    let compile_only = ci.replace(
        "        run: bash scripts/ci/required-merge-surface.sh",
        "        run: just check-all-targets",
    );
    let unreachable_job = ci.replace(REQUIRED_JOB_IF, "    if: false");
    let optional_job = ci.replacen(
        "  check-all-targets:\n",
        "  check-all-targets:\n    continue-on-error: true\n",
        1,
    );
    let mut mutants =
        vec![removed_step, removed_filter, compile_only, unreachable_job, optional_job];
    for field in ["        if: false", "        continue-on-error: true"] {
        mutants.push(ci.replace(
            "        run: bash scripts/ci/required-merge-surface.sh",
            &format!("{field}\n        run: bash scripts/ci/required-merge-surface.sh"),
        ));
    }
    for (index, mutant) in mutants.iter().enumerate() {
        if mutant == &ci {
            return Err(format!(
                "workflow-policy wiring mutation {index} did not change the workflow"
            )
            .into());
        }
        if required_step_wiring(mutant, WORKFLOW_POLICY_STEP, WORKFLOW_POLICY_COMMAND).is_ok() {
            return Err(format!(
                "disabled workflow-policy execution was accepted in mutation {index}"
            )
            .into());
        }
    }
    Ok(())
}

#[test]
fn required_cache_harness_wiring_is_independently_enforced()
-> Result<(), Box<dyn std::error::Error>> {
    let root = project_root()?;
    let ci = fs::read_to_string(root.join(".github/workflows/ci.yml"))?.replace("\r\n", "\n");
    assert_eq!(cache_harness_wiring(&ci), Ok(()));

    let job = job_block(&ci, "check-all-targets").ok_or("required job is absent")?;
    let mutated_job = job.replacen(
        REQUIRED_JOB_IF,
        "    if: false\n        if: needs.draft-pr-check.outputs.run_ci == 'true' && needs.preflight-latest-check.outputs.is_latest == 'true'",
        1,
    );
    let copied_if = ci.replacen(job, &mutated_job, 1);
    assert!(cache_harness_wiring(&copied_if).is_err());
    let orphaned = ci.replacen(
        "        run: bash scripts/ci/required-merge-surface.sh",
        "        run: echo orphaned",
        1,
    );
    assert!(cache_harness_wiring(&orphaned).is_err());
    let block_scalar = ci.replace(
        "        run: bash scripts/ci/required-merge-surface.sh",
        "        run: |\n          bash scripts/ci/required-merge-surface.sh",
    );
    assert!(cache_harness_wiring(&block_scalar).is_err());
    for field in [
        "        if: false",
        "        continue-on-error: true",
        "        continue-on-error : true",
        "        \"continue-on-error\": true",
        "        \"continue-on-error\" : true",
    ] {
        let mutant = ci.replacen(
            "        run: bash scripts/ci/required-merge-surface.sh",
            &format!("{field}\n        run: bash scripts/ci/required-merge-surface.sh"),
            1,
        );
        assert!(cache_harness_wiring(&mutant).is_err());
    }
    for field in [
        "    continue-on-error: true",
        "    continue-on-error : true",
        "    \"continue-on-error\": true",
        "    \"continue-on-error\" : true",
    ] {
        let mutant =
            ci.replacen("  check-all-targets:\n", &format!("  check-all-targets:\n{field}\n"), 1);
        assert!(cache_harness_wiring(&mutant).is_err());
    }
    Ok(())
}

/// #9594: the bit-rot guard must not pin the pull-request head SHA.
///
/// For a `pull_request` event the workflow definition comes from the base
/// branch. Pinning `head.sha` runs base's step list against the candidate's
/// tree, so a commit that adds a required step together with the file it needs
/// makes this required check fail on every older branch — on branch age rather
/// than on content. Checking out the event's own ref keeps the definition and
/// the tree one integration subject.
#[test]
fn compile_all_targets_checks_out_the_integration_subject() -> Result<(), Box<dyn std::error::Error>>
{
    let root = project_root()?;
    // Normalize to LF: `job_block` anchors on "\n  <job>:\n", which a CRLF
    // checkout would never match, turning a real contract check into a
    // confusing "job not found" error on Windows.
    let ci = fs::read_to_string(root.join(".github/workflows/ci.yml"))?.replace("\r\n", "\n");

    let job = job_block(&ci, "check-all-targets")
        .ok_or("ci.yml no longer defines a `check-all-targets` job")?;

    // Guard the extractor itself: a silently-empty block would make the
    // assertion below pass for the wrong reason.
    assert!(
        job.contains("name: Compile All Targets (bit-rot guard)")
            && job.contains("actions/checkout@"),
        "check-all-targets block was not extracted correctly; got:\n{job}"
    );

    assert!(
        !job.contains("pull_request.head.sha"),
        "the required `Compile All Targets (bit-rot guard)` job must not pin the PR head SHA \
         (#9594): the workflow definition comes from the base branch, so a head-pinned tree \
         fails on branch age rather than on content. Extracted job:\n{job}"
    );

    Ok(())
}

#[test]
fn ci_workflows_keep_issue_4657_hardening() -> Result<(), Box<dyn std::error::Error>> {
    let root = project_root()?;
    let required_checks = fs::read_to_string(root.join(".ci/policies/required-checks.toml"))?;
    let routed_rust = fs::read_to_string(root.join(".github/workflows/em-ci-routed-rust.yml"))?;
    let title_check = fs::read_to_string(root.join(".github/workflows/pr-title-check.yml"))?;
    let version_bump = fs::read_to_string(root.join(".github/workflows/version-bump.yml"))?;

    assert!(
        !required_checks.contains("parser-ratchet.yml"),
        "required-check policy must not reference the absent parser-ratchet workflow"
    );
    assert!(
        routed_rust.contains(
            "if: github.event.pull_request.draft != true || github.event_name != 'pull_request'"
        ),
        "Rust Small routing must skip draft pull requests while allowing ready_for_review"
    );
    assert!(
        routed_rust.contains("if [ \"$ROUTE_RESULT\" = \"skipped\" ]; then")
            && routed_rust.contains("RUST_SMALL_GATE_VERDICT=draft-no-proof"),
        "Rust Small result aggregation must refuse proof for an intentionally skipped draft route"
    );
    assert!(
        title_check
            .contains("uses: actions/github-script@3a2844b7e9c422d3c10d287c895573f7108da1b3 # v9")
            && !title_check.contains("actions/github-script@v9"),
        "pull_request_target title validation must use an immutable github-script v9 ref"
    );
    assert!(
        version_bump.contains("GIT_CLIFF_VERSION: \"2.13.1\"")
            && version_bump.contains(
                "GIT_CLIFF_LINUX_AMD64_SHA256: \"9a1263f24e59a2f508c7b3d3283c9dea94a8bf697f96dbc18cc783cac6284546\""
            )
            && version_bump.contains("sha256sum -c -")
            && !version_bump.contains("releases/latest"),
        "version bump must use a fixed, checksum-verified git-cliff release"
    );

    Ok(())
}

/// #12693/#12752 residual: the bit-rot guard's budget envelope must stay
/// witnessed.
///
/// The required `Compile All Targets (bit-rot guard)` job runs the guarded
/// recipe `just check-all-targets`, which grew a third compile-only pass
/// (`cargo test --workspace --examples --no-run --locked`, #12650) and later
/// added two parser-profile checks. That changed the cost shape of the whole
/// chain — justfile recipe →
/// `.ci/gate-policy.yaml` `compile_all_targets` row → `ci.yml` job watchdog —
/// while every prior contract in this file pinned only presence, name, and
/// checkout shape. A budget move therefore lands silently, exactly when the
/// envelope is least likely to have spare headroom. These exact-value pins do
/// not set budgets; they witness them, so any future change must confront and
/// consciously update this contract instead of drifting past review.
///
/// Enforcement lives on the required `Compile All Targets (bit-rot guard)`
/// lane itself (`ci.yml` executes this test as a required merge surface): no
/// gate row or other workflow ran this binary before #12863, so an unenforced
/// witness would have been indistinguishable from none.
#[test]
fn compile_all_targets_budget_envelope_stays_witnessed() -> Result<(), Box<dyn std::error::Error>> {
    let root = project_root()?;
    // Normalize to LF for the same `job_block` CRLF reason as above; both
    // reads feed new-line-anchored assertions.
    let ci = fs::read_to_string(root.join(".github/workflows/ci.yml"))?.replace("\r\n", "\n");
    let policy = fs::read_to_string(root.join(".ci/gate-policy.yaml"))?.replace("\r\n", "\n");

    let gate = policy_gate_block(&policy, "compile_all_targets")
        .ok_or(".ci/gate-policy.yaml no longer defines a `compile_all_targets` gate")?;
    // Guard the extractor itself: an empty or wrong slice would make the
    // field pins below pass (or fail) for the wrong reason.
    assert!(
        gate.contains("\n    budgets:\n"),
        "`compile_all_targets` block was not extracted correctly; got:\n{gate}"
    );

    // Budget numbers hold only for this recipe invocation; if the command
    // changes shape, its budget envelope must be re-derived, not inherited.
    assert!(
        gate.contains("\n    command: just check-all-targets\n"),
        "gate `compile_all_targets.command` must invoke `just check-all-targets`: \
         the timeout_seconds/max_duration_ms pins below describe exactly this \
         recipe chain. Extracted gate:\n{gate}"
    );
    // The runner-enforced hard timeout for the complete five-command recipe.
    assert!(
        gate.contains("\n    timeout_seconds: 900\n"),
        "gate `compile_all_targets.timeout_seconds` drifted from 900: this is \
         the only budget the gate runner enforces, sized from hosted receipts \
         for the two workspace checks, example-test compilation, and two \
         parser-profile checks. Lowering it below the measured chain reopens \
         the cancel-at-timeout family. Extracted gate:\n{gate}"
    );
    // The declared soft budget reviewers cite as the shared ceiling
    // (clippy_tests_kernel explicitly stays "below the compile_all_targets
    // ceiling").
    assert!(
        gate.contains("\n      max_duration_ms: 780000\n"),
        "gate `compile_all_targets.budgets.max_duration_ms` drifted from 780000: \
         other lanes derive their ceilings from this constant. Extracted \
         gate:\n{gate}"
    );

    // GitHub cancels the whole job at this ceiling regardless of inner gate
    // math; the four xtask merge-surface contract steps ride the same window,
    // so shrinking it resurrects the cancelled-contract-step family seen at
    // the previous 15m ceiling (#12650/#12712).
    let job = job_block(&ci, "check-all-targets")
        .ok_or("ci.yml no longer defines a `check-all-targets` job")?;
    assert!(
        job.contains("name: Compile All Targets (bit-rot guard)")
            && job.contains("\n    timeout-minutes: 35\n"),
        "job `check-all-targets.timeout-minutes` drifted from 35 (raised \
         from 25 after job 105961871648 cancelled in a contract step with \
         the compile itself green in 13m15s; raised from 15 before that for \
         the grown bit-rot guard); name stays pinned because branch \
         protection depends on it. Extracted job:\n{job}"
    );
    // The required job does not reach this recipe through the gate runner; it
    // has an independent `run:` step (#12863 P2). Pin that invocation too, or
    // a ci.yml-only edit could redirect the compile step while the policy row
    // — and every pin above — stays unchanged and green.
    assert!(
        job.contains("\n        run: just check-all-targets\n"),
        "job `check-all-targets` compile step drifted from `just \
         check-all-targets`: the gate-row budget pins above describe exactly \
         this invocation, so the required job must not silently execute a \
         different command under the same watchdog. Extracted job:\n{job}"
    );

    Ok(())
}

/// #15638: the bit-rot property must have exactly one shard-era owner.
///
/// The meta shard used to execute `compile_all_targets` beside the required
/// `Compile All Targets (bit-rot guard)` job. The duplicated ~19-minute
/// workspace compile deterministically exceeded the shard's shared budget
/// (exit 124, twice on the same PR #15621 commit) while the standalone owner
/// passed on the identical tree, so the merge-blocking shard reported red for
/// a property it did not own — and while that shard stayed red on `main`, the
/// recorded main-red refusals suppressed downstream Rust test lanes. This
/// contract keeps the retirement load-bearing: re-adding the gate to any
/// shard, its execution-policy row, or the ci-gate job mapping must confront
/// this test, and deleting the standalone owner must fail the ownership half.
#[test]
fn compile_all_targets_is_owned_by_the_dedicated_job_not_a_shard()
-> Result<(), Box<dyn std::error::Error>> {
    let root = project_root()?;
    let ci = fs::read_to_string(root.join(".github/workflows/ci.yml"))?.replace("\r\n", "\n");

    let shard_region = ci
        .split_once("  merge-gate-shards:\n")
        .map(|(_, rest)| rest)
        .ok_or("ci.yml no longer defines merge-gate-shards")?;
    let shard_region = shard_region
        .split_once("\n    permissions:\n")
        .map(|(region, _)| region)
        .ok_or("merge-gate-shards block has no permissions key; extractor needs review")?;

    let mut saw_gates_line = false;
    let mut saw_clippy_full = false;
    for line in shard_region.lines() {
        let stripped = line.trim_start();
        if let Some(gates) = stripped.strip_prefix("gates: ") {
            saw_gates_line = true;
            if gates.split_whitespace().any(|gate| gate == "clippy_full") {
                saw_clippy_full = true;
            }
            assert!(
                !gates.split_whitespace().any(|gate| gate == "compile_all_targets"),
                "a merge-gate shard still hosts `compile_all_targets` (#15638): the \
                 required `Compile All Targets (bit-rot guard)` job owns the bit-rot \
                 property, and the shard copy duplicated a ~19-minute workspace \
                 compile that deterministically timed out inside the shared shard \
                 budget. Gate line: {stripped}"
            );
        }
    }
    assert!(
        saw_gates_line && saw_clippy_full,
        "shard extraction saw no gate lists or lost the clippy_full control; the \
         contract is not load-bearing"
    );

    // Retirement is only valid while the standalone job still owns the
    // property through the exact recipe the budget pins describe.
    let job = job_block(&ci, "check-all-targets").ok_or(
        "ci.yml no longer defines the `check-all-targets` job that owns the \
         bit-rot property",
    )?;
    assert!(
        job.contains("name: Compile All Targets (bit-rot guard)")
            && job.contains("\n        run: just check-all-targets\n"),
        "the standalone bit-rot owner must keep executing `just \
         check-all-targets`: dropping the shard copy is only valid while this \
         required job owns the property. Extracted job:\n{job}"
    );

    // Shard execution rows must match the workflow matrix exactly.
    let execution: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(root.join(".ci/gate-shard-execution.json"))?)?;
    assert!(
        execution.get("gates").and_then(|gates| gates.get("compile_all_targets")).is_none(),
        "`.ci/gate-shard-execution.json` still carries a `compile_all_targets` \
         row (#15638): shard rows must match the workflow matrix, so a retired \
         matrix gate cannot keep a committed execution row"
    );

    // The gate row itself stays for local pr-fast and advisory pr-smoke
    // shift-left; only shard/matrix claims retire.
    let policy = fs::read_to_string(root.join(".ci/gate-policy.yaml"))?.replace("\r\n", "\n");
    let gate = policy_gate_block(&policy, "compile_all_targets").ok_or(
        "`.ci/gate-policy.yaml` no longer defines a `compile_all_targets` gate; \
         local pr-fast shift-left and the gate->lane mapping expect the row to \
         remain",
    )?;
    assert!(
        gate.contains("\n    tier: pr_fast\n")
            && gate.contains("\n    command: just check-all-targets\n"),
        "the retained `compile_all_targets` gate row drifted from tier pr_fast / \
         `just check-all-targets`, so the shift-left execution and the \
         gate->lane mapping no longer describe the same command. Extracted \
         gate:\n{gate}"
    );

    let mapping_region = policy
        .split_once("  job_mapping:\n")
        .map(|(_, rest)| rest)
        .ok_or("`.ci/gate-policy.yaml` no longer defines workflow_integration.job_mapping")?;
    let mapping_region = mapping_region
        .split_once("\n    release-gate:\n")
        .map(|(region, _)| region)
        .ok_or("job_mapping has no release-gate key; extractor needs review")?;
    assert!(
        !mapping_region.lines().any(|line| line.trim() == "- compile_all_targets"),
        "`workflow_integration.job_mapping` still claims `compile_all_targets` \
         for the ci-gate matrix (#15638): the mapping must not claim matrix \
         execution that no longer exists, mirroring the #9959 fmt rule"
    );

    Ok(())
}

fn windows_smoke_job(workflow: &Value) -> Result<&Value, Box<dyn std::error::Error>> {
    workflow
        .get("jobs")
        .and_then(|jobs| jobs.get("windows-platform-smoke"))
        .ok_or_else(|| "ci.yml has no windows-platform-smoke job".into())
}

/// #14355: the Windows portability lane must admit integration targets.
///
/// The release-artifact smoke target is intentionally Unix-only at runtime,
/// but its crate-root cfg must still be compiled on Windows. That compile is
/// its own job, because xtask is the longest Windows build and running it
/// after every crate's tests used up their time limit (#19867).
#[test]
fn windows_lane_compiles_integration_targets_without_running_them()
-> Result<(), Box<dyn std::error::Error>> {
    let root = project_root()?;
    let ci = fs::read_to_string(root.join(".github/workflows/ci.yml"))?;
    let workflow: Value = serde_yaml_ng::from_str(&ci)?;
    let steps = workflow
        .get("jobs")
        .and_then(|jobs| jobs.get("windows-xtask-compile"))
        .and_then(|job| job.get("steps"))
        .and_then(Value::as_sequence)
        .ok_or("ci.yml has no windows-xtask-compile steps")?;
    assert!(
        steps.iter().filter_map(|step| step.get("run")?.as_str()).any(|run| run.trim()
            == "cargo test -p xtask --test release_artifact_size_smoke_script --locked --no-run"),
        "the Windows lane must compile the Unix-only integration target without running it"
    );
    Ok(())
}

/// #19867: the server and debugger crates never reported a Windows result,
/// because one job built them all with full debuginfo and was cancelled
/// at its limit, which also discards the log.
#[test]
fn windows_platform_smoke_can_finish_and_keep_its_log() -> Result<(), Box<dyn std::error::Error>> {
    let root = project_root()?;
    let ci = fs::read_to_string(root.join(".github/workflows/ci.yml"))?;
    let workflow: Value = serde_yaml_ng::from_str(&ci)?;
    let job = windows_smoke_job(&workflow)?;

    let strategy = job.get("strategy").ok_or("the Windows smoke must be a matrix")?;
    assert_eq!(strategy.get("fail-fast").and_then(Value::as_bool), Some(false));
    assert_eq!(
        strategy.get("matrix").and_then(|matrix| matrix.get("crate")).and_then(Value::as_str),
        Some("${{ fromJSON(needs.platform-overrides.outputs.windows_test_crates) }}"),
        "each selected crate must get its own job"
    );

    let env = job.get("env").ok_or("the Windows smoke must set its build profile")?;
    assert_eq!(
        env.get("WINDOWS_TEST_CRATES").and_then(Value::as_str),
        Some("-p ${{ matrix.crate }}")
    );
    for name in ["CARGO_PROFILE_TEST_DEBUG", "CARGO_INCREMENTAL"] {
        assert_eq!(env.get(name).and_then(Value::as_str), Some("0"), "{name}");
    }

    let job_limit = job.get("timeout-minutes").and_then(Value::as_u64).ok_or("no job limit")?;
    let steps = job.get("steps").and_then(Value::as_sequence).ok_or("no steps")?;
    let mut step_limits = 0;
    for name in ["Run Windows portability smoke", "Run every other test of the crate"] {
        step_limits += steps
            .iter()
            .find(|step| step.get("name").and_then(Value::as_str) == Some(name))
            .and_then(|step| step.get("timeout-minutes"))
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("{name} needs its own limit"))?;
    }
    assert!(step_limits < job_limit, "a timed-out step keeps its log; a timed-out job does not");

    let every_other_test = steps
        .iter()
        .find(|step| {
            step.get("name").and_then(Value::as_str) == Some("Run every other test of the crate")
        })
        .and_then(|step| step.get("run"))
        .and_then(Value::as_str)
        .ok_or("the integration step has no command")?;
    // Cargo skips a target whose required-features are off, and a test file
    // under a crate-level feature cfg passes empty. Both must run with their
    // features, and neither may count when it ran no tests.
    for needle in [
        "$target.'required-features'",
        r"^#!\[cfg\(",
        r#"--features $features "--$($target.kind[0])" $target.name"#,
        "'^running [1-9]'",
        "$env:WINDOWS_TEST_CRATE -eq 'perl-parser' -and $sentinel -ne 1",
    ] {
        assert!(every_other_test.contains(needle), "feature-gated tests can pass unrun: {needle}");
    }
    // The run requires this test exactly once, so it has to stay where it is.
    let sentinel = "continued_read_failure_is_counted_and_reported";
    assert!(every_other_test.contains(&format!("'^test {sentinel} '")));
    let harness =
        fs::read_to_string(project_root()?.join("crates/perl-parser/tests/perl_parse_cli.rs"))?;
    assert!(harness.starts_with("#![cfg(feature = \"cli\")]"));
    assert_eq!(harness.matches(&format!("fn {sentinel}()")).count(), 1);
    Ok(())
}

#[path = "support/draft_routed_result.rs"]
mod draft_routed_result;

#[test]
fn windows_platform_smoke_executes_public_powershell_completion_before_library_smoke()
-> Result<(), Box<dyn std::error::Error>> {
    let root = project_root()?;
    let ci = fs::read_to_string(root.join(".github/workflows/ci.yml"))?;
    let workflow: Value = serde_yaml_ng::from_str(&ci)?;
    let run = windows_smoke_job(&workflow)?
        .get("steps")
        .and_then(Value::as_sequence)
        .and_then(|steps| {
            steps.iter().find_map(|step| {
                (step.get("name")?.as_str()? == "Run Windows portability smoke")
                    .then(|| step.get("run")?.as_str())
                    .flatten()
            })
        })
        .ok_or("windows platform smoke has no named run command")?;
    let lines: Vec<_> = run.lines().map(str::trim).collect();
    let completion = lines
        .iter()
        .position(|line| {
            *line == "cargo test -p perllsp --test powershell_completion --locked -- --exact generated_powershell_completion_works_without_profile_namespace_imports --test-threads=1"
        })
        .ok_or("Windows smoke must execute the public completion regression, not compile or echo it")?;
    let library = lines
        .iter()
        .position(|line| *line == "cargo test $WINDOWS_TEST_CRATES --locked --lib")
        .ok_or("Windows smoke must retain its library execution")?;
    assert!(completion < library, "unrelated library failures must not suppress the regression");
    assert_eq!(
        lines[completion - 1],
        "if [[ \" $WINDOWS_TEST_CRATES \" == *\" -p perllsp \"* ]]; then"
    );
    assert_eq!(lines[completion + 1], "fi");
    Ok(())
}

#[test]
fn rust_small_draft_result_is_not_proof() -> Result<(), Box<dyn std::error::Error>> {
    draft_routed_result::check_contract(
        &project_root()?.join(".github/workflows/em-ci-routed-rust.yml"),
        "rust-small-result",
        "RUST_SMALL_GATE_VERDICT=draft-no-proof",
    )
}

/// The failure digests run under `always()`, so they must never read a receipt
/// surface this run did not write. `target/` is restored from a shared
/// rust-cache (#12085), so both jobs clear those surfaces up front — but the
/// clearance is only worth anything if it runs *after* the cache restores
/// them. A clearance step placed before `Cache cargo dependencies` reads as a
/// fix and does nothing, which is the failure mode this contract exists to
/// catch: the digest would publish an unrelated SHA's `first_failure` as this
/// run's cause, and nothing else in CI would notice.
#[test]
fn receipt_clearance_runs_after_the_cache_that_restores_it()
-> Result<(), Box<dyn std::error::Error>> {
    let ci =
        fs::read_to_string(project_root()?.join(".github/workflows/ci.yml"))?.replace("\r\n", "\n");

    for (job, clearance) in [
        ("pr-smoke", "      - name: Clear cache-restored PR-fast receipt surfaces (#12085)\n"),
        (
            "merge-gate-shards",
            "      - name: Clear cache-restored shard receipt surfaces (#12085)\n",
        ),
    ] {
        let block =
            job_block(&ci, job).ok_or_else(|| format!("ci.yml no longer defines `{job}`"))?;
        let cache = block
            .find("      - name: Cache cargo dependencies\n")
            .ok_or_else(|| format!("`{job}` no longer restores the shared rust-cache"))?;
        let cleared = block.find(clearance).ok_or_else(|| {
            format!("`{job}` no longer clears its cache-restored receipt surfaces (#12085)")
        })?;

        assert!(
            cleared > cache,
            "`{job}` clears its receipt surfaces before `Cache cargo dependencies` restores \
             them, so the clearance is a no-op and the digest can still read another run's \
             receipt (#12085)"
        );
    }
    Ok(())
}

/// Run one step's shell the way the runner does and return its exit success
/// with everything it wrote to `GITHUB_OUTPUT`.
#[cfg(unix)]
fn run_dispatch_step(
    job: &str,
    step_name: &str,
    env: &[(&str, &str)],
) -> Result<(bool, String), Box<dyn std::error::Error>> {
    let root = project_root()?;
    let workflow: Value =
        serde_yaml_ng::from_str(&fs::read_to_string(root.join(".github/workflows/ci.yml"))?)?;
    let run = workflow
        .get("jobs")
        .and_then(|jobs| jobs.get(job))
        .and_then(|job| job.get("steps"))
        .and_then(Value::as_sequence)
        .and_then(|steps| {
            steps.iter().find(|step| step.get("name").and_then(Value::as_str) == Some(step_name))
        })
        .and_then(|step| step.get("run"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("ci.yml has no `{step_name}` step in `{job}`"))?
        .replace("${{ github.event_name }}", "workflow_dispatch");
    let temp = tempfile::tempdir()?;
    let output = temp.path().join("output");
    fs::write(&output, "")?;
    let result = std::process::Command::new("bash")
        .args(["-e", "-o", "pipefail", "-c", &run])
        .current_dir(&root)
        .env("GITHUB_EVENT_NAME", "workflow_dispatch")
        .env("GITHUB_OUTPUT", &output)
        .env("RUNNER_TEMP", temp.path())
        .envs(env.iter().copied())
        .output()?;
    Ok((result.status.success(), fs::read_to_string(&output)?))
}

#[cfg(unix)]
fn revision(name: &str) -> Result<String, Box<dyn std::error::Error>> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--verify", name])
        .current_dir(project_root()?)
        .output()?;
    if !output.status.success() {
        return Err(format!("git cannot resolve {name}").into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// #17903: a dispatch must state what it buys and name two real commits.
/// Anything else stops in the guard, whose failure skips every job that needs
/// it.
#[cfg(unix)]
#[test]
fn dispatch_guard_requires_a_consistent_scope_and_two_commits()
-> Result<(), Box<dyn std::error::Error>> {
    let head = revision("HEAD^{commit}")?;
    let tree = revision("HEAD^{tree}")?;
    let guard = |scope: &str, crates: &str, all_tests: &str, base: &str, subject_head: &str| {
        run_dispatch_step(
            "draft-pr-check",
            "Decide whether full CI should run",
            &[
                ("DISPATCH_SCOPE", scope),
                ("WINDOWS_CRATES", crates),
                ("WINDOWS_ALL_TESTS", all_tests),
                ("SUBJECT_BASE_SHA", base),
                ("SUBJECT_HEAD_SHA", subject_head),
                ("GITHUB_SHA", &head),
            ],
        )
    };
    let (ok, output) = guard("full", "", "false", &head, &head)?;
    assert!(
        ok && output.contains("run_ci=true\n") && !output.contains("windows_only"),
        "full rehearsal must run: {output}"
    );
    for all_tests in ["false", "true"] {
        let (ok, output) = guard("windows", "perl-uri", all_tests, &head, &head)?;
        assert!(
            ok && output.contains("run_ci=false\n") && output.contains("windows_only=true\n"),
            "Windows only must skip Linux: {output}"
        );
    }
    for (scope, crates, all_tests) in [
        ("", "", "false"),
        ("", "perl-uri", "false"),
        ("nightly", "", "false"),
        ("full", "perl-uri", "false"),
        ("full", "", "true"),
        ("windows", "", "false"),
        ("windows", " \n", "true"),
    ] {
        let (ok, output) = guard(scope, crates, all_tests, &head, &head)?;
        assert!(
            !ok && output.is_empty(),
            "accepted scope={scope:?} crates={crates:?} all={all_tests}: {output}"
        );
    }
    let zero = "0".repeat(40);
    let absent = "1".repeat(40);
    for (scope, crates) in [("full", ""), ("windows", "perl-uri")] {
        for (base, subject_head) in [
            (tree.as_str(), head.as_str()),
            ("", &head),
            ("main", &head),
            (&head[..12], &head),
            (&zero, &head),
            (&absent, &head),
            (&head, &tree),
            (&head, &absent),
            (&head, ""),
        ] {
            let (ok, output) = guard(scope, crates, "false", base, subject_head)?;
            assert!(
                !ok && output.is_empty(),
                "scope {scope} accepted base={base} head={subject_head}: {output}"
            );
        }
    }
    Ok(())
}

/// #17903: an unknown crate and a crate without a library must be refused on
/// Linux, before a Windows runner is allocated.
#[cfg(unix)]
#[test]
fn windows_crates_are_validated_before_windows_is_allocated()
-> Result<(), Box<dyn std::error::Error>> {
    let scope = |crates: &str| {
        run_dispatch_step(
            "platform-overrides",
            "Classify platform overrides",
            &[("WINDOWS_ONLY", "true"), ("WINDOWS_CRATES", crates)],
        )
    };
    let (ok, output) = scope("perl-uri  perl-dap perl-uri")?;
    assert!(
        ok && output.contains("windows_runner=true\n")
            && output.contains("windows_test_crates=[\"perl-dap\",\"perl-uri\"]\n"),
        "the valid request was refused: {output}"
    );
    for crates in ["no-such-crate", "perl-uri no-such-crate", "perl-parser-bench", "perl-uri;id"] {
        let (ok, output) = scope(crates)?;
        assert!(!ok && output.is_empty(), "accepted crates={crates}: {output}");
    }
    Ok(())
}

/// #17903: only the guard's own output may admit work. A guard that succeeds
/// without outputs must start neither the Linux suite nor Windows.
#[test]
fn raw_dispatch_scope_admits_no_job() -> Result<(), Box<dyn std::error::Error>> {
    let ci = fs::read_to_string(project_root()?.join(".github/workflows/ci.yml"))?;
    let workflow: Value = serde_yaml_ng::from_str(&ci)?;
    let jobs = workflow.get("jobs").and_then(Value::as_mapping).ok_or("ci.yml has no jobs")?;
    let guard = jobs.get("draft-pr-check").ok_or("ci.yml has no guard")?;
    assert_eq!(
        guard
            .get("outputs")
            .and_then(|outputs| outputs.get("windows_only"))
            .and_then(Value::as_str),
        Some("${{ steps.guard.outputs.windows_only }}")
    );
    for (name, job) in jobs {
        let condition = job.get("if").and_then(Value::as_str).unwrap_or_default();
        assert!(
            !condition.contains("inputs.scope ==") && !condition.contains("inputs.scope=="),
            "{name:?} starts from the raw scope: {condition}"
        );
    }
    let condition = jobs
        .get("platform-overrides")
        .and_then(|job| job.get("if"))
        .and_then(Value::as_str)
        .ok_or("platform-overrides has no condition")?;
    assert!(
        condition.contains("needs.draft-pr-check.outputs.windows_only == 'true'"),
        "platform-overrides ignores the guard: {condition}"
    );
    Ok(())
}

/// #17903: `!cancelled()` replaces the implicit `success()`, so the matrix has
/// to ask for its producer's success itself.
#[test]
fn windows_matrix_requires_a_successful_scope_producer() -> Result<(), Box<dyn std::error::Error>> {
    let ci = fs::read_to_string(project_root()?.join(".github/workflows/ci.yml"))?;
    let workflow: Value = serde_yaml_ng::from_str(&ci)?;
    let condition = windows_smoke_job(&workflow)?
        .get("if")
        .and_then(Value::as_str)
        .ok_or("the Windows smoke has no condition")?;
    assert!(
        condition
            .split("&&")
            .any(|term| term.trim() == "needs.platform-overrides.result == 'success'"),
        "a failed producer can keep windows_runner=true: {condition}"
    );
    Ok(())
}
