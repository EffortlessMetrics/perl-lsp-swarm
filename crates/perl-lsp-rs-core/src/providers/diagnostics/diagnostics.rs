//! Diagnostics provider for Perl code
//!
//! This module provides the core diagnostic generation functionality.
//!
//! # LSP Workflow Integration
//!
//! Runs in the Analyze stage: it takes the tree and errors from Parse, and can
//! consult the workspace Index through [`SemanticQueries`] for cross-file facts.
//!
//! # Client capability requirements
//!
//! None here. This provider returns byte-offset [`Diagnostic`] values; the server
//! converts them to the LSP protocol for the push or pull diagnostics capability
//! the client supports.
//!
//! # Usage Examples
//!
//! See [`DiagnosticsProvider::get_diagnostics`] for a compiled example:
//!
//! ```rust,ignore
//! let found = DiagnosticsProvider::new().get_diagnostics(&ast, &errors, source, None);
//! ```

use std::path::Path;
use std::sync::Arc;

use perl_parser_core::error::ParseError;
use perl_parser_core::{Node, RegexAnalysisTable};
use perl_semantic_facts::{
    DefinitionCandidate, EntityFact, EntityId, EntityKind, FileId, OccurrenceFact, RenamePlan,
    SafeDeletePlan, ScopeId, VisibleSymbol,
};
use perl_workspace::semantic::queries::{DynamicCallableEvidence, QueryContext, SemanticQueries};

use super::dedup::deduplicate_diagnostics;
use super::document_analysis::DocumentDiagnosticAnalysis;
use super::lints::common_mistakes::check_common_mistakes;
use super::lints::deprecated::check_deprecated_syntax;
use super::lints::duplicate_hash_keys::check_duplicate_hash_keys;
use super::lints::eval_error_flow::check_eval_error_flow;
use super::lints::feature_providers::FeatureProviders;
use super::lints::ffi_checklib::check_ffi_checklib;
use super::lints::goto_label::check_goto_labels;
use super::lints::loop_control_label::check_loop_control_labels;
use super::lints::missing_module::ModuleSearchPathDisplay;
use super::lints::package_subroutine::{
    check_duplicate_package, check_duplicate_subroutine, check_missing_package_declaration,
};
use super::lints::pod_coverage::check_pod_coverage;
use super::lints::printf_format::check_printf_format;
use super::lints::role_conflicts::check_role_conflicts;
use super::lints::security::check_security_with_canonical_regex;
use super::lints::source_filter::check_source_filter_risk;
use super::lints::stray_pod_cut::check_stray_pod_cut;
use super::lints::strict_warnings::check_strict_warnings_with_pragma_map;
use super::lints::undefined_method::check_undefined_methods;
use super::lints::unreachable_code::check_unreachable_code;
use super::lints::unused_imports::check_unused_imports;
use super::lints::version_compat::check_version_compat_with_pragma_map;
use super::lints::wantarray_branch::check_irrelevant_wantarray_branches;
use super::parse_errors::{parse_error_code, parse_error_severity};
use super::regex_canonical::project_canonical_regex_diagnostics;
use super::scope::scope_issues_to_diagnostics_with_semantics_ref;

// ── NullSemanticQueries ──

/// A no-op [`SemanticQueries`] implementation used as a fallback when no
/// workspace semantic data is available.
///
/// Returns empty/None for all queries. `dynamic_boundary_at` returns `None`,
/// so `scope_issues_to_diagnostics_with_semantics` degrades to the same
/// behavior as `scope_issues_to_diagnostics` when no semantic data is wired.
struct NullSemanticQueries;

impl SemanticQueries for NullSemanticQueries {
    fn symbol_at(
        &self,
        _file_id: FileId,
        _byte_offset: u32,
    ) -> Option<(EntityFact, OccurrenceFact)> {
        None
    }

    fn definitions(&self, _symbol: &str, _context: &QueryContext) -> Vec<DefinitionCandidate> {
        Vec::new()
    }

    fn references(&self, _entity_id: EntityId) -> Vec<OccurrenceFact> {
        Vec::new()
    }

    fn visible_symbols_at(
        &self,
        _file_id: FileId,
        _byte_offset: u32,
        _scope_id: Option<ScopeId>,
    ) -> Vec<VisibleSymbol> {
        Vec::new()
    }

    fn method_candidates(
        &self,
        _receiver_package: &str,
        _method_name: &str,
    ) -> Vec<DefinitionCandidate> {
        Vec::new()
    }

    fn rename_plan(&self, entity_id: EntityId, new_name: &str) -> RenamePlan {
        RenamePlan::new(entity_id, String::new(), new_name.to_string(), vec![], vec![], vec![])
    }

    fn safe_delete_plan(&self, entity_id: EntityId) -> SafeDeletePlan {
        SafeDeletePlan::new(entity_id, String::new(), vec![], vec![])
    }

    fn dynamic_boundary_at(
        &self,
        _file_id: FileId,
        _byte_offset: u32,
        _symbol: Option<&str>,
    ) -> Option<OccurrenceFact> {
        None
    }

    fn dynamic_callable_may_be_visible_at(
        &self,
        _file_id: FileId,
        _byte_offset: u32,
        _symbol: &str,
    ) -> Option<DynamicCallableEvidence> {
        None
    }
}

// Re-export diagnostic types from local internal types module.
#[allow(unused_imports)]
pub use super::internal_types::{Diagnostic, RelatedInformation};
#[allow(unused_imports)]
pub use perl_diagnostics::codes::{DiagnosticCode, DiagnosticSeverity};

/// Diagnostics provider
///
/// Analyzes Perl source code and generates diagnostic messages for
/// parse errors, scope issues, and lint warnings.
pub struct DiagnosticsProvider {
    /// Parser-retained canonical regex analysis for the document this provider
    /// will be asked about, when the caller holds one (#7024).
    ///
    /// A provider is constructed per document per publish, so this is document
    /// state, not shared state. It is `Arc` because the same retained table is
    /// owned by the document snapshot and must not be cloned per publish.
    regex_analysis: Option<Arc<RegexAnalysisTable>>,
}

impl Default for DiagnosticsProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl DiagnosticsProvider {
    /// Create a new diagnostics provider.
    ///
    /// Source text is supplied per call to [`Self::get_diagnostics`] and related
    /// methods; it is not stored on the provider to avoid an extra full-document
    /// allocation on every diagnostic publish (#5053).
    ///
    /// # Returns
    ///
    /// A provider with no retained regex analysis.
    ///
    /// # Examples
    ///
    /// See [`Self::get_diagnostics`] for a complete call.
    pub fn new() -> Self {
        Self { regex_analysis: None }
    }

