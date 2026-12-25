//! Handlers for variable read/use and assignment tracking node kinds in scope analysis.

use super::{
    AnalysisContext, Scope, ScopeAnalyzer, ScopeIssue, is_builtin_global, is_capture_variable,
    is_known_function, split_variable_name,
};
use crate::ast::{Node, NodeKind};
use crate::pragma_tracker::PragmaState;
use std::rc::Rc;

/// Handle `NodeKind::Variable`.
///
/// Returns `true` if the caller should return early (capture variable already handled).
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_variable<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    sigil: &'a str,
    name: &'a str,
    scope: &Rc<Scope>,
    ancestors: &[&'a Node],
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
    strict_vars_mode: bool,
) -> bool {
    // Capture variables ($1, $2, ...) are built-in globals but require a preceding
    // regex match in scope to be meaningful. Check before the general builtin skip.
    if sigil == "$" && is_capture_variable(name) {
        if !scope.regex_match_in_scope() {
            let full_name = format!("{}{}", sigil, name);
            issues.push(ScopeIssue {
                kind: super::IssueKind::CaptureVarWithoutRegexMatch,
                variable_name: full_name.clone(),
                line: context.get_line(node.location.start),
                range: (node.location.start, node.location.end),
                description: format!(
                    "Capture variable '{}' used without a preceding regex match in scope",
                    full_name
                ),
            });
        }
        return true;
    }

    // Skip built-in global variables — but only when no lexical declaration shadows
    // them.  Variables like $a and $b are sort globals, but `my ($a, $b) = @_`
    // creates a lexical shadow that must be tracked as used.
    if is_builtin_global(sigil, name) && !scope.has_variable_parts(sigil, name) {
        // `$a[0]` spells the sort variable `$a` but reads a declared `@a`.
        if let Some((container_sigil, container)) =
            analyzer.resolve_variable_use_target(node, ancestors, context)
            && container_sigil != sigil
        {
            let _ =
                analyzer.use_variable_parts_in_context(scope, container_sigil, container, context);
        }
        return true;
    }

    // Skip package-qualified variables
    if name.contains("::") {
        return true;
    }

    // Normalize explicit dereference/container syntax before lookup so that
    // `@$ref` resolves to `$ref`, while direct subscripting keeps using the
    // container sigil that the syntax implies.
    let (lookup_sigil, lookup_name) =
        analyzer.resolve_variable_use_target(node, ancestors, context).unwrap_or((sigil, name));
    let (variable_used, is_initialized) =
        analyzer.use_variable_parts_in_context(scope, lookup_sigil, lookup_name, context);

    // Element access names the container: `$ENV{HOME}` reads the builtin `%ENV`,
    // and the last index `$#array` of an empty array is defined (-1).
    if (!variable_used && is_builtin_global(lookup_sigil, lookup_name))
        || (variable_used && name.starts_with('#'))
    {
        return true;
    }

    // Variable not found - check if we should report it
    if !variable_used {
        if strict_vars_mode {
            analyzer.push_undeclared_variable_issue(issues, context, node, sigil, name);
        }
    } else if !is_initialized
        && !is_whole_aggregate_use(node, ancestors, sigil, lookup_sigil)
        && !is_undef_tolerant_use(node, ancestors)
    {
        analyzer.report_or_defer_uninitialized(
            node,
            (sigil, name),
            (lookup_sigil, lookup_name),
            scope,
            ancestors,
            issues,
            context,
        );
    }
    false
}

/// A whole-aggregate use (`@out`, `%h`, `scalar(@out)`, `\%h`) of a bare
/// `my @out;` / `my %h;` reads an empty-but-defined aggregate, which never
/// raises Perl's "Use of uninitialized value" warning (#18765). Element and
/// slice reads (`$a[0]`, `$h{k}`, `@a[0, 1]`) yield `undef` and still warn,
/// so they keep reporting until the aggregate is stored into.
fn is_whole_aggregate_use(
    node: &Node,
    ancestors: &[&Node],
    sigil: &str,
    lookup_sigil: &str,
) -> bool {
    if !matches!(lookup_sigil, "@" | "%") || sigil != lookup_sigil {
        return false;
    }
    !ancestors.last().is_some_and(|parent| match &parent.kind {
        NodeKind::Binary { op, left, .. } => {
            matches!(op.as_str(), "[]" | "{}") && std::ptr::eq(left.as_ref(), node)
        }
        NodeKind::ArraySlice { target, .. }
        | NodeKind::HashSlice { target, .. }
        | NodeKind::KeyValueSlice { target, .. } => std::ptr::eq(target.as_ref(), node),
        _ => false,
    })
}

