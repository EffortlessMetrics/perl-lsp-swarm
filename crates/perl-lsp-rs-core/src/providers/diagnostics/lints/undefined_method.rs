//! Undefined method-call diagnostic (PL306).
//!
//! Warn when a `->method` call targets a class that provably has no such
//! method. "Provably" is the whole contract: a Perl class can gain methods from
//! many places, so the lint reports a call only when every one of them is ruled
//! out, and stays silent otherwise (#19908).
//!
//! The receiver class must be *closed*: it and all of its ancestors are declared
//! in this file, and nothing in the file could give them a method the lint does
//! not see. A class is open, and therefore silent, when its package
//!
//! - loads a module that is not a known plain module (Moo, Moose,
//!   `Mojo::Base 'Parent'`, `Test2::Util::HashBase` and any unknown module can
//!   all generate methods or set a parent);
//! - has a parent that is unknown, computed, or outside this file;
//! - defines or inherits `AUTOLOAD`, or loads compiled code;
//! - has no constructor here, so this file may only add to it;
//! - is named by any string or word, other than as a receiver, in a file that
//!   loads an unknown module, which may patch it (`monkey_patch 'Foo', ...`).
//!
//! String `eval`, `do FILE`, a computed `require`, a computed glob assignment,
//! direct symbol-table access and a change to `UNIVERSAL` can define a method in
//! any package, so one of them opens every class in the file.
//!
//! The receiver must be an exact class: a class name, `Foo->new`, or a `my`
//! scalar that holds it and that nothing else can change. The constructor must
//! visibly bless into its own class. `$self` is not an exact class, because a
//! base class may call a method that only a subclass defines.
//!
//! A call inside `eval { }` or `try` is not reported: the file handles the
//! failure itself.
//!
//! The method name must also be unused as a method or subroutine everywhere the
//! server can see: elsewhere in this file (a subclass or factory result may
//! provide it) and in the workspace index (another file may reopen the class).
//! The index is only ever used to stay silent. It records the methods it
//! recognized, not whether that list is complete, so a miss there proves nothing
//! about a class declared in another file.

use std::collections::{HashMap, HashSet};

use perl_diagnostics::codes::DiagnosticCode;
use perl_diagnostics::codes::DiagnosticSeverity;
use perl_parser_core::ast::{Node, NodeKind};
use perl_semantic_analyzer::class_model::{ClassModel, ClassModelBuilder};
use perl_semantic_analyzer::symbol::is_universal_method;

use super::super::internal_types::{Diagnostic, RelatedInformation};
use super::constructor_shape::{ConstructorShape, blesses_existing_object, constructor_shape};

/// Modules that only import the functions named here and never generate methods
/// or set a parent. Names imported explicitly are read from the `use` line.
const PLAIN_MODULES: &[(&str, &[&str])] = &[
    ("Carp", &["carp", "confess", "croak"]),
    ("Cwd", &["cwd", "fastcwd", "fastgetcwd", "getcwd"]),
    ("Data::Dumper", &["Dumper"]),
    ("Digest::MD5", &[]),
    ("Digest::SHA", &[]),
    (
        "Encode",
        &[
            "decode",
            "decode_utf8",
            "encode",
            "encode_utf8",
            "find_encoding",
            "str2bytes",
            "bytes2str",
            "encodings",
            "find_mime_encoding",
            "clone_encoding",
        ],
    ),
    ("Exporter", &[]),
    ("File::Basename", &["basename", "dirname", "fileparse", "fileparse_set_fstype"]),
    ("File::Copy", &["copy", "cp", "move", "mv"]),
    ("File::Path", &["mkpath", "rmtree"]),
    ("File::Spec", &[]),
    (
        "File::Spec::Functions",
        &[
            "canonpath",
            "catdir",
            "catfile",
            "curdir",
            "file_name_is_absolute",
            "no_upwards",
            "path",
            "rootdir",
            "updir",
        ],
    ),
    ("File::Temp", &["tempdir", "tempfile"]),
    ("Getopt::Long", &["GetOptions"]),
    ("IO::File", &[]),
    ("IO::Handle", &[]),
    ("JSON::PP", &["decode_json", "encode_json", "from_json", "to_json"]),
    ("List::Util", &[]),
    ("MIME::Base64", &["decode_base64", "encode_base64"]),
    ("Scalar::Util", &[]),
    (
        "Storable",
        &[
            "freeze",
            "nstore",
            "nstore_fd",
            "retrieve",
            "store",
            "store_fd",
            "thaw",
            "dclone",
            "fd_retrieve",
        ],
    ),
    ("Sys::Hostname", &["hostname"]),
    ("Text::ParseWords", &["parse_line", "quotewords", "shellwords", "nested_quotewords"]),
    ("Text::Wrap", &["fill", "wrap"]),
    ("Time::HiRes", &[]),
    ("Time::Local", &["timegm", "timelocal"]),
    // Pragmas.
    ("bigint", &[]),
    ("bignum", &[]),
    ("builtin", &[]),
    ("bytes", &[]),
    ("constant", &[]),
    ("diagnostics", &[]),
    ("experimental", &[]),
    ("feature", &[]),
    ("integer", &[]),
    ("lib", &[]),
    ("locale", &[]),
    ("mro", &[]),
    ("open", &[]),
    ("overload", &[]),
    ("overloading", &[]),
    ("re", &[]),
    ("sort", &[]),
    ("strict", &[]),
    ("subs", &[]),
    ("utf8", &[]),
    ("vars", &[]),
    ("version", &[]),
    ("warnings", &[]),
];

