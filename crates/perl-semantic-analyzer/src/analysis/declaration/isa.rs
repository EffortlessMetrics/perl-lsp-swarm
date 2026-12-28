//! The file-wide package graph retains edges from both sides of an @ISA
//! assignment. For an ordinary call we can often do better (#20045).

use super::{Node, NodeKind, current_package_at, find_lexical_declaration, find_node_at_offset};
use crate::class_model::{ClassModelBuilder, MethodResolutionOrder, merge_reopened_class_models};

/// Return the parents, roles and lookup order at a call in a file that explicitly
/// replaces this package's @ISA. An empty result is authoritative. Return
/// `None` for other packages or when execution order or values are uncertain.
/// `module` supplies the AST of the module selected by the caller, on demand.
pub fn explicit_isa_at_call(
    ast: &Node,
    source: &str,
    offset: usize,
    package: &str,
    module: impl FnOnce() -> Option<Node>,
) -> Option<(Vec<String>, MethodResolutionOrder)> {
    // A qualified sub call (Pkg::foo()) is not a method dispatch.
    let call = find_node_at_offset(ast, offset)?;
    let NodeKind::MethodCall { object, method, .. } = &call.kind else { return None };
    // A variable whose name resembles a package says nothing about its class.
    let NodeKind::Identifier { name: receiver } = &object.kind else { return None };
    if !super::method_call_cursor_names_call(source, call, object, method, offset) {
        return None;
    }
    let targets_isa = |var: &Node| isa_owner(ast, source, var) == Some(package);
    let mut assignment = None;
    let mut future_assignment = false;
    let mut imports = Vec::new();
    let mut load = None;
    let mut updates = Vec::new();
    let mut uncertain = false;
    let mut stack = vec![(ast, true)];
    while let Some((node, straight_line)) = stack.pop() {
        let before_call = node.location.end <= offset;
        let rhs = match &node.kind {
            NodeKind::Program { statements } | NodeKind::Block { statements } => {
                // Writes after a local declaration die at this block's end.
                // Don't infer the value inside a dynamic scope.
                let mut active = statements.as_slice();
                if let Some(i) = statements.iter().position(|stmt| {
                    let NodeKind::VariableDeclaration { declarator, variable, .. } = &stmt.kind
                    else {
                        return false;
                    };
                    declarator == "local"
                        && targets_isa(match &variable.kind {
                            NodeKind::Assignment { lhs, .. } => lhs,
                            _ => variable,
                        })
                }) {
                    if node.contains_offset(offset) && statements[i].location.start <= offset {
                        return None;
                    }
                    active = &statements[..i];
                }
                stack.extend(active.iter().rev().map(|stmt| (stmt, straight_line)));
                continue;
            }
            // Where a sub is defined does not establish when it runs.
            NodeKind::Subroutine { .. } | NodeKind::Method { .. } | NodeKind::PhaseBlock { .. } => {
                if node.contains_offset(offset) {
                    return None;
                }
                continue;
            }
            NodeKind::Use { module, .. } if module.split_whitespace().next() == Some(package) => {
                load.get_or_insert(imports.len());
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
            NodeKind::VariableListDeclaration {
                declarator,
                variables,
                initializer: Some(rhs),
                ..
            } if declarator == "our" && variables.iter().any(targets_isa) => {
                if variables.len() != 1 {
                    uncertain |= before_call;
                    continue;
                }
                rhs
            }
            NodeKind::Assignment { lhs, rhs, op }
                if targets_isa(lhs)
                    || matches!(&lhs.kind, NodeKind::ArrayLiteral { elements } if elements.iter().any(targets_isa)) =>
            {
                if op != "="
                    || !matches!(&lhs.kind, NodeKind::Variable { sigil, .. } if sigil == "@")
                {
                    // A slice or element write invalidates the previous list.
                    uncertain |= before_call;
                    continue;
                }
                rhs
            }
            NodeKind::FunctionCall { name, args }
                if matches!(
                    name.as_str(),
                    "push" | "unshift" | "splice" | "pop" | "shift" | "undef" | "delete"
                ) =>
            {
                // push(@ISA, ...) wraps the arguments in one list node.
                let args = match args.as_slice() {
                    [Node { kind: NodeKind::ArrayLiteral { elements }, .. }] => elements,
                    _ => args,
                };
                if before_call && args.first().is_some_and(targets_isa) {
                    uncertain |= !straight_line || !matches!(name.as_str(), "push" | "unshift");
                    updates.push((name, &args[1..]));
                }
                continue;
            }
            _ => {
                let direct = straight_line
                    && matches!(
                        node.kind,
                        NodeKind::Package { .. } | NodeKind::ExpressionStatement { .. }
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
    // Compile-time imports can fall on either side of a module that
    // replaces @ISA. Let the existing package merger decide their effect.
    let (early, late) = imports.split_at(load.unwrap_or_default());
    let module = module();
    let mut segments = Vec::new();
    for part in early.iter().copied().chain(module.as_ref()).chain(late.iter().copied()) {
        for mut model in ClassModelBuilder::new().build(part) {
            if matches!(part.kind, NodeKind::Use { .. }) {
                // The isolated import has no enclosing package node.
                model.name = package.to_owned();
            }
            if model.name == package {
                segments.push(model);
            }
        }
    }
    let mut roles = Vec::new();
    let mut order = MethodResolutionOrder::Dfs;
    for model in merge_reopened_class_models(&segments) {
        if receiver == package {
            order = model.mro;
        }
        // A runtime assignment supersedes compile-time parents, even if
        // empty. It doesn't undo role composition.
        if assignment.is_none() {
            parents = model.parents;
        }
        roles.extend(model.roles);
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
    // The receiver chooses the search order, including when the reset
    // happened on an ancestor. Inspect pragmas in their statement lists.
    for model in ClassModelBuilder::new().build(ast) {
        if model.name == *receiver && model.mro_explicit {
            order = model.mro;
        }
        if model.name == package {
            roles.extend(model.roles);
        }
    }
    parents.extend(roles);
    Some((parents, order))
}

// A bare @ISA can be lexical or refer to an earlier `our` binding that
// survived a package switch. Use the same binding as go-to-declaration.
fn isa_owner<'a>(ast: &'a Node, source: &str, variable: &'a Node) -> Option<&'a str> {
    let (variable, expected) = match &variable.kind {
        NodeKind::ArraySlice { target, .. } => (target.as_ref(), "@"),
        NodeKind::Binary { op, left, .. } if op == "[]" => (left.as_ref(), "$"),
        _ => (variable, "@"),
    };
    let NodeKind::Variable { sigil, name } = &variable.kind else { return None };
    let name = if sigil == expected {
        name.as_str()
    } else if sigil == "$" && expected == "@" {
        name.strip_prefix('#')?
    } else {
        return None;
    };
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
                .or_else(|| value.strip_prefix('\'')?.strip_suffix('\''))
                .or_else(|| value.strip_prefix('"')?.strip_suffix('"'))
                .unwrap_or(value);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replacement_preserves_the_selected_method_order() -> Result<(), Box<dyn std::error::Error>>
    {
        let source = "package Mid; use mro 'c3'; our @ISA = ('Other','Extra'); Mid->marker();";
        let ast = crate::Parser::new(source).parse()?;
        let offset = source.find("marker").ok_or("missing method")?;
        assert_eq!(
            explicit_isa_at_call(&ast, source, offset, "Mid", || None),
            Some((vec!["Other".into(), "Extra".into()], MethodResolutionOrder::C3))
        );
        Ok(())
    }

    #[test]
    fn an_uncertain_write_invalidates_an_earlier_literal_list()
    -> Result<(), Box<dyn std::error::Error>> {
        for update in [
            "@ISA = ('Base', $var)",
            "push(@ISA, $var)",
            "$ISA[0] = $var",
            "@ISA[0] = ($var)",
            "our ($v, @ISA) = @values",
            "@ISA = () if $var",
            "shift @ISA",
            "undef(@ISA)",
            "delete $ISA[0]",
            "$#ISA = -1",
            "($v, @ISA) = @values",
        ] {
            let source = format!("package Mid; our @ISA = ('Extra'); {update}; Mid->marker();");
            let ast = crate::Parser::new(&source).parse()?;
            let offset = source.find("marker").ok_or("missing method")?;
            assert_eq!(
                explicit_isa_at_call(&ast, &source, offset, "Mid", || None),
                None,
                "{update}"
            );
        }
        Ok(())
    }
}
