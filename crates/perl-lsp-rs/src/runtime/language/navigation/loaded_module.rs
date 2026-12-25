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
        let caller = source_path_from_uri(self.inc_context.doc_uri());
        let candidates: Vec<Option<PathBuf>> =
            candidate_uris.iter().map(|uri| source_path_from_uri(uri)).collect();
        if let Some(own) = candidate_uris.iter().zip(&candidates).position(|(uri, path)| {
            *uri == self.inc_context.doc_uri() || (path.is_some() && *path == caller)
        }) {
            return Some(own);
        }
        if !perl_module::is_lookup_safe_module_name(package) {
            return None;
        }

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
