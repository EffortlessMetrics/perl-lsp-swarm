//! Handlers for nodes that open new scopes or have structural recursion semantics.

use super::{
    AnalysisContext, IssueKind, Scope, ScopeAnalyzer, ScopeIssue, sigil_to_index,
    split_variable_name,
};
use crate::ast::{Node, NodeKind, SourceLocation};
use std::collections::HashSet;
use std::rc::Rc;

/// Handle `NodeKind::Block`.
pub(super) fn handle_block<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    statements: &'a [Node],
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) {
    let block_scope = Rc::new(Scope::with_parent(scope.clone()));
    ancestors.push(node);
    context.with_block_package(statements, || {
        for stmt in statements {
            analyzer.analyze_node(stmt, &block_scope, ancestors, issues, context);
        }
    });
    ancestors.pop();
    analyzer.collect_unused_variables(&block_scope, issues, context);
}

/// Handle `NodeKind::PhaseBlock`.
pub(super) fn handle_phase_block<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    block: &'a Node,
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) {
    let phase_scope = Rc::new(Scope::with_parent(scope.clone()));
    ancestors.push(node);
    analyzer.analyze_node(block, &phase_scope, ancestors, issues, context);
    ancestors.pop();
    analyzer.collect_unused_variables(&phase_scope, issues, context);
}

/// Handle `NodeKind::If` and `NodeKind::While`. A variable declared in a condition
/// lives until the end of the whole statement.
pub(super) fn handle_conditional<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) {
    let statement_scope = Rc::new(Scope::with_parent(scope.clone()));
    ancestors.push(node);
    for child in node.children() {
        analyzer.analyze_node(child, &statement_scope, ancestors, issues, context);
    }
    ancestors.pop();
    // Captures from the condition stay readable after the statement.
    if statement_scope.has_regex_match.get() {
        scope.has_regex_match.set(true);
    }
    analyzer.collect_unused_variables(&statement_scope, issues, context);
}

/// Handle `NodeKind::For`.
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_for<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    init: Option<&'a Node>,
    condition: Option<&'a Node>,
    update: Option<&'a Node>,
    body: &'a Node,
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) {
    let loop_scope = Rc::new(Scope::with_parent(scope.clone()));

    ancestors.push(node);

    if let Some(init_node) = init {
        analyzer.analyze_node(init_node, &loop_scope, ancestors, issues, context);
    }
    if let Some(cond) = condition {
        analyzer.analyze_node(cond, &loop_scope, ancestors, issues, context);
    }
    if let Some(upd) = update {
        analyzer.analyze_node(upd, &loop_scope, ancestors, issues, context);
    }
    analyzer.analyze_node(body, &loop_scope, ancestors, issues, context);

    ancestors.pop();

    analyzer.collect_unused_variables(&loop_scope, issues, context);
}