    /// Publish regex findings from the parser-retained canonical analysis (#7024).
    ///
    /// `table` must be the analysis retained for the exact source that will be
    /// passed to the `get_diagnostics*` call. The provider re-checks that itself
    /// through [`RegexAnalysisTable::source_matches`] and silently declines a table
    /// that does not match, so a snapshot that raced an edit degrades to the
    /// compatibility path instead of publishing findings at stale offsets.
    ///
    /// Without a table the provider keeps its previous behavior exactly: regex
    /// findings arrive only as parser errors and as the AST-flag embedded-code lint.
    ///
    /// # Arguments
    ///
    /// * `table` - Regex analysis the parser retained for the document.
    ///
    /// # Returns
    ///
    /// This provider, publishing regex findings from `table` when it is current.
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let provider = DiagnosticsProvider::new().with_regex_analysis(snapshot_table);
    /// ```
    #[must_use]
    pub fn with_regex_analysis(mut self, table: Arc<RegexAnalysisTable>) -> Self {
        self.regex_analysis = Some(table);
        self
    }

    /// The retained analysis for `source`, or `None` when it is absent or stale.
    ///
    /// The table is bound to the text the *parser* saw, which is the document's
    /// code slice: everything before `__DATA__` / `__END__`. Comparing against the
    /// full document would decline every table for a document with a data section,
    /// silently dropping canonical regex diagnostics from a common Perl idiom.
    /// The code slice is a prefix, so every retained offset stays valid against the
    /// full text.
    fn canonical_regex_analysis(&self, source: &str) -> Option<&RegexAnalysisTable> {
        let code = perl_lexer::code_slice(source);
        self.regex_analysis.as_deref().filter(|table| table.source_matches(code))
    }

    /// Generate diagnostics for the given AST
    ///
    /// Analyzes the AST and parse errors to produce a list of diagnostics
    /// including parse errors, semantic issues, and lint warnings.
    ///
    /// `module_resolver` is an optional callback used by the missing-module lint
    /// (PL701). When `Some`, it is called with a bare module name and should return
    /// `true` if the module is resolvable (workspace or configured include paths).
    /// When `None`, the missing-module lint is skipped entirely.
    ///
    /// # Arguments
    ///
    /// * `ast` - Parsed document.
    /// * `parse_errors` - Errors reported by the parse that produced `ast`.
    /// * `source` - Text `ast` was parsed from.
    /// * `module_resolver` - Called with a module name and its byte offset.
    ///
    /// # Returns
    ///
    /// Deduplicated diagnostics. A parse error the parser could not recover from
    /// suppresses scope and lint checks, because the tree is then unreliable.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use perl_lsp_rs_core::providers::diagnostics::DiagnosticsProvider;
    /// use perl_parser_core::Parser;
    /// use std::sync::Arc;
    ///
    /// let source = "my $x = ;";
    /// let output = Parser::new(source).parse_with_recovery();
    /// let found = DiagnosticsProvider::new().get_diagnostics(
    ///     &Arc::new(output.ast),
    ///     &output.diagnostics,
    ///     source,
    ///     None,
    /// );
    /// assert!(!found.is_empty());
    /// ```
    pub fn get_diagnostics(
        &self,
        ast: &std::sync::Arc<Node>,
        parse_errors: &[ParseError],
        source: &str,
        module_resolver: Option<&dyn Fn(&str, usize) -> bool>,
    ) -> Vec<Diagnostic> {
        self.get_diagnostics_with_path(ast, parse_errors, source, module_resolver, &[], None)
    }

    /// Generate diagnostics for the given AST with optional source-path context.
    ///
    /// `module_search_paths` is the list of `@INC` paths that were searched during
    /// module resolution. When non-empty, PL701 diagnostics include these paths so
    /// the user can see where perl-lsp looked. Pass `&[]` when the paths are not
    /// available.
    ///
    /// # Arguments
    ///
    /// Takes the same arguments as [`Self::get_diagnostics`], plus:
    ///
    /// * `module_search_paths` - `@INC` paths to name in PL701 messages.
    /// * `source_path` - File path, used to skip the missing-package check for scripts.
    ///
    /// # Returns
    ///
    /// The deduplicated diagnostics described on [`Self::get_diagnostics`].
    ///
    /// # Examples
    ///
    /// Call it as shown on [`Self::get_diagnostics`], then pass `&[]` and `None` when there is no path context.
    pub fn get_diagnostics_with_path(
        &self,
        ast: &std::sync::Arc<Node>,
        parse_errors: &[ParseError],
        source: &str,
        module_resolver: Option<&dyn Fn(&str, usize) -> bool>,
        module_search_paths: &[String],
        source_path: Option<&Path>,
    ) -> Vec<Diagnostic> {
        // Delegate to the shared inner function with the null semantic queries
        // so dynamic-boundary suppression is dormant — legacy behavior preserved.
        self.get_diagnostics_with_path_and_semantics_impl(
            ast,
            parse_errors,
            source,
            module_resolver,
            module_search_paths,
            None,
            source_path,
            None,
            FileId(0),
            &NullSemanticQueries,
            None,
        )
    }

    /// Generate diagnostics with a folder-owned project version fallback for PL900.
    ///
    /// # Arguments
    ///
    /// Takes the same arguments as [`Self::get_diagnostics_with_path`], plus:
    ///
    /// * `project_version` - Perl version the project declares, for when the file
    ///   does not declare one.
    ///
    /// # Returns
    ///
    /// The deduplicated diagnostics described on [`Self::get_diagnostics`].
    ///
    /// # Examples
    ///
    /// Call it as shown on [`Self::get_diagnostics`], adding `&[], None, Some("v5.36")`.
    #[allow(clippy::too_many_arguments)]
    pub fn get_diagnostics_with_path_and_project_version(
        &self,
        ast: &std::sync::Arc<Node>,
        parse_errors: &[ParseError],
        source: &str,
        module_resolver: Option<&dyn Fn(&str, usize) -> bool>,
        module_search_paths: &[String],
        source_path: Option<&Path>,
        project_version: Option<&str>,
    ) -> Vec<Diagnostic> {
        self.get_diagnostics_with_path_and_semantics_impl(
            ast,
            parse_errors,
            source,
            module_resolver,
            module_search_paths,
            None,
            source_path,
            project_version,
            FileId(0),
            &NullSemanticQueries,
            None,
        )
    }

