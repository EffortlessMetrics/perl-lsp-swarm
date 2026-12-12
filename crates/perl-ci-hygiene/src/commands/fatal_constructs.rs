use color_eyre::eyre::Result;
use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;

use crate::test_scope::{cfg_test_spans, line_is_test_scope};
use crate::{GREEN, NC, RED, YELLOW, display_path, path_has_component, read_lines, walk_entries};

static ABORT_RE: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"std::process::abort\s*\("));
static EXIT_RE: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"std::process::exit\s*\("));

pub(crate) fn forbid_fatal_constructs(repo_root: &Path, verbose: bool) -> Result<i32> {
    let abort_re = compiled_regex(&ABORT_RE, "std::process::abort")?;
    let exit_re = compiled_regex(&EXIT_RE, "std::process::exit")?;

    let mut aborts = Vec::new();
    let mut exits = Vec::new();

    let crates_root = repo_root.join("crates");
    for entry in walk_entries(&crates_root) {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let rel = display_path(repo_root, path);
        if is_fatal_excluded(path, repo_root) {
            continue;
        }
        let lines = read_lines(path)?;
        let spans = cfg_test_spans(&lines);
        for (line_no, line) in lines.iter().enumerate() {
            let number = line_no + 1;
            if line_is_test_scope(&spans, number) {
                continue;
            }
            if abort_re.is_match(line) {
                aborts.push(format!("{rel}:{number}:{line}"));
            }
            if exit_re.is_match(line) && !is_allowlisted_exit_hit(path) {
                exits.push(format!("{rel}:{number}:{line}"));
            }
        }
    }

    report_abort_hits(&aborts);
    let exit_violations = exits;
    report_exit_hits(&exit_violations);

    if (!aborts.is_empty()) || !exit_violations.is_empty() {
        return Ok(1);
    }

    if verbose {
        report_success();
    }
    Ok(0)
}

fn compiled_regex(
    regex: &'static LazyLock<Result<Regex, regex::Error>>,
    label: &str,
) -> Result<&'static Regex> {
    regex.as_ref().map_err(|err| color_eyre::eyre::eyre!("failed to compile {label} regex: {err}"))
}

fn report_abort_hits(aborts: &[String]) {
    if aborts.is_empty() {
        return;
    }

    println!("{RED}ERROR: std::process::abort() found in production code{NC}");
    println!();
    println!("abort() is never allowed - it terminates without unwinding.");
    println!("==================================================");
    for hit in aborts {
        println!("{hit}");
    }
    println!("==================================================");
    println!();
    println!("To fix: return an error and let the caller handle it.");
    println!();
}

fn report_exit_hits(exit_violations: &[String]) {
    if exit_violations.is_empty() {
        return;
    }

    println!("{RED}ERROR: std::process::exit() found outside allowlist{NC}");
    println!();
    println!("exit() is only allowed in:");
    println!("  - bin/ directories (CLI entry points)");
    println!("  - crates/perl-core-test-runner/src/main.rs (exact binary root)");
    println!("  - lifecycle.rs (LSP exit handler)");
    println!("==================================================");
    for hit in exit_violations {
        println!("{hit}");
    }
    println!("==================================================");
    println!();
    println!("To fix: return an error, use Result<(), E>, or move to an allowlisted path.");
    println!();
}

fn report_success() {
    println!("{GREEN}OK: No forbidden fatal constructs in production code{NC}");
    println!();
    println!("{YELLOW}Policy summary:{NC}");
    println!("  - abort(): NEVER allowed (banned everywhere)");
    println!(
        "  - exit():  allowed in bin/, crates/perl-core-test-runner/src/main.rs, and lifecycle.rs only"
    );
    println!();
    println!("{YELLOW}Note: panic!/unwrap!/expect! are enforced by Clippy deny lints:{NC}");
    println!("  - clippy::panic, clippy::unwrap_used, clippy::expect_used");
    println!("  - See [workspace.lints.clippy] in Cargo.toml");
}

