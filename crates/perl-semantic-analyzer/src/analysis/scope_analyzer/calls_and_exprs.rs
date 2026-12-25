//! Handlers for call-shaped and structural recursion node kinds in scope analysis.

use super::{
    AnalysisContext, IssueKind, Scope, ScopeAnalyzer, ScopeIssue,
    builtin_declaration_arg_positions, feature_for_keyword, is_known_function,
    is_topic_defaulting_builtin, is_topic_modifying_builtin,
};
use crate::ast::{Node, NodeKind};
use crate::pragma_tracker::PragmaState;
use std::rc::Rc;

/// Handle `NodeKind::FunctionCall`.
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_function_call<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    name: &str,
    args: &'a [Node],
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
    pragma_state: &PragmaState,
    strict_vars_mode: bool,
    strict_subs_mode: bool,
) {
    // Under `use strict 'subs'` (or full strict), validate a package-qualified
    // call like `Foo::bar()` against the subs defined in the file (#3014).
    // Only flag when the target package is *itself declared in this file*: for
    // an external package (loaded via `use`/`require`) we cannot prove the sub
    // is missing, so we suppress to avoid false positives. This matches the
    // conservative approach requested in the issue.
    if strict_subs_mode && name.contains("::") && !name.starts_with("::") {
        check_qualified_call(analyzer, node, name, issues, context);
    }

    if let Some((sigil, var_name)) = analyzer.extract_name_like_variable(name) {
        analyzer.record_variable_use(
            scope,
            strict_vars_mode,
            context,
            issues,
            node,
            sigil,
            var_name,
        );
    }

    // Feature-gated barewords (e.g. `say`) are only valid when the enabling
    // `feature` is active at this offset — via `use feature '...'` or a version
    // bundle (`use v5.10`/`use v5.36`), both resolved by `has_feature` (#2584).
    // A method call (`$o->say`) and an autoquoted hash key (`say => 1`) parse as
    // different node kinds and never reach here, so no extra guard is needed for
    // them; an explicitly imported symbol (`use Foo qw(say)`) or a user-defined
    // sub of the same name suppresses the gate.
    //
    // When the file declares a version pragma (`use vX.Y`), the `version_compat`
    // lint (`PL900`) owns this diagnostic with a version-specific message, so the
    // gate stands down there to avoid a duplicate warning on the same `say`; the
    // bare-`say`-with-no-version case (which `version_compat` skips) stays ours.
    if let Some(feature) = feature_for_keyword(name)
        && !pragma_state.has_feature(feature)
        && !context.has_declared_version()
        && !context.has_imported_bareword(name)
        && !context.has_defined_sub(name)
    {
        issues.push(ScopeIssue {
                kind: IssueKind::FeatureNotEnabled,
                variable_name: name.to_string(),
                line: context.get_line(node.location.start),
                range: (node.location.start, node.location.end),
                description: format!(
                    "'{name}' requires `use feature '{feature}'` (or a `use vX.Y` bundle that enables it)"
                ),
            });
    }

    // Builtins that default to $_ when called with zero arguments implicitly
    // read (and in some cases modify) $_. Mark it as used so that any lexically-
    // scoped `my $_` in scope is not reported as unused or uninitialized.
    if args.is_empty() && is_topic_defaulting_builtin(name) {
        if is_topic_modifying_builtin(name) {
            let _ = scope.initialize_and_use_variable_parts("$", "_");
        } else {
            let _ = scope.use_variable_parts("$", "_");
        }
    }
    // `push`/`unshift`/`splice` store into their array operand, so later element
    // reads of a bare `my @out;` are no longer uninitialized (#18765).
    if matches!(name, "push" | "unshift" | "splice")
        && let Some(target) = parenthesized_list_args(args, context.code).first()
    {
        analyzer.mark_stored(target, scope, context);
    }
    let declaration_arg_positions = builtin_declaration_arg_positions(name);
    // `open($fh, ...)` and `read($fh, $buffer, 10)` set these arguments.
    for (arg_index, arg) in parenthesized_list_args(args, context.code).into_iter().enumerate() {
        if declaration_arg_positions.contains(&arg_index) {
            analyzer.mark_stored(arg, scope, context);
        }
    }
    ancestors.push(node);
    if is_known_function(name) || !declaration_arg_positions.is_empty() {
        for arg in args {
            analyzer.analyze_node(arg, scope, ancestors, issues, context);
        }
    } else {
        analyze_sub_arguments(analyzer, args, scope, ancestors, issues, context);
    }
    // Parenthesized builtins wrap a comma or fat-comma list as one ArrayLiteral
    // or HashLiteral argument (`build_list_or_hash`). Consume by the inner
    // positional index so `open(my $fh, ...)` and `pipe(my $r => my $w)` both
    // mark declared handles used (#15051). Walk the original `args` above so
    // the wrapper itself is analyzed exactly once.
    if !declaration_arg_positions.is_empty() {
        for (arg_index, arg) in parenthesized_list_args(args, context.code).into_iter().enumerate()
        {
            if declaration_arg_positions.contains(&arg_index) {
                analyzer.mark_builtin_declaration_arg_consumed(arg, scope, context);
            }
        }
    }
    ancestors.pop();
}