    /// Identical to [`Self::get_diagnostics_with_path`], but consumes a
    /// generation-owned [`DocumentDiagnosticAnalysis`] built by the caller
    /// instead of rebuilding the pragma/scope/symbol passes inline (#7286).
    ///
    /// Pass `analysis: Some(a)` when the caller already owns a
    /// `DocumentDiagnosticAnalysis` for this exact `ast` and `source` (e.g.
    /// from `ParsedSnapshot::diagnostic_analysis`). When
    /// `a.matches(ast, source)` is false — a different tree, a different
    /// source, or both — or `analysis` is `None`, this falls back to building
    /// a local analysis from `ast`/`source` exactly as
    /// [`Self::get_diagnostics_with_path`] does today — a stale or mismatched
    /// prebuilt analysis is never trusted and never changes the result.
    ///
    /// # Arguments
    ///
    /// Takes the same arguments as [`Self::get_diagnostics_with_path_and_project_version`], plus:
    ///
    /// * `analysis` - Prebuilt analysis of this exact `ast` and `source`, if any.
    ///
    /// # Returns
    ///
    /// The deduplicated diagnostics described on [`Self::get_diagnostics`].
    ///
    /// # Examples
    ///
    /// Call it as shown on [`Self::get_diagnostics_with_path_and_project_version`], adding `Some(&analysis)`.
    #[allow(clippy::too_many_arguments)]
    pub fn get_diagnostics_with_path_with_analysis(
        &self,
        ast: &std::sync::Arc<Node>,
        parse_errors: &[ParseError],
        source: &str,
        module_resolver: Option<&dyn Fn(&str, usize) -> bool>,
        module_search_paths: &[String],
        source_path: Option<&Path>,
        project_version: Option<&str>,
        analysis: Option<&DocumentDiagnosticAnalysis>,
    ) -> Vec<Diagnostic> {
        self.get_diagnostics_with_path_and_semantics_impl(
            ast,
            parse_errors,
            source,
            module_resolver,
            module_search_paths,
            None,
            source_path,
            project_version,
            FileId(0),
            &NullSemanticQueries,
            analysis,
        )
    }

    /// Generate diagnostics with labeled module-search context for PL701.
    ///
    /// This preserves the legacy resolver and source-path behavior while using
    /// labeled search roots for missing-module messages and suggestions.
    ///
    /// # Arguments
    ///
    /// Takes the same arguments as [`Self::get_diagnostics_with_path`], except:
    ///
    /// * `module_search_context` - Replaces `module_search_paths` with labeled roots.
    ///
    /// # Returns
    ///
    /// The deduplicated diagnostics described on [`Self::get_diagnostics`].
    ///
    /// # Examples
    ///
    /// Call it as shown on [`Self::get_diagnostics_with_path`], passing [`ModuleSearchPathDisplay`] values.
    pub fn get_diagnostics_with_search_context(
        &self,
        ast: &std::sync::Arc<Node>,
        parse_errors: &[ParseError],
        source: &str,
        module_resolver: Option<&dyn Fn(&str, usize) -> bool>,
        module_search_context: &[ModuleSearchPathDisplay],
        source_path: Option<&Path>,
    ) -> Vec<Diagnostic> {
        self.get_diagnostics_with_search_context_and_project_version(
            ast,
            parse_errors,
            source,
            module_resolver,
            module_search_context,
            source_path,
            None,
        )
    }

    /// Generate diagnostics with labeled search context and a project version fallback.
    ///
    /// # Arguments
    ///
    /// Takes the same arguments as [`Self::get_diagnostics_with_search_context`], plus:
    ///
    /// * `project_version` - Perl version the project declares, for when the file
    ///   does not declare one.
    ///
    /// # Returns
    ///
    /// The deduplicated diagnostics described on [`Self::get_diagnostics`].
    ///
    /// # Examples
    ///
    /// Call it as shown on [`Self::get_diagnostics_with_search_context`], adding `Some("v5.36")`.
    #[allow(clippy::too_many_arguments)]
    pub fn get_diagnostics_with_search_context_and_project_version(
        &self,
        ast: &std::sync::Arc<Node>,
        parse_errors: &[ParseError],
        source: &str,
        module_resolver: Option<&dyn Fn(&str, usize) -> bool>,
        module_search_context: &[ModuleSearchPathDisplay],
        source_path: Option<&Path>,
        project_version: Option<&str>,
    ) -> Vec<Diagnostic> {
        self.get_diagnostics_with_path_and_semantics_impl(
            ast,
            parse_errors,
            source,
            module_resolver,
            &[],
            Some(module_search_context),
            source_path,
            project_version,
            FileId(0),
            &NullSemanticQueries,
            None,
        )
    }

    /// Identical to [`Self::get_diagnostics_with_search_context`], but
    /// consumes a prebuilt [`DocumentDiagnosticAnalysis`] — see
    /// [`Self::get_diagnostics_with_path_with_analysis`] for the freshness
    /// contract.
    ///
    /// # Arguments
    ///
    /// Takes the same arguments as [`Self::get_diagnostics_with_search_context_and_project_version`], plus:
    ///
    /// * `analysis` - Prebuilt analysis of this exact `ast` and `source`, if any.
    ///
    /// # Returns
    ///
    /// The deduplicated diagnostics described on [`Self::get_diagnostics`].
    ///
    /// # Examples
    ///
    /// Call it as shown on [`Self::get_diagnostics_with_search_context_and_project_version`], adding `Some(&analysis)`.
    #[allow(clippy::too_many_arguments)]
    pub fn get_diagnostics_with_search_context_with_analysis(
        &self,
        ast: &std::sync::Arc<Node>,
        parse_errors: &[ParseError],
        source: &str,
        module_resolver: Option<&dyn Fn(&str, usize) -> bool>,
        module_search_context: &[ModuleSearchPathDisplay],
        source_path: Option<&Path>,
        project_version: Option<&str>,
        analysis: Option<&DocumentDiagnosticAnalysis>,
    ) -> Vec<Diagnostic> {
        self.get_diagnostics_with_path_and_semantics_impl(
            ast,
            parse_errors,
            source,
            module_resolver,
            &[],
            Some(module_search_context),
            source_path,
            project_version,
            FileId(0),
            &NullSemanticQueries,
            analysis,
        )
    }

