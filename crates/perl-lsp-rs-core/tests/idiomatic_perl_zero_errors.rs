//! Regression gate for #19811: Perl that `perl -c` accepts must not be reported
//! at ERROR severity.
//!
//! Every file in `tests/fixtures/idiomatic_perl/` goes through the real parser
//! and the provider the editor publishes from. Warnings and hints are out of
//! scope here; only ERROR rows, the ones that say "this code is broken", fail.
//!
//! Files that still trip a known defect are listed in [`EXPECTED_FAILURES`].
//! The list only shrinks: an entry whose file has become clean fails the test
//! until the entry is deleted. See the README next to the corpus.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use perl_lsp_rs_core::providers::diagnostics::{DiagnosticSeverity, DiagnosticsProvider};
use perl_parser::Parser;

type TestResult = Result<(), Box<dyn Error>>;

/// A corpus file that is still reported as broken because of a known defect.
struct ExpectedFailure {
    file: &'static str,
    /// Open issue that tracks the defect.
    issue: u32,
    /// ERROR codes the defect produces. Any other ERROR code is a regression.
    codes: &'static [&'static str],
}

const EXPECTED_FAILURES: &[ExpectedFailure] = &[
    ExpectedFailure { file: "bareword_filehandle.pl", issue: 19811, codes: &["PL109"] },
    ExpectedFailure { file: "config_hash.pl", issue: 19811, codes: &["PL103"] },
    ExpectedFailure { file: "declared_sub_bareword.pl", issue: 19641, codes: &["PL109"] },
    ExpectedFailure { file: "directory_handle.pl", issue: 19811, codes: &["PL109"] },
    ExpectedFailure { file: "element_and_slice_access.pl", issue: 19811, codes: &["PL103"] },
    ExpectedFailure { file: "env_element.pl", issue: 19811, codes: &["PL103"] },
    ExpectedFailure { file: "fcntl_default_exports.pl", issue: 19811, codes: &["PL109"] },
    ExpectedFailure { file: "fcntl_flock.pl", issue: 19811, codes: &["PL109"] },
    ExpectedFailure { file: "file_tests_and_stat.pl", issue: 19811, codes: &["PL109"] },
    ExpectedFailure { file: "implicit_topic.pl", issue: 19811, codes: &["PL109"] },
    ExpectedFailure { file: "inc_lookup.pl", issue: 19811, codes: &["PL103"] },
    ExpectedFailure { file: "posix_functions.pl", issue: 19811, codes: &["PL109"] },
    ExpectedFailure { file: "process_globals.pl", issue: 19811, codes: &["PL103"] },
    ExpectedFailure { file: "program_arguments.pl", issue: 19811, codes: &["PL103"] },
    ExpectedFailure { file: "read_stdin.pl", issue: 19811, codes: &["PL109"] },
    ExpectedFailure { file: "signal_handlers.pl", issue: 19811, codes: &["PL103", "PL105"] },
    ExpectedFailure { file: "standard_handles.pl", issue: 19811, codes: &["PL103", "PL109"] },
];

fn corpus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/idiomatic_perl")
}

/// ERROR-severity rows for `source`, as code -> rendered `line: message` rows.
fn error_rows(source: &str, path: &Path) -> BTreeMap<String, Vec<String>> {
    let output = Parser::new(source).parse_with_recovery();
    let ast = Arc::new(output.ast);
    // The corpus is about code, not installation: treat every module as found.
    let every_module_resolves = |_: &str, _: usize| true;
    let mut rows: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for diagnostic in DiagnosticsProvider::new().get_diagnostics_with_path(
        &ast,
        &output.diagnostics,
        source,
        Some(&every_module_resolves),
        &[],
        Some(path),
    ) {
        if diagnostic.severity == DiagnosticSeverity::Error {
            let line =
                source.bytes().take(diagnostic.range.0).filter(|byte| *byte == b'\n').count() + 1;
            rows.entry(diagnostic.code.unwrap_or_else(|| "(no code)".to_string()))
                .or_default()
                .push(format!("line {line}: {}", diagnostic.message));
        }
    }
    rows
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
        let known = EXPECTED_FAILURES.iter().find(|known| known.file == file);

        if let Some(known) = known
            && rows.is_empty()
        {
            problems.push(format!(
                "{file}: now clean. Delete its EXPECTED_FAILURES entry (#{}).",
                known.issue
            ));
        }
        for (code, messages) in &rows {
            if !known.is_some_and(|known| known.codes.contains(&code.as_str())) {
                problems.push(format!("{file}: false {code}: {}", messages.join("; ")));
            }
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
    let path = Path::new("control.pl");

    let undeclared = error_rows("use strict;\nuse warnings;\nprint $undeclared;\n", path);
    assert!(undeclared.contains_key("PL103"), "undeclared variable: {undeclared:?}");

    let bareword = error_rows("use strict;\nuse warnings;\nmy $x = nonsense;\n", path);
    assert!(bareword.contains_key("PL109"), "strict-subs bareword: {bareword:?}");

    let syntax = error_rows("my $x = ;\n", path);
    assert!(!syntax.is_empty(), "syntax error must be reported");
}
