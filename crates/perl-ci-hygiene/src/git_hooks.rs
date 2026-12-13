use color_eyre::eyre::{Context, Result};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A `git` command bound to the caller's `.current_dir`, never to an
/// inherited repository.
///
/// `Command` inherits the process environment, so a stray `GIT_DIR`,
/// `GIT_WORK_TREE`, or `GIT_COMMON_DIR` would redirect enumeration,
/// configuration, and resolution at another repository despite
/// `.current_dir` (#17426 review). Every git invocation in this module —
/// production and test helpers alike — goes through here.
fn git_command() -> Command {
    let mut command = Command::new("git");
    command.env_remove("GIT_DIR").env_remove("GIT_WORK_TREE").env_remove("GIT_COMMON_DIR");
    command
}

mod install {
    pub(super) const PRE_COMMIT_HOOK: &str = r#"#!/usr/bin/env bash
set -euo pipefail

GIT_USER_NAME="$(git config user.name 2>/dev/null || true)"
GIT_USER_EMAIL="$(git config user.email 2>/dev/null || true)"

if [ "$GIT_USER_NAME" = "Codex Release Validation" ] || \
   [ "$GIT_USER_EMAIL" = "codex-release-validation@example.invalid" ] || \
   [ "$GIT_USER_NAME" = "xtask hook tests" ] || \
   [ "$GIT_USER_EMAIL" = "xtask@example.invalid" ]; then
    echo "❌ Refusing commit with placeholder git identity"
    echo "   user.name:  $GIT_USER_NAME"
    echo "   user.email: $GIT_USER_EMAIL"
    echo ""
    echo "   Fix this repo-local override first:"
    echo "   git config --local --unset-all user.name"
    echo "   git config --local --unset-all user.email"
    exit 1
fi

# Format the staged Rust diff before the gate inspects it.
#
# `rustfmt_staged` in the commit gate below blocks a commit whose staged Rust
# would be reformatted. Formatting the diff first turns that block into a
# self-heal: the common case (a few unformatted lines in the files you are
# already committing) is fixed and re-staged instead of bouncing you out to
# run a workspace-wide `cargo xtask fmt` by hand.
#
# Only fully staged files are rewritten. A file that is staged *and*
# separately modified in the worktree is reported and left alone, so this can
# never sweep unstaged work into the commit.
#
# Non-fatal on its own: if rustfmt is unavailable the gate below still blocks,
# so a missing formatter cannot turn into a silently unformatted commit.
#
# A failed run leaves nothing half-done. Files are formatted in memory first,
# and any write or re-stage failure restores the original bytes, so the
# worktree and the index stay in step and the gate below judges the same tree
# you started with. The one exception — a rollback that itself fails — is
# reported by name in the command's own output above this warning.
echo "Formatting staged Rust diff: cargo xtask fmt --staged"
cargo xtask fmt --staged || echo "⚠️  staged formatting did not run; the commit gate below still applies"

echo "Running exact staged commit gate: cargo xtask precommit"
cargo xtask precommit
"#;

    pub(super) fn print_install_summary() {
        println!("✅ Installed pre-commit and pre-push hooks");
        println!(
            "   The pre-commit hook blocks placeholder identities, formats the staged Rust diff \
             ('cargo xtask fmt --staged'), then runs 'cargo xtask precommit'"
        );
        println!("   The pre-push hook runs 'nix develop -c just pr-fast' before each push");
        println!(
            "   The pre-push hook also refuses non-fast-forward updates and protected-ref rewrites \
             (escape hatch: PERL_LSP_ALLOW_HISTORY_REWRITE=\"<remote-ref>\")"
        );
        println!("   Skip with: git commit --no-verify / git push --no-verify");
    }
}

pub(crate) fn pre_commit_hook_script() -> &'static str {
    install::PRE_COMMIT_HOOK
}

pub(crate) fn pre_push_hook_script() -> &'static str {
    // The checked-in hook is the single authority for these bytes. Embedding
    // it with include_str! instead of a second hand-maintained copy removes the
    // drift the parity test below used to police, and keeps shell text out of a
    // Rust string literal that static analysis would read as Rust seams (#17484).
    PRE_PUSH_HOOK
}

