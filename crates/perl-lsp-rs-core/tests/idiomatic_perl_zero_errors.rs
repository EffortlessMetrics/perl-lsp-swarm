//! Regression gate for #19811: Perl that `perl -c` accepts must not be reported
//! at ERROR severity.
//!
//! Every file in `tests/fixtures/idiomatic_perl/` goes through the real parser
//! and the provider the editor publishes from. Warnings and hints are out of
//! scope here; only ERROR rows, the ones that say "this code is broken", fail.
//!
//! Files that still trip a known defect are listed in [`EXPECTED_FAILURES`].
//! Entries match exactly: a fix that clears a row fails the test until the row,
//! or the whole entry once the file is clean, is deleted. See the README next to the corpus.

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use perl_lsp_rs_core::providers::diagnostics::{DiagnosticSeverity, DiagnosticsProvider};
use perl_parser_core::parse_source_with_regex_analysis;

type TestResult = Result<(), Box<dyn Error>>;

/// A corpus file that is still reported as broken because of a known defect.
struct ExpectedFailure {
    file: &'static str,
    /// Open issue that tracks the defect.
    issue: u32,
    /// Every false ERROR row in the file, as `code:line` in source order. The match is
    /// exact, so neither a new row nor a fixed one goes unnoticed.
    rows: &'static [&'static str],
}

const EXPECTED_FAILURES: &[ExpectedFailure] = &[
    ExpectedFailure { file: "bareword_filehandle.pl", issue: 19811, rows: &["PL109:4", "PL109:7"] },
    ExpectedFailure { file: "config_hash.pl", issue: 19811, rows: &["PL103:7", "PL103:8"] },
    ExpectedFailure {
        file: "declared_sub_bareword.pl",
        issue: 19641,
        rows: &["PL109:6", "PL109:8"],
    },
    ExpectedFailure {
        file: "directory_handle.pl",
        issue: 19811,
        rows: &["PL109:7", "PL109:8", "PL109:9"],
    },
    ExpectedFailure { file: "element_and_slice_access.pl", issue: 19811, rows: &["PL103:6"] },
    ExpectedFailure {
        file: "env_element.pl",
        issue: 19811,
        rows: &["PL103:4", "PL103:6", "PL103:6"],
    },
    ExpectedFailure {
        file: "fcntl_default_exports.pl",
        issue: 19811,
        rows: &["PL109:6", "PL109:7", "PL109:8"],
    },
    ExpectedFailure {
        file: "fcntl_flock.pl",
        issue: 19811,
        rows: &["PL109:7", "PL109:7", "PL109:9"],
    },
    ExpectedFailure { file: "file_tests_and_stat.pl", issue: 19811, rows: &["PL109:9"] },
    ExpectedFailure { file: "implicit_topic.pl", issue: 19811, rows: &["PL109:6", "PL109:7"] },
    ExpectedFailure {
        file: "inc_lookup.pl",
        issue: 19811,
        rows: &["PL103:4", "PL103:5", "PL103:7"],
    },
    ExpectedFailure { file: "posix_functions.pl", issue: 19811, rows: &["PL109:8"] },
    ExpectedFailure { file: "print_to_chosen_handle.pl", issue: 19818, rows: &["PL001:7"] },
    ExpectedFailure { file: "process_globals.pl", issue: 19811, rows: &["PL103:6", "PL103:7"] },
    ExpectedFailure { file: "program_arguments.pl", issue: 19811, rows: &["PL103:6"] },
    ExpectedFailure {
        file: "read_stdin.pl",
        issue: 19811,
        rows: &["PL109:4", "PL109:8", "PL109:10"],
    },
    ExpectedFailure {
        file: "signal_handlers.pl",
        issue: 19811,
        rows: &["PL103:5", "PL103:6", "PL105:8"],
    },
    ExpectedFailure {
        file: "standard_handles.pl",
        issue: 19811,
        rows: &["PL109:4", "PL109:5", "PL109:7"],
    },
];