    /// Generate diagnostics using real workspace semantic queries.
    ///
    /// Identical to [`Self::get_diagnostics_with_path`] but passes `file_id` and
    /// `semantic_queries` to the scope-issue converter so that
    /// `dynamic_callable_may_be_visible_at` and `dynamic_boundary_at` are
    /// consulted.  Dynamic-import and literal-eval-named-sub suppression are
    /// live when this method is used.
    ///
    /// Call sites that do not have workspace semantic data should continue to
    /// call [`Self::get_diagnostics_with_path`] — the fallback is preserved exactly.
    ///
    /// # Arguments
    ///
    /// Takes the same arguments as [`Self::get_diagnostics_with_path`], plus:
    ///
    /// * `file_id` - Workspace identity of this document.
    /// * `semantic_queries` - Workspace facts consulted by scope, role, and method checks.
    ///
    /// # Returns
    ///
    /// The deduplicated diagnostics described on [`Self::get_diagnostics`].
    ///
    /// # Examples
    ///
    /// Call it as shown on [`Self::get_diagnostics_with_path`], adding the file identity and `&queries`.
    #[allow(clippy::too_many_arguments)]
    pub fn get_diagnostics_with_path_and_semantics<Q: SemanticQueries>(
        &self,
        ast: &std::sync::Arc<Node>,
        parse_errors: &[ParseError],
        source: &str,
        module_resolver: Option<&dyn Fn(&str, usize) -> bool>,
        module_search_paths: &[String],
        source_path: Option<&Path>,
        file_id: FileId,
        semantic_queries: &Q,
    ) -> Vec<Diagnostic> {
        self.get_diagnostics_with_path_and_semantics_impl(
            ast,
            parse_errors,
            source,
            module_resolver,
            module_search_paths,
            None,
            source_path,
            None,
            file_id,
            semantic_queries,
            None,
        )
    }

    /// Generate semantic-aware diagnostics with a folder-owned project version fallback.
    ///
    /// # Arguments
    ///
    /// Takes the same arguments as [`Self::get_diagnostics_with_path_and_semantics`], plus:
    ///
    /// * `project_version` - Perl version the project declares, for when the file
    ///   does not declare one.
    ///
    /// # Returns
    ///
    /// The deduplicated diagnostics described on [`Self::get_diagnostics`].
    ///
    /// # Examples
    ///
    /// Call it as shown on [`Self::get_diagnostics_with_path_and_semantics`], with `Some("v5.36")` before the file identity.
    #[allow(clippy::too_many_arguments)]
    pub fn get_diagnostics_with_path_and_semantics_and_project_version<Q: SemanticQueries>(
        &self,
        ast: &std::sync::Arc<Node>,
        parse_errors: &[ParseError],
        source: &str,
        module_resolver: Option<&dyn Fn(&str, usize) -> bool>,
        module_search_paths: &[String],
        source_path: Option<&Path>,
        project_version: Option<&str>,
        file_id: FileId,
        semantic_queries: &Q,
    ) -> Vec<Diagnostic> {
        self.get_diagnostics_with_path_and_semantics_impl(
            ast,
            parse_errors,
            source,
            module_resolver,
            module_search_paths,
            None,
            source_path,
            project_version,
            file_id,
            semantic_queries,
            None,
        )
    }

    /// Identical to [`Self::get_diagnostics_with_path_and_semantics`], but
    /// consumes a prebuilt [`DocumentDiagnosticAnalysis`] — see
    /// [`Self::get_diagnostics_with_path_with_analysis`] for the freshness
    /// contract.
    ///
    /// # Arguments
    ///
    /// Takes the same arguments as [`Self::get_diagnostics_with_path_and_semantics`], plus:
    ///
    /// * `project_version` - Perl version the project declares, for when the file
    ///   does not declare one.
    /// * `analysis` - Prebuilt analysis of this exact `ast` and `source`, if any.
    ///
    /// # Returns
    ///
    /// The deduplicated diagnostics described on [`Self::get_diagnostics`].
    ///
    /// # Examples
    ///
    /// Call it as shown on [`Self::get_diagnostics_with_path_and_semantics`], adding `None, Some(&analysis)`.
    #[allow(clippy::too_many_arguments)]
    pub fn get_diagnostics_with_path_and_semantics_with_analysis<Q: SemanticQueries>(
        &self,
        ast: &std::sync::Arc<Node>,
        parse_errors: &[ParseError],
        source: &str,
        module_resolver: Option<&dyn Fn(&str, usize) -> bool>,
        module_search_paths: &[String],
        source_path: Option<&Path>,
        file_id: FileId,
        semantic_queries: &Q,
        project_version: Option<&str>,
        analysis: Option<&DocumentDiagnosticAnalysis>,
    ) -> Vec<Diagnostic> {
        self.get_diagnostics_with_path_and_semantics_impl(
            ast,
            parse_errors,
            source,
            module_resolver,
            module_search_paths,
            None,
            source_path,
            project_version,
            file_id,
            semantic_queries,
            analysis,
        )
    }

    /// Generate semantic-aware diagnostics with labeled module-search context.
    ///
    /// Callers should use this when they have both workspace semantic queries
    /// and labeled `@INC` roots from the runtime include-context builder.
    ///
    /// # Arguments
    ///
    /// Takes the same arguments as [`Self::get_diagnostics_with_path_and_semantics`], except:
    ///
    /// * `module_search_context` - Replaces `module_search_paths` with labeled roots.
    ///
    /// # Returns
    ///
    /// The deduplicated diagnostics described on [`Self::get_diagnostics`].
    ///
    /// # Examples
    ///
    /// Call it as shown on [`Self::get_diagnostics_with_path_and_semantics`], passing [`ModuleSearchPathDisplay`] values.
    #[allow(clippy::too_many_arguments)]
    pub fn get_diagnostics_with_search_context_and_semantics<Q: SemanticQueries>(
        &self,
        ast: &std::sync::Arc<Node>,
        parse_errors: &[ParseError],
        source: &str,
        module_resolver: Option<&dyn Fn(&str, usize) -> bool>,
        module_search_context: &[ModuleSearchPathDisplay],
        source_path: Option<&Path>,
        file_id: FileId,
        semantic_queries: &Q,
    ) -> Vec<Diagnostic> {
        self.get_diagnostics_with_search_context_and_semantics_and_project_version(
            ast,
            parse_errors,
            source,
            module_resolver,
            module_search_context,
            source_path,
            None,
            file_id,
            semantic_queries,
        )
    }