/// The checked-in `hooks/pre-push`, byte for byte.
const PRE_PUSH_HOOK: &str = include_str!("../../../hooks/pre-push");

/// Worktree-relative hooks directory managed by the installer (#17414 rule C).
///
/// Stored as a repo-local relative `core.hooksPath`, so every linked worktree
/// resolves it against its own top level (`<tree>/.githooks`) while sharing
/// the one config value in the common `.git/config`. Must stay relative: an
/// absolute value would fork all trees onto one shared directory again.
pub(crate) const INSTALLER_HOOKS_PATH: &str = ".githooks";

pub(crate) fn cmd_install_githooks(repo_root: &Path) -> Result<i32> {
    // The shared config flip takes effect in every tree at once, so every
    // existing tree is provisioned in the same run: otherwise siblings
    // without a .githooks dir yet would run unguarded until their own first
    // provision (#17426 review). Writes land before the flip, so a failed
    // flip leaves trees on their old (guarded) common-dir hooks.
    for tree in worktree_roots(repo_root)? {
        let hooks_dir = tree.join(INSTALLER_HOOKS_PATH);
        fs::create_dir_all(&hooks_dir)?;
        write_git_hook(&hooks_dir.join("pre-commit"), install::PRE_COMMIT_HOOK)?;
        write_git_hook(&hooks_dir.join("pre-push"), pre_push_hook_script())?;
    }
    set_installer_hooks_path(repo_root)?;

    install::print_install_summary();
    Ok(0)
}

/// Every worktree root (main checkout plus linked trees) sharing this repo.
///
/// Stale entries whose directories are gone are skipped: there is nothing to
/// guard there. An enumeration failure is loud — installing into one tree
/// while siblings stay unknown would silently unguard them at the flip.
fn worktree_roots(repo_root: &Path) -> Result<Vec<PathBuf>> {
    let output = git_command()
        .current_dir(repo_root)
        .args(["worktree", "list", "--porcelain", "-z"])
        .output()
        .with_context(|| format!("listing worktrees from {}", repo_root.display()))?;
    if !output.status.success() {
        return Err(color_eyre::eyre::eyre!(
            "git worktree list failed in {}: {}",
            repo_root.display(),
            String::from_utf8_lossy(&output.stderr).trim_end()
        ));
    }
    // NUL-delimited: a worktree path may itself contain a newline, which
    // line-based parsing cannot recover (#17426 review).
    let stdout =
        String::from_utf8(output.stdout).context("git worktree list emitted non-UTF8 output")?;
    let roots = parse_worktree_roots_porcelain_z(&stdout);
    if roots.is_empty() {
        return Err(color_eyre::eyre::eyre!(
            "git worktree list reported no live trees in {}",
            repo_root.display()
        ));
    }
    Ok(roots)
}

/// Live worktree roots from `git worktree list --porcelain -z` output.
///
/// Fields split on NUL, so paths containing newlines survive; stale
/// entries whose directories are gone are dropped.
fn parse_worktree_roots_porcelain_z(output: &str) -> Vec<PathBuf> {
    output
        .split('\0')
        .filter_map(|field| field.strip_prefix("worktree "))
        .map(PathBuf::from)
        .filter(|root| root.is_dir())
        .collect()
}

/// Check that installed hooks match the repository-generated authorities.
pub(crate) fn check_githooks(repo_root: &Path) -> Result<i32> {
    let hooks_dir = resolve_git_hooks_dir(repo_root)?;
    let expected = [
        ("pre-commit", pre_commit_hook_script().to_string()),
        ("pre-push", pre_push_hook_script().to_string()),
    ];
    let mut status = 0;
    for (name, expected_script) in expected {
        let path = hooks_dir.join(name);
        let actual = match fs::read_to_string(&path) {
            Ok(actual) => actual,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                println!("NOT_PROVEN: installed hook is missing: {}", path.display());
                status = 1;
                continue;
            }
            Err(error) => {
                println!("NOT_PROVEN: cannot read installed hook {}: {error}", path.display());
                status = 1;
                continue;
            }
        };
        if normalize_hook(&actual) == normalize_hook(&expected_script) && is_executable(&path) {
            println!("current: {name}");
        } else {
            println!("stale: {name} ({})", path.display());
            status = 1;
        }
    }
    Ok(status)
}