/// Whether the read is the operand of `defined`, `exists`, `delete` or `undef`,
/// directly or as the container of one element. Those never warn about `undef`.
fn is_undef_tolerant_use(node: &Node, ancestors: &[&Node]) -> bool {
    let mut operand = node;
    for ancestor in ancestors.iter().rev() {
        match &ancestor.kind {
            NodeKind::Binary { op, left, .. }
                // The parser reads `exists $h{x} && ...` as `exists($h{x} && ...)`.
                if matches!(op.as_str(), "[]" | "{}" | "&&" | "||" | "//")
                    && std::ptr::eq(left.as_ref(), operand) =>
            {
                operand = ancestor;
            }
            NodeKind::FunctionCall { name, .. } => {
                return matches!(name.as_str(), "defined" | "exists" | "delete" | "undef");
            }
            _ => return false,
        }
    }
    false
}

/// Split a braced typeglob body into a single simple variable use — one sigil
/// plus a plain identifier (`$x`, `@a`, `%h`) and nothing else.
///
/// Compound computed bodies (`*{$x . $y}`, `*{foo()}`, `*{$h{key}}`) have no
/// single variable name; recording the raw body text as one variable would
/// fabricate a name like `x . $y` and raise a false undeclared-variable
/// diagnostic under strict mode (#15712). This shortcut only applies when the
/// `Typeglob` node carries no structured body child; with one, the child is
/// walked instead (#15731).
fn split_simple_variable_body(body: &str) -> Option<(&str, &str)> {
    let (sigil, var_name) = split_variable_name(body);
    if sigil.is_empty()
        || var_name.is_empty()
        || !var_name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    Some((sigil, var_name))
}

/// Handle `NodeKind::Typeglob`.
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_typeglob<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    name: &str,
    body: Option<&'a Node>,
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
    strict_vars_mode: bool,
) {
    // `Typeglob { name }` stores the name without its leading `*`, unlike the
    // equivalent `Variable { sigil: "*", name }` shape.  Reconstruct the
    // sigil here so typeglob aliases participate in the same scope/use ledger.
    // Brace-delimited names remain dynamic and must not become literal symbols.
    if let Some(body) = body {
        // A structured computed body (`*{$x . $y} = ...`) is authoritative:
        // walk it so each used variable is recorded with its own node —
        // declared variables count as used and undeclared variables earn
        // individual strict-mode issues (#15731). Variables are never
        // synthesized from the raw body text.
        ancestors.push(node);
        analyzer.analyze_node(body, scope, ancestors, issues, context);
        ancestors.pop();
        return;
    }

    if let Some(expression) = name.strip_prefix('{').and_then(|name| name.strip_suffix('}')) {
        // Only a body that is exactly one simple variable (`*{$x}`) is a single
        // recorded use; any other computed body must not be recorded as one
        // fabricated variable name (#15712). This string-level shortcut stays
        // for Typeglob nodes parsed without a structured body child.
        if let Some((sigil, var_name)) = split_simple_variable_body(expression) {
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
        return;
    }

    let (sigil, var_name) = ("*", name);
    if !sigil.is_empty() && !var_name.is_empty() && !var_name.contains("::") {
        analyzer.record_variable_use(scope, false, context, issues, node, sigil, var_name);
    }
}

/// Handle `NodeKind::Readline`.
pub(super) fn handle_readline(
    analyzer: &ScopeAnalyzer,
    node: &Node,
    filehandle: &str,
    scope: &Rc<Scope>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'_>,
    strict_vars_mode: bool,
) {
    let (sigil, var_name) = split_variable_name(filehandle);
    if !sigil.is_empty() && !var_name.is_empty() && !var_name.contains("::") {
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
}

/// Handle `NodeKind::Assignment`.
///
/// Returns `true` if the caller should return early (fast-path scalar assignment handled).
pub(super) fn handle_assignment<'a>(
    analyzer: &ScopeAnalyzer,
    _node: &'a Node,
    lhs: &'a Node,
    rhs: &'a Node,
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) -> bool {
    // Handle assignment: LHS variable becomes initialized
    // First analyze RHS (usages)
    analyzer.analyze_node(rhs, scope, ancestors, issues, context);

    // Optimization: Handle simple scalar assignment directly to avoid double lookup
    // (mark_initialized + analyze_node both perform lookups)
    if let NodeKind::Variable { sigil, name } = &lhs.kind
        && !name.contains("::")
        && !is_builtin_global(sigil, name)
        && analyzer.initialize_and_use_variable_parts_in_context(scope, sigil, name, context)
    {
        return true;
    }

    // Then analyze LHS
    // We need to recursively mark variables as initialized in the LHS structure
    // This handles scalars ($x = 1) and lists (($x, $y) = (1, 2))
    analyzer.mark_initialized(lhs, scope, context);

    // Recurse into LHS to trigger UndeclaredVariable checks
    // Note: 'use_variable' marks as used, which is technically correct for assignment too (write usage)
    analyzer.analyze_node(lhs, scope, ancestors, issues, context);
    // `($x, my $y) = ...` declares `$y` only now.
    analyzer.mark_initialized(lhs, scope, context);
    false
}

/// Handle `NodeKind::Tie`.
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_tie<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    variable: &'a Node,
    package: &'a Node,
    args: &'a [Node],
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) {
    ancestors.push(node);
    // Analyze arguments first
    analyzer.analyze_node(package, scope, ancestors, issues, context);
    for arg in args {
        analyzer.analyze_node(arg, scope, ancestors, issues, context);
    }

    if let NodeKind::VariableDeclaration { .. } = variable.kind {
        // Must analyze declaration FIRST to declare it, then mark initialized
        analyzer.analyze_node(variable, scope, ancestors, issues, context);
        analyzer.mark_initialized(variable, scope, context);
    } else {
        // For existing variables, mark initialized then analyze (usage)
        analyzer.mark_initialized(variable, scope, context);
        analyzer.analyze_node(variable, scope, ancestors, issues, context);
    }

    ancestors.pop();
}