    /// Generate semantic-aware diagnostics with labeled search context and a project version fallback.
    ///
    /// # Arguments
    ///
    /// Takes the same arguments as [`Self::get_diagnostics_with_search_context_and_semantics`], plus:
    ///
    /// * `project_version` - Perl version the project declares, for when the file
    ///   does not declare one.
    ///
    /// # Returns
    ///
    /// The deduplicated diagnostics described on [`Self::get_diagnostics`].
    ///
    /// # Examples
    ///
    /// Call it as shown on [`Self::get_diagnostics_with_search_context_and_semantics`], with `Some("v5.36")` before the file identity.
    #[allow(clippy::too_many_arguments)]
    pub fn get_diagnostics_with_search_context_and_semantics_and_project_version<
        Q: SemanticQueries,
    >(
        &self,
        ast: &std::sync::Arc<Node>,
        parse_errors: &[ParseError],
        source: &str,
        module_resolver: Option<&dyn Fn(&str, usize) -> bool>,
        module_search_context: &[ModuleSearchPathDisplay],
        source_path: Option<&Path>,
        project_version: Option<&str>,
        file_id: FileId,
        semantic_queries: &Q,
    ) -> Vec<Diagnostic> {
        self.get_diagnostics_with_path_and_semantics_impl(
            ast,
            parse_errors,
            source,
            module_resolver,
            &[],
            Some(module_search_context),
            source_path,
            project_version,
            file_id,
            semantic_queries,
            None,
        )
    }

    /// Identical to [`Self::get_diagnostics_with_search_context_and_semantics`],
    /// but consumes a prebuilt [`DocumentDiagnosticAnalysis`] — see
    /// [`Self::get_diagnostics_with_path_with_analysis`] for the freshness
    /// contract.
    ///
    /// # Arguments
    ///
    /// Takes the same arguments as [`Self::get_diagnostics_with_search_context_and_semantics`], plus:
    ///
    /// * `project_version` - Perl version the project declares, for when the file
    ///   does not declare one.
    /// * `analysis` - Prebuilt analysis of this exact `ast` and `source`, if any.
    ///
    /// # Returns
    ///
    /// The deduplicated diagnostics described on [`Self::get_diagnostics`].
    ///
    /// # Examples
    ///
    /// Call it as shown on [`Self::get_diagnostics_with_search_context_and_semantics`], adding `None, Some(&analysis)`.
    #[allow(clippy::too_many_arguments)]
    pub fn get_diagnostics_with_search_context_and_semantics_with_analysis<Q: SemanticQueries>(
        &self,
        ast: &std::sync::Arc<Node>,
        parse_errors: &[ParseError],
        source: &str,
        module_resolver: Option<&dyn Fn(&str, usize) -> bool>,
        module_search_context: &[ModuleSearchPathDisplay],
        source_path: Option<&Path>,
        file_id: FileId,
        semantic_queries: &Q,
        project_version: Option<&str>,
        analysis: Option<&DocumentDiagnosticAnalysis>,
    ) -> Vec<Diagnostic> {
        self.get_diagnostics_with_path_and_semantics_impl(
            ast,
            parse_errors,
            source,
            module_resolver,
            &[],
            Some(module_search_context),
            source_path,
            project_version,
            file_id,
            semantic_queries,
            analysis,
        )
    }

