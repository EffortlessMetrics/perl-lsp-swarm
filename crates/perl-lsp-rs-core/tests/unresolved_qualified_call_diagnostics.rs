//! `Foo::bar()` with no `sub bar` (PL305): reported only when this file shows
//! all of package `Foo`, and as a warning, because Perl compiles the call.

use perl_lsp_rs_core::providers::diagnostics::{DiagnosticSeverity, DiagnosticsProvider};
use perl_parser_core::Parser;
use perl_tdd_support::must;
use std::path::Path;
use std::sync::Arc;

fn unresolved_calls(path: Option<&str>, code: &str) -> Vec<DiagnosticSeverity> {
    let mut parser = Parser::new(code);
    let ast = Arc::new(must(parser.parse()));
    DiagnosticsProvider::new()
        .get_diagnostics_with_path(&ast, parser.errors(), code, None, &[], path.map(Path::new))
        .into_iter()
        .filter(|diagnostic| diagnostic.code.as_deref() == Some("PL305"))
        .map(|diagnostic| diagnostic.severity)
        .collect()
}

const WRITER: &str = "package Img;\nuse strict;\nuse warnings;\n\
                      sub do_write { return Img::elsewhere() }\n1;\n";

#[test]
fn a_file_that_adds_subs_to_another_files_package_is_not_judged() {
    for path in ["/p/lib/Img/Writer.pl", "/p/lib/Img/Extra.pm", "/p/lib/NotImg.pm"] {
        assert_eq!(unresolved_calls(Some(path), WRITER), [], "{path}");
    }
}

#[test]
fn a_misspelled_sub_in_a_whole_package_is_a_warning() {
    let warning = [DiagnosticSeverity::Warning];
    assert_eq!(unresolved_calls(Some("/p/lib/Img.pm"), WRITER), warning);
    assert_eq!(unresolved_calls(None, WRITER), warning);

    let script = "use strict;\nuse warnings;\npackage Foo;\nsub bar { 1 }\n\
                  package main;\nprint Foo::baz();\n";
    assert_eq!(unresolved_calls(Some("/p/bin/run.pl"), script), warning);

    let nested = "package Img::Raw;\nuse strict;\nuse warnings;\nsub load { 1 }\n\
                  package Img::Raw::Helper;\nsub help { 1 }\n\
                  package Img::Raw;\nsub run { return Img::Raw::Helper::hepl() }\n1;\n";
    assert_eq!(unresolved_calls(Some("/p/lib/Img/Raw.pm"), nested), warning);
}
