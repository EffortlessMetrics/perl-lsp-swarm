//! The file-wide package graph retains edges from both sides of an @ISA
//! assignment. For an ordinary call we can often do better (#20045).

use super::{Node, NodeKind, current_package_at, find_lexical_declaration, find_node_at_offset};
use crate::class_model::{ClassModelBuilder, merge_reopened_class_models};

/// Return the parents and roles in effect at a call in a file that explicitly
/// replaces this package's @ISA. An empty result is authoritative. Return
/// `None` for other packages or when execution order or values are uncertain.
/// `module` supplies the AST of the module selected by the caller, on demand.
pub fn explicit_isa_at_call(
    ast: &Node,
    source: &str,
    offset: usize,
    package: &str,
    module: impl FnOnce() -> Option<Node>,
) -> Option<Vec<String>> {
    let targets_isa = |var: &Node| isa_owner(ast, source, var) == Some(package);
    let mut assignment = None;
    let mut future_assignment = false;
    let mut imports = Vec::new();
    let mut updates = Vec::new();
    let mut uncertain = false;
    let mut stack = vec![(ast, true)];
    while let Some((node, straight_line)) = stack.pop() {
        let before_call = node.location.end <= offset;
        let rhs = match &node.kind {
            // Where a sub is defined does not establish when it runs.
            NodeKind::Subroutine { .. } | NodeKind::Method { .. } | NodeKind::PhaseBlock { .. } => {
                if node.contains_offset(offset) {
                    return None;
                }
                continue;
            }
            NodeKind::Use { module, .. } if matches!(module.as_str(), "base" | "parent") => {
                if current_package_at(ast, node.location.start) == package {
                    imports.push(node);
                }
                continue;
            }
            NodeKind::VariableDeclaration {
                declarator, variable, initializer: Some(rhs), ..
            } if declarator == "our" && targets_isa(variable) => rhs,
            NodeKind::Assignment { lhs, rhs, op } if op == "=" && targets_isa(lhs) => rhs,
            NodeKind::FunctionCall { name, args } if args.first().is_some_and(targets_isa) => {
                if before_call {
                    uncertain |= !straight_line || !matches!(name.as_str(), "push" | "unshift");
                    updates.push((name, &args[1..]));
                }
                continue;
            }
            _ => {
                let direct = straight_line
                    && matches!(
                        node.kind,
                        NodeKind::Program { .. }
                            | NodeKind::Block { .. }
                            | NodeKind::Package { .. }
                            | NodeKind::ExpressionStatement { .. }
                    );
                stack.extend(node.children().into_iter().rev().map(|child| (child, direct)));
                continue;
            }
        };
        if before_call {
            assignment = Some(rhs);
            updates.clear();
            uncertain = !straight_line;
        } else if straight_line && literal_parents(rhs, source).is_some() {
            future_assignment = true;
        }
    }

    if uncertain || (assignment.is_none() && !future_assignment) {
        return None;
    }
    let mut parents = match assignment {
        Some(rhs) => literal_parents(rhs, source)?,
        None => Vec::new(),
    };
    // A runtime assignment supersedes the module and all compile-time
    // `use parent` statements. It does not undo role composition.
    let mut roles = Vec::new();
    if let Some(module) = module() {
        for model in merge_reopened_class_models(&ClassModelBuilder::new().build(&module)) {
            if model.name == package {
                if assignment.is_none() {
                    parents = model.parents;
                }
                roles.extend(model.roles);
            }
        }
    }
    if assignment.is_none() {
        for import in imports {
            for model in ClassModelBuilder::new().build(import) {
                parents.extend(model.parents);
            }
        }
    }
    for (name, args) in updates {
        let mut names = Vec::new();
        for arg in args {
            names.extend(literal_parents(arg, source)?);
        }
        if name == "push" {
            parents.extend(names);
        } else {
            parents.splice(..0, names);
        }
    }
    for model in ClassModelBuilder::new().build(ast) {
        if model.name == package {
            roles.extend(model.roles);
        }
    }
    parents.extend(roles);
    Some(parents)
}

// A bare @ISA can be lexical or refer to an earlier `our` binding that
// survived a package switch. Use the same binding as go-to-declaration.
fn isa_owner<'a>(ast: &'a Node, source: &str, variable: &'a Node) -> Option<&'a str> {
    let NodeKind::Variable { sigil, name } = &variable.kind else { return None };
    if sigil != "@" {
        return None;
    }
    if name != "ISA" {
        return name.strip_suffix("::ISA");
    }
    let mut start = variable.location.start;
    if let Some(binding) = find_lexical_declaration(ast, source, start) {
        start = binding.declaration.0;
        match &find_node_at_offset(ast, start)?.kind {
            NodeKind::VariableDeclaration { declarator, .. }
            | NodeKind::VariableListDeclaration { declarator, .. }
                if declarator == "our" => {}
            _ => return None,
        }
    }
    Some(current_package_at(ast, start))
}

fn literal_parents(node: &Node, source: &str) -> Option<Vec<String>> {
    match &node.kind {
        NodeKind::String { value, .. } => {
            let name = perl_parser_core::parse_quote_operator_content(value, "qq")
                .or_else(|| perl_parser_core::parse_quote_operator_content(value, "q"))
                .unwrap_or_else(|| value.trim_matches(['\'', '"']));
            perl_module::is_lookup_safe_module_name(name).then(|| vec![name.to_owned()])
        }
        // Perl's [] is an array reference, not a list of package names.
        NodeKind::ArrayLiteral { elements }
            if !source.get(node.location.start..)?.starts_with('[') =>
        {
            let mut names = Vec::new();
            for element in elements {
                names.extend(literal_parents(element, source)?);
            }
            Some(names)
        }
        NodeKind::Binary { op, left, right } if op == "," => {
            let mut names = literal_parents(left, source)?;
            names.extend(literal_parents(right, source)?);
            Some(names)
        }
        _ => None,
    }
}