    /// Shared implementation for both public `get_diagnostics_with_path*` variants.
    ///
    /// All diagnostic generation lives here; the public wrappers differ only in
    /// which `SemanticQueries` implementation and `FileId` they supply, and
    /// whether they hand in a prebuilt `analysis`.
    #[allow(clippy::too_many_arguments)]
    fn get_diagnostics_with_path_and_semantics_impl<Q: SemanticQueries>(
        &self,
        ast: &std::sync::Arc<Node>,
        parse_errors: &[ParseError],
        source: &str,
        module_resolver: Option<&dyn Fn(&str, usize) -> bool>,
        module_search_paths: &[String],
        module_search_context: Option<&[ModuleSearchPathDisplay]>,
        source_path: Option<&Path>,
        project_version: Option<&str>,
        file_id: FileId,
        semantic_queries: &Q,
        analysis: Option<&DocumentDiagnosticAnalysis>,
    ) -> Vec<Diagnostic> {
        let mut diagnostics = Vec::new();
        let source_len = source.len();

        // Convert parse errors to diagnostics
        for error in parse_errors {
            let message = match error {
                ParseError::UnexpectedToken { expected, found, .. } => {
                    let found_display = format_found_token(found);
                    build_enhanced_message(expected, found, &found_display)
                }
                ParseError::SyntaxError { message, .. } => message.clone(),
                ParseError::Advisory { message, .. } => message.clone(),
                ParseError::UnexpectedEof => "Unexpected end of input".to_string(),
                ParseError::LexerError { message } => message.clone(),
                other => other.to_string(),
            };

            // The parser owns error positions: `ParseError::location` is the single
            // authority for which variants carry a byte offset. Deriving the position
            // here from a second per-variant match is what previously pinned
            // `Recovered` (and every other unlisted variant) to offset 0 — i.e.
            // line 1, column 1 — regardless of where the error actually was.
            //
            // `UnexpectedEof` stores no offset and is anchored at end-of-input.
            // Variants that genuinely carry no position (`LexerError`,
            // `RecursionLimit`, `NestingTooDeep`, `Cancelled`, ...) still fall back
            // to the start of the file.
            let location = match error {
                ParseError::UnexpectedEof => source.len(),
                other => other.location().unwrap_or(0),
            };

            let range_start = location.min(source_len);
            let range_end = source
                .get(range_start..)
                .and_then(|suffix| suffix.chars().next())
                .map_or(range_start, |next| range_start + next.len_utf8());

            let suggestion = build_parse_error_suggestion(error);

            // Surface the suggestion as relatedInformation for IDE integration
            let related_information = suggestion
                .as_ref()
                .map(|s| {
                    vec![RelatedInformation {
                        location: (range_start, range_end),
                        message: format!("Suggestion: {s}"),
                    }]
                })
                .unwrap_or_default();

            let code = parse_error_code(error);

            diagnostics.push(Diagnostic {
                range: (range_start, range_end),
                severity: parse_error_severity(error),
                code: Some(code.as_str().to_string()),
                message,
                related_information,
                tags: Vec::new(),
                suggestion,
                fixable: code == DiagnosticCode::ParseError,
                critic_observation: None,
            });
        }

        // Canonical regex findings (#7024), published *outside* the blocking-parse-error
        // gate below.
        //
        // That gate exists because a salvaged AST makes semantic lints produce cascading
        // false positives (#5089). This is not a semantic lint: the retained table is
        // parser-owned geometry for the exact source, computed during the parse that
        // produced these very errors, and it is already declined outright when it does
        // not match the source. A syntax error elsewhere in the file does not make the
        // bytes of a regex body less certain.
        //
        // Gating it was a regression rather than a design choice. Before retention, a
        // backtracking risk arrived as a parser `Advisory` and was published in the loop
        // above, which runs ahead of the gate — so it survived a blocking error. The
        // session suppresses that legacy scan at the source, so with the projection
        // inside the gate the finding vanished for any file carrying an unrelated
        // syntax error. Measured on `my $re = qr/(a+)+b/;` plus an unclosed brace: the
        // compatibility path published the risk and the canonical path published
        // nothing. `a_backtracking_risk_survives_an_unrelated_blocking_parse_error`
        // pins it.
        let embedded_code_spans = match self.canonical_regex_analysis(source) {
            Some(table) => {
                diagnostics.extend(project_canonical_regex_diagnostics(table));
                super::regex_canonical::embedded_code_spans(table)
            }
            None => Vec::new(),
        };

        // PL412 is a source-text scan of POD directives, not an AST lint.
        // A stray `=cut` is visible in the bytes even when it amputates the
        // rest of the file and leaves blocking parse errors; the #5089 gate
        // would hide the one finding that explains the amputation. The
        // generation-owned record (bound to this exact source) moves the lex
        // cost to once per accepted generation (#19051 review); without a
        // matching analysis the lint lexes directly and emits the same events.
        let generation_stray_cuts =
            analysis.filter(|a| a.matches_source(source)).map(|a| a.stray_cut_opens());
        check_stray_pod_cut(source, generation_stray_cuts, &mut diagnostics);

        // Skip lint/scope analysis when there are blocking parse errors —
        // the salvaged AST is unreliable and produces cascading false
        // positives. Only parse-error diagnostics are shown in this case.
        // (#5089). Structured recovery is excluded from that rule: see
        // `suppresses_semantic_analysis`.
        let has_blocking_parse_error = parse_errors.iter().any(suppresses_semantic_analysis);

        if !has_blocking_parse_error {
            // Reuse a caller-supplied, generation-owned analysis when it
            // actually describes this `source`; otherwise build one locally.
            // This is the fail-safe half of the #7286 contract: a stale or
            // mismatched prebuilt analysis is never trusted, and this branch
            // makes the two paths (prebuilt vs. locally built) produce
            // byte-for-byte identical facts, so which path runs never changes
            // the returned diagnostics.
            let built_analysis;
            let analysis: &DocumentDiagnosticAnalysis = match analysis {
                Some(a) if a.matches(ast, source) => a,
                _ => {
                    built_analysis = DocumentDiagnosticAnalysis::build(ast, source);
                    &built_analysis
                }
            };

            // Scope-analysis issues detected for undeclared/unused/shadowing
            // variables. Read straight out of the shared analysis: the
            // borrowing form exists precisely so a generation-owned issue list
            // is not deep-cloned (two `String`s per issue) on every
            // evaluation, which is the cost sharing the analysis is meant to
            // remove rather than relocate.
            let mut scope_diagnostics = scope_issues_to_diagnostics_with_semantics_ref(
                analysis.scope_issues(),
                file_id,
                semantic_queries,
            );
            // The scope pass reports `say` in a file with no version. Like the
            // version lint, it must accept a `say` that a loaded module supplies.
            let feature_providers = FeatureProviders::new(ast, source);
            scope_diagnostics.retain(|diagnostic| {
                diagnostic.code.as_deref() != Some(DiagnosticCode::VersionIncompatFeature.as_str())
                    || !feature_providers.supplies("say", diagnostic.range.0)
            });
            diagnostics.extend(scope_diagnostics);

            // Detect heredoc anti-patterns
            let heredoc_diags = super::heredoc_antipatterns::detect_heredoc_antipatterns(source);
            diagnostics.extend(heredoc_diags);

            // Run lint checks
            check_strict_warnings_with_pragma_map(ast, analysis.pragma_map(), &mut diagnostics);
            check_deprecated_syntax(ast, &mut diagnostics);
            let symbol_table = analysis.symbol_table();
            check_common_mistakes(ast, symbol_table, &mut diagnostics);
            check_printf_format(ast, &mut diagnostics);

            // Package and subroutine diagnostics (PL200, PL201, PL300)
            check_missing_package_declaration(ast, source, source_path, &mut diagnostics);
            check_duplicate_package(ast, &mut diagnostics);
            check_duplicate_subroutine(ast, &mut diagnostics);

            // Moo/Moose role conflict diagnostics. Cross-file and transitive roles
            // resolve through the workspace semantic index; under NullSemanticQueries
            // the resolver returns empty and the lint degrades to same-file analysis.
            check_role_conflicts(
                ast,
                symbol_table,
                &|role| semantic_queries.transitive_role_methods(role),
                &mut diagnostics,
            );
            check_goto_labels(ast, symbol_table, &mut diagnostics);
            check_loop_control_labels(ast, symbol_table, &mut diagnostics);
            check_source_filter_risk(ast, &mut diagnostics);

            // Security anti-pattern detection (string eval, two-arg open, backtick exec).
            // The AST-flag embedded-code lint stays silent wherever the canonical
            // projection above already covered the same span, so one finding is not
            // published twice under two identities.
            check_security_with_canonical_regex(ast, &mut diagnostics, &embedded_code_spans);
            check_ffi_checklib(ast, &mut diagnostics);
            check_eval_error_flow(ast, &mut diagnostics);

            // Unused import detection
            check_unused_imports(ast, source, &mut diagnostics);

            // POD coverage for exported subroutines (PL304)
            check_pod_coverage(ast, source, &mut diagnostics);

            // Version compatibility lint (PL900)
            // Both contracts hold here: the folder-owned project-version
            // fallback main added, and this generation's shared pragma timeline
            // (#7286) instead of a fourth rebuild of it.
            check_version_compat_with_pragma_map(
                ast,
                source,
                analysis.pragma_map(),
                &mut diagnostics,
                project_version,
            );

            // Unreachable code detection (PL406)
            check_unreachable_code(ast, &mut diagnostics);

            // Irrelevant wantarray() branches (PL411, issue #2993)
            check_irrelevant_wantarray_branches(ast, &mut diagnostics);

            // Undefined method calls (PL306, issue #18771). The class must be
            // fully described by this file; the workspace index can only veto a
            // warning, because it does not know whether its method list for a
            // class is complete (#19908).
            check_undefined_methods(
                ast,
                source,
                &|class, method| {
                    method_may_exist_elsewhere(semantic_queries, file_id, class, method)
                },
                &mut diagnostics,
            );

            // Duplicate hash key detection (PL408)
            check_duplicate_hash_keys(ast, &mut diagnostics);

            // Missing module lint (PL701) — only when a resolver is provided
            if let Some(resolver) = module_resolver {
                if let Some(search_context) = module_search_context {
                    super::lints::missing_module::check_missing_modules_with_search_context(
                        ast,
                        source,
                        resolver,
                        search_context,
                        &mut diagnostics,
                    );
                } else {
                    super::lints::missing_module::check_missing_modules(
                        ast,
                        source,
                        resolver,
                        module_search_paths,
                        &mut diagnostics,
                    );
                }
            }
        } // end if !has_blocking_parse_error

        suppress_unused_imports_for_missing_modules(&mut diagnostics);

        // Remove duplicate diagnostics before returning
        deduplicate_diagnostics(&mut diagnostics);

        diagnostics
    }
}

