//! Which subs and variables a file's declarations and imports make visible.
//!
//! Strict diagnostics may only claim "this name does not exist" when the file
//! itself proves it. A `use Module;` whose export list is not in the catalog
//! below can install any sub, so barewords in the importing package are then
//! unknown rather than wrong.

use super::split_variable_name;
use crate::ast::{Node, NodeKind};
use perl_module::resolve_known_export_tag;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

/// `*NAME` globs exported by `use English` that stand for a scalar.
const ENGLISH_SCALARS: &[&str] = &[
    "$ARG",
    "$LAST_PAREN_MATCH",
    "$INPUT_LINE_NUMBER",
    "$NR",
    "$INPUT_RECORD_SEPARATOR",
    "$RS",
    "$OUTPUT_AUTOFLUSH",
    "$OUTPUT_FIELD_SEPARATOR",
    "$OFS",
    "$OUTPUT_RECORD_SEPARATOR",
    "$ORS",
    "$LIST_SEPARATOR",
    "$SUBSCRIPT_SEPARATOR",
    "$SUBSEP",
    "$FORMAT_PAGE_NUMBER",
    "$FORMAT_LINES_PER_PAGE",
    "$FORMAT_LINES_LEFT",
    "$FORMAT_NAME",
    "$FORMAT_TOP_NAME",
    "$FORMAT_LINE_BREAK_CHARACTERS",
    "$FORMAT_FORMFEED",
    "$CHILD_ERROR",
    "$OS_ERROR",
    "$ERRNO",
    "$EXTENDED_OS_ERROR",
    "$EVAL_ERROR",
    "$PROCESS_ID",
    "$PID",
    "$REAL_USER_ID",
    "$UID",
    "$EFFECTIVE_USER_ID",
    "$EUID",
    "$REAL_GROUP_ID",
    "$GID",
    "$EFFECTIVE_GROUP_ID",
    "$EGID",
    "$PROGRAM_NAME",
    "$PERL_VERSION",
    "$OLD_PERL_VERSION",
    "$ACCUMULATOR",
    "$COMPILING",
    "$DEBUGGING",
    "$SYSTEM_FD_MAX",
    "$INPLACE_EDIT",
    "$PERLDB",
    "$BASETIME",
    "$WARNING",
    "$EXECUTABLE_NAME",
    "$OSNAME",
    "$LAST_REGEXP_CODE_RESULT",
    "$EXCEPTIONS_BEING_CAUGHT",
    "$LAST_SUBMATCH_RESULT",
    // Aggregate slots of the same globs.
    "@ARG",
    "@LAST_MATCH_START",
    "@LAST_MATCH_END",
    "%LAST_PAREN_MATCH",
    "%OS_ERROR",
    "%ERRNO",
];

/// What `use English` adds unless the list says `-no_match_vars`.
const ENGLISH_MATCH_SCALARS: &[&str] = &["$MATCH", "$PREMATCH", "$POSTMATCH"];

/// Variables a module puts into its caller whatever the import list says
/// (`English`) or when there is no list (`Config`, `Getopt::Long`).
fn exported_variables(module: &str, has_import_list: bool) -> &'static [&'static str] {
    match module {
        "English" => ENGLISH_SCALARS,
        "Config" | "ExtUtils::MakeMaker::Config" if !has_import_list => &["%Config"],
        "Test::More" => &["$TODO"],
        "Getopt::Long" if !has_import_list => &["$REQUIRE_ORDER", "$PERMUTE", "$RETURN_IN_ORDER"],
        _ => &[],
    }
}

