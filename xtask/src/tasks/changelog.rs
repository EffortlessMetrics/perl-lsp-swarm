//! Changelog-ledger checks for the Changie PR-time fragment flow.
//!
//! FOUNDATION / ADVISORY (tracking issue #3784; #3768 is the retrospective
//! baseline artifact only). This task validates that a PR carries an explicit
//! changelog *disposition* — a Changie fragment under `.changes/unreleased/`
//! OR an exemption-with-reason — and that any added fragment is schema-valid
//! and (when `changie` is on `PATH`) renders through `changie batch --dry-run`.
//!
//! This PR does not change release execution. A later reviewed cutover makes
//! Changie batching the changelog-preparation authority; git-cliff remains an
//! audit lens; Cargo/release tooling remains the versioning/tag/publish
//! authority.
//!
//! ## Exit codes (`cargo xtask changelog check`)
//!
//! This checker separates the *policy verdict* from *whether the instrument
//! itself worked* — an advisory checker must fail open on the former, never
//! on the latter:
//!
//! - **0** — policy satisfied, OR an advisory finding was reported (a missing
//!   disposition during the soak window between `advisory_expected_from` and
//!   `blocking_enforced_from`). Both are non-fatal.
//! - **1** — a *blocking* policy violation. Only reachable once
//!   `policy/changelog.toml`'s `blocking_enforced_from` is set AND the PR's
//!   base is at/after that commit. With `blocking_enforced_from` empty (the
//!   state shipped by this PR), this path is unreachable.
//! - **2** — an instrument/config failure: `.changie.yaml` or
//!   `policy/changelog.toml` fails to parse, the changed-file list cannot be
//!   resolved (unreadable `--changed-files`, unspawnable/failing `git diff`),
//!   or `changie` crashes while rendering a fragment. These are tooling
//!   problems, not policy findings, and are never silently downgraded to a
//!   passing exit.
//!
//! ## Malformed fragments never reach the renderer (issue #13484)
//!
//! A fragment that fails schema validation (including a missing, empty, or
//! non-RFC-3339 `time:` — the #12549/#12648 incident class) is a *policy
//! finding* naming the fragment. When any fragment that would reach the
//! renderer is malformed — whether added by this PR or pre-existing on disk —
//! the `changie batch --dry-run` render is skipped with an explicit line
//! naming the fragment(s): the renderer would crash on them repo-wide, which
//! would bury the named findings under an exit-2 instrument failure that names
//! nothing. "Fragment X is malformed" (above) and "render crashed" (exit 2)
//! therefore never appear for the same run. The repo-wide half of that guard
//! is scoped to *renderer-fatal* defects — an unparseable fragment, a `time:`
//! the renderer's timestamp decode rejects, or a `project` key absent from
//! `.changie.yaml` (passed as `changie batch --project`, #18410) — not to
//! every schema finding: another PR's policy-conformance defect renders
//! perfectly well and must not switch the render oracle off for the whole
//! repository. Fragments absent from the tree
//! under check are excluded from the disposition itself before classification
//! — an absent path cannot crash the renderer, owes no release note, and must
//! not lend its Fragment disposition to unrelated changes in the same PR.
//! Absence is read from the tree rather than from a `git diff` range, so the
//! verdict does not depend on the changed-file list and `--base` having been
//! produced from the same range. Deletions of non-fragment files are NOT
//! excluded: they remain disposition-bearing changes, so a deletion-only PR
//! still owes a release note or exemption.
//!
//! A malformed fragment is a *verdict-bearing* finding, symmetric with a
//! missing disposition: past the blocking boundary it is a
//! [`CheckOutcome::BlockingViolation`]; during the armed advisory soak it is
//! an [`CheckOutcome::AdvisoryFinding`]; before any boundary it stays
//! non-fatal (WARN only). Fragments absent from the tree never escalate.
//! `--self-test` sample defects (unreadable, unparseable, or schema-invalid
//! files under `.changes/samples/`) take that same [`boundary_state`] path
//! (issue #14846). A missing samples directory, or a directory with no
//! `*.yaml` files, is absence rather than a sample defect and stays a
//! non-fatal WARN.
//!
//! Note on equivalence: this schema validation *approximates* renderer
//! acceptance, it does not guarantee it. chrono's RFC 3339 parser (used here)
//! and Changie's Go `yaml.v3` timestamp layout disagree on edge inputs (e.g.
//! leap seconds, or a space separator with a `Z` offset), so an RFC-3339-valid
//! `time:` can still be rejected by the real renderer. The staged/commit-tier
//! gate (`commit_checks_changie`) runs the real renderer and remains the
//! authority: it turns a render rejection into a Blocked verdict with named
//! affected paths.
//!
//! ## The three-clock cutoff model
//!
//! See the comment block in `policy/changelog.toml` for the full rationale.
//! In short: `retrospective_covered_through` is the conservative floor the
//! #3768 manual catalog audit covered, `advisory_expected_from` is this PR's
//! (#3775) own merge SHA (empty until it merges — the soak boundary is not
//! yet armed), and `blocking_enforced_from` is a future SHA that gates the
//! only path that can return exit code 1.
//!
//! ## Single policy source
//!
//! `policy/changelog.toml` is deserialized into [`ChangelogPolicy`] and is the
//! *only* place changelog paths, project keys, and exemption categories are
//! declared for this checker — nothing here hand-duplicates it.
//! `.changie.yaml` remains Changie's own render config (kinds, components,
//! body-length schema) and is read separately via [`ChangieConfig`].

use color_eyre::eyre::{Result, eyre};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// `pub(crate)`: also read by `commit_checks::changie_fragment_staged_at`,
/// which needs the path (not the on-disk-reading [`load_config`]) so it can
/// read the *staged* config via `staged::read_staged_path_text` instead —
/// see [`parse_config`].
pub(crate) const CHANGIE_CONFIG: &str = ".changie.yaml";
const POLICY_FILE: &str = "policy/changelog.toml";
pub(crate) const UNRELEASED_DIR: &str = ".changes/unreleased";
const SAMPLES_DIR: &str = ".changes/samples";

/// Parsed subset of `.changie.yaml` needed for validation. This is Changie's
/// own render config (kinds/components/body schema) — a different authority
/// from `policy/changelog.toml` ([`ChangelogPolicy`]), which owns repo policy
/// (changelog paths, exemption categories, enforcement clocks).
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ChangieConfig {
    #[serde(default)]
    projects: Vec<ChangieProject>,
    #[serde(default)]
    components: Vec<String>,
    #[serde(default)]
    kinds: Vec<ChangieKind>,
    #[serde(default)]
    body: BodyConfig,
}

#[derive(Debug, Deserialize)]
struct ChangieProject {
    key: String,
}

#[derive(Debug, Deserialize)]
struct ChangieKind {
    label: String,
    #[serde(default)]
    key: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct BodyConfig {
    #[serde(default, rename = "minLength")]
    min_length: Option<u64>,
}

impl ChangieConfig {
    fn project_keys(&self) -> Vec<&str> {
        self.projects.iter().map(|p| p.key.as_str()).collect()
    }

    /// Kinds are matched case-insensitively against either the label or the key.
    fn has_kind(&self, kind: &str) -> bool {
        self.kinds.iter().any(|k| {
            k.label.eq_ignore_ascii_case(kind)
                || k.key.as_deref().is_some_and(|key| key.eq_ignore_ascii_case(kind))
        })
    }

    fn min_body(&self) -> usize {
        self.body.min_length.unwrap_or(0) as usize
    }
}

/// The sole authority for repo changelog policy: `policy/changelog.toml`,
/// deserialized. Project keys, changelog output paths, and exemption
/// categories are derived from this struct — never hand-duplicated as Rust
/// consts.
#[derive(Debug, Deserialize)]
struct ChangelogPolicy {
    #[allow(dead_code)] // reserved for future schema-migration checks
    schema_version: u32,
    enforcement: Enforcement,
    projects: Vec<ProjectPolicy>,
    exemption_categories: Vec<String>,
    #[serde(default)]
    #[allow(dead_code)] // documents the retrospective floor; not consumed by this checker
    retrospective_covered_through: Option<String>,
    #[serde(default)]
    advisory_expected_from: Option<String>,
    #[serde(default)]
    blocking_enforced_from: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ProjectPolicy {
    #[allow(dead_code)] // reserved for future project-configuration checks
    key: String,
    #[allow(dead_code)] // reserved for changelog header rendering
    label: String,
    changelog: String,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Enforcement {
    Advisory,
    Blocking,
}

impl ChangelogPolicy {
    /// Repo-relative paths of every project's generated changelog file, e.g.
    /// `CHANGELOG.md`, `vscode-extension/CHANGELOG.md`.
    fn changelog_paths(&self) -> Vec<&str> {
        self.projects.iter().map(|p| p.changelog.as_str()).collect()
    }

    /// Exemption categories accepted in a PR-body marker, including the
    /// syntactic `none` keyword (`changelog: none — ...`), which is not a
    /// policy category but a recognized marker value.
    fn exemption_marker_categories(&self) -> Vec<String> {
        let mut cats = self.exemption_categories.clone();
        if !cats.iter().any(|c| c == "none") {
            cats.push("none".to_string());
        }
        cats
    }
}

/// A parsed Changie fragment (the fields this check cares about).
///
/// `time` is deliberately deserialized as a raw YAML [`Value`], not a `String`:
/// the #13484 incident class (`product-12549`, `product-12648`) hand-authored
/// `time:` with an empty value and the HH:MM:SS orphaned as bare YAML, which
/// must surface as a *named fragment finding* here rather than as a type error
/// on the whole document (or, worse, as a repo-wide `changie batch` render
/// crash).
#[derive(Debug, Deserialize)]
pub(crate) struct Fragment {
    #[serde(default)]
    project: String,
    #[serde(default)]
    component: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    time: serde_yaml_ng::Value,
    #[serde(default)]
    custom: BTreeMap<String, String>,
}

/// Validate one fragment against the config; return human-readable findings
/// (empty vec => valid).
///
/// `pub(crate)`: reused by the commit-tier staged Changie-fragment check
/// (`commit_checks::changie_fragment_staged`, issue #3786) so fragment-schema
/// validation has exactly one implementation, not a second copy at commit
/// time.
pub(crate) fn validate_fragment(frag: &Fragment, cfg: &ChangieConfig) -> Vec<String> {
    let mut findings = Vec::new();

    let keys = cfg.project_keys();
    if frag.project.is_empty() {
        findings.push("missing `project` field".to_string());
    } else if !keys.iter().any(|k| *k == frag.project) {
        findings.push(format!(
            "unknown project `{}` (expected one of: {})",
            frag.project,
            keys.join(", ")
        ));
    }

    if frag.kind.is_empty() {
        findings.push("missing `kind` field".to_string());
    } else if !cfg.has_kind(&frag.kind) {
        findings.push(format!("unknown kind `{}`", frag.kind));
    }

    if !frag.component.is_empty() && !cfg.components.iter().any(|c| c == &frag.component) {
        findings.push(format!("unknown component `{}`", frag.component));
    }

    let min = cfg.min_body();
    if frag.body.trim().chars().count() < min {
        findings.push(format!("body too short (need >= {min} chars): {:?}", frag.body.trim()));
    }

    match frag.custom.get("PR") {
        None => findings.push("missing custom `PR` metadata".to_string()),
        Some(pr) => match pr.parse::<u64>() {
            Ok(n) if n >= 1 => {}
            _ => findings.push(format!("custom `PR` must be a positive integer, got {pr:?}")),
        },
    }

    if let Some(breaking) = frag.custom.get("Breaking")
        && breaking != "no"
        && breaking != "yes"
    {
        findings.push(format!("custom `Breaking` must be `no` or `yes`, got {breaking:?}"));
    }

    validate_time_field(&frag.time, &mut findings);

    findings
}

/// Validate the `time:` field shape (issue #13484).
///
/// Changie's renderer unmarshals `time` as a timestamp and crashes repo-wide
/// when it is missing, empty, or not RFC 3339 — and that crash used to surface
/// as an instrument failure (exit 2) that named no fragment. Validating the
/// shape here turns the crash into a finding that names the defect and the
/// fragment.
fn validate_time_field(time: &serde_yaml_ng::Value, findings: &mut Vec<String>) {
    let missing = "missing or empty `time:` field — `changie batch` crashes repo-wide on it; \
                   use an RFC 3339 timestamp such as `2026-08-30T12:34:56Z`";
    match time {
        serde_yaml_ng::Value::Null => findings.push(missing.to_string()),
        serde_yaml_ng::Value::String(s) if s.trim().is_empty() => {
            findings.push(missing.to_string());
        }
        serde_yaml_ng::Value::String(s) => {
            if chrono::DateTime::parse_from_rfc3339(s).is_err() {
                findings.push(format!(
                    "`time:` value {s:?} is not RFC 3339 — changie's renderer would crash on it; \
                     expected e.g. `2026-08-30T12:34:56Z`"
                ));
            }
        }
        other => findings.push(format!(
            "`time:` must be an RFC 3339 timestamp string, got {other:?} — \
             an orphaned/bare time line crashes `changie batch` repo-wide"
        )),
    }
}

/// A PR's changelog disposition.
#[derive(Debug, PartialEq, Eq)]
enum Disposition {
    /// One or more fragment files were added under `.changes/unreleased/`.
    Fragment(Vec<String>),
    /// An explicit exemption (PR-body marker or `.changes/exemptions/*` file).
    Exemption(String),
    /// A recognized release-prep PR (version bump + changelog batch).
    ReleasePrep,
    /// No explicit disposition found.
    Missing,
}

/// The overall policy verdict for a `check()` run. This is distinct from
/// instrument failure (an `Err` from `check()`): every variant here means the
/// instrument worked and produced a verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckOutcome {
    /// A disposition was found, none was expected yet (boundary not armed),
    /// or `--self-test` found no sample defects (including a missing samples
    /// directory).
    PolicySatisfied,
    /// A reported finding during the armed advisory soak: missing
    /// disposition, malformed unreleased fragment, or malformed `--self-test`
    /// sample. Still exits 0.
    AdvisoryFinding,
    /// A reported finding past the blocking boundary. The only outcome that
    /// should map to a non-zero (1) exit code.
    BlockingViolation,
}

/// Where a PR's base sits relative to the three-clock policy boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Boundary {
    /// Neither the advisory nor the blocking boundary has been reached (or
    /// they are unset / unresolvable) — a missing disposition is not (yet) a
    /// reportable finding.
    NotArmed,
    /// The advisory boundary is armed: a missing disposition is a reported
    /// finding, but never fails the check.
    Advisory,
    /// The blocking boundary is reached: a missing disposition is a blocking
    /// violation.
    Blocking,
}

/// Parse a PR-body exemption marker.
///
/// Accepts, case-insensitively, a line of the form:
/// `changelog-exempt: <category> — <reason>` or `changelog: none — <reason>`
/// (the separator may be `—`, `-`, or `:`). `categories` is the policy's
/// exemption categories plus the syntactic `none` keyword.
fn parse_exemption_marker(pr_body: &str, categories: &[String]) -> Option<(String, String)> {
    for raw in pr_body.lines() {
        // Strip Markdown list/quote decoration and surrounding whitespace.
        let line = raw.trim().trim_start_matches(['>', '*', '-', ' ']).trim();
        let lower = line.to_ascii_lowercase();
        // `lower` has the same byte length as `line` (ASCII-only case folding),
        // so slicing by a suffix length stays on a char boundary.
        let tail = if let Some(t) = lower.strip_prefix("changelog-exempt:") {
            &line[line.len() - t.len()..]
        } else if let Some(t) = lower.strip_prefix("changelog:") {
            &line[line.len() - t.len()..]
        } else {
            continue;
        };
        let tail = tail.trim();
        let tail_lower = tail.to_ascii_lowercase();
        for cat in categories {
            let Some(after) = tail_lower.strip_prefix(cat.as_str()) else {
                continue;
            };
            // The category must be a whole token, not a prefix of a longer word.
            let next = after.chars().next();
            if matches!(next, None | Some(' ') | Some('-') | Some('—') | Some(':')) {
                let reason_start = tail.len() - after.len();
                let reason = tail[reason_start..]
                    .trim_start_matches([' ', '-', '—', ':'])
                    .trim()
                    .to_string();
                return Some((cat.clone(), reason));
            }
        }
    }
    None
}

/// Files under `.changes/unreleased/` that are fragments (exclude `.gitkeep`).
fn fragment_files(changed: &[String]) -> Vec<String> {
    changed
        .iter()
        .filter(|f| {
            let norm = f.replace('\\', "/");
            norm.starts_with(&format!("{UNRELEASED_DIR}/")) && norm.ends_with(".yaml")
        })
        .cloned()
        .collect()
}

/// Heuristic: is this a release-prep PR (version bump + changelog batch)?
fn is_release_prep(changed: &[String], changelog_paths: &[&str]) -> bool {
    if changed.is_empty() {
        return false;
    }
    changed.iter().all(|f| {
        let n = f.replace('\\', "/");
        changelog_paths.contains(&n.as_str())
            || n == "Cargo.toml"
            || n == "Cargo.lock"
            || n.ends_with("/Cargo.toml")
            || n == "features.toml"
            || n == "vscode-extension/package.json"
            || n == "vscode-extension/package-lock.json"
            || n.starts_with(".changes/")
    })
}

/// Best-effort mapping of a changed path to an exemption category (for hints).
fn exempt_category_for_path(path: &str, changelog_paths: &[&str]) -> Option<&'static str> {
    let n = path.replace('\\', "/");
    if changelog_paths.contains(&n.as_str()) {
        return None; // handled by direct-edit detection
    }
    if n == ".changie.yaml"
        || n.starts_with(".changes/")
        || n == "cliff.toml"
        || n == "docs/CHANGELOG_WORKFLOW.md"
        || n == "policy/changelog.toml"
    {
        return Some("changelog-tooling");
    }
    if n == "docs/project/CURRENT_STATUS.md" || n.starts_with("docs/project/status/") {
        return Some("generated-status");
    }
    if n == "Cargo.lock" {
        return Some("deps");
    }
    if n.starts_with(".github/")
        || n.starts_with(".ci/")
        || n.starts_with("scripts/ci/")
        || n.starts_with("policy/")
    {
        return Some("ci");
    }
    if n.contains("/tests/") || n.ends_with("_test.rs") {
        return Some("tests");
    }
    if n.starts_with("docs/") || n.ends_with(".md") {
        return Some("docs-no-contract-change");
    }
    None
}

