//! Moo/Moose/Role::Tiny role conflict diagnostics.
//!
//! This lint checks for roles consumed by a class that provide overlapping
//! method names. Roles defined in the same file are resolved from the local
//! [`ClassModel`]; roles defined in other files — and roles reached through
//! transitive composition — are resolved via the `resolve_role_methods`
//! callback. That callback is backed by
//! `SemanticQueries::transitive_role_methods`, which walks `ComposesRole`
//! edges in the `PackageGraphIndex`. The production diagnostics path builds a
//! bounded per-request `PackageGraphIndex` for files that consume roles (via
//! `role_graph_scope::build_role_scoped_package_graph`) and supplies it
//! through `WorkspaceIndex::with_semantic_queries_for_uri_and_graph`, so
//! cross-file and transitive detection are live in the running server.
//!
//! The workspace is keyed by package name, so several files may define a package
//! with the same name (common in test suites). When the open file defines a role
//! itself, that definition decides which methods the role has; same-named
//! packages in other files contribute nothing to it.
//!
//! An unresolved role (external, dynamically composed, or simply not indexed)
//! contributes no methods and therefore cannot create a conflict: the lint
//! stays conservative and never guesses.

use std::collections::{HashMap, HashSet};

use super::super::internal_types::Diagnostic;
use perl_diagnostics::codes::DiagnosticCode;
use perl_diagnostics::codes::DiagnosticSeverity;
use perl_parser_core::ast::{Node, NodeKind};
use perl_semantic_analyzer::{
    class_model::{ClassModel, ClassModelBuilder, merge_reopened_class_models},
    symbol::{SymbolKind, SymbolTable},
};

/// Check for Moo/Moose/Role::Tiny role method conflicts.
///
/// `resolve_role_methods` maps a role package name to the `(method_name,
/// origin_role)` pairs it provides transitively (including through composed
/// roles), where `origin_role` is the package that actually *defines* the
/// method. In production it is backed by
/// `SemanticQueries::transitive_role_methods`; it returns an empty vec for
/// roles that cannot be resolved, which keeps detection conservative. Pass a
/// closure returning `Vec::new()` to restrict the lint to same-file analysis
/// (e.g. when no workspace index is available).
///
/// A method only conflicts when two or more consumed roles provide it from
/// **different** origins. Two roles that both pull the same method in from a
/// shared ancestor role (diamond composition) resolve it to a single origin —
/// that is the *same* method, and Perl does not treat it as a conflict.
pub fn check_role_conflicts(
    node: &Node,
    symbol_table: &SymbolTable,
    resolve_role_methods: &dyn Fn(&str) -> Vec<(String, String)>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let (role_segments, class_models): (Vec<ClassModel>, Vec<ClassModel>) =
        ClassModelBuilder::new()
            .build(node)
            .into_iter()
            .filter(|model| package_kind(symbol_table, &model.name).is_some())
            .partition(|model| package_kind(symbol_table, &model.name) == Some(SymbolKind::Role));
    let local_roles = LocalRoles::new(&role_segments, node);

    for class_model in class_models {
        if class_model.roles.is_empty() {
            continue;
        }

        let class_methods = provided_method_names(&class_model);
        // Per method name: the distinct consuming roles that provide it (in
        // `with`-clause order, for a stable message/anchor) and the set of
        // distinct origin packages those providers resolve it to.
        let mut method_consumers: HashMap<String, Vec<String>> = HashMap::new();
        let mut method_origins: HashMap<String, HashSet<String>> = HashMap::new();
        let mut seen_roles = HashSet::new();

        for role_name in &class_model.roles {
            if !seen_roles.insert(role_name.clone()) {
                continue;
            }

            let role_method_origins = local_roles.method_origins(role_name, resolve_role_methods);

            for (method, origin) in role_method_origins {
                // `role_method_origins` is keyed by method, and `seen_roles`
                // guarantees each role is processed once, so `(method, role)`
                // is unique here — push directly, no membership scan needed.
                method_consumers.entry(method.clone()).or_default().push(role_name.clone());
                method_origins.entry(method).or_default().insert(origin);
            }
        }

        for (method_name, providers) in method_consumers {
            // Need at least two distinct consuming roles, and the class must
            // not resolve the method itself.
            if providers.len() < 2 || class_methods.contains(&method_name) {
                continue;
            }

            // ...and those providers must resolve the method to at least two
            // distinct origins. A single shared origin (diamond composition)
            // is the same method, not a conflict.
            if method_origins.get(&method_name).map(|origins| origins.len()).unwrap_or(0) < 2 {
                continue;
            }

            let Some(location) = role_anchor_location(symbol_table, &providers) else {
                continue;
            };

            diagnostics.push(Diagnostic {
                range: location,
                severity: DiagnosticSeverity::Warning,
                code: Some(DiagnosticCode::RoleConflict.as_str().to_string()),
                message: build_message(&class_model.name, &method_name, &providers),
                related_information: Vec::new(),
                tags: Vec::new(),
                fixable: false,
                critic_observation: None,
                suggestion: Some(format!(
                    "Define `{method_name}` in `{}` or remove one of the conflicting roles.",
                    class_model.name
                )),
            });
        }
    }
}