/// Subs in `@EXPORT` of common modules, or `None` when the module's default
/// exports are unknown. Taken from the Perl 5.38 core modules, Moo 2.005005 and
/// Moose 2.2207. A list must be complete: a missing name is a false error.
fn default_exported_subs(module: &str) -> Option<&'static [&'static str]> {
    Some(match module {
        "Carp" => &["confess", "croak", "carp"],
        "Cwd" => &["cwd", "getcwd", "fastcwd", "fastgetcwd"],
        "Data::Dumper" => &["Dumper"],
        "Fcntl" => &[
            "FD_CLOEXEC",
            "F_ALLOCSP",
            "F_ALLOCSP64",
            "F_COMPAT",
            "F_DUP2FD",
            "F_DUPFD",
            "F_EXLCK",
            "F_FREESP",
            "F_FREESP64",
            "F_FSYNC",
            "F_FSYNC64",
            "F_GETFD",
            "F_GETFL",
            "F_GETLK",
            "F_GETLK64",
            "F_GETOWN",
            "F_NODNY",
            "F_POSIX",
            "F_RDACC",
            "F_RDDNY",
            "F_RDLCK",
            "F_RWACC",
            "F_RWDNY",
            "F_SETFD",
            "F_SETFL",
            "F_SETLK",
            "F_SETLK64",
            "F_SETLKW",
            "F_SETLKW64",
            "F_SETOWN",
            "F_SHARE",
            "F_SHLCK",
            "F_UNLCK",
            "F_UNSHARE",
            "F_WRACC",
            "F_WRDNY",
            "F_WRLCK",
            "O_ACCMODE",
            "O_ALIAS",
            "O_APPEND",
            "O_ASYNC",
            "O_BINARY",
            "O_CREAT",
            "O_DEFER",
            "O_DIRECT",
            "O_DIRECTORY",
            "O_DSYNC",
            "O_EXCL",
            "O_EXLOCK",
            "O_LARGEFILE",
            "O_NDELAY",
            "O_NOCTTY",
            "O_NOFOLLOW",
            "O_NOINHERIT",
            "O_NONBLOCK",
            "O_RANDOM",
            "O_RAW",
            "O_RDONLY",
            "O_RDWR",
            "O_RSRC",
            "O_RSYNC",
            "O_SEQUENTIAL",
            "O_SHLOCK",
            "O_SYNC",
            "O_TEMPORARY",
            "O_TEXT",
            "O_TRUNC",
            "O_WRONLY",
        ],
        "File::Basename" => &["fileparse", "fileparse_set_fstype", "basename", "dirname"],
        "File::Copy" => &["copy", "move"],
        "File::Find" => &["find", "finddepth"],
        "File::Path" => &["mkpath", "rmtree"],
        "File::Spec::Functions" => &[
            "canonpath",
            "catdir",
            "catfile",
            "curdir",
            "rootdir",
            "updir",
            "no_upwards",
            "file_name_is_absolute",
            "path",
        ],
        "Getopt::Long" => &["GetOptions"],
        "IPC::Open2" => &["open2"],
        "IPC::Open3" => &["open3"],
        "JSON::PP" => &["encode_json", "decode_json", "from_json", "to_json"],
        "MIME::Base64" => &["encode_base64", "decode_base64"],
        "Storable" => &["store", "retrieve"],
        "Symbol" => &["gensym", "ungensym", "qualify", "qualify_to_ref"],
        "Sys::Hostname" => &["hostname"],
        "Term::ANSIColor" => &["color", "colored"],
        "Text::ParseWords" => &["shellwords", "quotewords", "nested_quotewords", "parse_line"],
        "Text::Wrap" => &["wrap", "fill"],
        "Time::Local" => &["timegm", "timelocal"],
        "Test::More" => &[
            "ok",
            "use_ok",
            "require_ok",
            "is",
            "isnt",
            "like",
            "unlike",
            "is_deeply",
            "cmp_ok",
            "skip",
            "todo",
            "todo_skip",
            "pass",
            "fail",
            "eq_array",
            "eq_hash",
            "eq_set",
            "plan",
            "done_testing",
            "can_ok",
            "isa_ok",
            "new_ok",
            "diag",
            "note",
            "explain",
            "subtest",
            "BAIL_OUT",
        ],
        "Moo" => &["extends", "with", "has", "before", "after", "around"],
        "Moo::Role" => &["requires", "with", "has", "before", "after", "around"],
        "Moose" => &[
            "extends", "with", "has", "before", "after", "around", "override", "augment", "super",
            "inner", "confess", "blessed",
        ],
        "Moose::Role" => &[
            "with", "requires", "excludes", "has", "after", "before", "around", "override",
            "extends", "super", "inner", "augment", "confess", "blessed",
        ],
        "Config" | "DBI" | "Digest::MD5" | "English" | "Errno" | "Exporter" | "File::Spec"
        | "FindBin" | "IO::Handle" | "List::Util" | "Scalar::Util" | "Time::HiRes" => &[],
        _ => return None,
    })
}

/// The module name of a `use` node; the parser keeps a leading version
/// (`use Foo 1.2`) in the same string.
fn module_name(module: &str) -> &str {
    module.split_whitespace().next().unwrap_or(module)
}

