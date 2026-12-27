//! Decides which package a bare function call reaches through imports.
//!
//! A call such as `by_name()` carries only the caller's package. To attribute
//! it to `Util2::by_name`, the caller's package must import that name from
//! `Util2`: by name, through a tag, through `@EXPORT`, or through a module that
//! itself imports the name and exports it again.
//!
//! Export lists are not always written in a form that can be read statically
//! (`push @EXPORT, ...`, `Readonly::Array our @EXPORT_OK => ...`,
//! `all => \@EXPORT_OK`, a hand-written `import`). [`ExportGaps`] records those
//! places, so that an unreadable list yields a *possible* import instead of a
//! silent "not imported". A possible import is accepted only when the same
//! package does not visibly import the name from somewhere else, and never for
//! the name of a Perl builtin, which the call reaches unless an import replaces it.

use crate::ast::{Node, NodeKind};
use crate::semantic::imports::ImportExportIndex;
use perl_parser_core::builtin_signatures_phf::is_builtin;
use perl_parser_core::hir::{
    ExportDeclarationKind, GlobSlotKind, HirFile, StashDynamicBoundaryKind,
};
use perl_semantic_facts::{ExportSet, ImportKind, ImportSpec, ImportSymbols};
use std::collections::HashMap;

/// How many re-exporting modules a name is followed through.
const MAX_REEXPORT_HOPS: usize = 3;

/// Which parts of a package's export interface could not be read statically.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ExportGaps {
    /// `@EXPORT` has members that are not known.
    default: bool,
    /// `@EXPORT_OK` has members that are not known.
    optional: bool,
    /// `%EXPORT_TAGS` has groups or members that are not known.
    tags: bool,
    /// The package defines its own `import`, which may export anything.
    custom_import: bool,
}

impl ExportGaps {
    fn any(self) -> bool {
        self != Self::default()
    }

    /// The parts that `self` or `other` leaves unknown.
    pub(crate) fn union(self, other: Self) -> Self {
        Self {
            default: self.default || other.default,
            optional: self.optional || other.optional,
            tags: self.tags || other.tags,
            custom_import: self.custom_import || other.custom_import,
        }
    }

    fn mark(&mut self, symbol: &str) {
        match symbol {
            "EXPORT" => self.default = true,
            "EXPORT_OK" => self.optional = true,
            "EXPORT_TAGS" => self.tags = true,
            _ => {}
        }
    }
}

/// What an import statement needs beyond its [`ImportSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImportSite {
    /// Package the statement imports into.
    package: String,
    /// `use Module v1.23;`: a version check that still imports `@EXPORT`.
    version_only: bool,
}

/// Per-file facts that attribute bare calls to imported functions.
#[derive(Debug, Default)]
pub(crate) struct BareImportFacts {
    /// Import statements by the byte offset where they start.
    pub(crate) sites: HashMap<u32, ImportSite>,
    /// Packages of this file whose export lists are not fully known.
    pub(crate) gaps: Vec<(String, ExportGaps)>,
}

/// Collect the facts for one file from its lowered HIR and AST.
pub(crate) fn extract_bare_import_facts(
    hir: &HirFile,
    ast: &Node,
    source: &str,
) -> BareImportFacts {
    let sites = hir
        .compile_environment
        .directives
        .iter()
        .filter_map(|directive| {
            let start = u32::try_from(directive.range.start).ok()?;
            let package = directive.package_context.clone().unwrap_or_else(|| "main".to_string());
            // Parsed arguments do not keep a v-string version, so read the text.
            let version_only = source
                .get(directive.range.start..directive.range.end)
                .zip(directive.module.as_deref())
                .and_then(|(text, module)| text.split_once(module))
                .is_some_and(|(_, rest)| is_version(rest.trim_end_matches(';')));
            Some((start, ImportSite { package, version_only }))
        })
        .collect();

    let mut gaps: HashMap<String, ExportGaps> = HashMap::new();
    let stash = &hir.stash_graph;
    for package in &stash.packages {
        let declares = |kind: ExportDeclarationKind| {
            stash
                .export_declarations
                .iter()
                .any(|export| export.package == package.package && export.kind == kind)
        };
        for slot in &package.slots {
            // An export variable that exists without a readable value was
            // filled some other way, for example through `Readonly::Array`.
            let unread = match (slot.kind, slot.name.as_str()) {
                (GlobSlotKind::Array, "EXPORT") => !declares(ExportDeclarationKind::Default),
                (GlobSlotKind::Array, "EXPORT_OK") => !declares(ExportDeclarationKind::Optional),
                (GlobSlotKind::Hash, "EXPORT_TAGS") => !declares(ExportDeclarationKind::Tag),
                (GlobSlotKind::Code, "import") => {
                    gaps.entry(package.package.clone()).or_default().custom_import = true;
                    false
                }
                _ => false,
            };
            if unread {
                gaps.entry(package.package.clone()).or_default().mark(&slot.name);
            }
        }
    }
    for boundary in &stash.dynamic_boundaries {
        if boundary.kind == StashDynamicBoundaryKind::DynamicExportDeclaration
            && let (Some(package), Some(symbol)) = (&boundary.package, &boundary.symbol)
        {
            gaps.entry(package.clone()).or_default().mark(symbol);
        }
    }
    if source.contains("@EXPORT") {
        collect_grown_export_lists(ast, &mut "main".to_string(), &mut gaps);
    }

    BareImportFacts { sites, gaps: gaps.into_iter().filter(|(_, gaps)| gaps.any()).collect() }
}

