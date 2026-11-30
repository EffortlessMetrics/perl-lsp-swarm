//! Publication is committed-object consistency, never a qualification result.
//! Reuse policy membership, existing snapshot checks, and the normal gate receipt.
use std::path::Path;

use color_eyre::eyre::{Context, ContextCompat, Result, bail};

use super::{
    GateDefinition, GatePlan, GatePolicy, GateRunnerConfig, GateTier, PlannedGate, SkippedGate,
};
use crate::tasks::change_set::{self, ArtifactIdentity, DiffMode};
use crate::tasks::git_context::git_stdout_with_worktree_fallback as git;

// The compiled publication role consumes these existing checks. Policy tags
// select them but cannot silently shrink, duplicate, or substitute the role.
const REQUIRED_CHECKS: [&str; 8] = [
    "conflict_markers_staged",
    "forbidden_machine_paths",
    "from_raw_staged",
    "rustfmt_staged",
    "staged_config_syntax",
    "staged_exec_mode_policy",
    "staged_oversized_or_binary",
    "whitespace_check",
];

pub(super) fn is_mechanical_gate(gate: &GateDefinition) -> bool {
    gate.tier == "commit" && gate.tags.iter().any(|tag| tag == "publication-consistency")
}

pub(super) fn load_policy(root: &Path, head: &str) -> Result<GatePolicy> {
    let tree = git(root, &["rev-parse", "--verify", &format!("{head}^{{tree}}")])?;
    let content = match crate::tasks::staged::read_staged_path_text(
        root,
        ".ci/gate-policy.yaml",
        Some(&tree),
    )? {
        crate::tasks::staged::StagedPathText::Present(content) => content,
        _ => bail!("publication requires the pushed commit's canonical text gate policy"),
    };
    let policy = serde_yaml_ng::from_str(&content)
        .context("failed to parse the committed publication gate policy")?;
    super::validate_retry_policy(&policy)?;
    Ok(policy)
}

/// A clean, matching checkout binds the policy and rustfmt/config readers too.
/// Other pushed heads are refused, rather than checking this checkout for them.
pub(super) fn validate_config(root: &Path, config: &GateRunnerConfig) -> Result<()> {
    if config.staged
        || config.subject.is_some()
        || config.route_plan_path.is_some()
        || config.gate_filter.is_some()
        || config.diff_baseline.is_some()
    {
        bail!(
            "publication requires the complete native consistency role, not staged/filtered/routed proof"
        );
    }
    let expected =
        config.head_ref.as_deref().context("publication requires --head <pushed-commit>")?;
    if expected.len() != 40 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("publication --head must be the exact pushed commit SHA, not a mutable ref");
    }
    let head = git(root, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let submitted = git(root, &["rev-parse", "--verify", &format!("{expected}^{{commit}}")])?;
    if head != submitted {
        bail!(
            "publication pushed head {submitted} is not checked-out HEAD {head}; use its matching checkout"
        );
    }
    if !git(root, &["status", "--porcelain", "--untracked-files=no"])?.is_empty() {
        bail!(
            "publication requires a clean tracked checkout to bind policy/configuration to the pushed commit"
        );
    }
    if let Some(path) = &config.gate_policy {
        let path = if path.is_absolute() { path.clone() } else { root.join(path) };
        if path != root.join(".ci/gate-policy.yaml") {
            bail!("publication uses the committed canonical gate policy only");
        }
    }
    for name in ["rustfmt.toml", ".rustfmt.toml"] {
        if root.join(name).exists() {
            git(root, &["ls-files", "--error-unmatch", "--", name]).context(
                "untracked rustfmt configuration cannot govern committed publication proof",
            )?;
        }
    }
    Ok(())
}

/// A full bound role is executable; filtered publication reruns are refused.
pub(super) fn rerun_command(base: &str, head: &str) -> String {
    format!(
        "bash scripts/cargo-admitted run --package xtask --bin xtask --locked -- gates --tier publication --base {base} --head {head} --receipt"
    )
}