/// A sub gets aliases of its arguments, so it can fill in an unset variable
/// (`$file->read($buffer, 10)`), and passing one never warns.
fn analyze_sub_arguments<'a>(
    analyzer: &ScopeAnalyzer,
    args: &'a [Node],
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) {
    for arg in args {
        analyze_stored(analyzer, arg, scope, ancestors, issues, context);
    }
}

/// Analyze a node that is stored into. A variable declared inside it exists only
/// once it has been analyzed, so mark it again then.
fn analyze_stored<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) {
    analyzer.mark_stored(node, scope, context);
    analyzer.analyze_node(node, scope, ancestors, issues, context);
    analyzer.mark_stored(node, scope, context);
}

/// Argument list used for builtin declaration-slot consumption.
///
/// Bare calls already store one node per argument. A parenthesized call whose
/// only argument is a `(`-opened list is the same positional list wrapped by
/// the parser:
/// - comma lists → [`NodeKind::ArrayLiteral`]
/// - even fat-comma lists → [`NodeKind::HashLiteral`]
///
/// Bracket and brace constructors stay wrapped. Nested literals inside a pair
/// or element are not flattened.
fn parenthesized_list_args<'a>(args: &'a [Node], source: &str) -> Vec<&'a Node> {
    let [mut arg] = args.iter().collect::<Vec<_>>()[..] else {
        return args.iter().collect();
    };
    // `open($fh, ...) || die` parses as `open(($fh, ...) || die)`.
    while let NodeKind::Binary { op, left, .. } = &arg.kind
        && matches!(op.as_str(), "||" | "&&" | "//")
    {
        arg = left;
    }
    if source.as_bytes().get(arg.location.start) != Some(&b'(') {
        return args.iter().collect();
    }
    match &arg.kind {
        NodeKind::ArrayLiteral { elements } => elements.iter().collect(),
        NodeKind::HashLiteral { pairs } => {
            let mut flattened = Vec::with_capacity(pairs.len() * 2);
            for (key, value) in pairs {
                flattened.push(key);
                flattened.push(value);
            }
            flattened
        }
        _ => args.iter().collect(),
    }
}

/// Handle `NodeKind::AmperCall`.
///
/// `&foo(@args)` bypasses prototypes and passes a specific argument list; `&foo`
/// (no parens) forwards the caller's `@_` verbatim.  We analyse args normally
/// and record a variable use when `name` looks like a variable (e.g. `$coderef`).
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_amper_call<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    name: &str,
    args: &'a [Node],
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
    strict_vars_mode: bool,
) {
    if let Some((sigil, var_name)) = analyzer.extract_name_like_variable(name) {
        analyzer.record_variable_use(
            scope,
            strict_vars_mode,
            context,
            issues,
            node,
            sigil,
            var_name,
        );
    }
    ancestors.push(node);
    analyze_sub_arguments(analyzer, args, scope, ancestors, issues, context);
    ancestors.pop();
}