/// The roles defined in the open file, with reopened packages combined.
struct LocalRoles {
    models: HashMap<String, ClassModel>,
    /// Methods generated by each role's `has` declarations, over every segment
    /// of the package.
    attribute_methods: HashMap<String, HashSet<String>>,
}

impl LocalRoles {
    fn new(segments: &[ClassModel], ast: &Node) -> Self {
        let writers = if segments.is_empty() { Vec::new() } else { declared_writers(ast) };
        let mut attribute_methods: HashMap<String, HashSet<String>> = HashMap::new();
        for model in segments {
            let names = attribute_methods.entry(model.name.clone()).or_default();
            for attribute in &model.attributes {
                names.insert(attribute.name.clone());
                names.insert(attribute.accessor_name.clone());
                names.extend(attribute.predicate.clone());
                names.extend(attribute.clearer.clone());
                let declaration = attribute.location;
                names.extend(
                    writers
                        .iter()
                        .filter(|(offset, _)| (declaration.start..declaration.end).contains(offset))
                        .map(|(_, writer)| writer.clone()),
                );
            }
        }
        let models = merge_reopened_class_models(segments)
            .into_iter()
            .map(|model| (model.name.clone(), model))
            .collect();
        Self { models, attribute_methods }
    }

    /// Map each method that `role_name` provides to the package that defines it.
    ///
    /// The role comes before the roles it composes, so its own definition wins.
    /// For a role defined in the open file the resolver is only asked about
    /// methods its own `has` declarations generate: the workspace may hold an
    /// unrelated package with the same name, whose methods it cannot tell apart.
    fn method_origins(
        &self,
        role_name: &str,
        resolve_role_methods: &dyn Fn(&str) -> Vec<(String, String)>,
    ) -> HashMap<String, String> {
        let mut origins: HashMap<String, String> = HashMap::new();
        let mut visited: HashSet<&str> = HashSet::new();
        let mut pending: Vec<&str> = vec![role_name];

        while let Some(role) = pending.pop() {
            if !visited.insert(role) {
                continue;
            }
            let resolved = resolve_role_methods(role);
            let Some(model) = self.models.get(role) else {
                for (method, origin) in resolved {
                    origins.entry(method).or_insert(origin);
                }
                continue;
            };

            for method in provided_method_names(model) {
                origins.entry(method).or_insert_with(|| role.to_string());
            }
            let generated = self.attribute_methods.get(role);
            for (method, origin) in resolved {
                if origin == role && generated.is_some_and(|names| names.contains(&method)) {
                    origins.entry(method).or_insert(origin);
                }
            }
            pending.extend(model.roles.iter().rev().map(String::as_str));
        }

        origins
    }
}

/// The method named by each `has ... => (writer => 'name')` option in the file,
/// with the offset of the option. [`ClassModel`] attributes do not record it.
fn declared_writers(ast: &Node) -> Vec<(usize, String)> {
    let mut writers = Vec::new();
    let mut pending = vec![ast];
    while let Some(node) = pending.pop() {
        if let NodeKind::HashLiteral { pairs } = &node.kind {
            for (key, value) in pairs {
                if literal_name(key) == Some("writer")
                    && let Some(name) = literal_name(value)
                {
                    writers.push((key.location.start, name.to_string()));
                }
            }
        }
        pending.extend(node.children());
    }
    writers
}