/// Functions that only read their arguments. Any other call may keep, alias or
/// extend an object that it is given.
const READERS: &[&str] = &["defined", "die", "print", "printf", "ref", "say", "scalar", "warn"];

#[derive(Default)]
struct ClassInfo {
    methods: HashSet<String>,
    parents: HashSet<String>,
    /// Whether this file declares the package, rather than only naming it.
    declared: bool,
    /// Whether something could add a method this file does not show.
    open: bool,
    /// What the `new` of this package returns, when it has one.
    constructor: Option<ConstructorShape>,
}

/// Everything the file says about its packages.
#[derive(Default)]
struct FileClasses {
    classes: HashMap<String, ClassInfo>,
    /// Every name in this file that could be a method: subs, generated
    /// accessors, imported functions, constants and names tested with `can`.
    names: HashSet<String>,
    /// Scalars that may stop holding the value of their declaration: assigned,
    /// aliased, referenced, or passed to a call.
    changeable: HashSet<String>,
    /// Scalars used in any way other than as a receiver or a return value.
    /// Unknown code may reach the object through such a use.
    shared: HashSet<String>,
    /// An existing object may be blessed into another class.
    reblesses: bool,
    /// Something in the file could define a method in any package.
    all_open: bool,
    /// Packages declared with `class`, whose keyword a loaded module may own.
    class_blocks: HashSet<String>,
    loads_unknown_module: bool,
    /// Every word outside a receiver position. When an unknown module is loaded,
    /// each may name a class it patches or a method it generates.
    words: HashSet<String>,
}

impl FileClasses {
    fn collect(root: &Node) -> Self {
        let mut file = Self::default();
        file.visit(root, &mut "main".to_string());
        for model in ClassModelBuilder::new().build(root) {
            if model.name.is_empty() {
                continue;
            }
            for name in provided_method_names(&model) {
                file.add_method(&model.name, &name);
            }
            file.class(&model.name).parents.extend(model.parents);
        }
        if file.loads_unknown_module {
            // `use Object::Pad; class Foo { ... }` gives Foo its methods although
            // the module is loaded in the surrounding package.
            let classes = std::mem::take(&mut file.class_blocks);
            let words = std::mem::take(&mut file.words);
            for name in classes.iter().chain(&words) {
                if let Some(class) = file.classes.get_mut(name) {
                    class.open = true;
                }
            }
            file.names.extend(words);
            file.changeable.extend(std::mem::take(&mut file.shared));
        }
        file
    }

    fn class(&mut self, package: &str) -> &mut ClassInfo {
        self.classes.entry(package.to_string()).or_default()
    }

    fn open(&mut self, package: &str) {
        self.class(package).open = true;
    }

    fn declare(&mut self, package: &str) {
        self.class(package).declared = true;
    }

    /// Record `name` (possibly qualified) as a method of `package`.
    fn add_method(&mut self, package: &str, name: &str) {
        let (package, name) = split_qualified(package, name);
        if package == "UNIVERSAL" {
            self.all_open |= name == "AUTOLOAD";
        }
        if name == "ISA" {
            self.open_ancestry(package);
        }
        self.names.insert(name.to_string());
        self.class(package).methods.insert(name.to_string());
    }

