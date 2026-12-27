//! Read-only Git facts about the declared release subjects.

use super::refusal::{Refusal, RefusalCode, ensure};
use crate::tasks::sync_divergence::is_product_or_test_path;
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

/// Refuse a store whose history Git would silently rewrite.
///
/// Replace refs and grafts change ancestry for every later Git process,
/// including the landed validators that this module does not launch itself.
pub(crate) fn require_unrewritten_history(repository: &Path) -> Result<(), Refusal> {
    let replaced = git(repository, ["for-each-ref", "--count=1", "refs/replace/"])?;
    let grafts = git_directory(repository)?.join("info/grafts");
    ensure(replaced.is_empty() && !grafts.exists(), RefusalCode::NotProven, || {
        "a declared repository has replace refs or grafts, so its ancestry proves nothing"
            .to_string()
    })
}

fn git_directory(repository: &Path) -> Result<PathBuf, Refusal> {
    let common = git(repository, ["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    let common = String::from_utf8(common)
        .map_err(|_| not_proven("the object store path is not UTF-8".to_string()))?;
    Ok(PathBuf::from(common.trim_end_matches(['\r', '\n'])))
}

/// Decide whether `ancestor` is `descendant` or one of its ancestors.
pub(crate) fn is_reachable(
    repository: &Path,
    ancestor: &str,
    descendant: &str,
    claim: &str,
) -> Result<bool, Refusal> {
    let receipt = is_ancestor(repository, ancestor, descendant);
    match receipt.disposition {
        // An annotated tag peels to a commit; the declared identity must be the commit.
        AncestryDisposition::Ancestor => ensure(
            receipt.base_sha.as_deref() == Some(ancestor)
                && receipt.head_sha.as_deref() == Some(descendant),
            RefusalCode::SubjectUnreachable,
            || format!("{claim}: {ancestor} or {descendant} is not itself a commit"),
        )
        .map(|()| true),
        AncestryDisposition::Diverged | AncestryDisposition::Unrelated => Ok(false),
        AncestryDisposition::NotProvenMissingObject => Err(Refusal::new(
            RefusalCode::SubjectUnreachable,
            format!(
                "{claim}: {ancestor} or {descendant} is not a commit in the declared repository"
            ),
        )),
        other => Err(not_proven(format!("{claim}: git ancestry is {}", other.as_str()))),
    }
}

/// Require `ancestor` to be `descendant` or one of its ancestors.
pub(crate) fn require_reachable(
    repository: &Path,
    ancestor: &str,
    descendant: &str,
    claim: &str,
) -> Result<(), Refusal> {
    let reachable = is_reachable(repository, ancestor, descendant, claim)?;
    ensure(reachable, RefusalCode::SubjectUnreachable, || {
        format!("{claim}: {ancestor} is not reachable from {descendant}")
    })
}

/// The shared path rule reads `book/src/` as source; prose there ships no product.
fn demonstrates_product_change(path: &str) -> bool {
    is_product_or_test_path(path) && !path.starts_with("book/") && !path.ends_with(".md")
}

/// Hold the complete frozen→prepared tree difference to in-place edits of
/// version-bearing files. Field-level edits inside them belong to the topology
/// checker; no caller-supplied path widens this set.
///
/// Every other path refuses. Only a product or test path demonstrates a product
/// change: notes, status and lockfile edits stay inadmissible, without condemning
/// the freeze, until preparation settles their field law (#4347, #6068).
pub(crate) fn require_version_only_paths(
    repository: &Path,
    frozen: &str,
    prepared: &str,
    topology_manifests: &BTreeSet<String>,
) -> Result<(), Refusal> {
    let raw = git(
        repository,
        [
            "diff-tree",
            "-r",
            "-z",
            "--raw",
            "--no-renames",
            "--no-abbrev",
            // A worktree `.gitmodules` must not hide a changed submodule pointer.
            "--ignore-submodules=none",
            frozen,
            prepared,
        ],
    )?;
    let raw = String::from_utf8(raw)
        .map_err(|_| not_proven("the prepared diff has a non-UTF-8 path".to_string()))?;
    let mut inadmissible = Vec::new();
    let mut fields = raw.split('\0').filter(|field| !field.is_empty());
    while let Some(header) = fields.next() {
        let Some(path) = fields.next() else {
            return Err(not_proven("git returned an incomplete raw diff".to_string()));
        };
        let columns: Vec<&str> = header.trim_start_matches(':').split(' ').collect();
        let [old_mode, new_mode, _, _, status] = columns.as_slice() else {
            return Err(not_proven("git returned an unrecognized raw diff".to_string()));
        };
        let edited_in_place = *status == "M" && old_mode == new_mode && *old_mode == "100644";
        let carries_version =
            VERSION_DERIVED_PATHS.contains(&path) || topology_manifests.contains(path);
        if !(edited_in_place && carries_version) {
            inadmissible.push(path);
        }
    }
    if let Some(path) = inadmissible.iter().find(|path| demonstrates_product_change(path)) {
        return Err(Refusal::new(
            RefusalCode::PreparationProductChange,
            format!("preparation changes product or test file {path}"),
        ));
    }
    ensure(inadmissible.is_empty(), RefusalCode::PreparationOutsideAllowlist, || {
        format!("preparation makes unadmitted changes to: {}", inadmissible.join(", "))
    })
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
        let objects = git_directory(repository)?.join("objects");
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

    /// The version the checked-out workspace gives its crates.
    pub(crate) fn workspace_version(&self) -> Result<String, Refusal> {
        let unreadable = |error: String| {
            Refusal::new(
                RefusalCode::TopologyInvalid,
                format!("the prepared Cargo.toml has no readable workspace version: {error}"),
            )
        };
        let manifest = fs::read_to_string(self.root().join("Cargo.toml"))
            .map_err(|error| unreadable(error.to_string()))?;
        let manifest: toml::Table =
            manifest.parse().map_err(|error: toml::de::Error| unreadable(error.to_string()))?;
        manifest
            .get("workspace")
            .and_then(|workspace| workspace.get("package"))
            .and_then(|package| package.get("version"))
            .and_then(toml::Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| unreadable("workspace.package.version is missing".to_string()))
    }

    pub(crate) fn root(&self) -> &Path {
        self.directory.path()
    }
}
