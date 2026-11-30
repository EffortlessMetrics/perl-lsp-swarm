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
use perl_tdd_support::{must, must_some_with};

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

// Visibility controls for the review of #19646. Independently checked with
// Perl 5.40.1 on Linux using `perl -c`; lexical-sub fixtures explicitly enable
// `lexical_subs`. A declaration is known only after its source position, `my`
// subs stay lexical, and ordinary/`our` subs remain package declarations even
// when their containing runtime block does not execute.
fn assert_unquoted_f_calls(code: &str, expected_statements: &[&str]) {
    let issues = scope_issues_strict(code);
    let actual: Vec<_> = issues
        .iter()
        .filter(|issue| issue.kind == IssueKind::UnquotedBareword)
        .map(|issue| (issue.variable_name.as_str(), issue.range))
        .collect();
    let expected: Vec<_> = expected_statements
        .iter()
        .map(|statement| {
            let statement_start =
                must_some_with(code.find(statement), "expected call statement exists in fixture");
            let call_start = statement_start
                + must_some_with(statement.rfind("f;"), "expected statement ends in bareword f");
            ("f", (call_start, call_start + 1))
        })
        .collect();
    assert_eq!(actual, expected, "wrong strict-subs call sites in:\n{code}");
}

#[test]
fn declaration_suppresses_only_the_call_after_its_source_position() {
    let code = r#"use strict;
my $before = f;
sub f () { 1 }
my $after = f;
"#;
    assert_unquoted_f_calls(code, &["my $before = f;"]);
}

#[test]
fn lexical_sub_is_visible_inside_but_not_outside_its_block() {
    let code = r#"use strict; use feature 'lexical_subs';
{ my sub f () { 1 } my $inside = f; }
my $outside = f;
"#;
    assert_unquoted_f_calls(code, &["my $outside = f;"]);
}

#[test]
fn lexical_sub_must_precede_the_call_in_its_block() {
    let code = r#"use strict; use feature 'lexical_subs';
{ my $before = f; my sub f () { 1 } my $after = f; }
"#;
    assert_unquoted_f_calls(code, &["my $before = f;"]);
}

#[test]
fn lexical_sub_does_not_escape_into_a_sibling_block() {
    let code = r#"use strict; use feature 'lexical_subs';
{ my sub f () { 1 } my $inside = f; }
{ my $sibling = f; }
"#;
    assert_unquoted_f_calls(code, &["my $sibling = f;"]);
}

#[test]
fn lexical_sub_remains_visible_across_a_package_change_in_its_scope() {
    let code = r#"use strict; use feature 'lexical_subs';
{ my sub f () { 1 } package Other; my $inside = f; }
"#;
    assert_unquoted_f_calls(code, &[]);
}

#[test]
fn ordinary_sub_remains_package_visible_after_its_block() {
    let code = r#"use strict;
{ sub f () { 1 } }
my $outside = f;
"#;
    assert_unquoted_f_calls(code, &[]);
}

#[test]
fn runtime_false_block_still_declares_its_package_sub() {
    let code = r#"use strict;
if (0) { sub f () { 1 } }
my $outside = f;
"#;
    assert_unquoted_f_calls(code, &[]);
}

#[test]
fn nested_other_package_does_not_leak_into_the_outer_call() {
    let code = r#"use strict;
{ package Other; sub f () { 1 } }
my $outside = f;
"#;
    assert_unquoted_f_calls(code, &["my $outside = f;"]);
}

#[test]
fn outer_package_is_restored_after_a_nested_package_statement() {
    let code = r#"use strict;
sub f () { 1 }
{ package Other; }
my $outside = f;
"#;
    assert_unquoted_f_calls(code, &[]);
}

#[test]
fn declaration_after_a_nested_package_statement_belongs_to_outer_package() {
    let code = r#"use strict;
{ package Other; }
sub f () { 1 }
my $main_call = f;
package Other;
my $other_call = f;
"#;
    assert_unquoted_f_calls(code, &["my $other_call = f;"]);
}

#[test]
fn explicitly_main_qualified_declaration_resolves_in_main() {
    let code = r#"use strict;
sub main::f () { 1 }
my $value = f;
"#;
    assert_unquoted_f_calls(code, &[]);
}

#[test]
fn root_qualified_declaration_resolves_in_main() {
    let code = r#"use strict;
sub ::f () { 1 }
my $value = f;
"#;
    assert_unquoted_f_calls(code, &[]);
}

#[test]
fn forward_declaration_without_a_body_is_visible_after_declaration() {
    let code = r#"use strict;
sub f;
my $value = f;
"#;
    assert_unquoted_f_calls(code, &[]);
}

#[test]
fn forward_declaration_does_not_suppress_an_earlier_call() {
    let code = r#"use strict;
my $before = f;
sub f;
my $after = f;
"#;
    assert_unquoted_f_calls(code, &["my $before = f;"]);
}

#[test]
fn our_sub_remains_package_visible_after_its_block() {
    let code = r#"use strict; use feature 'lexical_subs';
{ our sub f () { 1 } }
my $outside = f;
"#;
    assert_unquoted_f_calls(code, &[]);
}

#[test]
fn use_subs_declaration_retains_existing_acceptance() {
    let code = r#"use strict;
use subs qw(f);
my $value = f;
"#;
    assert_unquoted_f_calls(code, &[]);
}