fn literal_name(node: &Node) -> Option<&str> {
    match &node.kind {
        NodeKind::String { value, .. } => Some(value.trim_matches(['\'', '"'])),
        NodeKind::Identifier { name } => Some(name),
        _ => None,
    }
}

fn package_kind(symbol_table: &SymbolTable, package_name: &str) -> Option<SymbolKind> {
    symbol_table.symbols.get(package_name)?.iter().find_map(|symbol| match symbol.kind {
        SymbolKind::Class | SymbolKind::Role => Some(symbol.kind),
        _ => None,
    })
}

fn provided_method_names(model: &ClassModel) -> HashSet<String> {
    model.methods.iter().chain(model.adjusts.iter()).map(|method| method.name.clone()).collect()
}

fn role_anchor_location(
    symbol_table: &SymbolTable,
    role_names: &[String],
) -> Option<(usize, usize)> {
    for role_name in role_names {
        if let Some(reference) = symbol_table.references.get(role_name).and_then(|references| {
            references.iter().find(|reference| reference.kind == SymbolKind::Role)
        }) {
            return Some((reference.location.start, reference.location.end));
        }
    }

    None
}

fn build_message(class_name: &str, method_name: &str, role_names: &[String]) -> String {
    let role_list = format_role_list(role_names);
    let provider_verb = if role_names.len() == 2 { "both provide" } else { "all provide" };
    format!("Roles {role_list} {provider_verb} method `{method_name}` consumed by `{class_name}`")
}