/// Handle `NodeKind::Foreach`.
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_foreach<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    variable: &'a Node,
    list: &'a Node,
    body: &'a Node,
    continue_block: Option<&'a Node>,
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) {
    let loop_scope = Rc::new(Scope::with_parent(scope.clone()));

    ancestors.push(node);

    // When `for (@list) { ... }` has no explicit loop variable, the parser
    // synthesises a zero-width `Variable { "$", "_" }`.  That synthesized node
    // must be declared in the loop scope (Perl guarantees `$_` is localized for
    // the duration of the loop) rather than merely analyzed as a use — otherwise
    // `$_` is never inserted as a binding and bareword `print;`, `chomp;`, etc.
    // inside the loop produce false `UndeclaredVariable` diagnostics.
    let is_implicit_topic = variable.location.start == variable.location.end
        && matches!(&variable.kind, NodeKind::Variable { sigil, name } if sigil == "$" && name == "_");

    // Record `our` and a bare iterator (`for $x (...)`) before the list:
    // `our` is a compile-time package alias (`for our $x ($x)` is legal under
    // strict), and a bare `$x` uses the outer binding even when the list
    // declares `my $x` (perl Concise: enteriter on the outer pad; body print
    // on the list pad). Lexical `my`/`state` and implicit `$_` stay hidden
    // until after the list so `for my $x ($x)` remains undeclared. Bindings
    // stay in `loop_scope`, so `print $x` after `for our $x (1)` is undeclared
    // and a list-side `my` is visible in the body only.
    let iterator_is_our = matches!(
        &variable.kind,
        NodeKind::VariableDeclaration { declarator, .. } if declarator == "our"
    );
    let iterator_is_declaration = is_iterator_declaration(variable);
    let record_iterator_before_list =
        iterator_is_our || (!iterator_is_declaration && !is_implicit_topic);

    if record_iterator_before_list {
        declare_foreach_iterator(
            analyzer,
            variable,
            is_implicit_topic,
            &loop_scope,
            ancestors,
            issues,
            context,
        );
    }
    analyzer.analyze_node(list, &loop_scope, ancestors, issues, context);
    if !record_iterator_before_list {
        declare_foreach_iterator(
            analyzer,
            variable,
            is_implicit_topic,
            &loop_scope,
            ancestors,
            issues,
            context,
        );
    }
    analyzer.analyze_node(body, &loop_scope, ancestors, issues, context);
    if let Some(cb) = continue_block {
        analyzer.analyze_node(cb, &loop_scope, ancestors, issues, context);
    }

    ancestors.pop();

    analyzer.collect_unused_variables(&loop_scope, issues, context);
}

/// `for my $x (...)` or `for my ($key, $value) (...)`.
fn is_iterator_declaration(variable: &Node) -> bool {
    matches!(
        &variable.kind,
        NodeKind::VariableDeclaration { .. } | NodeKind::VariableListDeclaration { .. }
    )
}

fn declare_foreach_iterator<'a>(
    analyzer: &ScopeAnalyzer,
    variable: &'a Node,
    is_implicit_topic: bool,
    loop_scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) {
    // Declare the loop variable and immediately mark it initialized — the list
    // provides its value at runtime so there is no uninitialized window.
    if is_implicit_topic {
        analyzer.declare_variable_parts_in_context(
            loop_scope,
            "$",
            "_",
            variable.location.start,
            false,
            true,
            context,
        );
        analyzer.mark_initialized(variable, loop_scope, context);
    } else if is_iterator_declaration(variable) {
        analyzer.analyze_node(variable, loop_scope, ancestors, issues, context);
        analyzer.mark_initialized(variable, loop_scope, context);
    } else {
        // Bare `for $x (LIST)` aliases the outer binding. The list supplies the
        // value, so a use of `$x` here is not an uninitialized read.
        analyzer.mark_initialized(variable, loop_scope, context);
        analyzer.analyze_node(variable, loop_scope, ancestors, issues, context);
    }
}