/// Detect the PR's disposition from its changed files and PR body.
///
/// `absent` carries the changed paths that are not present in the tree under
/// check (see [`absent_paths`]). An absent disposition artifact must never
/// *supply* the disposition it is removed by: a deleted
/// `.changes/exemptions/*.md` cannot exempt the PR that deletes it, and
/// deleted `.changes/` artifacts cannot satisfy the release-prep heuristic.
/// Absent paths still count as disposition-bearing changes (they stay in
/// `changed`); only present files classify the PR (issue #13484 review
/// round 3).
///
/// Every lookup below keys `absent` by the caller's own path string, never by
/// a re-spelled one, so a supplied list using foreign separators cannot miss
/// the set and slip an absent artifact past as a live disposition (issue
/// #13484 review round 4).
fn detect_disposition(
    changed: &[String],
    absent: &std::collections::HashSet<String>,
    pr_body: &str,
    policy: &ChangelogPolicy,
) -> Disposition {
    let frags = fragment_files(changed);
    if !frags.is_empty() {
        return Disposition::Fragment(frags);
    }
    let categories = policy.exemption_marker_categories();
    if let Some((cat, reason)) = parse_exemption_marker(pr_body, &categories) {
        let reason = if reason.is_empty() { "(no reason given)".to_string() } else { reason };
        return Disposition::Exemption(format!("{cat}: {reason}"));
    }
    if changed.iter().any(|f| {
        if absent.contains(f) {
            return false;
        }
        let n = f.replace('\\', "/");
        n.starts_with(".changes/exemptions/") && n.ends_with(".md")
    }) {
        return Disposition::Exemption("file-based (.changes/exemptions/)".to_string());
    }
    let changelog_paths = policy.changelog_paths();
    // Release-prep shape is judged over *every* changed path, deleted ones
    // included: a release prep does not delete production code, and filtering
    // the absent paths out first let a deleted source file ride the surviving
    // allowlisted files into a ReleasePrep pass (#13484 review round 4).
    // At least one path must still survive, since an all-deleted change set
    // is not a release prep either (round 3).
    let surviving_count = changed.iter().filter(|f| !absent.contains(*f)).count();
    if surviving_count > 0 && is_release_prep(changed, &changelog_paths) {
        return Disposition::ReleasePrep;
    }
    Disposition::Missing
}

/// Direct-edit warning: feature PRs should not hand-edit the generated
/// changelogs. Returns a warning message when applicable.
fn direct_changelog_edit_warning(
    changed: &[String],
    is_release_prep: bool,
    changelog_paths: &[&str],
) -> Option<String> {
    if is_release_prep {
        return None;
    }
    let edited: Vec<&str> = changed
        .iter()
        .map(|f| f.as_str())
        .filter(|f| {
            let n = f.replace('\\', "/");
            changelog_paths.contains(&n.as_str())
        })
        .collect();
    if edited.is_empty() {
        None
    } else {
        Some(format!(
            "directly edits generated changelog(s): {}. Feature PRs should add a \
             Changie fragment (`changie new`) instead of hand-editing these files.",
            edited.join(", ")
        ))
    }
}

/// Is `changie` available on `PATH`?
fn changie_available() -> bool {
    Command::new("changie").arg("--version").output().map(|o| o.status.success()).unwrap_or(false)
}

/// Pure decision of what a `changie` invocation's result means. Split out of
/// [`render_project`] so the failure path (instrument crash) is unit-testable
/// without spawning a process.
fn render_outcome(
    success: bool,
    code: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
    project: &str,
) -> std::result::Result<Option<String>, String> {
    if success {
        Ok(Some(String::from_utf8_lossy(stdout).into_owned()))
    } else {
        Err(format!(
            "`changie batch --project {project} --dry-run` failed (exit {code:?}): {}",
            String::from_utf8_lossy(stderr).trim()
        ))
    }
}

/// Render a project's unreleased fragments via `changie batch --dry-run --keep`.
///
/// Returns `Ok(None)` when changie ran successfully but produced no output;
/// returns `Err` when changie fails to spawn or exits non-zero — a genuine
/// instrument failure, not a policy finding. Callers propagate `Err` as an
/// instrument failure (exit 2), never silently degrade it.
fn render_project(root: &Path, project: &str) -> std::result::Result<Option<String>, String> {
    let out = Command::new("changie")
        .current_dir(root)
        .args(["batch", "v0.0.0-advisory-selftest", "--project", project, "--dry-run", "--keep"])
        .output()
        .map_err(|e| format!("failed to spawn `changie` for project `{project}`: {e}"))?;
    render_outcome(out.status.success(), out.status.code(), &out.stdout, &out.stderr, project)
}