/// Pragmas, which are lowercase by convention, and version requirements
/// (`use 5.010`) do not export subs. `if` forwards to an arbitrary module, so
/// it does not count.
fn is_pragma(module: &str) -> bool {
    module != "if"
        && !module.contains("::")
        && module.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// Whether a `use` node without arguments spells `use Foo ();`, which imports
/// nothing. The parser gives it the same empty `args` as `use Foo;`.
pub(super) fn has_empty_import_list(code: &str, node: &Node) -> bool {
    code.get(node.location.start..node.location.end)
        .is_some_and(|text| text.trim_end().trim_end_matches(';').trim_end().ends_with(')'))
}

/// Words of one `qw` argument, for any delimiter, or `None` for other arguments.
fn qw_words(arg: &str) -> Option<std::str::SplitWhitespace<'_>> {
    let rest = arg.strip_prefix("qw")?.trim();
    let open = rest.chars().next().filter(|c| !c.is_alphanumeric() && *c != '_')?;
    let body = &rest[open.len_utf8()..];
    let end = body.char_indices().next_back().map_or(0, |(index, _)| index);
    Some(body[..end].split_whitespace())
}

/// Split source that starts with a `qw` list into its words and what follows.
fn split_qw_list(source: &str) -> Option<(&str, &str)> {
    let list = source.trim_start().strip_prefix("qw")?.trim_start();
    let open = list.chars().next().filter(|c| c.is_ascii_punctuation() && *c != '_')?;
    let close = match open {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        '<' => '>',
        other => other,
    };
    list[open.len_utf8()..].split_once(close)
}

/// Literal words of an import list, with `qw` lists split and quotes removed.
fn literal_words(args: &[String]) -> impl Iterator<Item = &str> {
    args.iter().flat_map(|arg| {
        let words = qw_words(arg);
        let single = words.is_none().then(|| arg.trim().trim_matches(['\'', '"']));
        words.into_iter().flatten().chain(single)
    })
}

/// Variables, with sigils, that a `use` statement declares in the current package.
pub(super) fn imported_variables<'a>(
    module: &str,
    args: &'a [String],
) -> impl Iterator<Item = (&'a str, &'a str)> {
    let module = module_name(module);
    let lists_names = module == "vars" || !is_pragma(module);
    let listed = literal_words(if lists_names { args } else { &[] });
    let exported = exported_variables(module, !args.is_empty());
    let match_vars =
        module == "English" && !literal_words(args).any(|word| word == "-no_match_vars");
    let match_vars = if match_vars { ENGLISH_MATCH_SCALARS } else { &[] };
    listed.chain(exported.iter().chain(match_vars).copied()).map(split_variable_name).filter(
        |(sigil, name)| {
            matches!(*sigil, "$" | "@" | "%")
                && !name.is_empty()
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        },
    )
}

/// Whether a listed import can install names other than the words themselves.
fn is_opaque_import_arg(module: &str, arg: &str) -> bool {
    let opaque_word = |word: &str| {
        if word.starts_with(':') {
            return resolve_known_export_tag(module, word).is_none();
        }
        word.starts_with(['-', '/', '!'])
    };
    if let Some(mut words) = qw_words(arg) {
        return words.any(opaque_word);
    }
    let arg = arg.trim();
    if arg.starts_with(['\'', '"']) {
        return opaque_word(arg.trim_matches(['\'', '"']));
    }
    // Unquoted variables, hashrefs and expressions are computed lists.
    arg.starts_with(['$', '@', '%', '&', '{', '[', '\\', ':', '-', '/', '!'])
}

/// Subs that a bareword can call without parentheses, by source position.
///
/// Perl resolves barewords while it compiles, so a sub counts only after its
/// declaration ends, and a lexical (`my`/`state`) sub only until its block ends.
#[derive(Default)]
pub(super) struct VisibleSubs {
    /// Package subs under `Package::name`, lexical subs under their bare name.
    known: HashMap<String, Vec<Range<usize>>>,
    /// Packages that received an import whose names are unknown, with the
    /// offset from which it is in effect.
    opaque_packages: HashMap<String, usize>,
    /// Offset from which a non-pragma module is loaded at compile time.
    loads_modules_from: Option<usize>,
    /// Bareword filehandles the file opens or names as a glob (`*OUT`).
    filehandles: HashSet<String>,
    /// End offsets of the words `goto` and `import`, whose operand is a label or
    /// class name rather than a bareword.
    keyword_ends: HashSet<usize>,
}

/// The first word of an argument list, which the parser wraps for
/// `open(FH, ...)` and for `open(FH, ...) || die`.
fn leading_word(node: &Node) -> Option<&str> {
    match &node.kind {
        NodeKind::Identifier { name } => Some(name),
        NodeKind::ArrayLiteral { elements } => leading_word(elements.first()?),
        NodeKind::Binary { left, .. } => leading_word(left),
        _ => None,
    }
}