    /// Something changes `@ISA` of `package` out of sight.
    fn open_ancestry(&mut self, package: &str) {
        self.all_open |= package == "UNIVERSAL";
        self.open(package);
    }

    /// Record a `new` of `package`, possibly one of several.
    fn add_constructor(&mut self, package: &str, shape: ConstructorShape) {
        let constructor = &mut self.class(package).constructor;
        *constructor = match constructor {
            None => Some(shape),
            Some(_) => Some(ConstructorShape::Unknown),
        };
    }

    fn visit_children(&mut self, node: &Node, package: &mut String) {
        for child in node.children() {
            self.visit(child, package);
        }
    }

    fn visit(&mut self, node: &Node, package: &mut String) {
        match &node.kind {
            NodeKind::Package { name, block, .. } => {
                self.declare(name);
                let previous = std::mem::replace(package, name.clone());
                if let Some(block) = block {
                    self.visit(block, package);
                    *package = previous;
                }
                return;
            }
            NodeKind::Class { name, parents, body, .. } => {
                self.declare(name);
                self.add_method(name, "new");
                self.add_constructor(name, ConstructorShape::OwnClass);
                self.class(name).parents.extend(parents.iter().cloned());
                self.class_blocks.insert(name.clone());
                let previous = std::mem::replace(package, name.clone());
                self.visit(body, package);
                *package = previous;
                return;
            }
            NodeKind::Block { .. } => {
                // A `package NAME;` statement ends with its enclosing block.
                let previous = package.clone();
                self.visit_children(node, package);
                *package = previous;
                return;
            }
            NodeKind::Subroutine { name, declarator, body, .. } => {
                self.reblesses |= blesses_existing_object(body);
                if let Some(name) = name
                    && !is_lexical_sub_declarator(declarator.as_deref())
                {
                    self.add_method(package, name);
                    let (owner, bare) = split_qualified(package, name);
                    if bare == "new" {
                        self.add_constructor(owner, constructor_shape(body, owner));
                    }
                }
            }
            NodeKind::Method { name, .. } => self.add_method(package, name),
            NodeKind::Use { module, args, .. } => self.visit_use(module, args, package),
            NodeKind::FunctionCall { name, args } => {
                self.visit_call(name, args, package);
                self.words.insert(name.clone());
                if READERS.contains(&name.as_str()) {
                    for arg in args.iter().filter(|arg| scalar_name(arg).is_none()) {
                        self.visit(arg, package);
                    }
                    return;
                }
                if name != "push" && name != "unshift" {
                    self.visit_passed(args);
                }
            }
            NodeKind::MethodCall { object, method, args } => {
                match method.as_str() {
                    "can" => self.visit_can(object, args),
                    // An import can install anything into its caller.
                    "import" | "unimport" | "import_into" | "export_to_level" => self.open(package),
                    _ => {}
                }
                self.visit_passed(args);
                if !is_plain_receiver(object) {
                    self.visit(object, package);
                }
                for arg in args {
                    self.visit(arg, package);
                }
                return;
            }
            NodeKind::IndirectCall { args, .. } => self.visit_passed(args),
            NodeKind::Assignment { lhs, rhs, .. } => {
                self.visit_assigned(lhs, package);
                if self.visit_isa(lhs, rhs, package) {
                    return;
                }
            }
            NodeKind::VariableDeclaration { variable, initializer, .. } => {
                if let Some(value) = initializer
                    && self.visit_isa(variable, value, package)
                {
                    return;
                }
                if scalar_name(variable).is_none() {
                    self.visit(variable, package);
                }
                if let Some(value) = initializer {
                    self.visit(value, package);
                }
                return;
            }
            // The loop variable is an alias of each element.
            NodeKind::Foreach { variable, list, .. } => {
                self.visit_assigned(variable, package);
                self.visit_passed(std::slice::from_ref(list));
            }
            NodeKind::StatementModifier { modifier, condition, .. }
                if modifier == "for" || modifier == "foreach" =>
            {
                self.visit_passed(std::slice::from_ref(condition));
            }
            NodeKind::Unary { op, operand } if op == "\\" => {
                self.visit_passed(std::slice::from_ref(operand));
            }
            NodeKind::Return { value: Some(value) }
            | NodeKind::ExpressionStatement { expression: value }
                if scalar_name(value).is_some() =>
            {
                return;
            }
            // A field access does not hand the object on.
            NodeKind::Binary { op, left, right }
                if op.starts_with("->") && scalar_name(left).is_some() =>
            {
                self.visit(right, package);
                return;
            }
            // Any other mention of `@ISA` may change it out of sight.
            NodeKind::Variable { name, .. } => {
                self.shared.extend(scalar_name(node));
                if let Some(target) = isa_target(name, package) {
                    let target = target.to_string();
                    self.open_ancestry(&target);
                }
                // `$Foo::{name}` and `%Foo::` are the symbol table itself.
                self.all_open |= name.len() > 2 && name.ends_with("::");
            }
            NodeKind::String { value, .. } => {
                // `@{"Foo::ISA"}`, and `%{"Foo::"}` for the symbol table.
                self.all_open |= names_isa(value) || unquote(value).ends_with("::");
                for word in words(value) {
                    self.words.insert(word.trim_end_matches("::").to_string());
                    if let Some((owner, _)) = word.rsplit_once("::") {
                        self.words.insert(owner.to_string());
                    }
                }
            }
            // `eval` without an argument evaluates `$_`.
            NodeKind::Identifier { name } => {
                self.all_open |= name == "eval";
                self.words.insert(name.clone());
            }
            NodeKind::Substitution { modifiers, .. } if modifiers.matches('e').count() > 1 => {
                self.all_open = true;
            }
            NodeKind::Eval { block } | NodeKind::Do { block }
                if !matches!(block.kind, NodeKind::Block { .. }) =>
            {
                self.all_open = true;
            }
            // Recovered syntax may hide a declaration.
            NodeKind::Error { .. } => self.all_open = true,
            _ => {}
        }
        self.visit_children(node, package);
    }

