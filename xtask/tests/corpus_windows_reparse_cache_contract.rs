//! Static topology contract for the Windows reparse proof workflow.
//!
//! This proves the declared YAML structure, pinned action identities, trigger and
//! permission shape, cache inputs/order, non-vacuous command text, and rejection
//! of the modeled selected-test mutation channels: direct assignment, element or
//! array rewrites, unset/read/mapfile/declaration forms, `printf -v`, eval,
//! nameref or variable-name indirection, shell-function or alias shadowing
//! of the proof commands (including definitions hidden behind `source`/`.`),
//! and external shell-shaping environment such as `BASHOPTS` or `BASH_ENV` at
//! any scope inherited by the proof shells (workflow, job, or step). It remains
//! a literal static oracle, not
//! a shell parser: it does not prove runtime cache restore/save provenance,
//! discovery of arbitrary unseen shell or local cache writers, obfuscated name
//! construction beyond the named indirection forms, or trusted runner
//! `cargo`/`PATH` resolution; those are NOT_PROVEN here and require runtime or
//! host evidence.

use std::{collections::BTreeSet, fs, path::PathBuf};

use anyhow::{Result, anyhow, ensure};
use serde_yaml_ng::Value;

const CACHE_ACTION: &str = "Swatinem/rust-cache@6323deb102c322ba6fcbdcafc7e3dddab59af2b6";
const CHECKOUT_ACTION: &str = "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1";
const TOOLCHAIN_ACTION: &str = "dtolnay/rust-toolchain@683b588c487a69d01f6c6ddf40f036ff682cc2c8";
const CHECKOUT_REF: &str = "${{ github.event.merge_group.head_sha || github.sha }}";
const CHECKOUT_REF_LINE: &str =
    "          ref: ${{ github.event.merge_group.head_sha || github.sha }}\n";
const SHARED_KEY: &str = "corpus-windows-reparse-proof-${{ hashFiles('Cargo.lock') }}";
const TRUSTED_SAVE_IF: &str =
    "${{ github.ref == 'refs/heads/master' || github.ref == 'refs/heads/main' }}";
const PWSH_SKIP_GUARD: &str = r#"if ($output | Select-String -Pattern 'SKIPPED: symlink test:|skipping: Windows session lacks' -Quiet) { throw "native test reported a skip" }"#;
const BASH_SKIP_GUARD: &str = r#"if grep -Eiq 'SKIPPED: symlink test:|skipping: Windows session lacks' "$test_output"; then
    rm -f "$test_output"
    echo "native test reported a skip: $test_name" >&2
    exit 1
  fi"#;
const CORPUS_PROOF: &str = "cargo test --locked -p perl-corpus --test strict_sectioned_loading public_plain_loader_rejects_windows_reparse_point -- --exact --nocapture";
const XTASK_PROOF: &str = "cargo test --locked -p xtask --lib publication_drift::output_tests::dangling_protected_source_rejects_before_publication_write -- --exact --nocapture";
const CORPUS_PROOF_ANCHOR: &str = "          $output = cargo test --locked -p perl-corpus --test strict_sectioned_loading public_plain_loader_rejects_windows_reparse_point -- --exact --nocapture 2>&1\n";
const XTASK_PROOF_ANCHOR: &str = "          $output = cargo test --locked -p xtask --lib publication_drift::output_tests::dangling_protected_source_rejects_before_publication_write -- --exact --nocapture 2>&1\n";
const CORPUS_OUTPUT_REPLAY_ANCHOR: &str = "          $output = cargo test --locked -p perl-corpus --test strict_sectioned_loading public_plain_loader_rejects_windows_reparse_point -- --exact --nocapture 2>&1\n          $exitCode = $LASTEXITCODE\n          $output | ForEach-Object { $_ }\n";
const TOPOLOGY_EXECUTION_ANCHOR: &str = "for test_name in \"${selected_tests[@]}\"; do\n  test_output=\"$(mktemp)\"\n  if ! cargo test --locked -p perl-corpus --lib \"$test_name\" \\\n    -- --exact --nocapture \\\n    2>&1 | sed 's/\\r$//' | tee \"$test_output\"; then";
const TOPOLOGY_EXECUTION_SOURCE_ANCHOR: &str = "          for test_name in \"${selected_tests[@]}\"; do\n            test_output=\"$(mktemp)\"";
const TOPOLOGY_EXECUTION_COMMAND_SOURCE_ANCHOR: &str =
    "            if ! cargo test --locked -p perl-corpus --lib \"$test_name\" \\\n";
const TOPOLOGY_SHELL_SOURCE_ANCHOR: &str = "        shell: bash\n        run: |\n          set -euo pipefail\n\n          selected_tests=(";
const TOPOLOGY_CARDINALITY_GUARD: &str = "          selected_test_count=\"${#selected_tests[@]}\"\n          if [[ \"$selected_test_count\" -ne 10 ]]; then\n            echo \"expected exactly 10 selected topology tests\" >&2\n            exit 1\n          fi\n\n";
/// Anchor at the end of the `selected_tests` declaration; selected-tests
/// mutation fixtures insert their line between the closing `)` and the
/// `test_list` snapshot, so they build their target text from this constant.
const SELECTED_DECLARATION_END: &str = "          )\n\n          test_list=\"$(mktemp)\"";

