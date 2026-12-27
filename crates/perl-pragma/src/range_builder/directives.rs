use crate::{
    PragmaState, add_disabled_warning_category, add_enabled_warning_category,
    admitted_vstring_version, apply_builtin_imports_if_changed, apply_feature_state,
    conditional_pragma_target, enable_effective_version_semantics, looks_like_version_literal,
    normalized_pragma_token, parse_perl_version, pragma_arg_items,
};
use std::ops::Range;

pub(super) fn apply_use_directive(
    range: Range<usize>,
    module: &str,
    args: &[String],
    state: &mut PragmaState,
    ranges: &mut Vec<(Range<usize>, PragmaState)>,
) {
    if apply_conditional_use(module, args, range.clone(), state, ranges) {
        return;
    }

    match module {
        "strict" => {
            set_strict_categories(state, args, true);
            push_state(range, state, ranges);
        }
        "warnings" => {
            apply_use_warnings(range, args, state, ranges);
        }
        "utf8" => {
            state.utf8 = true;
            push_state(range, state, ranges);
        }
        "encoding" => {
            state.encoding = first_normalized_arg(args);
            push_state(range, state, ranges);
        }
        "locale" => {
            state.locale = true;
            state.locale_scope = first_normalized_arg(args);
            push_state(range, state, ranges);
        }
        "feature" => {
            if apply_feature_state(state, args, true) {
                push_state(range, state, ranges);
            }
        }
        "experimental" => {
            // `use experimental 'class'` enables the corresponding feature, just
            // like `use feature 'class'`.  The experimental pragma maps feature
            // names directly (class, signatures, defer, try, postderef, isa, etc.).
            // (#5091)
            let feature_args: Vec<String> = args
                .iter()
                .flat_map(|arg| crate::pragma_arg_items(arg))
                .map(|item| format!("'{item}'"))
                .collect();
            if apply_feature_state(state, &feature_args, true) {
                push_state(range, state, ranges);
            }
        }
        "builtin" => {
            if apply_builtin_imports_if_changed(state, args) {
                push_state(range, state, ranges);
            }
        }
        _ => {
            if let Some(version) = parse_perl_version(module) {
                enable_version_semantics(state, module, version, args.is_empty());
                push_state(range, state, ranges);
            } else if looks_like_version_literal(module) {
                state.perl_version = None;
                push_state(range, state, ranges);
            }
        }
    }
}

fn enable_version_semantics(
    state: &mut PragmaState,
    module: &str,
    version: crate::PerlVersion,
    has_no_args: bool,
) {
    enable_effective_version_semantics(state, version);
    state.perl_version = has_no_args.then(|| admitted_vstring_version(module)).flatten();
}

pub(super) fn apply_no_directive(
    range: Range<usize>,
    module: &str,
    args: &[String],
    state: &mut PragmaState,
    ranges: &mut Vec<(Range<usize>, PragmaState)>,
) {
    if apply_conditional_no(module, args, range.clone(), state, ranges) {
        return;
    }

    match module {
        "strict" => {
            set_strict_categories(state, args, false);
            push_state(range, state, ranges);
        }
        "warnings" => {
            apply_no_warnings(range, args, state, ranges);
        }
        "utf8" => {
            state.utf8 = false;
            push_state(range, state, ranges);
        }
        "encoding" => {
            state.encoding = None;
            push_state(range, state, ranges);
        }
        "locale" => {
            state.locale = false;
            state.locale_scope = None;
            push_state(range, state, ranges);
        }
        "feature" if apply_feature_state(state, args, false) => {
            push_state(range, state, ranges);
        }
        "experimental" if apply_feature_state(state, args, false) => {
            push_state(range, state, ranges);
        }
        "builtin" => {}
        _ => {}
    }
}

fn apply_conditional_use(
    module: &str,
    args: &[String],
    range: Range<usize>,
    state: &mut PragmaState,
    ranges: &mut Vec<(Range<usize>, PragmaState)>,
) -> bool {
    if !matches!(module, "if" | "unless") {
        return false;
    }

    if let Some((target, target_args)) = conditional_pragma_target(args) {
        apply_conditional_use_target(range, target, target_args, state, ranges);
    }
    true
}

fn apply_conditional_no(
    module: &str,
    args: &[String],
    range: Range<usize>,
    state: &mut PragmaState,
    ranges: &mut Vec<(Range<usize>, PragmaState)>,
) -> bool {
    if !matches!(module, "if" | "unless") {
        return false;
    }

    if let Some((target, target_args)) = conditional_pragma_target(args) {
        apply_conditional_no_target(range, target, target_args, state, ranges);
    }
    true
}

fn apply_conditional_use_target(
    range: Range<usize>,
    module: &str,
    args: &[String],
    state: &mut PragmaState,
    ranges: &mut Vec<(Range<usize>, PragmaState)>,
) {
    match module {
        "strict" => set_strict_categories(state, args, true),
        "warnings" => {
            enable_warnings_categories(args, state);
        }
        "utf8" => state.utf8 = true,
        "encoding" => state.encoding = first_normalized_arg(args),
        "locale" => {
            state.locale = true;
            state.locale_scope = first_normalized_arg(args);
        }
        "feature" => {
            if !apply_feature_state(state, args, true) {
                return;
            }
        }
        "builtin" => {
            if !apply_builtin_imports_if_changed(state, args) {
                return;
            }
        }
        _ => {
            if let Some(version) = parse_perl_version(module) {
                // The condition is not evaluated by this pragma walker, so
                // retain broad compatibility effects but never claim that
                // the conditional target established version authority.
                // A retained dotted recovery tail makes the prefix incomplete;
                // invalidate admission without replacing prior effective state.
                if args.is_empty() {
                    enable_effective_version_semantics(state, version);
                }
                state.perl_version = None;
            } else if looks_like_version_literal(module) {
                state.perl_version = None;
            } else {
                return;
            }
        }
    }
    push_state(range, state, ranges);
}