    fn visit_use(&mut self, module: &str, args: &[String], package: &str) {
        if module == "UNIVERSAL" || module.starts_with("UNIVERSAL::") {
            self.all_open = true;
        }
        if module == "constant" && is_computed_constant_list(args) {
            self.open(package);
        }
        if module == "parent" || module == "base" {
            let computed =
                args.iter().any(|arg| arg.contains(['$', '@', '&', '(']) && !arg.starts_with("qw"));
            let words = args.iter().flat_map(|arg| words(arg)).filter(|word| *word != "norequire");
            let class = self.class(package);
            class.parents.extend(words.map(str::to_string));
            class.open |= computed;
        } else if let Some((_, exports)) = PLAIN_MODULES.iter().find(|(name, _)| *name == module) {
            let imported = args.iter().flat_map(|arg| words(arg)).chain(exports.iter().copied());
            for name in imported {
                self.add_method(package, name);
            }
        } else if !is_version(module) {
            self.loads_unknown_module = true;
            self.open(package);
            self.words.extend(args.iter().flat_map(|arg| words(arg)).map(str::to_string));
            // The file reopens a class that another file defines.
            self.open(module);
        }
    }

    fn visit_call(&mut self, name: &str, args: &[Node], package: &str) {
        match name {
            "require" => match args.first().map(|arg| &arg.kind) {
                Some(NodeKind::Number { .. } | NodeKind::VString { .. }) => {}
                Some(NodeKind::Identifier { name }) => {
                    if !is_version(name) && !PLAIN_MODULES.iter().any(|(plain, _)| plain == name) {
                        self.loads_unknown_module = true;
                        self.open(package);
                        self.open(name);
                    }
                }
                _ => self.all_open = true,
            },
            "bless" => {
                self.changeable.extend(args.first().and_then(scalar_name));
            }
            "evalbytes" => self.all_open = true,
            "bootstrap" => self.open(package),
            _ if name.starts_with("XSLoader::") || name.starts_with("DynaLoader::") => {
                self.open(package);
            }
            _ => {}
        }
    }

    /// A name tested with `can` may exist. A computed name could be any, so the
    /// object or class it is tested on is no longer certain.
    fn visit_can(&mut self, object: &Node, args: &[Node]) {
        for arg in args {
            if let Some(names) = literal_words(arg) {
                self.names.extend(names);
            } else {
                self.changeable.extend(scalar_name(object));
                if let NodeKind::Identifier { name } = &object.kind {
                    self.open(name);
                }
            }
        }
    }

