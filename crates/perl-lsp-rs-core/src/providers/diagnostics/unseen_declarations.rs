//! Variables that an import or another file may declare.
//!
//! The scope analyzer reads one file, so after `use Foo ':consts'` it reports
//! every `$LIMIT` that `Foo` exports as undeclared. This module looks the tag up
//! in the workspace. When the tag's members are not known, neither is the error,
//! and the variable is not reported.

use perl_parser_core::Node;
use perl_semantic_analyzer::scope_analyzer::{
    ImportRequest, PackageMap, ScopeIssue, UnseenImport, unseen_imports,
};
use perl_semantic_facts::FileId;
use perl_workspace::semantic::queries::SemanticQueries;
use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};

/// Answers whether an undeclared variable may be declared out of sight.
pub(super) struct UnseenDeclarations<'a, Q: SemanticQueries> {
    ast: &'a Node,
    source: &'a str,
    queries: &'a Q,
    /// Collected for the first undeclared variable; most files have none.
    imports: OnceCell<Vec<UnseenImport>>,
    packages: OnceCell<PackageMap<'a>>,
    file_id: FileId,
    /// `use vars` names per package, looked up once.
    package_variables: RefCell<HashMap<&'a str, HashSet<String>>>,
}

impl<'a, Q: SemanticQueries> UnseenDeclarations<'a, Q> {
    pub(super) fn new(ast: &'a Node, source: &'a str, queries: &'a Q, file_id: FileId) -> Self {
        Self {
            ast,
            source,
            queries,
            imports: OnceCell::new(),
            packages: OnceCell::new(),
            file_id,
            package_variables: RefCell::default(),
        }
    }

    /// Whether the variable of an `UndeclaredVariable` issue is imported, may be
    /// imported, or is declared by another file of the same package.
    pub(super) fn may_declare(&self, issue: &ScopeIssue) -> bool {
        let offset = issue.range.0;
        let package = self.packages.get_or_init(|| PackageMap::new(self.ast)).package_at(offset);
        let names = declared_names(issue, self.source);
        self.imports
            .get_or_init(|| unseen_imports(self.ast, self.source))
            .iter()
            .filter(|import| import.package == package && import.start <= offset)
            .any(|import| self.may_import(import, &names))
            || self.is_package_variable(package, &names)
    }

    fn is_package_variable(&self, package: &'a str, names: &[String]) -> bool {
        // Unrelated scripts all share `main`, so it proves nothing there.
        package != "main" && {
            let mut cache = self.package_variables.borrow_mut();
            let variables = cache
                .entry(package)
                .or_insert_with(|| self.queries.package_variables(package, self.file_id));
            names.iter().any(|name| variables.contains(name))
        }
    }

    fn may_import(&self, import: &UnseenImport, names: &[String]) -> bool {
        let exports = self.queries.module_exports(&import.module);
        let lists_name = |members: &[String]| members.iter().any(|member| names.contains(member));
        match &import.request {
            // Few modules export variables unasked, so only a known export counts.
            ImportRequest::Defaults => {
                exports.is_some_and(|exports| lists_name(&exports.default_exports))
            }
            ImportRequest::Tags(tags) => tags.iter().any(|tag| {
                let members = exports.and_then(|exports| {
                    let listed = exports.tags.iter().find(|listed| listed.name == *tag);
                    match listed {
                        Some(listed) => Some(&listed.members),
                        None if tag == "DEFAULT" => {
                            Some(&exports.default_exports).filter(|names| !names.is_empty())
                        }
                        None => None,
                    }
                });
                members.is_none_or(|members| lists_name(members))
            }),
            ImportRequest::Names(listed) => lists_name(listed),
            _ => true,
        }
    }
}

/// The declarations, with sigil, that would make the variable of `issue` legal:
/// `$x[0]` needs `@x`. All three when the source around it does not say.
fn declared_names(issue: &ScopeIssue, source: &str) -> Vec<String> {
    let name = issue.variable_name.as_str();
    let bare = name.trim_start_matches(['$', '@', '%', '#']);
    let is_spelled_out = source.get(issue.range.0..issue.range.1) == Some(name);
    // `$$x{a}` and `@$x[0, 1]` go through the reference in `$x`.
    let is_reference =
        source.get(..issue.range.0).is_some_and(|before| before.ends_with(['$', '@']));
    let next = source.get(issue.range.1..).and_then(|rest| rest.chars().next());
    let sigils: &[char] = match (is_spelled_out, next) {
        (false, _) => &['$', '@', '%'],
        (true, _) if is_reference => &['$'],
        (true, Some('[')) => &['@'],
        (true, Some('{')) => &['%'],
        (true, _) if name.starts_with("$#") || name.starts_with('@') => &['@'],
        (true, _) if name.starts_with('%') => &['%'],
        (true, _) => &['$'],
    };
    // `%$x{a}` is a slice through `$x`, but `7 %$x{a}` divides by an element.
    let may_be_slice =
        is_spelled_out && source.get(..issue.range.0).is_some_and(|before| before.ends_with('%'));
    let reference = may_be_slice.then_some(&'$');
    sigils.iter().chain(reference).map(|sigil| format!("{sigil}{bare}")).collect()
}
