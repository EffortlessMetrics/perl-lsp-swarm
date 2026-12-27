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
}

impl<'a> LoadedModuleSelector<'a> {
    pub(super) fn new(
        server: &'a LspServer,
        doc_uri: &'a str,
        doc_text: &'a str,
        offset: usize,
    ) -> Self {
        Self { inc_context: RequestIncContext::new(server, doc_uri, doc_text, offset) }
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

    /// Files that can declare the parent classes of `package`, as groups of
    /// indexes in order of preference. The files of one group contribute
    /// together, in the order Perl runs them.
    ///
    /// Unlike a sub, `@ISA` does not belong to one file: a script that reopens
    /// a package it loaded adds to, or replaces, the parents set by the module.
    /// The two are joined only when the include roots name the module file and
    /// the calling file is not itself a copy of that module. Otherwise the
    /// calling file answers alone, and another file in index order is used only
    /// when it declares no parents.
    pub(super) fn parent_sources(&self, package: &str, candidate_uris: &[&str]) -> Vec<Vec<usize>> {
        let calling_file = self.in_calling_file(candidate_uris);
        let single_file = candidate_uris.iter().all(|uri| Some(uri) == candidate_uris.first());
        let module_file =
            if single_file { None } else { self.in_module_file(package, candidate_uris) };
        if let (Some(calling), Some(module)) = (calling_file, module_file)
            && candidate_uris.get(calling) != candidate_uris.get(module)
            && !self.calling_file_is_a_copy_of(package)
        {
            return vec![vec![module, calling]];
        }
        let calling_uri = calling_file.and_then(|index| candidate_uris.get(index));
        let other = module_file
            .or_else(|| candidate_uris.iter().position(|uri| Some(uri) != calling_uri))
            .filter(|index| candidate_uris.get(*index) != calling_uri);
        calling_file.into_iter().chain(other).map(|index| vec![index]).collect()
    }

    /// Whether the calling file is named like the module file of `package`, so
    /// it runs in place of the loaded copy instead of reopening it.
    fn calling_file_is_a_copy_of(&self, package: &str) -> bool {
        source_path_from_uri(self.inc_context.doc_uri())
            .is_some_and(|path| path.ends_with(perl_module::module_name_to_path(package)))
    }

    fn in_calling_file(&self, candidate_uris: &[&str]) -> Option<usize> {
        let caller = source_path_from_uri(self.inc_context.doc_uri());
        candidate_uris.iter().position(|uri| {
            *uri == self.inc_context.doc_uri()
                || (caller.is_some() && source_path_from_uri(uri) == caller)
        })
    }

    /// The candidate in the first existing module file along the include roots.
    ///
    /// An unsaved module does not hide one that exists on disk further along,
    /// because Perl can't load it yet. It answers only when no root has a file.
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
        let mut unsaved = None;
        for root in &context.effective_roots {
            // `join` keeps an absolute root as it is.
            let module_file = context.root.join(&root.path).join(&relative_path);
            let indexed =
                candidates.iter().position(|path| path.as_deref() == Some(module_file.as_path()));
            if started.elapsed() >= budget {
                return unsaved.or(indexed);
            }
            if module_file.is_file() {
                return indexed.or_else(|| position_of_same_file(&candidates, &module_file));
            }
            unsaved = unsaved.or(indexed);
        }
        unsaved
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