    /// Every scalar in `args` can be changed through `@_` or an alias. A method
    /// call only hands over its result.
    fn visit_passed(&mut self, args: &[Node]) {
        for arg in args {
            if let Some(name) = scalar_name(arg) {
                self.changeable.insert(name);
            } else if !matches!(arg.kind, NodeKind::MethodCall { .. } | NodeKind::Subroutine { .. })
            {
                for child in arg.children() {
                    self.visit_passed(std::slice::from_ref(child));
                }
            }
        }
    }

    /// Record what an assignment target can change: globs and scalars.
    fn visit_assigned(&mut self, target: &Node, package: &str) {
        match &target.kind {
            NodeKind::Typeglob { name, body: None } => self.add_method(package, name),
            NodeKind::Typeglob { .. } => self.all_open = true,
            NodeKind::Unary { op, .. } if op.starts_with('*') => self.all_open = true,
            NodeKind::Variable { sigil, name } if sigil == "$" => {
                // `$main::x` is `$x` in its own package.
                let name = name.rsplit("::").next().unwrap_or(name);
                self.changeable.insert(name.to_string());
            }
            NodeKind::ArrayLiteral { elements } => {
                for element in elements {
                    self.visit_assigned(element, package);
                }
            }
            _ => {}
        }
    }

    /// Record `@ISA` ancestry. Returns `false` when `target` is not an `@ISA`
    /// or the new parents are not all literal, leaving the generic visit to
    /// open the class.
    fn visit_isa(&mut self, target: &Node, value: &Node, package: &str) -> bool {
        let NodeKind::Variable { sigil, name } = &target.kind else {
            return false;
        };
        let Some(class) = isa_target(name, package).filter(|_| sigil == "@") else {
            return false;
        };
        let Some(parents) = literal_words(value) else {
            return false;
        };
        // Every class inherits from `UNIVERSAL`.
        self.all_open |= class == "UNIVERSAL";
        self.class(class).parents.extend(parents);
        true
    }

    /// Whether `package` and every ancestor are fully described by this file.
    fn is_closed(&self, package: &str, seen: &mut HashSet<String>) -> bool {
        if !seen.insert(package.to_string()) {
            return true;
        }
        self.classes.get(package).is_some_and(|class| {
            class.declared
                && !class.open
                && package != "main"
                && !(class.methods.is_empty() && class.parents.is_empty())
                && !class.methods.contains("AUTOLOAD")
                && class.parents.iter().all(|parent| self.is_closed(parent, seen))
        })
    }

    /// Whether the class or an ancestor has its constructor here. Without one,
    /// this file may only add to a class that another file defines.
    fn defines_constructor(&self, package: &str, seen: &mut HashSet<String>) -> bool {
        self.constructor_of(package, seen).is_some()
    }

    /// Whether `package->new` is certain to return a plain `package` object.
    fn constructs_own_class(&self, package: &str) -> bool {
        !self.reblesses
            && matches!(
                self.constructor_of(package, &mut HashSet::new()),
                Some(ConstructorShape::OwnClass)
            )
    }

    /// The constructor that `package->new` calls, through `SUPER::new` too.
    fn constructor_of(
        &self,
        package: &str,
        seen: &mut HashSet<String>,
    ) -> Option<ConstructorShape> {
        if !seen.insert(package.to_string()) {
            return None;
        }
        let class = self.classes.get(package)?;
        match class.constructor {
            Some(shape) if shape != ConstructorShape::ParentConstructor => return Some(shape),
            // Defined in another way, such as a glob assignment.
            None if class.methods.contains("new") => return Some(ConstructorShape::Unknown),
            _ => {}
        }
        // With several parents, which `new` comes first depends on their order.
        let mut inherited =
            class.parents.iter().filter_map(|parent| self.constructor_of(parent, seen));
        let first = inherited.next();
        if inherited.next().is_some() || (first.is_none() && class.constructor.is_some()) {
            return Some(ConstructorShape::Unknown);
        }
        first
    }

    /// Whether `method` could exist on some class as far as this file shows.
    fn may_define(&self, method: &str) -> bool {
        self.all_open
            || self.names.contains(method)
            || is_universal_method(method)
            || matches!(method, "DESTROY" | "import" | "unimport")
    }
}

