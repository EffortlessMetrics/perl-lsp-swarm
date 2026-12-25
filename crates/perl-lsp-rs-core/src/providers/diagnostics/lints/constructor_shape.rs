//! What a `sub new` returns, as far as its own code shows.
//!
//! `Foo->new` is only certain to be a `Foo` when the constructor blesses into
//! the class it was called on. `sub new { return IO::File->new(...) }`, a
//! factory that blesses into another class and a stored singleton are all valid
//! and return something else, so every form that is not recognized here counts
//! as unknown.

use std::collections::HashSet;

use perl_parser_core::ast::{Node, NodeKind};

/// How a constructor makes its object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConstructorShape {
    /// Every return value is blessed into the class of the call.
    OwnClass,
    /// As `OwnClass`, but the object comes from `SUPER::new`.
    ParentConstructor,
    Unknown,
}

pub(super) fn constructor_shape(body: &Node, package: &str) -> ConstructorShape {
    let mut constructor = Constructor {
        package,
        invocants: HashSet::new(),
        objects: HashSet::new(),
        unsure: HashSet::new(),
        calls_parent: false,
        foreign_bless: false,
    };
    constructor.read(body);
    if constructor.foreign_bless || !constructor.returns_only_objects(body) {
        ConstructorShape::Unknown
    } else if constructor.calls_parent {
        ConstructorShape::ParentConstructor
    } else {
        ConstructorShape::OwnClass
    }
}

/// Whether `body` blesses a value that it did not create itself, which can
/// change the class of an existing object.
pub(super) fn blesses_existing_object(body: &Node) -> bool {
    let mut created = HashSet::new();
    let mut found = false;
    walk(body, &mut |node| match &node.kind {
        NodeKind::VariableDeclaration { variable, initializer, .. } => {
            let creates = match initializer.as_deref() {
                // `my %self; bless \%self, $class`
                None => true,
                Some(value) => is_new_data(value) || is_parent_constructor(value),
            };
            if creates {
                created.extend(scalar(variable));
            }
        }
        NodeKind::FunctionCall { name, args } if name == "bless" => {
            found |= match bless_arguments(args) {
                [data, ..] => {
                    !is_new_data(data) && !scalar(data).is_some_and(|name| created.contains(name))
                }
                [] => true,
            };
        }
        _ => {}
    });
    found
}

struct Constructor<'a> {
    package: &'a str,
    /// Scalars that hold the class or object the constructor was called on.
    invocants: HashSet<&'a str>,
    /// Scalars that hold the new object.
    objects: HashSet<&'a str>,
    /// Scalars that may hold anything.
    unsure: HashSet<&'a str>,
    calls_parent: bool,
    foreign_bless: bool,
}

impl<'a> Constructor<'a> {
    fn read(&mut self, body: &'a Node) {
        walk(body, &mut |node| match &node.kind {
            // `my ($class, %args) = @_;`
            NodeKind::VariableListDeclaration { variables, initializer: Some(value), .. }
                if is_argument_list(value) && self.invocants.is_empty() =>
            {
                self.invocants.extend(variables.first().and_then(scalar));
            }
            NodeKind::VariableDeclaration { variable, initializer: Some(value), .. } => {
                if let Some(name) = scalar(variable) {
                    self.assign(name, value);
                }
            }
            NodeKind::Assignment { lhs, rhs, op } => {
                if let Some(name) = scalar(lhs) {
                    if op == "=" {
                        self.assign(name, rhs);
                    } else {
                        self.unsure.insert(name);
                    }
                }
            }
            NodeKind::FunctionCall { name, args } if name == "bless" => {
                let args = bless_arguments(args);
                if !args.get(1).is_none_or(|class| self.is_own_class(class)) {
                    self.foreign_bless = true;
                }
                self.objects.extend(args.first().and_then(scalar));
            }
            _ => {}
        });
    }

    fn assign(&mut self, name: &'a str, value: &'a Node) {
        if self.is_object(value) {
            self.objects.insert(name);
        } else if self.is_own_class(value) {
            self.invocants.insert(name);
        } else if !is_new_data(value) {
            self.unsure.insert(name);
        }
    }