/// Handle `NodeKind::Untie`.
pub(super) fn handle_untie<'a>(
    analyzer: &ScopeAnalyzer,
    node: &'a Node,
    variable: &'a Node,
    scope: &Rc<Scope>,
    ancestors: &mut Vec<&'a Node>,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'a>,
) {
    ancestors.push(node);
    analyzer.analyze_node(variable, scope, ancestors, issues, context);
    ancestors.pop();
}

/// `print WORD;` compiles as "print `$_` to WORD", but unless WORD is a handle
/// in this file it is far more likely a missing quote or a misspelled call.
fn is_output_function(name: &str) -> bool {
    matches!(name, "print" | "printf" | "say")
}

/// Argument positions in which a builtin accepts a bareword filehandle.
fn filehandle_arg_positions(function: &str) -> &'static [usize] {
    match function {
        "close" | "binmode" | "eof" | "fileno" | "seek" | "tell" | "truncate" | "flock"
        | "fcntl" | "ioctl" | "read" | "sysread" | "syswrite" | "sysseek" | "sysopen" | "getc"
        | "readline" | "write" | "select" | "stat" | "lstat" | "chdir" | "open" | "opendir"
        | "readdir" | "closedir" | "rewinddir" | "seekdir" | "telldir" | "socket" | "bind"
        | "connect" | "listen" | "shutdown" | "send" | "recv" | "getsockname" | "getpeername"
        | "getsockopt" | "setsockopt" => &[0],
        "pipe" | "socketpair" | "accept" => &[0, 1],
        _ => &[],
    }
}

/// The text inside the delimiters of a quoted literal, including `q{}`.
fn quoted_text(literal: &str) -> &str {
    let literal = literal.trim_start_matches('q').trim_start();
    let mut chars = literal.chars();
    chars.next();
    chars.next_back();
    chars.as_str()
}

/// Whether `arg` is the mode of an `open` that duplicates the bareword handle
/// after it, as in `open(my $copy, ">&", STDERR)`. Perl allows only these two.
fn is_duplicating_mode(arg: &Node) -> bool {
    matches!(&arg.kind, NodeKind::String { value, .. }
        if matches!(quoted_text(value).trim_end(), ">&" | ">&="))
}