/// `Foo::bar` inside any package names `bar` in `Foo`.
fn split_qualified<'a>(package: &'a str, name: &'a str) -> (&'a str, &'a str) {
    match name.rsplit_once("::") {
        Some((owner, bare)) if !owner.is_empty() => (owner, bare),
        Some((_, bare)) => ("main", bare),
        None => (package, name),
    }
}

/// The package whose `@ISA` the variable `name` is, if it is one.
fn isa_target<'a>(name: &'a str, package: &'a str) -> Option<&'a str> {
    match name.strip_suffix("ISA")? {
        "" => Some(package),
        owner => owner.strip_suffix("::"),
    }
}

/// Whether a string names an `@ISA`: `ISA` as a whole word, also after `::`.
fn names_isa(value: &str) -> bool {
    let is_word = |ch: char| ch.is_alphanumeric() || ch == '_';
    value
        .match_indices("ISA")
        .any(|(at, _)| !value[..at].ends_with(is_word) && !value[at + 3..].starts_with(is_word))
}

/// `Foo` and `$foo` in `Foo->method` and `$foo->method`.
fn is_plain_receiver(object: &Node) -> bool {
    matches!(object.kind, NodeKind::Identifier { .. } | NodeKind::String { .. })
        || scalar_name(object).is_some()
}

/// Whether `use constant` with these raw arguments may define names that it
/// does not spell out, as in `use constant { map { ... } @names }`.
fn is_computed_constant_list(args: &[String]) -> bool {
    let is_name = |arg: &str| {
        arg.trim_matches(['\'', '"']).chars().all(|ch| ch.is_alphanumeric() || ch == '_')
    };
    match args.split_first() {
        None => false,
        Some((first, rest)) if first == "{" => {
            let mut depth = 1usize;
            let mut expects_name = true;
            for arg in rest {
                match arg.as_str() {
                    "{" | "[" | "(" if !expects_name => depth += 1,
                    "}" | "]" | ")" => depth = depth.saturating_sub(1),
                    "," | "=>" if depth == 1 && expects_name => {}
                    "," if depth == 1 => expects_name = true,
                    _ if depth == 1 && expects_name => {
                        if !is_name(arg) || matches!(arg.as_str(), "map" | "grep" | "do") {
                            return true;
                        }
                        expects_name = false;
                    }
                    _ => {}
                }
            }
            false
        }
        Some((first, _)) => !first.starts_with("qw") && !is_name(first),
    }
}

/// The identifier-like words of a raw `use` argument such as `qw(a b)`.
fn words(arg: &str) -> impl Iterator<Item = &str> {
    arg.strip_prefix("qw")
        .unwrap_or(arg)
        .split(|ch: char| !(ch.is_alphanumeric() || ch == '_' || ch == ':'))
        .filter(|word| !word.is_empty())
}

/// The values of a literal string or a list of them; `None` when any part is
/// computed.
fn literal_words(node: &Node) -> Option<Vec<String>> {
    match &node.kind {
        NodeKind::String { value, .. } if !value.contains(['$', '@']) => {
            Some(vec![unquote(value).to_string()])
        }
        NodeKind::ArrayLiteral { elements } => elements
            .iter()
            .map(literal_words)
            .collect::<Option<Vec<_>>>()
            .map(|nested| nested.into_iter().flatten().collect()),
        _ => None,
    }
}

fn unquote(value: &str) -> &str {
    value.trim().trim_matches('\'').trim_matches('"').trim()
}

fn is_version(module: &str) -> bool {
    module.strip_prefix('v').unwrap_or(module).starts_with(|ch: char| ch.is_ascii_digit())
}

struct WalkState<'a, 'b> {
    package: String,
    locals: HashMap<String, String>,
    file: &'a FileClasses,
    source: &'a str,
    /// Whether the code is inside `eval { }` or `try`.
    guarded: bool,
    may_exist_elsewhere: &'b (dyn Fn(&str, &str) -> bool + 'b),
}

/// Warn when a method call names a method that its receiver class provably lacks.
///
/// `may_exist_elsewhere` is asked about `(class, method)` pairs that this file
/// alone proves missing, and vetoes the warning by returning `true`.
pub fn check_undefined_methods<'a, 'b>(
    root: &'a Node,
    source: &'a str,
    may_exist_elsewhere: &'b (dyn Fn(&str, &str) -> bool + 'b),
    diagnostics: &mut Vec<Diagnostic>,
) {
    let file = FileClasses::collect(root);
    let mut state = WalkState {
        package: "main".to_string(),
        locals: HashMap::new(),
        file: &file,
        source,
        guarded: false,
        may_exist_elsewhere,
    };
    visit(root, &mut state, diagnostics);
}

