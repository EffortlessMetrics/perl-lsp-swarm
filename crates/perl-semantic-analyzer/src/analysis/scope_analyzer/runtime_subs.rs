//! Which packages this file shows in full.
//!
//! `Foo::bar()` finds its sub when it runs, so it is only provably wrong when
//! nothing else can add subs to `Foo`. An import, XS code, `AUTOLOAD`, a file
//! loaded at run time and a computed glob can all do that.

use crate::ast::{Node, NodeKind};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Ways a file adds subs to its packages that leave no `sub` to look up.
#[derive(Default)]
pub(super) struct RuntimeSubs {
    /// Something in the file can add any sub to any package.
    any_package: bool,
    /// Packages that import, or that a loaded module also declares.
    packages: HashSet<String>,
    /// Qualified names of globs the file mentions and subs it tests for.
    names: HashSet<String>,
}

impl RuntimeSubs {
    pub(super) fn collect(ast: &Node) -> Self {
        let mut subs = Self::default();
        subs.visit(ast, "main");
        subs
    }

    /// Whether the sub `name`, qualified with `package`, may exist.
    pub(super) fn may_define(&self, package: &str, name: &str) -> bool {
        self.any_package || self.packages.contains(package) || self.names.contains(name)
    }

    fn add_name(&mut self, name: &str, package: &str) {
        let name = if name.contains("::") { name.into() } else { format!("{package}::{name}") };
        self.names.insert(name);
    }

    fn visit<'a>(&mut self, node: &'a Node, mut package: &'a str) {
        match &node.kind {
            NodeKind::Program { statements } | NodeKind::Block { statements } => {
                for statement in statements {
                    if let NodeKind::Package { name, block: None, .. } = &statement.kind {
                        package = name;
                    }
                    self.visit(statement, package);
                }
                return;
            }
            NodeKind::Package { name, block: Some(block), .. } => {
                self.visit(block, name);
                return;
            }
            NodeKind::Use { module, .. } => {
                // `use Foo` next to `package Foo` means Foo.pm has the rest.
                self.packages.extend(module.split_whitespace().next().map(str::to_string));
            }
            NodeKind::Typeglob { body: Some(_), .. } => self.any_package = true,
            // `*$name = sub { ... }`
            NodeKind::Unary { op, .. } if op == "*" => self.any_package = true,
            NodeKind::Typeglob { name, .. } => self.add_name(name, package),
            // `eval $code`, `do $file`: only the block forms show their code.
            NodeKind::Eval { block } | NodeKind::Do { block }
                if !matches!(block.kind, NodeKind::Block { .. }) =>
            {
                self.any_package = true;
            }
            NodeKind::FunctionCall { name, args } => match (name.as_str(), args.first()) {
                ("require", Some(module)) => match &module.kind {
                    NodeKind::Number { .. } => {}
                    NodeKind::Identifier { name } => {
                        self.packages.insert(name.clone());
                    }
                    _ => self.any_package = true,
                },
                (
                    "defined" | "exists",
                    Some(Node { kind: NodeKind::AmperCall { name, .. }, .. }),
                ) => {
                    self.add_name(name, package);
                }
                // One shared object can hold the subs of several packages.
                ("bootstrap" | "XSLoader::load", _) => self.any_package = true,
                _ => {}
            },
            NodeKind::MethodCall { method, .. } => match method.as_str() {
                "import" => {
                    self.packages.insert(package.to_string());
                }
                // `Module->import::into($target)` names its target at run time.
                "bootstrap" | "import::into" => self.any_package = true,
                _ => {}
            },
            _ => {}
        }
        node.for_each_child(|child| self.visit(child, package));
    }
}

/// Whether the file at `path` may hold only part of its packages, like a
/// `Writer.pl` that adds subs to `package Img` for `Img.pm` to load. A script,
/// and a module that declares the package it is named after, are not fragments.
#[must_use]
pub fn is_package_fragment(ast: &Node, path: &Path) -> bool {
    let is_module_of = |package: &String| {
        let file: PathBuf = package.split("::").collect();
        path.ends_with(file.with_extension("pm"))
    };
    !runs_code_in_main(ast) && !super::collect_defined_packages(ast).iter().any(is_module_of)
}

/// Whether the file runs code of its own in package `main`, as a script does.
/// A file that only declares subs and packages is loaded by another file, which
/// may declare more of the same packages.
pub(super) fn runs_code_in_main(ast: &Node) -> bool {
    fn visit(statements: &[Node], mut in_main: bool) -> bool {
        statements.iter().any(|statement| {
            let statement = match &statement.kind {
                NodeKind::ExpressionStatement { expression } => expression,
                _ => statement,
            };
            match &statement.kind {
                NodeKind::Package { name, block: None, .. } => {
                    in_main = name == "main";
                    false
                }
                NodeKind::Package { name, block: Some(block), .. } => match &block.kind {
                    NodeKind::Block { statements } => visit(statements, name == "main"),
                    _ => false,
                },
                NodeKind::Block { statements } => visit(statements, in_main),
                NodeKind::Use { .. }
                | NodeKind::No { .. }
                | NodeKind::Subroutine { .. }
                | NodeKind::PhaseBlock { .. }
                | NodeKind::DataSection { .. }
                // The true value that ends a loaded file.
                | NodeKind::Number { .. }
                | NodeKind::String { .. } => false,
                _ => in_main,
            }
        })
    }
    matches!(&ast.kind, NodeKind::Program { statements } if visit(statements, true))
}