/// Mark packages that add to an export list after declaring it.
fn collect_grown_export_lists(
    node: &Node,
    package: &mut String,
    gaps: &mut HashMap<String, ExportGaps>,
) {
    match &node.kind {
        NodeKind::Package { name, block: None, .. } => package.clone_from(name),
        NodeKind::Package { name, block: Some(block), .. } => {
            collect_grown_export_lists(block, &mut name.clone(), gaps);
        }
        NodeKind::Block { .. } => {
            let mut inner = package.clone();
            node.for_each_child(|child| collect_grown_export_lists(child, &mut inner, gaps));
        }
        _ => {
            if let NodeKind::FunctionCall { name, args } = &node.kind
                && matches!(name.as_str(), "push" | "unshift" | "splice")
                && let Some(NodeKind::Variable { sigil, name }) = args.first().map(|arg| &arg.kind)
                && sigil == "@"
            {
                let (owner, symbol) = name.rsplit_once("::").unwrap_or((package.as_str(), name));
                if matches!(symbol, "EXPORT" | "EXPORT_OK") {
                    gaps.entry(owner.to_string()).or_default().mark(symbol);
                }
            }
            node.for_each_child(|child| collect_grown_export_lists(child, package, gaps));
        }
    }
}

/// The imported module, without the version that `use Module 1.23 ...` carries.
fn module_name(spec: &ImportSpec) -> &str {
    spec.module.split_whitespace().next().unwrap_or_default()
}

fn is_version(text: &str) -> bool {
    let digits = text.trim().trim_start_matches('v');
    digits.starts_with(|first: char| first.is_ascii_digit())
        && digits.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | '_'))
}

/// Whether an import statement brings in a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reach {
    /// The statement does not import the name.
    No,
    /// The export lists that would decide it cannot be read.
    Possible,
    /// The statement imports the name.
    Definite,
}

/// One question about a bare function name, asked for many callers.
pub(crate) struct BareCallQuery<'a> {
    /// Import and export facts of the workspace.
    pub(crate) index: &'a ImportExportIndex,
    /// Package that defines the function.
    pub(crate) target: &'a str,
    /// Bare function name.
    pub(crate) name: &'a str,
    /// Whether `package` declares its own function of this name in `uri`.
    pub(crate) declares: &'a dyn Fn(&str, &str) -> bool,
}