fn is_lexical_sub_declarator(declarator: Option<&str>) -> bool {
    matches!(declarator, Some("my") | Some("state"))
}

fn provided_method_names(model: &ClassModel) -> HashSet<String> {
    let mut names = HashSet::new();
    for method in model.methods.iter().chain(model.adjusts.iter()) {
        if is_lexical_sub_declarator(method.declarator.as_deref()) {
            continue;
        }
        if !method.name.is_empty() {
            names.insert(method.name.clone());
        }
    }
    for attribute in &model.attributes {
        if !attribute.accessor_name.is_empty() {
            names.insert(attribute.accessor_name.clone());
        }
        for extra in [&attribute.predicate, &attribute.clearer, &attribute.builder] {
            if let Some(name) = extra
                && !name.is_empty()
            {
                names.insert(name.clone());
            }
        }
    }
    for field in &model.fields {
        for extra in [&field.reader, &field.writer, &field.accessor, &field.mutator] {
            if let Some(name) = extra
                && !name.is_empty()
            {
                names.insert(name.clone());
            }
        }
    }
    names
}

fn visit(node: &Node, state: &mut WalkState<'_, '_>, diagnostics: &mut Vec<Diagnostic>) {
    match &node.kind {
        NodeKind::Package { name, block: Some(block), .. } => {
            let previous_package = std::mem::replace(&mut state.package, name.clone());
            let previous_locals = std::mem::take(&mut state.locals);
            visit(block, state, diagnostics);
            state.package = previous_package;
            state.locals = previous_locals;
        }
        NodeKind::Package { name, block: None, .. } => {
            state.package = name.clone();
        }
        NodeKind::Class { name, body, .. } => {
            let previous_package = std::mem::replace(&mut state.package, name.clone());
            let previous_locals = std::mem::take(&mut state.locals);
            visit(body, state, diagnostics);
            state.package = previous_package;
            state.locals = previous_locals;
        }
        NodeKind::Subroutine { body, .. } | NodeKind::Method { body, .. } => {
            let previous_locals = std::mem::take(&mut state.locals);
            visit(body, state, diagnostics);
            state.locals = previous_locals;
        }
        NodeKind::VariableDeclaration { declarator, variable, initializer, .. } => {
            if let Some(value) = initializer {
                visit(value, state, diagnostics);
            }
            forget_scalars(variable, state);
            if declarator == "my"
                && let Some(name) = scalar_name(variable)
                && let Some(package) = initializer.as_deref().and_then(constructor_package)
            {
                state.locals.insert(name, package);
            }
        }
        NodeKind::VariableListDeclaration { variables, initializer, .. } => {
            if let Some(value) = initializer {
                visit(value, state, diagnostics);
            }
            for variable in variables {
                forget_scalars(variable, state);
            }
        }
        NodeKind::Eval { .. } | NodeKind::Try { .. } => {
            let guarded = std::mem::replace(&mut state.guarded, true);
            visit_scoped(node, state, diagnostics);
            state.guarded = guarded;
        }
        NodeKind::Foreach { variable, list, body, continue_block } => {
            visit(list, state, diagnostics);
            let locals = state.locals.clone();
            forget_scalars(variable, state);
            visit(body, state, diagnostics);
            if let Some(block) = continue_block {
                visit(block, state, diagnostics);
            }
            state.locals = locals;
        }
        // A `my` in the condition is visible in the branches only.
        NodeKind::If { .. } | NodeKind::While { .. } | NodeKind::For { .. } => {
            visit_scoped(node, state, diagnostics);
        }
        NodeKind::MethodCall { object, method, args } => {
            maybe_warn_undefined_method(node, object, method, state, diagnostics);
            visit(object, state, diagnostics);
            for arg in args {
                visit(arg, state, diagnostics);
            }
        }
        NodeKind::Block { .. } => visit_scoped(node, state, diagnostics),
        _ => {
            for child in node.children() {
                visit(child, state, diagnostics);
            }
        }
    }
}