/// Whether strict subs allows a bareword at this position whatever it names:
/// a filehandle slot, an operand of unary minus (`-verbose`), or a word that
/// `=>` quotes.
fn is_legal_bareword_position(
    node: &Node,
    name: &str,
    ancestors: &[&Node],
    context: &AnalysisContext<'_>,
) -> bool {
    let code = context.code;
    // `=>` quotes simple identifiers only; `Foo::Bar => 1` is still an error.
    if !name.contains("::")
        && code.get(node.location.end..).is_some_and(|rest| rest.trim_start().starts_with("=>"))
    {
        return true;
    }

    if context.visible_subs.follows_label_keyword(code, node) {
        return true;
    }

    let mut current = node;
    let mut list_index = None;
    let mut call_args: &[Node] = &[];
    for parent in ancestors.iter().rev() {
        match &parent.kind {
            // Unary minus, or a file test such as `-f HANDLE` or `-d _`.
            NodeKind::Unary { op, .. } => {
                return op.strip_prefix('-').is_some_and(|test| {
                    test.is_empty() || (test.len() == 1 && test.as_bytes()[0].is_ascii_alphabetic())
                });
            }
            NodeKind::Goto { .. } => return true,
            NodeKind::IndirectCall { method, object, args }
                if args.is_empty() && is_output_function(method) =>
            {
                return std::ptr::eq(object.as_ref(), current)
                    && context.visible_subs.is_filehandle(name);
            }
            NodeKind::IndirectCall { object, .. } => return std::ptr::eq(object.as_ref(), current),
            // The argument list of a parenthesized call.
            NodeKind::ArrayLiteral { elements }
                if list_index.is_none()
                    && code.as_bytes().get(parent.location.start) == Some(&b'(') =>
            {
                list_index = elements.iter().position(|element| std::ptr::eq(element, current));
                call_args = elements;
            }
            // `$object isa Some::Class`
            NodeKind::Binary { op, right, .. }
                if op == "isa" && std::ptr::eq(right.as_ref(), current) =>
            {
                return true;
            }
            // `close(FH) || die` parses as `close((FH) || die)`.
            NodeKind::Binary { op, left, .. }
                if std::ptr::eq(left.as_ref(), current)
                    && !op.starts_with(['[', '{', '-'])
                    && op != "." => {}
            NodeKind::Ternary { condition, .. } if std::ptr::eq(condition.as_ref(), current) => {}
            NodeKind::FunctionCall { name: function, args } if is_output_function(function) => {
                return args.len() == 1
                    && list_index.is_none_or(|index| index == 0)
                    && context.visible_subs.is_filehandle(name);
            }
            NodeKind::FunctionCall { name: function, args } => {
                let index = args.iter().position(|arg| std::ptr::eq(arg, current));
                // `chdir(FH) || die` names a handle, but `chdir(WORD || 1)` does not.
                if function == "chdir"
                    && code
                        .get(..node.location.start)
                        .is_some_and(|text| text.trim_end().ends_with('('))
                    && !code
                        .get(node.location.end..)
                        .is_some_and(|text| text.trim_start().starts_with([')', '#']))
                {
                    return false;
                }
                let index = match list_index {
                    Some(inner) if index == Some(0) => Some(inner),
                    _ => {
                        call_args = args;
                        index
                    }
                };
                return index.is_some_and(|index| {
                    filehandle_arg_positions(function).contains(&index)
                        || (function == "open"
                            && index == 2
                            && call_args.get(1).is_some_and(is_duplicating_mode))
                });
            }
            _ => return false,
        }
        current = parent;
    }
    false
}

/// Handle `NodeKind::Identifier`.
///
/// Strict-subs UnquotedBareword applies only to expression-position
/// identifiers. Module-request operands (`require DBI`), autoquoted hash
/// keys, method receivers, known functions, and imported names have a
/// different syntactic or semantic role and are not fed through that check.
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_identifier(
    analyzer: &ScopeAnalyzer,
    node: &Node,
    name: &str,
    issues: &mut Vec<ScopeIssue>,
    context: &AnalysisContext<'_>,
    ancestors: &[&Node],
    pragma_state: &PragmaState,
    strict_subs_mode: bool,
) {
    if !strict_subs_mode {
        return;
    }
    if analyzer.is_require_module_operand(node, ancestors, context.code) {
        return;
    }
    if name == "$_" // implicit target of `s///` and `tr///`
        || name == "__SUB__"
        || is_legal_bareword_position(node, name, ancestors, context)
        || context.may_resolve_bareword(name, node.location.start)
    {
        return;
    }
    // Hybrid check: immediate hash-key / method-receiver, then known
    // functions and imports, then a deeper hash-key walk.
    if analyzer.is_in_hash_key_context(node, ancestors, 1)
        || is_known_function(name)
        || pragma_state.has_builtin_import(name)
        || context.has_imported_bareword(name)
        || analyzer.is_in_hash_key_context(node, ancestors, 10)
    {
        return;
    }
    issues.push(ScopeIssue {
        kind: super::IssueKind::UnquotedBareword,
        variable_name: name.to_string(),
        line: context.get_line(node.location.start),
        range: (node.location.start, node.location.end),
        description: format!("Bareword '{}' not allowed under 'use strict'", name),
    });
}