fn normalize_hook(script: &str) -> String {
    script.replace("\r\n", "\n").trim_end().to_string()
}

/// Point this repository at the installer-managed per-worktree hooks dir.
///
/// `--local` from a linked worktree lands in the shared common `.git/config`,
/// which is exactly what rule C wants: one relative value, resolved per tree.
/// The toolchain never writes the common hooks dir again; whatever remains
/// there is inert (git ignores it while `core.hooksPath` is set).
fn set_installer_hooks_path(repo_root: &Path) -> Result<()> {
    let output = git_command()
        .current_dir(repo_root)
        .args(["config", "--local", "core.hooksPath", INSTALLER_HOOKS_PATH])
        .output()
        .with_context(|| format!("setting core.hooksPath from {}", repo_root.display()))?;

    if !output.status.success() {
        return Err(color_eyre::eyre::eyre!(
            "git config --local core.hooksPath failed in {}: {}",
            repo_root.display(),
            String::from_utf8_lossy(&output.stderr).trim_end()
        ));
    }
    Ok(())
}

fn resolve_git_hooks_dir(repo_root: &Path) -> Result<PathBuf> {
    let output = git_command()
        .current_dir(repo_root)
        .args(["rev-parse", "--git-path", "hooks"])
        .output()
        .with_context(|| format!("resolving git hooks dir from {}", repo_root.display()))?;

    if !output.status.success() {
        return Err(color_eyre::eyre::eyre!(
            "git rev-parse --git-path hooks failed in {}: {}",
            repo_root.display(),
            String::from_utf8_lossy(&output.stderr).trim_end()
        ));
    }

    let hooks_path = String::from_utf8(output.stdout)
        .context("git rev-parse --git-path hooks emitted non-UTF8 output")?;
    let hooks_path = hooks_path.trim();
    let hooks_dir = PathBuf::from(hooks_path);

    Ok(if hooks_dir.is_absolute() { hooks_dir } else { repo_root.join(hooks_dir) })
}