/// Whether a parse error is severe enough to suppress the scope/lint/semantic stack.
///
/// `ParseError::blocks_clean_parse` answers a different question — whether the parse
/// earns a *clean compiler receipt* — and every non-`Advisory` variant answers "no"
/// to that, including `Recovered`. But `Recovered` is exactly the signal that the
/// parser repaired the construct and continued with a usable tree, so treating it as
/// a hard blocker silently deleted every lint and scope warning in the file for a
/// single missing paren. Structured recovery keeps the tree; the unrecoverable
/// variants do not.
pub(super) fn suppresses_semantic_analysis(error: &ParseError) -> bool {
    error.blocks_clean_parse() && !matches!(error, ParseError::Recovered { .. })
}

/// Whether this error set is the one that makes the provider skip its
/// scope/lint/semantic stack — the exact condition branched on above.
///
/// Proof-only, and exported for one reason: #7286's malformed-document
/// contracts live in `perl-lsp-rs`, where a fixture asserting "the analysis
/// still reaches the critic stage on a blocking parse error" is vacuous unless
/// its source really does produce a blocking error. The v3 parser's recovery
/// makes that impossible to read off the source text — an unbalanced brace may
/// come back as `Recovered`, which deliberately does *not* suppress — so the
/// premise has to be measured, and measured with this predicate rather than a
/// re-derivation of it that could drift.
///
/// Gated exactly like the native-critic counters: compiled for this crate's
/// tests and for a downstream crate that opts in with `test-instrumentation`,
/// never in a production build, so proof-only observability does not become
/// supported public API.
///
/// # Arguments
///
/// * `errors` - Errors reported by one parse.
///
/// # Returns
///
/// `true` when any error blocks analysis; errors the parser recovered from do not.
///
/// # Examples
///
/// ```rust,ignore
/// assert!(!parse_errors_suppress_semantic_analysis(&[]));
/// ```
#[cfg(any(test, feature = "test-instrumentation"))]
#[must_use]
pub fn parse_errors_suppress_semantic_analysis(errors: &[ParseError]) -> bool {
    errors.iter().any(suppresses_semantic_analysis)
}

/// Whether the workspace gives any reason to believe `method` exists on
/// `class` although the open file proves otherwise: a callable of that name
/// anywhere, an `AUTOLOAD` for the class, or another file that declares the same
/// package.
fn method_may_exist_elsewhere<Q: SemanticQueries>(
    semantic_queries: &Q,
    file_id: FileId,
    class: &str,
    method: &str,
) -> bool {
    let context = QueryContext::new(file_id, None, None);
    let callable = semantic_queries.definitions(method, &context).iter().any(|candidate| {
        matches!(
            candidate.kind,
            EntityKind::Subroutine
                | EntityKind::Method
                | EntityKind::GeneratedMember
                | EntityKind::Constant
                | EntityKind::Field
        )
    });
    let autoload = format!("{class}::AUTOLOAD");
    let autoloads = ["AUTOLOAD", autoload.as_str()].into_iter().any(|name| {
        semantic_queries
            .definitions(name, &context)
            .iter()
            .any(|candidate| candidate.canonical_name == autoload)
    });
    callable || autoloads || {
        let declaring_sources: std::collections::HashSet<_> = semantic_queries
            .definitions(class, &context)
            .iter()
            .filter(|candidate| {
                candidate.canonical_name == class
                    && matches!(
                        candidate.kind,
                        EntityKind::Package | EntityKind::Class | EntityKind::Role
                    )
            })
            .map(|candidate| {
                semantic_queries.anchor_source_span(candidate.anchor_id).map(|span| span.source_uri)
            })
            .collect();
        declaring_sources.len() > 1
    }
}

fn suppress_unused_imports_for_missing_modules(diagnostics: &mut Vec<Diagnostic>) {
    let missing_module_ranges: Vec<_> = diagnostics
        .iter()
        .filter(|diag| diag.code.as_deref() == Some(DiagnosticCode::ModuleNotFound.as_str()))
        .map(|diag| diag.range)
        .collect();

    if missing_module_ranges.is_empty() {
        return;
    }

    diagnostics.retain(|diag| {
        diag.code.as_deref() != Some(DiagnosticCode::UnusedImport.as_str())
            || !missing_module_ranges.contains(&diag.range)
    });
}

fn format_found_token(found: &str) -> String {
    if found.is_empty() || found == "<EOF>" {
        "end of input".to_string()
    } else {
        format!("`{found}`")
    }
}

/// Build an enhanced error message with Perl-specific context.
fn build_enhanced_message(expected: &str, found: &str, found_display: &str) -> String {
    let expected_lower = expected.to_lowercase();

    // Missing semicolon
    if expected.contains(';') || expected_lower.contains("semicolon") {
        return format!("Missing semicolon after statement. Add `;` here (found {found_display})");
    }

    // Expected variable after my/our/local/state
    if expected_lower.contains("variable") {
        return format!(
            "Expected a variable like `$foo`, `@bar`, or `%hash` here, found {found_display}"
        );
    }

    // Unexpected closing delimiter -- possible mismatch
    if found == "}" || found == ")" || found == "]" {
        let opener = match found {
            "}" => "{",
            ")" => "(",
            "]" => "[",
            _ => "",
        };
        return format!(
            "Unexpected `{found}` -- possible unmatched brace. \
             Check the opening `{opener}` earlier in this scope"
        );
    }

    // Default
    format!("Expected {expected}, found {found_display}")
}