fn corpus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/idiomatic_perl")
}

/// One ERROR-severity diagnostic.
struct ErrorRow {
    /// `code:line`, the identity used in [`ExpectedFailure::rows`].
    key: String,
    message: String,
}

/// ERROR-severity rows for `source`, in source order.
fn error_rows(source: &str, path: &Path) -> Vec<ErrorRow> {
    let (output, regex_analysis) = parse_source_with_regex_analysis(source).into_parts();
    let ast = Arc::new(output.ast);
    // The corpus is about code, not installation: treat every module as found.
    let every_module_resolves = |_: &str, _: usize| true;
    let mut errors = DiagnosticsProvider::new()
        .with_regex_analysis(Arc::new(regex_analysis))
        .get_diagnostics_with_path(
            &ast,
            &output.diagnostics,
            source,
            Some(&every_module_resolves),
            &[],
            Some(path),
        );
    errors.retain(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error);
    errors.sort_by(|a, b| (a.range.0, &a.code).cmp(&(b.range.0, &b.code)));
    errors
        .into_iter()
        .map(|diagnostic| {
            let before = source.bytes().take(diagnostic.range.0);
            let line = before.filter(|byte| *byte == b'\n').count() + 1;
            let code = diagnostic.code.as_deref().unwrap_or("(no code)");
            ErrorRow { key: format!("{code}:{line}"), message: diagnostic.message }
        })
        .collect()
}

#[test]
fn idiomatic_perl_has_no_error_diagnostics() -> TestResult {
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();

    for entry in fs::read_dir(corpus_dir())? {
        let path = entry?.path();
        if !path.extension().is_some_and(|ext| ext == "pl" || ext == "pm") {
            continue;
        }
        let file =
            path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let rows = error_rows(&fs::read_to_string(&path)?, &path);
        let shown: Vec<String> =
            rows.iter().map(|row| format!("{} {}", row.key, row.message)).collect();
        let shown = shown.join("; ");
        let keys: Vec<&str> = rows.iter().map(|row| row.key.as_str()).collect();

        match EXPECTED_FAILURES.iter().find(|known| known.file == file) {
            Some(known) if rows.is_empty() => problems.push(format!(
                "{file}: now clean. Delete its EXPECTED_FAILURES entry (#{}).",
                known.issue
            )),
            Some(known) if keys != known.rows => problems.push(format!(
                "{file}: false ERROR rows changed (#{}). Expected {:?}, got {keys:?}: {shown}",
                known.issue, known.rows
            )),
            None if !rows.is_empty() => {
                problems.push(format!("{file}: false ERROR rows: {shown}"));
            }
            _ => {}
        }
        seen.insert(file);
    }

    for known in EXPECTED_FAILURES {
        if !seen.contains(known.file) {
            problems.push(format!("{}: EXPECTED_FAILURES entry has no corpus file", known.file));
        }
    }
    assert!(!seen.is_empty(), "no corpus files found in {}", corpus_dir().display());

    problems.sort();
    assert!(
        problems.is_empty(),
        "valid Perl must not be reported as broken:\n{}",
        problems.join("\n")
    );
    Ok(())
}

/// Control: the gate means nothing if this pipeline never reports an ERROR.
#[test]
fn broken_perl_still_has_error_diagnostics() {
    let keys = |source: &str| -> Vec<String> {
        error_rows(source, Path::new("control.pl")).into_iter().map(|row| row.key).collect()
    };

    assert_eq!(keys("use strict;\nuse warnings;\nprint $undeclared;\n"), ["PL103:3"]);
    assert_eq!(keys("use strict;\nuse warnings;\nmy $x = nonsense;\n"), ["PL109:3"]);
    assert!(!keys("my $x = ;\n").is_empty(), "syntax error must be reported");
    // Needs the parser-retained regex table, as the server passes it.
    assert!(!keys("my $x = 'a' =~ m/a/k;\n").is_empty(), "bad regex modifier must be reported");
}