/// Handle `NodeKind::MethodCall`.
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_method_call<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    object: &'a Node,
    method: &str,
    args: &'a [Node],
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
    strict_vars_mode: bool,
) {
    ancestors.push(node);
    analyzer.analyze_node(object, scope, ancestors, issues, context);
    if let Some((sigil, var_name)) = analyzer.extract_method_name_variable(method) {
        analyzer.record_variable_use(
            scope,
            strict_vars_mode,
            context,
            issues,
            node,
            sigil,
            var_name,
        );
    }
    analyze_sub_arguments(analyzer, args, scope, ancestors, issues, context);
    ancestors.pop();
}

/// Handle `NodeKind::Unary`.
pub(super) fn handle_unary<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    op: &str,
    operand: &'a Node,
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) {
    // `$n++` counts from an unset variable, and `\$x` lets other code set it.
    ancestors.push(node);
    if matches!(op, "++" | "--" | "\\") {
        analyze_stored(analyzer, operand, scope, ancestors, issues, context);
    } else {
        analyzer.analyze_node(operand, scope, ancestors, issues, context);
    }
    ancestors.pop();
}

/// Handle `NodeKind::Binary`.
pub(super) fn handle_binary<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    left: &'a Node,
    right: &'a Node,
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) {
    ancestors.push(node);
    analyzer.analyze_node(left, scope, ancestors, issues, context);
    analyzer.analyze_node(right, scope, ancestors, issues, context);
    ancestors.pop();
}

/// Handle `NodeKind::ArrayLiteral`.
pub(super) fn handle_array_literal<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    elements: &'a [Node],
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) {
    ancestors.push(node);
    for element in elements {
        analyzer.analyze_node(element, scope, ancestors, issues, context);
    }
    ancestors.pop();
}

/// Under strict-subs, emit `UnresolvedQualifiedCall` when a package-qualified
/// call like `Foo::bar()` targets a package *declared in this file* whose sub
/// `bar` is not among the file's defined subs (#3014).
///
/// Suppression rules (to avoid false positives):
/// - A leading `::` (e.g. `::main::foo`) resolves against `main` — skip.
/// - If the package is not declared in this file, it is external (loaded via
///   `use`/`require`) and we cannot prove the sub is missing — skip.
/// - If the sub is defined (possibly with an explicit `sub Foo::bar {}` even
///   from a different package) — skip.
/// - If the package can get the sub from elsewhere (an import, `AUTOLOAD`, XS,
///   a file loaded at run time) — skip.
/// - Method-call-shaped names (`Foo->bar`) never arrive here (they parse as
///   `NodeKind::MethodCall`) so we do not need to exclude them.
fn check_qualified_call(
    analyzer: &ScopeAnalyzer,
    node: &Node,
    name: &str,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'_>,
) {
    // Split `Foo::bar` into package `Foo` and sub `bar`. The last `::` separates
    // the sub name; everything before it is the package. `Foo::Bar::baz` →
    // package `Foo::Bar`, sub `baz`.
    let Some((pkg, sub)) = name.rsplit_once("::") else {
        return;
    };
    if sub.is_empty() {
        return;
    }
    // Only flag when the target package is declared in this file. External
    // packages are opaque to single-file analysis.
    if !context.has_defined_package(pkg) {
        return;
    }
    // `has_defined_sub` checks the package-qualified name against all subs
    // defined in the file (from any package), so an explicitly-qualified
    // `sub Foo::bar {}` in package `main` still suppresses.
    if context.has_defined_sub(name) {
        return;
    }
    if context.may_have_unseen_sub(pkg, name) {
        return;
    }
    let _ = analyzer; // reserved for future cross-file resolution
    issues.push(ScopeIssue {
        kind: IssueKind::UnresolvedQualifiedCall,
        variable_name: name.to_string(),
        line: context.get_line(node.location.start),
        range: (node.location.start, node.location.end),
        description: format!(
            "Undefined subroutine '{name}' called under `use strict 'subs'` (package '{pkg}' is declared in this file but no sub '{sub}' is defined)"
        ),
    });
}