impl BareCallQuery<'_> {
    /// Whether a bare call in `package` of the file `uri` reaches the target.
    pub(crate) fn reached_from(&self, uri: &str, package: &str) -> bool {
        self.reached_within(uri, package, MAX_REEXPORT_HOPS)
    }

    fn reached_within(&self, uri: &str, package: &str, hops: usize) -> bool {
        // The package's own function replaces an imported one.
        if (self.declares)(uri, package) {
            return false;
        }

        let mut possible = false;
        let mut from_elsewhere = false;
        for (spec, site) in self.index.imports_with_sites(uri) {
            if site.is_some_and(|site| site.package != package) {
                continue;
            }
            let reach = self.reach(spec, site.is_some_and(|site| site.version_only));
            if reach == Reach::No {
                continue;
            }
            let module = module_name(spec);
            let arrives = module == self.target
                || (hops > 0
                    && self
                        .index
                        .export_source_uris(module)
                        .any(|source| self.reached_within(source, module, hops - 1)));
            match (reach, arrives) {
                (Reach::Definite, true) => return true,
                (Reach::Definite, false) => from_elsewhere = true,
                (_, arrives) => possible |= arrives,
            }
        }
        // Without a visible import, a builtin's name calls the builtin.
        possible && !from_elsewhere && !is_builtin(self.name)
    }

    fn reach(&self, spec: &ImportSpec, version_only: bool) -> Reach {
        let module = module_name(spec);
        let exports = self.index.get_exports_for_module(module);
        let gaps = self.index.export_gaps_for_module(module);

        if version_only {
            return self.default_reach(exports, gaps);
        }
        match spec.kind {
            // Loading a module without calling its `import` brings in nothing.
            ImportKind::Require
            | ImportKind::DynamicRequire
            | ImportKind::UseConstant
            | ImportKind::UseEmpty => return Reach::No,
            _ => {}
        }

        match &spec.symbols {
            ImportSymbols::Default => self.default_reach(exports, gaps),
            ImportSymbols::None => Reach::No,
            ImportSymbols::Dynamic => self.if_exportable(exports, gaps),
            ImportSymbols::Tags(tags) => self.tags_reach(tags, exports, gaps),
            ImportSymbols::Explicit(names) => self.names_reach(names, exports, gaps),
            ImportSymbols::Mixed { tags, names } => {
                if names.iter().any(|name| name.strip_prefix('!') == Some(self.name)) {
                    return Reach::No;
                }
                self.tags_reach(tags, exports, gaps).max(self.names_reach(names, exports, gaps))
            }
        }
    }

    fn names_reach(
        &self,
        names: &[String],
        exports: Option<&ExportSet>,
        gaps: ExportGaps,
    ) -> Reach {
        // Exporter starts from `@EXPORT` when the list opens with an exclusion.
        let mut reach = if names.first().is_some_and(|name| name.starts_with('!')) {
            self.default_reach(exports, gaps)
        } else {
            Reach::No
        };
        for name in names {
            let found = if let Some(excluded) = name.strip_prefix('!') {
                if excluded == self.name {
                    return Reach::No;
                }
                Reach::No
            } else if name.starts_with('/') {
                self.if_exportable(exports, gaps)
            } else if let Some(group) = name.strip_prefix('-') {
                self.tag_reach(group, exports, gaps)
            } else if self.is_target_name(name) {
                Reach::Definite
            } else if exports.is_some_and(|exports| !lists_symbol(exports, name)) {
                // Exporter refuses a name that the module does not list. The
                // module takes options instead, as in `use MyTest tests => 5;`.
                self.if_exportable(exports, gaps)
            } else {
                Reach::No
            };
            reach = reach.max(found);
        }
        reach
    }

    fn tags_reach(&self, tags: &[String], exports: Option<&ExportSet>, gaps: ExportGaps) -> Reach {
        tags.iter().map(|tag| self.tag_reach(tag, exports, gaps)).max().unwrap_or(Reach::No)
    }

    fn tag_reach(&self, tag: &str, exports: Option<&ExportSet>, gaps: ExportGaps) -> Reach {
        if tag == "DEFAULT" {
            return self.default_reach(exports, gaps);
        }
        let known = exports.and_then(|exports| exports.tags.iter().find(|known| known.name == tag));
        match known {
            Some(known) if self.lists(&known.members) => Reach::Definite,
            Some(_) if !gaps.tags && !gaps.custom_import => Reach::No,
            _ => self.if_exportable(exports, gaps),
        }
    }

    fn default_reach(&self, exports: Option<&ExportSet>, gaps: ExportGaps) -> Reach {
        if exports.is_some_and(|exports| self.lists(&exports.default_exports)) {
            Reach::Definite
        } else if gaps.default || gaps.custom_import {
            Reach::Possible
        } else {
            Reach::No
        }
    }

    /// The statement's own selection is unknown: could it include the name?
    fn if_exportable(&self, exports: Option<&ExportSet>, gaps: ExportGaps) -> Reach {
        let listed = exports.is_some_and(|exports| lists_symbol(exports, self.name));
        // Exporter refuses a tag member that is in neither list, so unreadable
        // tags alone do not make an unlisted function importable.
        let has_lists = exports.is_some_and(|exports| {
            !exports.default_exports.is_empty() || !exports.optional_exports.is_empty()
        });
        let unread =
            gaps.default || gaps.optional || gaps.custom_import || (gaps.tags && !has_lists);
        if listed || unread { Reach::Possible } else { Reach::No }
    }

    fn lists(&self, symbols: &[String]) -> bool {
        symbols.iter().any(|symbol| self.is_target_name(symbol))
    }

    fn is_target_name(&self, symbol: &str) -> bool {
        without_ampersand(symbol) == self.name
    }
}

/// `&name` and `name` export or import the same function.
fn without_ampersand(symbol: &str) -> &str {
    symbol.strip_prefix('&').unwrap_or(symbol)
}

/// Whether any export list of the module mentions `symbol`.
fn lists_symbol(exports: &ExportSet, symbol: &str) -> bool {
    let symbol = without_ampersand(symbol);
    exports
        .default_exports
        .iter()
        .chain(&exports.optional_exports)
        .chain(exports.tags.iter().flat_map(|tag| &tag.members))
        .any(|listed| without_ampersand(listed) == symbol)
}
