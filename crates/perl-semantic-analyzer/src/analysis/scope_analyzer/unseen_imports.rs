//! Imports whose variables this file does not show.
//!
//! `use Foo ':consts'` can declare any variable that `Foo` puts in that tag, so
//! the file alone cannot prove that `$LIMIT` is undeclared after it. This module
//! lists such imports, and a caller that knows other files decides from there.

use super::imports::{has_empty_import_list, is_pragma, module_name, qw_words};
use crate::ast::{Node, NodeKind};

/// An import that may declare variables in the package that contains it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnseenImport {
    /// The imported module.
    pub module: String,
    /// The package that receives the names.
    pub package: String,
    /// Byte offset from which the import is in effect.
    pub start: usize,
    /// Which of the module's exports are imported.
    pub request: ImportRequest,
}

/// Which exports of a module an import asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ImportRequest {
    /// `use Foo;`: the module's `@EXPORT`.
    Defaults,
    /// `use Foo ':tag', '-group'`: tag names without the leading character.
    Tags(Vec<String>),
    /// Arguments that only the module can interpret, such as `use Foo @list`.
    Unknown,
}

/// Modules known to export no variables, whatever tag or option they are given.
/// The core modules were checked by loading them with Perl 5.38. A module that
/// is missing here only makes the analysis more cautious.
const MODULES_WITHOUT_VARIABLES: &[&str] = &[
    "Benchmark",
    "Carp",
    "CGI",
    "Encode",
    "Errno",
    "Fcntl",
    "File::Glob",
    "File::Spec::Functions",
    "File::Temp",
    "IPC::SysV",
    "List::Util",
    "Math::Complex",
    "Math::Trig",
    "Mojo::Base",
    "POSIX",
    "Scalar::Util",
    "Storable",
    "Sys::Syslog",
    "Term::ANSIColor",
    "Test::Needs",
    "Test::Requires",
    "Text::Balanced",
    "Time::HiRes",
    "Time::Piece",
    "Unicode::Normalize",
];

/// Modules whose arguments are options, which the scope analyzer already reads.
const MODULES_WITH_OPTIONS: &[&str] = &["Config", "English", "Getopt::Long", "Test::More"];

/// The imports of `ast` that may declare variables, in source order.
#[must_use]
pub fn unseen_imports(ast: &Node, code: &str) -> Vec<UnseenImport> {
    let mut imports = Vec::new();
    visit(ast, "main", false, code, &mut imports);
    imports
}

/// The package that the code at `offset` belongs to.
#[must_use]
pub fn package_at(ast: &Node, offset: usize) -> &str {
    fn visit<'a>(node: &'a Node, offset: usize, package: &mut &'a str) {
        match &node.kind {
            NodeKind::Program { statements } | NodeKind::Block { statements } => {
                for statement in statements.iter().take_while(|s| s.location.start <= offset) {
                    match &statement.kind {
                        NodeKind::Package { name, block: None, .. } => *package = name,
                        _ if offset < statement.location.end => visit(statement, offset, package),
                        _ => {}
                    }
                }
            }
            NodeKind::Package { name, block: Some(block), .. } => {
                if (block.location.start..block.location.end).contains(&offset) {
                    *package = name;
                    visit(block, offset, package);
                }
            }
            _ => node.for_each_child(|child| {
                if (child.location.start..child.location.end).contains(&offset) {
                    visit(child, offset, package);
                }
            }),
        }
    }
    let mut package = "main";
    visit(ast, offset, &mut package);
    package
}

fn visit<'a>(
    node: &'a Node,
    mut package: &'a str,
    mut in_begin: bool,
    code: &str,
    out: &mut Vec<UnseenImport>,
) {
    let mut record = |module: &str, request: Option<ImportRequest>| {
        let module = module_name(module);
        let reads_no_unseen_names = is_pragma(module) && module != "vars"
            || MODULES_WITHOUT_VARIABLES.contains(&module)
            || MODULES_WITH_OPTIONS.contains(&module);
        if let Some(request) = request.filter(|_| !reads_no_unseen_names) {
            out.push(UnseenImport {
                module: module.to_string(),
                package: package.to_string(),
                start: node.location.end,
                request,
            });
        }
    };
    match &node.kind {
        NodeKind::Program { statements } | NodeKind::Block { statements } => {
            for statement in statements {
                if let NodeKind::Package { name, block: None, .. } = &statement.kind {
                    package = name;
                }
                visit(statement, package, in_begin, code, out);
            }
            return;
        }
        NodeKind::Package { name, block: Some(block), .. } => {
            visit(block, name, in_begin, code, out);
            return;
        }
        NodeKind::Use { module, args, .. } => {
            if !(args.is_empty() && has_empty_import_list(code, node)) {
                let request = if module == "if" {
                    // `use if COND, Module => ':tag'` imports from another module.
                    let has_tag = |arg: &String| arg.contains([':']) && !arg.contains("::");
                    args.iter().any(has_tag).then_some(ImportRequest::Unknown)
                } else {
                    requested_exports(args)
                };
                record(module, request);
            }
        }
        NodeKind::PhaseBlock { phase, .. } if phase == "BEGIN" => in_begin = true,
        // Outside `BEGIN` the import runs after the file has been compiled.
        NodeKind::MethodCall { object, method, args } if in_begin && method == "import" => {
            if let NodeKind::Identifier { name } = &object.kind {
                let list = args
                    .first()
                    .zip(args.last())
                    .and_then(|(first, last)| code.get(first.location.start..last.location.end));
                record(
                    name,
                    match list {
                        None => Some(ImportRequest::Defaults),
                        Some(list) => list
                            .contains(['$', '@', '%', ':', '-', '/', '!'])
                            .then_some(ImportRequest::Unknown),
                    },
                );
            }
        }
        _ => {}
    }
    node.for_each_child(|child| visit(child, package, in_begin, code, out));
}

/// What the arguments of a `use` ask for beyond the names they spell out, or
/// `None` when every argument is a plain name.
fn requested_exports(args: &[String]) -> Option<ImportRequest> {
    if args.is_empty() {
        return Some(ImportRequest::Defaults);
    }
    let mut tags = Vec::new();
    for arg in args.iter().map(|arg| arg.trim()) {
        let quoted = arg.starts_with(['\'', '"']);
        let words: Vec<&str> = match qw_words(arg) {
            Some(words) => words.collect(),
            None if quoted => vec![arg.trim_matches(['\'', '"'])],
            // An unquoted `$x`, `@list`, `{ ... }` or `[ ... ]` is computed.
            None if arg.starts_with(['$', '@', '%', '&', '{', '[', '\\']) => {
                return Some(ImportRequest::Unknown);
            }
            None => vec![arg],
        };
        for word in words {
            if let Some(tag) = word.strip_prefix([':', '-']).filter(|tag| is_word(tag)) {
                tags.push(tag.to_string());
            } else if !is_plain_argument(word) {
                return Some(ImportRequest::Unknown);
            }
        }
    }
    (!tags.is_empty()).then_some(ImportRequest::Tags(tags))
}

fn is_word(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// A symbol name, a number or version, or list punctuation. Anything else, such
/// as `/pattern/`, `!name` or `Some::Class`, has a meaning only the module knows.
fn is_plain_argument(word: &str) -> bool {
    let name = word.strip_prefix(['$', '@', '%', '&', '*']).unwrap_or(word);
    is_word(name)
        || word.is_empty()
        || matches!(word, "=>" | "," | "(" | ")")
        || word.starts_with(|c: char| c.is_ascii_digit())
}
