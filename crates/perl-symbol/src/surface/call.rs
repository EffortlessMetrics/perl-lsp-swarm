//! Source-ordered, declaration-bound subroutine calls.
//!
//! An identifier is a call only when a callable binding is visible there. The
//! result refers to the existing declaration inventory, so consumers retain the
//! selected declaration rather than resolving the spelling a second time.

use super::{SymbolDecl, extract_symbol_decls};
use crate::SymbolKind;
use perl_ast::{Node, NodeKind};
use std::collections::{BTreeMap, BTreeSet};

/// A source occurrence bound to one entry in the declaration inventory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSubroutineCall {
    /// Exact callee token, excluding parentheses and arguments.
    pub span: (usize, usize),
    /// Full AST call span, used to join the existing reference projection.
    pub full_span: (usize, usize),
    /// Index of the selected binding's first declaration.
    pub declaration: usize,
    /// Whether the parser represented the invocation as an identifier.
    pub bareword: bool,
}

/// Callable bindings and occurrences for one immutable AST.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SubroutineCalls {
    /// Existing surface declarations; indices in this result refer to this list.
    pub declarations: Vec<SymbolDecl>,
    /// Each sub declaration's canonical binding (forward declarations and their
    /// completing definitions share a binding). Non-callables contain `None`.
    pub bindings: Vec<Option<usize>>,
    /// Source-ordered, statically resolved call occurrences.
    pub calls: Vec<ResolvedSubroutineCall>,
    noncall_identifiers: Vec<(String, (usize, usize))>,
    rejected_calls: Vec<(usize, usize)>,
    unresolved_calls: Vec<PendingCall>,
    dynamic_methods: Vec<String>,
    unknown_imports: BTreeSet<String>,
}

impl SubroutineCalls {
    /// Derive callable bindings from the canonical declaration inventory.
    pub fn extract(root: &Node) -> Self {
        Self::with_source(root, "")
    }

    /// Use source text for syntax that the AST deliberately normalizes, such as
    /// parenthesized require operands and parenthesized hash keys. With empty
    /// source those ambiguous forms are conservatively excluded.
    pub fn with_source(root: &Node, source: &str) -> Self {
        Self::with_declarations_and_source(root, extract_symbol_decls(root, Some("main")), source)
    }

    /// Reuse an inventory already extracted by the caller.
    pub fn with_declarations(root: &Node, declarations: Vec<SymbolDecl>) -> Self {
        Self::with_declarations_and_source(root, declarations, "")
    }

    /// Reuse declarations while preserving source-dependent syntax roles.
    pub fn with_declarations_and_source(
        root: &Node,
        declarations: Vec<SymbolDecl>,
        source: &str,
    ) -> Self {
        let mut walker = Walker {
            source,
            result: Self {
                bindings: vec![None; declarations.len()],
                declarations,
                calls: Vec::new(),
                noncall_identifiers: Vec::new(),
                rejected_calls: Vec::new(),
                unresolved_calls: Vec::new(),
                dynamic_methods: Vec::new(),
                unknown_imports: BTreeSet::new(),
            },
            package: "main".to_owned(),
            lexical: vec![BTreeMap::new()],
            package_bindings: BTreeMap::new(),
            pending: Vec::new(),
            unknown_imports: BTreeSet::new(),
        };
        walker.walk(root, &mut Vec::new());
        for pending in walker.pending {
            let declaration = pending.lexical.or_else(|| {
                walker.package_bindings.get(&pending.qualified_name).copied().filter(|index| {
                    !pending.call.bareword
                        || walker.result.declarations[*index].full_span.0 <= pending.call.span.0
                })
            });
            if let Some(declaration) = declaration {
                walker.result.calls.push(ResolvedSubroutineCall { declaration, ..pending.call });
            } else if pending.call.bareword
                && walker.package_bindings.contains_key(&pending.qualified_name)
                && !walker.unknown_imports.iter().any(|package| {
                    // Loading a module can establish its qualified symbols
                    // even when the use statement is in another package.
                    pending.explicit
                        || pending
                            .qualified_name
                            .rsplit_once("::")
                            .is_some_and(|(owner, _)| owner == package)
                })
            {
                // A known package declaration occurs later in this file. An
                // import may supply it earlier, so preserve Unknown there.
                walker.result.rejected_calls.push(pending.call.span);
            } else {
                walker.result.unresolved_calls.push(pending);
            }
        }
        walker.result.unknown_imports = walker.unknown_imports;
        walker.result.calls.sort_by_key(|call| call.span);
        walker.result
    }