/// Inner body shared by `handle_subroutine` and `handle_method`.
///
/// Registers explicit signature parameters, analyzes the body in the provided scope, then
/// checks for unused parameters and collects unused variable warnings.
///
/// `outer_scope` is the lexical scope that encloses the callable — used only for shadowing
/// checks (parameter shadows a variable from the outer scope).
#[allow(clippy::too_many_arguments)]
fn process_callable_scope<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    signature: Option<&'a Node>,
    body: &'a Node,
    sub_scope: &Rc<Scope>,
    outer_scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) {
    // Check for duplicate parameters and shadowing
    let mut param_names = HashSet::new();

    // Extract parameters from signature if present
    // Optimization: Use slice to avoid cloning the parameters vector (deep copy of AST nodes)
    let params_to_check: &[Node] = if let Some(sig) = signature {
        match &sig.kind {
            NodeKind::Signature { parameters } => parameters.as_slice(),
            _ => &[],
        }
    } else {
        &[]
    };

    for param in params_to_check {
        let extracted = analyzer.extract_variable_name(param);
        if !extracted.is_empty() {
            let full_name = extracted.as_string();
            let (sigil, name) = extracted.parts();

            // Check for duplicate parameters
            if !param_names.insert(full_name.clone()) {
                issues.push(ScopeIssue {
                    kind: IssueKind::DuplicateParameter,
                    variable_name: full_name.clone(),
                    line: context.get_line(param.location.start),
                    range: (param.location.start, param.location.end),
                    description: format!(
                        "Duplicate parameter '{}' in subroutine signature",
                        full_name
                    ),
                });
            }

            // Check if parameter shadows a global or parent scope variable
            if analyzer.has_variable_parts_in_context(outer_scope, sigil, name, context) {
                issues.push(ScopeIssue {
                    kind: IssueKind::ParameterShadowsGlobal,
                    variable_name: full_name.clone(),
                    line: context.get_line(param.location.start),
                    range: (param.location.start, param.location.end),
                    description: format!(
                        "Parameter '{}' shadows a variable from outer scope",
                        full_name
                    ),
                });
            }

            // Declare the parameter in subroutine scope
            analyzer.declare_variable_parts_in_context(
                sub_scope,
                sigil,
                name,
                param.location.start,
                false,
                true,
                context,
            ); // Parameters are initialized
            // Don't mark parameters as automatically used yet - track their actual usage
        }

        // Analyze default-value expressions for optional/named parameters (#5060 item 1).
        // The parameter is already declared in sub_scope, so any variable used in the
        // default that isn't the parameter itself will be checked against the scope chain.
        match &param.kind {
            NodeKind::OptionalParameter { default_value, .. } => {
                analyzer.analyze_node(default_value, sub_scope, ancestors, issues, context);
            }
            NodeKind::NamedParameter { default_value: Some(default), .. } => {
                analyzer.analyze_node(default, sub_scope, ancestors, issues, context);
            }
            _ => {}
        }
    }

    ancestors.push(node);
    analyzer.analyze_node(body, sub_scope, ancestors, issues, context);
    ancestors.pop();

    // Check for unused parameters
    if let Some(sig) = signature
        && let NodeKind::Signature { parameters } = &sig.kind
    {
        for param in parameters {
            let extracted = analyzer.extract_variable_name(param);
            if !extracted.is_empty() {
                let (sigil, name) = extracted.parts();
                let full_name = extracted.as_string();

                // Skip parameters starting with underscore (intentionally unused)
                if name.starts_with('_') {
                    continue;
                }

                // Optimization: Access variable directly from current scope to avoid Rc clone
                let idx = sigil_to_index(sigil);
                let vars = sub_scope.variables.borrow();
                if let Some(map) = vars[idx].as_ref()
                    && let Some(var) = map.get(name)
                    && !*var.is_used.borrow()
                {
                    issues.push(ScopeIssue {
                        kind: IssueKind::UnusedParameter,
                        variable_name: full_name.clone(),
                        line: context.get_line(param.location.start),
                        range: (param.location.start, param.location.end),
                        description: format!(
                            "Parameter '{}' is declared but never used",
                            full_name
                        ),
                    });
                    // Mark as used to prevent double reporting
                    *var.is_used.borrow_mut() = true;
                }
            }
        }
    }

    analyzer.collect_unused_variables(sub_scope, issues, context);
}

/// Handle `NodeKind::Subroutine`.
pub(super) fn handle_subroutine<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    signature: Option<&'a Node>,
    body: &'a Node,
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) {
    let sub_scope = Rc::new(Scope::with_parent(scope.clone()));
    process_callable_scope(
        analyzer, node, signature, body, &sub_scope, scope, ancestors, issues, context,
    );
}