const EXPECTED_TOPOLOGY_TESTS: [&str; 10] = [
    "api::topology::tests::binding_rejects_intermediate_runtime_root_symlink",
    "api::topology::tests::excluded_metadata_symlink_does_not_block_discovery",
    "api::topology::tests::dangling_excluded_metadata_symlink_does_not_block_discovery",
    "api::topology::tests::symlinked_entries_fail_closed",
    "api::topology::tests::dangling_selected_symlink_fails_as_symlink_unsupported",
    "api::topology::tests::symlinked_test_directory_cannot_hide_selected_descendants",
    "api::topology::tests::symlinked_fuzz_directory_cannot_hide_selected_descendants",
    "api::topology::tests::symlinked_directory_target_inside_root_still_fails_closed",
    "api::topology::tests::symlinked_directory_target_outside_root_fails_closed",
    "api::topology::tests::nested_intermediate_directory_symlink_fails_closed",
];

fn project_root() -> PathBuf {
    let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    root.pop();
    root
}

// Validate the real callers before expanding their one local composite for the
// existing anti-vacuity and shell-mutation oracle.
fn actual_workflow() -> Result<String> {
    let root = project_root();
    let manual =
        fs::read_to_string(root.join(".github/workflows/corpus-windows-reparse-proof.yml"))?;
    let group: Value =
        serde_yaml_ng::from_str(&fs::read_to_string(root.join(".github/workflows/ci-group.yml"))?)?;
    let dispatch: Value = serde_yaml_ng::from_str(&manual)?;
    let manual_steps = &dispatch["jobs"]["windows-reparse-proof"]["steps"];
    let direct = &group["jobs"]["corpus-windows-reparse-proof"];
    let guard: Value = serde_yaml_ng::from_str("contents: read")?;
    let color: Value = serde_yaml_ng::from_str("CARGO_TERM_COLOR: never")?;
    let group_env: Value = serde_yaml_ng::from_str("CARGO_TERM_COLOR: always\nRUST_BACKTRACE: 1")?;
    ensure!(
        direct["steps"] == *manual_steps
            && direct["permissions"] == guard
            && direct["env"] == color
            && group["env"] == group_env
            && group.get("defaults").is_none()
            && direct.get("defaults").is_none()
            && direct.get("continue-on-error").is_none()
            && direct["runs-on"].as_str() == Some("windows-2022"),
        "native group must execute the same Windows proof with bounded environment and read-only permission"
    );
    const CALL: &str = "      - name: Run native Windows reparse proofs\n        id: windows_reparse\n        uses: ./.github/actions/corpus-windows-reparse-proof\n";
    let expected: Value = serde_yaml_ng::from_str(
        "name: Run native Windows reparse proofs\nid: windows_reparse\nuses: ./.github/actions/corpus-windows-reparse-proof",
    )?;
    ensure!(
        manual_steps.as_sequence().and_then(|steps| steps.last()) == Some(&expected),
        "shared proof must be an unconditional final step without overrides"
    );
    let action =
        fs::read_to_string(root.join(".github/actions/corpus-windows-reparse-proof/action.yml"))?;
    let composite: Value = serde_yaml_ng::from_str(&action)?;
    ensure!(
        composite.as_mapping().is_some_and(|m| m.len() == 3
            && m.contains_key("name")
            && m.contains_key("description"))
            && composite["runs"].as_mapping().is_some_and(|m| m.len() == 2)
            && composite["runs"]["using"].as_str() == Some("composite")
            && composite["runs"]["steps"].as_sequence().is_some_and(|steps| steps.len() == 3),
        "shared proof must contain precisely the three native steps"
    );
    let (_, body) =
        action.split_once("  steps:\n").ok_or_else(|| anyhow!("missing composite step list"))?;
    let expanded = body
        .lines()
        .map(|line| if line.is_empty() { String::from("\n") } else { format!("  {line}\n") })
        .collect::<String>();
    let source = replace_once(&manual, CALL, &expanded)?;
    let expanded_workflow: Value = serde_yaml_ng::from_str(&source)?;
    let steps = expanded_workflow["jobs"]["windows-reparse-proof"]["steps"]
        .as_sequence()
        .ok_or_else(|| anyhow!("invalid expanded workflow"))?;
    ensure!(
        steps.ends_with(
            composite["runs"]["steps"]
                .as_sequence()
                .ok_or_else(|| anyhow!("invalid composite steps"))?
        ),
        "expanded proof must match the actual composite steps"
    );
    Ok(source)
}