fn write_git_hook(hook_path: &Path, hook: &str) -> Result<()> {
    if fs::symlink_metadata(hook_path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        fs::remove_file(hook_path)
            .with_context(|| format!("removing legacy symlink {:?}", hook_path))?;
    }
    fs::write(hook_path, format!("{hook}\n"))
        .with_context(|| format!("writing {:?}", hook_path))?;
    #[cfg(unix)]
    {
        fs::set_permissions(hook_path, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("setting executable bit for {:?}", hook_path))?;
    }
    Ok(())
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_repo() -> Result<PathBuf> {
        let path = std::env::temp_dir().join(format!(
            "perl-ci-hygiene-hooks-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(&path)?;
        let status = git_command().args(["init", "--quiet"]).current_dir(&path).status()?;
        if !status.success() {
            return Err(color_eyre::eyre::eyre!("git init failed"));
        }
        Ok(path)
    }

    #[test]
    fn pre_commit_guard_precedes_exact_staged_gate() -> Result<()> {
        let hook = pre_commit_hook_script();
        let guard = hook
            .find("Refusing commit with placeholder git identity")
            .ok_or_else(|| color_eyre::eyre::eyre!("placeholder identity guard missing"))?;
        let gate = hook
            .find("cargo xtask precommit")
            .ok_or_else(|| color_eyre::eyre::eyre!("staged gate missing"))?;
        assert!(guard < gate);
        // Note this asserts the absence of a bare workspace-wide `cargo fmt`.
        // The staged formatter is `cargo xtask fmt --staged`, which does not
        // match — see `pre_commit_formats_staged_diff_before_the_gate`.
        assert!(!hook.contains("cargo fmt"));
        assert!(!hook.contains("cargo clippy"));
        assert!(!hook.contains("cargo test"));
        assert!(!hook.contains("ripr"));
        Ok(())
    }

    #[test]
    fn pre_commit_never_publishes_the_non_rust_inventory_reference() {
        // #14688: the tracked inventory Markdown is a default-branch
        // publication, not branch merge authority. A hook that regenerates
        // and stages it makes every independently based branch write the
        // same whole-repository snapshot, which is exactly the conflict
        // topology `xtask/tests/non_rust_inventory_conflict_topology.rs`
        // rejects end to end.
        let hook = pre_commit_hook_script();
        assert!(
            !hook.contains("non-rust inventory --write"),
            "generated pre-commit hook must not publish the non-Rust inventory reference"
        );
        assert!(
            !hook.contains("docs/policy/NON_RUST_INVENTORY.md"),
            "generated pre-commit hook must not stage the published inventory reference"
        );
    }

    #[test]
    fn pre_commit_formats_staged_diff_before_the_gate() -> Result<()> {
        // Ordering is the hook's contract: format the staged diff, then let the
        // gate judge the result. Reversed, the gate would reject an index the
        // very next step was about to fix. Nothing else asserted that the
        // formatting step is present at all, so a reorder or a deletion would
        // have gone unnoticed.
        let hook = pre_commit_hook_script();
        let guard = hook
            .find("Refusing commit with placeholder git identity")
            .ok_or_else(|| color_eyre::eyre::eyre!("placeholder identity guard missing"))?;
        let format = hook
            .find("cargo xtask fmt --staged")
            .ok_or_else(|| color_eyre::eyre::eyre!("staged formatting step missing"))?;
        let gate = hook
            .find("cargo xtask precommit")
            .ok_or_else(|| color_eyre::eyre::eyre!("staged gate missing"))?;
        assert!(guard < format, "identity guard must run before staged formatting");
        assert!(format < gate, "staged formatting must run before the commit gate");
        Ok(())
    }

    #[test]
    fn pre_push_hook_refuses_non_fast_forward_updates() -> Result<()> {
        // Issue #17427 (traps T1/T5): the generated hook must deny any ref
        // update that discards remote commits, before any gate runs, and the
        // refusal must carry a recovery order plus the documented admit-list
        // escape hatch. The hatch binds the re-push to the inspected tip
        // (--force-with-lease), never plain --force, so a concurrent push
        // after inspection fails instead of being erased (#17431 review).
        let hook = pre_push_hook_script();
        for marker in [
            "merge-base --is-ancestor",
            "Refusing non-fast-forward",
            "Recover with: git fetch $RECOVERY_REMOTE $RECOVERY_REF",
            "git rebase FETCH_HEAD",
            "PERL_LSP_ALLOW_HISTORY_REWRITE",
            "printf -v RECOVERY_LEASE '%q'",
            "--force-with-lease=$RECOVERY_LEASE",
        ] {
            assert!(hook.contains(marker), "hook must contain push-path refusal marker {marker:?}");
        }
        let refusal = hook
            .find("Refusing non-fast-forward")
            .ok_or_else(|| color_eyre::eyre::eyre!("refusal headline must exist in hook script"))?;
        let gate = hook.find("just pr-fast").ok_or_else(|| {
            color_eyre::eyre::eyre!("fast gate invocation must exist in hook script")
        })?;
        assert!(
            refusal < gate,
            "refusal must precede the gates so doomed pushes fail fast without running them"
        );
        Ok(())
    }

    #[test]
    fn pre_push_hook_refuses_protected_ref_deletion() {
        // Issue #17427: deleting a protected branch must be refused even
        // though deletions of ordinary branches still skip the gate below.
        let hook = pre_push_hook_script();
        assert!(
            hook.contains("PROTECTED_BRANCHES=\"main master\""),
            "hook must name the protected short branch names"
        );
        assert!(
            hook.contains("Refusing deletion of protected ref"),
            "hook must refuse protected-ref deletion with a recovery order"
        );
    }

    #[test]
    fn pre_push_hook_aborts_after_self_heal() {
        // #17431 review (upgrade barrier): when the installed hook detects
        // drift and heals itself, it must refuse the current push instead
        // of guarding it with stale logic — the fresh guards run on re-push.
        let hook = pre_push_hook_script();
        assert!(
            hook.contains("This push was refused so stale logic never guards it"),
            "hook must abort the push it healed during"
        );
        assert!(
            hook.contains("could not be self-updated"),
            "hook must name the failed-heal path honestly instead of claiming an update"
        );
    }

    #[test]
    fn pre_push_hook_self_heal_never_downgrades() {
        // #17431 review wave 3 (downgrade barrier): when the checkout copy
        // predates the installed hook, self-heal must keep the installed
        // hook and continue under its guards — never copy the older file
        // over the newer installation. Only a strictly newer checkout copy
        // upgrades (and refuses that one push).
        let hook = pre_push_hook_script();
        for marker in [
            "# pre-push-hook-version: 4",
            "hook_version()",
            "\"$checkout_version\" -gt \"$installed_version\"",
            "keeping the installed hook. Update this branch/worktree",
        ] {
            assert!(hook.contains(marker), "hook must contain downgrade-barrier marker {marker:?}");
        }
    }

    #[test]
    fn pre_push_hook_self_heal_replaces_atomically() {
        // #17431 review wave 4: the upgrade copy must stage to a temp file
        // and rename over the installed hook — a failed cp must never leave
        // $0 truncated, or later pushes run a broken hook.
        let hook = pre_push_hook_script();
        for marker in ["heal_tmp=\"$0.tmp.$$\"", "mv \"$heal_tmp\" \"$0\"", "rm -f \"$heal_tmp\""] {
            assert!(hook.contains(marker), "hook must contain atomic-replace marker {marker:?}");
        }
        assert!(
            !hook.contains("cp \"$REPO_ROOT_FOR_HOOK/hooks/pre-push\" \"$0\""),
            "hook must not copy directly over the installed hook"
        );
    }

    // The generated hook guards its validation children with `command -v
    // python3`, a POSIX-only name (Windows ships `python.exe`), so the
    // end-to-end fixture below can only hold on unix.
    #[cfg(unix)]
    #[test]
    fn generated_pre_push_validation_children_preserve_outer_repository() -> Result<()> {
        let area = std::env::temp_dir().join(format!(
            "hook-validation-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(&area)?;
        let hook = area.join("generated-pre-push");
        fs::write(&hook, pre_push_hook_script())?;
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts/tests/test_pre_push_validation_child.py");
        let output = Command::new("python3")
            .arg(script)
            .arg("--hook")
            .arg(&hook)
            .arg("--evidence")
            .arg(&area)
            .output()?;
        assert!(
            output.status.success(),
            "generated hook qualification failed; evidence {}\nstdout: {}\nstderr: {}",
            area.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        // This run is deliberately retained under the caller's task TEMP.
        // Print the success path too so its owner can manage evidence retention.
        std::io::Write::write_all(
            &mut std::io::stderr(),
            format!("retained generated hook evidence: {}\n", area.display()).as_bytes(),
        )?;
        Ok(())
    }

    #[test]
    fn embedded_pre_push_is_the_resolver_refusing_hook() {
        // Asserts on the returned bytes directly, with no env!/? around the
        // assertion, so the embedded hook's content is observed by a plain
        // oracle and not only by the file-parity comparison below.
        let script = pre_push_hook_script();
        assert_eq!(script.lines().next(), Some("#!/usr/bin/env bash"));
        assert_eq!(
            script.lines().find(|line| line.starts_with("# pre-push-hook-version:")),
            Some("# pre-push-hook-version: 4")
        );
        assert!(script.contains(
            "cargo run -q -p perl-ci-hygiene --bin resolve-package-name --locked -- \"crates/${SINGLE_CRATE_DIR}\""
        ));
        assert!(script.contains("refusing the single-crate gate."));
        assert!(!script.contains("cargo xtask resolve-package-name"));
    }

    #[test]
    fn embedded_pre_push_matches_checked_in_hook() -> Result<()> {
        // The installer writes the embedded bytes; the traps and the
        // drift detectors compare against hooks/pre-push. If the two
        // drift apart, installed hooks silently stop matching the
        // authority they are verified against.
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let checked_in = fs::read_to_string(manifest.join("../../hooks/pre-push"))?;
        assert_eq!(
            normalize_hook(pre_push_hook_script()),
            normalize_hook(&checked_in),
            "embedded pre-push bytes must match hooks/pre-push"
        );
        Ok(())
    }

    #[test]
    fn installed_pre_push_hook_carries_push_path_refusal() -> Result<()> {
        // The installer must write the refusal into the installed hook, and
        // `check_githooks` must verify those installed bytes as current.
        let repo = temp_repo()?;
        cmd_install_githooks(&repo)?;
        assert_eq!(check_githooks(&repo)?, 0);

        let hooks_dir = resolve_git_hooks_dir(&repo)?;
        let installed = fs::read_to_string(hooks_dir.join("pre-push"))?;
        for marker in [
            "merge-base --is-ancestor",
            "Refusing non-fast-forward",
            "Refusing deletion of protected ref",
            "PERL_LSP_ALLOW_HISTORY_REWRITE",
        ] {
            assert!(
                installed.contains(marker),
                "installed pre-push hook must contain push-path refusal marker {marker:?}"
            );
        }
        fs::remove_dir_all(repo)?;
        Ok(())
    }

    #[test]
    fn installed_hook_check_detects_current_and_stale_versions() -> Result<()> {
        let repo = temp_repo()?;
        cmd_install_githooks(&repo)?;
        assert_eq!(check_githooks(&repo)?, 0);

        let hooks_dir = resolve_git_hooks_dir(&repo)?;
        fs::write(hooks_dir.join("pre-commit"), "stale\n")?;
        assert_eq!(check_githooks(&repo)?, 1);
        fs::remove_dir_all(repo)?;
        Ok(())
    }

    #[test]
    fn installer_sets_relative_hookspath_and_leaves_common_dir_alone() -> Result<()> {
        // #17414 rule C: the installer owns a repo-local relative
        // core.hooksPath and writes only the per-tree dir it resolves to.
        let repo = temp_repo()?;
        cmd_install_githooks(&repo)?;

        let output = git_command()
            .current_dir(&repo)
            .args(["config", "--get", "core.hooksPath"])
            .output()?;
        assert!(output.status.success());
        let value = String::from_utf8(output.stdout)?;
        assert_eq!(value.trim(), INSTALLER_HOOKS_PATH);
        assert!(
            Path::new(value.trim()).is_relative(),
            "core.hooksPath must stay worktree-relative"
        );

        assert!(resolve_git_hooks_dir(&repo)? == repo.join(INSTALLER_HOOKS_PATH));
        assert!(repo.join(INSTALLER_HOOKS_PATH).join("pre-push").is_file());
        assert!(repo.join(INSTALLER_HOOKS_PATH).join("pre-commit").is_file());
        assert!(!repo.join(".git").join("hooks").join("pre-push").exists());
        assert!(!repo.join(".git").join("hooks").join("pre-commit").exists());
        fs::remove_dir_all(repo)?;
        Ok(())
    }

    #[test]
    fn installer_provisions_sibling_worktrees_in_the_same_run() -> Result<()> {
        // #17426 review: the shared config flip takes effect in every tree
        // at once, so installing from one tree must guard its siblings too.
        let repo = temp_repo()?;
        let seed = git_command()
            .current_dir(&repo)
            .args(["-c", "user.email=t@t", "-c", "user.name=t"])
            .arg("commit")
            .args(["--quiet", "--allow-empty", "-m", "seed"])
            .status()?;
        assert!(seed.success());
        let sib = repo.with_extension("sib");
        let added = git_command()
            .current_dir(&repo)
            .args(["worktree", "add", "--quiet"])
            .arg(&sib)
            .status()?;
        assert!(added.success());

        cmd_install_githooks(&repo)?;

        for tree in [&repo, &sib] {
            assert!(tree.join(INSTALLER_HOOKS_PATH).join("pre-push").is_file());
            assert!(tree.join(INSTALLER_HOOKS_PATH).join("pre-commit").is_file());
        }
        let output =
            git_command().current_dir(&sib).args(["config", "--get", "core.hooksPath"]).output()?;
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout)?.trim(), INSTALLER_HOOKS_PATH);

        fs::remove_dir_all(&sib)?;
        fs::remove_dir_all(repo)?;
        Ok(())
    }

    #[test]
    fn worktree_parser_keeps_stale_entries_out() {
        // Missing directories are dropped, never provisioned.
        let output = "worktree /definitely/not/here\0HEAD abc\0worktree /also/missing\0";
        assert!(parse_worktree_roots_porcelain_z(output).is_empty());
    }

    // Newlines are illegal in Windows path names, so the newline-path
    // case can only be built on Unix; the -z listing itself still runs
    // on every platform via the installer tests below.
    #[cfg(unix)]
    #[test]
    fn worktree_parser_survives_newline_paths() -> Result<()> {
        // #17426 review: NUL-delimited parsing must recover a path a
        // line-based parser would shred (and then drop as non-dir,
        // leaving that tree unguarded at the flip).
        let base = std::env::temp_dir().join(format!(
            "perl-ci-hygiene-hooks-nl-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        let odd = base.join("wt\nwith\nnewlines");
        fs::create_dir_all(&odd)?;
        let output = format!(
            "worktree {}\0HEAD abc123\0branch refs/heads/x\0worktree /also/missing\0",
            odd.display()
        );
        assert_eq!(parse_worktree_roots_porcelain_z(&output), vec![odd]);
        fs::remove_dir_all(base)?;
        Ok(())
    }

    /// Child-process probe: runs inside a child whose *inherited* environment
    /// carries hostile GIT_DIR/GIT_WORK_TREE/GIT_COMMON_DIR, and reports the
    /// installer outcome with a stdout marker. No-op under the normal harness
    /// (marker env absent), mirroring the `process::tests` child pattern.
    const INHERITED_GIT_ENV_FILTER: &str = "git_hooks::tests::inherited_git_env_child";
    const INHERITED_GIT_ENV_REPO: &str = "PERL_CI_HYGIENE_GIT_ENV_TEST_REPO";
    const INHERITED_GIT_ENV_DECOY: &str = "PERL_CI_HYGIENE_GIT_ENV_TEST_DECOY";
    const INHERITED_GIT_ENV_MARKER: &str = "INHERITED-GIT-ENV-OK";

    #[test]
    fn inherited_git_env_child() -> Result<()> {
        let repo = match std::env::var_os(INHERITED_GIT_ENV_REPO) {
            None => return Ok(()),
            Some(path) => PathBuf::from(path),
        };
        let decoy = PathBuf::from(std::env::var_os(INHERITED_GIT_ENV_DECOY).ok_or_else(|| {
            color_eyre::eyre::eyre!("child decoy path missing ({INHERITED_GIT_ENV_DECOY} unset)")
        })?);
        cmd_install_githooks(&repo)?;
        assert!(repo.join(INSTALLER_HOOKS_PATH).join("pre-push").is_file());
        let flipped = git_command()
            .current_dir(&decoy)
            .args(["config", "--get", "core.hooksPath"])
            .output()?;
        assert!(!flipped.status.success(), "decoy repo must not gain core.hooksPath");
        println!("{INHERITED_GIT_ENV_MARKER}");
        Ok(())
    }

    #[test]
    fn installer_ignores_inherited_git_repository_env() -> Result<()> {
        // #17426 review: a stray GIT_DIR/GIT_WORK_TREE/GIT_COMMON_DIR must
        // not redirect enumeration or the hooksPath flip at another repo.
        // #17426 review wave 2: the hostile variables are inherited by a
        // child probe process — the parent never mutates process env, so no
        // concurrently running test can observe the pollution (#1269).
        let repo = temp_repo()?;
        let decoy = temp_repo()?;
        let child = Command::new(std::env::current_exe()?)
            .args([INHERITED_GIT_ENV_FILTER, "--exact", "--nocapture"])
            .env("GIT_DIR", decoy.join(".git"))
            .env("GIT_WORK_TREE", decoy.as_os_str())
            .env("GIT_COMMON_DIR", decoy.join(".git"))
            .env(INHERITED_GIT_ENV_REPO, repo.as_os_str())
            .env(INHERITED_GIT_ENV_DECOY, decoy.as_os_str())
            .output()?;
        let stdout = String::from_utf8_lossy(&child.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&child.stderr).into_owned();
        fs::remove_dir_all(repo)?;
        fs::remove_dir_all(decoy)?;
        assert!(
            child.status.success() && stdout.contains(INHERITED_GIT_ENV_MARKER),
            "child probe must install under hostile inherited git env and report {INHERITED_GIT_ENV_MARKER}:\n{stdout}\n{stderr}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn installed_hook_check_rejects_non_executable_current_bytes() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let repo = temp_repo()?;
        cmd_install_githooks(&repo)?;
        let hooks_dir = resolve_git_hooks_dir(&repo)?;
        fs::set_permissions(hooks_dir.join("pre-commit"), fs::Permissions::from_mode(0o644))?;
        assert_eq!(check_githooks(&repo)?, 1);
        fs::remove_dir_all(repo)?;
        Ok(())
    }
}
