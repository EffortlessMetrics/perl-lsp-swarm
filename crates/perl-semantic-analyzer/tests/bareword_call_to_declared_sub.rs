#![deny(clippy::map_err_ignore)]
//! #19641 — a bareword call to a **declared** subroutine is not a
//! strict-subs bareword.
//!
//! Oracle: perl 5.38+ accepts `sub myConst () {0.1234}` followed by
//! `my $value = myConst;` under `use strict`. The call without parentheses
//! resolves to the declared sub, so `UnquotedBareword` (PL109) must not
//! fire for it. A name with **no** declaration behind it in the resolving
//! package is still the strict-subs error and must still be reported.
//!
//! The lookup is package-qualified: a same-named sub declared in a
//! different package of the same file must not suppress the diagnostic
//! at the call site (#4892).

use perl_semantic_analyzer::Parser;
use perl_semantic_analyzer::analysis::scope_analyzer::{IssueKind, ScopeAnalyzer, ScopeIssue};
use perl_semantic_analyzer::pragma_tracker::PragmaTracker;
use perl_tdd_support::must;

fn scope_issues_strict(code: &str) -> Vec<ScopeIssue> {
    let mut parser = Parser::new(code);
    let ast = must(parser.parse());
    let pragma_map = PragmaTracker::build(&ast);
    ScopeAnalyzer::new().analyze(&ast, code, &pragma_map)
}

fn unquoted_names(issues: &[ScopeIssue]) -> Vec<&str> {
    issues
        .iter()
        .filter(|issue| issue.kind == IssueKind::UnquotedBareword)
        .map(|issue| issue.variable_name.as_str())
        .collect()
}

fn has_unquoted(issues: &[ScopeIssue], name: &str) -> bool {
    issues
        .iter()
        .any(|issue| issue.kind == IssueKind::UnquotedBareword && issue.variable_name == name)
}

#[test]
fn bareword_call_to_declared_sub_is_not_a_strict_subs_bareword() {
    let code = "use strict;\nsub myConst () {0.1234}\nmy $value = myConst;\n";
    let issues = scope_issues_strict(code);
    assert!(
        !has_unquoted(&issues, "myConst"),
        "a bareword call to a declared sub must not be flagged PL109; got: {:?}",
        unquoted_names(&issues)
    );
}

#[test]
fn parenthesized_call_to_declared_sub_is_also_not_flagged() {
    let code = "use strict;\nsub myConst () {0.1234}\nmy $value = myConst();\n";
    let issues = scope_issues_strict(code);
    assert!(
        !has_unquoted(&issues, "myConst"),
        "a parenthesized call to a declared sub must not be flagged PL109; got: {:?}",
        unquoted_names(&issues)
    );
}

#[test]
fn undeclared_bareword_is_still_flagged() {
    // The negative control. Without this, the fix above could be satisfied
    // by suppressing every bareword, which would silently drop real
    // strict-subs diagnostics.
    let code = "use strict;\nmy $value = notDeclaredAnywhere;\n";
    let issues = scope_issues_strict(code);
    assert!(
        has_unquoted(&issues, "notDeclaredAnywhere"),
        "an undeclared bareword must still be flagged PL109; got: {:?}",
        unquoted_names(&issues)
    );
}

#[test]
fn same_named_sub_in_another_package_does_not_suppress_the_diagnostic() {
    // `package Other; sub myConst {}` must not make `myConst` legal in
    // `package main` — the call resolves against the *calling* package.
    // This is the #4892 package-qualification rule.
    let code = "use strict;\npackage Other;\nsub myConst () {0.1234}\npackage main;\nmy $value = myConst;\n";
    let issues = scope_issues_strict(code);
    assert!(
        has_unquoted(&issues, "myConst"),
        "a sub declared in another package must not suppress the PL109 diagnostic at the call site; got: {:?}",
        unquoted_names(&issues)
    );
}

#[test]
fn declared_sub_in_the_calling_package_suppresses_the_diagnostic() {
    // The companion to the previous test: qualification must be *by
    // resolving package*, so a same-package declaration does suppress.
    let code = "use strict;\npackage main;\nsub myConst () {0.1234}\nmy $value = myConst;\n";
    let issues = scope_issues_strict(code);
    assert!(
        !has_unquoted(&issues, "myConst"),
        "a sub declared in the calling package must suppress the PL109 diagnostic; got: {:?}",
        unquoted_names(&issues)
    );
}