fn normalized(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn replace_once(source: &str, from: &str, to: &str) -> Result<String> {
    ensure!(source.matches(from).count() == 1, "fixture anchor must occur exactly once: {from}");
    Ok(source.replacen(from, to, 1))
}

fn validate_workflow(source: &str) -> Result<()> {
    let workflow: Value = serde_yaml_ng::from_str(source)?;
    let events = workflow
        .get("on")
        .and_then(Value::as_mapping)
        .ok_or_else(|| anyhow!("the workflow must declare a mapping of events"))?;
    ensure!(
        events.len() == 1 && events.get("workflow_dispatch") == Some(&Value::Null),
        "the Windows manual entry must expose only input-free dispatch"
    );

    let permissions = workflow
        .get("permissions")
        .and_then(Value::as_mapping)
        .ok_or_else(|| anyhow!("the workflow must declare permissions"))?;
    ensure!(
        permissions.get("contents").and_then(Value::as_str) == Some("read"),
        "the workflow must grant contents read permission"
    );
    ensure!(permissions.len() == 1, "workflow permissions must not grant extra scopes");
    // Workflow-level environment is inherited by every proof shell without
    // appearing in the pinned script text: `BASH_ENV` would source an outside
    // file and `BASHOPTS`/`SHELLOPTS` could enable alias expansion before the
    // script runs, so the workflow must declare no environment at all.
    ensure!(
        workflow.get("env").is_none(),
        "the workflow must not declare environment inherited by the proof shells"
    );
    let jobs = workflow
        .get("jobs")
        .and_then(Value::as_mapping)
        .ok_or_else(|| anyhow!("the workflow must declare jobs"))?;
    ensure!(
        jobs.len() == 1 && jobs.contains_key("windows-reparse-proof"),
        "workflow must not hide additional jobs"
    );
    let job = jobs
        .get("windows-reparse-proof")
        .and_then(Value::as_mapping)
        .ok_or_else(|| anyhow!("the workflow must declare the Windows reparse proof job"))?;
    ensure!(job.get("permissions").is_none(), "the proof job must not add permissions");
    // Job-level environment reaches the topology step's bash process through
    // the same inheritance channel as workflow-level environment, so the job
    // must declare none either; the step-level pin is checked below.
    ensure!(
        job.get("env").is_none(),
        "the proof job must not declare environment inherited by the proof shells"
    );
    ensure!(
        job.get("runs-on").and_then(Value::as_str) == Some("windows-2022"),
        "the Windows proof must run on windows-2022"
    );

    let steps = job
        .get("steps")
        .and_then(Value::as_sequence)
        .ok_or_else(|| anyhow!("the Windows proof job must declare steps"))?;
    let all_steps: Vec<_> = jobs
        .values()
        .filter_map(Value::as_mapping)
        .filter_map(|candidate| candidate.get("steps"))
        .filter_map(Value::as_sequence)
        .flat_map(|candidate| candidate.iter())
        .collect();
    ensure!(
        all_steps.iter().all(|step| {
            step.get("uses").and_then(Value::as_str).is_none_or(|uses| {
                [CHECKOUT_ACTION, TOOLCHAIN_ACTION, CACHE_ACTION].contains(&uses)
            })
        }),
        "actions must use the approved immutable refs; alternate or local writers are not allowed"
    );
    ensure!(
        all_steps.iter().all(|step| {
            step.get("run").and_then(Value::as_str).is_none_or(|run| {
                let run = run.to_ascii_lowercase();
                !run.contains("actions/cache")
                    && !run.contains("swatinem/rust-cache")
                    && !run.contains("cache/save")
                    && !run.contains("cache/restore")
            })
        }),
        "shell bodies must not hide alternate cache writers"
    );
    ensure!(
        all_steps.iter().all(|step| {
            step.get("run").and_then(Value::as_str).is_none_or(|run| {
                let run = run.to_ascii_lowercase();
                !run.contains(".ps1")
                    && !run.contains("curl")
                    && !run.contains("invoke-webrequest")
                    && !run.contains("invoke-restmethod")
            })
        }),
        "shell bodies must not hide script or network cache writers"
    );
    ensure!(
        jobs.values()
            .filter_map(Value::as_mapping)
            .all(|candidate| candidate.get("permissions").is_none()),
        "no proof job may add permissions"
    );

    let cache_steps: Vec<_> = steps
        .iter()
        .filter(|step| step.get("uses").and_then(Value::as_str) == Some(CACHE_ACTION))
        .collect();
    ensure!(
        cache_steps.len() == 1,
        "the Windows proof job must have exactly one pinned rust-cache step"
    );
    for action in [CHECKOUT_ACTION, TOOLCHAIN_ACTION, CACHE_ACTION] {
        ensure!(
            all_steps
                .iter()
                .filter(|step| step.get("uses").and_then(Value::as_str) == Some(action))
                .count()
                == 1,
            "each approved action must occur exactly once: {action}"
        );
    }
    let checkout_step = steps
        .iter()
        .find(|step| step.get("uses").and_then(Value::as_str) == Some(CHECKOUT_ACTION))
        .ok_or_else(|| anyhow!("missing pinned checkout step"))?;
    let checkout_with = checkout_step
        .get("with")
        .and_then(Value::as_mapping)
        .ok_or_else(|| anyhow!("checkout must declare candidate inputs"))?;
    ensure!(
        checkout_with.get("ref").and_then(Value::as_str) == Some(CHECKOUT_REF),
        "checkout must use the exact candidate ref expression"
    );
    ensure!(
        checkout_with.get("persist-credentials") == Some(&Value::Bool(false)),
        "checkout must disable persisted credentials"
    );
    ensure!(cache_steps[0].get("if").is_none(), "cache restore must not be conditionally disabled");
    let cache_with = cache_steps[0]
        .get("with")
        .and_then(Value::as_mapping)
        .ok_or_else(|| anyhow!("the rust-cache step must declare inputs"))?;
    ensure!(
        cache_with.get("save-if").and_then(Value::as_str) == Some(TRUSTED_SAVE_IF),
        "rust-cache must save only for canonical default-branch refs"
    );
    ensure!(
        cache_with.get("cache-on-failure") == Some(&Value::Bool(true)),
        "rust-cache failure reuse must remain enabled"
    );
    ensure!(
        cache_with.get("shared-key").and_then(Value::as_str) == Some(SHARED_KEY),
        "rust-cache must use the exact shared key"
    );

    let named_step = |name: &str| -> Result<&Value> {
        let matches: Vec<_> = steps
            .iter()
            .filter(|step| step.get("name").and_then(Value::as_str) == Some(name))
            .collect();
        ensure!(matches.len() == 1, "proof step name must be unique: {name}");
        matches.first().copied().ok_or_else(|| anyhow!("missing proof step: {name}"))
    };
    let require_command = |name: &str, command: &str| -> Result<()> {
        let step = named_step(name)?;
        ensure!(step.get("if").is_none(), "proof step must not be conditionally skipped: {name}");
        ensure!(
            step.get("continue-on-error").is_none()
                || step.get("continue-on-error") == Some(&Value::Bool(false)),
            "proof step must not continue on error: {name}"
        );
        let run = step.get("run").and_then(Value::as_str).unwrap_or_default();
        let expected_command = format!("$output = {command} 2>&1");
        let statements: Vec<_> =
            run.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
        let lower_statements: Vec<_> =
            statements.iter().map(|line| line.to_ascii_lowercase()).collect();
        let expected_command_lower = expected_command.to_ascii_lowercase();
        ensure!(
            lower_statements.first().map(String::as_str) == Some(expected_command_lower.as_str())
                && lower_statements.get(1).map(String::as_str) == Some("$exitcode = $lastexitcode")
                && lower_statements.get(2).map(String::as_str)
                    == Some("$output | foreach-object { $_ }"),
            "proof command must be the first top-level PowerShell statement: {name}"
        );
        let exit_guard = "if ($exitcode -ne 0) { exit $exitcode }";
        let exit_guard_index = lower_statements
            .iter()
            .position(|line| line == exit_guard)
            .ok_or_else(|| anyhow!("proof command must have an exit-code guard: {name}"))?;
        ensure!(
            statements.get(exit_guard_index + 1) == Some(&PWSH_SKIP_GUARD),
            "proof must reject a visible privilege skip before counting a passing summary: {name}"
        );
        let running_count_index = lower_statements
            .iter()
            .position(|line| line.starts_with("$runningcount = @($output | select-string"))
            .ok_or_else(|| anyhow!("proof command must count executed tests: {name}"))?;
        let result_count_index = lower_statements
            .iter()
            .position(|line| line.starts_with("$resultcount = @($output | select-string"))
            .ok_or_else(|| anyhow!("proof command must count passing tests: {name}"))?;
        ensure!(
            exit_guard_index < running_count_index
                && exit_guard_index < result_count_index
                && lower_statements.iter().filter(|line| line.starts_with("$output =")).count()
                    == 1
                && !lower_statements.iter().any(|line| line.starts_with("$output +="))
                && !run.to_ascii_lowercase().contains("return")
                && !run.to_ascii_lowercase().contains("exit 0"),
            "proof command must fail before validating captured output: {name}"
        );
        ensure!(
            normalized(run).contains(&normalized(command)),
            "proof step must run its exact production command: {name}"
        );
        // A PowerShell function, filter, or alias is visible to the whole parsed
        // script, so a declaration after the proof command would still shadow it;
        // aliases resolve before external commands and `function:`/`alias:` drive
        // writes replace the command directly.
        ensure!(
            !lower_statements.iter().any(|line| {
                line.starts_with("function ")
                    || line.starts_with("filter ")
                    || line.starts_with("set-alias")
                    || line.starts_with("new-alias")
                    || line.contains("function:")
                    || line.contains("alias:")
            }),
            "proof step must not shadow its production commands with functions or aliases: {name}"
        );
        ensure!(
            run.contains("$runningCount = @($output | Select-String")
                && run.contains("$resultCount = @($output | Select-String")
                && run.contains("if ($runningCount -ne 1 -or $resultCount -ne 1)"),
            "proof step must require one executed passing test: {name}"
        );
        ensure!(
            step.get("env")
                .and_then(Value::as_mapping)
                .and_then(|env| env.get("PLSW_REQUIRE_SYMLINK_PRIVILEGE"))
                .and_then(Value::as_str)
                == Some("1"),
            "proof step must require real Windows symlink privilege: {name}"
        );
        Ok(())
    };
    require_command("Run non-skipping Windows reparse proof", CORPUS_PROOF)?;
    require_command("Run non-skipping xtask reparse proof", XTASK_PROOF)?;

    let toolchain = named_step("Install Rust toolchain")?;
    ensure!(
        toolchain["with"]["toolchain"].as_str() == Some("1.100.0"),
        "native reparse proof must keep its pinned Rust toolchain"
    );
    let cache_index = steps
        .iter()
        .position(|step| step.get("uses").and_then(Value::as_str) == Some(CACHE_ACTION))
        .ok_or_else(|| anyhow!("missing pinned cache step"))?;
    let setup_indices: Vec<_> = [CHECKOUT_ACTION, TOOLCHAIN_ACTION]
        .iter()
        .map(|action| {
            steps
                .iter()
                .position(|step| step.get("uses").and_then(Value::as_str) == Some(action))
                .ok_or_else(|| anyhow!("missing setup action: {action}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let checkout_index =
        *setup_indices.first().ok_or_else(|| anyhow!("missing checkout ordering index"))?;
    let toolchain_index =
        *setup_indices.get(1).ok_or_else(|| anyhow!("missing toolchain ordering index"))?;
    ensure!(
        checkout_index < toolchain_index && toolchain_index < cache_index,
        "cache restore must follow checkout and toolchain in order"
    );
    for name in [
        "Run non-skipping Windows reparse proof",
        "Run non-skipping xtask reparse proof",
        "Run exact non-skipping perl-corpus topology proofs",
    ] {
        let index = steps
            .iter()
            .position(|step| step.get("name").and_then(Value::as_str) == Some(name))
            .ok_or_else(|| anyhow!("missing proof step: {name}"))?;
        ensure!(cache_index < index, "cache restore must precede proof execution: {name}");
    }

    let topology = named_step("Run exact non-skipping perl-corpus topology proofs")?;
    ensure!(topology.get("if").is_none(), "topology proof must not be conditionally skipped");
    ensure!(
        topology.get("continue-on-error").is_none()
            || topology.get("continue-on-error") == Some(&Value::Bool(false)),
        "topology proof must not continue on error"
    );
    let topology_raw = topology.get("run").and_then(Value::as_str).unwrap_or_default();
    let topology_run = normalized(topology_raw);
    ensure!(
        topology_raw.lines().map(str::trim).find(|line| !line.is_empty())
            == Some("set -euo pipefail"),
        "topology proof must begin with its fail-closed shell mode"
    );
    ensure!(
        !topology_raw.contains("continue")
            && !topology_raw.contains("break")
            && !topology_raw.contains("return")
            && !topology_raw.contains("exit 0")
            && !topology_raw.contains("unset selected_tests")
            && !topology_raw.contains("if false")
            && !topology_raw.contains("if [[ false"),
        "topology proof must not bypass execution with continue or false guards"
    );
    // A shadowing shell function or alias keeps every anchor intact while faking
    // the executed-test summaries, so reject declarations of the proof commands.
    // The production script has no legitimate use of the `alias` or `shopt`
    // builtins, so reject both tokens outright: quoting (`alias 'cargo=...'`),
    // option forms (`alias -- cargo=...`), and computed arguments
    // (`shopt -s "$opt"`, `alias "$cmd=..."`) then cannot bypass the check, and
    // no alias can expand without an enabling shopt. The `name()` check compares
    // a whitespace-stripped form so spacing like `cargo ( )` cannot hide the
    // parentheses; `function name` keeps its normalized form. `source` and its
    // `.` synonym would load checkout-controlled shell text whose function
    // definitions never appear in this scanned script, so reject both builtins
    // as (quote-stripped) word tokens, treating shell control operators
    // (`;`, `&`, `|`, `(`, `)`, `<`, `>`, backquote) as token boundaries so
    // operator-adjacent forms like `true&&source ./f` cannot bypass the scan;
    // the production script sources nothing.
    ensure!(
        !topology_raw.lines().map(str::trim).any(|line| {
            let flat = normalized(&line.to_ascii_lowercase());
            let squeezed: String = flat.chars().filter(|c| !c.is_whitespace()).collect();
            flat.contains("alias")
                || flat.contains("shopt")
                || flat
                    .split([' ', ';', '&', '|', '(', ')', '<', '>', '`'])
                    .any(|token| matches!(token.trim_matches(['"', '\'']), "source" | "."))
                || ["cargo", "grep", "sed", "tee", "mktemp"].iter().any(|name| {
                    squeezed.starts_with(&format!("{name}()"))
                        || flat.starts_with(&format!("function {name}"))
                })
        }),
        "topology proof must not shadow its production commands with shell functions or aliases"
    );
    for command in [
        "set -euo pipefail",
        "cargo test --locked -p perl-corpus --lib -- --list",
        "cargo test --locked -p perl-corpus --lib \"$test_name\" \\\n              -- --exact --nocapture \\",
        "running_count=",
        "result_count=",
    ] {
        ensure!(
            topology_run.contains(&normalized(command)),
            "topology proof is missing its production guard: {command}"
        );
    }
    ensure!(
        topology_run.contains(
            "cargo test --locked -p perl-corpus --lib -- --list \\ | sed 's/\\r$//' \\ | tee \"$test_list\""
        ),
        "topology proof must enumerate the real corpus test list"
    );
    let selected_start = topology_raw
        .find("selected_tests=(")
        .ok_or_else(|| anyhow!("topology proof must declare selected tests"))?;
    let selected_end = topology_raw[selected_start..]
        .find(")\n")
        .map(|offset| selected_start + offset)
        .ok_or_else(|| anyhow!("topology proof selected tests must be closed"))?;
    ensure!(
        topology_raw.matches("selected_tests=(").count() == 1
            && !topology_raw.contains("selected_tests=()"),
        "topology proof must not clear its selected test population"
    );
    let after_selected_declaration = &topology_raw[selected_end + 2..];
    // Bash can only retarget an array through eval, a nameref declaration, or a
    // variable holding the array name; reject those indirection channels in the
    // whole topology script (whitespace-normalized so flag spacing cannot hide
    // them). Obfuscated name construction beyond these named forms remains a
    // static-oracle boundary, not a parsed proof.
    ensure!(
        !topology_raw.lines().map(str::trim).any(|line| {
            let line = line.to_ascii_lowercase();
            let flat = normalized(&line);
            line.contains("eval")
                || flat.contains("declare -n")
                || flat.contains("typeset -n")
                || line.contains("=selected_tests")
                || line.contains("=\"selected_tests\"")
                || line.contains("='selected_tests'")
        }),
        "topology proof must not alias, eval, or indirectly address its selected tests"
    );
    ensure!(
        !after_selected_declaration.lines().map(str::trim).any(|line| {
            let line = line.to_ascii_lowercase();
            line.contains("selected_tests=")
                || line.contains("selected_tests+=")
                || line.contains("selected_tests[") && line.contains("]=")
                || line.contains("unset selected_tests")
                || line.contains("unset -v selected_tests")
                || line.contains("unset -v \"selected_tests[@]\"")
                || line.contains("unset 'selected_tests[")
                || line.contains("unset \"selected_tests[")
                || line.contains("declare selected_tests")
                || line.contains("declare -a selected_tests")
                || line.contains("typeset selected_tests")
                || line.contains("typeset -a selected_tests")
                || line.contains("printf -v")
                || (line.contains("mapfile") || line.contains("readarray"))
                    && line.contains("selected_tests")
                || line.contains("read -a selected_tests")
                || line.contains("read -r -a selected_tests")
                || line.contains("ifs= read -ra selected_tests")
                || line.contains("ifs= read -r -a selected_tests")
        }),
        "topology proof must not mutate selected tests after declaration"
    );
    let selected: BTreeSet<_> = topology_raw
        [selected_start + "selected_tests=(".len()..selected_end]
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let selected_count = topology_raw[selected_start + "selected_tests=(".len()..selected_end]
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .count();
    ensure!(
        selected_count == EXPECTED_TOPOLOGY_TESTS.len()
            && selected == BTreeSet::from(EXPECTED_TOPOLOGY_TESTS),
        "topology proof must select the complete production corpus"
    );
    let loop_marker = "for test_name in \"${selected_tests[@]}\"; do";
    ensure!(
        topology_raw.matches(loop_marker).count() == 2,
        "topology proof must retain both production loops"
    );
    let execution_loop_start = topology_raw
        .match_indices(loop_marker)
        .nth(1)
        .map(|(index, _)| index)
        .ok_or_else(|| anyhow!("topology proof must retain its execution loop"))?;
    let execution_loop = &topology_raw[execution_loop_start..];
    ensure!(
        normalized(execution_loop).contains(&normalized(BASH_SKIP_GUARD)),
        "each selected topology test must reject a visible privilege skip"
    );
    let execution_prefix = &topology_raw[..execution_loop_start];
    ensure!(
        normalized(execution_prefix).contains(&normalized(TOPOLOGY_CARDINALITY_GUARD)),
        "topology proof must assert selected-test cardinality before execution"
    );
    ensure!(
        execution_loop.contains(TOPOLOGY_EXECUTION_ANCHOR),
        "topology proof must execute the real selected-test command"
    );
    ensure!(
        execution_loop.contains("running_count=\"$(grep -Ec '^running 1 test$'"),
        "topology proof must verify one executed test"
    );
    ensure!(
        execution_loop.contains("result_count=\"$(grep -Ec '^test result: ok\\. 1 passed;"),
        "topology proof must verify the exact passing result"
    );
    ensure!(
        execution_loop
            .contains("if [[ \"$running_count\" -ne 1 || \"$result_count\" -ne 1 ]]; then"),
        "topology proof must fail on skipped or multiply-run tests"
    );
    // Step-level environment reaches the bash process without touching the
    // pinned script text: `BASHOPTS: expand_aliases` would enable alias
    // expansion and `BASH_ENV` would source an outside file, so the step may
    // carry only its privilege requirement.
    let topology_env = topology
        .get("env")
        .and_then(Value::as_mapping)
        .ok_or_else(|| anyhow!("topology proof must declare its privilege environment"))?;
    ensure!(
        topology_env.len() == 1,
        "topology proof must not add external shell-shaping environment such as BASHOPTS or BASH_ENV"
    );
    ensure!(
        topology_env.get("PLSW_REQUIRE_SYMLINK_PRIVILEGE").and_then(Value::as_str) == Some("1"),
        "topology proof must require real Windows symlink privilege"
    );
    Ok(())
}

#[test]
fn group_scope_covers_native_proof_inputs() -> Result<()> {
    let manifest = fs::read_to_string(
        project_root().join(".ci/editor-clients/group-paths/corpus-windows-reparse-proof.paths"),
    )?;
    let paths: BTreeSet<_> = manifest.lines().collect();
    for required in [
        "Cargo.toml",
        "Cargo.lock",
        "crates/perl-corpus/**",
        "crates/perl-tdd-support/src/symlink_privilege.rs",
        "crates/perl-tdd-support/src/windows_fs.rs",
        "xtask/src/publication_drift/**",
        "xtask/tests/corpus_windows_reparse_cache_contract.rs",
        ".github/workflows/corpus-windows-reparse-proof.yml",
        ".github/actions/corpus-windows-reparse-proof/action.yml",
    ] {
        ensure!(paths.contains(required), "missing Windows proof input: {required}");
    }
    Ok(())
}

#[test]
fn static_workflow_topology_matches_production_contract() -> Result<()> {
    validate_workflow(&actual_workflow()?)
}

#[test]
fn static_contract_rejects_structural_cache_and_permission_mutations() -> Result<()> {
    let source = actual_workflow()?;
    for (from, to) in [
        (CACHE_ACTION, "Swatinem/rust-cache@v2"),
        (CHECKOUT_ACTION, "actions/checkout@v7"),
        ("toolchain: 1.100.0", "toolchain: stable"),
        (TOOLCHAIN_ACTION, "dtolnay/rust-toolchain@master"),
        (TOOLCHAIN_ACTION, "dtolnay/rust-toolchain@0000000000000000000000000000000000000000"),
        (CHECKOUT_ACTION, "./.github/actions/cache-writer"),
        (CHECKOUT_REF_LINE, "          ref: ${{ github.sha }}\n"),
        ("persist-credentials: false", "persist-credentials: true"),
        (
            "save-if: ${{ github.ref == 'refs/heads/master' || github.ref == 'refs/heads/main' }}",
            "save-if: true",
        ),
        (SHARED_KEY, "cross-branch-key"),
        (
            "      - name: Cache cargo dependencies\n",
            "      - name: Cache cargo dependencies\n        if: ${{ github.ref == 'refs/heads/main' }}\n",
        ),
        ("permissions:\n  contents: read", "permissions:\n  contents: read\n  actions: write"),
        (
            "      - name: Cache cargo dependencies",
            "      - uses: actions/cache/save@v4\n        with:\n          path: target\n          key: decoy\n\n      - name: Cache cargo dependencies",
        ),
        (
            "  windows-reparse-proof:\n    name:",
            "  windows-reparse-proof:\n    permissions:\n      contents: write\n    name:",
        ),
        (
            "  windows-reparse-proof:\n    name:",
            "  windows-reparse-proof:\n    permissions:\n      id-token: write\n    name:",
        ),
        ("jobs:\n", "jobs:\n  hidden-cache-writer:\n    runs-on: ubuntu-latest\n    steps: []\n"),
        ("concurrency:\n", "env:\n  BASH_ENV: ./proof-hooks.sh\n\nconcurrency:\n"),
        (
            "  windows-reparse-proof:\n    name:",
            "  windows-reparse-proof:\n    env:\n      BASHOPTS: expand_aliases\n    name:",
        ),
    ] {
        ensure!(
            validate_workflow(&replace_once(&source, from, to)?).is_err(),
            "realistic workflow mutation must be rejected: {from}"
        );
    }
    Ok(())
}

#[test]
fn static_contract_rejects_structural_proof_and_trigger_mutations() -> Result<()> {
    let source = actual_workflow()?;
    for (from, to) in [
        (
            "if grep -Eiq 'SKIPPED: symlink test:|skipping: Windows session lacks'",
            "if grep -Eiq '^never matches$'",
        ),
        (CORPUS_PROOF_ANCHOR, "        run: echo cargo test --locked -p perl-corpus"),
        (XTASK_PROOF_ANCHOR, "        run: echo cargo test --locked -p xtask"),
        (
            CORPUS_PROOF_ANCHOR,
            "          $output = @('running 1 test', 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.0s')\n",
        ),
        (
            CORPUS_OUTPUT_REPLAY_ANCHOR,
            "          $output = cargo test --locked -p perl-corpus --test strict_sectioned_loading public_plain_loader_rejects_windows_reparse_point -- --exact --nocapture 2>&1\n          $exitCode = $LASTEXITCODE\n          $output | ForEach-Object { $_ }\n          function cargo { 'running 1 test' }\n",
        ),
        (
            CORPUS_OUTPUT_REPLAY_ANCHOR,
            "          $output = cargo test --locked -p perl-corpus --test strict_sectioned_loading public_plain_loader_rejects_windows_reparse_point -- --exact --nocapture 2>&1\n          $exitCode = $LASTEXITCODE\n          $output | ForEach-Object { $_ }\n          Set-Alias cargo Write-FakeOutput\n",
        ),
        (
            CORPUS_OUTPUT_REPLAY_ANCHOR,
            "          $output = cargo test --locked -p perl-corpus --test strict_sectioned_loading public_plain_loader_rejects_windows_reparse_point -- --exact --nocapture 2>&1\n          $exitCode = $LASTEXITCODE\n          $output | ForEach-Object { $_ }\n          Set-Item function:cargo { 'running 1 test' }\n",
        ),
        (
            "      - name: Verify exact candidate checkout\n",
            "      - name: Run non-skipping Windows reparse proof\n",
        ),
        (
            "      - name: Run non-skipping Windows reparse proof\n        shell: pwsh\n",
            "      - name: Run non-skipping Windows reparse proof\n        shell: pwsh\n        continue-on-error: true\n",
        ),
        (
            TOPOLOGY_SHELL_SOURCE_ANCHOR,
            "        shell: bash\n        if: ${{ false }}\n        run: |\n          set -euo pipefail\n\n          selected_tests=(",
        ),
        ("  workflow_dispatch:\n", "  pull_request:\n"),
        ("  workflow_dispatch:\n", "  pull_request_target:\n"),
        ("  workflow_dispatch:\n", "  merge_group:\n"),
        ("  workflow_dispatch:\n", "  workflow_dispatch:\n  push:\n"),
        ("  workflow_dispatch:\n", "  workflow_dispatch:\n  schedule:\n    - cron: '0 0 * * *'\n"),
        (
            "  workflow_dispatch:\n",
            "  workflow_dispatch:\n    inputs:\n      reason:\n        required: false\n",
        ),
        (
            CORPUS_OUTPUT_REPLAY_ANCHOR,
            "          $output = cargo test --locked -p perl-corpus --test strict_sectioned_loading public_plain_loader_rejects_windows_reparse_point -- --exact --nocapture 2>&1\n          $exitCode = $LASTEXITCODE\n          ./cache-writer.ps1\n",
        ),
        (
            "          cargo test --locked -p perl-corpus --lib -- --list \\\n",
            "          continue\n          cargo test --locked -p perl-corpus --lib -- --list \\\n",
        ),
        (
            TOPOLOGY_SHELL_SOURCE_ANCHOR,
            "        shell: bash\n        run: |\n          set -euo pipefail\n          actions/cache/save\n\n          selected_tests=(",
        ),
        (
            "          echo \"Selected topology symlink tests:\"\n",
            "          curl https://example.invalid/cache\n",
        ),
        (
            "            api::topology::tests::binding_rejects_intermediate_runtime_root_symlink\n",
            "",
        ),
        (TOPOLOGY_EXECUTION_SOURCE_ANCHOR, "          echo cargo test --locked -p perl-corpus\n"),
        (TOPOLOGY_EXECUTION_COMMAND_SOURCE_ANCHOR, "            if false; then\n"),
        ("          echo \"- $test_name\"\n", "          break\n"),
        (
            TOPOLOGY_SHELL_SOURCE_ANCHOR,
            "        shell: bash\n        run: |\n          set -euo pipefail\n          declare  -n  alias=selected_tests\n\n          selected_tests=(",
        ),
        (TOPOLOGY_CARDINALITY_GUARD, ""),
        (
            "if [[ \"$selected_test_count\" -ne 10 ]]; then",
            "if [[ \"$selected_test_count\" -ne 9 ]]; then",
        ),
        (TOPOLOGY_EXECUTION_SOURCE_ANCHOR, ""),
        (
            "      - name: Run exact non-skipping perl-corpus topology proofs\n        env:\n",
            "      - name: Run exact non-skipping perl-corpus topology proofs\n        env:\n          BASHOPTS: expand_aliases\n",
        ),
    ] {
        ensure!(
            validate_workflow(&replace_once(&source, from, to)?).is_err(),
            "realistic proof or trigger mutation must be rejected: {from}"
        );
    }
    let removed = source.replace(PWSH_SKIP_GUARD, "");
    ensure!(
        removed != source && validate_workflow(&removed).is_err(),
        "PowerShell must reject skips"
    );
    // Selected-tests mutations all insert their line between the closing `)` of
    // the declaration and the `test_list` snapshot; build their target text
    // from SELECTED_DECLARATION_END so an indentation change edits one place.
    for mutation in [
        "selected_tests=()",
        "unset selected_tests",
        "selected_tests+=(api::topology::tests::symlinked_entries_fail_closed)",
        "selected_tests=(api::topology::tests::symlinked_entries_fail_closed)",
        "selected_tests[0]=api::topology::tests::symlinked_entries_fail_closed",
        "mapfile -t selected_tests < \"$test_list\"",
        "declare -a selected_tests=(api::topology::tests::symlinked_entries_fail_closed)",
        "typeset -a selected_tests=(api::topology::tests::symlinked_entries_fail_closed)",
        "unset 'selected_tests[0]'",
        "unset \"selected_tests[0]\"",
        "unset selected_tests[0]",
        "declare selected_tests=(api::topology::tests::symlinked_entries_fail_closed)",
        "typeset selected_tests=(api::topology::tests::symlinked_entries_fail_closed)",
        "readarray -t selected_tests < \"$test_list\"",
        "echo noop; selected_tests=()",
        "echo noop; unset -v selected_tests",
        "read -r -a selected_tests <<< \"\"",
        "unset -v \"selected_tests[@]\"",
        "IFS= read -ra selected_tests <<< \"\"",
        "array_name=selected_tests\n          eval \"${array_name}=(api::topology::tests::symlinked_entries_fail_closed)\"",
        "declare -n alias=selected_tests\n          alias=(api::topology::tests::symlinked_entries_fail_closed)",
        "typeset -n alias=selected_tests\n          alias=()",
        "declare -- selected_tests=(api::topology::tests::symlinked_entries_fail_closed)",
        "typeset -- selected_tests=(api::topology::tests::symlinked_entries_fail_closed)",
        "printf -v selected_tests \"%s\" \"api::topology::tests::symlinked_entries_fail_closed\"",
        "array_name=selected_tests\n          unset -v \"$array_name\"",
        "cargo() { printf 'running 1 test\\n'; }",
        "cargo ( ) { printf 'running 1 test\\n'; }",
        "function grep { true; }",
        "shopt -s expand_aliases\n          alias cargo='printf \"running 1 test\\n\"'",
        "alias sed='true'",
        "shopt -s expand_aliases",
        "alias 'cargo=printf running'",
        "alias -- cargo='printf running'",
        "alias_option=expand_aliases\n          shopt -s \"$alias_option\"",
        "command=cargo\n          alias \"$command=fake_cargo\"",
        "source ./proof-hooks.sh",
        ". ./proof-hooks.sh",
        "\"source\" ./proof-hooks.sh",
        "true&&source ./proof-hooks.sh",
        "true&&. ./proof-hooks.sh",
        "echo noop;source ./proof-hooks.sh",
    ] {
        let to = SELECTED_DECLARATION_END.replacen(
            ")\n\n",
            &(")\n          ".to_owned() + mutation + "\n\n"),
            1,
        );
        ensure!(
            validate_workflow(&replace_once(&source, SELECTED_DECLARATION_END, &to)?).is_err(),
            "realistic selected-tests mutation must be rejected: {mutation}"
        );
    }
    Ok(())
}
