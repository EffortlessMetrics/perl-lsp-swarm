//! Read-only Git facts about the declared release subjects.

use super::refusal::{Refusal, RefusalCode, ensure};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;
use xtask::git_ancestry::{AncestryDisposition, is_ancestor};

/// Version-bearing paths admitted by `generate_release_topology.py` in addition
/// to the topology's own crate manifests. A test holds the two in agreement.
pub(crate) const VERSION_DERIVED_PATHS: [&str; 3] =
    ["Cargo.lock", "Cargo.toml", "vscode-extension/package.json"];

fn not_proven(detail: String) -> Refusal {
    Refusal::new(RefusalCode::NotProven, detail)
}

fn git<I, S>(repository: &Path, arguments: I) -> Result<Vec<u8>, Refusal>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = xtask::git_environment::isolate(Command::new("git"))
        .arg("--no-replace-objects")
        .args(arguments)
        .current_dir(repository)
        // A missing object must refuse, never reach a promisor remote.
        .env("GIT_NO_LAZY_FETCH", "1")
        .output()
        .map_err(|error| not_proven(format!("git could not run: {error}")))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(not_proven(format!("git failed: {}", stderr.trim())))
    }
}

pub(crate) fn committed_blob(
    repository: &Path,
    commit: &str,
    path: &str,
) -> Result<Vec<u8>, Refusal> {
    git(repository, ["cat-file", "blob", &format!("{commit}:{path}")])
}

/// Require `ancestor` to be `descendant` or one of its ancestors.
pub(crate) fn require_reachable(
    repository: &Path,
    ancestor: &str,
    descendant: &str,
    code: RefusalCode,
    claim: &str,
) -> Result<(), Refusal> {
    let receipt = is_ancestor(repository, ancestor, descendant);
    match receipt.disposition {
        // An annotated tag peels to a commit; the declared identity must be the commit.
        AncestryDisposition::Ancestor => ensure(
            receipt.base_sha.as_deref() == Some(ancestor)
                && receipt.head_sha.as_deref() == Some(descendant),
            RefusalCode::SubjectUnreachable,
            || format!("{claim}: {ancestor} or {descendant} is not itself a commit"),
        ),
        AncestryDisposition::Diverged | AncestryDisposition::Unrelated => Err(Refusal::new(
            code,
            format!("{claim}: {ancestor} is not reachable from {descendant}"),
        )),
        AncestryDisposition::NotProvenMissingObject => Err(Refusal::new(
            RefusalCode::SubjectUnreachable,
            format!(
                "{claim}: {ancestor} or {descendant} is not a commit in the declared repository"
            ),
        )),
        other => Err(not_proven(format!("{claim}: git ancestry is {}", other.as_str()))),
    }
}

/// Hold the complete frozen→prepared tree difference to in-place edits of
/// version-bearing files. Field-level edits inside them belong to the topology
/// checker; no caller-supplied path widens this set.
pub(crate) fn require_version_only_paths(
    repository: &Path,
    frozen: &str,
    prepared: &str,
    topology_manifests: &BTreeSet<String>,
) -> Result<(), Refusal> {
    let raw = git(
        repository,
        ["diff-tree", "-r", "-z", "--raw", "--no-renames", "--no-abbrev", frozen, prepared],
    )?;
    let raw = String::from_utf8(raw)
        .map_err(|_| not_proven("the prepared diff has a non-UTF-8 path".to_string()))?;
    let mut fields = raw.split('\0').filter(|field| !field.is_empty());
    while let Some(header) = fields.next() {
        let Some(path) = fields.next() else {
            return Err(not_proven("git returned an incomplete raw diff".to_string()));
        };
        let columns: Vec<&str> = header.trim_start_matches(':').split(' ').collect();
        let [old_mode, new_mode, _, _, status] = columns.as_slice() else {
            return Err(not_proven("git returned an unrecognized raw diff".to_string()));
        };
        ensure(
            *status == "M" && old_mode == new_mode && *old_mode == "100644",
            RefusalCode::PreparationOutsideAllowlist,
            || format!("preparation changes the kind or mode of {path}"),
        )?;
        ensure(
            VERSION_DERIVED_PATHS.contains(&path) || topology_manifests.contains(path),
            RefusalCode::PreparationOutsideAllowlist,
            || format!("preparation changes {path}, which carries no release version"),
        )?;
    }
    Ok(())
}

/// A private checkout of one commit, borrowing the declared object store.
///
/// The declared repository's refs, index and worktree list are never touched.
pub(crate) struct Checkout {
    directory: TempDir,
}

impl Checkout {
    pub(crate) fn materialize(repository: &Path, commit: &str) -> Result<Self, Refusal> {
        let instrument =
            |error: std::io::Error| not_proven(format!("cannot create a checkout: {error}"));
        let common = git(repository, ["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
        let common = String::from_utf8(common)
            .map_err(|_| not_proven("the object store path is not UTF-8".to_string()))?;
        let objects = PathBuf::from(common.trim_end_matches(['\r', '\n'])).join("objects");
        let directory = tempfile::tempdir().map_err(instrument)?;
        let root = directory.path();
        git(root, ["init", "--quiet"])?;
        fs::write(
            root.join(".git/objects/info/alternates"),
            format!("{}\n", objects.display().to_string().replace('\\', "/")),
        )
        .map_err(instrument)?;
        // Exact committed bytes: topology hashes must not see newline conversion.
        git(root, ["config", "core.autocrlf", "false"])?;
        git(root, ["config", "core.longpaths", "true"])?;
        git(root, ["checkout", "--quiet", "--detach", commit])?;
        Ok(Self { directory })
    }

    pub(crate) fn root(&self) -> &Path {
        self.directory.path()
    }
}