    fn is_own_class(&self, class: &Node) -> bool {
        match &class.kind {
            NodeKind::Variable { .. } => scalar(class)
                .is_some_and(|name| self.invocants.contains(name) && !self.unsure.contains(name)),
            NodeKind::FunctionCall { name, args } => match name.as_str() {
                "shift" => self.invocants.is_empty() && args.iter().all(is_argument_list),
                "ref" => args.len() == 1 && args.iter().all(|arg| self.is_own_class(arg)),
                "__PACKAGE__" => true,
                _ => false,
            },
            NodeKind::Identifier { name } => name == "__PACKAGE__" || name == self.package,
            NodeKind::String { value, .. } => value.trim_matches(['\'', '"']) == self.package,
            // `ref($class) || $class`
            NodeKind::Binary { op, left, right } if op == "||" => {
                self.is_own_class(left) && self.is_own_class(right)
            }
            NodeKind::Ternary { then_expr, else_expr, .. } => {
                self.is_own_class(then_expr) && self.is_own_class(else_expr)
            }
            _ => false,
        }
    }

    /// Whether `value` is the new object. A `bless` into another class is
    /// recorded separately.
    fn is_object(&mut self, value: &Node) -> bool {
        match &value.kind {
            NodeKind::Variable { .. } => scalar(value)
                .is_some_and(|name| self.objects.contains(name) && !self.unsure.contains(name)),
            NodeKind::FunctionCall { name, .. } => name == "bless",
            NodeKind::MethodCall { object, .. } if is_parent_constructor(value) => {
                self.calls_parent = true;
                self.is_own_class(object)
                    || matches!(&object.kind, NodeKind::Identifier { name } if name == "shift")
            }
            _ => false,
        }
    }

    fn returns_only_objects(&mut self, body: &'a Node) -> bool {
        let mut returned = Vec::new();
        walk(body, &mut |node| {
            if let NodeKind::Return { value: Some(value) } = &node.kind {
                returned.push(value.as_ref());
            }
        });
        let NodeKind::Block { statements } = &body.kind else {
            return false;
        };
        match statements.last().map(|last| &last.kind) {
            Some(NodeKind::Return { .. }) => {}
            Some(NodeKind::ExpressionStatement { expression }) => returned.push(expression),
            _ => return false,
        }
        // A bare `return` or `return undef` gives the caller nothing to call.
        returned.into_iter().all(|value| {
            matches!(value.kind, NodeKind::Undef | NodeKind::Return { .. }) || self.is_object(value)
        })
    }
}

/// Visit `node` and its children in source order, without nested subs.
fn walk<'a>(node: &'a Node, visit: &mut impl FnMut(&'a Node)) {
    visit(node);
    for child in node.children() {
        if !matches!(child.kind, NodeKind::Subroutine { .. }) {
            walk(child, visit);
        }
    }
}

/// The arguments of `bless`, whose parentheses parse as one list.
fn bless_arguments(args: &[Node]) -> &[Node] {
    match args {
        [Node { kind: NodeKind::ArrayLiteral { elements }, .. }] => elements,
        _ => args,
    }
}

/// `$class->SUPER::new(...)`
fn is_parent_constructor(node: &Node) -> bool {
    matches!(&node.kind, NodeKind::MethodCall { method, .. } if method == "SUPER::new")
}

/// `{ ... }`, `[ ... ]` or `\ ...`. Some `{ ... }` parse as a block.
fn is_new_data(node: &Node) -> bool {
    match &node.kind {
        NodeKind::HashLiteral { .. } | NodeKind::ArrayLiteral { .. } | NodeKind::Block { .. } => {
            true
        }
        NodeKind::Unary { op, operand } => op == "\\" || (op == "+" && is_new_data(operand)),
        _ => false,
    }
}

fn is_argument_list(node: &Node) -> bool {
    matches!(&node.kind, NodeKind::Variable { sigil, name } if sigil == "@" && name == "_")
}

fn scalar(node: &Node) -> Option<&str> {
    match &node.kind {
        NodeKind::Variable { sigil, name } if sigil == "$" && !name.is_empty() => Some(name),
        _ => None,
    }
}