    /// Binding selected by a declaration name or a resolved call token.
    pub fn binding_at(&self, offset: usize) -> Option<usize> {
        self.declarations
            .iter()
            .enumerate()
            .find_map(|(index, declaration)| {
                declaration.anchor_span.filter(|span| contains(*span, offset))?;
                self.bindings[index]
            })
            .or_else(|| {
                self.calls
                    .iter()
                    .find(|call| contains(call.span, offset))
                    .map(|call| call.declaration)
            })
    }

    /// Exact call-token ranges for a selected binding.
    pub fn references(&self, binding: usize, include_declaration: bool) -> Vec<(usize, usize)> {
        let mut spans: Vec<_> = self
            .calls
            .iter()
            .filter(|call| call.declaration == binding)
            .map(|call| call.span)
            .collect();
        if include_declaration {
            for (index, declaration) in self.declarations.iter().enumerate() {
                if self.bindings[index] == Some(binding)
                    && let Some(span) = declaration.anchor_span
                {
                    spans.push(span);
                }
            }
        }
        spans.sort_unstable();
        spans.dedup();
        spans
    }

    /// A same-spelling identifier that this file's callable declarations do
    /// not bind: for example an earlier call, another package, or an autoquoted
    /// key. Consumers must not turn that negative fact into a name-only match.
    /// Unrelated/imported/dynamic spellings remain outside this bounded result.
    pub fn rejects_callable_at(&self, offset: usize) -> bool {
        self.rejected_calls.iter().any(|span| contains(*span, offset))
            || self.noncall_identifiers.iter().any(|(name, span)| {
                contains(*span, offset)
                    && self.declarations.iter().any(|declaration| {
                        declaration.kind == SymbolKind::Subroutine
                            && declaration.name.rsplit("::").next() == name.rsplit("::").next()
                    })
                    && !self.calls.iter().any(|call| call.span == *span)
            })
    }

    /// Package identity of a non-lexical binding. Lexical declarations cannot
    /// acquire references from another file merely through equal spelling.
    pub fn package_binding_name(&self, binding: usize) -> Option<String> {
        let declaration = self.declarations.get(binding)?;
        if matches!(declaration.declarator.as_deref(), Some("my" | "state")) {
            return None;
        }
        Some(qualify(declaration.container.as_deref().unwrap_or("main"), &declaration.name))
    }

    /// Whether dynamic dispatch or an unresolved import can still refer to this
    /// package binding. Lexical subs do not participate in method dispatch.
    pub fn has_unknown_references(&self, binding: usize) -> bool {
        let Some(qualified) = self.package_binding_name(binding) else {
            return false;
        };
        let name = qualified.rsplit("::").next().unwrap_or(&qualified);
        self.dynamic_methods.iter().any(|method| method == name)
            || self.unresolved_calls.iter().any(|pending| {
                (pending.call.bareword && pending.qualified_name == qualified)
                    || (!pending.explicit
                        && pending.qualified_name.rsplit("::").next() == Some(name)
                        && pending
                            .qualified_name
                            .rsplit_once("::")
                            .is_some_and(|(package, _)| self.unknown_imports.contains(package)))
            })
    }