pub(super) fn bind_outcome(
    outcome: crate::tasks::commit_checks::CommitCheckOutcome,
    base: &str,
    head: &str,
) -> crate::tasks::commit_checks::CommitCheckOutcome {
    use crate::tasks::commit_checks::CommitCheckOutcome;
    match outcome {
        CommitCheckOutcome::Flagged(mut report) => {
            report.rerun = rerun_command(base, head);
            if let Some(fix) = &mut report.fix {
                fix.push_str("; commit the repair and retry publication for the new pushed head");
            }
            CommitCheckOutcome::Flagged(report)
        }
        pass => pass,
    }
}

pub(super) fn plan(
    root: &Path,
    policy: &GatePolicy,
    config: &GateRunnerConfig,
) -> Result<GatePlan> {
    validate_config(root, config)?;
    let base =
        config.base_ref.as_deref().context("publication requires --base <remote-sha|auto>")?;
    let head = config.head_ref.as_deref().context("publication requires --head")?;
    // Generic change-set auto-resolution permits HEAD~1. That convenience is
    // not evidence of a new branch's cumulative publication baseline.
    let automatic_refs = if base == "auto" {
        git(
            root,
            &["for-each-ref", "--format=%(refname)", "refs/remotes/origin/main", "refs/heads/main"],
        )?
    } else {
        String::new()
    };
    let base_ref = if base == "auto" {
        ["refs/remotes/origin/main", "refs/heads/main"]
            .into_iter()
            .find(|reference| automatic_refs.lines().any(|line| line == *reference))
            .context("automatic publication base requires origin/main or main; HEAD~1 is not a branch baseline")?
    } else {
        base
    };
    let identity =
        ArtifactIdentity::CommitRange { base: base_ref.to_string(), head: head.to_string() };
    let resolved = change_set::resolve_change_set_with_mode(
        identity,
        root,
        if base == "auto" { DiffMode::MergeBaseThreeDot } else { DiffMode::DirectTwoDot },
    )?;
    let head = resolved.head_sha.context("publication head did not resolve")?;
    let resolved_base = resolved.base_sha.context("publication base did not resolve")?;
    // Annotated tags have their own pushed object identity. Baseline equality
    // concerns the underlying commit, while receipts retain the literal object.
    let head_commit = git(root, &["rev-parse", "--verify", &format!("{head}^{{commit}}")])?;
    // A new branch needs an established merge base. An acquisition failure or
    // self-comparison is NOT PROVEN, never eight vacuous successful checks.
    let base = if base == "auto" {
        if resolved_base == head_commit {
            bail!(
                "automatic publication base equals pushed head; establish the real branch baseline"
            );
        }
        let bases = git(root, &["merge-base", "--all", &resolved_base, &head])
            .context("automatic publication merge-base is unavailable")?;
        if bases.lines().count() != 1 {
            bail!("automatic publication merge-base is ambiguous");
        }
        bases
    } else {
        resolved_base
    };
    if config.base_ref.as_deref() == Some("auto") && base == head_commit {
        bail!(
            "effective automatic publication merge-base equals pushed head; establish the real branch baseline"
        );
    }
    let tree = git(root, &["rev-parse", "--verify", &format!("{head}^{{tree}}")])?;
    let mut selected = Vec::new();
    let mut skipped = Vec::new();
    for gate in &policy.gates {
        if is_mechanical_gate(gate) {
            if !gate.required
                || gate.quarantine
                || gate.command != format!("cargo xtask commit-check {}", gate.name)
            {
                bail!(
                    "publication consistency gate {} has unsupported execution/enforcement",
                    gate.name
                );
            }
            let mut gate = gate.clone();
            gate.tier = "publication".to_string();
            selected.push(PlannedGate { gate, role: super::GatePlanningRole::Static,
                reason: format!("committed consistency at {base}..{head}, tree {tree}; not product qualification") });
        } else if gate.tier == "pr_fast" || gate.name == "changie_fragment_staged" {
            skipped.push(SkippedGate { name: gate.name.clone(), role: None,
                reason: format!("DEFERRED: affected candidate/late qualification retains `{}`; not passed or inapplicable", gate.command) });
        }
    }
    let mut selected_names: Vec<_> = selected.iter().map(|gate| gate.gate.name.as_str()).collect();
    selected_names.sort_unstable();
    if selected_names != REQUIRED_CHECKS {
        bail!(
            "publication policy must select the complete consistency role {REQUIRED_CHECKS:?}; selected {selected_names:?}"
        );
    }
    Ok(GatePlan {
        tier: GateTier::Publication,
        base,
        scope: None,
        scope_ok: true,
        fallback_used: false,
        fallback_reason: None,
        package_args: Vec::new(),
        selected,
        skipped,
        // Existing receipt field carries the frozen snapshot; the publication tier
        // distinguishes it from an index snapshot without a second receipt format.
        staged_tree_oid: Some(tree),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};
    use tempfile::{TempDir, tempdir};

    fn fixture_git(root: &Path, args: &[&str]) -> Result<String> {
        let mut command = Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                command.env_remove(key);
            }
        }
        let output = command
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", if cfg!(windows) { "NUL" } else { "/dev/null" })
            .args(args)
            .output()?;
        if !output.status.success() {
            bail!("fixture git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        }
        Ok(String::from_utf8(output.stdout)?.trim().to_string())
    }

    fn fixture() -> Result<(TempDir, String, String)> {
        let dir = tempdir()?;
        let root = dir.path();
        fixture_git(root, &["init", "-b", "main"])?;
        fixture_git(root, &["config", "user.name", "Publication fixture"])?;
        fixture_git(root, &["config", "user.email", "fixture@example.invalid"])?;
        fixture_git(root, &["config", "commit.gpgsign", "false"])?;
        fixture_git(root, &["config", "core.hooksPath", "no-hooks"])?;
        fs::create_dir(root.join(".ci"))?;
        fs::write(
            root.join(".ci/gate-policy.yaml"),
            include_str!("../../../../.ci/gate-policy.yaml"),
        )?;
        fs::write(root.join("file.rs"), "fn example() {}\n")?;
        fixture_git(root, &["add", "."])?;
        fixture_git(root, &["commit", "-m", "base"])?;
        let base = fixture_git(root, &["rev-parse", "HEAD"])?;
        fixture_git(root, &["update-ref", "refs/remotes/origin/main", &base])?;
        fs::write(root.join("file.rs"), "fn changed() {}\n")?;
        fixture_git(root, &["add", "."])?;
        fixture_git(root, &["commit", "-m", "head"])?;
        let head = fixture_git(root, &["rev-parse", "HEAD"])?;
        Ok((dir, base, head))
    }

    fn config(base: &str, head: &str) -> GateRunnerConfig {
        GateRunnerConfig {
            tier: GateTier::Publication,
            base_ref: Some(base.into()),
            head_ref: Some(head.into()),
            ..GateRunnerConfig::default()
        }
    }

    #[test]
    fn publication_policy_selects_eight_existing_checks_and_retains_deferred_commands() -> Result<()>
    {
        let (dir, base, head) = fixture()?;
        let policy =
            super::super::load_policy_for_inspection(&dir.path().join(".ci/gate-policy.yaml"))?;
        let plan = plan(dir.path(), &policy, &config(&base, &head))?;
        let mut names: Vec<_> = plan.selected.iter().map(|gate| gate.gate.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "conflict_markers_staged",
                "forbidden_machine_paths",
                "from_raw_staged",
                "rustfmt_staged",
                "staged_config_syntax",
                "staged_exec_mode_policy",
                "staged_oversized_or_binary",
                "whitespace_check"
            ]
        );
        assert_eq!(plan.base, base);
        assert_eq!(
            plan.staged_tree_oid,
            Some(fixture_git(dir.path(), &["rev-parse", "HEAD^{tree}"])?)
        );
        for gate in policy
            .gates
            .iter()
            .filter(|gate| gate.tier == "pr_fast" || gate.name == "changie_fragment_staged")
        {
            let deferred = plan
                .skipped
                .iter()
                .find(|row| row.name == gate.name)
                .context("retained disposition")?;
            assert!(deferred.reason.starts_with("DEFERRED:"));
            assert!(deferred.reason.contains(&gate.command));
        }
        Ok(())
    }

    #[test]
    fn publication_rejects_dirty_policy_and_changed_checkout() -> Result<()> {
        let (dir, base, head) = fixture()?;
        let config = config(&base, &head);
        fs::write(dir.path().join(".ci/gate-policy.yaml"), "gates: []\n")?;
        assert!(validate_config(dir.path(), &config).is_err());
        fixture_git(dir.path(), &["checkout", "--", ".ci/gate-policy.yaml"])?;
        assert!(validate_config(dir.path(), &config).is_ok());
        fs::write(dir.path().join("rustfmt.toml"), "edition = '2024'\n")?;
        assert!(validate_config(dir.path(), &config).is_err());
        fs::remove_file(dir.path().join("rustfmt.toml"))?;
        fixture_git(dir.path(), &["checkout", "--detach", &base])?;
        assert!(validate_config(dir.path(), &config).is_err());
        Ok(())
    }

    #[test]
    fn publication_rejects_missing_base_self_auto_and_missing_objects() -> Result<()> {
        let (dir, _base, head) = fixture()?;
        let policy =
            super::super::load_policy_for_inspection(&dir.path().join(".ci/gate-policy.yaml"))?;
        let mut missing = config("auto", &head);
        let mut mutable_head = config("auto", &head);
        mutable_head.head_ref = Some("HEAD".into());
        assert!(
            validate_config(dir.path(), &mutable_head).is_err(),
            "mutable heads cannot bind pushed evidence"
        );
        missing.base_ref = None;
        assert!(plan(dir.path(), &policy, &missing).is_err());
        assert!(plan(dir.path(), &policy, &config("does-not-exist", &head)).is_err());
        fixture_git(dir.path(), &["update-ref", "-d", "refs/remotes/origin/main"])?;
        assert!(
            plan(dir.path(), &policy, &config("auto", &head)).is_err(),
            "local main == HEAD is not a new-branch baseline"
        );
        Ok(())
    }

    #[test]
    fn publication_annotated_tag_keeps_object_identity_with_a_real_baseline() -> Result<()> {
        let (dir, base, head) = fixture()?;
        fixture_git(dir.path(), &["tag", "-a", "publication-fixture", "-m", "fixture"])?;
        let tag = fixture_git(dir.path(), &["rev-parse", "publication-fixture"])?;
        assert_ne!(tag, head);
        let policy =
            super::super::load_policy_for_inspection(&dir.path().join(".ci/gate-policy.yaml"))?;
        let result = plan(dir.path(), &policy, &config("auto", &tag))?;
        assert_eq!(result.base, base);
        assert_eq!(
            result.staged_tree_oid,
            Some(fixture_git(dir.path(), &["rev-parse", "HEAD^{tree}"])?)
        );
        assert!(result.selected.iter().all(|row| row.reason.contains(&tag)));
        Ok(())
    }

    #[test]
    fn publication_auto_base_rejects_annotated_tag_at_its_peeled_commit() -> Result<()> {
        let (dir, _base, head) = fixture()?;
        fixture_git(dir.path(), &["tag", "-a", "publication-fixture", "-m", "fixture"])?;
        let tag = fixture_git(dir.path(), &["rev-parse", "publication-fixture"])?;
        assert_ne!(tag, head);
        fixture_git(dir.path(), &["update-ref", "refs/remotes/origin/main", &head])?;
        let policy =
            super::super::load_policy_for_inspection(&dir.path().join(".ci/gate-policy.yaml"))?;
        assert!(
            plan(dir.path(), &policy, &config("auto", &tag)).is_err(),
            "annotated tag object must not disguise an automatic self-baseline"
        );
        Ok(())
    }

    #[test]
    fn publication_auto_base_rejects_remote_descendant_of_pushed_head() -> Result<()> {
        let (dir, _base, head) = fixture()?;
        fixture_git(dir.path(), &["tag", "-a", "publication-fixture", "-m", "fixture"])?;
        let tag = fixture_git(dir.path(), &["rev-parse", "publication-fixture"])?;
        let policy =
            super::super::load_policy_for_inspection(&dir.path().join(".ci/gate-policy.yaml"))?;
        fs::write(dir.path().join("later.rs"), "fn later() {}\n")?;
        fixture_git(dir.path(), &["add", "."])?;
        fixture_git(dir.path(), &["commit", "-m", "remote descendant"])?;
        let child = fixture_git(dir.path(), &["rev-parse", "HEAD"])?;
        fixture_git(dir.path(), &["update-ref", "refs/remotes/origin/main", &child])?;
        fixture_git(dir.path(), &["checkout", "--detach", &head])?;
        assert_ne!(child, head);
        assert_eq!(fixture_git(dir.path(), &["merge-base", &child, &head])?, head);
        for submitted in [&head, &tag] {
            assert!(
                plan(dir.path(), &policy, &config("auto", submitted)).is_err(),
                "a remote descendant cannot make commit or annotated-tag publication vacuously pass"
            );
        }
        Ok(())
    }

    #[test]
    fn publication_auto_base_rejects_unrelated_history() -> Result<()> {
        let (dir, _base, _head) = fixture()?;
        let policy =
            super::super::load_policy_for_inspection(&dir.path().join(".ci/gate-policy.yaml"))?;
        fixture_git(dir.path(), &["checkout", "--orphan", "unrelated"])?;
        fixture_git(dir.path(), &["commit", "-m", "unrelated history"])?;
        let head = fixture_git(dir.path(), &["rev-parse", "HEAD"])?;
        assert!(
            plan(dir.path(), &policy, &config("auto", &head)).is_err(),
            "failed merge-base acquisition must never fall back to a guessed baseline"
        );
        Ok(())
    }

    #[test]
    fn publication_rejects_filtered_or_weakened_policy_execution() -> Result<()> {
        let (dir, base, head) = fixture()?;
        let mut policy =
            super::super::load_policy_for_inspection(&dir.path().join(".ci/gate-policy.yaml"))?;
        let mut filtered = config(&base, &head);
        filtered.gate_filter = Some("whitespace_check".into());
        assert!(validate_config(dir.path(), &filtered).is_err());
        policy
            .gates
            .iter_mut()
            .find(|gate| is_mechanical_gate(gate))
            .context("mechanical gate present")?
            .required = false;
        assert!(plan(dir.path(), &policy, &config(&base, &head)).is_err());
        Ok(())
    }

    #[test]
    fn publication_rejects_incomplete_or_substituted_consistency_role() -> Result<()> {
        let (dir, base, head) = fixture()?;
        let policy = load_policy(dir.path(), &head)?;
        assert_eq!(plan(dir.path(), &policy, &config(&base, &head))?.selected.len(), 8);
        for name in REQUIRED_CHECKS {
            let mut missing_tag = policy.clone();
            missing_tag
                .gates
                .iter_mut()
                .find(|gate| gate.name == name)
                .context("required check present")?
                .tags
                .retain(|tag| tag != "publication-consistency");
            assert!(
                plan(dir.path(), &missing_tag, &config(&base, &head)).is_err(),
                "untagged {name}"
            );
            let mut missing_row = policy.clone();
            missing_row.gates.retain(|gate| gate.name != name);
            assert!(
                plan(dir.path(), &missing_row, &config(&base, &head)).is_err(),
                "missing {name}"
            );
        }
        let mut duplicate = policy.clone();
        let check = duplicate
            .gates
            .iter()
            .find(|gate| is_mechanical_gate(gate))
            .context("required check present")?
            .clone();
        duplicate.gates.push(check);
        assert!(plan(dir.path(), &duplicate, &config(&base, &head)).is_err());
        let mut substituted = policy;
        substituted
            .gates
            .iter_mut()
            .find(|gate| gate.name == "whitespace_check")
            .context("whitespace check present")?
            .command = "cargo xtask commit-check staged_tree_identity".into();
        assert!(plan(dir.path(), &substituted, &config(&base, &head)).is_err());
        Ok(())
    }

    #[test]
    fn publication_policy_load_uses_committed_object_despite_worktree_change() -> Result<()> {
        let (dir, _base, head) = fixture()?;
        let committed = load_policy(dir.path(), &head)?;
        fs::write(dir.path().join(".ci/gate-policy.yaml"), "not: [valid yaml\n")?;
        let loaded = load_policy(dir.path(), &head)?;
        assert_eq!(loaded.gates.len(), committed.gates.len());
        assert_eq!(loaded.gates.iter().filter(|gate| is_mechanical_gate(gate)).count(), 8);
        Ok(())
    }

    #[test]
    fn publication_auto_base_never_uses_last_commit_fallback() -> Result<()> {
        let (dir, base, _head) = fixture()?;
        fixture_git(dir.path(), &["checkout", "-b", "feature"])?;
        fs::write(dir.path().join("last.rs"), "fn last() {}\n")?;
        fixture_git(dir.path(), &["add", "."])?;
        fixture_git(dir.path(), &["commit", "-m", "last"])?;
        let head = fixture_git(dir.path(), &["rev-parse", "HEAD"])?;
        fixture_git(dir.path(), &["branch", "-D", "main"])?;
        fixture_git(dir.path(), &["update-ref", "-d", "refs/remotes/origin/main"])?;
        assert_eq!(fixture_git(dir.path(), &["diff", "--name-only", "HEAD~1", &head])?, "last.rs");
        assert_eq!(
            fixture_git(dir.path(), &["diff", "--name-only", &base, &head])?,
            "file.rs\nlast.rs"
        );
        let policy = load_policy(dir.path(), &head)?;
        assert!(plan(dir.path(), &policy, &config("auto", &head)).is_err());
        assert_eq!(plan(dir.path(), &policy, &config(&base, &head))?.base, base);
        assert!(plan(dir.path(), &policy, &config("unavailable-explicit-base", &head)).is_err());
        Ok(())
    }

    #[test]
    fn publication_auto_base_rejects_ambiguous_merge_bases() -> Result<()> {
        let (dir, base, head) = fixture()?;
        let tree = fixture_git(dir.path(), &["rev-parse", &format!("{head}^{{tree}}")])?;
        let left = fixture_git(dir.path(), &["commit-tree", &tree, "-p", &base, "-m", "left"])?;
        let right = fixture_git(dir.path(), &["commit-tree", &tree, "-p", &base, "-m", "right"])?;
        let main = fixture_git(
            dir.path(),
            &["commit-tree", &tree, "-p", &left, "-p", &right, "-m", "main"],
        )?;
        let subject = fixture_git(
            dir.path(),
            &["commit-tree", &tree, "-p", &right, "-p", &left, "-m", "subject"],
        )?;
        assert_eq!(
            fixture_git(dir.path(), &["merge-base", "--all", &main, &subject])?.lines().count(),
            2
        );
        fixture_git(dir.path(), &["update-ref", "refs/remotes/origin/main", &main])?;
        fixture_git(dir.path(), &["checkout", "--detach", &subject])?;
        let policy = load_policy(dir.path(), &subject)?;
        assert!(plan(dir.path(), &policy, &config("auto", &subject)).is_err());
        Ok(())
    }
}
