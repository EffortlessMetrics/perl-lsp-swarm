//! Chooses between several indexed definitions of one package by the file Perl
//! would load for the calling document (#19826).
//!
//! The workspace index knows nothing about `@INC`: with two copies of
//! `Foo/Util.pm` it returns both, in index order. Perl loads exactly one of
//! them, the first `Foo/Util.pm` along the caller's effective include roots.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::runtime::lifecycle::inc_context::RequestIncContext;
use crate::runtime::{LspServer, source_path_from_uri};

/// The calling position of one definition request.
///
/// The include-root context is built on first use, so a request whose package
/// has a single indexed definition never pays for it.
pub(super) struct LoadedModuleSelector<'a> {
    inc_context: RequestIncContext<'a>,
    ast: Option<&'a perl_parser_core::ast::Node>,
}

impl<'a> LoadedModuleSelector<'a> {
    pub(super) fn new(
        server: &'a LspServer,
        doc_uri: &'a str,
        doc_text: &'a str,
        offset: usize,
        ast: Option<&'a perl_parser_core::ast::Node>,
    ) -> Self {
        Self { inc_context: RequestIncContext::new(server, doc_uri, doc_text, offset), ast }
    }

    pub(super) fn parents_at_call(
        &self,
        index: &crate::workspace_index::WorkspaceIndex,
        package: &str,
        declarations: &[crate::workspace_index::Location],
    ) -> Option<(Vec<String>, perl_semantic_analyzer::class_model::MethodResolutionOrder)> {
        let source = self.inc_context.doc_text();
        if !source.contains("@ISA") && !source.contains("::ISA") {
            return None;
        }
        perl_semantic_analyzer::declaration::explicit_isa_at_call(
            self.ast?,
            source,
            self.inc_context.offset(),
            package,
            || {
                let uris: Vec<_> = declarations.iter().map(|loc| loc.uri.as_str()).collect();
                let uri = uris[self.in_module_file(package, &uris)?];
                if self.in_calling_file(&[uri]).is_some() {
                    return None;
                }
                let text = super::workspace_document_text(index, uri)?;
                super::Parser::new(&text).parse().ok()
            },
        )
    }

    /// Index into `candidate_uris` of the definition of `package` that the
    /// caller runs, or `None` when the include roots do not decide and the
    /// existing index order should stand.
    ///
    /// A candidate in the calling document wins outright: that copy is already
    /// running. Otherwise the include roots are walked in `@INC` order and the
    /// first existing module file decides, even when no candidate lives there;
    /// a later root's copy is shadowed and is no better than index order.
    ///
    /// Relative roots resolve against the caller's own workspace folder only,
    /// and open editor tabs carry no weight, because neither another folder nor
    /// an open tab changes what Perl loads.
    pub(super) fn select(&self, package: &str, candidate_uris: &[&str]) -> Option<usize> {
        let first = candidate_uris.first()?;
        if candidate_uris.iter().all(|uri| uri == first) {
            return None;
        }
        self.in_calling_file(candidate_uris)
            .or_else(|| self.in_module_file(package, candidate_uris))
    }

    /// Indexes of the declarations of `package` that can contribute its parent
    /// classes, most specific first.
    ///
    /// Unlike a sub, `@ISA` does not belong to one file: a script that reopens
    /// a package it loaded keeps the parents set by the module. The calling
    /// file is therefore followed by the module file, or by index order when
    /// the include roots do not decide.
    pub(super) fn parent_sources(&self, package: &str, candidate_uris: &[&str]) -> Vec<usize> {
        let calling_file = self.in_calling_file(candidate_uris);
        let single_file = candidate_uris.iter().all(|uri| Some(uri) == candidate_uris.first());
        let module_file =
            if single_file { None } else { self.in_module_file(package, candidate_uris) }.or_else(
                || {
                    let calling_uri = calling_file.and_then(|index| candidate_uris.get(index));
                    candidate_uris.iter().position(|uri| Some(uri) != calling_uri)
                },
            );
        calling_file
            .into_iter()
            .chain(module_file.filter(|index| Some(*index) != calling_file))
            .collect()
    }

    fn in_calling_file(&self, candidate_uris: &[&str]) -> Option<usize> {
        let caller = source_path_from_uri(self.inc_context.doc_uri());
        candidate_uris.iter().position(|uri| {
            *uri == self.inc_context.doc_uri()
                || (caller.is_some() && source_path_from_uri(uri) == caller)
        })
    }

    /// The candidate in the first existing module file along the include roots.
    fn in_module_file(&self, package: &str, candidate_uris: &[&str]) -> Option<usize> {
        if !perl_module::is_lookup_safe_module_name(package) {
            return None;
        }

        let candidates: Vec<Option<PathBuf>> =
            candidate_uris.iter().map(|uri| source_path_from_uri(uri)).collect();
        let context = self.inc_context.get()?;
        let relative_path = perl_module::module_name_to_path(package);
        let budget = Duration::from_millis(context.resolution_timeout_ms);
        let started = Instant::now();
        for root in &context.effective_roots {
            // `join` keeps an absolute root as it is.
            let module_file = context.root.join(&root.path).join(&relative_path);
            if let Some(loaded) =
                candidates.iter().position(|path| path.as_deref() == Some(module_file.as_path()))
            {
                return Some(loaded);
            }
            if started.elapsed() >= budget {
                return None;
            }
            if module_file.is_file() {
                return position_of_same_file(&candidates, &module_file);
            }
        }
        None
    }

    /// Move the definition the caller runs to the front, keeping the rest in
    /// index order.
    pub(super) fn promote(
        &self,
        package: &str,
        mut locations: Vec<crate::workspace_index::Location>,
    ) -> Vec<crate::workspace_index::Location> {
        let uris: Vec<&str> = locations.iter().map(|location| location.uri.as_str()).collect();
        if let Some(loaded) = self.select(package, &uris) {
            locations[..=loaded].rotate_right(1);
        }
        locations
    }
}

/// Match through symlinks, `..` components and Windows path aliases, which make
/// an include root and an indexed URI spell the same file differently.
fn position_of_same_file(candidates: &[Option<PathBuf>], module_file: &Path) -> Option<usize> {
    let module_file = module_file.canonicalize().ok()?;
    candidates.iter().position(|path| {
        path.as_ref()
            .and_then(|path| path.canonicalize().ok())
            .is_some_and(|path| path == module_file)
    })
}