    /// Calls in this file that statically name an external package binding.
    /// A local competing definition, dynamic dispatch or unresolved import
    /// alias is an unavailable answer, not proof of an empty complete set.
    pub fn external_package_references(&self, qualified: &str) -> Option<Vec<(usize, usize)>> {
        let name = qualified.rsplit("::").next()?;
        if self
            .bindings
            .iter()
            .flatten()
            .any(|binding| self.package_binding_name(*binding).as_deref() == Some(qualified))
            || self.dynamic_methods.iter().any(|method| method == name)
            || self.unresolved_calls.iter().any(|pending| {
                (pending.call.bareword && pending.qualified_name == qualified)
                    || (!pending.explicit
                        && pending.qualified_name.rsplit("::").next() == Some(name)
                        && pending
                            .qualified_name
                            .rsplit_once("::")
                            .is_some_and(|(package, _)| self.unknown_imports.contains(package)))
            })
        {
            return None;
        }
        Some(
            self.unresolved_calls
                .iter()
                .filter(|pending| !pending.call.bareword && pending.qualified_name == qualified)
                .map(|pending| pending.call.span)
                .collect(),
        )
    }

    /// Whether this exact identifier occurrence resolves to a declared sub.
    pub fn resolves_bareword(&self, span: (usize, usize)) -> bool {
        self.calls
            .binary_search_by_key(&span, |call| call.span)
            .ok()
            .is_some_and(|index| self.calls[index].bareword)
    }
}

fn contains(span: (usize, usize), offset: usize) -> bool {
    span.0 <= offset && offset < span.1
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingCall {
    explicit: bool,
    call: ResolvedSubroutineCall,
    qualified_name: String,
    lexical: Option<usize>,
}

struct Walker<'source> {
    source: &'source str,
    result: SubroutineCalls,
    package: String,
    lexical: Vec<BTreeMap<String, usize>>,
    package_bindings: BTreeMap<String, usize>,
    pending: Vec<PendingCall>,
    unknown_imports: BTreeSet<String>,
}

fn qualify(package: &str, name: &str) -> String {
    if name.starts_with("::") {
        format!("main{name}")
    } else if name.contains("::") {
        name.to_owned()
    } else {
        format!("{package}::{name}")
    }
}