/// Handle `NodeKind::Method` (Perl 5.38+ `use feature 'class'`).
///
/// Mirrors `handle_subroutine` but pre-declares the implicit `$self` invocant before
/// processing explicit signature parameters.  In the Perl 5.38+ class model every method
/// automatically receives the object instance as `$self`; callers never pass it, and the
/// parser does not inject it into the `Signature` node, so the scope analyzer must
/// declare it explicitly to prevent false `UndeclaredVariable` diagnostics.
pub(super) fn handle_method<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    signature: Option<&'a Node>,
    body: &'a Node,
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) {
    let sub_scope = Rc::new(Scope::with_parent(scope.clone()));

    // Pre-declare `$self` as an initialised, already-used variable so that:
    //   1. uses of `$self` inside the body resolve without UndeclaredVariable, and
    //   2. `$self` is never reported as UnusedParameter (the runtime supplies it).
    analyzer.declare_variable_parts_in_context(
        &sub_scope,
        "$",
        "self",
        node.location.start,
        false,
        true,
        context,
    );
    // Mark as used immediately — the invocant is always "consumed" by the runtime,
    // and emitting UnusedParameter for it would be a false positive.
    analyzer.use_variable_parts_in_context(&sub_scope, "$", "self", context);

    process_callable_scope(
        analyzer, node, signature, body, &sub_scope, scope, ancestors, issues, context,
    );
}

/// Handle `NodeKind::Try`.
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_try<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    body: &'a Node,
    catch_blocks: &'a [(Option<(String, SourceLocation)>, Box<Node>)],
    finally_block: Option<&'a Node>,
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) {
    ancestors.push(node);
    analyzer.analyze_node(body, scope, ancestors, issues, context);

    for (catch_var, catch_body) in catch_blocks {
        let catch_scope = Rc::new(Scope::with_parent(scope.clone()));

        if let Some((full_name, var_loc)) = catch_var {
            // Use the parser-provided source range directly instead of re-deriving
            // it via a fragile backward substring scan.
            let catch_var_range = (var_loc.start, var_loc.end);
            let (sigil, name) = split_variable_name(full_name);
            if !sigil.is_empty()
                && !name.is_empty()
                && !name.contains("::")
                && let Some(issue_kind) =
                    catch_scope.declare_variable_parts(sigil, name, catch_var_range.0, false, true)
            {
                let description = match issue_kind {
                    IssueKind::VariableShadowing => {
                        format!("Variable '{}' shadows a variable in outer scope", full_name)
                    }
                    IssueKind::VariableRedeclaration => {
                        format!("Variable '{}' is already declared in this scope", full_name)
                    }
                    _ => String::new(),
                };
                issues.push(ScopeIssue {
                    kind: issue_kind,
                    variable_name: full_name.to_string(),
                    line: context.get_line(catch_var_range.0),
                    range: catch_var_range,
                    description,
                });
            }
        }

        analyzer.analyze_block_with_scope(catch_body, &catch_scope, ancestors, issues, context);
        analyzer.collect_unused_variables(&catch_scope, issues, context);
    }

    if let Some(finally) = finally_block {
        analyzer.analyze_node(finally, scope, ancestors, issues, context);
    }

    ancestors.pop();
}