/// Where the collector is in the file.
#[derive(Clone, Copy)]
struct Position<'a> {
    package: &'a str,
    /// End offset of the innermost enclosing block.
    block_end: usize,
    /// Code that runs while the rest of the file is still being compiled.
    in_begin: bool,
}

impl VisibleSubs {
    pub(super) fn collect(ast: &Node, code: &str) -> Self {
        let mut subs = Self::default();
        subs.visit(ast, Position { package: "main", block_end: usize::MAX, in_begin: false }, code);
        subs
    }

    /// Whether the bareword `name` at `offset` in `package` calls a visible sub,
    /// or may call one that this file cannot see. `package_is_local` tells
    /// whether a package is declared in this file.
    pub(super) fn may_resolve(
        &self,
        name: &str,
        offset: usize,
        package: &str,
        package_is_local: impl Fn(&str) -> bool,
    ) -> bool {
        match name.rsplit_once("::") {
            // `Foo::Bar::` is Perl's explicit package-name literal.
            Some((_, "")) => true,
            Some((target, _)) => {
                self.is_known(name, offset)
                    || self.is_opaque(target, offset)
                    || (self.loads_modules_from.is_some_and(|start| start <= offset)
                        && !package_is_local(target))
            }
            None => {
                self.is_opaque(package, offset)
                    || self.is_known(name, offset)
                    || self.is_known(&format!("{package}::{name}"), offset)
            }
        }
    }

    /// Whether an import anywhere in the file gives `package` the sub `name`, or
    /// may do so. Calls with parentheses look their sub up at run time, so
    /// position does not matter.
    pub(super) fn may_import(&self, package: &str, name: &str) -> bool {
        self.opaque_packages.contains_key(package) || self.known.contains_key(name)
    }

    /// Whether `node` is the label or class name that belongs to a `goto` or
    /// `import` just before it.
    pub(super) fn follows_label_keyword(&self, code: &str, node: &Node) -> bool {
        code.get(..node.location.start)
            .is_some_and(|before| self.keyword_ends.contains(&before.trim_end().len()))
    }

    pub(super) fn is_filehandle(&self, name: &str) -> bool {
        matches!(name, "STDIN" | "STDOUT" | "STDERR") || self.filehandles.contains(name)
    }

    fn is_opaque(&self, package: &str, offset: usize) -> bool {
        self.opaque_packages.get(package).is_some_and(|start| *start <= offset)
    }

    // Nodes are visited in source order, so the first offset is the earliest.
    fn mark_opaque(&mut self, package: &str, start: usize) {
        self.opaque_packages.entry(package.to_string()).or_insert(start);
    }

    fn is_known(&self, name: &str, offset: usize) -> bool {
        self.known.get(name).is_some_and(|ranges| ranges.iter().any(|r| r.contains(&offset)))
    }

    fn declare_package_sub(&mut self, name: &str, package: &str, start: usize) {
        // `sub ::name` names a sub of the root package, `main`.
        let (package, name) =
            name.strip_prefix("::").map_or((package, name), |rest| ("main", rest));
        let name =
            if name.contains("::") { name.to_string() } else { format!("{package}::{name}") };
        self.known.entry(name).or_default().push(start..usize::MAX);
    }