/// Visit the children of `node`, then drop what they declared.
fn visit_scoped(node: &Node, state: &mut WalkState<'_, '_>, diagnostics: &mut Vec<Diagnostic>) {
    let package = state.package.clone();
    let locals = state.locals.clone();
    for child in node.children() {
        visit(child, state, diagnostics);
    }
    state.locals = locals;
    state.package = package;
}

/// Drop what is known about every scalar that `target` declares.
fn forget_scalars(target: &Node, state: &mut WalkState<'_, '_>) {
    if let Some(name) = scalar_name(target) {
        state.locals.remove(&name);
    }
    for child in target.children() {
        forget_scalars(child, state);
    }
}

/// The class named in `Class->new(...)`.
fn constructor_package(rhs: &Node) -> Option<String> {
    let NodeKind::MethodCall { object, method, .. } = &rhs.kind else {
        return None;
    };
    if method != "new" {
        return None;
    }
    match &object.kind {
        NodeKind::Identifier { name } if !name.is_empty() => Some(name.clone()),
        NodeKind::String { value, .. } => {
            let normalized = unquote(value);
            (!normalized.is_empty()).then(|| normalized.to_string())
        }
        _ => None,
    }
}

fn scalar_name(node: &Node) -> Option<String> {
    match &node.kind {
        NodeKind::Variable { sigil, name } if sigil == "$" => {
            let stripped = name.trim_start_matches('$');
            (!stripped.is_empty()).then(|| stripped.to_string())
        }
        _ => None,
    }
}

fn maybe_warn_undefined_method(
    call: &Node,
    object: &Node,
    method: &str,
    state: &WalkState<'_, '_>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if state.guarded || !is_static_method_name(method) || state.file.may_define(method) {
        return;
    }
    // `request->data` calls the sub `request` when there is one.
    if let NodeKind::Identifier { name } = &object.kind
        && state.file.names.contains(name)
    {
        return;
    }
    let Some(receiver) = receiver_class(object, state) else {
        return;
    };
    if !state.file.is_closed(&receiver, &mut HashSet::new())
        || !state.file.defines_constructor(&receiver, &mut HashSet::new())
        || (state.may_exist_elsewhere)(&receiver, method)
    {
        return;
    }

    let range = method_name_range(call, object, method, state.source);
    diagnostics.push(Diagnostic {
        range,
        severity: DiagnosticSeverity::Warning,
        code: Some(DiagnosticCode::UnresolvedMethodCall.as_str().to_string()),
        message: format!(
            "no known definition of {method} on {receiver}; may be resolved at runtime"
        ),
        related_information: vec![RelatedInformation {
            location: range,
            message: format!(
                "Define `{method}` on `{receiver}`, correct the call, or ignore this if the \
                 method is installed dynamically."
            ),
        }],
        tags: Vec::new(),
        fixable: false,
        critic_observation: None,
        suggestion: Some(format!(
            "Rename the call to a known `{receiver}` method, or add `sub {method}`."
        )),
    });
}

fn is_static_method_name(method: &str) -> bool {
    let mut chars = method.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {
            chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        }
        _ => false,
    }
}

/// The class of `object`, when it is certain.
fn receiver_class(object: &Node, state: &WalkState<'_, '_>) -> Option<String> {
    let class = match &object.kind {
        NodeKind::Identifier { name } if !name.is_empty() => name.clone(),
        NodeKind::String { value, .. } if !unquote(value).is_empty() => unquote(value).to_string(),
        _ => {
            let class = match scalar_name(object) {
                Some(name) if state.file.changeable.contains(&name) => None,
                Some(name) => state.locals.get(&name).cloned(),
                None => constructor_package(object),
            }?;
            let class = class.trim_end_matches("::");
            return state.file.constructs_own_class(class).then(|| class.to_string());
        }
    };
    Some(class.trim_end_matches("::").to_string())
}

fn method_name_range(call: &Node, object: &Node, method: &str, source: &str) -> (usize, usize) {
    let search_start = object.location.end.min(source.len());
    let search_end = call.location.end.min(source.len());
    if let Some(haystack) = source.get(search_start..search_end)
        && let Some(rel) = haystack.find(method)
    {
        let start = search_start.saturating_add(rel);
        let end = start.saturating_add(method.len()).min(source.len());
        if start < end {
            return (start, end);
        }
    }
    (call.location.start, call.location.end)
}