/// Handle `NodeKind::Package`.
pub(super) fn handle_package<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    name: &str,
    block: Option<&'a Node>,
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) {
    // Track the active package so that `our` variable declarations can be
    // correctly namespaced.  Two packages that each declare `our $VAR` are
    // declaring *different* package-global variables (`Alpha::VAR` vs
    // `Beta::VAR`) and must not be reported as redeclarations.
    if let Some(block_node) = block {
        // Block form: `package Foo { ... }` — scope is limited to the block.
        // Save the previous package name and restore it after the block.
        let saved_package = context.current_package.borrow().clone();
        // Increment generation: entering a new package context. This ensures that
        // `our` redeclarations inside the block are detected independently of
        // declarations in the enclosing scope.
        context.package_change_generation.set(context.package_change_generation.get() + 1);
        *context.current_package.borrow_mut() = name.to_string();

        let pkg_scope = Rc::new(Scope::with_parent(scope.clone()));
        ancestors.push(node);
        analyzer.analyze_node(block_node, &pkg_scope, ancestors, issues, context);
        ancestors.pop();
        analyzer.collect_unused_variables(&pkg_scope, issues, context);

        // Restore the previous package and bump generation again so re-entry
        // into `saved_package` is treated as a fresh visit.
        context.package_change_generation.set(context.package_change_generation.get() + 1);
        *context.current_package.borrow_mut() = saved_package;
    } else {
        // Statement form: `package Foo;` — affects the rest of the file.
        // No scope boundary is created; the current scope continues.
        // Increment generation so that `our` re-imports after a package switch
        // (e.g., `package Foo; our $x; package Bar; our $x; package Foo; our $x;`)
        // are not mis-reported as redeclarations.
        context.package_change_generation.set(context.package_change_generation.get() + 1);
        *context.current_package.borrow_mut() = name.to_string();
    }
}

// ============================================================================
// Inline lib tests for the unused-parameter seam in `process_callable_scope`.
// The integration suite covers this behavior from outside the crate, which
// leaves the seam without a statically traceable test path; these cases
// discriminate each term of the collapsed condition in-crate.
// ============================================================================
#[cfg(test)]
mod tests_unused_parameter_seam {
    use super::{IssueKind, ScopeAnalyzer, ScopeIssue};
    use crate::Parser;
    use crate::pragma_tracker::PragmaTracker;
    use perl_tdd_support::must;

    fn analyze(code: &str) -> Vec<ScopeIssue> {
        let mut parser = Parser::new(code);
        let ast = must(parser.parse());
        let pragma_map = PragmaTracker::build(&ast);
        ScopeAnalyzer::new().analyze(&ast, code, &pragma_map)
    }

    fn unused_parameters(issues: &[ScopeIssue]) -> Vec<String> {
        issues
            .iter()
            .filter(|issue| issue.kind == IssueKind::UnusedParameter)
            .map(|issue| issue.variable_name.trim_start_matches(['$', '@', '%']).to_string())
            .collect()
    }

    /// Control: a signature parameter that the body never reads is reported,
    /// exactly once (the seam marks the variable used to avoid double reporting).
    #[test]
    fn unused_signature_parameter_is_reported_once() {
        let issues = analyze("sub process($input) {\n    return 42;\n}\n");
        assert_eq!(
            unused_parameters(&issues),
            vec!["input".to_string()],
            "unused signature parameter must be reported exactly once; got: {issues:?}"
        );
    }

    /// Discriminates the `!*var.is_used.borrow()` term: a parameter read in the
    /// body must not be reported.
    #[test]
    fn used_signature_parameter_is_not_reported() {
        let issues = analyze("sub process($input) {\n    return $input;\n}\n");
        assert!(
            unused_parameters(&issues).is_empty(),
            "a parameter read in the body must not be reported; got: {issues:?}"
        );
    }

    /// Discriminates the underscore skip that precedes the collapsed condition.
    #[test]
    fn underscore_prefixed_parameter_is_skipped() {
        let issues = analyze("sub callback($_event) {\n    return 1;\n}\n");
        assert!(
            unused_parameters(&issues).is_empty(),
            "underscore-prefixed parameters are intentionally unused; got: {issues:?}"
        );
    }

    /// Discriminates the per-parameter scope lookup: only the unused one of a
    /// pair is reported.
    #[test]
    fn only_the_unused_parameter_of_a_pair_is_reported() {
        let issues = analyze("sub pair($used, $spare) {\n    return $used;\n}\n");
        assert_eq!(
            unused_parameters(&issues),
            vec!["spare".to_string()],
            "only the unused parameter must be reported; got: {issues:?}"
        );
    }
}