    fn visit<'a>(&mut self, node: &'a Node, mut at: Position<'a>, code: &str) {
        // The parser keeps `goto LABEL` or `import Some::Class` in one call, or
        // makes the keyword a statement of its own.
        match &node.kind {
            NodeKind::Identifier { name } if matches!(name.as_str(), "goto" | "import") => {
                self.keyword_ends.insert(node.location.end);
            }
            NodeKind::FunctionCall { name, .. } if matches!(name.as_str(), "goto" | "import") => {
                self.keyword_ends.insert(node.location.start + name.len());
            }
            _ => {}
        }
        match &node.kind {
            NodeKind::Program { statements } | NodeKind::Block { statements } => {
                if matches!(&node.kind, NodeKind::Block { .. }) {
                    at.block_end = node.location.end;
                }
                for statement in statements {
                    if let NodeKind::Package { name, block: None, .. } = &statement.kind {
                        at.package = name;
                    }
                    self.visit(statement, at, code);
                }
                return;
            }
            NodeKind::Package { name, block: Some(block), .. } => {
                self.visit(block, Position { package: name, ..at }, code);
                return;
            }
            NodeKind::Use { module, args, .. } => {
                let imports_nothing = args.is_empty() && has_empty_import_list(code, node);
                let end = node.location.end;
                self.record_use(module_name(module), args, imports_nothing, at.package, end);
            }
            // `import Fcntl 'SEEK_SET', 'SEEK_END'` parses as a call of `Fcntl`.
            NodeKind::FunctionCall { .. }
                if at.in_begin && self.follows_label_keyword(code, node) =>
            {
                self.mark_opaque(at.package, node.location.end);
            }
            // At run time these are too late to affect a bareword.
            NodeKind::FunctionCall { name, args } if at.in_begin && name == "require" => {
                if !matches!(args.first().map(|arg| &arg.kind), Some(NodeKind::Number { .. })) {
                    self.loads_modules_from.get_or_insert(node.location.end);
                }
            }
            NodeKind::Identifier { name }
                if at.in_begin && self.follows_label_keyword(code, node) =>
            {
                let rest = code.get(node.location.end..).unwrap_or_default();
                self.record_indirect_import(name, rest, at.package, node.location.end);
            }
            NodeKind::MethodCall { object, method, args }
                if at.in_begin && method == "import" && args.is_empty() =>
            {
                if let NodeKind::Identifier { name } = &object.kind {
                    self.record_use(name, &[], false, at.package, node.location.end);
                }
            }
            NodeKind::FunctionCall { name, args }
                if matches!(name.as_str(), "open" | "sysopen" | "socket" | "pipe" | "accept") =>
            {
                self.filehandles.extend(args.first().and_then(leading_word).map(str::to_string));
            }
            NodeKind::Typeglob { name, .. } => {
                self.filehandles.insert(name.clone());
            }
            NodeKind::Subroutine { name: Some(name), declarator, .. } => {
                let start = node.location.end;
                if declarator.is_some() {
                    self.known.entry(name.clone()).or_default().push(start..at.block_end);
                }
                if !matches!(declarator.as_deref(), Some("my" | "state")) {
                    self.declare_package_sub(name, at.package, start);
                }
            }
            NodeKind::PhaseBlock { phase, .. } if phase == "BEGIN" => at.in_begin = true,
            // `*NAME = sub { ... }` defines a sub, but only `BEGIN` runs it in
            // time for a bareword.
            NodeKind::Assignment { lhs, .. } if at.in_begin => {
                if let NodeKind::Typeglob { name, body } = &lhs.kind {
                    if body.is_some() || name.starts_with('{') {
                        self.mark_opaque(at.package, node.location.end);
                    } else {
                        self.declare_package_sub(name, at.package, node.location.end);
                    }
                }
            }
            _ => {}
        }
        node.for_each_child(|child| self.visit(child, at, code));
    }

    /// Record `import Carp;` or `import Carp qw(croak);`, given the source
    /// after the class name, because the parser detaches the list. Any other
    /// form may import names that are not known here.
    fn record_indirect_import(&mut self, module: &str, rest: &str, package: &str, end: usize) {
        let ends_statement = |text: &str| {
            let text = text.trim_start();
            text.is_empty() || text.starts_with([';', '}'])
        };
        if ends_statement(rest) {
            self.record_use(module, &[], false, package, end);
            return;
        }
        let words = split_qw_list(rest)
            .filter(|(words, after)| ends_statement(after) && !words.contains([':', '-', '/', '!']))
            .map(|(words, _)| words);
        match words {
            Some(words) => {
                for word in words.split_whitespace() {
                    self.declare_package_sub(word, package, end);
                }
            }
            None => self.mark_opaque(package, end),
        }
    }

    fn record_use(
        &mut self,
        module: &str,
        args: &[String],
        imports_nothing: bool,
        package: &str,
        end: usize,
    ) {
        if module == "constant" {
            let is_block = args.first().is_some_and(|arg| arg == "{");
            for (index, arg) in args.iter().enumerate() {
                if index == 0 && !is_block || args.get(index + 1).is_some_and(|next| next == "=>") {
                    self.declare_package_sub(arg.trim_matches(['\'', '"']), package, end);
                }
            }
        }
        if is_pragma(module) {
            return;
        }
        self.loads_modules_from.get_or_insert(end);
        if imports_nothing {
            return;
        }
        let defaults = default_exported_subs(module);
        // `use Test::More tests => 1` is a plan, not an import list.
        if args.is_empty() || module == "Test::More" {
            for name in defaults.into_iter().flatten() {
                self.declare_package_sub(name, package, end);
            }
        }
        let opaque = if args.is_empty() || module == "Test::More" {
            defaults.is_none()
        } else {
            // `HashBase` derives `FOO` constants from the listed field names.
            module == "if"
                || module.ends_with("::HashBase")
                || args.iter().any(|arg| is_opaque_import_arg(module, arg))
        };
        if opaque {
            self.mark_opaque(package, end);
        }
    }
}