fn apply_conditional_no_target(
    range: Range<usize>,
    module: &str,
    args: &[String],
    state: &mut PragmaState,
    ranges: &mut Vec<(Range<usize>, PragmaState)>,
) {
    match module {
        "strict" => set_strict_categories(state, args, false),
        "warnings" => disable_warnings_categories(args, state),
        "utf8" => state.utf8 = false,
        "encoding" => state.encoding = None,
        "locale" => {
            state.locale = false;
            state.locale_scope = None;
        }
        "feature" => {
            if !apply_feature_state(state, args, false) {
                return;
            }
        }
        "builtin" => return,
        _ => return,
    }
    push_state(range, state, ranges);
}

fn set_strict_categories(state: &mut PragmaState, args: &[String], enabled: bool) {
    if args.is_empty() {
        state.strict_vars = enabled;
        state.strict_subs = enabled;
        state.strict_refs = enabled;
        return;
    }

    for arg in args {
        for item in pragma_arg_items(arg) {
            match item.as_str() {
                "vars" => state.strict_vars = enabled,
                "subs" => state.strict_subs = enabled,
                "refs" => state.strict_refs = enabled,
                _ => {}
            }
        }
    }
}

fn apply_use_warnings(
    range: Range<usize>,
    args: &[String],
    state: &mut PragmaState,
    ranges: &mut Vec<(Range<usize>, PragmaState)>,
) {
    enable_warnings_categories(args, state);
    push_state(range, state, ranges);
}

/// Apply `use warnings LIST` in list order, as `warnings->import` does.
///
/// A named category never turns on the global flag. Fatality is not modeled:
/// a list with `FATAL`/`NONFATAL` or a dynamic item claims no category as
/// enabled, but it still ends an earlier disable of the categories it names.
fn enable_warnings_categories(args: &[String], state: &mut PragmaState) {
    let items = warning_list_items(args);
    if args.is_empty() || matches!(items.as_slice(), [only] if is_fatality_marker(only)) {
        activate_global_warnings(state);
        return;
    }

    let claims_exact_subset =
        items.iter().all(|item| is_warning_category(item.strip_prefix('-').unwrap_or(item)));

    for item in &items {
        if item == "all" {
            activate_global_warnings(state);
        } else if let Some(removed) = item.strip_prefix('-') {
            disable_warning_category(state, removed);
        } else if is_warning_category(item) {
            state.disabled_warning_categories.retain(|disabled| disabled != item);
            if claims_exact_subset && !state.warnings {
                add_enabled_warning_category(state, item);
            }
        }
    }
}

/// Apply `no warnings LIST` in list order, as `warnings->unimport` does.
fn disable_warnings_categories(args: &[String], state: &mut PragmaState) {
    let items = warning_list_items(args);
    if args.is_empty() || matches!(items.as_slice(), [only] if only == "FATAL") {
        deactivate_all_warnings(state);
        state.disabled_warning_categories.clear();
        return;
    }

    for item in &items {
        disable_warning_category(state, item);
    }
}

fn disable_warning_category(state: &mut PragmaState, category: &str) {
    if category == "all" {
        deactivate_all_warnings(state);
    } else if is_warning_category(category) {
        state.enabled_warning_categories.retain(|enabled| enabled != category);
        // Recorded even while the global flag is off: consumers read this list
        // as an explicit opt-out from a category.
        add_disabled_warning_category(state, category);
    }
}

fn activate_global_warnings(state: &mut PragmaState) {
    state.warnings = true;
    state.disabled_warning_categories.clear();
    state.enabled_warning_categories.clear();
}

/// Turn every category off. Explicit per-category disables stay recorded, so
/// `no warnings 'all'` cannot bring back a hint the author opted out of.
fn deactivate_all_warnings(state: &mut PragmaState) {
    state.warnings = false;
    state.enabled_warning_categories.clear();
}

/// Flatten a `warnings` argument list, dropping list punctuation.
fn warning_list_items(args: &[String]) -> Vec<String> {
    args.iter()
        .flat_map(|arg| pragma_arg_items(arg))
        .filter(|item| !matches!(item.as_str(), "" | "," | "=>" | "(" | ")"))
        .collect()
}

fn is_fatality_marker(item: &str) -> bool {
    matches!(item, "FATAL" | "NONFATAL")
}

/// Whether `item` is a literal category name rather than a fatality marker or
/// a dynamic expression such as `$category`.
fn is_warning_category(item: &str) -> bool {
    !item.is_empty()
        && !is_fatality_marker(item)
        && item.chars().all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | ':'))
}

fn apply_no_warnings(
    range: Range<usize>,
    args: &[String],
    state: &mut PragmaState,
    ranges: &mut Vec<(Range<usize>, PragmaState)>,
) {
    let warnings_before = state.warnings;
    let disabled_before = state.disabled_warning_categories.clone();
    let enabled_before = state.enabled_warning_categories.clone();
    disable_warnings_categories(args, state);

    if state.warnings != warnings_before
        || state.disabled_warning_categories != disabled_before
        || state.enabled_warning_categories != enabled_before
    {
        push_state(range, state, ranges);
    }
}

fn first_normalized_arg(args: &[String]) -> Option<String> {
    args.first().map(|arg| normalized_pragma_token(arg).to_string())
}

fn push_state(
    range: Range<usize>,
    state: &PragmaState,
    ranges: &mut Vec<(Range<usize>, PragmaState)>,
) {
    ranges.push((range, state.clone()));
}