// ============================================================================
// #16670 — call-observation for `handle_identifier`.
// Integration tests drive `analyze()`; these `--lib` tests invoke the
// production handler directly so RIPR can grip the `strict_subs_mode`
// early return and the UnquotedBareword `issues.push` (hosted receipt
// classified both as no_static_path on this file).
// ============================================================================
#[cfg(test)]
mod tests {
    use super::super::IssueKind;
    use super::{AnalysisContext, PragmaState, ScopeAnalyzer, ScopeIssue, handle_identifier};
    use crate::Parser;
    use crate::ast::{Node, NodeKind};
    use perl_tdd_support::{must, must_some_with};

    fn parse(code: &str) -> Node {
        let mut parser = Parser::new(code);
        must(parser.parse())
    }

    fn identifier_hits<'a>(root: &'a Node, name: &str) -> Vec<(&'a Node, Vec<&'a Node>)> {
        let mut found = Vec::new();
        collect_identifiers(root, name, &mut Vec::new(), &mut found);
        found
    }

    fn collect_identifiers<'a>(
        node: &'a Node,
        name: &str,
        ancestors: &mut Vec<&'a Node>,
        found: &mut Vec<(&'a Node, Vec<&'a Node>)>,
    ) {
        if let NodeKind::Identifier { name: ident } = &node.kind
            && ident == name
        {
            found.push((node, ancestors.clone()));
        }
        ancestors.push(node);
        node.for_each_child(|child| collect_identifiers(child, name, ancestors, found));
        ancestors.pop();
    }

    fn first_named<'a>(root: &'a Node, name: &str) -> (&'a Node, Vec<&'a Node>) {
        must_some_with(
            identifier_hits(root, name).into_iter().next(),
            "expected Identifier with that spelling",
        )
    }

    fn diagnose(code: &str, ident_name: &str, strict_subs_mode: bool) -> Vec<ScopeIssue> {
        let ast = parse(code);
        let analyzer = ScopeAnalyzer::new();
        let (node, ancestors) = first_named(&ast, ident_name);
        let name = must_some_with(
            match &node.kind {
                NodeKind::Identifier { name } => Some(name.as_str()),
                _ => None,
            },
            "first_named must return an Identifier",
        );
        let pragma_map: &[(std::ops::Range<usize>, PragmaState)] = &[];
        let context = AnalysisContext::new(&ast, code, pragma_map);
        let pragma_state = PragmaState::default();
        let mut issues = Vec::new();
        handle_identifier(
            &analyzer,
            node,
            name,
            &mut issues,
            &context,
            &ancestors,
            &pragma_state,
            strict_subs_mode,
        );
        issues
    }

    fn unquoted_barewords(issues: &[ScopeIssue]) -> Vec<&str> {
        issues
            .iter()
            .filter(|issue| issue.kind == IssueKind::UnquotedBareword)
            .map(|issue| issue.variable_name.as_str())
            .collect()
    }

    #[test]
    fn strict_subs_off_does_not_emit_unquoted_bareword() {
        let issues = diagnose("my $x = DBI;", "DBI", false);
        assert!(
            unquoted_barewords(&issues).is_empty(),
            "strict_subs_mode=false must take the early return; got: {issues:?}"
        );
    }

    #[test]
    fn unparenthesized_require_dbi_does_not_emit_unquoted_bareword() {
        let issues = diagnose("require DBI;", "DBI", true);
        assert!(
            unquoted_barewords(&issues).is_empty(),
            "unparenthesized require DBI must skip UnquotedBareword; got: {issues:?}"
        );
    }

    #[test]
    fn expression_dbi_emits_unquoted_bareword() {
        let issues = diagnose("my $x = DBI;", "DBI", true);
        assert_eq!(
            unquoted_barewords(&issues),
            ["DBI"],
            "expression-position DBI under strict must push UnquotedBareword; got: {issues:?}"
        );
    }

    #[test]
    fn parenthesized_require_dbi_emits_unquoted_bareword() {
        let issues = diagnose("require(DBI);", "DBI", true);
        assert_eq!(
            unquoted_barewords(&issues),
            ["DBI"],
            "require(DBI) under strict must still push UnquotedBareword; got: {issues:?}"
        );
    }
}
