//! Warning-subset containment (#8450), driven by parsed Perl source.
//!
//! Naming a category must not make unrelated categories look active, and the
//! two spellings of "everything" (bare and `'all'`) must stay exact.
#![deny(clippy::map_err_ignore)] // Cohort C0 activation (#12598): census-clean on all targets; new findings move the crate to C1.

use perl_parser_core::Parser;
use perl_pragma::{PragmaState, PragmaTracker};

fn state_after(source: &str) -> PragmaState {
    let ast = Parser::new(source).parse_with_recovery().ast;
    PragmaTracker::final_state(&PragmaTracker::build(&ast))
}

/// `(source, global, uninitialized active, deprecated active)`.
#[track_caller]
fn check(cases: &[(&str, bool, bool, bool)]) {
    for (source, global, uninitialized, deprecated) in cases {
        let state = state_after(source);
        assert_eq!(
            (
                state.warnings,
                state.is_warning_active("uninitialized"),
                state.is_warning_active("deprecated"),
            ),
            (*global, *uninitialized, *deprecated),
            "{source}: {state:?}"
        );
    }
}

#[test]
fn global_forms_are_exact() {
    check(&[
        ("use warnings;", true, true, true),
        ("use warnings 'all';", true, true, true),
        ("use warnings qw(all);", true, true, true),
        ("no warnings;", false, false, false),
        ("use warnings; no warnings;", false, false, false),
        ("use warnings; no warnings 'all';", false, false, false),
        ("use warnings; no warnings qw(all);", false, false, false),
        ("use warnings; no warnings 'uninitialized'; use warnings 'all';", true, true, true),
        ("use warnings 'uninitialized'; no warnings; use warnings;", true, true, true),
    ]);
    assert!(state_after("use warnings; no warnings 'all';").disabled_warning_categories.is_empty());
}

#[test]
fn a_positive_subset_enables_only_what_it_names() {
    check(&[
        ("use warnings 'uninitialized';", false, true, false),
        ("use warnings qw(uninitialized deprecated);", false, true, true),
        ("use warnings 'uninitialized'; use warnings 'deprecated';", false, true, true),
        ("use warnings 'uninitialized'; no warnings 'uninitialized';", false, false, false),
        ("use warnings 'uninitialized'; no warnings 'all';", false, false, false),
        ("no warnings 'all'; use warnings 'uninitialized';", false, true, false),
        ("use warnings; use warnings 'void';", true, true, true),
        ("use warnings 'uninitialized'; use v5.36;", true, true, true),
    ]);
    assert!(!state_after("use warnings 'uninitialized';").is_warning_active("void"));
}

#[test]
fn a_negative_subset_disables_only_what_it_names() {
    check(&[
        ("use warnings; no warnings 'uninitialized';", true, false, true),
        (
            "use warnings; no warnings 'uninitialized'; use warnings 'uninitialized';",
            true,
            true,
            true,
        ),
        ("use warnings qw(all -uninitialized);", true, false, true),
    ]);
}

/// The analyzer reads this list as an explicit opt-out, with or without
/// `use warnings` in the file.
#[test]
fn a_disable_is_recorded_while_global_warnings_are_off() {
    let state = state_after("no warnings 'uninitialized';");
    assert_eq!(state.disabled_warning_categories, ["uninitialized"]);
    let state = state_after("no warnings 'uninitialized'; use warnings 'uninitialized';");
    assert!(state.disabled_warning_categories.is_empty());
    let state = state_after("use warnings; no warnings 'uninitialized'; no warnings 'all';");
    assert_eq!(state.disabled_warning_categories, ["uninitialized"]);
    assert!(state_after("use warnings 'void'; use v5.36;").enabled_warning_categories.is_empty());
}

#[test]
fn fatality_and_dynamic_lists_claim_no_category() {
    check(&[
        ("use warnings FATAL => 'deprecated';", false, false, false),
        ("use warnings NONFATAL => 'deprecated';", false, false, false),
        ("use warnings (FATAL => 'deprecated');", false, false, false),
        ("use warnings qw(FATAL deprecated);", false, false, false),
        ("use warnings $category;", false, false, false),
        ("use warnings ($category, 'deprecated');", false, false, false),
        ("use warnings qw();", false, false, false),
        // `warnings->import` appends 'all' after a lone marker.
        ("use warnings 'FATAL';", true, true, true),
        ("use warnings FATAL => 'all';", true, true, true),
        ("use warnings; use warnings FATAL => 'deprecated';", true, true, true),
        // Naming a category here still ends an earlier disable of it.
        (
            "use warnings; no warnings 'deprecated'; use warnings FATAL => 'deprecated';",
            true,
            true,
            true,
        ),
    ]);
    let state = state_after("use warnings; no warnings $category;");
    assert!(state.warnings && state.disabled_warning_categories.is_empty(), "{state:?}");
}

#[test]
fn a_subset_ends_with_its_block() {
    let source = "{ use warnings 'uninitialized'; a(); }\n{ no warnings 'deprecated'; b(); }\nc();";
    let ast = Parser::new(source).parse_with_recovery().ast;
    let map = PragmaTracker::build(&ast);
    let at = |marker: &str| {
        PragmaTracker::state_for_offset(&map, source.find(marker).unwrap_or(source.len()))
    };
    assert!(at("a()").is_warning_active("uninitialized"));
    assert!(!at("b()").is_warning_active("uninitialized"));
    assert_eq!(at("b()").disabled_warning_categories, ["deprecated"]);
    assert!(!at("c()").is_warning_active("uninitialized"));
    assert!(at("c()").disabled_warning_categories.is_empty());
}