impl Walker<'_> {
    fn lexical_binding(&self, name: &str) -> Option<usize> {
        if name.contains("::") {
            return None;
        }
        self.lexical.iter().rev().find_map(|scope| scope.get(name).copied())
    }

    fn walk<'a>(&mut self, node: &'a Node, ancestors: &mut Vec<&'a Node>) {
        match &node.kind {
            NodeKind::Program { statements } => {
                for statement in statements {
                    self.walk(statement, ancestors);
                }
            }
            NodeKind::Block { statements } => {
                let package = self.package.clone();
                self.lexical.push(BTreeMap::new());
                for statement in statements {
                    self.walk(statement, ancestors);
                }
                self.lexical.pop();
                self.package = package;
            }
            NodeKind::Package { name, block, .. } => {
                if let Some(block) = block {
                    let package = std::mem::replace(&mut self.package, name.clone());
                    self.walk(block, ancestors);
                    self.package = package;
                } else {
                    self.package.clone_from(name);
                }
            }
            NodeKind::Class { name, body, .. } => {
                let package = std::mem::replace(&mut self.package, name.clone());
                self.walk(body, ancestors);
                self.package = package;
            }
            NodeKind::Subroutine { name: Some(name), declarator, .. } => {
                let declaration = self.result.declarations.iter().position(|declaration| {
                    declaration.kind == SymbolKind::Subroutine
                        && declaration.full_span == (node.location.start, node.location.end)
                });
                let Some(declaration) = declaration else {
                    return;
                };
                let lexical = matches!(declarator.as_deref(), Some("my" | "state"));
                let our_alias = declarator.as_deref() == Some("our");
                let binding = if lexical {
                    declaration
                } else if !our_alias && let Some(binding) = self.lexical_binding(name) {
                    binding
                } else {
                    *self
                        .package_bindings
                        .entry(qualify(&self.package, name))
                        .or_insert(declaration)
                };
                self.result.bindings[declaration] = Some(binding);
                self.children(node, ancestors);
                // Lexicals and `our` aliases are not in scope in their own body.
                if (lexical || our_alias)
                    && let Some(scope) = self.lexical.last_mut()
                {
                    scope.insert(name.clone(), binding);
                }
            }
            NodeKind::Identifier { name } => {
                if identifier_is_expression(node, ancestors, self.source) {
                    self.call(node, name, true, 0, ancestors);
                } else {
                    self.result
                        .noncall_identifiers
                        .push((name.clone(), (node.location.start, node.location.end)));
                }
            }
            NodeKind::Use { module, .. } => {
                // Known language pragmas do not import named subroutines.
                // Other imports are an unresolved boundary, not negative proof.
                if !matches!(module.as_str(), "strict" | "warnings" | "feature")
                    && !module.starts_with(|character: char| character.is_ascii_digit())
                    && !module.strip_prefix('v').is_some_and(|version| {
                        version.starts_with(|character: char| character.is_ascii_digit())
                    })
                {
                    self.unknown_imports.insert(self.package.clone());
                }
            }
            NodeKind::String { value, .. }
                if node.location.end.saturating_sub(node.location.start) == value.len()
                    && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') =>
            {
                // The parser represents fat-comma autoquoted identifiers as
                // strings. Retain the negative callable fact at that token too.
                self.result
                    .noncall_identifiers
                    .push((value.clone(), (node.location.start, node.location.end)));
            }
            NodeKind::FunctionCall { name, .. } => {
                if !matches!(name.as_str(), "->()" | "&{}" | "field" | "require") {
                    self.call(node, name, false, 0, ancestors);
                }
                self.children(node, ancestors);
            }
            NodeKind::Variable { sigil, name } if sigil == "&" => {
                self.call(node, name, false, 1, ancestors);
            }
            NodeKind::MethodCall { object, method, .. } => {
                // A literal package receiver gives a statically selected sub.
                // A declared bareword receiver is itself a call whose return
                // value is dynamic; do not pretend it names that package.
                if let NodeKind::Identifier { name: package } = &object.kind
                    && self.lexical_binding(package).is_none()
                    && !self.package_bindings.contains_key(&qualify(&self.package, package))
                {
                    let name = format!("{package}::{method}");
                    let start = skip_trivia(self.source, object.location.end)
                        .filter(|arrow| {
                            self.source.get(*arrow..).is_some_and(|tail| tail.starts_with("->"))
                        })
                        .and_then(|arrow| skip_trivia(self.source, arrow + 2))
                        .filter(|start| {
                            self.source.get(*start..).is_some_and(|tail| tail.starts_with(method))
                        });
                    // When source is absent, retain the existing full-node
                    // reference range rather than inventing a token offset.
                    let span = start
                        .map(|start| (start, start + method.len()))
                        .unwrap_or((node.location.start, node.location.end));
                    self.pending.push(PendingCall {
                        explicit: true,
                        qualified_name: name,
                        lexical: None,
                        call: ResolvedSubroutineCall {
                            span,
                            full_span: (node.location.start, node.location.end),
                            declaration: 0,
                            bareword: false,
                        },
                    });
                } else {
                    self.result.dynamic_methods.push(method.clone());
                }
                self.children(node, ancestors);
            }
            NodeKind::AmperCall { name, .. } => {
                self.call(node, name, false, 1, ancestors);
                self.children(node, ancestors);
            }
            _ => self.children(node, ancestors),
        }
    }

    fn children<'a>(&mut self, node: &'a Node, ancestors: &mut Vec<&'a Node>) {
        ancestors.push(node);
        // AST traversal can follow runtime order (e.g. a statement modifier's
        // condition first). Declaration visibility follows source order.
        let mut children = node.children();
        children.sort_by_key(|child| (child.location.start, child.location.end));
        for child in children {
            self.walk(child, ancestors);
        }
        ancestors.pop();
    }

    fn call(
        &mut self,
        node: &Node,
        name: &str,
        bareword: bool,
        prefix: usize,
        ancestors: &[&Node],
    ) {
        let ampersand = self.source.as_bytes().get(node.location.start) == Some(&b'&');
        let token_start = node.location.start + prefix.max(usize::from(ampersand));
        let start = skip_trivia(self.source, token_start).unwrap_or(token_start);
        // Match the canonical coderef projection: an explicit argument list
        // evaluates the child call, so its identity joins on the child's span.
        let coderef_target = match &node.kind {
            NodeKind::Variable { sigil, .. } => sigil == "&",
            NodeKind::FunctionCall { name, args } => {
                args.is_empty()
                    && node.location.end.saturating_sub(node.location.start) == name.len() + 1
            }
            NodeKind::AmperCall { name, args } => {
                args.is_empty() && !name.is_empty() && !name.starts_with(['$', '@', '%'])
            }
            _ => false,
        };
        let full_span = ancestors
            .last()
            .filter(|parent| {
                coderef_target
                    && (matches!(&parent.kind, NodeKind::Unary { op, .. } if op == "\\")
                        || matches!(&parent.kind, NodeKind::Goto { .. }))
            })
            .map(|parent| (parent.location.start, parent.location.end))
            .unwrap_or((node.location.start, node.location.end));
        self.pending.push(PendingCall {
            explicit: name.contains("::"),
            qualified_name: qualify(&self.package, name),
            lexical: self.lexical_binding(name),
            call: ResolvedSubroutineCall {
                span: (start, start + name.len()),
                full_span,
                declaration: 0,
                bareword,
            },
        });
    }
}