/// Read the changed-files list, either from an explicit file or via git diff.
///
/// Instrument failure: an unreadable `--changed-files` list, an unspawnable
/// `git`, or a failing `git diff` are all genuine "cannot resolve changed
/// files" instrument failures and are surfaced as `Err` — never silently
/// downgraded to an empty list. An empty *result* (the diff legitimately has
/// no changed files) is a normal `Ok(vec![])`.
fn read_changed_files(
    root: &Path,
    changed_files: Option<&Path>,
    base: &str,
) -> std::result::Result<Vec<String>, String> {
    if let Some(list) = changed_files {
        // Caller-supplied lists (e.g. the changelog-advisory workflow) carry
        // bare paths with no status, and need not have been produced from the
        // same base as `--base`. Deleted fragments are tolerated by the
        // Fragment disposition: [`absent_paths`] reads the tree under check,
        // so an absent path is never treated as a malformed fragment
        // regardless of which range produced the list.
        return std::fs::read_to_string(list)
            .map(|content| {
                content
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .map_err(|e| format!("failed to read changed-files list {}: {e}", list.display()));
    }
    let out = Command::new("git")
        .current_dir(root)
        // Deletions are deliberately included: a deleted fragment is filtered
        // downstream by the `absent_paths` tree read in `check_inner`
        // (an absent path cannot crash the renderer), while a deleted
        // non-fragment file must stay a disposition-bearing change rather
        // than silently vanish from the gate — the default git-discovery
        // path must enforce the same deletion-only semantics as the
        // caller-supplied path (issue #13484 review round 3).
        .args(["diff", "--name-only", &format!("{base}...HEAD")])
        .output()
        .map_err(|e| format!("failed to spawn `git diff`: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "`git diff {base}...HEAD` failed (exit {:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

pub(crate) fn load_config(root: &Path) -> Result<ChangieConfig> {
    let path = root.join(CHANGIE_CONFIG);
    let content = std::fs::read_to_string(&path)
        .map_err(|e| eyre!("failed to read {}: {e}", path.display()))?;
    parse_config(&content).map_err(|e| eyre!("failed to parse {}: {e}", path.display()))
}

/// Parse already-read `.changie.yaml` content. Split out from [`load_config`]
/// so a caller that already has the config text from somewhere other than
/// the working-tree filesystem — `commit_checks::changie_fragment_staged_at`
/// reads it from the *staged* tree via `staged::read_staged_path_text`, not
/// `std::fs` — doesn't have to duplicate the deserialization step (or worse,
/// silently validate staged fragments against a stale/unstaged on-disk
/// config).
pub(crate) fn parse_config(text: &str) -> Result<ChangieConfig> {
    serde_yaml_ng::from_str(text).map_err(|e| eyre!("failed to parse Changie config: {e}"))
}

fn load_policy(root: &Path) -> Result<ChangelogPolicy> {
    let path = root.join(POLICY_FILE);
    let content = std::fs::read_to_string(&path)
        .map_err(|e| eyre!("failed to read {}: {e}", path.display()))?;
    toml::from_str(&content).map_err(|e| eyre!("failed to parse {}: {e}", path.display()))
}

/// Read a fragment from disk and validate it; append findings to `report`.
/// A malformed fragment is a POLICY finding (the author's input is invalid),
/// not an instrument failure — the checker itself works fine.
///
/// Returns `true` when the fragment is malformed (unreadable, unparseable, or
/// schema-invalid) so the caller can distinguish "fragment X is malformed"
/// from "the render instrument crashed" (issue #13484).
fn check_fragment_file(root: &Path, rel: &str, cfg: &ChangieConfig, report: &mut Report) -> bool {
    let path = root.join(rel);
    match std::fs::read_to_string(&path) {
        Ok(content) => {
            let findings = fragment_content_findings(&content, cfg);
            if findings.is_empty() {
                report.ok(format!("fragment {rel} is schema-valid"));
                false
            } else {
                for f in findings {
                    report.warn(format!("{rel}: {f}"));
                }
                true
            }
        }
        Err(e) => {
            report.warn(format!("could not read fragment {rel}: {e}"));
            true
        }
    }
}

/// Schema findings for one fragment's file content: empty when the fragment
/// parses and is schema-valid; one finding for a YAML parse failure; the
/// validation findings otherwise. Shared by the per-PR reporter
/// ([`check_fragment_file`]) and the repo-wide render guard
/// ([`on_disk_malformed_fragments`]) so both name defects identically.
fn fragment_content_findings(content: &str, cfg: &ChangieConfig) -> Vec<String> {
    match parsed_fragment_or_findings(content, cfg) {
        Ok(_) => Vec::new(),
        Err(findings) => findings,
    }
}

/// Parse and schema-validate one fragment in a single pass. `Ok` is a
/// schema-valid fragment (usable for render grouping); `Err` is the same
/// finding list [`fragment_content_findings`] returns. `--self-test` uses
/// this so sample defects and unreleased-fragment defects name the same
/// schema authority (issue #14846).
fn parsed_fragment_or_findings(
    content: &str,
    cfg: &ChangieConfig,
) -> std::result::Result<Fragment, Vec<String>> {
    match serde_yaml_ng::from_str::<Fragment>(content) {
        Ok(frag) => {
            let findings = validate_fragment(&frag, cfg);
            if findings.is_empty() { Ok(frag) } else { Err(findings) }
        }
        Err(e) => Err(vec![format!("does not parse as YAML: {e}")]),
    }
}

/// Findings that make the *renderer itself* fail, as opposed to findings that
/// violate repository policy while rendering perfectly well.
///
/// Three shapes are known to crash `changie batch`: content that does not
/// deserialize as a fragment at all, a `time:` Go's yaml/time decoding
/// rejects (#12549, #12648, #13484), and a `project` key absent from the
/// Changie config (#18410). `project` is not a content field the renderer
/// tolerates: [`fragment_projects_on_disk`] reads it and [`render_project`]
/// passes it as the `--project` argument selecting the batch target, which
/// changie must resolve against its config. An unresolvable key is a hard
/// error (`Error: project not found`).
///
/// Everything else [`validate_fragment`] reports — an unknown component or
/// kind, a short body, a non-numeric PR, a missing `project` (#18411) — is a
/// conformance defect the renderer tolerates. That is not an assumption for
/// `component`: 47 fragments with an unknown `component` were live on `main`
/// while releases rendered. It was never evidence about `project`. The two
/// incidents that first motivated this module were both `time:`.
///
/// The distinction is load-bearing only for the repo-wide guard below, which
/// suppresses the render for the *whole repository*. Keyed on every schema
/// finding, it matched those 47 and turned the render off for every PR —
/// silently retiring the checker's one external oracle, and doing it for
/// defects that were never going to crash anything (#13484 review round 4).
fn render_fatal_findings(content: &str, cfg: &ChangieConfig) -> Vec<String> {
    let frag: Fragment = match serde_yaml_ng::from_str(content) {
        Ok(f) => f,
        Err(e) => return vec![format!("does not parse as YAML: {e}")],
    };
    let mut findings = Vec::new();
    validate_time_field(&frag.time, &mut findings);
    // Missing `project` is a later leaf (#18411) and stays non-fatal here.
    if !frag.project.is_empty() {
        let keys = cfg.project_keys();
        if !keys.iter().any(|k| *k == frag.project) {
            findings.push(format!(
                "unknown project `{}` (expected one of: {})",
                frag.project,
                keys.join(", ")
            ));
        }
    }
    findings
}

/// Validate every on-disk unreleased fragment (not just this PR's) and return
/// the paths that would crash the renderer, reporting a WARN per finding.
/// This is the repo-wide half of the #13484 guard: `render_disposition_
/// projects` renders every project with unreleased fragments, so a
/// pre-existing renderer-fatal fragment — not authored by this PR — would
/// still crash `changie batch` and bury the findings under an unnamed exit-2
/// failure.
///
/// Scoped to [`render_fatal_findings`] rather than the full schema: another
/// PR's policy-conformance defect is not this run's business and must not
/// suppress the render. Renderable fragments are silent here (the PR's own
/// were already reported by [`check_fragment_file`]).
fn on_disk_malformed_fragments(
    root: &Path,
    cfg: &ChangieConfig,
    report: &mut Report,
) -> Vec<String> {
    let unreleased = root.join(UNRELEASED_DIR);
    let Ok(entries) = std::fs::read_dir(&unreleased) else {
        return Vec::new();
    };
    let mut unrenderable = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
            continue;
        }
        let Some(rel) = path.strip_prefix(root).ok().and_then(|p| p.to_str()).map(str::to_string)
        else {
            continue;
        };
        let findings = std::fs::read_to_string(&path).map_or_else(
            |_| vec!["could not read fragment".to_string()],
            |content| render_fatal_findings(&content, cfg),
        );
        if findings.is_empty() {
            continue;
        }
        for f in findings {
            report.warn(format!("{rel}: {f}"));
        }
        unrenderable.push(rel);
    }
    unrenderable.sort();
    unrenderable
}

/// Accumulates advisory findings for a single run.
#[derive(Default)]
struct Report {
    lines: Vec<String>,
}

impl Report {
    fn ok(&mut self, msg: impl Into<String>) {
        self.lines.push(format!("  OK   {}", msg.into()));
    }
    fn info(&mut self, msg: impl Into<String>) {
        self.lines.push(format!("  INFO {}", msg.into()));
    }
    fn warn(&mut self, msg: impl Into<String>) {
        self.lines.push(format!("  WARN {}", msg.into()));
    }
    fn emit(&self) {
        for l in &self.lines {
            println!("{l}");
        }
    }
}

/// Entry point for `cargo xtask changelog check`.
///
/// Returns `Err` only for instrument/config failures (exit 2 at the CLI
/// layer); every reachable policy verdict — satisfied, advisory finding, or
/// blocking violation — is an `Ok(CheckOutcome)`. See the module docs for the
/// full exit-code contract.
pub fn check(
    base: Option<String>,
    changed_files: Option<PathBuf>,
    pr_body_file: Option<PathBuf>,
    self_test: bool,
    root: Option<PathBuf>,
) -> Result<CheckOutcome> {
    let (outcome, report) = check_inner(base, changed_files, pr_body_file, self_test, root)?;
    report.emit();
    Ok(outcome)
}

/// [`check`] plus the accumulated [`Report`], so tests can assert report
/// contents (named fragment findings, skip lines, render results) instead of
/// scraping stdout. The CLI path uses [`check`], which emits the report.
fn check_inner(
    base: Option<String>,
    changed_files: Option<PathBuf>,
    pr_body_file: Option<PathBuf>,
    self_test: bool,
    root: Option<PathBuf>,
) -> Result<(CheckOutcome, Report)> {
    let root = match root {
        Some(r) => r,
        None => crate::utils::project_root()?,
    };

    println!("changelog check (tracking issue #3784; foundation PR #3775)");

    let policy = load_policy(&root)?;
    let cfg = load_config(&root)?;
    report_policy(&policy);

    let mut report = Report::default();
    let base = base.unwrap_or_else(|| "origin/main".to_string());

    if self_test {
        let findings = run_self_test(&root, &cfg, &mut report).map_err(|e| eyre!(e))?;
        let outcome = outcome_for_findings(
            !findings.is_empty(),
            &root,
            &policy,
            &base,
            &mut report,
            "BLOCKING: malformed sample fragment(s) reported above and the \
             enforcement boundary (`blocking_enforced_from`) has been reached \
             for this tree. Repair the sample(s) under `.changes/samples/`.",
        );
        return Ok((outcome, report));
    }
    let changed =
        read_changed_files(&root, changed_files.as_deref(), &base).map_err(|e| eyre!(e))?;
    let pr_body = match pr_body_file {
        Some(p) => std::fs::read_to_string(&p).unwrap_or_default(),
        None => std::env::var("CHANGELOG_PR_BODY").unwrap_or_default(),
    };

    if changed.is_empty() {
        report.info("no changed files resolved (nothing to check)");
        return Ok((CheckOutcome::PolicySatisfied, report));
    }

    let changelog_paths = policy.changelog_paths();
    // Deletion status is derived BEFORE disposition detection: `detect_
    // disposition` classifies every changed unreleased fragment path as a
    // Fragment disposition, so a deleted fragment must be removed from that
    // set first — a PR mixing a feature change with the deletion of a stale
    // fragment would otherwise inherit the deletion's Fragment disposition
    // and pass even blocking enforcement without a release note (issue
    // #13484 review). Only deleted *fragments* are excluded: any other
    // deleted file (production code, docs, tooling) stays a
    // disposition-bearing change, so a deletion-only PR cannot bypass the
    // policy. Deleted fragment paths stay in `changed` for category hints
    // and direct-edit handling. [`absent_paths`] reads the tree under check,
    // so the answer does not depend on the changed-file list and `--base`
    // having been produced from the same diff range.
    let absent = absent_paths(&root, &changed);
    let deleted_fragments: Vec<String> = changed
        .iter()
        .filter(|f| {
            let norm = f.replace('\\', "/");
            absent.contains(*f)
                && norm.starts_with(&format!("{UNRELEASED_DIR}/"))
                && norm.ends_with(".yaml")
        })
        .cloned()
        .collect();
    if !deleted_fragments.is_empty() {
        report.info(format!(
            "ignoring deleted fragment(s) for the changelog disposition: {} — an absent \
             fragment cannot crash the renderer and owes no release note",
            deleted_fragments.join(", ")
        ));
    }
    let active: Vec<String> =
        changed.iter().filter(|f| !deleted_fragments.contains(f)).cloned().collect();
    if active.is_empty() {
        report.info(
            "every changed file is a deleted fragment — no fragment to validate, no \
                     disposition owed",
        );
        return Ok((CheckOutcome::PolicySatisfied, report));
    }
    let disposition = detect_disposition(&active, &absent, &pr_body, &policy);
    let outcome = match &disposition {
        Disposition::Fragment(frags) => {
            report.ok(format!("disposition: {} Changie fragment(s) added", frags.len()));
            let mut malformed = Vec::new();
            for rel in frags {
                if check_fragment_file(&root, rel, &cfg, &mut report) {
                    malformed.push(rel.clone());
                }
            }
            // Repo-wide guard: the render walks every project with unreleased
            // fragments, so a pre-existing malformed fragment (not authored by
            // this PR) would crash `changie batch` and bury the named
            // findings under an exit-2 instrument failure that names nothing.
            let mut unrenderable = malformed.clone();
            if unrenderable.is_empty() {
                unrenderable = on_disk_malformed_fragments(&root, &cfg, &mut report);
                if !unrenderable.is_empty() {
                    report.info(format!(
                        "skipping `changie batch --dry-run`: {} pre-existing renderer-fatal \
                         fragment(s) on disk ({}) would crash the renderer — repair or \
                         recreate them with `changie new` (or `cargo change`); this PR's own \
                         fragments are valid.",
                        unrenderable.len(),
                        unrenderable.join(", ")
                    ));
                }
            }
            if unrenderable.is_empty() {
                // Render each project that has unreleased fragments.
                render_disposition_projects(&root, &mut report).map_err(|e| eyre!(e))?;
            } else if !malformed.is_empty() {
                report.info(format!(
                    "skipping `changie batch --dry-run`: {} malformed fragment(s) reported \
                     above ({}) — the renderer would crash on them. This is a \
                     fragment-authoring defect, not an instrument failure; repair or recreate \
                     the fragment(s) with `changie new` (or `cargo change`) and rerun.",
                    malformed.len(),
                    malformed.join(", ")
                ));
            }
            // This PR's fragments are schema-valid when `malformed` is empty
            // (a pre-existing on-disk fragment may still have forced the
            // render skip, but it is not this PR's defect to escalate).
            // Otherwise: same three-clock verdict as `--self-test` samples.
            outcome_for_findings(
                !malformed.is_empty(),
                &root,
                &policy,
                &base,
                &mut report,
                "BLOCKING: malformed Changie fragment(s) reported above and the \
                 enforcement boundary (`blocking_enforced_from`) has been reached \
                 for this PR's base. Repair or recreate the fragment(s) with \
                 `changie new` (or `cargo change`).",
            )
        }
        Disposition::Exemption(reason) => {
            report.ok(format!("disposition: exemption — {reason}"));
            CheckOutcome::PolicySatisfied
        }
        Disposition::ReleasePrep => {
            report.ok("disposition: recognized release-prep PR (version bump + changelog batch)");
            CheckOutcome::PolicySatisfied
        }
        Disposition::Missing => {
            let boundary = boundary_state(&root, &policy, &base);
            match boundary {
                Boundary::NotArmed => {
                    report.info(
                        "no explicit changelog disposition found, but the advisory boundary \
                         (`advisory_expected_from`) is not yet armed for this PR's base — not \
                         reported as a finding.",
                    );
                    report_category_hint(&changed, &changelog_paths, &mut report);
                    CheckOutcome::PolicySatisfied
                }
                Boundary::Advisory => {
                    report.warn(
                        "no explicit changelog disposition found. Add a Changie fragment \
                         (`changie new`) OR a PR-body marker: `changelog-exempt: <category> — \
                         <reason>`.",
                    );
                    report_category_hint(&changed, &changelog_paths, &mut report);
                    CheckOutcome::AdvisoryFinding
                }
                Boundary::Blocking => {
                    report.warn(
                        "BLOCKING: no explicit changelog disposition found and the enforcement \
                         boundary (`blocking_enforced_from`) has been reached for this PR's \
                         base. Add a Changie fragment (`changie new`) OR a PR-body marker: \
                         `changelog-exempt: <category> — <reason>`.",
                    );
                    report_category_hint(&changed, &changelog_paths, &mut report);
                    CheckOutcome::BlockingViolation
                }
            }
        }
    };

    if let Some(warning) = direct_changelog_edit_warning(
        &changed,
        disposition == Disposition::ReleasePrep,
        &changelog_paths,
    ) {
        report.warn(warning);
    }

    Ok((outcome, report))
}

/// Print the policy's enforcement mode and the three cutoff clocks.
fn report_policy(policy: &ChangelogPolicy) {
    println!(
        "  policy: enforcement={}",
        match policy.enforcement {
            Enforcement::Advisory => "advisory",
            Enforcement::Blocking => "blocking",
        }
    );
    match non_empty(&policy.retrospective_covered_through) {
        Some(sha) => println!("  policy: retrospective_covered_through={sha}"),
        None => println!("  policy: retrospective_covered_through not set"),
    }
    match non_empty(&policy.advisory_expected_from) {
        Some(sha) => println!("  policy: advisory_expected_from={sha}"),
        None => {
            println!("  policy: advisory_expected_from not set — advisory boundary not yet armed")
        }
    }
    match non_empty(&policy.blocking_enforced_from) {
        Some(sha) => println!("  policy: blocking_enforced_from={sha}"),
        None => println!(
            "  policy: blocking_enforced_from not set — no blocking exit path is reachable"
        ),
    }
}

fn non_empty(opt: &Option<String>) -> Option<&str> {
    opt.as_deref().filter(|s| !s.is_empty())
}

/// Is `sha` an ancestor of `base` in `root`'s git history? `None` means the
/// check was inconclusive — a shallow or partial checkout, an unresolvable
/// revision, or a git failure — a soft degrade to "not confirmed" (treated as
/// `false` by callers), not an instrument failure. The verdict comes from the
/// shared `xtask::git_ancestry` authority, never from a bare
/// `merge-base --is-ancestor` exit code, so a present-but-disconnected graft
/// cannot report a false "not an ancestor" (#14557). This is a soak-period
/// safety gate, not a correctness check on user input, so failing open here
/// (never escalating a boundary during an unprovable ancestry check) is the
/// advisory-correct choice.
fn is_ancestor(root: &Path, sha: &str, base: &str) -> Option<bool> {
    xtask::git_ancestry::is_ancestor_verdict(&xtask::git_ancestry::is_ancestor(root, sha, base))
}

/// The subset of `changed` that is not present in `root`'s working tree.
///
/// Absence is the operative property for every consumer, and it is a stronger
/// predicate than a base-bound `git diff --diff-filter=D`: an absent fragment
/// cannot crash the renderer and cannot be validated, and an absent
/// disposition artifact cannot supply the disposition it is removed by.
/// Reading it from the tree under check keeps the answer correct when a
/// caller-supplied `--changed-files` list was produced against a different
/// base than `--base` — the list's own base no longer has to be trusted,
/// because the tree, not the diff range, decides what can be read (issue
/// #13484 review round 4).
///
/// Keying the set by the caller's own path strings makes a separator mismatch
/// between git output and a supplied list structurally impossible: every
/// lookup uses the identical `String` that produced the entry. A path that
/// cannot be resolved in the tree — including a foreign-separator spelling on
/// this platform — is treated as absent, which is the fail-closed direction:
/// it may not supply an exemption, a release-prep, or a Fragment disposition.
fn absent_paths(root: &Path, changed: &[String]) -> std::collections::HashSet<String> {
    let tracked = head_tree_paths(root);
    changed
        .iter()
        .filter(|f| {
            // `symlink_metadata`, not `exists`: `exists` follows a symlink, so
            // a dangling one reads as absent and would skip validation
            // entirely. A symlink is a repository entry either way and must
            // reach the checker, which reports the failed read.
            let on_disk = root.join(f.as_str()).symlink_metadata().is_ok();
            // Absent from the working tree is not the same as absent from the
            // candidate: a fragment committed at HEAD but deleted locally is
            // still the fragment this PR carries. CI checks out clean, so this
            // only diverges on a dirty local run — where skipping validation
            // would be the wrong direction.
            !on_disk && !tracked.contains(&f.replace('\\', "/"))
        })
        .cloned()
        .collect()
}

/// Paths tracked at `HEAD` in `root`'s git history. Empty on any git failure
/// (unspawnable git, non-repo root, no commit yet) — a soft degrade leaving
/// [`absent_paths`] to decide from the working tree alone.
///
/// `HEAD` is the candidate, not a base, so consulting it costs none of the
/// base-coherence the round-4 change removed: there is still no diff range for
/// a caller-supplied changed-file list to disagree with. `-z` keeps non-ASCII
/// paths unquoted.
fn head_tree_paths(root: &Path) -> std::collections::HashSet<String> {
    let Ok(out) = Command::new("git")
        .current_dir(root)
        .args(["ls-tree", "-r", "--name-only", "-z", "HEAD"])
        .output()
    else {
        return Default::default();
    };
    if !out.status.success() {
        return Default::default();
    }
    String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// Map reported findings onto the three-clock verdict already used by
/// malformed `Disposition::Fragment` entries: [`CheckOutcome::BlockingViolation`]
/// past the blocking boundary, [`CheckOutcome::AdvisoryFinding`] during the
/// armed soak, [`CheckOutcome::PolicySatisfied`] (WARN-only) before either.
/// Callers write the per-item WARN lines first; this only adds the blocking
/// summary and chooses the outcome. Shared by the fragment arm and
/// `--self-test` (issue #14846) so sample defects cannot flatten to a pass
/// while unreleased fragments escalate.
fn outcome_for_findings(
    findings_present: bool,
    root: &Path,
    policy: &ChangelogPolicy,
    base: &str,
    report: &mut Report,
    blocking_warn: &str,
) -> CheckOutcome {
    if !findings_present {
        return CheckOutcome::PolicySatisfied;
    }
    match boundary_state(root, policy, base) {
        Boundary::Blocking => {
            report.warn(blocking_warn);
            CheckOutcome::BlockingViolation
        }
        Boundary::Advisory => CheckOutcome::AdvisoryFinding,
        Boundary::NotArmed => CheckOutcome::PolicySatisfied,
    }
}

/// Resolve which policy boundary (if any) applies to a PR whose diff base is
/// `base`. Blocking is only reachable when `enforcement` is `Blocking` AND
/// `blocking_enforced_from` is set AND that commit is at/before `base`.
fn boundary_state(root: &Path, policy: &ChangelogPolicy, base: &str) -> Boundary {
    if policy.enforcement == Enforcement::Blocking
        && let Some(sha) = non_empty(&policy.blocking_enforced_from)
        && is_ancestor(root, sha, base) == Some(true)
    {
        return Boundary::Blocking;
    }
    if let Some(sha) = non_empty(&policy.advisory_expected_from)
        && is_ancestor(root, sha, base) == Some(true)
    {
        return Boundary::Advisory;
    }
    Boundary::NotArmed
}

/// Render every project that has at least one unreleased fragment.
fn render_disposition_projects(
    root: &Path,
    report: &mut Report,
) -> std::result::Result<(), String> {
    if !changie_available() {
        report.info("changie not on PATH; skipping render validation (advisory)");
        return Ok(());
    }
    let unreleased = root.join(UNRELEASED_DIR);
    let projects = fragment_projects_on_disk(&unreleased);
    if projects.is_empty() {
        report.info("no unreleased fragments on disk to render");
        return Ok(());
    }
    for project in projects {
        match render_project(root, &project)? {
            Some(rendered) if !rendered.trim().is_empty() => {
                report.ok(format!("`changie batch --project {project} --dry-run` rendered OK"));
            }
            _ => report.info(format!("render for project `{project}` produced no output")),
        }
    }
    Ok(())
}

/// Distinct project keys present in the on-disk unreleased fragments.
fn fragment_projects_on_disk(unreleased: &Path) -> Vec<String> {
    let mut projects = Vec::new();
    let Ok(entries) = std::fs::read_dir(unreleased) else {
        return projects;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
            continue;
        }
        if let Ok(content) = std::fs::read_to_string(&path)
            && let Ok(frag) = serde_yaml_ng::from_str::<Fragment>(&content)
            && !frag.project.is_empty()
            && !projects.contains(&frag.project)
        {
            projects.push(frag.project);
        }
    }
    projects
}

/// For a Missing disposition, hint the likely exemption category.
fn report_category_hint(changed: &[String], changelog_paths: &[&str], report: &mut Report) {
    let cats: Vec<&str> =
        changed.iter().filter_map(|f| exempt_category_for_path(f, changelog_paths)).collect();
    if !cats.is_empty() && cats.len() == changed.len() {
        let mut uniq: Vec<&str> = cats.clone();
        uniq.sort_unstable();
        uniq.dedup();
        report.info(format!(
            "all changed files look like `{}` — an exemption likely applies",
            uniq.join(", ")
        ));
    }
}

/// `--self-test`: validate sample fragments and (if changie is present) render
/// them in a throwaway workspace to prove the config + render pipeline.
///
/// Returns the sample defect lines (unreadable, unparseable, or
/// schema-invalid). An empty vec is not a pass-by-flatten: it means no sample
/// failed. A missing samples directory (`NotFound`) is a non-fatal WARN and
/// returns an empty vec so the caller stays [`CheckOutcome::PolicySatisfied`].
/// Any other `read_dir` failure (not a directory, permission denied) is an
/// instrument error. Instrument failures remain `Err`.
fn run_self_test(
    root: &Path,
    cfg: &ChangieConfig,
    report: &mut Report,
) -> std::result::Result<Vec<String>, String> {
    let samples = root.join(SAMPLES_DIR);
    let entries = match std::fs::read_dir(&samples) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            report.warn(format!("no samples directory at {}", samples.display()));
            return Ok(Vec::new());
        }
        Err(e) => {
            return Err(format!("failed to read samples directory {}: {e}", samples.display()));
        }
    };
    let mut sample_files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("yaml"))
        .collect();
    sample_files.sort();

    if sample_files.is_empty() {
        report.warn("no sample fragments found");
        return Ok(Vec::new());
    }

    let mut sample_findings: Vec<String> = Vec::new();
    let mut valid_by_project: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for path in &sample_files {
        let rel = path.strip_prefix(root).unwrap_or(path).display().to_string();
        match std::fs::read_to_string(path) {
            Ok(content) => match parsed_fragment_or_findings(&content, cfg) {
                Ok(frag) => {
                    report.ok(format!("sample {rel} is schema-valid"));
                    valid_by_project.entry(frag.project.clone()).or_default().push(path.clone());
                }
                Err(findings) => {
                    for f in findings {
                        let line = format!("{rel}: {f}");
                        report.warn(line.clone());
                        sample_findings.push(line);
                    }
                }
            },
            Err(e) => {
                let line = format!("could not read sample {rel}: {e}");
                report.warn(line.clone());
                sample_findings.push(line);
            }
        }
    }

    if !changie_available() {
        report.info("changie not on PATH; skipping sample render (advisory)");
        return Ok(sample_findings);
    }
    render_samples_in_tempdir(root, &valid_by_project, report)?;
    Ok(sample_findings)
}

/// Copy the config + samples into a temp workspace and render each project.
fn render_samples_in_tempdir(
    root: &Path,
    by_project: &BTreeMap<String, Vec<PathBuf>>,
    report: &mut Report,
) -> std::result::Result<(), String> {
    let tmp = match tempfile::tempdir() {
        Ok(t) => t,
        Err(e) => {
            report.info(format!("could not create temp dir for render self-test: {e}"));
            return Ok(());
        }
    };
    let tmp_root = tmp.path();
    let setup = || -> std::io::Result<()> {
        std::fs::copy(root.join(CHANGIE_CONFIG), tmp_root.join(CHANGIE_CONFIG))?;
        let changes = tmp_root.join(".changes");
        std::fs::create_dir_all(changes.join("unreleased"))?;
        std::fs::copy(root.join(".changes/header.tpl.md"), changes.join("header.tpl.md"))?;
        Ok(())
    };
    if let Err(e) = setup() {
        report.info(format!("temp workspace setup failed: {e}"));
        return Ok(());
    }

    for (project, files) in by_project {
        if project.is_empty() {
            continue;
        }
        // Refresh the unreleased dir with just this project's samples.
        let unreleased = tmp_root.join(".changes/unreleased");
        let _ = clear_dir(&unreleased);
        for (i, src) in files.iter().enumerate() {
            let dest = unreleased.join(format!("{project}-sample-{i}.yaml"));
            if let Err(e) = std::fs::copy(src, &dest) {
                report.info(format!("could not stage sample for `{project}`: {e}"));
            }
        }
        match render_project(tmp_root, project)? {
            Some(rendered) if rendered.contains("pull/") => {
                report
                    .ok(format!("sample render for `{project}` produced a PR-linked change line"));
            }
            Some(rendered) if !rendered.trim().is_empty() => {
                report.ok(format!("sample render for `{project}` produced output"));
            }
            _ => report.info(format!("sample render for `{project}` produced no output")),
        }
    }
    Ok(())
}

fn clear_dir(dir: &Path) -> std::io::Result<()> {
    if !dir.exists() {
        return std::fs::create_dir_all(dir);
    }
    for entry in std::fs::read_dir(dir)?.flatten() {
        let _ = std::fs::remove_file(entry.path());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> ChangieConfig {
        let yaml = r#"
projects:
  - key: product
  - key: vscode
components:
  - Developer experience
  - Editor behavior
kinds:
  - label: Added
  - label: Fixed
body:
  minLength: 12
"#;
        serde_yaml_ng::from_str(yaml).expect("test config parses")
    }

    fn test_policy(advisory_expected_from: &str, blocking_enforced_from: &str) -> ChangelogPolicy {
        ChangelogPolicy {
            schema_version: 1,
            enforcement: Enforcement::Advisory,
            projects: vec![
                ProjectPolicy {
                    key: "product".to_string(),
                    label: "Product".to_string(),
                    changelog: "CHANGELOG.md".to_string(),
                },
                ProjectPolicy {
                    key: "vscode".to_string(),
                    label: "VS Code extension".to_string(),
                    changelog: "vscode-extension/CHANGELOG.md".to_string(),
                },
            ],
            exemption_categories: vec![
                "tests".to_string(),
                "ci".to_string(),
                "refactor".to_string(),
                "generated-status".to_string(),
                "docs-no-contract-change".to_string(),
                "deps".to_string(),
                "release-prep".to_string(),
                "changelog-tooling".to_string(),
            ],
            retrospective_covered_through: Some("da86c123a".to_string()),
            advisory_expected_from: non_empty_owned(advisory_expected_from),
            blocking_enforced_from: non_empty_owned(blocking_enforced_from),
        }
    }

    fn non_empty_owned(s: &str) -> Option<String> {
        if s.is_empty() { None } else { Some(s.to_string()) }
    }

    fn good_fragment() -> Fragment {
        let yaml = r#"
project: product
component: Developer experience
kind: Added
body: A sufficiently long changelog body line.
time: 2026-08-30T00:00:00Z
custom:
  PR: "3768"
  Breaking: "no"
"#;
        serde_yaml_ng::from_str(yaml).expect("fragment parses")
    }

    #[test]
    fn valid_fragment_has_no_findings() {
        let cfg = test_config();
        assert!(validate_fragment(&good_fragment(), &cfg).is_empty());
    }

    #[test]
    fn plain_body_colon_is_rejected_but_block_body_colon_is_valid()
    -> std::result::Result<(), String> {
        let plain = r#"
project: product
component: Developer experience
kind: Fixed
body: A valid-looking body with a colon: followed by text.
custom:
  PR: "3768"
  Breaking: "no"
"#;
        if serde_yaml_ng::from_str::<Fragment>(plain).is_ok() {
            return Err(
                "a plain YAML body must not accept an unquoted colon-space sequence".to_string()
            );
        }

        let block = r#"
project: product
component: Developer experience
kind: Fixed
body: >-
  A valid body with a colon: followed by text.
custom:
  PR: "3768"
  Breaking: "no"
"#;
        let fragment = serde_yaml_ng::from_str::<Fragment>(block).map_err(|e| e.to_string())?;
        if fragment.body != "A valid body with a colon: followed by text." {
            return Err(format!(
                "folded body changed punctuation or whitespace: {:?}",
                fragment.body
            ));
        }
        Ok(())
    }

    #[test]
    fn repaired_product_12815_fragment_is_schema_valid() -> std::result::Result<(), String> {
        let root = crate::utils::project_root().map_err(|e| e.to_string())?;
        let path = root.join("xtask/tests/fixtures/product-12815-Fixed-221500.yaml");
        let content =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let fragment: Fragment = serde_yaml_ng::from_str(&content).map_err(|e| e.to_string())?;
        let findings =
            validate_fragment(&fragment, &load_config(&root).map_err(|e| e.to_string())?);
        if !findings.is_empty() {
            return Err(format!("{}: {findings:?}", path.display()));
        }
        let expected_body = "Standalone POSIX and PowerShell installers promote a verified perllsp plus perl-dap product unit through an immutable candidate directory and an atomic current pointer. Interrupted or failed transitions leave the previous complete unit in place instead of a mixed pair. Migration impact: Windows installs now launch perllsp and perl-dap through PATH-visible .cmd shims and remove legacy install-directory .exe entry points, while POSIX publishes PATH names as links into .perl-lsp/current; consumers that invoke the installed executables by absolute path or copy installed files must move to the shim or link entry points.";
        if fragment.body != expected_body {
            return Err(format!(
                "repaired body changed or was truncated: {body:?}",
                body = fragment.body
            ));
        }
        if fragment.project != "product"
            || fragment.component != "Packaging and distribution"
            || fragment.kind != "Fixed"
            || fragment.custom.get("PR").map(String::as_str) != Some("12815")
            || fragment.custom.get("Slug").map(String::as_str)
                != Some("standalone-atomic-product-unit")
            || fragment.custom.get("Breaking").map(String::as_str) != Some("yes")
        {
            return Err(format!("repaired fragment metadata changed: {:?}", fragment.custom));
        }
        Ok(())
    }

    #[test]
    fn unknown_project_is_flagged() {
        let cfg = test_config();
        let mut frag = good_fragment();
        frag.project = "nope".to_string();
        let findings = validate_fragment(&frag, &cfg);
        assert!(findings.iter().any(|f| f.contains("unknown project")), "{findings:?}");
    }

    #[test]
    fn unknown_kind_is_flagged() {
        let cfg = test_config();
        let mut frag = good_fragment();
        frag.kind = "Frobnicated".to_string();
        let findings = validate_fragment(&frag, &cfg);
        assert!(findings.iter().any(|f| f.contains("unknown kind")), "{findings:?}");
    }

    #[test]
    fn short_body_is_flagged() {
        let cfg = test_config();
        let mut frag = good_fragment();
        frag.body = "short".to_string();
        let findings = validate_fragment(&frag, &cfg);
        assert!(findings.iter().any(|f| f.contains("body too short")), "{findings:?}");
    }

    #[test]
    fn missing_pr_is_flagged() {
        let cfg = test_config();
        let mut frag = good_fragment();
        frag.custom.remove("PR");
        let findings = validate_fragment(&frag, &cfg);
        assert!(findings.iter().any(|f| f.contains("PR")), "{findings:?}");
    }

    #[test]
    fn non_numeric_pr_is_flagged() {
        let cfg = test_config();
        let mut frag = good_fragment();
        frag.custom.insert("PR".to_string(), "abc".to_string());
        let findings = validate_fragment(&frag, &cfg);
        assert!(findings.iter().any(|f| f.contains("positive integer")), "{findings:?}");
    }

    #[test]
    fn invalid_breaking_is_flagged() {
        let cfg = test_config();
        let mut frag = good_fragment();
        frag.custom.insert("Breaking".to_string(), "maybe".to_string());
        let findings = validate_fragment(&frag, &cfg);
        assert!(findings.iter().any(|f| f.contains("Breaking")), "{findings:?}");
    }

    #[test]
    fn unknown_component_is_flagged() {
        let cfg = test_config();
        let mut frag = good_fragment();
        frag.component = "Nonexistent area".to_string();
        let findings = validate_fragment(&frag, &cfg);
        assert!(findings.iter().any(|f| f.contains("unknown component")), "{findings:?}");
    }

    // --- time: field validation (issue #13484; #12549/#12648 incident class) ---

    /// The exact #12549/#12648 hand-authoring signature: `time:` with an empty
    /// value and the HH:MM:SS orphaned as bare YAML. This must be a named
    /// fragment finding, not a whole-document type error or a render crash.
    #[test]
    fn empty_or_orphaned_time_is_flagged() {
        let cfg = test_config();
        let empty = r#"
project: product
component: Developer experience
kind: Added
body: A sufficiently long changelog body line.
time:
custom:
  PR: "1"
  Breaking: "no"
"#;
        let frag: Fragment = serde_yaml_ng::from_str(empty).expect("empty time parses");
        let findings = validate_fragment(&frag, &cfg);
        assert!(
            findings.iter().any(|f| f.contains("`time:`") && f.contains("crashes repo-wide")),
            "empty `time:` must produce a named finding: {findings:?}"
        );

        let orphaned = r#"
project: product
component: Developer experience
kind: Added
body: A sufficiently long changelog body line.
time:
  13:55:13
custom:
  PR: "1"
  Breaking: "no"
"#;
        let frag: Fragment = serde_yaml_ng::from_str(orphaned).expect("orphaned time parses");
        let findings = validate_fragment(&frag, &cfg);
        // YAML folds the orphaned line into a plain scalar, so this shape
        // reaches the not-RFC-3339 branch rather than the non-scalar one.
        // Assert the branch that actually fires: every finding message
        // contains "`time:`", so matching only that cannot tell them apart
        // and would pass whichever arm ran (#13484 review round 4).
        assert!(
            findings.iter().any(|f| f.contains("is not RFC 3339") && f.contains("13:55:13")),
            "orphaned bare time must be named as a non-RFC-3339 value: {findings:?}"
        );
    }

    /// The non-scalar arm. YAML admits shapes that are neither null nor a
    /// string — `time: 20260830` is a number, `time:` with nested keys is a
    /// mapping — and both reach the renderer's timestamp decode. Without
    /// these, deleting the arm entirely leaves every other test green while a
    /// number or mapping `time:` is reported schema-valid and handed to
    /// `changie batch` (#13484 review round 4).
    #[test]
    fn non_scalar_time_is_flagged() {
        let cfg = test_config();
        for (label, time_yaml) in [
            ("number", "time: 20260830\n"),
            ("float", "time: 2026.0830\n"),
            ("bool", "time: true\n"),
            ("mapping", "time:\n  hour: 13\n  minute: 55\n"),
            ("sequence", "time:\n  - 2026-08-30T13:55:13Z\n"),
        ] {
            let yaml = format!(
                "project: product\ncomponent: Developer experience\nkind: Added\nbody: A \
                 sufficiently long changelog body line.\n{time_yaml}custom:\n  PR: \"1\"\n  \
                 Breaking: \"no\"\n"
            );
            let frag: Fragment =
                serde_yaml_ng::from_str(&yaml).unwrap_or_else(|e| panic!("{label} parses: {e}"));
            let findings = validate_fragment(&frag, &cfg);
            assert!(
                findings.iter().any(|f| f.contains("must be an RFC 3339 timestamp string")),
                "{label} `time:` must be flagged as non-scalar: {findings:?}"
            );
        }
    }

    /// A whitespace-only `time:` is empty in every sense that matters and must
    /// report as missing rather than as a malformed timestamp.
    #[test]
    fn whitespace_only_time_is_flagged_as_empty() {
        let cfg = test_config();
        let yaml = "project: product\ncomponent: Developer experience\nkind: Added\nbody: A \
                    sufficiently long changelog body line.\ntime: \"   \"\ncustom:\n  PR: \
                    \"1\"\n  Breaking: \"no\"\n";
        let frag: Fragment = serde_yaml_ng::from_str(yaml).expect("whitespace time parses");
        let findings = validate_fragment(&frag, &cfg);
        assert!(
            findings.iter().any(|f| f.contains("missing or empty `time:`")),
            "a whitespace-only `time:` must report as empty: {findings:?}"
        );
    }

    #[test]
    fn missing_time_field_is_flagged() {
        let cfg = test_config();
        let yaml = r#"
project: product
component: Developer experience
kind: Added
body: A sufficiently long changelog body line.
custom:
  PR: "1"
  Breaking: "no"
"#;
        let frag: Fragment = serde_yaml_ng::from_str(yaml).expect("missing time parses");
        let findings = validate_fragment(&frag, &cfg);
        assert!(
            findings.iter().any(|f| f.contains("missing or empty `time:`")),
            "a fragment without `time:` must be flagged: {findings:?}"
        );
    }

    #[test]
    fn non_rfc3339_time_is_flagged() {
        let cfg = test_config();
        let mut frag = good_fragment();
        frag.time = serde_yaml_ng::Value::String("2026-08-30 13:55:13".to_string());
        let findings = validate_fragment(&frag, &cfg);
        assert!(
            findings.iter().any(|f| f.contains("not RFC 3339")),
            "a space-separated timestamp must be flagged: {findings:?}"
        );
    }

    #[test]
    fn valid_rfc3339_time_is_accepted() {
        let cfg = test_config();
        let mut frag = good_fragment();
        frag.time = serde_yaml_ng::Value::String("2026-08-30T13:55:13Z".to_string());
        assert!(validate_fragment(&frag, &cfg).is_empty());
    }

    #[test]
    fn kind_matches_case_insensitively() {
        let cfg = test_config();
        let mut frag = good_fragment();
        frag.kind = "added".to_string();
        assert!(validate_fragment(&frag, &cfg).is_empty());
    }

    #[test]
    fn fragment_files_filters_unreleased_yaml() {
        let changed = vec![
            ".changes/unreleased/product-1-Added-101010.yaml".to_string(),
            ".changes/unreleased/.gitkeep".to_string(),
            "src/lib.rs".to_string(),
            ".changes/samples/product-example.yaml".to_string(),
        ];
        let frags = fragment_files(&changed);
        assert_eq!(frags, vec![".changes/unreleased/product-1-Added-101010.yaml".to_string()]);
    }

    #[test]
    fn disposition_prefers_fragment() {
        let policy = test_policy("", "");
        let changed = vec![".changes/unreleased/product-1-Added-101010.yaml".to_string()];
        let deleted = std::collections::HashSet::new();
        assert!(matches!(
            detect_disposition(&changed, &deleted, "", &policy),
            Disposition::Fragment(_)
        ));
    }

    #[test]
    fn disposition_reads_pr_body_marker() {
        let policy = test_policy("", "");
        let changed = vec!["src/lib.rs".to_string()];
        let deleted = std::collections::HashSet::new();
        let body = "This PR does X.\nchangelog-exempt: refactor — internal cleanup only\n";
        match detect_disposition(&changed, &deleted, body, &policy) {
            Disposition::Exemption(reason) => {
                assert!(reason.starts_with("refactor:"), "{reason}");
                assert!(reason.contains("internal cleanup"), "{reason}");
            }
            other => panic!("expected exemption, got {other:?}"),
        }
    }

    #[test]
    fn disposition_recognizes_release_prep() {
        let policy = test_policy("", "");
        let changed = vec!["CHANGELOG.md".to_string(), "Cargo.toml".to_string()];
        let deleted = std::collections::HashSet::new();
        assert_eq!(detect_disposition(&changed, &deleted, "", &policy), Disposition::ReleasePrep);
    }

    #[test]
    fn disposition_recognizes_exemption_file() {
        let policy = test_policy("", "");
        let changed = vec![".changes/exemptions/my-note.md".to_string()];
        let deleted = std::collections::HashSet::new();
        assert!(matches!(
            detect_disposition(&changed, &deleted, "", &policy),
            Disposition::Exemption(_)
        ));
    }

    #[test]
    fn disposition_missing_when_nothing_declared() {
        let policy = test_policy("", "");
        let changed = vec!["crates/perl-parser/src/lib.rs".to_string()];
        let deleted = std::collections::HashSet::new();
        assert_eq!(detect_disposition(&changed, &deleted, "", &policy), Disposition::Missing);
    }

    /// A DELETED exemption file cannot exempt the PR that deletes it: with a
    /// production change in the set, the deleted `.changes/exemptions/*.md`
    /// artifact must not satisfy the file-based exemption check, so the
    /// disposition falls through to Missing (issue #13484 review round 3).
    #[test]
    fn deleted_exemption_file_cannot_supply_exemption() {
        let policy = test_policy("", "");
        let changed = vec![".changes/exemptions/old-note.md".to_string(), "src/lib.rs".to_string()];
        let mut deleted = std::collections::HashSet::new();
        deleted.insert(".changes/exemptions/old-note.md".to_string());
        assert_eq!(detect_disposition(&changed, &deleted, "", &policy), Disposition::Missing);
    }

    /// Deleted `.changes/` artifacts cannot satisfy the release-prep
    /// heuristic either: a deletion-only set of them is Missing, while a
    /// surviving changelog edit still classifies as release prep (issue
    /// #13484 review round 3: release-prep path audited for the same
    /// status-blind behavior).
    #[test]
    fn deleted_artifacts_cannot_supply_release_prep() {
        let policy = test_policy("", "");
        let changed = vec![".changes/exemptions/old-note.md".to_string()];
        let mut deleted = std::collections::HashSet::new();
        deleted.insert(".changes/exemptions/old-note.md".to_string());
        assert_eq!(detect_disposition(&changed, &deleted, "", &policy), Disposition::Missing);
        let changed =
            vec![".changes/exemptions/old-note.md".to_string(), "CHANGELOG.md".to_string()];
        assert_eq!(detect_disposition(&changed, &deleted, "", &policy), Disposition::ReleasePrep);
    }

    #[test]
    fn none_marker_is_accepted() {
        let policy = test_policy("", "");
        let body = "changelog: none — trivial typo fix";
        let categories = policy.exemption_marker_categories();
        let parsed = parse_exemption_marker(body, &categories);
        assert!(parsed.is_some());
        let (cat, reason) = parsed.expect("parsed");
        assert_eq!(cat, "none");
        assert!(reason.contains("typo"), "{reason}");
    }

    #[test]
    fn direct_edit_warns_for_feature_pr() {
        let paths = ["CHANGELOG.md", "vscode-extension/CHANGELOG.md"];
        let changed = vec!["CHANGELOG.md".to_string(), "crates/perl-parser/src/lib.rs".to_string()];
        assert!(direct_changelog_edit_warning(&changed, false, &paths).is_some());
    }

    #[test]
    fn direct_edit_silent_for_release_prep() {
        let paths = ["CHANGELOG.md", "vscode-extension/CHANGELOG.md"];
        let changed = vec!["CHANGELOG.md".to_string()];
        assert!(direct_changelog_edit_warning(&changed, true, &paths).is_none());
    }

    #[test]
    fn exempt_category_for_path_maps_known_paths() {
        let paths = ["CHANGELOG.md", "vscode-extension/CHANGELOG.md"];
        assert_eq!(exempt_category_for_path(".github/workflows/x.yml", &paths), Some("ci"));
        assert_eq!(exempt_category_for_path("crates/x/tests/a.rs", &paths), Some("tests"));
        assert_eq!(exempt_category_for_path("Cargo.lock", &paths), Some("deps"));
        assert_eq!(exempt_category_for_path(".changie.yaml", &paths), Some("changelog-tooling"));
        assert_eq!(
            exempt_category_for_path("docs/project/status/lsp.md", &paths),
            Some("generated-status")
        );
        assert_eq!(exempt_category_for_path("CHANGELOG.md", &paths), None);
    }

    // --- render_outcome: instrument-failure unit coverage (no process spawn) ---

    #[test]
    fn render_outcome_success_yields_output() {
        let r = render_outcome(true, Some(0), b"rendered output", b"", "product");
        assert_eq!(r, Ok(Some("rendered output".to_string())));
    }

    #[test]
    fn render_outcome_failure_is_instrument_error() {
        let r = render_outcome(false, Some(1), b"", b"boom: schema mismatch", "product");
        let msg = r.expect_err("nonzero exit must be Err, not a silent None");
        assert!(msg.contains("product"), "{msg}");
        assert!(msg.contains("boom"), "{msg}");
    }

    // --- boundary_state: three-clock cutoff coverage ---

    #[test]
    fn boundary_not_armed_when_advisory_expected_from_empty() {
        let policy = test_policy("", "");
        let boundary = boundary_state(Path::new("."), &policy, "HEAD");
        assert_eq!(boundary, Boundary::NotArmed);
    }

    #[test]
    fn boundary_not_armed_when_ancestry_unresolvable() -> std::result::Result<(), String> {
        // A non-git directory makes `git merge-base` fail (inconclusive), which
        // must degrade to NotArmed, not escalate. Each test gets its own
        // tempfile::tempdir() (not a fixed name under the shared temp
        // namespace) so parallel test threads / concurrent agents on the same
        // machine can never race on the same path (see #3435).
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let policy = test_policy("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef", "");
        let boundary = boundary_state(tmp.path(), &policy, "HEAD");
        assert_eq!(boundary, Boundary::NotArmed);
        Ok(())
    }

    #[test]
    fn boundary_never_blocking_when_blocking_enforced_from_empty() {
        // Even with enforcement=Blocking conceptually reachable, an empty
        // blocking_enforced_from must never produce Boundary::Blocking.
        let mut policy = test_policy("", "");
        policy.enforcement = Enforcement::Blocking;
        policy.blocking_enforced_from = None;
        let boundary = boundary_state(Path::new("."), &policy, "HEAD");
        assert_ne!(boundary, Boundary::Blocking);
    }

    // --- read_changed_files: instrument-failure (not silent-empty) coverage ---

    #[test]
    fn read_changed_files_missing_list_is_instrument_failure() -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let missing = tmp.path().join("does-not-exist.txt");
        let result = read_changed_files(Path::new("."), Some(&missing), "origin/main");
        result.expect_err("an unreadable --changed-files path must be Err, not silent-empty");
        Ok(())
    }

    #[test]
    fn read_changed_files_unspawnable_git_is_instrument_failure() -> std::result::Result<(), String>
    {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let result = read_changed_files(tmp.path(), None, "origin/main");
        result.expect_err("a failing `git diff` must be Err, not silent-empty");
        Ok(())
    }

    #[test]
    fn read_changed_files_valid_list_parses() -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let list = tmp.path().join("changed.txt");
        std::fs::write(&list, "src/lib.rs\n\n  crates/foo/src/bar.rs  \n")
            .map_err(|e| e.to_string())?;
        let changed = read_changed_files(Path::new("."), Some(&list), "origin/main")?;
        assert_eq!(changed, vec!["src/lib.rs".to_string(), "crates/foo/src/bar.rs".to_string()]);
        Ok(())
    }

    // --- load_config / load_policy: malformed config is an instrument failure ---

    #[test]
    fn load_config_missing_file_is_err() -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        assert!(load_config(tmp.path()).is_err());
        Ok(())
    }

    #[test]
    fn load_policy_missing_file_is_err() -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        assert!(load_policy(tmp.path()).is_err());
        Ok(())
    }

    #[test]
    fn load_config_malformed_yaml_is_err() -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        std::fs::write(tmp.path().join(CHANGIE_CONFIG), "projects: [this is not valid: yaml: :")
            .map_err(|e| e.to_string())?;
        assert!(load_config(tmp.path()).is_err());
        Ok(())
    }

    // --- check(): end-to-end exit-path coverage (mutation-check style) ---

    fn write_policy(dir: &Path) -> std::result::Result<(), String> {
        std::fs::create_dir_all(dir.join("policy")).map_err(|e| e.to_string())?;
        std::fs::write(
            dir.join(POLICY_FILE),
            r#"
schema_version = 1
enforcement = "advisory"
retrospective_covered_through = "da86c123a"
advisory_expected_from = ""
blocking_enforced_from = ""
exemption_categories = ["tests", "ci", "refactor", "generated-status", "docs-no-contract-change", "deps", "release-prep", "changelog-tooling"]

[[projects]]
key = "product"
label = "Product"
changelog = "CHANGELOG.md"

[[projects]]
key = "vscode"
label = "VS Code extension"
changelog = "vscode-extension/CHANGELOG.md"
"#,
        )
        .map_err(|e| e.to_string())
    }

    fn write_valid_changie(dir: &Path) -> std::result::Result<(), String> {
        // The validator reads a subset. Use the real project destinations and
        // header so the same fixture also supports Changie's dry run (#19198).
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        std::fs::create_dir_all(dir.join(".changes")).map_err(|e| e.to_string())?;
        for name in [CHANGIE_CONFIG, ".changes/header.tpl.md"] {
            std::fs::copy(source.join(name), dir.join(name))
                .map_err(|e| format!("copy {name}: {e}"))?;
        }
        Ok(())
    }

    fn write_changed_files(dir: &Path, files: &[&str]) -> std::result::Result<PathBuf, String> {
        let list = dir.join("changed-files.txt");
        std::fs::write(&list, files.join("\n")).map_err(|e| e.to_string())?;
        Ok(list)
    }

    /// [`write_policy`] with explicit enforcement mode and clock values, so a
    /// test can arm the advisory soak and/or the blocking boundary at a real
    /// commit SHA (pass `base = Some("HEAD")` to `check_inner` to reach them).
    fn write_policy_with_clocks(
        dir: &Path,
        enforcement: &str,
        advisory_expected_from: Option<&str>,
        blocking_enforced_from: Option<&str>,
    ) -> std::result::Result<(), String> {
        let advisory = advisory_expected_from.unwrap_or("");
        let blocking = blocking_enforced_from.unwrap_or("");
        std::fs::create_dir_all(dir.join("policy")).map_err(|e| e.to_string())?;
        std::fs::write(
            dir.join(POLICY_FILE),
            format!(
                r#"
schema_version = 1
enforcement = "{enforcement}"
retrospective_covered_through = "da86c123a"
advisory_expected_from = "{advisory}"
blocking_enforced_from = "{blocking}"
exemption_categories = ["tests", "ci", "refactor", "generated-status", "docs-no-contract-change", "deps", "release-prep", "changelog-tooling"]

[[projects]]
key = "product"
label = "Product"
changelog = "CHANGELOG.md"

[[projects]]
key = "vscode"
label = "VS Code extension"
changelog = "vscode-extension/CHANGELOG.md"
"#
            ),
        )
        .map_err(|e| e.to_string())
    }

    fn seed_git_head(dir: &Path) -> std::result::Result<String, String> {
        run_git(dir, &["init", "-q"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        run_git(dir, &["config", "user.name", "test"])?;
        std::fs::write(dir.join("seed.txt"), "seed").map_err(|e| e.to_string())?;
        run_git(dir, &["add", "seed.txt"])?;
        run_git(dir, &["commit", "-q", "-m", "seed"])?;
        run_git_output(dir, &["rev-parse", "HEAD"])
    }

    fn write_sample(dir: &Path, name: &str, body: &str) -> std::result::Result<(), String> {
        let samples = dir.join(SAMPLES_DIR);
        std::fs::create_dir_all(&samples).map_err(|e| e.to_string())?;
        std::fs::write(samples.join(name), body).map_err(|e| e.to_string())
    }

    const VALID_SAMPLE: &str = r#"
project: product
component: Developer experience
kind: Added
body: A sufficiently long changelog sample body.
time: 2026-08-30T00:00:00Z
custom:
  PR: "3768"
  Breaking: "no"
"#;

    /// Parses as YAML but fails schema validation (empty `time:`).
    const SCHEMA_INVALID_SAMPLE: &str = r#"
project: product
component: Developer experience
kind: Added
body: A sufficiently long changelog sample body.
time:
custom:
  PR: "3768"
  Breaking: "no"
"#;

    fn self_test_inner(
        dir: &Path,
        base: &str,
    ) -> std::result::Result<(CheckOutcome, Report), String> {
        check_inner(Some(base.to_string()), None, None, true, Some(dir.to_path_buf()))
            .map_err(|e| e.to_string())
    }

    /// Regression test for a real bug this PR's Correction 2 surfaced: TOML
    /// scopes bare `key = value` lines to the most recently opened table, so
    /// `exemption_categories` declared AFTER `[[projects]]` silently nests
    /// under the last project entry instead of the document root. The old
    /// ad-hoc `toml::Value` lookups never touched `exemption_categories` (it
    /// was a hardcoded Rust const), so this was invisible until
    /// `ChangelogPolicy` started deserializing the whole file. Pins both the
    /// real repo file AND the fix (field must precede any `[[projects]]`).
    #[test]
    fn real_policy_toml_deserializes_with_all_fields() -> std::result::Result<(), String> {
        let root = crate::utils::project_root().map_err(|e| e.to_string())?;
        let policy = load_policy(&root).map_err(|e| e.to_string())?;
        assert!(
            !policy.exemption_categories.is_empty(),
            "exemption_categories must deserialize at the document root, not nest under the \
             last [[projects]] table"
        );
        assert_eq!(policy.projects.len(), 2, "expected product + vscode projects");
        assert!(policy.changelog_paths().contains(&"CHANGELOG.md"));
        assert!(policy.changelog_paths().contains(&"vscode-extension/CHANGELOG.md"));
        Ok(())
    }

    #[test]
    fn check_malformed_changie_yaml_is_instrument_failure_exit2() -> std::result::Result<(), String>
    {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        write_policy(dir)?;
        std::fs::write(dir.join(CHANGIE_CONFIG), "not: [valid, yaml: :")
            .map_err(|e| e.to_string())?;
        let result = check(None, None, None, false, Some(dir.to_path_buf()));
        assert!(result.is_err(), "malformed .changie.yaml must be an instrument failure (exit 2)");
        Ok(())
    }

    #[test]
    fn check_malformed_policy_toml_is_instrument_failure_exit2() -> std::result::Result<(), String>
    {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        std::fs::create_dir_all(dir.join("policy")).map_err(|e| e.to_string())?;
        std::fs::write(dir.join(POLICY_FILE), "this = [is not : valid toml")
            .map_err(|e| e.to_string())?;
        write_valid_changie(dir)?;
        let result = check(None, None, None, false, Some(dir.to_path_buf()));
        assert!(
            result.is_err(),
            "malformed policy/changelog.toml must be an instrument failure (exit 2)"
        );
        Ok(())
    }

    #[test]
    fn check_unresolvable_changed_files_is_instrument_failure_exit2()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        write_policy(dir)?;
        write_valid_changie(dir)?;
        let missing = dir.join("does-not-exist.txt");
        let result = check(None, Some(missing), None, false, Some(dir.to_path_buf()));
        assert!(
            result.is_err(),
            "an unresolvable --changed-files path must be an instrument failure (exit 2)"
        );
        Ok(())
    }

    #[test]
    fn check_missing_disposition_not_armed_is_policy_satisfied_exit0()
    -> std::result::Result<(), String> {
        // advisory_expected_from is empty in write_policy() => NotArmed.
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        write_policy(dir)?;
        write_valid_changie(dir)?;
        let list = write_changed_files(dir, &["crates/perl-parser/src/lib.rs"])?;
        let outcome = check(None, Some(list), None, false, Some(dir.to_path_buf()))
            .map_err(|e| e.to_string())?;
        assert_eq!(outcome, CheckOutcome::PolicySatisfied);
        Ok(())
    }

    #[test]
    fn check_missing_disposition_during_soak_is_advisory_finding_exit0()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        // Make this dir a tiny git repo with one commit, then set
        // advisory_expected_from to that commit and diff base to HEAD, so the
        // ancestry check resolves true (armed, but not blocking).
        run_git(dir, &["init", "-q"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        run_git(dir, &["config", "user.name", "test"])?;
        std::fs::write(dir.join("seed.txt"), "seed").map_err(|e| e.to_string())?;
        run_git(dir, &["add", "seed.txt"])?;
        run_git(dir, &["commit", "-q", "-m", "seed"])?;
        let sha = run_git_output(dir, &["rev-parse", "HEAD"])?;

        std::fs::create_dir_all(dir.join("policy")).map_err(|e| e.to_string())?;
        std::fs::write(
            dir.join(POLICY_FILE),
            format!(
                r#"
schema_version = 1
enforcement = "advisory"
retrospective_covered_through = "da86c123a"
advisory_expected_from = "{sha}"
blocking_enforced_from = ""
exemption_categories = ["tests", "ci", "refactor", "generated-status", "docs-no-contract-change", "deps", "release-prep", "changelog-tooling"]

[[projects]]
key = "product"
label = "Product"
changelog = "CHANGELOG.md"

[[projects]]
key = "vscode"
label = "VS Code extension"
changelog = "vscode-extension/CHANGELOG.md"
"#
            ),
        )
        .map_err(|e| e.to_string())?;
        write_valid_changie(dir)?;
        let list = write_changed_files(dir, &["crates/perl-parser/src/lib.rs"])?;
        let outcome =
            check(Some("HEAD".to_string()), Some(list), None, false, Some(dir.to_path_buf()))
                .map_err(|e| e.to_string())?;
        assert_eq!(
            outcome,
            CheckOutcome::AdvisoryFinding,
            "missing disposition during the armed advisory soak must be an AdvisoryFinding, exit 0"
        );
        Ok(())
    }

    #[test]
    fn check_missing_disposition_after_blocking_boundary_is_blocking_violation_exit1()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        run_git(dir, &["init", "-q"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        run_git(dir, &["config", "user.name", "test"])?;
        std::fs::write(dir.join("seed.txt"), "seed").map_err(|e| e.to_string())?;
        run_git(dir, &["add", "seed.txt"])?;
        run_git(dir, &["commit", "-q", "-m", "seed"])?;
        let sha = run_git_output(dir, &["rev-parse", "HEAD"])?;

        std::fs::create_dir_all(dir.join("policy")).map_err(|e| e.to_string())?;
        std::fs::write(
            dir.join(POLICY_FILE),
            format!(
                r#"
schema_version = 1
enforcement = "blocking"
retrospective_covered_through = "da86c123a"
advisory_expected_from = "{sha}"
blocking_enforced_from = "{sha}"
exemption_categories = ["tests", "ci", "refactor", "generated-status", "docs-no-contract-change", "deps", "release-prep", "changelog-tooling"]

[[projects]]
key = "product"
label = "Product"
changelog = "CHANGELOG.md"

[[projects]]
key = "vscode"
label = "VS Code extension"
changelog = "vscode-extension/CHANGELOG.md"
"#
            ),
        )
        .map_err(|e| e.to_string())?;
        write_valid_changie(dir)?;
        let list = write_changed_files(dir, &["crates/perl-parser/src/lib.rs"])?;
        let outcome =
            check(Some("HEAD".to_string()), Some(list), None, false, Some(dir.to_path_buf()))
                .map_err(|e| e.to_string())?;
        assert_eq!(
            outcome,
            CheckOutcome::BlockingViolation,
            "missing disposition past a reached blocking boundary must be a BlockingViolation, exit 1"
        );
        Ok(())
    }

    #[test]
    fn check_fragment_disposition_is_policy_satisfied_exit0() -> std::result::Result<(), String> {
        if !super::changie_available() {
            return Ok(()); // Skip when changie is not installed
        }
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        write_policy(dir)?;
        write_valid_changie(dir)?;
        let unreleased = dir.join(".changes/unreleased");
        std::fs::create_dir_all(&unreleased).map_err(|e| e.to_string())?;
        std::fs::write(
            unreleased.join("product-1-Added-101010.yaml"),
            "project: product\ncomponent: Developer experience\nkind: Added\nbody: A long enough body.\ntime: 2026-08-30T00:00:00Z\ncustom:\n  PR: \"1\"\n",
        )
        .map_err(|e| e.to_string())?;
        let list = write_changed_files(dir, &[".changes/unreleased/product-1-Added-101010.yaml"])?;
        let outcome = match check(None, Some(list), None, false, Some(dir.to_path_buf())) {
            Ok(o) => o,
            Err(e) if e.to_string().contains("changie") => {
                // changie available but can't render (version mismatch, missing config, etc.)
                return Ok(());
            }
            Err(e) => return Err(e.to_string()),
        };
        assert_eq!(outcome, CheckOutcome::PolicySatisfied);
        Ok(())
    }

    /// Issue #13484 regression: a hand-authored fragment with an empty `time:`
    /// (the #12549/#12648 signature) must be a *named policy finding* and a
    /// policy verdict — never a repo-wide `changie batch` render crash surfacing
    /// as an exit-2 instrument failure that names no fragment. The render is
    /// skipped with an explicit INFO line instead, deterministically (regardless
    /// of whether changie is installed). Asserts the report contents, not just
    /// the verdict: the fragment path, the `time:` defect finding, and the
    /// render skip must all be present (render-skip is observable even without
    /// changie installed, because the skip happens before the render call).
    #[test]
    fn check_malformed_time_fragment_names_fragment_and_never_crashes_renderer()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        write_policy(dir)?;
        write_valid_changie(dir)?;
        let unreleased = dir.join(".changes/unreleased");
        std::fs::create_dir_all(&unreleased).map_err(|e| e.to_string())?;
        let fragment_path = ".changes/unreleased/product-12549-Added-135513.yaml";
        std::fs::write(
            dir.join(fragment_path),
            "project: product\ncomponent: Developer experience\nkind: Added\nbody: A long enough body.\ntime:\n  13:55:13\ncustom:\n  PR: \"12549\"\n",
        )
        .map_err(|e| e.to_string())?;
        let list = write_changed_files(dir, &[fragment_path])?;
        let (outcome, report) = check_inner(None, Some(list), None, false, Some(dir.to_path_buf()))
            .map_err(|e| format!("malformed fragment must not be an instrument failure: {e}"))?;
        assert_eq!(
            outcome,
            CheckOutcome::PolicySatisfied,
            "an advisory malformed-fragment finding must stay a policy verdict (exit 0/1), not exit 2"
        );
        let rendered = report.lines.join("\n");
        assert!(
            rendered.contains(fragment_path),
            "report must name the malformed fragment path; got:\n{rendered}"
        );
        assert!(
            rendered.contains("time:"),
            "report must carry the `time:` defect finding; got:\n{rendered}"
        );
        assert!(
            rendered.contains("skipping `changie batch --dry-run`"),
            "report must record the renderer skip; got:\n{rendered}"
        );
        assert!(
            !rendered.contains("rendered OK"),
            "no project may render when a PR fragment is malformed; got:\n{rendered}"
        );
        Ok(())
    }

    /// A malformed fragment past the blocking boundary escalates to a
    /// BlockingViolation, symmetric with a missing disposition (issue #13484
    /// review: schema-invalid fragments must not bypass blocking enforcement).
    #[test]
    fn check_malformed_fragment_after_blocking_boundary_is_blocking_violation()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        run_git(dir, &["init", "-q"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        run_git(dir, &["config", "user.name", "test"])?;
        std::fs::write(dir.join("seed.txt"), "seed").map_err(|e| e.to_string())?;
        run_git(dir, &["add", "seed.txt"])?;
        run_git(dir, &["commit", "-q", "-m", "seed"])?;
        let sha = run_git_output(dir, &["rev-parse", "HEAD"])?;
        write_policy_with_clocks(dir, "blocking", Some(&sha), Some(&sha))?;
        write_valid_changie(dir)?;
        let unreleased = dir.join(".changes/unreleased");
        std::fs::create_dir_all(&unreleased).map_err(|e| e.to_string())?;
        let fragment_path = ".changes/unreleased/product-12549-Added-135513.yaml";
        std::fs::write(
            dir.join(fragment_path),
            "project: product\ncomponent: Developer experience\nkind: Added\nbody: A long enough body.\ntime:\n  13:55:13\ncustom:\n  PR: \"12549\"\n",
        )
        .map_err(|e| e.to_string())?;
        let list = write_changed_files(dir, &[fragment_path])?;
        let (outcome, report) =
            check_inner(Some("HEAD".to_string()), Some(list), None, false, Some(dir.to_path_buf()))
                .map_err(|e| e.to_string())?;
        assert_eq!(
            outcome,
            CheckOutcome::BlockingViolation,
            "malformed fragment past a reached blocking boundary must be a BlockingViolation, exit 1"
        );
        let rendered = report.lines.join("\n");
        assert!(
            rendered.contains("BLOCKING: malformed Changie fragment(s)"),
            "blocking escalation must be reported; got:\n{rendered}"
        );
        Ok(())
    }

    /// A malformed fragment during the armed advisory soak is a reported
    /// finding (AdvisoryFinding, exit 0) — non-blocking but verdict-bearing.
    #[test]
    fn check_malformed_fragment_during_soak_is_advisory_finding() -> std::result::Result<(), String>
    {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        run_git(dir, &["init", "-q"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        run_git(dir, &["config", "user.name", "test"])?;
        std::fs::write(dir.join("seed.txt"), "seed").map_err(|e| e.to_string())?;
        run_git(dir, &["add", "seed.txt"])?;
        run_git(dir, &["commit", "-q", "-m", "seed"])?;
        let sha = run_git_output(dir, &["rev-parse", "HEAD"])?;
        write_policy_with_clocks(dir, "advisory", Some(&sha), None)?;
        write_valid_changie(dir)?;
        let unreleased = dir.join(".changes/unreleased");
        std::fs::create_dir_all(&unreleased).map_err(|e| e.to_string())?;
        let fragment_path = ".changes/unreleased/product-12549-Added-135513.yaml";
        std::fs::write(
            dir.join(fragment_path),
            "project: product\ncomponent: Developer experience\nkind: Added\nbody: A long enough body.\ntime:\n  13:55:13\ncustom:\n  PR: \"12549\"\n",
        )
        .map_err(|e| e.to_string())?;
        let list = write_changed_files(dir, &[fragment_path])?;
        let (outcome, _) =
            check_inner(Some("HEAD".to_string()), Some(list), None, false, Some(dir.to_path_buf()))
                .map_err(|e| e.to_string())?;
        assert_eq!(
            outcome,
            CheckOutcome::AdvisoryFinding,
            "malformed fragment during the armed advisory soak must be an AdvisoryFinding, exit 0"
        );
        Ok(())
    }

    /// A PR that deletes a stale unreleased fragment must not count the
    /// deletion as a malformed fragment: an absent path cannot crash the
    /// renderer, so the check passes without a render-skip finding (issue
    /// #13484 review).
    #[test]
    fn check_deleted_fragment_is_not_flagged_malformed() -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        run_git(dir, &["init", "-q"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        run_git(dir, &["config", "user.name", "test"])?;
        write_policy(dir)?;
        write_valid_changie(dir)?;
        let unreleased = dir.join(".changes/unreleased");
        std::fs::create_dir_all(&unreleased).map_err(|e| e.to_string())?;
        let fragment_path = ".changes/unreleased/product-stale-Added-111111.yaml";
        std::fs::write(
            dir.join(fragment_path),
            "project: product\ncomponent: Developer experience\nkind: Added\nbody: A long enough body.\ntime: 2026-08-30T00:00:00Z\ncustom:\n  PR: \"1\"\n",
        )
        .map_err(|e| e.to_string())?;
        run_git(dir, &["add", "."])?;
        run_git(dir, &["commit", "-q", "-m", "add stale fragment"])?;
        std::fs::remove_file(dir.join(fragment_path)).map_err(|e| e.to_string())?;
        run_git(dir, &["add", "-A"])?;
        run_git(dir, &["commit", "-q", "-m", "delete stale fragment"])?;
        let base = run_git_output(dir, &["rev-parse", "HEAD~1"])?;
        let (outcome, report) = check_inner(Some(base), None, None, false, Some(dir.to_path_buf()))
            .map_err(|e| e.to_string())?;
        assert_eq!(
            outcome,
            CheckOutcome::PolicySatisfied,
            "a PR whose only change is a fragment deletion must pass"
        );
        let rendered = report.lines.join("\n");
        assert!(
            !rendered.contains("malformed"),
            "a deleted fragment must not be classified malformed; got:\n{rendered}"
        );
        Ok(())
    }

    /// A PR mixing a real change with the deletion of a stale unreleased
    /// fragment must NOT inherit the deleted path's Fragment disposition:
    /// deletions are excluded before disposition detection, so the remaining
    /// change still owes a release note or exemption (issue #13484 review:
    /// deleted fragments must not bypass changelog enforcement). The
    /// changed-file list is supplied explicitly to exercise the caller-
    /// supplied path the changelog-advisory workflow takes; the default
    /// git-discovery path is pinned by
    /// `check_deleted_fragment_is_not_flagged_malformed` and
    /// `check_deletion_only_production_change_owes_disposition_default_
    /// discovery`.
    #[test]
    fn check_feature_change_plus_deleted_fragment_still_owes_a_disposition()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        run_git(dir, &["init", "-q"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        run_git(dir, &["config", "user.name", "test"])?;
        std::fs::write(dir.join("seed.txt"), "seed").map_err(|e| e.to_string())?;
        run_git(dir, &["add", "."])?;
        run_git(dir, &["commit", "-q", "-m", "seed"])?;
        let armed = run_git_output(dir, &["rev-parse", "HEAD"])?;
        write_policy_with_clocks(dir, "advisory", Some(&armed), None)?;
        write_valid_changie(dir)?;
        let unreleased = dir.join(".changes/unreleased");
        std::fs::create_dir_all(&unreleased).map_err(|e| e.to_string())?;
        let fragment_path = ".changes/unreleased/product-stale-Added-111111.yaml";
        std::fs::write(
            dir.join(fragment_path),
            "project: product\ncomponent: Developer experience\nkind: Added\nbody: A long enough body.\ntime: 2026-08-30T00:00:00Z\ncustom:\n  PR: \"1\"\n",
        )
        .map_err(|e| e.to_string())?;
        run_git(dir, &["add", "."])?;
        run_git(dir, &["commit", "-q", "-m", "add stale fragment"])?;
        std::fs::remove_file(dir.join(fragment_path)).map_err(|e| e.to_string())?;
        std::fs::write(dir.join("feature.txt"), "unrelated feature change")
            .map_err(|e| e.to_string())?;
        run_git(dir, &["add", "-A"])?;
        run_git(dir, &["commit", "-q", "-m", "delete fragment, land feature"])?;
        let base = run_git_output(dir, &["rev-parse", "HEAD~1"])?;
        let list = write_changed_files(dir, &[fragment_path, "feature.txt"])?;
        let (outcome, report) =
            check_inner(Some(base), Some(list), None, false, Some(dir.to_path_buf()))
                .map_err(|e| e.to_string())?;
        assert_eq!(
            outcome,
            CheckOutcome::AdvisoryFinding,
            "the surviving feature change must still owe a disposition (advisory armed), \
             not ride the deleted fragment's Fragment disposition"
        );
        let rendered = report.lines.join("\n");
        assert!(
            rendered.contains("ignoring deleted fragment(s)"),
            "the deletion must be reported as excluded from the disposition; got:\n{rendered}"
        );
        assert!(
            !rendered.contains("malformed"),
            "the deleted fragment must not be classified malformed; got:\n{rendered}"
        );
        Ok(())
    }

    /// A deletion-only PR (a production file removed, no fragment involved)
    /// is NOT a free pass: the remaining disposition-bearing deletion still
    /// owes a release note or exemption, so with the advisory soak armed the
    /// outcome is AdvisoryFinding (issue #13484 review round 2: the deleted-
    /// fragment exclusion must not swallow non-fragment deletions).
    #[test]
    fn check_deletion_only_production_change_still_owes_disposition_advisory()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        run_git(dir, &["init", "-q"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        run_git(dir, &["config", "user.name", "test"])?;
        std::fs::write(dir.join("seed.txt"), "seed").map_err(|e| e.to_string())?;
        run_git(dir, &["add", "."])?;
        run_git(dir, &["commit", "-q", "-m", "seed"])?;
        let armed = run_git_output(dir, &["rev-parse", "HEAD"])?;
        write_policy_with_clocks(dir, "advisory", Some(&armed), None)?;
        write_valid_changie(dir)?;
        std::fs::remove_file(dir.join("seed.txt")).map_err(|e| e.to_string())?;
        run_git(dir, &["add", "-A"])?;
        run_git(dir, &["commit", "-q", "-m", "remove production file"])?;
        let base = run_git_output(dir, &["rev-parse", "HEAD~1"])?;
        let list = write_changed_files(dir, &["seed.txt"])?;
        let (outcome, _) =
            check_inner(Some(base), Some(list), None, false, Some(dir.to_path_buf()))
                .map_err(|e| e.to_string())?;
        assert_eq!(
            outcome,
            CheckOutcome::AdvisoryFinding,
            "a deletion-only production change must still owe a disposition (advisory armed)"
        );
        Ok(())
    }

    /// Same shape at the blocking boundary: a deletion-only production change
    /// is a BlockingViolation, never a pass.
    #[test]
    fn check_deletion_only_production_change_is_blocking_violation()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        run_git(dir, &["init", "-q"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        run_git(dir, &["config", "user.name", "test"])?;
        std::fs::write(dir.join("seed.txt"), "seed").map_err(|e| e.to_string())?;
        run_git(dir, &["add", "."])?;
        run_git(dir, &["commit", "-q", "-m", "seed"])?;
        let armed = run_git_output(dir, &["rev-parse", "HEAD"])?;
        write_policy_with_clocks(dir, "blocking", Some(&armed), Some(&armed))?;
        write_valid_changie(dir)?;
        std::fs::remove_file(dir.join("seed.txt")).map_err(|e| e.to_string())?;
        run_git(dir, &["add", "-A"])?;
        run_git(dir, &["commit", "-q", "-m", "remove production file"])?;
        let base = run_git_output(dir, &["rev-parse", "HEAD~1"])?;
        let list = write_changed_files(dir, &["seed.txt"])?;
        let (outcome, _) =
            check_inner(Some(base), Some(list), None, false, Some(dir.to_path_buf()))
                .map_err(|e| e.to_string())?;
        assert_eq!(
            outcome,
            CheckOutcome::BlockingViolation,
            "a deletion-only production change past the blocking boundary must be a \
             BlockingViolation"
        );
        Ok(())
    }

    /// A production change combined with the DELETION of an existing
    /// exemption file must not ride the deleted file's file-based Exemption
    /// disposition: deleted disposition artifacts cannot supply the
    /// disposition they are removed by, so the surviving production change
    /// still owes a release note or exemption and the armed advisory soak
    /// yields AdvisoryFinding (issue #13484 review round 3).
    #[test]
    fn check_production_change_plus_deleted_exemption_file_owes_disposition_advisory()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        run_git(dir, &["init", "-q"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        run_git(dir, &["config", "user.name", "test"])?;
        std::fs::write(dir.join("seed.txt"), "seed").map_err(|e| e.to_string())?;
        run_git(dir, &["add", "."])?;
        run_git(dir, &["commit", "-q", "-m", "seed"])?;
        let armed = run_git_output(dir, &["rev-parse", "HEAD"])?;
        write_policy_with_clocks(dir, "advisory", Some(&armed), None)?;
        write_valid_changie(dir)?;
        let exemption_path = ".changes/exemptions/old-note.md";
        std::fs::create_dir_all(dir.join(".changes/exemptions")).map_err(|e| e.to_string())?;
        std::fs::write(dir.join(exemption_path), "stale exemption note")
            .map_err(|e| e.to_string())?;
        run_git(dir, &["add", "."])?;
        run_git(dir, &["commit", "-q", "-m", "add exemption file"])?;
        std::fs::remove_file(dir.join(exemption_path)).map_err(|e| e.to_string())?;
        std::fs::write(dir.join("feature.txt"), "unrelated feature change")
            .map_err(|e| e.to_string())?;
        run_git(dir, &["add", "-A"])?;
        run_git(dir, &["commit", "-q", "-m", "delete exemption, land feature"])?;
        let base = run_git_output(dir, &["rev-parse", "HEAD~1"])?;
        let list = write_changed_files(dir, &[exemption_path, "feature.txt"])?;
        let (outcome, _) =
            check_inner(Some(base), Some(list), None, false, Some(dir.to_path_buf()))
                .map_err(|e| e.to_string())?;
        assert_eq!(
            outcome,
            CheckOutcome::AdvisoryFinding,
            "the production change must still owe a disposition; the deleted exemption \
             file cannot supply it (advisory armed)"
        );
        Ok(())
    }

    /// Same shape at the blocking boundary: a production change plus the
    /// deletion of an existing exemption file is a BlockingViolation, never a
    /// pass (issue #13484 review round 3).
    #[test]
    fn check_production_change_plus_deleted_exemption_file_is_blocking_violation()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        run_git(dir, &["init", "-q"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        run_git(dir, &["config", "user.name", "test"])?;
        std::fs::write(dir.join("seed.txt"), "seed").map_err(|e| e.to_string())?;
        run_git(dir, &["add", "."])?;
        run_git(dir, &["commit", "-q", "-m", "seed"])?;
        let armed = run_git_output(dir, &["rev-parse", "HEAD"])?;
        write_policy_with_clocks(dir, "blocking", Some(&armed), Some(&armed))?;
        write_valid_changie(dir)?;
        let exemption_path = ".changes/exemptions/old-note.md";
        std::fs::create_dir_all(dir.join(".changes/exemptions")).map_err(|e| e.to_string())?;
        std::fs::write(dir.join(exemption_path), "stale exemption note")
            .map_err(|e| e.to_string())?;
        run_git(dir, &["add", "."])?;
        run_git(dir, &["commit", "-q", "-m", "add exemption file"])?;
        std::fs::remove_file(dir.join(exemption_path)).map_err(|e| e.to_string())?;
        std::fs::write(dir.join("feature.txt"), "unrelated feature change")
            .map_err(|e| e.to_string())?;
        run_git(dir, &["add", "-A"])?;
        run_git(dir, &["commit", "-q", "-m", "delete exemption, land feature"])?;
        let base = run_git_output(dir, &["rev-parse", "HEAD~1"])?;
        let list = write_changed_files(dir, &[exemption_path, "feature.txt"])?;
        let (outcome, _) =
            check_inner(Some(base), Some(list), None, false, Some(dir.to_path_buf()))
                .map_err(|e| e.to_string())?;
        assert_eq!(
            outcome,
            CheckOutcome::BlockingViolation,
            "a production change plus a deleted exemption file past the blocking boundary \
             must be a BlockingViolation"
        );
        Ok(())
    }

    /// A caller-supplied changed-file list that spells an absent exemption
    /// file with foreign (Windows) separators must not slip that file past
    /// as a live file-based exemption. The deletion set is keyed by the
    /// caller's own path strings and read from the tree, so the spelling
    /// that produced the entry is the spelling the lookup uses — a
    /// git-derived, forward-slash-only set missed this and granted the
    /// exemption (issue #13484 review round 4).
    #[test]
    fn check_foreign_separator_deleted_exemption_cannot_supply_exemption()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        run_git(dir, &["init", "-q"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        run_git(dir, &["config", "user.name", "test"])?;
        std::fs::write(dir.join("seed.txt"), "seed").map_err(|e| e.to_string())?;
        run_git(dir, &["add", "."])?;
        run_git(dir, &["commit", "-q", "-m", "seed"])?;
        let armed = run_git_output(dir, &["rev-parse", "HEAD"])?;
        write_policy_with_clocks(dir, "advisory", Some(&armed), None)?;
        write_valid_changie(dir)?;
        let exemption_path = ".changes/exemptions/old-note.md";
        std::fs::create_dir_all(dir.join(".changes/exemptions")).map_err(|e| e.to_string())?;
        std::fs::write(dir.join(exemption_path), "stale exemption note")
            .map_err(|e| e.to_string())?;
        run_git(dir, &["add", "."])?;
        run_git(dir, &["commit", "-q", "-m", "add exemption file"])?;
        std::fs::remove_file(dir.join(exemption_path)).map_err(|e| e.to_string())?;
        std::fs::write(dir.join("feature.txt"), "unrelated feature change")
            .map_err(|e| e.to_string())?;
        run_git(dir, &["add", "-A"])?;
        run_git(dir, &["commit", "-q", "-m", "delete exemption, land feature"])?;
        let base = run_git_output(dir, &["rev-parse", "HEAD~1"])?;
        // The same deleted file, spelled the way a Windows-produced list
        // spells it. Git reports `.changes/exemptions/old-note.md`.
        let list = write_changed_files(dir, &[r".changes\exemptions\old-note.md", "feature.txt"])?;
        let (outcome, _) =
            check_inner(Some(base), Some(list), None, false, Some(dir.to_path_buf()))
                .map_err(|e| e.to_string())?;
        assert_eq!(
            outcome,
            CheckOutcome::AdvisoryFinding,
            "an absent exemption file spelled with foreign separators must not supply the \
             file-based exemption; the production change still owes a disposition"
        );
        Ok(())
    }

    /// A caller-supplied changed-file list produced against a different base
    /// than `--base` must not yield a false malformed-fragment finding. Here
    /// the fragment is deleted in `HEAD~1...HEAD` but `--base` names `HEAD`,
    /// so no diff range reports the deletion; only the tree does. Deriving
    /// absence from the tree makes the checker independent of the list's
    /// provenance (issue #13484 review round 4).
    #[test]
    fn check_changed_file_list_from_a_foreign_base_yields_no_false_malformed_fragment()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        run_git(dir, &["init", "-q"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        run_git(dir, &["config", "user.name", "test"])?;
        write_policy(dir)?;
        write_valid_changie(dir)?;
        let unreleased = dir.join(".changes/unreleased");
        std::fs::create_dir_all(&unreleased).map_err(|e| e.to_string())?;
        let fragment_path = ".changes/unreleased/product-stale-Added-111111.yaml";
        std::fs::write(
            dir.join(fragment_path),
            "project: product\ncomponent: Developer experience\nkind: Added\nbody: A long enough body.\ntime: 2026-08-30T00:00:00Z\ncustom:\n  PR: \"1\"\n",
        )
        .map_err(|e| e.to_string())?;
        std::fs::write(dir.join("feature.txt"), "unrelated feature change")
            .map_err(|e| e.to_string())?;
        run_git(dir, &["add", "."])?;
        run_git(dir, &["commit", "-q", "-m", "add stale fragment"])?;
        std::fs::remove_file(dir.join(fragment_path)).map_err(|e| e.to_string())?;
        run_git(dir, &["add", "-A"])?;
        run_git(dir, &["commit", "-q", "-m", "delete stale fragment"])?;
        // `--base HEAD` describes an empty range: no `git diff --diff-filter=D`
        // against it can see the deletion the supplied list carries.
        let foreign_base = run_git_output(dir, &["rev-parse", "HEAD"])?;
        let list = write_changed_files(dir, &[fragment_path, "feature.txt"])?;
        let (outcome, report) =
            check_inner(Some(foreign_base), Some(list), None, false, Some(dir.to_path_buf()))
                .map_err(|e| e.to_string())?;
        let rendered = report.lines.join("\n");
        assert!(
            !rendered.contains("malformed"),
            "a fragment absent from the tree must never be reported malformed, whatever \
             range produced the changed-file list; got:\n{rendered}"
        );
        assert!(
            rendered.contains("ignoring deleted fragment(s)"),
            "the absent fragment must be named as excluded from the disposition; got:\n{rendered}"
        );
        assert_eq!(
            outcome,
            CheckOutcome::PolicySatisfied,
            "no boundary is armed, so the surviving change is a non-fatal WARN"
        );
        Ok(())
    }

    /// Deletion-only enforcement through the DEFAULT git-discovery path (no
    /// `--changed-files`): `read_changed_files` includes deletions, so a
    /// deleted production file stays a disposition-bearing change and the
    /// armed advisory soak still demands a note (issue #13484 review round
    /// 3: the deletion-only semantics must not rely on caller-supplied lists
    /// alone).
    #[test]
    fn check_deletion_only_production_change_owes_disposition_default_discovery()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        run_git(dir, &["init", "-q"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        run_git(dir, &["config", "user.name", "test"])?;
        std::fs::write(dir.join("seed.txt"), "seed").map_err(|e| e.to_string())?;
        run_git(dir, &["add", "."])?;
        run_git(dir, &["commit", "-q", "-m", "seed"])?;
        let armed = run_git_output(dir, &["rev-parse", "HEAD"])?;
        write_policy_with_clocks(dir, "advisory", Some(&armed), None)?;
        write_valid_changie(dir)?;
        std::fs::remove_file(dir.join("seed.txt")).map_err(|e| e.to_string())?;
        run_git(dir, &["add", "-A"])?;
        run_git(dir, &["commit", "-q", "-m", "remove production file"])?;
        let base = run_git_output(dir, &["rev-parse", "HEAD~1"])?;
        let (outcome, report) = check_inner(Some(base), None, None, false, Some(dir.to_path_buf()))
            .map_err(|e| e.to_string())?;
        assert_eq!(
            outcome,
            CheckOutcome::AdvisoryFinding,
            "default git discovery must surface the deletion as a disposition-bearing change"
        );
        let rendered = report.lines.join("\n");
        assert!(
            !rendered.contains("no changed files resolved"),
            "the deletion must be visible to default git discovery, not silently filtered \
             into a vacuous pass; got:\n{rendered}"
        );
        Ok(())
    }

    #[test]
    fn an_unknown_project_is_renderer_fatal_but_an_unknown_component_is_not() {
        let cfg = test_config();

        // `project` reaches changie as the `--project` argument and must resolve
        // against the config, so an unknown key is renderer-fatal.
        let unknown_project = "\
project: perl-semantic-analyzer
component: Developer experience
kind: Fixed
body: A body long enough to satisfy the configured minimum length.
time: 2026-09-29T19:45:00Z
";
        let findings = render_fatal_findings(unknown_project, &cfg);
        assert_eq!(findings.len(), 1, "expected one finding, got {findings:?}");
        assert!(
            findings[0].contains("unknown project `perl-semantic-analyzer`"),
            "finding must name the offending key: {findings:?}"
        );

        // Paired control: `component` is content the renderer tolerates. Without
        // this half, the assertion above would also pass for a guard keyed on
        // every schema finding — the #13484 round-4 regression.
        let unknown_component = "\
project: product
component: Not A Declared Component
kind: Fixed
body: A body long enough to satisfy the configured minimum length.
time: 2026-09-29T19:45:00Z
";
        assert!(
            render_fatal_findings(unknown_component, &cfg).is_empty(),
            "an unknown component must stay non-fatal"
        );
    }

    /// A pre-existing renderer-fatal fragment on disk (not authored by this
    /// PR) must skip the render with a named finding instead of crashing
    /// `changie batch` repo-wide as an unnamed exit-2 failure (issue #13484
    /// review: repo-wide half of the render guard).
    ///
    /// The boundary is armed to **blocking** on purpose. Under an unarmed
    /// policy every path through this arm returns `PolicySatisfied`, so the
    /// "not this PR's escalation to bear" assertion below would hold no
    /// matter what the code did — including a version that blamed this PR for
    /// someone else's stale fragment. Arming it makes the assertion
    /// discriminating (#13484 review round 4).
    #[test]
    fn check_preexisting_on_disk_malformed_fragment_skips_render_with_named_finding()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        run_git(dir, &["init", "-q"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        run_git(dir, &["config", "user.name", "test"])?;
        std::fs::write(dir.join("seed.txt"), "seed").map_err(|e| e.to_string())?;
        run_git(dir, &["add", "."])?;
        run_git(dir, &["commit", "-q", "-m", "seed"])?;
        let armed = run_git_output(dir, &["rev-parse", "HEAD"])?;
        write_policy_with_clocks(dir, "blocking", Some(&armed), Some(&armed))?;
        write_valid_changie(dir)?;
        let unreleased = dir.join(".changes/unreleased");
        std::fs::create_dir_all(&unreleased).map_err(|e| e.to_string())?;
        let stale_path = ".changes/unreleased/product-stale-Added-111111.yaml";
        std::fs::write(
            dir.join(stale_path),
            "project: product\ncomponent: Developer experience\nkind: Added\nbody: A long enough body.\ntime:\n  13:55:13\ncustom:\n  PR: \"1\"\n",
        )
        .map_err(|e| e.to_string())?;
        let own_path = ".changes/unreleased/product-12549-Added-135514.yaml";
        std::fs::write(
            dir.join(own_path),
            "project: product\ncomponent: Developer experience\nkind: Added\nbody: A long enough body.\ntime: 2026-08-30T00:00:00Z\ncustom:\n  PR: \"12549\"\n",
        )
        .map_err(|e| e.to_string())?;
        let list = write_changed_files(dir, &[own_path])?;
        let (outcome, report) =
            check_inner(Some(armed), Some(list), None, false, Some(dir.to_path_buf()))
                .map_err(|e| e.to_string())?;
        assert_eq!(
            outcome,
            CheckOutcome::PolicySatisfied,
            "a pre-existing on-disk defect is not this PR's escalation to bear, even past \
             the blocking boundary"
        );
        let rendered = report.lines.join("\n");
        assert!(
            rendered.contains("product-stale-Added-111111.yaml"),
            "report must name the pre-existing renderer-fatal fragment; got:\n{rendered}"
        );
        assert!(
            rendered.contains("pre-existing renderer-fatal fragment(s) on disk"),
            "report must record the repo-wide render skip; got:\n{rendered}"
        );
        assert!(
            !rendered.contains("rendered OK"),
            "no project may render when a pre-existing fragment would crash it; got:\n{rendered}"
        );
        Ok(())
    }

    /// The other direction, and the one that matters most: on a tree whose
    /// on-disk fragments are all renderable, the guard must stay silent and
    /// the render must actually be attempted.
    ///
    /// Every other assertion about this guard is in the firing direction, so
    /// a guard that suppressed the render unconditionally passed the whole
    /// suite — and that is not hypothetical. Keyed on the full fragment
    /// schema, the repo-wide guard matched 47 on-disk fragments carrying an
    /// unknown `component`, a policy defect the renderer has always tolerated,
    /// and switched `changie batch --dry-run` off for every PR in the
    /// repository. The checker's one external oracle went quiet while every
    /// run still reported success (#13484 review round 4).
    ///
    /// An absent renderer only proves routing. The changelog_advisory_render
    /// integration test separately qualifies the pinned renderer.
    #[test]
    fn check_renderable_on_disk_fragments_do_not_suppress_the_render()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        write_policy(dir)?;
        write_valid_changie(dir)?;
        let unreleased = dir.join(".changes/unreleased");
        std::fs::create_dir_all(&unreleased).map_err(|e| e.to_string())?;
        // Pre-existing, policy-invalid, and perfectly renderable: an unknown
        // component is a conformance defect, not a timestamp decode failure.
        std::fs::write(
            dir.join(".changes/unreleased/product-stale-Added-111111.yaml"),
            "project: product\ncomponent: Nonexistent area\nkind: Added\nbody: A long enough body.\ntime: 2026-08-30T00:00:00Z\ncustom:\n  PR: \"1\"\n",
        )
        .map_err(|e| e.to_string())?;
        let own_path = ".changes/unreleased/product-12549-Added-135514.yaml";
        std::fs::write(
            dir.join(own_path),
            "project: product\ncomponent: Developer experience\nkind: Added\nbody: A long enough body.\ntime: 2026-08-30T00:00:00Z\ncustom:\n  PR: \"12549\"\n",
        )
        .map_err(|e| e.to_string())?;
        let list = write_changed_files(dir, &[own_path])?;
        let (outcome, report) = check_inner(None, Some(list), None, false, Some(dir.to_path_buf()))
            .map_err(|e| e.to_string())?;
        if outcome != CheckOutcome::PolicySatisfied {
            return Err(format!("a valid fragment PR should pass, got {outcome:?}"));
        }
        let rendered = report.lines.join("\n");
        if rendered.contains("renderer-fatal fragment(s) on disk") {
            return Err(format!(
                "renderable fragment suppressed the repo-wide render:\n{rendered}"
            ));
        }
        let expected = if changie_available() {
            "`changie batch --project product --dry-run` rendered OK"
        } else {
            "changie not on PATH; skipping render validation (advisory)"
        };
        if !rendered.contains(expected) {
            return Err(format!("expected {expected}, got:\n{rendered}"));
        }
        Ok(())
    }

    /// Present-but-unreadable is not the same as absent, and the distinction
    /// is exactly the boundary of `absent_paths`: `Path::exists()` is true for
    /// a path that cannot be read, so such a fragment must still reach
    /// `check_fragment_file` and escalate — never be silently excluded the way
    /// a deleted one is, and never be handed to the renderer as valid.
    ///
    /// A directory named `*.yaml` is the cheapest portable way to make a path
    /// that exists and fails to read (#13484 review round 4).
    #[test]
    fn check_present_but_unreadable_fragment_still_escalates() -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        run_git(dir, &["init", "-q"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        run_git(dir, &["config", "user.name", "test"])?;
        std::fs::write(dir.join("seed.txt"), "seed").map_err(|e| e.to_string())?;
        run_git(dir, &["add", "."])?;
        run_git(dir, &["commit", "-q", "-m", "seed"])?;
        let armed = run_git_output(dir, &["rev-parse", "HEAD"])?;
        write_policy_with_clocks(dir, "blocking", Some(&armed), Some(&armed))?;
        write_valid_changie(dir)?;
        let unreadable = ".changes/unreleased/product-1-Added-000003.yaml";
        std::fs::create_dir_all(dir.join(unreadable)).map_err(|e| e.to_string())?;
        let list = write_changed_files(dir, &[unreadable])?;
        let (outcome, report) =
            check_inner(Some(armed), Some(list), None, false, Some(dir.to_path_buf()))
                .map_err(|e| e.to_string())?;
        let rendered = report.lines.join("\n");
        assert_eq!(
            outcome,
            CheckOutcome::BlockingViolation,
            "an unreadable fragment is malformed, not absent, and must escalate past the \
             blocking boundary; got:\n{rendered}"
        );
        assert!(
            rendered.contains("could not read fragment") && rendered.contains(unreadable),
            "the report must name the unreadable fragment; got:\n{rendered}"
        );
        assert!(
            !rendered.contains("ignoring deleted fragment(s)"),
            "a present-but-unreadable fragment must not be treated as deleted; got:\n{rendered}"
        );
        assert!(
            !rendered.contains("rendered OK"),
            "an unreadable fragment must not be handed to the renderer; got:\n{rendered}"
        );
        Ok(())
    }

    /// A deleted production file must not ride surviving allowlisted files
    /// into a ReleasePrep pass. Judging the shape over the surviving paths
    /// only made the deletion invisible: `Cargo.toml` alone looks like a
    /// release prep, so the removed source file owed nothing (#13484 review
    /// round 4).
    #[test]
    fn deleted_production_file_cannot_ride_release_prep() {
        let policy = test_policy("", "");
        let changed = vec!["crates/perl-parser/src/lib.rs".to_string(), "Cargo.toml".to_string()];
        let mut absent = std::collections::HashSet::new();
        absent.insert("crates/perl-parser/src/lib.rs".to_string());
        assert_eq!(
            detect_disposition(&changed, &absent, "", &policy),
            Disposition::Missing,
            "a deleted production file still owes a disposition; only its absence from the \
             surviving set made the rest look like a release prep"
        );
    }

    /// A fragment committed at HEAD but deleted in a dirty working tree is
    /// still the fragment the candidate carries, and must be validated rather
    /// than excluded as deleted. CI checks out clean, so this only diverges
    /// locally — where silently skipping validation is the wrong direction
    /// (#13484 review round 4).
    #[test]
    fn uncommitted_local_deletion_does_not_excuse_a_committed_fragment()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        run_git(dir, &["init", "-q"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        run_git(dir, &["config", "user.name", "test"])?;
        std::fs::write(dir.join("seed.txt"), "seed").map_err(|e| e.to_string())?;
        run_git(dir, &["add", "."])?;
        run_git(dir, &["commit", "-q", "-m", "seed"])?;
        let armed = run_git_output(dir, &["rev-parse", "HEAD"])?;
        write_policy_with_clocks(dir, "blocking", Some(&armed), Some(&armed))?;
        write_valid_changie(dir)?;
        std::fs::create_dir_all(dir.join(".changes/unreleased")).map_err(|e| e.to_string())?;
        let fragment_path = ".changes/unreleased/product-1-Added-000000.yaml";
        // Committed with the #12549 shape, so validation must flag it.
        std::fs::write(
            dir.join(fragment_path),
            "project: product\ncomponent: Developer experience\nkind: Added\nbody: A long enough body.\ntime:\ncustom:\n  PR: \"1\"\n",
        )
        .map_err(|e| e.to_string())?;
        run_git(dir, &["add", "-A"])?;
        run_git(dir, &["commit", "-q", "-m", "add fragment"])?;
        // Deleted locally only — never committed.
        std::fs::remove_file(dir.join(fragment_path)).map_err(|e| e.to_string())?;
        let list = write_changed_files(dir, &[fragment_path])?;
        let (outcome, report) =
            check_inner(Some(armed), Some(list), None, false, Some(dir.to_path_buf()))
                .map_err(|e| e.to_string())?;
        let rendered = report.lines.join("\n");
        assert!(
            !rendered.contains("ignoring deleted fragment(s)"),
            "a fragment still tracked at HEAD is not a deleted fragment; got:\n{rendered}"
        );
        assert_eq!(
            outcome,
            CheckOutcome::BlockingViolation,
            "the committed fragment is malformed and must escalate, not be excused by an \
             uncommitted local deletion; got:\n{rendered}"
        );
        Ok(())
    }

    /// A dangling symlink is a repository entry, and `Path::exists()` follows
    /// the link — so it reads as absent and would skip validation entirely.
    /// It must reach the checker, which reports the failed read (#13484
    /// review round 4).
    #[cfg(unix)]
    #[test]
    fn dangling_symlink_fragment_is_not_treated_as_absent() -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        run_git(dir, &["init", "-q"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        run_git(dir, &["config", "user.name", "test"])?;
        std::fs::write(dir.join("seed.txt"), "seed").map_err(|e| e.to_string())?;
        run_git(dir, &["add", "."])?;
        run_git(dir, &["commit", "-q", "-m", "seed"])?;
        let armed = run_git_output(dir, &["rev-parse", "HEAD"])?;
        write_policy_with_clocks(dir, "blocking", Some(&armed), Some(&armed))?;
        write_valid_changie(dir)?;
        std::fs::create_dir_all(dir.join(".changes/unreleased")).map_err(|e| e.to_string())?;
        let fragment_path = ".changes/unreleased/product-1-Added-000000.yaml";
        std::os::unix::fs::symlink("nowhere.yaml", dir.join(fragment_path))
            .map_err(|e| e.to_string())?;
        let list = write_changed_files(dir, &[fragment_path])?;
        let (outcome, report) =
            check_inner(Some(armed), Some(list), None, false, Some(dir.to_path_buf()))
                .map_err(|e| e.to_string())?;
        let rendered = report.lines.join("\n");
        assert!(
            !rendered.contains("ignoring deleted fragment(s)"),
            "a dangling symlink is present as an entry, not deleted; got:\n{rendered}"
        );
        assert_eq!(
            outcome,
            CheckOutcome::BlockingViolation,
            "an unresolvable fragment must escalate rather than pass unvalidated; \
             got:\n{rendered}"
        );
        Ok(())
    }

    // --- --self-test: sample findings must not flatten to PolicySatisfied (#14846) ---

    /// Discriminator: a schema-invalid sample under an armed advisory policy
    /// must be `AdvisoryFinding`, not the pre-#14846 flatten to
    /// `PolicySatisfied`. This is the test that fails against current
    /// `origin/main` while the self-test arm still returns
    /// `PolicySatisfied` after writing WARNs.
    #[test]
    fn check_self_test_schema_invalid_sample_during_soak_is_advisory_finding()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        let sha = seed_git_head(dir)?;
        write_policy_with_clocks(dir, "advisory", Some(&sha), None)?;
        write_valid_changie(dir)?;
        write_sample(dir, "bad.yaml", SCHEMA_INVALID_SAMPLE)?;
        let (outcome, report) = self_test_inner(dir, "HEAD")?;
        let rendered = report.lines.join("\n");
        assert_eq!(
            outcome,
            CheckOutcome::AdvisoryFinding,
            "schema-invalid --self-test sample during the armed soak must be \
             AdvisoryFinding, not PolicySatisfied (the pre-#14846 flatten); \
             got {outcome:?}:\n{rendered}"
        );
        assert!(
            rendered.contains("bad.yaml") && rendered.contains("`time:`"),
            "the report must name the sample and the schema defect; got:\n{rendered}"
        );
        Ok(())
    }

    #[test]
    fn check_self_test_schema_invalid_sample_after_blocking_is_blocking_violation()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        let sha = seed_git_head(dir)?;
        write_policy_with_clocks(dir, "blocking", Some(&sha), Some(&sha))?;
        write_valid_changie(dir)?;
        write_sample(dir, "bad.yaml", SCHEMA_INVALID_SAMPLE)?;
        let (outcome, report) = self_test_inner(dir, "HEAD")?;
        let rendered = report.lines.join("\n");
        assert_eq!(
            outcome,
            CheckOutcome::BlockingViolation,
            "schema-invalid --self-test sample past a reached blocking boundary \
             must be a BlockingViolation; got {outcome:?}:\n{rendered}"
        );
        assert!(
            rendered.contains("BLOCKING:") && rendered.contains("sample"),
            "blocking escalation must name sample findings; got:\n{rendered}"
        );
        Ok(())
    }

    /// Opposite clock: before any boundary, sample defects stay WARN-only
    /// `PolicySatisfied` — the same NotArmed treatment Fragment uses. The
    /// WARNs must still fire so this is not a silent pass.
    #[test]
    fn check_self_test_schema_invalid_sample_not_armed_is_policy_satisfied()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        write_policy(dir)?;
        write_valid_changie(dir)?;
        write_sample(dir, "bad.yaml", SCHEMA_INVALID_SAMPLE)?;
        let (outcome, report) = self_test_inner(dir, "HEAD")?;
        let rendered = report.lines.join("\n");
        assert_eq!(
            outcome,
            CheckOutcome::PolicySatisfied,
            "NotArmed self-test sample defects stay PolicySatisfied; got \
             {outcome:?}:\n{rendered}"
        );
        assert!(
            rendered.contains("bad.yaml"),
            "NotArmed must still report the sample as WARN; got:\n{rendered}"
        );
        Ok(())
    }

    /// Missing `.changes/samples` is absence, not a sample defect: WARN and
    /// `PolicySatisfied` even under an armed policy.
    #[test]
    fn check_self_test_missing_samples_directory_stays_policy_satisfied_when_armed()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        let sha = seed_git_head(dir)?;
        write_policy_with_clocks(dir, "advisory", Some(&sha), None)?;
        write_valid_changie(dir)?;
        let (outcome, report) = self_test_inner(dir, "HEAD")?;
        let rendered = report.lines.join("\n");
        assert_eq!(
            outcome,
            CheckOutcome::PolicySatisfied,
            "a missing samples directory must not escalate; got {outcome:?}:\n{rendered}"
        );
        assert!(
            rendered.contains("no samples directory"),
            "missing samples directory must be a WARN; got:\n{rendered}"
        );
        Ok(())
    }

    #[test]
    fn check_self_test_empty_samples_directory_stays_policy_satisfied_when_armed()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        let sha = seed_git_head(dir)?;
        write_policy_with_clocks(dir, "advisory", Some(&sha), None)?;
        write_valid_changie(dir)?;
        std::fs::create_dir_all(dir.join(SAMPLES_DIR)).map_err(|e| e.to_string())?;
        let (outcome, report) = self_test_inner(dir, "HEAD")?;
        let rendered = report.lines.join("\n");
        assert_eq!(
            outcome,
            CheckOutcome::PolicySatisfied,
            "an empty samples directory is absence, not a defect; got \
             {outcome:?}:\n{rendered}"
        );
        assert!(
            rendered.contains("no sample fragments found"),
            "empty samples directory must be a WARN; got:\n{rendered}"
        );
        Ok(())
    }

    /// Non-yaml files in the samples directory are not fragments: same
    /// absence WARN as an empty directory, not a finding about those files.
    #[test]
    fn check_self_test_non_yaml_only_samples_dir_stays_policy_satisfied()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        let sha = seed_git_head(dir)?;
        write_policy_with_clocks(dir, "advisory", Some(&sha), None)?;
        write_valid_changie(dir)?;
        let samples = dir.join(SAMPLES_DIR);
        std::fs::create_dir_all(&samples).map_err(|e| e.to_string())?;
        std::fs::write(samples.join("README.md"), "not a fragment").map_err(|e| e.to_string())?;
        let (outcome, report) = self_test_inner(dir, "HEAD")?;
        let rendered = report.lines.join("\n");
        assert_eq!(
            outcome,
            CheckOutcome::PolicySatisfied,
            "non-yaml files must not count as sample findings; got {outcome:?}:\n{rendered}"
        );
        assert!(
            rendered.contains("no sample fragments found"),
            "non-yaml-only samples dir must report absence; got:\n{rendered}"
        );
        Ok(())
    }

    /// Quiet-direction control: a schema-valid sample under an armed policy
    /// stays `PolicySatisfied`. Without this, an implementation that always
    /// returns `AdvisoryFinding` from `--self-test` would still pass the
    /// invalid-sample discriminator.
    #[test]
    fn check_self_test_valid_sample_is_policy_satisfied_when_armed()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        let sha = seed_git_head(dir)?;
        write_policy_with_clocks(dir, "advisory", Some(&sha), None)?;
        write_valid_changie(dir)?;
        write_sample(dir, "good.yaml", VALID_SAMPLE)?;
        let (outcome, report) = self_test_inner(dir, "HEAD")?;
        let rendered = report.lines.join("\n");
        assert_eq!(
            outcome,
            CheckOutcome::PolicySatisfied,
            "a schema-valid sample must not escalate; got {outcome:?}:\n{rendered}"
        );
        assert!(
            rendered.contains("good.yaml") && rendered.contains("schema-valid"),
            "valid sample must be reported OK; got:\n{rendered}"
        );
        Ok(())
    }

    #[test]
    fn check_self_test_unparseable_sample_during_soak_is_advisory_finding()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        let sha = seed_git_head(dir)?;
        write_policy_with_clocks(dir, "advisory", Some(&sha), None)?;
        write_valid_changie(dir)?;
        write_sample(dir, "broken.yaml", ": this is not a fragment\n")?;
        let (outcome, report) = self_test_inner(dir, "HEAD")?;
        let rendered = report.lines.join("\n");
        assert_eq!(
            outcome,
            CheckOutcome::AdvisoryFinding,
            "unparseable --self-test sample during soak must escalate like a \
             schema finding; got {outcome:?}:\n{rendered}"
        );
        assert!(
            rendered.contains("broken.yaml") && rendered.to_ascii_lowercase().contains("parse"),
            "the report must name the unparseable sample; got:\n{rendered}"
        );
        Ok(())
    }

    /// A directory named `*.yaml` exists and fails to read — the portable
    /// unreadable-path trick used by the fragment tests (#13484 round 4).
    #[test]
    fn check_self_test_unreadable_sample_during_soak_is_advisory_finding()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        let sha = seed_git_head(dir)?;
        write_policy_with_clocks(dir, "advisory", Some(&sha), None)?;
        write_valid_changie(dir)?;
        let unreadable = dir.join(SAMPLES_DIR).join("unreadable.yaml");
        std::fs::create_dir_all(&unreadable).map_err(|e| e.to_string())?;
        let (outcome, report) = self_test_inner(dir, "HEAD")?;
        let rendered = report.lines.join("\n");
        assert_eq!(
            outcome,
            CheckOutcome::AdvisoryFinding,
            "an unreadable sample is a finding, not absence; got {outcome:?}:\n{rendered}"
        );
        assert!(
            rendered.contains("could not read sample") && rendered.contains("unreadable.yaml"),
            "the report must name the unreadable sample; got:\n{rendered}"
        );
        Ok(())
    }

    /// One valid sample cannot wash out an invalid sibling: findings are
    /// present, so the armed soak still escalates.
    #[test]
    fn check_self_test_valid_plus_invalid_sample_escalates() -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        let sha = seed_git_head(dir)?;
        write_policy_with_clocks(dir, "advisory", Some(&sha), None)?;
        write_valid_changie(dir)?;
        write_sample(dir, "good.yaml", VALID_SAMPLE)?;
        write_sample(dir, "bad.yaml", SCHEMA_INVALID_SAMPLE)?;
        let (outcome, report) = self_test_inner(dir, "HEAD")?;
        let rendered = report.lines.join("\n");
        assert_eq!(
            outcome,
            CheckOutcome::AdvisoryFinding,
            "a valid sibling must not flatten invalid sample findings; got \
             {outcome:?}:\n{rendered}"
        );
        assert!(
            rendered.contains("good.yaml") && rendered.contains("bad.yaml"),
            "both samples must appear in the report; got:\n{rendered}"
        );
        Ok(())
    }

    /// Default `--base origin/main` must take the same unresolvable-ancestry
    /// NotArmed path Fragment uses. A self-test that internally substituted
    /// `HEAD` would escalate this fixture; Fragment would not.
    #[test]
    fn check_self_test_unresolvable_default_base_does_not_escalate()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        let sha = seed_git_head(dir)?;
        write_policy_with_clocks(dir, "advisory", Some(&sha), None)?;
        write_valid_changie(dir)?;
        write_sample(dir, "bad.yaml", SCHEMA_INVALID_SAMPLE)?;
        let (outcome, report) = check_inner(None, None, None, true, Some(dir.to_path_buf()))
            .map_err(|e| e.to_string())?;
        let rendered = report.lines.join("\n");
        assert_eq!(
            outcome,
            CheckOutcome::PolicySatisfied,
            "default --base origin/main must NotArm when that ref is unresolvable, \
             same as Fragment; got {outcome:?}:\n{rendered}"
        );
        assert!(
            rendered.contains("bad.yaml"),
            "the sample defect must still be WARNed; got:\n{rendered}"
        );
        Ok(())
    }

    /// A path that exists at `.changes/samples` but is not a directory is not
    /// "missing": `read_dir` fails with something other than `NotFound`, and
    /// that must be an instrument failure (exit 2), not the missing-directory
    /// WARN that would flatten to `PolicySatisfied` on origin/main.
    #[test]
    fn check_self_test_samples_path_that_is_not_a_directory_is_instrument_failure()
    -> std::result::Result<(), String> {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir = tmp.path();
        let sha = seed_git_head(dir)?;
        write_policy_with_clocks(dir, "advisory", Some(&sha), None)?;
        write_valid_changie(dir)?;
        std::fs::create_dir_all(dir.join(".changes")).map_err(|e| e.to_string())?;
        std::fs::write(dir.join(SAMPLES_DIR), "not a directory").map_err(|e| e.to_string())?;
        let result =
            check_inner(Some("HEAD".to_string()), None, None, true, Some(dir.to_path_buf()));
        let err = match result {
            Ok((outcome, report)) => {
                return Err(format!(
                    "a samples path that exists but is not a directory must be an \
                     instrument failure, not {outcome:?}:\n{}",
                    report.lines.join("\n")
                ));
            }
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("samples"),
            "instrument failure must name the samples path; got {err}"
        );
        Ok(())
    }

    fn run_git(dir: &Path, args: &[&str]) -> std::result::Result<(), String> {
        let status = xtask::git_environment::isolate(Command::new("git"))
            .current_dir(dir)
            .args(args)
            .status()
            .map_err(|e| format!("failed to spawn git {args:?}: {e}"))?;
        if !status.success() {
            return Err(format!("git {args:?} failed with status {status:?}"));
        }
        Ok(())
    }

    fn run_git_output(dir: &Path, args: &[&str]) -> std::result::Result<String, String> {
        let out = xtask::git_environment::isolate(Command::new("git"))
            .current_dir(dir)
            .args(args)
            .output()
            .map_err(|e| format!("failed to spawn git {args:?}: {e}"))?;
        if !out.status.success() {
            return Err(format!("git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr)));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}