fn format_role_list(role_names: &[String]) -> String {
    match role_names {
        [] => String::from(""),
        [single] => format!("`{single}`"),
        [first, second] => format!("`{first}` and `{second}`"),
        many => {
            let mut parts: Vec<String> =
                many[..many.len() - 1].iter().map(|name| format!("`{name}`")).collect();
            parts.push(format!("and `{}`", many[many.len() - 1]));
            parts.join(", ")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use perl_parser::Parser;
    use perl_semantic_analyzer::analysis::symbol::SymbolExtractor;
    use perl_tdd_support::{must, must_some};

    /// Same-file analysis only: the workspace resolver returns no methods, so
    /// only roles defined in `source` participate.
    fn role_conflict_diags(source: &str) -> Vec<Diagnostic> {
        role_conflict_diags_with_resolver(source, &|_| Vec::new())
    }

    /// Analysis with a caller-supplied role→methods resolver, simulating the
    /// workspace-backed `SemanticQueries::transitive_role_methods` for roles
    /// that live outside `source`. The resolver yields `(method, origin_role)`
    /// pairs.
    fn role_conflict_diags_with_resolver(
        source: &str,
        resolve_role_methods: &dyn Fn(&str) -> Vec<(String, String)>,
    ) -> Vec<Diagnostic> {
        let ast = must(Parser::new(source).parse());
        let symbol_table = SymbolExtractor::new_with_source(source).extract(&ast);
        let mut diagnostics = Vec::new();
        check_role_conflicts(&ast, &symbol_table, resolve_role_methods, &mut diagnostics);
        diagnostics
    }

    fn has_code(diags: &[Diagnostic], code: &str) -> bool {
        diags.iter().any(|d| d.code.as_deref() == Some(code))
    }

    #[test]
    fn two_roles_with_same_method_fires_pl303() {
        let source = r#"
package MyRole::Greet;
use Moo::Role;
sub greet { return "hello" }

package MyRole::Welcome;
use Moo::Role;
sub greet { return "welcome" }

package MyClass;
use Moo;
with 'MyRole::Greet', 'MyRole::Welcome';
"#;
        let diags = role_conflict_diags(source);
        assert!(
            has_code(&diags, "PL303"),
            "two roles with same method should fire PL303: {diags:?}"
        );
    }

    #[test]
    fn class_overriding_conflicting_method_suppresses_pl303() {
        let source = r#"
package MyRole::Greet;
use Moo::Role;
sub greet { return "hello" }

package MyRole::Welcome;
use Moo::Role;
sub greet { return "welcome" }

package MyClass;
use Moo;
with 'MyRole::Greet', 'MyRole::Welcome';
sub greet { return "my custom greeting" }
"#;
        let diags = role_conflict_diags(source);
        assert!(
            !has_code(&diags, "PL303"),
            "class providing its own `greet` should suppress PL303: {diags:?}"
        );
    }

    #[test]
    fn roles_with_non_overlapping_methods_no_pl303() {
        let source = r#"
package MyRole::Greet;
use Moo::Role;
sub greet { return "hello" }

package MyRole::Farewell;
use Moo::Role;
sub farewell { return "goodbye" }

package MyClass;
use Moo;
with 'MyRole::Greet', 'MyRole::Farewell';
"#;
        let diags = role_conflict_diags(source);
        assert!(
            !has_code(&diags, "PL303"),
            "non-overlapping role methods should not fire PL303: {diags:?}"
        );
    }

    #[test]
    fn single_role_consumed_no_pl303() {
        let source = r#"
package MyRole::Greet;
use Moo::Role;
sub greet { return "hello" }

package MyClass;
use Moo;
with 'MyRole::Greet';
"#;
        let diags = role_conflict_diags(source);
        assert!(
            !has_code(&diags, "PL303"),
            "single role consumption should not fire PL303: {diags:?}"
        );
    }

    #[test]
    fn three_roles_all_with_same_method_fires_pl303() {
        let source = r#"
package MyRole::A;
use Moo::Role;
sub process { return "A" }

package MyRole::B;
use Moo::Role;
sub process { return "B" }

package MyRole::C;
use Moo::Role;
sub process { return "C" }

package MyClass;
use Moo;
with 'MyRole::A', 'MyRole::B', 'MyRole::C';
"#;
        let diags = role_conflict_diags(source);
        assert!(
            has_code(&diags, "PL303"),
            "three roles with the same method should fire PL303: {diags:?}"
        );
    }

    #[test]
    fn diagnostic_message_names_conflicting_method() {
        let source = r#"
package MyRole::A;
use Moo::Role;
sub run { 1 }

package MyRole::B;
use Moo::Role;
sub run { 1 }

package MyClass;
use Moo;
with 'MyRole::A', 'MyRole::B';
"#;
        let diags = role_conflict_diags(source);
        let pl303 = must_some(diags.iter().find(|d| d.code.as_deref() == Some("PL303")));
        let msg = &pl303.message;
        assert!(msg.contains("run"), "message should name the conflicting method `run`: {msg}");
    }

    #[test]
    fn class_without_any_roles_no_pl303() {
        let source = r#"
package MyClass;
use Moo;
sub greet { "hello" }
"#;
        let diags = role_conflict_diags(source);
        assert!(!has_code(&diags, "PL303"), "class with no roles should not fire PL303: {diags:?}");
    }

    #[test]
    fn plain_package_without_oo_framework_no_pl303() {
        let source = r#"
package MyPackage;
sub greet { "hello" }
"#;
        let diags = role_conflict_diags(source);
        assert!(
            !has_code(&diags, "PL303"),
            "plain package without Moo/Moose should not fire PL303: {diags:?}"
        );
    }

    #[test]
    fn pl303_diagnostic_includes_suggestion() {
        let source = r#"
package MyRole::A;
use Moo::Role;
sub handle { 1 }

package MyRole::B;
use Moo::Role;
sub handle { 1 }

package MyClass;
use Moo;
with 'MyRole::A', 'MyRole::B';
"#;
        let diags = role_conflict_diags(source);
        let pl303 = must_some(diags.iter().find(|d| d.code.as_deref() == Some("PL303")));
        assert!(pl303.suggestion.is_some(), "PL303 should include a resolution suggestion");
    }

    #[test]
    fn moose_role_conflict_also_fires_pl303() {
        let source = r#"
package MyRole::A;
use Moose::Role;
sub serialize { 1 }

package MyRole::B;
use Moose::Role;
sub serialize { 1 }

package MyClass;
use Moose;
with 'MyRole::A', 'MyRole::B';
"#;
        let diags = role_conflict_diags(source);
        assert!(
            has_code(&diags, "PL303"),
            "Moose::Role conflict should also fire PL303: {diags:?}"
        );
    }

    // ── Cross-file / transitive resolution (workspace-backed resolver) ──

    /// Build a resolver from a fixed role→`(method, origin)` map, mimicking the
    /// workspace index returning transitive `(method_name, origin_role)` sets
    /// for roles defined elsewhere. The `origin` identifies the package that
    /// actually defines the method, which is how the lint tells a real conflict
    /// (different origins) from a diamond composition (one shared origin).
    fn map_resolver(entries: &[(&str, &[(&str, &str)])]) -> impl Fn(&str) -> Vec<(String, String)> {
        let map: HashMap<String, Vec<(String, String)>> = entries
            .iter()
            .map(|(role, methods)| {
                (
                    role.to_string(),
                    methods.iter().map(|(m, o)| (m.to_string(), o.to_string())).collect(),
                )
            })
            .collect();
        move |role: &str| map.get(role).cloned().unwrap_or_default()
    }

    #[test]
    fn cross_file_roles_with_same_method_fire_pl303() {
        // Neither role is defined in this file; both are resolved via the
        // workspace resolver, and both provide `greet`.
        let source = r#"
package MyClass;
use Moo;
with 'RemoteRole::Greet', 'RemoteRole::Welcome';
"#;
        // Each role defines its own `greet` (distinct origins) → real conflict.
        let resolver = map_resolver(&[
            ("RemoteRole::Greet", &[("greet", "RemoteRole::Greet")]),
            ("RemoteRole::Welcome", &[("greet", "RemoteRole::Welcome")]),
        ]);
        let diags = role_conflict_diags_with_resolver(source, &resolver);
        assert!(
            has_code(&diags, "PL303"),
            "cross-file roles both defining their own `greet` should fire PL303: {diags:?}"
        );
    }

    #[test]
    fn cross_file_roles_non_overlapping_no_pl303() {
        let source = r#"
package MyClass;
use Moo;
with 'RemoteRole::Greet', 'RemoteRole::Farewell';
"#;
        let resolver = map_resolver(&[
            ("RemoteRole::Greet", &[("greet", "RemoteRole::Greet")]),
            ("RemoteRole::Farewell", &[("farewell", "RemoteRole::Farewell")]),
        ]);
        let diags = role_conflict_diags_with_resolver(source, &resolver);
        assert!(
            !has_code(&diags, "PL303"),
            "cross-file roles with disjoint methods should not fire PL303: {diags:?}"
        );
    }

    #[test]
    fn cross_file_conflict_suppressed_when_class_defines_method() {
        let source = r#"
package MyClass;
use Moo;
with 'RemoteRole::Greet', 'RemoteRole::Welcome';
sub greet { "mine" }
"#;
        let resolver = map_resolver(&[
            ("RemoteRole::Greet", &[("greet", "RemoteRole::Greet")]),
            ("RemoteRole::Welcome", &[("greet", "RemoteRole::Welcome")]),
        ]);
        let diags = role_conflict_diags_with_resolver(source, &resolver);
        assert!(
            !has_code(&diags, "PL303"),
            "class defining `greet` should suppress the cross-file conflict: {diags:?}"
        );
    }

    #[test]
    fn mixed_same_file_and_cross_file_roles_conflict() {
        // MyRole::Local is defined in-file; RemoteRole::Greet is cross-file.
        // Both provide `greet`.
        let source = r#"
package MyRole::Local;
use Moo::Role;
sub greet { "local" }

package MyClass;
use Moo;
with 'MyRole::Local', 'RemoteRole::Greet';
"#;
        // Local role's `greet` origin is itself; the remote role defines its
        // own `greet` — distinct origins, so a real conflict.
        let resolver = map_resolver(&[("RemoteRole::Greet", &[("greet", "RemoteRole::Greet")])]);
        let diags = role_conflict_diags_with_resolver(source, &resolver);
        assert!(
            has_code(&diags, "PL303"),
            "same-file role and cross-file role both providing `greet` should conflict: {diags:?}"
        );
    }

    #[test]
    fn transitive_role_methods_participate_in_conflict() {
        // The resolver already returns the *transitive* method set for each
        // role (that traversal happens in the workspace layer). RemoteRole::A
        // transitively provides `run` via a composed role (origin
        // RemoteRole::A::Base); RemoteRole::B defines `run` itself. The origins
        // differ, so it is a genuine conflict.
        let source = r#"
package MyClass;
use Moo;
with 'RemoteRole::A', 'RemoteRole::B';
"#;
        let resolver = map_resolver(&[
            // `run` contributed through transitive composition (distinct origin).
            ("RemoteRole::A", &[("run", "RemoteRole::A::Base")]),
            ("RemoteRole::B", &[("run", "RemoteRole::B")]),
        ]);
        let diags = role_conflict_diags_with_resolver(source, &resolver);
        assert!(
            has_code(&diags, "PL303"),
            "transitively-provided overlapping method with distinct origins should fire PL303: {diags:?}"
        );
    }

    #[test]
    fn unresolved_cross_file_roles_stay_conservative() {
        // Two roles consumed but neither can be resolved (resolver returns
        // empty, e.g. external/dynamic roles). No conflict may be guessed.
        let source = r#"
package MyClass;
use Moo;
with 'External::Unknown::A', 'External::Unknown::B';
"#;
        let diags = role_conflict_diags_with_resolver(source, &|_| Vec::new());
        assert!(
            !has_code(&diags, "PL303"),
            "unresolved external roles must not produce a guessed conflict: {diags:?}"
        );
    }

    #[test]
    fn single_cross_file_provider_no_conflict() {
        // Only one of the two consumed roles provides `run`; not a conflict.
        let source = r#"
package MyClass;
use Moo;
with 'RemoteRole::A', 'RemoteRole::B';
"#;
        let resolver = map_resolver(&[("RemoteRole::A", &[("run", "RemoteRole::A")])]);
        let diags = role_conflict_diags_with_resolver(source, &resolver);
        assert!(
            !has_code(&diags, "PL303"),
            "a method provided by only one role is not a conflict: {diags:?}"
        );
    }

    #[test]
    fn diamond_shared_origin_method_is_not_a_conflict() {
        // Both consumed roles pull `run` in from the SAME shared ancestor role
        // (RemoteRole::Shared) — a diamond composition. Perl composes this
        // without error because it is the same method reached two ways. The
        // resolver reports the same origin for both, so PL303 must NOT fire.
        //
        // This is the regression guard for the false positive that a bare
        // method-name union (no provenance) would produce.
        let source = r#"
package MyClass;
use Moo;
with 'RemoteRole::A', 'RemoteRole::B';
"#;
        let resolver = map_resolver(&[
            ("RemoteRole::A", &[("run", "RemoteRole::Shared")]),
            ("RemoteRole::B", &[("run", "RemoteRole::Shared")]),
        ]);
        let diags = role_conflict_diags_with_resolver(source, &resolver);
        assert!(
            !has_code(&diags, "PL303"),
            "a method both roles inherit from one shared ancestor role is not a conflict: {diags:?}"
        );
    }

    // ── Same-named packages in other files ──

    #[test]
    fn local_role_ignores_same_named_role_in_another_file() {
        let source = r#"
package Foo::Role;
use Moose::Role;

package Bar::Role;
use Moose::Role;

package FooBar;
use Moose;
with 'Foo::Role', 'Bar::Role';
"#;
        let resolver = map_resolver(&[
            ("Foo::Role", &[("foo", "Foo::Role"), ("run", "Other::Base")]),
            ("Bar::Role", &[("foo", "Bar::Role"), ("run", "Bar::Role")]),
        ]);
        let diags = role_conflict_diags_with_resolver(source, &resolver);
        assert!(
            !has_code(&diags, "PL303"),
            "roles defined empty in this file must not take methods from other files: {diags:?}"
        );
    }

    #[test]
    fn one_local_role_ignores_same_named_role_but_remote_role_still_counts() {
        let source = r#"
package MyRole::Local;
use Moo::Role;
sub greet { 1 }

package MyClass;
use Moo;
with 'MyRole::Local', 'RemoteRole::Greet';
"#;
        let resolver = map_resolver(&[
            ("MyRole::Local", &[("greet", "MyRole::Local"), ("part", "MyRole::Local")]),
            ("RemoteRole::Greet", &[("greet", "RemoteRole::Greet"), ("part", "RemoteRole::Greet")]),
        ]);
        let diags = role_conflict_diags_with_resolver(source, &resolver);
        let messages: Vec<&str> = diags.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(
            messages,
            [
                "Roles `MyRole::Local` and `RemoteRole::Greet` both provide method `greet` consumed by `MyClass`"
            ],
        );
    }

    #[test]
    fn local_role_still_provides_methods_of_the_roles_it_composes() {
        // MyRole::Outer composes one role from this file and one from another.
        let source = r#"
package MyRole::Inner;
use Moo::Role;
sub near { 1 }

package MyRole::Outer;
use Moo::Role;
with 'MyRole::Inner', 'RemoteRole::Base';

package MyRole::Other;
use Moo::Role;
sub near { 2 }
sub far { 2 }

package MyClass;
use Moo;
with 'MyRole::Outer', 'MyRole::Other';
"#;
        let resolver = map_resolver(&[("RemoteRole::Base", &[("far", "RemoteRole::Base")])]);
        let diags = role_conflict_diags_with_resolver(source, &resolver);
        assert_eq!(diags.len(), 2, "`near` and `far` both conflict: {diags:?}");
    }

    #[test]
    fn local_diamond_composition_is_not_a_conflict() {
        let source = r#"
package MyRole::Shared;
use Moo::Role;
sub run { 1 }

package MyRole::A;
use Moo::Role;
with 'MyRole::Shared';

package MyRole::B;
use Moo::Role;
with 'MyRole::Shared';

package MyClass;
use Moo;
with 'MyRole::A', 'MyRole::B';
"#;
        let diags = role_conflict_diags(source);
        assert!(!has_code(&diags, "PL303"), "one shared origin is not a conflict: {diags:?}");
    }

    #[test]
    fn local_attribute_accessors_still_conflict() {
        let source = r#"
package MyRole::A;
use Moo::Role;
has name => (is => 'ro', predicate => 1);

package MyRole::B;
use Moo::Role;
sub name { 1 }
sub has_name { 1 }

package MyClass;
use Moo;
with 'MyRole::A', 'MyRole::B';
"#;
        let resolver =
            map_resolver(&[("MyRole::A", &[("name", "MyRole::A"), ("has_name", "MyRole::A")])]);
        let diags = role_conflict_diags_with_resolver(source, &resolver);
        assert_eq!(diags.len(), 2, "generated accessors take part in conflicts: {diags:?}");
    }

    #[test]
    fn local_writer_methods_still_conflict() {
        let source = r#"
package MyRole::A;
use Moo::Role;
has foo => (is => 'ro', writer => 'put');
has [qw(bar baz)] => ('is' => 'ro', "writer" => "store");

package MyRole::B;
use Moo::Role;
has other => (is => 'ro', writer => 'put');
sub store { 1 }
sub elsewhere { 1 }

package MyClass;
use Moo;
with 'MyRole::A', 'MyRole::B';
"#;
        // `elsewhere` stands for a method of an unrelated MyRole::A.
        let resolver = map_resolver(&[
            (
                "MyRole::A",
                &[("put", "MyRole::A"), ("store", "MyRole::A"), ("elsewhere", "MyRole::A")],
            ),
            ("MyRole::B", &[("put", "MyRole::B")]),
        ]);
        let diags = role_conflict_diags_with_resolver(source, &resolver);
        let mut messages: Vec<&str> = diags.iter().map(|d| d.message.as_str()).collect();
        messages.sort_unstable();
        assert_eq!(messages.len(), 2, "writers take part in conflicts: {messages:?}");
        assert!(messages[0].contains("`put`"), "{messages:?}");
        assert!(messages[1].contains("`store`"), "{messages:?}");
    }

    #[test]
    fn reopened_local_role_keeps_methods_of_every_segment() {
        let source = r#"
package MyRole::A;
use Moo::Role;
sub run { 1 }

package MyRole::B;
use Moo::Role;
sub run { 2 }

package MyRole::A;
sub other { 1 }

package MyClass;
use Moo;
with 'MyRole::A', 'MyRole::B';
"#;
        let diags = role_conflict_diags(source);
        assert!(has_code(&diags, "PL303"), "`run` is in both roles: {diags:?}");
    }
}