/// Autoquoted keys, module operands and static receivers are names, not calls.
fn identifier_is_expression(node: &Node, ancestors: &[&Node], source: &str) -> bool {
    let mut current = node;
    for parent in ancestors.iter().rev() {
        match &parent.kind {
            NodeKind::FunctionCall { name, args }
                if name == "require"
                    && args.first().is_some_and(|arg| std::ptr::eq(arg, current)) =>
            {
                return source
                    .get(parent.location.start..node.location.start)
                    .is_some_and(has_open_parenthesis);
            }
            NodeKind::Binary { op, right, .. }
                if matches!(op.as_str(), "{}" | "->{}" | "->%{}")
                    && std::ptr::eq(right.as_ref(), current) =>
            {
                return parenthesized_key(parent, node, source)
                    || matches!(&node.kind, NodeKind::Identifier { name } if name.contains("::"));
            }
            NodeKind::Binary { op, left, .. }
                if op == "=>" && std::ptr::eq(left.as_ref(), current) =>
            {
                return false;
            }
            NodeKind::HashLiteral { pairs }
                if pairs.iter().any(|(key, _)| std::ptr::eq(key, current)) =>
            {
                return false;
            }
            NodeKind::HashSlice { keys, .. } | NodeKind::KeyValueSlice { keys, .. }
                if std::ptr::eq(keys.as_ref(), current) =>
            {
                return parenthesized_key(parent, node, source)
                    || matches!(&node.kind, NodeKind::Identifier { name } if name.contains("::"));
            }
            // Single parenthesized expressions have already been unwrapped by
            // the parser. An ArrayLiteral here is a comma expression, including
            // a single item with a trailing comma, so it evaluates the item.
            NodeKind::ArrayLiteral { .. } => return true,
            NodeKind::ExpressionStatement { .. } => {}
            _ => break,
        }
        current = parent;
    }
    true
}

fn has_open_parenthesis(source: &str) -> bool {
    source.lines().any(|line| line.split('#').next().unwrap_or_default().contains('('))
}

fn parenthesized_key(parent: &Node, node: &Node, source: &str) -> bool {
    source
        .get(parent.location.start..node.location.start)
        .and_then(|prefix| prefix.rsplit('{').next())
        .is_some_and(has_open_parenthesis)
}

fn skip_trivia(source: &str, mut offset: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    while offset < bytes.len() {
        if bytes[offset].is_ascii_whitespace() {
            offset += 1;
        } else if bytes[offset] == b'#' {
            while offset < bytes.len() && bytes[offset] != b'\n' {
                offset += 1;
            }
        } else {
            return Some(offset);
        }
    }
    None
}