fn is_fatal_excluded(path: &Path, repo_root: &Path) -> bool {
    let rel = path.strip_prefix(repo_root).unwrap_or(path).to_path_buf();
    let rel_string = format!("/{}", normalize_path_for_match(&rel.display().to_string()));

    if rel_string.contains("/tests/") {
        return true;
    }
    if rel_string.contains("/benches/") {
        return true;
    }
    if path.file_name().is_some_and(|name| name == "build.rs") {
        return true;
    }
    if path.file_name().is_some_and(|name| {
        name.to_string_lossy().ends_with("_test.rs")
            || name.to_string_lossy().ends_with("_tests.rs")
    }) {
        return true;
    }
    for excluded in ["tree-sitter-perl-c", "perl-tdd-support", "perl-ci-hygiene"] {
        if rel_string.contains(&format!("/{excluded}/")) {
            return true;
        }
    }

    path_has_component(path, "tests")
        || path_has_component(path, "benches")
        || path_has_component(path, "build.rs")
        || path_has_component(path, "examples")
}

fn normalize_path_for_match(value: &str) -> String {
    value.replace('\\', "/")
}

fn is_allowlisted_exit_hit(path: &Path) -> bool {
    path_has_component(path, "bin")
        || path.file_name().is_some_and(|name| name == "lifecycle.rs")
        || is_binary_root_main(path)
}

/// The sole allowlisted binary root: `crates/perl-core-test-runner/src/main.rs`.
/// Component-exact trailing match, never a substring match, so any other
/// crate's `src/main.rs`, `src/sub/main.rs`, `srcx/main.rs`,
/// `src/main_helper.rs`, and a crate-root `main.rs` stay violations while
/// `src/bin/main.rs` is already covered by the `bin` rule.
fn is_binary_root_main(path: &Path) -> bool {
    use std::path::Component;
    let suffix = ["crates", "perl-core-test-runner", "src", "main.rs"];
    let components: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    components.len() >= suffix.len()
        && components[components.len() - suffix.len()..]
            == suffix.iter().map(|s| (*s).to_string()).collect::<Vec<_>>()[..]
}

#[cfg(test)]
mod tests {
    use super::{is_allowlisted_exit_hit, normalize_path_for_match};
    use std::path::Path;

    #[test]
    fn normalize_path_for_match_converts_backslashes() {
        assert_eq!(
            normalize_path_for_match(r"crates\perl-ci-hygiene\src\main.rs"),
            "crates/perl-ci-hygiene/src/main.rs"
        );
    }

    #[test]
    fn allowlisted_exit_hit_matches_windows_and_unix_paths() {
        assert!(is_allowlisted_exit_hit(Path::new(r"crates\perl-parser\src\bin\perl-parse.rs")));
        assert!(is_allowlisted_exit_hit(Path::new(
            "crates/perl-lsp-rs/src/runtime/dispatch/lifecycle.rs"
        )));
        assert!(!is_allowlisted_exit_hit(Path::new("crates/example/src/binary/helper.rs")));
        assert!(!is_allowlisted_exit_hit(Path::new("crates/example/src/binutils.rs")));
        assert!(!is_allowlisted_exit_hit(Path::new("crates/example/src/notlifecycle.rs")));
    }

    #[test]
    fn allowlisted_exit_hit_matches_binary_root_main_only() {
        // Positives: the exact allowlisted binary root, on either separator,
        // and the already-allowlisted src/bin/main.rs shape.
        assert!(is_allowlisted_exit_hit(Path::new("crates/perl-core-test-runner/src/main.rs")));
        assert!(is_allowlisted_exit_hit(Path::new(r"crates\perl-core-test-runner\src\main.rs")));
        assert!(is_allowlisted_exit_hit(Path::new("crates/example/src/bin/main.rs")));
        // Negatives: only that one exact path is allowlisted, not any
        // crate's src/main.rs and not a substring/component look-alike.
        assert!(!is_allowlisted_exit_hit(Path::new("crates/example/src/main.rs")));
        assert!(!is_allowlisted_exit_hit(Path::new("crates/perl-dap/src/main.rs")));
        assert!(!is_allowlisted_exit_hit(Path::new("crates/perllsp/src/main.rs")));
        assert!(!is_allowlisted_exit_hit(Path::new(r"crates\perl-ci-hygiene\src\main.rs")));
        assert!(!is_allowlisted_exit_hit(Path::new("crates/perl-core-test-runner/src/lib.rs")));
        assert!(!is_allowlisted_exit_hit(Path::new("crates/example/src/sub/main.rs")));
        assert!(!is_allowlisted_exit_hit(Path::new("crates/example/srcx/main.rs")));
        assert!(!is_allowlisted_exit_hit(Path::new("crates/example/src/main_helper.rs")));
        assert!(!is_allowlisted_exit_hit(Path::new("crates/example/main.rs")));
    }
}