/// Build a contextual suggestion for a parse error based on the expected/found tokens.
///
/// Each suggestion is designed to be actionable: the user should be able to read
/// the suggestion and know exactly what to change.
fn build_parse_error_suggestion(error: &ParseError) -> Option<String> {
    build_parse_error_hint(error, "")
}

/// Build an actionable hint for a parse error.
///
/// This is the shared implementation used by both the AST-present and fallback diagnostic
/// paths. `base_message` is the human-readable error text already derived from the error
/// variant; it is used for pattern-matching on `SyntaxError` cases where the variant's
/// `message` field may differ from what was already formatted for display.
///
/// Returns `None` when no targeted hint is available for this error pattern.
///
/// # Arguments
///
/// * `error` - The parse error to explain.
/// * `base_message` - The message already shown for `error`; may be empty.
///
/// # Returns
///
/// A suggested fix, or `None` when no targeted hint applies.
///
/// # Examples
///
/// ```rust
/// use perl_lsp_rs_core::providers::diagnostics::build_parse_error_hint;
/// use perl_parser_core::ParseError;
///
/// let error = ParseError::unexpected("expression", ";", 8);
/// assert!(build_parse_error_hint(&error, "").is_some());
/// ```
pub fn build_parse_error_hint(error: &ParseError, base_message: &str) -> Option<String> {
    match error {
        ParseError::UnexpectedToken { expected, found, .. } => {
            // Missing semicolon: parser expected ';' or found something when ';' was expected
            if expected.contains(';') || expected.contains("semicolon") {
                return Some("Missing semicolon after statement. Add `;` here.".to_string());
            }
            // Found ';' when expecting something else often means missing expression
            if found == ";" {
                return Some(format!(
                    "A {expected} is required here -- the statement appears incomplete"
                ));
            }
            // Unexpected closing brace/paren
            if found == "}" || found == ")" || found == "]" {
                return Some(format!("Check for a missing {expected} before '{found}'"));
            }
            // Missing opening brace after sub/if/while/for
            if expected.contains('{') || expected.contains("block") {
                return Some(format!(
                    "Add an opening '{{' to start the block (found {found})"
                ));
            }
            // Missing closing paren in function call or condition
            if expected.contains(')') {
                return Some(
                    "Add a closing ')' -- there may be an unmatched opening '('".to_string(),
                );
            }
            // Missing closing bracket
            if expected.contains(']') {
                return Some(
                    "Add a closing ']' -- there may be an unmatched opening '['".to_string(),
                );
            }
            // Expected a variable (e.g. after my/our/local/state)
            if expected.to_lowercase().contains("variable") {
                return Some(
                    "Expected a variable like `$foo`, `@bar`, or `%hash` after the declaration keyword".to_string(),
                );
            }
            // Comma expected between list elements
            if expected.contains(',') || expected.to_lowercase().contains("comma") {
                return Some(
                    "Expected `,` between list elements -- check for a missing comma".to_string(),
                );
            }
            // Unexpected token that looks like a lexer failure (e.g. from an unclosed string)
            if found.contains("unknown token") {
                return Some(
                    "Check for an unclosed string, regex, or heredoc near this position"
                        .to_string(),
                );
            }
            None
        }
        ParseError::UnexpectedEof => Some(
            "The file ended unexpectedly -- check for unclosed delimiters or missing semicolons"
                .to_string(),
        ),
        ParseError::UnclosedDelimiter { delimiter } => {
            Some(format!("Add a matching closing '{delimiter}'"))
        }
        ParseError::SyntaxError { message, .. } | ParseError::Advisory { message, .. } => {
            // Provide targeted suggestions for known syntax error patterns.
            // Check both the stored message and the pre-formatted base_message.
            let msg_lower = message.to_lowercase();
            let base_lower = base_message.to_lowercase();
            if msg_lower.contains("semicolon") || msg_lower.contains("missing ;") {
                Some("Add a ';' at the end of the statement".to_string())
            } else if msg_lower.contains("heredoc") || base_lower.contains("heredoc") {
                Some(
                    "Check that the heredoc terminator appears on its own line with no extra whitespace"
                        .to_string(),
                )
            } else if msg_lower.contains("unclosed")
                || (msg_lower.contains("block") && msg_lower.contains("expected"))
                || msg_lower.contains("missing '}'")
            {
                Some(
                    "Unclosed `{` -- check for a missing `}` to close the block".to_string(),
                )
            } else {
                None
            }
        }
        ParseError::LexerError { message } => {
            let msg_lower = message.to_lowercase();
            if msg_lower.contains("unterminated") || msg_lower.contains("unclosed") {
                Some(
                    "Check for an unclosed string, regex, or heredoc near this position"
                        .to_string(),
                )
            } else if msg_lower.contains("invalid") && msg_lower.contains("character") {
                Some(
                    "Remove or replace the invalid character -- Perl source should be valid UTF-8 or the encoding declared with 'use utf8;'"
                        .to_string(),
                )
            } else {
                None
            }
        }
        ParseError::RecursionLimit => Some(
            "The code is too deeply nested -- consider refactoring into smaller subroutines"
                .to_string(),
        ),
        ParseError::InvalidNumber { literal } => Some(format!(
            "'{literal}' is not a valid number -- check for misplaced underscores or invalid digits"
        )),
        ParseError::InvalidString => Some(
            "Check for a missing closing quote or an invalid escape sequence".to_string(),
        ),
        ParseError::InvalidRegex { .. } => Some(
            "Check the regex pattern for unmatched delimiters, invalid quantifiers, or unescaped metacharacters"
                .to_string(),
        ),
        ParseError::NestingTooDeep { .. } => Some(
            "Reduce nesting depth by extracting inner logic into named subroutines".to_string(),
        ),
        ParseError::Cancelled => None,
        // Recovered errors: the parser inserted a synthetic node and continued.
        // No user-facing suggestion is needed — the partial AST is still usable.
        ParseError::Recovered { .. } => None,
        // Forward-compatible fallback for future variants (#2898)
        _ => None,
    }
}
